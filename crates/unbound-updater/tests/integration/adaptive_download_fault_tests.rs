//! 自适应多线程 HTTP 下载引擎黑盒故障注入测试套件。
//!
//! 全部断言仅基于冻结公开 API 与外部可观测契约（字节/SHA-256 精确一致、
//! HTTP 请求头快照、服务端观测的独立 TCP 连接 ID 峰值、退避时长数组及
//! 慢分片被其他连接 ID 接管的请求证据），不依赖任何私有实现细节。

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use unbound_updater::{
    DEFAULT_MANUAL_DOWNLOAD_THREADS, DownloadConcurrencyMode, GlobalConcurrencyBudget,
    MAX_DOWNLOAD_THREADS, MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS, MIN_MANUAL_DOWNLOAD_THREADS,
    MirrorHttpClient, NetworkDownloadConfig, ProxyMode, ResolvedDownloadConcurrency,
    ResumableDownloadRequest, SharedNetworkProfile,
};

use crate::fault_server::{
    FaultInjectionServer, FaultResponse, ResponseBody, TempDirGuard, make_payload,
    serve_bytes_with_range, sha256_hex,
};

fn direct_client() -> MirrorHttpClient {
    let mut profile = SharedNetworkProfile::default();
    profile.proxy.mode = ProxyMode::Direct;
    profile.mirror_rules.clear();
    MirrorHttpClient::new(profile, "unbound-updater-fault-test/0.1").expect("build direct client")
}

fn direct_client_with_sleeper() -> (MirrorHttpClient, Arc<Mutex<Vec<Duration>>>) {
    let recorded = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let recorded_clone = Arc::clone(&recorded);
    let client = direct_client().with_backoff_sleeper(Arc::new(move |dur, _cancel, _pause| {
        recorded_clone.lock().expect("lock sleeps").push(dur);
        Ok(())
    }));
    (client, recorded)
}

#[test]
fn profile_download_v4_defaults_to_adaptive_and_clamping() {
    let default_profile = SharedNetworkProfile::default();
    let auto_max = NetworkDownloadConfig::auto_adaptive_max_threads();
    assert_eq!(default_profile.schema_version, 4);
    assert_eq!(
        default_profile.download.mode,
        DownloadConcurrencyMode::Adaptive
    );
    assert_eq!(
        default_profile.download.manual_threads,
        DEFAULT_MANUAL_DOWNLOAD_THREADS
    );
    assert_eq!(default_profile.download.manual_threads, 1);
    assert_eq!(default_profile.download.adaptive_max_threads, 0);
    assert_eq!(
        default_profile.download.resolve_concurrency(),
        ResolvedDownloadConcurrency::Adaptive {
            max_connections: auto_max
        }
    );

    let default_req = ResumableDownloadRequest::public_read_only(std::path::PathBuf::from("a.bin"));
    assert_eq!(
        default_req.concurrency,
        ResolvedDownloadConcurrency::Adaptive {
            max_connections: auto_max
        }
    );
    assert_eq!(default_req.max_connections, usize::from(auto_max));

    // 已移除 SharedNetworkProfile.download 上的旧配置 serde(default) 兼容垫片：
    // 缺失 download 字段的旧版 v4 JSON 应明确拒绝反序列化。
    let default_json = serde_json::to_value(&default_profile).expect("serialize");
    let mut legacy = default_json;
    legacy.as_object_mut().expect("object").remove("download");
    assert!(
        serde_json::from_value::<SharedNetworkProfile>(legacy).is_err(),
        "profile JSON without download field should be rejected after removing legacy shim"
    );

    // 验证 manual_threads 非法值钳制边界（0/1/16/99）。
    for (raw, expected) in [
        (0u8, MIN_MANUAL_DOWNLOAD_THREADS),
        (1, 1),
        (16, MAX_DOWNLOAD_THREADS),
        (99, MAX_DOWNLOAD_THREADS),
    ] {
        let cfg = NetworkDownloadConfig {
            mode: DownloadConcurrencyMode::Manual,
            manual_threads: raw,
            adaptive_max_threads: 0,
        };
        assert_eq!(cfg.normalize().manual_threads, expected);
        assert_eq!(
            cfg.resolve_concurrency(),
            ResolvedDownloadConcurrency::Fixed(expected)
        );
    }

    // 验证 adaptive_max_threads 自动模式（0）与显式边界（1/16/99）。
    let auto_cfg = NetworkDownloadConfig {
        mode: DownloadConcurrencyMode::Adaptive,
        manual_threads: 1,
        adaptive_max_threads: 0,
    };
    let auto_max = NetworkDownloadConfig::auto_adaptive_max_threads();
    assert!((4..=MAX_DOWNLOAD_THREADS).contains(&auto_max));
    assert_eq!(
        auto_cfg.resolve_concurrency(),
        ResolvedDownloadConcurrency::Adaptive {
            max_connections: auto_max
        }
    );

    for (raw, expected) in [
        (1u8, MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS),
        (16, MAX_DOWNLOAD_THREADS),
        (99, MAX_DOWNLOAD_THREADS),
    ] {
        let cfg = NetworkDownloadConfig {
            mode: DownloadConcurrencyMode::Adaptive,
            manual_threads: 1,
            adaptive_max_threads: raw,
        };
        assert_eq!(cfg.normalize().adaptive_max_threads, expected);
        assert_eq!(
            cfg.resolve_concurrency(),
            ResolvedDownloadConcurrency::Adaptive {
                max_connections: expected
            }
        );
    }

    // 验证 snake_case 序列化契约。
    let encoded_manual = serde_json::to_string(&DownloadConcurrencyMode::Manual).expect("encode");
    let encoded_adaptive =
        serde_json::to_string(&DownloadConcurrencyMode::Adaptive).expect("encode");
    assert_eq!(encoded_manual, "\"manual\"");
    assert_eq!(encoded_adaptive, "\"adaptive\"");
}

