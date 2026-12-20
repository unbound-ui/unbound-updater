//! 真实网络清单拉取、故障镜像自动回退与 Windows 真实 WinINET 注册表代理端到端实测。
//!
//! 本文件内测试默认标记 `#[ignore]`，供 Linux 与 Windows 2025 CI 热机按需显式执行
//! （`cargo nextest run -p unbound-updater --test real_network_and_wininet_tests -- --ignored --test-threads=1`），
//! 避免默认离线单测受外网波动或注册表并发读写干扰。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use unbound_updater::{
    MirrorHttpClient, MirrorRequestOptions, MirrorRuleMode, ProxyMode, SharedNetworkProfile,
    UrlMirrorRule,
};

#[test]
#[ignore = "requires live internet access to GitHub releases"]
fn real_network_manifest_fetch_and_broken_mirror_fallback() {
    // 1. 启动一个始终返回 503 的本地高优先级故障镜像，验证自动降权并回退至后续内置镜像或原站
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback broken mirror");
    let broken_port = listener.local_addr().expect("local addr").port();
    let broken_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
        }
    });

    let mut profile = SharedNetworkProfile::default();
    profile.proxy.mode = ProxyMode::Auto;
    profile.mirror_rules.insert(
        0,
        UrlMirrorRule {
            id: String::from("test-broken-mirror"),
            name: String::from("Broken Priority-1 Mirror"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("github.com")],
            target: format!("http://127.0.0.1:{broken_port}/"),
            priority: 1,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        },
    );

    let manifest_url = if cfg!(windows) {
        "https://github.com/DuntingProject/dunting-releases/releases/latest/download/update-manifest-windows-x64.json"
    } else {
        "https://github.com/DuntingProject/dunting-releases/releases/latest/download/update-manifest-linux-x64.json"
    };

    let client =
        MirrorHttpClient::new(profile, "unbound-updater-live-test/0.1").expect("build client");
    let resp = client
        .get_bytes(
            manifest_url,
            &MirrorRequestOptions::public_read_only(),
            None,
        )
        .expect("manifest fetch must succeed after broken mirror fallback");
    broken_handle.join().expect("broken mirror thread");

    assert_eq!(resp.status_code, 200);
    let json: serde_json::Value =
        serde_json::from_slice(&resp.bytes).expect("manifest must be valid JSON");
    assert!(
        json.get("version").is_some(),
        "manifest JSON missing `version` field: {json}"
    );
    assert_eq!(
        client
            .health_tracker()
            .lock()
            .expect("lock tracker")
            .record("test-broken-mirror")
            .map(|r| r.consecutive_failures),
        Some(1),
        "broken mirror must be recorded as failed in session health tracker"
    );

    eprintln!(
        "[LIVE_MANIFEST_OK] url={manifest_url} status={} bytes={} final_url={} active_mirror={:?} version={}",
        resp.status_code,
        resp.bytes.len(),
        resp.final_url,
        resp.active_mirror_name,
        json.get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<unknown>")
    );

    // 2. 额外验证全部候选失败时的脱敏分层诊断输出（严格剥离 query 敏感参数）
    let mut bad_profile = SharedNetworkProfile::default();
    bad_profile.proxy.mode = ProxyMode::Direct;
    bad_profile.mirror_rules.clear();
    let bad_client =
        MirrorHttpClient::new(bad_profile, "unbound-updater-live-test/0.1").expect("build client");
    let err = bad_client
        .get_bytes(
            "http://127.0.0.1:1/unreachable.json?token=super_secret_token",
            &MirrorRequestOptions::default(),
            None,
        )
        .expect_err("unreachable endpoint must fail");
    let diag = err.to_string();
    assert!(diag.contains("origin hop=0 http://127.0.0.1:1"));
    assert!(diag.contains("tcp connect"));
    assert!(!diag.contains("super_secret_token"));
    eprintln!("[LIVE_DIAG_OK] {diag}");
}

