//! 基于纯标准库 `std::net::TcpListener` 的零新增依赖可控故障注入 HTTP/1.1 服务器。
//!
//! 支持按连接唯一 ID 追踪、并发峰值统计、单连接令牌桶限速、请求头快照、
//! Range 解析、Chunked 编码、截断 EOF 与主动断连故障注入。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 服务端记录的单条 HTTP 请求快照。
#[derive(Debug, Clone)]
#[expect(
    dead_code,
    reason = "diagnostic snapshot fields retained for future assertions"
)]
pub struct RecordedRequest {
    /// 全局请求序号（从 0 递增）。
    pub seq: usize,
    /// 服务端分配的唯一 TCP 连接 ID。
    pub conn_id: u64,
    /// 当前 TCP 连接上的请求序号（从 0 递增）。
    pub conn_req_index: usize,
    /// HTTP 方法（如 `GET` / `HEAD`）。
    pub method: String,
    /// 原始请求目标路径（含 query 字符串）。
    pub path: String,
    /// 全部请求头（键统一转为小写）。
    pub headers: HashMap<String, String>,
    /// 解析后的 `Range: bytes=start-end` 区间。
    pub range: Option<(Option<u64>, Option<u64>)>,
}

/// 传给故障注入处理器回调的上下文。
#[derive(Debug, Clone)]
#[expect(dead_code, reason = "handler context fields retained for fault rules")]
pub struct HandlerContext {
    pub seq: usize,
    pub conn_id: u64,
    pub conn_req_index: usize,
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub range: Option<(Option<u64>, Option<u64>)>,
}

/// 响应体发送模式。
#[derive(Debug, Clone)]
pub enum ResponseBody {
    /// 固定长度字节体。
    Fixed(Vec<u8>),
    /// `Transfer-Encoding: chunked` 流式分块（无 `Content-Length`）。
    Chunked { data: Vec<u8>, chunk_size: usize },
    /// 声明 `Content-Length: declared_len` 但只发送 `send_bytes` 后提前断连。
    Truncated {
        declared_len: usize,
        send_bytes: Vec<u8>,
    },
}

/// 可控 HTTP/1.1 故障注入响应描述符。
#[derive(Debug, Clone)]
pub struct FaultResponse {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: ResponseBody,
    /// 单连接字节速率限制（字节/秒）；`None` 表示不限速。
    pub rate_limit_bps: Option<u64>,
    /// 每次写入 socket 的块大小（字节）。
    pub write_chunk_size: usize,
    /// 发送完本响应后是否主动关闭 TCP 连接。
    pub close_after: bool,
    /// 读取完请求头后立即断开连接（不返回任何 HTTP 响应头）。
    pub drop_before_headers: bool,
}

impl FaultResponse {
    pub fn ok_bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: Vec::new(),
            body: ResponseBody::Fixed(body),
            rate_limit_bps: None,
            write_chunk_size: 16 * 1024,
            close_after: false,
            drop_before_headers: false,
        }
    }

    pub fn partial_bytes(body: Vec<u8>, start: u64, end: u64, total: u64) -> Self {
        Self {
            status: 206,
            reason: "Partial Content",
            headers: vec![(
                "Content-Range".to_string(),
                format!("bytes {start}-{end}/{total}"),
            )],
            body: ResponseBody::Fixed(body),
            rate_limit_bps: None,
            write_chunk_size: 16 * 1024,
            close_after: false,
            drop_before_headers: false,
        }
    }

    pub fn status_empty(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: ResponseBody::Fixed(Vec::new()),
            rate_limit_bps: None,
            write_chunk_size: 16 * 1024,
            close_after: false,
            drop_before_headers: false,
        }
    }

    pub fn drop_connection() -> Self {
        Self {
            status: 0,
            reason: "",
            headers: Vec::new(),
            body: ResponseBody::Fixed(Vec::new()),
            rate_limit_bps: None,
            write_chunk_size: 0,
            close_after: true,
            drop_before_headers: true,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_rate_limit_bps(mut self, bps: u64) -> Self {
        self.rate_limit_bps = Some(bps);
        self
    }

    pub fn with_write_chunk_size(mut self, chunk_size: usize) -> Self {
        self.write_chunk_size = chunk_size.max(1);
        self
    }

    #[expect(
        dead_code,
        reason = "helper builder retained for fault injection tests"
    )]
    pub fn with_close_after(mut self, close_after: bool) -> Self {
        self.close_after = close_after;
        self
    }
}