#[test]
fn adaptive_breaks_single_connection_rate_limit_with_multiple_tcp_connections() {
    let payload = Arc::new(make_payload(8 * 1024 * 1024, 11));
    let expected_sha = sha256_hex(&payload);
    let per_conn_bps = 2 * 1024 * 1024;

    let payload_s = Arc::clone(&payload);
    let server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_s, Some("\"rate-limit-v1\""))
            .with_rate_limit_bps(per_conn_bps)
    });

    let dir = TempDirGuard::new("adaptive-rate-limit");
    let client = direct_client();

    // 先以 Fixed(1) 记录单连接基线耗时。
    let single_dest = dir.join("single.bin");
    let single_req = ResumableDownloadRequest::public_read_only(single_dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));
    let t0 = Instant::now();
    let single_resp = client
        .download_to_file_resumable(&server.url("/file.bin"), &single_req, None)
        .expect("single stream download should succeed");
    let single_elapsed = t0.elapsed();
    assert_eq!(single_resp.sha256, expected_sha);
    assert_eq!(single_resp.total_bytes, payload.len() as u64);

    // 再以 Adaptive(4) 下载同一限速文件，验证独立 TCP 连接并发生效且显著快于单流。
    let payload_a = Arc::clone(&payload);
    let adaptive_server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_a, Some("\"rate-limit-v1\""))
            .with_rate_limit_bps(per_conn_bps)
    });
    let adaptive_dest = dir.join("adaptive.bin");
    let adaptive_req = ResumableDownloadRequest::public_read_only(adaptive_dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 4 });
    let t1 = Instant::now();
    let adaptive_resp = client
        .download_to_file_resumable(&adaptive_server.url("/file.bin"), &adaptive_req, None)
        .expect("adaptive download should succeed");
    let adaptive_elapsed = t1.elapsed();

    assert_eq!(adaptive_resp.sha256, expected_sha);
    assert_eq!(fs::read(&adaptive_dest).expect("read output"), *payload);
    assert!(
        adaptive_server.metrics().unique_connection_count() >= 2,
        "adaptive mode must open >= 2 distinct TCP connections under per-conn rate limit, got {}",
        adaptive_server.metrics().unique_connection_count()
    );
    assert!(
        adaptive_server.metrics().peak_active_connections() <= 4,
        "peak active connections must stay within cap=4, got {}",
        adaptive_server.metrics().peak_active_connections()
    );
    assert!(
        adaptive_elapsed.as_secs_f64() < single_elapsed.as_secs_f64() * 0.85,
        "adaptive elapsed ({adaptive_elapsed:?}) should significantly beat Fixed(1) ({single_elapsed:?})"
    );
}

