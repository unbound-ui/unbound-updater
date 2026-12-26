use std::env;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{UpdaterError, UpdaterResult};

pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 300;

pub const FORCED_LOOPBACK_NO_PROXY: &[&str] = &["localhost", "127.0.0.1", "::1", ".localhost"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    Auto,
    Manual,
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyProtocol {
    #[default]
    Http,
    Https,
    Socks5,
}

impl ProxyProtocol {
    #[must_use]
    pub const fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5h",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProxyAuth {
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl ProxyAuth {
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: Some(password.into()),
        }
    }

    #[must_use]
    pub fn redacted_clone(&self) -> Self {
        Self {
            username: self.username.clone(),
            password: None,
        }
    }

    #[must_use]
    pub fn has_credentials(&self) -> bool {
        !self.username.trim().is_empty()
    }
}

impl fmt::Debug for ProxyAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyAuth")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl fmt::Display for ProxyAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.username.is_empty() {
            f.write_str("<anonymous>")
        } else if self.password.is_some() {
            write!(f, "{}:[REDACTED]", self.username)
        } else {
            f.write_str(&self.username)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualProxyEndpoint {
    #[serde(default)]
    pub protocol: ProxyProtocol,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<ProxyAuth>,
}

const fn default_proxy_port() -> u16 {
    7890
}

impl Default for ManualProxyEndpoint {
    fn default() -> Self {
        Self {
            protocol: ProxyProtocol::Http,
            host: String::new(),
            port: default_proxy_port(),
            auth: None,
        }
    }
}

impl ManualProxyEndpoint {
    #[must_use]
    pub fn split_host_port(raw: &str) -> Option<(String, u16)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            let (ipv6, port_part) = rest.split_once("]:")?;
            let port = port_part.trim().parse::<u16>().ok()?;
            return Some((ipv6.trim().to_string(), port));
        }
        let (host, port_part) = trimmed.rsplit_once(':')?;
        if host.contains(':') || host.trim().is_empty() {
            return None;
        }
        let port = port_part.trim().parse::<u16>().ok()?;
        Some((host.trim().to_string(), port))
    }

    pub fn base_url(&self) -> UpdaterResult<String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err(UpdaterError::InvalidConfig(String::from(
                "manual proxy host cannot be empty",
            )));
        }
        if self.port == 0 {
            return Err(UpdaterError::InvalidConfig(String::from(
                "manual proxy port must be in 1..=65535",
            )));
        }
        let formatted_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Ok(format!(
            "{}://{}:{}",
            self.protocol.scheme(),
            formatted_host,
            self.port
        ))
    }

    #[must_use]
    pub fn redacted_display(&self) -> String {
        let host = self.host.trim();
        if host.is_empty() {
            return String::from("<unconfigured>");
        }
        let formatted_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        match &self.auth {
            Some(auth) if auth.has_credentials() => format!(
                "{}://{}@{}:{}",
                self.protocol.scheme(),
                auth,
                formatted_host,
                self.port
            ),
            _ => format!(
                "{}://{}:{}",
                self.protocol.scheme(),
                formatted_host,
                self.port
            ),
        }
    }

    #[must_use]
    pub fn redacted_clone(&self) -> Self {
        Self {
            protocol: self.protocol,
            host: self.host.clone(),
            port: self.port,
            auth: self.auth.as_ref().map(ProxyAuth::redacted_clone),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
    #[serde(default)]
    pub manual: ManualProxyEndpoint,
    #[serde(default)]
    pub no_proxy: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

const fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

impl Default for NetworkProxyConfig {
    fn default() -> Self {
        Self {
            mode: ProxyMode::Auto,
            manual: ManualProxyEndpoint::default(),
            no_proxy: Vec::new(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl NetworkProxyConfig {
    #[must_use]
    pub fn clamped_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
    }

    #[must_use]
    pub fn effective_no_proxy_string(&self) -> String {
        let mut entries: Vec<String> = FORCED_LOOPBACK_NO_PROXY
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for item in &self.no_proxy {
            let trimmed = item.trim();
            if !trimmed.is_empty() && !entries.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
                entries.push(trimmed.to_string());
            }
        }
        entries.join(",")
    }

    #[must_use]
    pub fn should_bypass_proxy(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let normalized = host.trim_matches(['[', ']']).to_ascii_lowercase();
        if is_loopback_host(&normalized) {
            return true;
        }
        for rule in &self.no_proxy {
            let pattern = rule.trim().to_ascii_lowercase();
            if pattern.is_empty() {
                continue;
            }
            if pattern == "*" {
                return true;
            }
            let suffix = pattern.trim_start_matches('*');
            if let Some(domain) = suffix.strip_prefix('.') {
                if normalized == domain || normalized.ends_with(&format!(".{domain}")) {
                    return true;
                }
            } else if normalized == suffix {
                return true;
            }
        }
        false
    }

    #[must_use]
    pub fn redacted_clone(&self) -> Self {
        Self {
            mode: self.mode,
            manual: self.manual.redacted_clone(),
            no_proxy: self.no_proxy.clone(),
            timeout_secs: self.timeout_secs,
        }
    }

    #[must_use]
    pub fn redacted_summary(&self) -> String {
        match self.mode {
            ProxyMode::Auto => format!("auto (timeout={}s)", self.clamped_timeout().as_secs()),
            ProxyMode::Direct => format!("direct (timeout={}s)", self.clamped_timeout().as_secs()),
            ProxyMode::Manual => format!(
                "manual {} (timeout={}s, no_proxy={})",
                self.manual.redacted_display(),
                self.clamped_timeout().as_secs(),
                self.no_proxy.len()
            ),
        }
    }

    pub fn validate(&self) -> UpdaterResult<()> {
        if self.mode == ProxyMode::Manual {
            let _ = self.manual.base_url()?;
        }
        Ok(())
    }
}

#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    lower == "localhost"
        || lower == "127.0.0.1"
        || lower == "::1"
        || lower.ends_with(".localhost")
        || lower.starts_with("127.")
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DetectedSystemProxy {
    pub https_proxy: Option<String>,
    pub http_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub auto_config_url: Option<String>,
}

impl DetectedSystemProxy {
    #[must_use]
    pub fn has_any_proxy(&self) -> bool {
        self.https_proxy.is_some()
            || self.http_proxy.is_some()
            || self.all_proxy.is_some()
            || self.auto_config_url.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WinInetProxySettings {
    pub proxy_enable: u32,
    pub proxy_server: Option<String>,
    pub proxy_override: Option<String>,
    pub auto_config_url: Option<String>,
}

#[must_use]
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("REDACTED"));
        }
        return parsed.to_string();
    }
    if let Some((_, right)) = trimmed.rsplit_once('@') {
        return format!("[REDACTED]@{right}");
    }
    trimmed.to_string()
}

fn normalize_wininet_endpoint(raw: &str, default_scheme: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("{default_scheme}://{trimmed}")
    };
    let redacted = redact_proxy_url(&with_scheme);
    if redacted.is_empty() {
        None
    } else {
        Some(redacted)
    }
}

fn normalize_wininet_proxy_override(raw: &str) -> Option<String> {
    let entries: Vec<&str> = raw
        .split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if entries.is_empty() {
        None
    } else {
        Some(entries.join(","))
    }
}

#[must_use]
pub fn parse_wininet_proxy_settings(settings: &WinInetProxySettings) -> DetectedSystemProxy {
    let mut detected = DetectedSystemProxy {
        auto_config_url: settings
            .auto_config_url
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .map(redact_proxy_url)
            .filter(|v| !v.is_empty()),
        ..DetectedSystemProxy::default()
    };

    if settings.proxy_enable == 0 {
        return detected;
    }

    if let Some(raw_override) = settings.proxy_override.as_deref() {
        detected.no_proxy = normalize_wininet_proxy_override(raw_override);
    }

    let Some(raw_server) = settings
        .proxy_server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return detected;
    };

    if raw_server.contains('=') {
        for segment in raw_server.split(';') {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((proto, addr)) = trimmed.split_once('=') else {
                continue;
            };
            let proto_lower = proto.trim().to_ascii_lowercase();
            match proto_lower.as_str() {
                "http" => {
                    detected.http_proxy = normalize_wininet_endpoint(addr, "http");
                }
                "https" => {
                    detected.https_proxy = normalize_wininet_endpoint(addr, "http");
                }
                "socks" | "socks4" | "socks5" | "socks5h" => {
                    detected.all_proxy = normalize_wininet_endpoint(addr, "socks5h");
                }
                _ => {}
            }
        }
    } else {
        let lower = raw_server.to_ascii_lowercase();
        if lower.starts_with("socks") {
            detected.all_proxy = normalize_wininet_endpoint(raw_server, "socks5h");
        } else {
            let endpoint = normalize_wininet_endpoint(raw_server, "http");
            detected.http_proxy.clone_from(&endpoint);
            detected.https_proxy = endpoint;
        }
    }

    detected
}