type HandlerFn = Arc<dyn Fn(&HandlerContext) -> FaultResponse + Send + Sync>;

/// 服务端运行期间累积的可观测指标与请求快照。
#[derive(Debug, Default)]
pub struct ServerMetrics {
    next_seq: AtomicUsize,
    next_conn_id: AtomicU64,
    active_connections: AtomicUsize,
    peak_active_connections: AtomicUsize,
    unique_conn_ids: Mutex<HashSet<u64>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl ServerMetrics {
    fn alloc_conn_id(&self) -> u64 {
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut set) = self.unique_conn_ids.lock() {
            set.insert(id);
        }
        id
    }

    fn alloc_seq(&self) -> usize {
        self.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn enter_active_request(&self) -> ActiveRequestGuard<'_> {
        let cur = self.active_connections.fetch_add(1, Ordering::SeqCst) + 1;
        let mut prev = self.peak_active_connections.load(Ordering::SeqCst);
        while cur > prev {
            match self.peak_active_connections.compare_exchange_weak(
                prev,
                cur,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        ActiveRequestGuard { metrics: self }
    }

    fn record_request(&self, req: RecordedRequest) {
        if let Ok(mut list) = self.requests.lock() {
            list.push(req);
        }
    }

    /// 获取全部已记录请求快照的拷贝。
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().map(|v| v.clone()).unwrap_or_default()
    }

    /// 获取服务端观测到的唯一 TCP 连接总数。
    pub fn unique_connection_count(&self) -> usize {
        self.unique_conn_ids.lock().map(|s| s.len()).unwrap_or(0)
    }

    /// 获取服务端观测到的并发在途请求峰值。
    pub fn peak_active_connections(&self) -> usize {
        self.peak_active_connections.load(Ordering::SeqCst)
    }
}

struct ActiveRequestGuard<'a> {
    metrics: &'a ServerMetrics,
}