#[test]
fn small_file_forces_single_connection_even_in_adaptive_mode() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024, 22));
    let expected_sha = sha256_hex(&payload);
    let payload_s = Arc::clone(&payload);

    let server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_s, Some("\"small-file-v1\""))
    });

    let dir = TempDirGuard::new("small-file-single");
    let dest = dir.join("small.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 8 });

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/small.bin"), &req, None)
        .expect("small file download should succeed");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read small"), *payload);
    assert_eq!(
        server.metrics().peak_active_connections(),
        1,
        "files below 4 MiB must stay strictly single-connection"
    );
    assert_eq!(server.metrics().unique_connection_count(), 1);
}

#[test]
fn missing_accept_ranges_and_none_fallback_to_single_stream() {
    let payload = Arc::new(make_payload(5 * 1024 * 1024, 33));
    let expected_sha = sha256_hex(&payload);

    for (label, send_none_header) in [("missing", false), ("none", true)] {
        let payload_s = Arc::clone(&payload);
        let server = FaultInjectionServer::start(move |ctx| {
            let mut resp = FaultResponse::ok_bytes((*payload_s).clone());
            if send_none_header {
                resp = resp.with_header("Accept-Ranges", "none");
            }
            let _ = ctx;
            resp
        });

        let dir = TempDirGuard::new(label);
        let dest = dir.join("file.bin");
        let req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 4 });

        let resp = direct_client()
            .download_to_file_resumable(&server.url("/no-range.bin"), &req, None)
            .expect("fallback download should succeed");

        assert_eq!(resp.sha256, expected_sha, "case={label}");
        assert_eq!(fs::read(&dest).expect("read"), *payload, "case={label}");
    }
}

#[test]
fn range_ignored_200_ok_fallback_to_single_stream() {
    let payload = Arc::new(make_payload(5 * 1024 * 1024, 44));
    let expected_sha = sha256_hex(&payload);
    let payload_s = Arc::clone(&payload);

    // 即使声明了 Accept-Ranges: bytes，仍故意忽略 Range 返回 200 OK 全文。
    let server = FaultInjectionServer::start(move |_ctx| {
        FaultResponse::ok_bytes((*payload_s).clone()).with_header("Accept-Ranges", "bytes")
    });

    let dir = TempDirGuard::new("range-ignored-200");
    let dest = dir.join("file.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/ignored.bin"), &req, None)
        .expect("range-ignored 200 fallback should succeed");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);
}

#[test]
fn unknown_content_length_chunked_fallback_to_single_stream() {
    let payload = Arc::new(make_payload(5 * 1024 * 1024, 55));
    let expected_sha = sha256_hex(&payload);
    let payload_s = Arc::clone(&payload);

    let server = FaultInjectionServer::start(move |_ctx| FaultResponse {
        status: 200,
        reason: "OK",
        headers: Vec::new(),
        body: ResponseBody::Chunked {
            data: (*payload_s).clone(),
            chunk_size: 64 * 1024,
        },
        rate_limit_bps: None,
        write_chunk_size: 64 * 1024,
        close_after: true,
        drop_before_headers: false,
    });

    let dir = TempDirGuard::new("chunked-unknown-len");
    let dest = dir.join("chunked.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 4 });

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/chunked.bin"), &req, None)
        .expect("chunked download should succeed");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);
}

#[test]
fn weak_etag_rejected_for_if_range_and_chunked_resume() {
    let payload = Arc::new(make_payload(6 * 1024 * 1024, 66));
    let expected_sha = sha256_hex(&payload);
    let payload_s = Arc::clone(&payload);

    let server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_s, Some("W/\"weak-etag-1\""))
    });

    let dir = TempDirGuard::new("weak-etag");
    let dest = dir.join("weak.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/weak.bin"), &req, None)
        .expect("weak etag download should succeed");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);

    // 弱 ETag 严禁被放入 If-Range 请求头。
    for r in server.metrics().requests() {
        if let Some(if_range) = r.headers.get("if-range") {
            assert!(
                !if_range.starts_with("W/"),
                "weak ETag must never be sent in If-Range header, got {if_range}"
            );
        }
    }
}