#[cfg(windows)]
#[test]
#[ignore = "mutates HKCU WinINET registry temporarily with RAII restore guard"]
fn real_wininet_registry_detection_and_loopback_proxy_interception() {
    use std::sync::{Arc, Mutex};
    use unbound_updater::{detect_system_proxy, format_detected_system_proxy};
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows::core::PCWSTR;

    const SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    enum SavedRegValue {
        Missing,
        Dword(u32),
        String(REG_VALUE_TYPE, Vec<u8>),
    }

    struct WinInetRestoreGuard {
        hkey: HKEY,
        saved_values: Vec<(&'static str, SavedRegValue)>,
        saved_env: Vec<(&'static str, Option<String>)>,
    }

    impl WinInetRestoreGuard {
        fn capture_and_open() -> Self {
            let subkey_w = wide_nul(SUBKEY);
            let mut hkey = HKEY::default();
            // SAFETY: 打开当前用户 WinINET 注册表项用于读写备份与恢复。
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey_w.as_ptr()),
                    Some(0),
                    KEY_READ | KEY_WRITE,
                    &mut hkey,
                )
            };
            assert_eq!(status, ERROR_SUCCESS, "failed to open WinINET registry key");

            let names = [
                "ProxyEnable",
                "ProxyServer",
                "ProxyOverride",
                "AutoConfigURL",
            ];
            let mut saved_values = Vec::new();
            for name in names {
                let name_w = wide_nul(name);
                let mut val_type = REG_VALUE_TYPE(0);
                let mut byte_len: u32 = 0;
                // SAFETY: 探测原注册表键值类型与长度。
                let probe = unsafe {
                    RegQueryValueExW(
                        hkey,
                        PCWSTR(name_w.as_ptr()),
                        None,
                        Some(&mut val_type),
                        None,
                        Some(&mut byte_len),
                    )
                };
                if probe != ERROR_SUCCESS {
                    saved_values.push((name, SavedRegValue::Missing));
                    continue;
                }
                let mut buf = vec![0u8; byte_len as usize];
                let mut actual = byte_len;
                // SAFETY: 按探测到的长度读取原键值字节以便恢复。
                let read = unsafe {
                    RegQueryValueExW(
                        hkey,
                        PCWSTR(name_w.as_ptr()),
                        None,
                        Some(&mut val_type),
                        Some(buf.as_mut_ptr()),
                        Some(&mut actual),
                    )
                };
                if read != ERROR_SUCCESS {
                    saved_values.push((name, SavedRegValue::Missing));
                } else if val_type == REG_DWORD && actual == 4 {
                    let v = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    saved_values.push((name, SavedRegValue::Dword(v)));
                } else if val_type == REG_SZ || val_type == REG_EXPAND_SZ {
                    buf.truncate(actual as usize);
                    saved_values.push((name, SavedRegValue::String(val_type, buf)));
                } else {
                    saved_values.push((name, SavedRegValue::Missing));
                }
            }

            let env_keys = [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
                "NO_PROXY",
                "no_proxy",
            ];
            let mut saved_env = Vec::new();
            for key in env_keys {
                saved_env.push((key, std::env::var(key).ok()));
                // SAFETY: 本测试以 `--test-threads=1` 独占运行，测试结束时在 Drop 中无条件恢复环境变量。
                unsafe { std::env::remove_var(key) };
            }

            Self {
                hkey,
                saved_values,
                saved_env,
            }
        }

        fn set_dword(&self, name: &str, value: u32) {
            let name_w = wide_nul(name);
            let bytes = value.to_le_bytes();
            // SAFETY: 写入 4 字节 REG_DWORD 值。
            let status = unsafe {
                RegSetValueExW(
                    self.hkey,
                    PCWSTR(name_w.as_ptr()),
                    Some(0),
                    REG_DWORD,
                    Some(&bytes),
                )
            };
            assert_eq!(status, ERROR_SUCCESS, "failed to set DWORD {name}");
        }

        fn set_string(&self, name: &str, value: &str) {
            let name_w = wide_nul(name);
            let wide_val = wide_nul(value);
            // SAFETY: 将 UTF-16 slice 转为字节视图写入 REG_SZ。
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    wide_val.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(wide_val.as_slice()),
                )
            };
            // SAFETY: 写入以 NUL 结尾的 UTF-16 字符串键值。
            let status = unsafe {
                RegSetValueExW(
                    self.hkey,
                    PCWSTR(name_w.as_ptr()),
                    Some(0),
                    REG_SZ,
                    Some(bytes),
                )
            };
            assert_eq!(status, ERROR_SUCCESS, "failed to set REG_SZ {name}");
        }
    }

    impl Drop for WinInetRestoreGuard {
        fn drop(&mut self) {
            for (name, saved) in &self.saved_values {
                let name_w = wide_nul(name);
                match saved {
                    SavedRegValue::Missing => {
                        // SAFETY: 删除测试前不存在的临时键值。
                        let _ = unsafe { RegDeleteValueW(self.hkey, PCWSTR(name_w.as_ptr())) };
                    }
                    SavedRegValue::Dword(v) => {
                        let bytes = v.to_le_bytes();
                        // SAFETY: 恢复原 REG_DWORD 键值。
                        let _ = unsafe {
                            RegSetValueExW(
                                self.hkey,
                                PCWSTR(name_w.as_ptr()),
                                Some(0),
                                REG_DWORD,
                                Some(&bytes),
                            )
                        };
                    }
                    SavedRegValue::String(val_type, bytes) => {
                        // SAFETY: 恢复原字符串键值与类型。
                        let _ = unsafe {
                            RegSetValueExW(
                                self.hkey,
                                PCWSTR(name_w.as_ptr()),
                                Some(0),
                                *val_type,
                                Some(bytes),
                            )
                        };
                    }
                }
            }
            if !self.hkey.is_invalid() {
                // SAFETY: 释放注册表句柄。
                let _ = unsafe { RegCloseKey(self.hkey) };
            }
            for (key, val) in &self.saved_env {
                // SAFETY: 恢复测试前的环境变量状态。
                unsafe {
                    if let Some(v) = val {
                        std::env::set_var(key, v);
                    } else {
                        std::env::remove_var(key);
                    }
                }
            }
        }
    }

    let guard = WinInetRestoreGuard::capture_and_open();

    // 启动本地回环代理桩，用于验证 reqwest system-proxy 自动跟随 WinINET 注册表代理
    let intercepted = Arc::new(Mutex::new(Vec::<String>::new()));
    let intercepted_clone = Arc::clone(&intercepted);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback proxy");
    let proxy_port = proxy_listener.local_addr().expect("proxy addr").port();
    let proxy_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = proxy_listener.accept() {
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]);
            let req_line = text.lines().next().unwrap_or_default().to_string();
            intercepted_clone.lock().expect("lock").push(req_line);
            let body = "wininet-system-proxy-intercepted";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let proxy_addr = format!("127.0.0.1:{proxy_port}");
    let pac_url = format!("http://127.0.0.1:{proxy_port}/proxy.pac");
    guard.set_dword("ProxyEnable", 1);
    guard.set_string("ProxyServer", &proxy_addr);
    guard.set_string("ProxyOverride", "localhost;127.0.0.1;<local>");
    guard.set_string("AutoConfigURL", &pac_url);

    // 1. 验证 detect_system_proxy 真实读取 WinINET 注册表与 PAC
    let detected = detect_system_proxy();
    assert!(detected.has_any_proxy());
    assert_eq!(
        detected.http_proxy.as_deref(),
        Some(format!("http://{proxy_addr}/").as_str())
    );
    assert_eq!(
        detected.https_proxy.as_deref(),
        Some(format!("http://{proxy_addr}/").as_str())
    );
    assert_eq!(
        detected.no_proxy.as_deref(),
        Some("localhost,127.0.0.1,<local>")
    );
    assert_eq!(detected.auto_config_url.as_deref(), Some(pac_url.as_str()));

    let summary = format_detected_system_proxy(&detected);
    assert!(summary.contains("PAC="));
    assert!(summary.contains("PAC scripts are not evaluated automatically"));

    // 2. 验证 ProxyMode::Auto 下 reqwest system-proxy 真实走 WinINET 注册表代理并被回环桩拦截
    let mut profile = SharedNetworkProfile::default();
    profile.proxy.mode = ProxyMode::Auto;
    profile.mirror_rules.clear();
    let client =
        MirrorHttpClient::new(profile, "unbound-updater-wininet-test/0.1").expect("build client");
    let resp = client
        .get_bytes(
            "http://wininet-e2e-check.invalid/probe",
            &MirrorRequestOptions::default(),
            None,
        )
        .expect("request via Windows system proxy must be intercepted by loopback stub");
    proxy_handle.join().expect("proxy thread");

    assert_eq!(resp.bytes, b"wininet-system-proxy-intercepted");
    let seen = intercepted.lock().expect("lock");
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("http://wininet-e2e-check.invalid/probe"));

    eprintln!(
        "[WININET_E2E_OK] detected_summary=\"{summary}\" intercepted_request=\"{}\"",
        seen[0]
    );
    drop(guard);
}