impl Drop for ActiveRequestGuard<'_> {
    fn drop(&mut self) {
        self.metrics
            .active_connections
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// 可控本地回环 HTTP/1.1 故障注入服务器。
pub struct FaultInjectionServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    metrics: Arc<ServerMetrics>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FaultInjectionServer {
    /// 绑定 `127.0.0.1:0` 并启动故障注入服务。
    pub fn start(
        handler: impl Fn(&HandlerContext) -> FaultResponse + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fault server");
        let port = listener
            .local_addr()
            .expect("fault server local addr")
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let metrics = Arc::new(ServerMetrics::default());
        let handler: HandlerFn = Arc::new(handler);

        let shutdown_bg = Arc::clone(&shutdown);
        let metrics_bg = Arc::clone(&metrics);
        let accept_thread = thread::spawn(move || {
            let mut workers = Vec::<JoinHandle<()>>::new();
            for incoming in listener.incoming() {
                if shutdown_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                if shutdown_bg.load(Ordering::SeqCst) {
                    break;
                }
                let conn_id = metrics_bg.alloc_conn_id();
                let metrics_conn = Arc::clone(&metrics_bg);
                let handler_conn = Arc::clone(&handler);
                let shutdown_conn = Arc::clone(&shutdown_bg);
                let jh = thread::spawn(move || {
                    handle_connection(stream, conn_id, metrics_conn, handler_conn, shutdown_conn);
                });
                workers.push(jh);
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            port,
            shutdown,
            metrics,
            accept_thread: Some(accept_thread),
        }
    }

    pub fn url(&self, path: &str) -> String {
        let normalized = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        format!("http://127.0.0.1:{}{normalized}", self.port)
    }

    pub fn metrics(&self) -> &ServerMetrics {
        &self.metrics
    }
}

impl Drop for FaultInjectionServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(jh) = self.accept_thread.take() {
            let _ = jh.join();
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    conn_id: u64,
    metrics: Arc<ServerMetrics>,
    handler: HandlerFn,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    let mut conn_req_index = 0usize;

    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = request_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let mut parts = trimmed.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let path = parts.next().unwrap_or("/").to_string();

        let mut headers = HashMap::<String, String>::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let h = line.trim_end_matches(['\r', '\n']);
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        // 若请求带 Content-Length，先消费请求体以保持 HTTP/1.1 keep-alive 同步。
        if let Some(len) = headers
            .get("content-length")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            let mut discard = vec![0u8; len];
            if reader.read_exact(&mut discard).is_err() {
                break;
            }
        }

        let range = headers.get("range").and_then(|v| parse_range_header(v));
        let seq = metrics.alloc_seq();
        let _active_guard = metrics.enter_active_request();

        metrics.record_request(RecordedRequest {
            seq,
            conn_id,
            conn_req_index,
            method: method.clone(),
            path: path.clone(),
            headers: headers.clone(),
            range,
        });

        let client_wants_close = headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));

        let ctx = HandlerContext {
            seq,
            conn_id,
            conn_req_index,
            method: method.clone(),
            path,
            headers,
            range,
        };
        conn_req_index += 1;

        let resp = handler(&ctx);
        if resp.drop_before_headers {
            drop(write_stream);
            break;
        }

        let close_conn = resp.close_after || client_wants_close;
        let is_head = method.eq_ignore_ascii_case("HEAD");
        let write_ok =
            write_fault_response(&mut write_stream, &resp, is_head, close_conn, &shutdown);
        if !write_ok || close_conn {
            break;
        }
    }
}