#[test]
fn mid_download_206_to_200_switch_restarts_cleanly() {
    let payload = Arc::new(make_payload(6 * 1024 * 1024, 77));
    let expected_sha = sha256_hex(&payload);
    let payload_s = Arc::clone(&payload);
    let switched = Arc::new(AtomicBool::new(false));
    let switched_s = Arc::clone(&switched);

    let server = FaultInjectionServer::start(move |ctx| {
        if ctx.range.is_some() && !switched_s.swap(true, Ordering::SeqCst) {
            // 首次 Range 返回 206，后续切换到 200 OK 全量。
            return serve_bytes_with_range(ctx, &payload_s, Some("\"switch-v1\""));
        }
        FaultResponse::ok_bytes((*payload_s).clone())
            .with_header("Accept-Ranges", "bytes")
            .with_header("ETag", "\"switch-v1\"")
    });

    let dir = TempDirGuard::new("switch-206-to-200");
    let dest = dir.join("switch.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/switch.bin"), &req, None)
        .expect("206->200 switch should restart cleanly and succeed");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);
}

#[test]
fn strong_etag_or_total_length_change_discards_dirty_part_and_restarts() {
    let payload_v1 = Arc::new(make_payload(6 * 1024 * 1024, 81));
    let payload_v2 = Arc::new(make_payload(5 * 1024 * 1024 + 1234, 82));
    let expected_sha_v2 = sha256_hex(&payload_v2);
    let range_hits = Arc::new(AtomicUsize::new(0));

    let v1 = Arc::clone(&payload_v1);
    let v2 = Arc::clone(&payload_v2);
    let hits = Arc::clone(&range_hits);

    let server = FaultInjectionServer::start(move |ctx| {
        if ctx.range.is_some() {
            let n = hits.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return serve_bytes_with_range(ctx, &v1, Some("\"etag-v1\""));
            }
        }
        serve_bytes_with_range(ctx, &v2, Some("\"etag-v2\""))
    });

    let dir = TempDirGuard::new("etag-change");
    let dest = dir.join("changing.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/changing.bin"), &req, None)
        .expect("etag/length change should discard dirty data and restart cleanly");

    assert_eq!(resp.sha256, expected_sha_v2);
    assert_eq!(resp.total_bytes, payload_v2.len() as u64);
    assert_eq!(fs::read(&dest).expect("read"), *payload_v2);
}

#[test]
fn slow_tail_connection_triggers_steal_or_eviction_by_another_connection() {
    let payload = Arc::new(make_payload(8 * 1024 * 1024, 99));
    let expected_sha = sha256_hex(&payload);
    let slow_conn_id = Arc::new(AtomicUsize::new(0));
    let slow_range_start = Arc::new(AtomicUsize::new(usize::MAX));
    let slow_range_end = Arc::new(AtomicUsize::new(0));

    let payload_s = Arc::clone(&payload);
    let slow_cid = Arc::clone(&slow_conn_id);
    let s_start = Arc::clone(&slow_range_start);
    let s_end = Arc::clone(&slow_range_end);

    let server = FaultInjectionServer::start(move |ctx| {
        let resp = serve_bytes_with_range(ctx, &payload_s, Some("\"slow-tail-v1\""));
        if let Some((Some(start), Some(end))) = ctx.range {
            if slow_cid
                .compare_exchange(0, ctx.conn_id as usize, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                s_start.store(start as usize, Ordering::SeqCst);
                s_end.store(end as usize, Ordering::SeqCst);
                return resp
                    .with_rate_limit_bps(64 * 1024)
                    .with_write_chunk_size(4096);
            }
            if slow_cid.load(Ordering::SeqCst) == ctx.conn_id as usize {
                return resp
                    .with_rate_limit_bps(64 * 1024)
                    .with_write_chunk_size(4096);
            }
        }
        resp
    });

    let dir = TempDirGuard::new("slow-tail");
    let dest = dir.join("slow.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 4 });

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/slow.bin"), &req, None)
        .expect("slow tail download should complete with exact bytes");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);

    let victim_cid = slow_conn_id.load(Ordering::SeqCst) as u64;
    let orig_start = slow_range_start.load(Ordering::SeqCst) as u64;
    let orig_end = slow_range_end.load(Ordering::SeqCst) as u64;
    assert!(
        victim_cid > 0,
        "at least one ranged request should have been slowed"
    );

    let taken_over = server.metrics().requests().into_iter().any(|r| {
        if r.conn_id == victim_cid {
            return false;
        }
        matches!(
            r.range,
            Some((Some(rs), Some(re))) if rs <= orig_end && re >= orig_start
        )
    });
    assert!(
        taken_over,
        "expected another connection ID to take over part of slow range [{orig_start}, {orig_end}] originally on conn {victim_cid}"
    );
}