#[cfg(windows)]
mod wininet_registry {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    use super::WinInetProxySettings;

    const INTERNET_SETTINGS_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 仅在有效句柄上调用一次 `RegCloseKey`，对象销毁后不再使用。
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn encode_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query_reg_dword(hkey: HKEY, name: &str) -> Option<u32> {
        let wide_name = encode_wide_nul(name);
        let mut value_type = REG_VALUE_TYPE(0);
        let mut data: u32 = 0;
        let mut data_len = std::mem::size_of::<u32>() as u32;
        // SAFETY: 传入以 NUL 结尾的 UTF-16 名称指针以及大小匹配的 `u32` 输出缓冲区。
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut value_type),
                Some((&mut data as *mut u32).cast::<u8>()),
                Some(&mut data_len),
            )
        };
        if status == ERROR_SUCCESS
            && value_type == REG_DWORD
            && data_len == std::mem::size_of::<u32>() as u32
        {
            Some(data)
        } else {
            None
        }
    }

    fn query_reg_string(hkey: HKEY, name: &str) -> Option<String> {
        let wide_name = encode_wide_nul(name);
        let mut value_type = REG_VALUE_TYPE(0);
        let mut byte_len: u32 = 0;
        // SAFETY: 首次调用仅查询值类型与所需字节长度，不写入缓冲区。
        let probe_status = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut byte_len),
            )
        };
        if probe_status != ERROR_SUCCESS
            || (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
            || byte_len == 0
        {
            return None;
        }

        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_bytes = (buf.len() * 2) as u32;
        // SAFETY: 缓冲区长度按字节对齐且不小于首次探测到的 `byte_len`。
        let read_status = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut actual_bytes),
            )
        };
        if read_status != ERROR_SUCCESS {
            return None;
        }

        let valid_u16 = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_u16];
        let trimmed_end = slice
            .iter()
            .rposition(|&ch| ch != 0)
            .map_or(0, |idx| idx + 1);
        let decoded = String::from_utf16_lossy(&slice[..trimmed_end]);
        let trimmed = decoded.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    pub(super) fn read_wininet_proxy_settings() -> Option<WinInetProxySettings> {
        let subkey_wide = encode_wide_nul(INTERNET_SETTINGS_SUBKEY);
        let mut raw_key = HKEY::default();
        // SAFETY: 以只读权限 `KEY_READ` 打开当前用户的 WinINET Internet Settings 子键，
        // 成功后立即交由 `RegKeyGuard` RAII 托管关闭。
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_wide.as_ptr()),
                Some(0),
                KEY_READ,
                &mut raw_key,
            )
        };
        if open_status != ERROR_SUCCESS {
            return None;
        }
        let guard = RegKeyGuard(raw_key);

        Some(WinInetProxySettings {
            proxy_enable: query_reg_dword(guard.0, "ProxyEnable").unwrap_or(0),
            proxy_server: query_reg_string(guard.0, "ProxyServer"),
            proxy_override: query_reg_string(guard.0, "ProxyOverride"),
            auto_config_url: query_reg_string(guard.0, "AutoConfigURL"),
        })
    }
}