fn write_fault_response(
    stream: &mut TcpStream,
    resp: &FaultResponse,
    is_head: bool,
    close_conn: bool,
    shutdown: &AtomicBool,
) -> bool {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
    let mut has_connection = false;
    let mut has_content_length = false;
    let mut has_transfer_encoding = false;

    for (k, v) in &resp.headers {
        let lower = k.to_ascii_lowercase();
        if lower == "connection" {
            has_connection = true;
        } else if lower == "content-length" {
            has_content_length = true;
        } else if lower == "transfer-encoding" {
            has_transfer_encoding = true;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }

    match &resp.body {
        ResponseBody::Fixed(data) => {
            if !has_content_length && !has_transfer_encoding {
                head.push_str(&format!("Content-Length: {}\r\n", data.len()));
            }
        }
        ResponseBody::Chunked { .. } => {
            if !has_transfer_encoding {
                head.push_str("Transfer-Encoding: chunked\r\n");
            }
        }
        ResponseBody::Truncated { declared_len, .. } => {
            if !has_content_length {
                head.push_str(&format!("Content-Length: {declared_len}\r\n"));
            }
        }
    }

    if !has_connection {
        head.push_str(if close_conn {
            "Connection: close\r\n"
        } else {
            "Connection: keep-alive\r\n"
        });
    }
    head.push_str("\r\n");

    if stream.write_all(head.as_bytes()).is_err() {
        return false;
    }
    if is_head {
        return stream.flush().is_ok();
    }

    let ok = match &resp.body {
        ResponseBody::Fixed(data) => write_paced(
            stream,
            data,
            resp.write_chunk_size,
            resp.rate_limit_bps,
            shutdown,
        ),
        ResponseBody::Chunked { data, chunk_size } => {
            let step = (*chunk_size).max(1);
            let mut ok = true;
            for piece in data.chunks(step) {
                let prefix = format!("{:x}\r\n", piece.len());
                if stream.write_all(prefix.as_bytes()).is_err()
                    || !write_paced(
                        stream,
                        piece,
                        resp.write_chunk_size,
                        resp.rate_limit_bps,
                        shutdown,
                    )
                    || stream.write_all(b"\r\n").is_err()
                {
                    ok = false;
                    break;
                }
            }
            if ok && stream.write_all(b"0\r\n\r\n").is_err() {
                ok = false;
            }
            ok
        }
        ResponseBody::Truncated { send_bytes, .. } => {
            let _ = write_paced(
                stream,
                send_bytes,
                resp.write_chunk_size,
                resp.rate_limit_bps,
                shutdown,
            );
            let _ = stream.flush();
            // 强制返回 false 以立即断开连接，制造截断 EOF。
            false
        }
    };
    if ok { stream.flush().is_ok() } else { false }
}

/// 按单连接速率上限分块写出响应字节。
fn write_paced(
    stream: &mut TcpStream,
    data: &[u8],
    chunk_size: usize,
    rate_limit_bps: Option<u64>,
    shutdown: &AtomicBool,
) -> bool {
    let step = chunk_size.max(1);
    let started = Instant::now();
    let mut sent = 0u64;

    for chunk in data.chunks(step) {
        if shutdown.load(Ordering::SeqCst) {
            return false;
        }
        if stream.write_all(chunk).is_err() {
            return false;
        }
        sent += chunk.len() as u64;
        if let Some(bps) = rate_limit_bps.filter(|&b| b > 0) {
            let expected = Duration::from_secs_f64(sent as f64 / bps as f64);
            let elapsed = started.elapsed();
            if expected > elapsed {
                let wait = expected - elapsed;
                let deadline = Instant::now() + wait;
                while Instant::now() < deadline {
                    if shutdown.load(Ordering::SeqCst) {
                        return false;
                    }
                    let remain = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(remain.min(Duration::from_millis(10)));
                }
            }
        }
    }
    true
}

/// 解析 HTTP `Range: bytes=start-end` 请求头。
pub fn parse_range_header(raw: &str) -> Option<(Option<u64>, Option<u64>)> {
    let value = raw.trim();
    let spec = value.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s, e) = first.split_once('-')?;
    let start = if s.is_empty() {
        None
    } else {
        Some(s.parse::<u64>().ok()?)
    };
    let end = if e.is_empty() {
        None
    } else {
        Some(e.parse::<u64>().ok()?)
    };
    Some((start, end))
}

/// 基于 `range` 请求头生成标准 `206 Partial Content` 或完整 `200 OK` 响应。
pub fn serve_bytes_with_range(
    ctx: &HandlerContext,
    payload: &[u8],
    etag: Option<&str>,
) -> FaultResponse {
    let total = payload.len() as u64;
    let mut resp = if let Some((start_opt, end_opt)) = ctx.range {
        if total == 0 {
            FaultResponse::status_empty(416, "Range Not Satisfiable")
                .with_header("Content-Range", "bytes */0")
        } else {
            let start = start_opt.unwrap_or(0);
            let end = end_opt.unwrap_or(total - 1).min(total - 1);
            if start >= total || start > end {
                FaultResponse::status_empty(416, "Range Not Satisfiable")
                    .with_header("Content-Range", format!("bytes */{total}"))
            } else {
                let slice = payload[start as usize..=end as usize].to_vec();
                FaultResponse::partial_bytes(slice, start, end, total)
                    .with_header("Accept-Ranges", "bytes")
            }
        }
    } else {
        FaultResponse::ok_bytes(payload.to_vec()).with_header("Accept-Ranges", "bytes")
    };
    if let Some(tag) = etag {
        resp = resp.with_header("ETag", tag);
    }
    resp
}

/// 生成确定性测试载荷（任意偏移或字节错位都会导致 SHA-256 校验失败）。
pub fn make_payload(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    for byte in &mut out {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *byte = (x & 0xFF) as u8;
    }
    out
}

/// 纯标准库实现的 SHA-256（FIPS 180-4），返回小写十六进制摘要。
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _remainder) = msg.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

/// 独立临时测试目录守卫（退出作用域自动清理）。
pub struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