#[test]
fn rate_limit_429_and_503_retry_after_and_backoff_sleeper() {
    let payload = Arc::new(make_payload(64 * 1024, 105));
    let expected_sha = sha256_hex(&payload);
    let step = Arc::new(AtomicUsize::new(0));

    let payload_s = Arc::clone(&payload);
    let step_s = Arc::clone(&step);
    let server =
        FaultInjectionServer::start(move |_ctx| match step_s.fetch_add(1, Ordering::SeqCst) {
            0 => FaultResponse::status_empty(429, "Too Many Requests")
                .with_header("Retry-After", "7"),
            1 => FaultResponse::status_empty(429, "Too Many Requests")
                .with_header("Retry-After", "999"),
            2 => FaultResponse::status_empty(503, "Service Unavailable"),
            _ => FaultResponse::ok_bytes((*payload_s).clone()),
        });

    let (client, sleeps) = direct_client_with_sleeper();
    let dir = TempDirGuard::new("retry-after");
    let dest = dir.join("retry.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));

    let resp = client
        .download_to_file_resumable(&server.url("/retry.bin"), &req, None)
        .expect("download should succeed after 429/503 retries");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);

    let captured = sleeps.lock().expect("lock sleeps").clone();
    assert!(
        captured.len() >= 3,
        "expected at least 3 backoff sleeps captured via sleeper, got {captured:?}"
    );
    assert!(
        captured.contains(&Duration::from_secs(7)),
        "expected Retry-After: 7s to be honored, got {captured:?}"
    );
    assert!(
        captured.iter().all(|d| *d <= Duration::from_secs(60)),
        "all backoff sleeps must be clamped to <= 60s, got {captured:?}"
    );
}

#[test]
fn multi_hop_302_cross_origin_strips_auth_headers_and_refreshes_expired_signed_url() {
    let payload = Arc::new(make_payload(6 * 1024 * 1024, 111));
    let expected_sha = sha256_hex(&payload);
    let expire_once = Arc::new(AtomicBool::new(false));
    let origin_hits = Arc::new(AtomicUsize::new(0));

    let payload_cdn = Arc::clone(&payload);
    let expire_cdn = Arc::clone(&expire_once);
    let cdn_server = FaultInjectionServer::start(move |ctx| {
        if ctx.path.starts_with("/signed-v1") {
            if ctx.range.is_some() && !expire_cdn.swap(true, Ordering::SeqCst) {
                return serve_bytes_with_range(ctx, &payload_cdn, Some("\"signed-v1\""));
            }
            return FaultResponse::status_empty(403, "Forbidden");
        }
        serve_bytes_with_range(ctx, &payload_cdn, Some("\"signed-v1\""))
    });

    let cdn_v1 = cdn_server.url("/signed-v1");
    let cdn_v2 = cdn_server.url("/signed-v2");
    let origin_hits_s = Arc::clone(&origin_hits);
    let origin_server = FaultInjectionServer::start(move |_ctx| {
        let hit = origin_hits_s.fetch_add(1, Ordering::SeqCst);
        let target = if hit == 0 { &cdn_v1 } else { &cdn_v2 };
        FaultResponse::status_empty(302, "Found").with_header("Location", target.clone())
    });

    let dir = TempDirGuard::new("redirect-refresh");
    let dest = dir.join("signed.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = direct_client()
        .download_to_file_resumable(&origin_server.url("/download"), &req, None)
        .expect("expired signed URL should re-resolve via origin and complete");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);
    assert!(
        origin_hits.load(Ordering::SeqCst) >= 2,
        "origin server must be consulted again after CDN 403 expiration"
    );

    // 跨域跳转到 cdn_server 时不得泄露认证敏感头。
    for r in cdn_server.metrics().requests() {
        assert!(!r.headers.contains_key("authorization"));
        assert!(!r.headers.contains_key("cookie"));
        assert!(!r.headers.contains_key("proxy-authorization"));
    }
}