#[must_use]
pub fn detect_system_proxy() -> DetectedSystemProxy {
    let read_first = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Ok(val) = env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(redact_proxy_url(trimmed));
                }
            }
        }
        None
    };

    let env_detected = DetectedSystemProxy {
        https_proxy: read_first(&["HTTPS_PROXY", "https_proxy"]),
        http_proxy: read_first(&["HTTP_PROXY", "http_proxy"]),
        all_proxy: read_first(&["ALL_PROXY", "all_proxy"]),
        no_proxy: env::var("NO_PROXY")
            .ok()
            .or_else(|| env::var("no_proxy").ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
        auto_config_url: None,
    };

    if env_detected.has_any_proxy() {
        return env_detected;
    }

    #[cfg(windows)]
    {
        if let Some(settings) = wininet_registry::read_wininet_proxy_settings() {
            let mut win_detected = parse_wininet_proxy_settings(&settings);
            if env_detected.no_proxy.is_some() {
                win_detected.no_proxy = env_detected.no_proxy;
            }
            return win_detected;
        }
    }

    env_detected
}

pub fn format_detected_system_proxy(detected: &DetectedSystemProxy) -> String {
    let mut parts = Vec::new();
    if let Some(ref p) = detected.https_proxy {
        parts.push(format!("HTTPS={p}"));
    }
    if let Some(ref p) = detected.http_proxy {
        parts.push(format!("HTTP={p}"));
    }
    if let Some(ref p) = detected.all_proxy {
        parts.push(format!("ALL={p}"));
    }
    if let Some(ref pac) = detected.auto_config_url {
        parts.push(format!(
            "PAC={pac} (PAC scripts are not evaluated automatically; configure a manual proxy if requests fail)"
        ));
    }
    if parts.is_empty() {
        return String::from("Direct (no system proxy detected)");
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_auth_debug_and_display_never_leak_password() {
        let auth = ProxyAuth::new("alice", "s3cr3t-p@ssw0rd");
        let debug_str = format!("{auth:?}");
        let display_str = format!("{auth}");
        assert!(!debug_str.contains("s3cr3t-p@ssw0rd"));
        assert!(debug_str.contains("[REDACTED]"));
        assert!(!display_str.contains("s3cr3t-p@ssw0rd"));
        assert!(display_str.contains("[REDACTED]"));

        let cfg = NetworkProxyConfig {
            mode: ProxyMode::Manual,
            manual: ManualProxyEndpoint {
                protocol: ProxyProtocol::Socks5,
                host: String::from("proxy.local"),
                port: 1080,
                auth: Some(auth),
            },
            no_proxy: vec![String::from("*.corp.internal")],
            timeout_secs: 45,
        };
        let cfg_debug = format!("{cfg:?}");
        assert!(!cfg_debug.contains("s3cr3t-p@ssw0rd"));
        let summary = cfg.redacted_summary();
        assert!(!summary.contains("s3cr3t-p@ssw0rd"));
        assert!(summary.contains("socks5h://"));
    }

    #[test]
    fn loopback_and_no_proxy_bypass_rules() {
        let cfg = NetworkProxyConfig {
            mode: ProxyMode::Manual,
            no_proxy: vec![
                String::from("*.internal.example"),
                String::from("exact.host"),
            ],
            ..NetworkProxyConfig::default()
        };
        assert!(cfg.should_bypass_proxy(&Url::parse("http://localhost:8080/a").unwrap()));
        assert!(cfg.should_bypass_proxy(&Url::parse("http://127.0.0.1:9999/b").unwrap()));
        assert!(cfg.should_bypass_proxy(&Url::parse("http://[::1]:8080/c").unwrap()));
        assert!(cfg.should_bypass_proxy(&Url::parse("https://api.internal.example/v1").unwrap()));
        assert!(cfg.should_bypass_proxy(&Url::parse("https://exact.host/file").unwrap()));
        assert!(!cfg.should_bypass_proxy(&Url::parse("https://public.example.org/file").unwrap()));
    }

    #[test]
    fn split_host_port_handles_ipv4_domain_and_ipv6() {
        assert_eq!(
            ManualProxyEndpoint::split_host_port("127.0.0.1:7890"),
            Some((String::from("127.0.0.1"), 7890))
        );
        assert_eq!(
            ManualProxyEndpoint::split_host_port("[::1]:1080"),
            Some((String::from("::1"), 1080))
        );
        assert_eq!(ManualProxyEndpoint::split_host_port("invalid"), None);
    }

    #[test]
    fn timeout_is_clamped_to_safe_bounds() {
        let low = NetworkProxyConfig {
            timeout_secs: 1,
            ..NetworkProxyConfig::default()
        };
        let high = NetworkProxyConfig {
            timeout_secs: 9999,
            ..NetworkProxyConfig::default()
        };
        assert_eq!(low.clamped_timeout(), Duration::from_secs(MIN_TIMEOUT_SECS));
        assert_eq!(
            high.clamped_timeout(),
            Duration::from_secs(MAX_TIMEOUT_SECS)
        );
    }

    #[test]
    fn redact_proxy_url_strips_embedded_secret() {
        let redacted = redact_proxy_url("http://user:topsecret@proxy.example.com:8080");
        assert!(!redacted.contains("topsecret"));
        assert!(redacted.contains("REDACTED"));
    }

    #[test]
    fn wininet_parser_handles_single_proxy_per_protocol_map_and_redaction() {
        let single = parse_wininet_proxy_settings(&WinInetProxySettings {
            proxy_enable: 1,
            proxy_server: Some(String::from("127.0.0.1:7890")),
            proxy_override: Some(String::from("localhost;127.0.0.1;*.corp.local;<local>")),
            auto_config_url: None,
        });
        assert!(single.has_any_proxy());
        assert_eq!(single.http_proxy.as_deref(), Some("http://127.0.0.1:7890/"));
        assert_eq!(
            single.https_proxy.as_deref(),
            Some("http://127.0.0.1:7890/")
        );
        assert_eq!(single.all_proxy, None);
        assert_eq!(
            single.no_proxy.as_deref(),
            Some("localhost,127.0.0.1,*.corp.local,<local>")
        );

        let mapped = parse_wininet_proxy_settings(&WinInetProxySettings {
            proxy_enable: 1,
            proxy_server: Some(String::from(
                "http=alice:secret1@127.0.0.1:7890;https=bob:secret2@127.0.0.1:7891;socks=carol:secret3@127.0.0.1:7892",
            )),
            proxy_override: None,
            auto_config_url: Some(String::from(
                "http://pacuser:pacpass@pac.example.local/proxy.pac",
            )),
        });
        assert!(mapped.has_any_proxy());
        assert!(
            mapped
                .http_proxy
                .as_deref()
                .is_some_and(|v| v.contains("REDACTED") && !v.contains("secret1"))
        );
        assert!(
            mapped
                .https_proxy
                .as_deref()
                .is_some_and(|v| v.contains("REDACTED") && !v.contains("secret2"))
        );
        assert!(
            mapped
                .all_proxy
                .as_deref()
                .is_some_and(|v| v.starts_with("socks5h://")
                    && v.contains("REDACTED")
                    && !v.contains("secret3"))
        );
        assert!(
            mapped
                .auto_config_url
                .as_deref()
                .is_some_and(|v| v.contains("REDACTED") && !v.contains("pacpass"))
        );
    }

    #[test]
    fn wininet_parser_ignores_disabled_manual_proxy_but_preserves_pac() {
        let pac_only = parse_wininet_proxy_settings(&WinInetProxySettings {
            proxy_enable: 0,
            proxy_server: Some(String::from("127.0.0.1:7890")),
            proxy_override: Some(String::from("<local>")),
            auto_config_url: Some(String::from("http://127.0.0.1:8080/proxy.pac")),
        });
        assert!(pac_only.has_any_proxy());
        assert_eq!(pac_only.http_proxy, None);
        assert_eq!(pac_only.https_proxy, None);
        assert_eq!(pac_only.all_proxy, None);
        assert_eq!(pac_only.no_proxy, None);
        assert_eq!(
            pac_only.auto_config_url.as_deref(),
            Some("http://127.0.0.1:8080/proxy.pac")
        );

        let formatted = crate::network::format_detected_system_proxy(&pac_only);
        assert!(formatted.contains("PAC=http://127.0.0.1:8080/proxy.pac"));
        assert!(formatted.contains("PAC scripts are not evaluated automatically"));
    }
}