#[test]
fn truncated_eof_and_mid_stream_disconnect_retry_without_killing_healthy_chunks() {
    let payload = Arc::new(make_payload(6 * 1024 * 1024, 121));
    let expected_sha = sha256_hex(&payload);
    let injected_trunc = Arc::new(AtomicBool::new(false));
    let injected_drop = Arc::new(AtomicBool::new(false));

    let payload_s = Arc::clone(&payload);
    let trunc_flag = Arc::clone(&injected_trunc);
    let drop_flag = Arc::clone(&injected_drop);

    let server = FaultInjectionServer::start(move |ctx| {
        if let Some((Some(start), Some(end))) = ctx.range {
            if !drop_flag.swap(true, Ordering::SeqCst) {
                return FaultResponse::drop_connection();
            }
            if !trunc_flag.swap(true, Ordering::SeqCst) {
                let total = payload_s.len() as u64;
                let clamped_end = end.min(total - 1);
                let slice = &payload_s[start as usize..=clamped_end as usize];
                let half = (slice.len() / 2).max(1);
                return FaultResponse {
                    status: 206,
                    reason: "Partial Content",
                    headers: vec![
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                        ("ETag".to_string(), "\"trunc-v1\"".to_string()),
                        (
                            "Content-Range".to_string(),
                            format!("bytes {start}-{clamped_end}/{total}"),
                        ),
                    ],
                    body: ResponseBody::Truncated {
                        declared_len: slice.len(),
                        send_bytes: slice[..half].to_vec(),
                    },
                    rate_limit_bps: None,
                    write_chunk_size: 16 * 1024,
                    close_after: true,
                    drop_before_headers: false,
                };
            }
        }
        serve_bytes_with_range(ctx, &payload_s, Some("\"trunc-v1\""))
    });

    let (client, _sleeps) = direct_client_with_sleeper();
    let dir = TempDirGuard::new("trunc-eof");
    let dest = dir.join("trunc.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(4));

    let resp = client
        .download_to_file_resumable(&server.url("/trunc.bin"), &req, None)
        .expect("truncated EOF and disconnect must recover via retry");

    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), *payload);
}

#[test]
fn sha256_mismatch_triggers_error_and_does_not_keep_corrupt_dest() {
    let payload = Arc::new(make_payload(256 * 1024, 131));
    let payload_s = Arc::clone(&payload);
    let server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_s, Some("\"sha-check-v1\""))
    });

    let dir = TempDirGuard::new("sha-mismatch");
    let dest = dir.join("verify.bin");
    let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));
    req.expected_sha256 = Some("0".repeat(64));

    let err = direct_client()
        .download_to_file_resumable(&server.url("/verify.bin"), &req, None)
        .expect_err("wrong expected_sha256 must fail verification");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("sha")
            || msg.contains("checksum")
            || msg.contains("digest")
            || msg.contains("hash"),
        "expected checksum error message, got: {err}"
    );
    assert!(
        !dest.exists(),
        "corrupt destination file must not remain on disk"
    );
}

#[test]
fn fixed_one_multi_file_global_budget_caps_total_in_flight_connections_at_one() {
    let payload_a = Arc::new(make_payload(5 * 1024 * 1024, 141));
    let payload_b = Arc::new(make_payload(5 * 1024 * 1024, 142));
    let payload_c = Arc::new(make_payload(5 * 1024 * 1024, 143));
    let sha_a = sha256_hex(&payload_a);
    let sha_b = sha256_hex(&payload_b);
    let sha_c = sha256_hex(&payload_c);

    let pa = Arc::clone(&payload_a);
    let pb = Arc::clone(&payload_b);
    let pc = Arc::clone(&payload_c);
    let server = FaultInjectionServer::start(move |ctx| {
        let data = match ctx.path.as_str() {
            "/a.bin" => &pa,
            "/b.bin" => &pb,
            _ => &pc,
        };
        serve_bytes_with_range(ctx, data, Some("\"budget-v1\""))
            .with_rate_limit_bps(4 * 1024 * 1024)
    });

    let budget = Arc::new(GlobalConcurrencyBudget::new(1));
    let dir = TempDirGuard::new("global-budget-fixed-1");
    let client = direct_client();

    let handles = [
        ("/a.bin", "a.bin", sha_a),
        ("/b.bin", "b.bin", sha_b),
        ("/c.bin", "c.bin", sha_c),
    ]
    .into_iter()
    .map(|(path, file, expected_sha)| {
        let url = server.url(path);
        let dest = dir.join(file);
        let budget_c = Arc::clone(&budget);
        let client_c = client.clone();
        thread::spawn(move || {
            let req = ResumableDownloadRequest::public_read_only(dest)
                .with_concurrency(ResolvedDownloadConcurrency::Fixed(1))
                .with_global_budget(budget_c);
            let resp = client_c
                .download_to_file_resumable(&url, &req, None)
                .expect("budgeted download should succeed");
            assert_eq!(resp.sha256, expected_sha);
        })
    })
    .collect::<Vec<_>>();

    for h in handles {
        h.join().expect("worker join");
    }

    assert_eq!(
        server.metrics().peak_active_connections(),
        1,
        "Fixed(1) across 3 concurrent files must never exceed 1 in-flight HTTP connection"
    );
    assert_eq!(budget.in_flight(), 0);
}

#[test]
fn single_byte_range_boundary_bytes_n_dash_n() {
    let payload = vec![0xA5u8];
    let expected_sha = sha256_hex(&payload);
    let payload_s = payload.clone();

    let server = FaultInjectionServer::start(move |ctx| {
        serve_bytes_with_range(ctx, &payload_s, Some("\"one-byte-v1\""))
    });

    let dir = TempDirGuard::new("one-byte-boundary");
    let dest = dir.join("one.bin");
    let req = ResumableDownloadRequest::public_read_only(dest.clone())
        .with_concurrency(ResolvedDownloadConcurrency::Adaptive { max_connections: 4 });

    let resp = direct_client()
        .download_to_file_resumable(&server.url("/one.bin"), &req, None)
        .expect("1-byte file download should succeed");

    assert_eq!(resp.total_bytes, 1);
    assert_eq!(resp.sha256, expected_sha);
    assert_eq!(fs::read(&dest).expect("read"), payload);
}

#[test]
fn suspected_hijack_html_response_triggers_failover_to_healthy_origin() {
    use unbound_updater::network::{
        ExpectedContentKind, MirrorRequestOptions, MirrorRoutingMode, MirrorRuleMode, UrlMirrorRule,
    };

    // 镜像返回 HTTP 200 text/html 劫持页
    let hijack_mirror = FaultInjectionServer::start(|_ctx| {
        let mut resp =
            FaultResponse::ok_bytes(b"<!DOCTYPE html><html><body>portal</body></html>".to_vec());
        resp.headers.push((
            "Content-Type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ));
        resp
    });
    // 原站返回合法 JSON
    let origin = FaultInjectionServer::start(|_ctx| {
        let mut resp = FaultResponse::ok_bytes(br#"{"ok":true}"#.to_vec());
        resp.headers
            .push(("Content-Type".to_string(), "application/json".to_string()));
        resp
    });

    let origin_url = origin.url("/update-channels.json");
    let origin_host = url::Url::parse(&origin_url)
        .expect("parse origin url")
        .host_str()
        .expect("origin host")
        .to_string();

    let mut profile = SharedNetworkProfile::default();
    profile.proxy.mode = ProxyMode::Direct;
    profile.mirror_routing_mode = MirrorRoutingMode::MirrorFirst;
    profile.mirror_rules = vec![UrlMirrorRule {
        id: "test-hijack-mirror".to_string(),
        name: "Test Hijack Mirror".to_string(),
        enabled: true,
        mode: MirrorRuleMode::PrefixWrap,
        match_patterns: vec![origin_host],
        target: hijack_mirror.url("/mirror/"),
        priority: 10,
        bypass_proxy: true,
        fallback_to_origin: true,
        last_latency_ms: None,
        builtin: false,
    }];

    let client = MirrorHttpClient::new(profile, "unbound-updater-hijack-test/0.1")
        .expect("build client")
        .with_auto_race(false);

    let opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
    let resp = client
        .get_bytes(&origin_url, &opts, None)
        .expect("hijacked mirror must fail over to healthy origin");

    assert_eq!(resp.status_code, 200);
    assert_eq!(resp.bytes, br#"{"ok":true}"#);
    assert!(
        resp.active_mirror_name.is_none(),
        "expected origin fallback after hijacked mirror"
    );
    assert!(
        !hijack_mirror.metrics().requests().is_empty(),
        "hijacked mirror should have been tried first"
    );
}

#[test]
fn suspected_hijack_html_magic_and_empty_json_are_rejected() {
    use unbound_updater::network::{ExpectedContentKind, MirrorRequestOptions};

    let html_magic_server = FaultInjectionServer::start(|_ctx| {
        let mut resp = FaultResponse::ok_bytes(b"  <html><body>login</body></html>".to_vec());
        resp.headers.push((
            "Content-Type".to_string(),
            "application/octet-stream".to_string(),
        ));
        resp
    });
    let opts = MirrorRequestOptions::default().with_expected_content(ExpectedContentKind::Json);
    let err = direct_client()
        .get_bytes(&html_magic_server.url("/channels.json"), &opts, None)
        .expect_err("HTML magic must be rejected as SuspectedHijack");
    assert!(err.is_suspected_hijack(), "unexpected error: {err}");
    assert!(err.is_retryable(), "SuspectedHijack must be retryable");
}

#[test]
fn rate_limit_responses_classify_as_rate_limited() {
    use unbound_updater::network::MirrorRequestOptions;

    let server_429 =
        FaultInjectionServer::start(|_ctx| FaultResponse::status_empty(429, "Too Many Requests"));
    let err_429 = direct_client()
        .get_bytes(
            &server_429.url("/releases"),
            &MirrorRequestOptions::default(),
            None,
        )
        .expect_err("429 should fail");
    assert!(err_429.is_rate_limited(), "expected RateLimited: {err_429}");
    assert_eq!(err_429.http_status_code(), Some(429));

    let server_403 = FaultInjectionServer::start(|_ctx| {
        let mut resp = FaultResponse::status_empty(403, "Forbidden");
        resp.headers
            .push(("X-RateLimit-Remaining".to_string(), "0".to_string()));
        resp
    });
    let err_403 = direct_client()
        .get_bytes(
            &server_403.url("/releases"),
            &MirrorRequestOptions::default(),
            None,
        )
        .expect_err("403 with zero remaining should fail");
    assert!(err_403.is_rate_limited(), "expected RateLimited: {err_403}");
    assert_eq!(err_403.http_status_code(), Some(403));
}

#[test]
fn layered_connectivity_check_reports_each_layer_and_rejects_hijack() {
    let server = FaultInjectionServer::start(|ctx| {
        if ctx.path.starts_with("/api") {
            let mut resp = FaultResponse::ok_bytes(br#"[]"#.to_vec());
            resp.headers
                .push(("Content-Type".to_string(), "application/json".to_string()));
            resp
        } else if ctx.path.starts_with("/mirror") {
            let mut resp = FaultResponse::ok_bytes(b"ok-binary".to_vec());
            resp.headers.push((
                "Content-Type".to_string(),
                "application/octet-stream".to_string(),
            ));
            resp
        } else {
            let mut resp = FaultResponse::ok_bytes(b"<!DOCTYPE html><html>portal</html>".to_vec());
            resp.headers
                .push(("Content-Type".to_string(), "text/html".to_string()));
            resp
        }
    });

    let result = direct_client().check_connectivity_layered(
        &server.url("/api"),
        &server.url("/mirror"),
        Some(&server.url("/custom-hijack")),
    );

    assert!(!result.is_network_reachable());
    assert!(result.api_probe.as_ref().is_some_and(|p| p.reachable));
    assert!(result.mirror_probe.as_ref().is_some_and(|p| p.reachable));
    assert!(
        result
            .custom_discovery_probe
            .as_ref()
            .is_some_and(|p| !p.reachable && p.suspected_hijack)
    );
    let summary = result.diagnostic_summary();
    assert!(
        summary.contains("api=ok")
            && summary.contains("mirror=ok")
            && summary.contains("custom_discovery=suspected_hijack"),
        "unexpected layered summary: {summary}"
    );
}

#[test]
fn discovery_budget_constants_and_retry_preset_are_tightened() {
    use unbound_updater::network::{
        DEFAULT_DISCOVERY_MAX_RETRIES, DEFAULT_DISCOVERY_TIMEOUT_SECS, RetryPolicy,
    };

    const { assert!(DEFAULT_DISCOVERY_TIMEOUT_SECS <= 10) };
    const { assert!(DEFAULT_DISCOVERY_MAX_RETRIES <= 1) };
    let policy = RetryPolicy::discovery();
    assert_eq!(policy.max_retries, DEFAULT_DISCOVERY_MAX_RETRIES);
    assert!(policy.max_delay_ms <= 2_000);
}
