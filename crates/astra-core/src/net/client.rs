use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::config::{
    DEFAULT_USER_AGENT, HEADER_ASTRA_SLICE, PROBE_18K_MIN_PAD_LEN, is_loopback_host,
    is_port_443_or_cloudflare_url, is_trusted_static_backend_host, is_valid_dynamic_tunnel_host,
};
use crate::error::{CoreError, CoreResult};
use crate::models::{
    AppVersionsManifest, AuthLoginRequest, AuthResponse, BackgroundSyncPayload, ChannelCategory,
    CreateRoleRequest, CreateServerChannelRequest, InitialDataResponse, InvitePreview,
    LivekitTokenResponse, MessagesPage, NexusAttachment, NexusChannel, NexusMessage, NexusPoll,
    NexusServer, NexusUser, QrInitResponse, QrPollResponse, QrPollStatus, SendMessageRequest,
    ServerBanRecord, ServerInvite, ServerMember, ServerRole, TicTacToeGame, UpdateRoleRequest,
    UpdateServerChannelRequest, VerifySessionResponse, ViewOnceConsumeResponse,
    normalize_invite_code,
};
use crate::net::chunk::{
    ChunkedUploadRequest, DownloadedMedia, download_media_chunked, upload_attachment_chunked,
};
use crate::net::doh::AstraDnsResolver;
use crate::net::mirrors::{
    MirrorCandidate, MirrorDiscoveryResult, default_mirror_candidates, discover_best_mirror,
};
use crate::net::slice::{reassemble_sliced_response, try_parse_sliced_envelope};
use crate::net::tls::build_astra_tls_config;

/// Formats errors returned by password-reset endpoints so a missing route (`HTTP 404` HTML/Express
/// fallback before `server.js` is upgraded) shows a clear hint while preserving real JSON 404 messages.
pub fn format_reset_endpoint_http_error(err: &CoreError, endpoint_label: &str) -> String {
    if let CoreError::HttpStatus { status: 404, body } = err {
        let json_msg = serde_json::from_str::<Value>(body).ok().and_then(|val| {
            ["error", "message"].into_iter().find_map(|key| {
                val.get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
        });
        if let Some(msg) = json_msg {
            return msg;
        }
        return format!(
            "Функция ({endpoint_label}) ещё не развёрнута на сервере (HTTP 404). Обновите server.js."
        );
    }
    err.api_error_message()
}

#[derive(Debug, Clone)]
pub struct RawHttpResponse {
    pub status: u16,
    pub bytes: Vec<u8>,
    pub active_origin: String,
    pub via_slice: bool,
    pub retry_after: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone)]
pub enum VerifySessionStrictResult {
    Valid {
        user: Box<NexusUser>,
        user_json: String,
    },
    InvalidToken,
    Banned(String),
    TransientNetwork(String),
}

#[derive(Debug, Clone)]
struct TransportState {
    active_origin: String,
    bearer_token: Option<String>,
    route_16k_capped: bool,
    dynamic_tunnel_origin: Option<String>,
    mirror_discovered: bool,
}

pub(crate) fn contains_ban_indicator(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("заблокир") {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "ban" | "banned"))
}

pub(crate) fn is_auth_rejection_detail(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "unauthorized",
        "unauthenticated",
        "invalid token",
        "invalid_token",
        "token invalid",
        "token_invalid",
        "token expired",
        "token_expired",
        "session expired",
        "session_expired",
        "session revoked",
        "session_revoked",
        "session not found",
        "invalid session",
        "invalid_session",
        "revoked",
        "not authenticated",
        "not authorized",
        "missing auth",
        "missing token",
        "no token",
        "jwt",
        "не авториз",
        "сессия истек",
        "сессия заверш",
        "недействительный токен",
        "токен истек",
        "неверный токен",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn encode_uri_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Classifies HTTP `401`/`403` error payloads ONLY when they follow the server's JSON contract
/// (`error` / `message` / `success` / `banned`), so non-JSON captive-portal, proxy, or WAF
/// `401`/`403` responses stay retryable `CoreError::HttpStatus` instead of revoking the session.
pub(crate) fn classify_json_auth_http_error(status: u16, body: &str) -> Option<CoreError> {
    if status != 401 && status != 403 {
        return None;
    }
    let val: Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    if !(obj.contains_key("error")
        || obj.contains_key("message")
        || obj.contains_key("success")
        || obj.contains_key("banned"))
    {
        return None;
    }
    let detail = obj
        .get("error")
        .or_else(|| obj.get("message"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reason = obj
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if obj
        .get("serverScoped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || obj
            .get("dmBlocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || obj
            .get("dmPrivacy")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return None;
    }

    if obj.get("banned").and_then(|v| v.as_bool()).unwrap_or(false)
        || detail.is_some_and(contains_ban_indicator)
        || reason.is_some_and(contains_ban_indicator)
    {
        let msg = detail
            .or(reason)
            .unwrap_or("Ваш аккаунт заблокирован")
            .to_string();
        return Some(CoreError::Banned(msg));
    }

    if status == 401 {
        return Some(CoreError::Unauthorized);
    }

    if detail.is_some_and(is_auth_rejection_detail) || reason.is_some_and(is_auth_rejection_detail)
    {
        return Some(CoreError::Unauthorized);
    }
    None
}

const LOOPBACK_NO_PROXY_LIST: &str = "127.0.0.1,127.0.0.0/8,::1,localhost";
const LOOPBACK_PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(150);

fn is_loopback_origin_url(raw_url: &str) -> bool {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

fn merge_loopback_no_proxy(existing: Option<&str>) -> String {
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(list) if list.split(',').any(|entry| entry.trim() == "*") => "*".to_string(),
        Some(list) => format!("{list},{LOOPBACK_NO_PROXY_LIST}"),
        None => LOOPBACK_NO_PROXY_LIST.to_string(),
    }
}

fn normalize_env_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("http://{trimmed}"))
    }
}

fn first_env_var(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name) {
            return Some(val);
        }
    }
    None
}

fn parse_cidr_match(ip: std::net::IpAddr, cidr: &str) -> bool {
    let Some((net_s, prefix_s)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(net_ip) = net_s
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
    else {
        return false;
    };
    let Ok(prefix) = prefix_s.trim().parse::<u32>() else {
        return false;
    };
    match (ip, net_ip) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(b)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

pub(crate) fn host_matches_no_proxy(host: &str, port: Option<u16>, no_proxy: Option<&str>) -> bool {
    let clean_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if is_loopback_host(&clean_host) {
        return true;
    }
    let Some(list) = no_proxy else {
        return false;
    };
    let host_ip = clean_host.parse::<std::net::IpAddr>().ok();
    for raw_entry in list.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if entry.eq_ignore_ascii_case("<local>") {
            if !clean_host.contains('.') && host_ip.is_none() {
                return true;
            }
            continue;
        }
        if entry.contains('/') {
            if let Some(ip) = host_ip
                && parse_cidr_match(ip, entry)
            {
                return true;
            }
            continue;
        }
        let (pat_host_raw, pat_port): (&str, Option<u16>) = if let Some(rest) =
            entry.strip_prefix('[')
            && let Some((inside, after)) = rest.split_once(']')
        {
            let p = after.strip_prefix(':').and_then(|s| s.parse::<u16>().ok());
            (inside, p)
        } else if entry.parse::<std::net::IpAddr>().is_ok() {
            (entry, None)
        } else if let Some((h, p_s)) = entry.rsplit_once(':')
            && let Ok(p) = p_s.parse::<u16>()
        {
            (h, Some(p))
        } else {
            (entry, None)
        };
        if pat_port.is_some() && pat_port != port {
            continue;
        }
        let pat = pat_host_raw
            .trim()
            .strip_prefix("*.")
            .unwrap_or(pat_host_raw.trim())
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if clean_host == pat || clean_host.ends_with(&format!(".{pat}")) {
            return true;
        }
        if let (Some(ip_a), Ok(ip_b)) = (host_ip, pat.parse::<std::net::IpAddr>())
            && ip_a == ip_b
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WindowsSystemProxyConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

fn normalize_wininet_entry_url(raw: &str, default_scheme: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{default_scheme}://{trimmed}"))
    }
}

fn ipv4_wildcard_to_cidr(value: &str) -> Option<String> {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let wildcard = parts.iter().position(|part| *part == "*")?;
    if wildcard == 0 || wildcard > 3 || parts[wildcard..].iter().any(|part| *part != "*") {
        return None;
    }
    let mut octets = [0u8; 4];
    for (idx, part) in parts[..wildcard].iter().enumerate() {
        octets[idx] = part.parse::<u8>().ok()?;
    }
    Some(format!(
        "{}.{}.{}.{}/{}",
        octets[0],
        octets[1],
        octets[2],
        octets[3],
        wildcard * 8
    ))
}

pub(crate) fn normalize_windows_proxy_override(raw: &str) -> Option<String> {
    let items: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| ipv4_wildcard_to_cidr(entry).unwrap_or_else(|| entry.to_string()))
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items.join(","))
    }
}

pub(crate) fn parse_windows_wininet_proxy_settings(
    proxy_enable: u32,
    proxy_server: Option<&str>,
    proxy_override: Option<&str>,
) -> WindowsSystemProxyConfig {
    if proxy_enable == 0 {
        return WindowsSystemProxyConfig::default();
    }
    let mut cfg = WindowsSystemProxyConfig::default();
    if let Some(raw_server) = proxy_server {
        for item in raw_server
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some((scheme, authority)) = item.split_once('=') else {
                cfg.all_proxy = normalize_wininet_entry_url(item, "http");
                continue;
            };
            match scheme.trim().to_ascii_lowercase().as_str() {
                "http" => cfg.http_proxy = normalize_wininet_entry_url(authority, "http"),
                "https" => cfg.https_proxy = normalize_wininet_entry_url(authority, "http"),
                "socks" => cfg.all_proxy = normalize_wininet_entry_url(authority, "socks5"),
                _ => {}
            }
        }
    }
    cfg.no_proxy = proxy_override.and_then(normalize_windows_proxy_override);
    cfg
}

#[cfg(target_os = "windows")]
fn read_windows_system_proxy() -> Option<WindowsSystemProxyConfig> {
    let settings = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled = settings.get_u32("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server = settings.get_string("ProxyServer").ok();
    let overrides = settings.get_string("ProxyOverride").ok();
    let cfg =
        parse_windows_wininet_proxy_settings(enabled, server.as_deref(), overrides.as_deref());
    if cfg.http_proxy.is_some() || cfg.https_proxy.is_some() || cfg.all_proxy.is_some() {
        Some(cfg)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_proxy_url_for_target_with_env_and_system(
    target_url: &str,
    force_no_proxy: bool,
    is_cgi: bool,
    all_proxy: Option<&str>,
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    no_proxy: Option<&str>,
    system_proxy: Option<&WindowsSystemProxyConfig>,
) -> Option<String> {
    if force_no_proxy || is_cgi {
        return None;
    }
    let eff_env_http = http_proxy
        .and_then(normalize_env_proxy_url)
        .or_else(|| all_proxy.and_then(normalize_env_proxy_url));
    let eff_env_https = https_proxy
        .and_then(normalize_env_proxy_url)
        .or_else(|| all_proxy.and_then(normalize_env_proxy_url));
    if eff_env_http.is_some() || eff_env_https.is_some() {
        return resolve_proxy_url_for_target_with_env(
            target_url,
            force_no_proxy,
            is_cgi,
            all_proxy,
            http_proxy,
            https_proxy,
            no_proxy,
        );
    }
    if let Some(sys) = system_proxy {
        return resolve_proxy_url_for_target_with_env(
            target_url,
            force_no_proxy,
            is_cgi,
            sys.all_proxy.as_deref(),
            sys.http_proxy.as_deref(),
            sys.https_proxy.as_deref(),
            no_proxy.or(sys.no_proxy.as_deref()),
        );
    }
    None
}

pub(crate) fn resolve_proxy_url_for_target_with_env(
    target_url: &str,
    force_no_proxy: bool,
    is_cgi: bool,
    all_proxy: Option<&str>,
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    no_proxy: Option<&str>,
) -> Option<String> {
    if force_no_proxy || is_cgi {
        return None;
    }
    let parsed = url::Url::parse(target_url).ok()?;
    let host = parsed.host_str()?;
    let port = parsed.port_or_known_default();
    if host_matches_no_proxy(host, port, no_proxy) {
        return None;
    }
    match parsed.scheme() {
        "https" | "wss" => https_proxy
            .and_then(normalize_env_proxy_url)
            .or_else(|| all_proxy.and_then(normalize_env_proxy_url)),
        "http" | "ws" => http_proxy
            .and_then(normalize_env_proxy_url)
            .or_else(|| all_proxy.and_then(normalize_env_proxy_url)),
        _ => all_proxy.and_then(normalize_env_proxy_url),
    }
}

fn extract_loopback_proxy_endpoint(proxy_url: &str) -> Option<(String, u16)> {
    let normalized = normalize_env_proxy_url(proxy_url)?;
    let parsed = url::Url::parse(&normalized).ok()?;
    let raw_host = parsed.host_str()?;
    if !is_loopback_host(raw_host) {
        return None;
    }
    let clean_host = crate::config::strip_host_brackets(raw_host);
    let port = parsed.port_or_known_default().or_else(|| {
        match parsed.scheme().to_ascii_lowercase().as_str() {
            "socks" | "socks5" | "socks5h" | "socks4" | "socks4a" => Some(1080),
            "https" => Some(443),
            "http" => Some(80),
            _ => None,
        }
    })?;
    Some((clean_host, port))
}

const LOOPBACK_PROXY_CACHE_TTL: Duration = Duration::from_millis(2_500);

type LoopbackProbeCacheMap = std::collections::HashMap<(String, u16), (bool, Instant)>;

fn loopback_probe_cache() -> &'static Mutex<LoopbackProbeCacheMap> {
    static CACHE: std::sync::OnceLock<Mutex<LoopbackProbeCacheMap>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn clear_loopback_probe_cache() {
    loopback_probe_cache().lock().clear();
}

fn probe_loopback_endpoint(clean_host: &str, port: u16, timeout: Duration) -> bool {
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        let addr = std::net::SocketAddr::new(ip, port);
        return std::net::TcpStream::connect_timeout(&addr, timeout).is_ok();
    }
    let deadline = Instant::now() + timeout;
    let v4 = std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port);
    if std::net::TcpStream::connect_timeout(&v4, timeout).is_ok() {
        return true;
    }
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(15));
    let v6 = std::net::SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), port);
    std::net::TcpStream::connect_timeout(&v6, remaining).is_ok()
}

fn probe_loopback_endpoint_cached(clean_host: &str, port: u16, timeout: Duration) -> bool {
    let key = (clean_host.to_ascii_lowercase(), port);
    {
        let cache = loopback_probe_cache().lock();
        if let Some(&(ok, ts)) = cache.get(&key)
            && ts.elapsed() < LOOPBACK_PROXY_CACHE_TTL
        {
            return ok;
        }
    }
    let ok = probe_loopback_endpoint(clean_host, port, timeout);
    {
        let mut cache = loopback_probe_cache().lock();
        if cache.len() >= 64 {
            cache.retain(|_, (_, ts)| ts.elapsed() < LOOPBACK_PROXY_CACHE_TTL);
        }
        cache.insert(key, (ok, Instant::now()));
    }
    ok
}

/// Checks whether a loopback proxy (`127.0.0.1`, `127.x.x.x`, `localhost`, `::1`) accepts TCP
/// connections within `timeout` (~150 ms), reusing cached probe results for ~2.5s.
/// Returns `None` for non-loopback proxy URLs.
pub(crate) fn is_loopback_proxy_reachable(proxy_url: &str, timeout: Duration) -> Option<bool> {
    let (clean_host, port) = extract_loopback_proxy_endpoint(proxy_url)?;
    Some(probe_loopback_endpoint_cached(&clean_host, port, timeout))
}

#[derive(Debug, Clone, Default)]
struct ProxyEnvInputs {
    all_proxy: Option<String>,
    http_proxy: Option<String>,
    https_proxy: Option<String>,
    no_proxy: Option<String>,
}

impl ProxyEnvInputs {
    fn from_process_env() -> Self {
        Self {
            all_proxy: first_env_var(&["ALL_PROXY", "all_proxy"]),
            http_proxy: first_env_var(&["HTTP_PROXY", "http_proxy"]),
            https_proxy: first_env_var(&["HTTPS_PROXY", "https_proxy"]),
            no_proxy: first_env_var(&["NO_PROXY", "no_proxy"]),
        }
    }
}

#[derive(Debug, Clone)]
enum VerifiedProxyConfig {
    Direct,
    Explicit {
        http_proxy: Option<String>,
        https_proxy: Option<String>,
        no_proxy_list: String,
    },
    SystemDefault,
}

impl VerifiedProxyConfig {
    fn resolve(
        force_no_proxy: bool,
        is_cgi: bool,
        all_proxy: Option<&str>,
        http_proxy: Option<&str>,
        https_proxy: Option<&str>,
        no_proxy: Option<&str>,
        system_proxy: Option<&WindowsSystemProxyConfig>,
    ) -> Self {
        if force_no_proxy || is_cgi {
            return Self::Direct;
        }

        let mut probe_cache: Vec<((String, u16), bool)> = Vec::new();
        let mut filter_proxy = |raw_url: Option<String>,
                                source_label: &str|
         -> (Option<String>, bool) {
            let Some(url) = raw_url else {
                return (None, false);
            };
            let Some((clean_host, port)) = extract_loopback_proxy_endpoint(&url) else {
                return (Some(url), false);
            };
            let reachable = if let Some((_, cached)) = probe_cache
                .iter()
                .find(|((h, p), _)| h == &clean_host && *p == port)
            {
                *cached
            } else {
                let ok =
                    probe_loopback_endpoint_cached(&clean_host, port, LOOPBACK_PROXY_PROBE_TIMEOUT);
                if !ok {
                    tracing::warn!(
                        proxy = %url,
                        source = source_label,
                        host = %clean_host,
                        port,
                        timeout_ms = LOOPBACK_PROXY_PROBE_TIMEOUT.as_millis() as u64,
                        "Local loopback proxy is unreachable; ignoring stale proxy and connecting directly"
                    );
                }
                probe_cache.push(((clean_host, port), ok));
                ok
            };
            if reachable {
                (Some(url), false)
            } else {
                (None, true)
            }
        };

        let raw_env_http = http_proxy
            .and_then(normalize_env_proxy_url)
            .or_else(|| all_proxy.and_then(normalize_env_proxy_url));
        let raw_env_https = https_proxy
            .and_then(normalize_env_proxy_url)
            .or_else(|| all_proxy.and_then(normalize_env_proxy_url));

        if raw_env_http.is_some() || raw_env_https.is_some() {
            let (eff_http, _) = filter_proxy(raw_env_http, "HTTP_PROXY/ALL_PROXY");
            let (eff_https, _) = filter_proxy(raw_env_https, "HTTPS_PROXY/ALL_PROXY");
            if eff_http.is_none() && eff_https.is_none() {
                return Self::Direct;
            }
            return Self::Explicit {
                http_proxy: eff_http,
                https_proxy: eff_https,
                no_proxy_list: merge_loopback_no_proxy(no_proxy),
            };
        }

        if let Some(sys) = system_proxy {
            let raw_sys_http = sys
                .http_proxy
                .as_deref()
                .and_then(normalize_env_proxy_url)
                .or_else(|| sys.all_proxy.as_deref().and_then(normalize_env_proxy_url));
            let raw_sys_https = sys
                .https_proxy
                .as_deref()
                .and_then(normalize_env_proxy_url)
                .or_else(|| sys.all_proxy.as_deref().and_then(normalize_env_proxy_url));
            let (eff_http, dropped_http) = filter_proxy(raw_sys_http, "WinINET");
            let (eff_https, dropped_https) = filter_proxy(raw_sys_https, "WinINET");
            if dropped_http || dropped_https {
                if eff_http.is_none() && eff_https.is_none() {
                    return Self::Direct;
                }
                return Self::Explicit {
                    http_proxy: eff_http,
                    https_proxy: eff_https,
                    no_proxy_list: merge_loopback_no_proxy(no_proxy.or(sys.no_proxy.as_deref())),
                };
            }
        }

        Self::SystemDefault
    }

    fn from_inputs(
        force_no_proxy: bool,
        env_inputs: &ProxyEnvInputs,
        read_os_system_proxy: bool,
    ) -> Self {
        let is_cgi = std::env::var_os("REQUEST_METHOD").is_some();
        #[cfg(target_os = "windows")]
        let sys_proxy = if read_os_system_proxy {
            read_windows_system_proxy()
        } else {
            None
        };
        #[cfg(not(target_os = "windows"))]
        let sys_proxy: Option<WindowsSystemProxyConfig> = {
            let _ = read_os_system_proxy;
            None
        };

        Self::resolve(
            force_no_proxy,
            is_cgi,
            env_inputs.all_proxy.as_deref(),
            env_inputs.http_proxy.as_deref(),
            env_inputs.https_proxy.as_deref(),
            env_inputs.no_proxy.as_deref(),
            sys_proxy.as_ref(),
        )
    }

    fn apply(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        match self {
            Self::Direct => builder.no_proxy(),
            Self::Explicit {
                http_proxy,
                https_proxy,
                no_proxy_list,
            } => {
                // Replace default matching so loopback targets bypass explicit proxies even if
                // NO_PROXY is unset, and dead loopback proxies cannot be re-read from std::env.
                let mut builder = builder.no_proxy();
                let no_proxy_rule = reqwest::NoProxy::from_string(no_proxy_list);
                if let Some(u) = http_proxy
                    && let Ok(p) = reqwest::Proxy::http(u)
                {
                    builder = builder.proxy(p.no_proxy(no_proxy_rule.clone()));
                }
                if let Some(u) = https_proxy
                    && let Ok(p) = reqwest::Proxy::https(u)
                {
                    builder = builder.proxy(p.no_proxy(no_proxy_rule));
                }
                builder
            }
            Self::SystemDefault => builder,
        }
    }
}

#[cfg(test)]
fn apply_proxy_env_values(
    builder: reqwest::ClientBuilder,
    force_no_proxy: bool,
    is_cgi: bool,
    all_proxy: Option<&str>,
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    no_proxy: Option<&str>,
) -> reqwest::ClientBuilder {
    VerifiedProxyConfig::resolve(
        force_no_proxy,
        is_cgi,
        all_proxy,
        http_proxy,
        https_proxy,
        no_proxy,
        None,
    )
    .apply(builder)
}

/// Core Anti-TSPU HTTP client maintaining dual `reqwest` pools:
/// - `pooled`: keep-alive HTTP/1.1+HTTP/2 client for fast alt-TLS ports (`:8443/:2053/:9443`),
///   wrapped in `RwLock` so `on_network_changed()` can evict dead sockets on Wi-Fi <-> Cellular / VPN switches.
/// - `ephemeral`: zero-pool (`pool_max_idle_per_host(0)`, HTTP/1.1) client for `Connection: close`
///   anti-TSPU slicing, 9.2 KB/9.8 KB chunked transfers, mirror probes, and Engine.IO HTTP polling,
///   also wrapped in `RwLock` so VPN/proxy transitions take effect immediately across all requests.
#[derive(Clone)]
pub struct AstraHttpClient {
    pooled: Arc<RwLock<reqwest::Client>>,
    ephemeral: Arc<RwLock<reqwest::Client>>,
    dns_resolver: Arc<AstraDnsResolver>,
    state: Arc<RwLock<TransportState>>,
    timeout: Duration,
    force_no_proxy: bool,
    #[cfg(test)]
    test_proxy_env_override: Arc<RwLock<Option<ProxyEnvInputs>>>,
    consecutive_failures: Arc<AtomicUsize>,
    failover_threshold: Arc<AtomicUsize>,
    failover_cooldown: Arc<RwLock<Duration>>,
    failover_lock: Arc<tokio::sync::Mutex<()>>,
    last_failover_attempt: Arc<Mutex<Option<Instant>>>,
    last_voice_prewarm: Arc<Mutex<Option<Instant>>>,
    failover_candidates_override: Arc<RwLock<Option<Vec<MirrorCandidate>>>>,
    origin_changed_tx: broadcast::Sender<MirrorDiscoveryResult>,
}

impl AstraHttpClient {
    fn build_doh_client_with_proxy(proxy_cfg: &VerifiedProxyConfig) -> CoreResult<reqwest::Client> {
        let doh_tls_cfg = build_astra_tls_config(false)?;
        Ok(proxy_cfg
            .apply(
                reqwest::Client::builder()
                    .user_agent(DEFAULT_USER_AGENT)
                    .use_preconfigured_tls(doh_tls_cfg)
                    .pool_max_idle_per_host(0)
                    .http1_only()
                    .connect_timeout(Duration::from_secs(4))
                    .timeout(Duration::from_secs(5)),
            )
            .build()?)
    }

    fn build_pooled_client_with_proxy(
        dns_resolver: Arc<AstraDnsResolver>,
        proxy_cfg: &VerifiedProxyConfig,
    ) -> CoreResult<reqwest::Client> {
        let tls_cfg = build_astra_tls_config(true)?;
        Ok(proxy_cfg
            .apply(
                reqwest::Client::builder()
                    .user_agent(DEFAULT_USER_AGENT)
                    .use_preconfigured_tls(tls_cfg)
                    .dns_resolver(dns_resolver)
                    .tcp_keepalive(Duration::from_secs(30))
                    .http2_keep_alive_interval(Duration::from_secs(20))
                    .http2_keep_alive_timeout(Duration::from_secs(10))
                    .http2_keep_alive_while_idle(true)
                    .connect_timeout(Duration::from_secs(10))
                    .timeout(Duration::from_secs(20)),
            )
            .build()?)
    }

    fn build_ephemeral_client_with_proxy(
        dns_resolver: Arc<AstraDnsResolver>,
        proxy_cfg: &VerifiedProxyConfig,
    ) -> CoreResult<reqwest::Client> {
        let tls_cfg = build_astra_tls_config(true)?;
        Ok(proxy_cfg
            .apply(
                reqwest::Client::builder()
                    .user_agent(DEFAULT_USER_AGENT)
                    .use_preconfigured_tls(tls_cfg)
                    .dns_resolver(dns_resolver)
                    .pool_max_idle_per_host(0)
                    .http1_only()
                    .connect_timeout(Duration::from_secs(10))
                    .timeout(Duration::from_secs(18)),
            )
            .build()?)
    }

    fn current_proxy_env_inputs(&self) -> (ProxyEnvInputs, bool) {
        #[cfg(test)]
        if let Some(ov) = self.test_proxy_env_override.read().clone() {
            return (ov, false);
        }
        (ProxyEnvInputs::from_process_env(), true)
    }

    fn resolve_verified_proxy_config(&self, force_no_proxy: bool) -> VerifiedProxyConfig {
        let (inputs, read_os_sys) = self.current_proxy_env_inputs();
        VerifiedProxyConfig::from_inputs(force_no_proxy, &inputs, read_os_sys)
    }

    fn rebuild_http_clients(&self, force_no_proxy: bool) -> CoreResult<()> {
        let proxy_cfg = self.resolve_verified_proxy_config(force_no_proxy);
        let fresh_doh = Self::build_doh_client_with_proxy(&proxy_cfg)?;
        let fresh_pooled =
            Self::build_pooled_client_with_proxy(self.dns_resolver.clone(), &proxy_cfg)?;
        let fresh_ephemeral =
            Self::build_ephemeral_client_with_proxy(self.dns_resolver.clone(), &proxy_cfg)?;
        self.dns_resolver.set_doh_client(fresh_doh);
        *self.pooled.write() = fresh_pooled;
        *self.ephemeral.write() = fresh_ephemeral;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_test_proxy_env(
        &self,
        all_proxy: Option<&str>,
        http_proxy: Option<&str>,
        https_proxy: Option<&str>,
        no_proxy: Option<&str>,
    ) {
        clear_loopback_probe_cache();
        *self.test_proxy_env_override.write() = Some(ProxyEnvInputs {
            all_proxy: all_proxy.map(ToOwned::to_owned),
            http_proxy: http_proxy.map(ToOwned::to_owned),
            https_proxy: https_proxy.map(ToOwned::to_owned),
            no_proxy: no_proxy.map(ToOwned::to_owned),
        });
    }

    pub fn new(initial_origin: impl Into<String>) -> CoreResult<Self> {
        let origin = initial_origin.into().trim_end_matches('/').to_string();
        let force_no_proxy = is_loopback_origin_url(&origin);
        let proxy_cfg = VerifiedProxyConfig::from_inputs(
            force_no_proxy,
            &ProxyEnvInputs::from_process_env(),
            true,
        );

        let doh_client = Self::build_doh_client_with_proxy(&proxy_cfg)?;
        let dns_resolver = AstraDnsResolver::new(doh_client);
        let pooled = Self::build_pooled_client_with_proxy(dns_resolver.clone(), &proxy_cfg)?;
        let ephemeral = Self::build_ephemeral_client_with_proxy(dns_resolver.clone(), &proxy_cfg)?;

        let capped = is_port_443_or_cloudflare_url(&origin);
        let (origin_changed_tx, _) = broadcast::channel(16);
        Ok(Self {
            pooled: Arc::new(RwLock::new(pooled)),
            ephemeral: Arc::new(RwLock::new(ephemeral)),
            dns_resolver,
            state: Arc::new(RwLock::new(TransportState {
                active_origin: origin,
                bearer_token: None,
                route_16k_capped: capped,
                dynamic_tunnel_origin: None,
                mirror_discovered: false,
            })),
            timeout: Duration::from_secs(18),
            force_no_proxy,
            #[cfg(test)]
            test_proxy_env_override: Arc::new(RwLock::new(None)),
            consecutive_failures: Arc::new(AtomicUsize::new(0)),
            failover_threshold: Arc::new(AtomicUsize::new(3)),
            failover_cooldown: Arc::new(RwLock::new(Duration::from_secs(15))),
            failover_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_failover_attempt: Arc::new(Mutex::new(None)),
            last_voice_prewarm: Arc::new(Mutex::new(None)),
            failover_candidates_override: Arc::new(RwLock::new(None)),
            origin_changed_tx,
        })
    }

    /// Rebuilds both the keep-alive (`pooled`) and zero-pool (`ephemeral`) HTTP clients (plus DoH),
    /// flushes DNS cache, updates VPN DNS mode, and resets `route_16k_capped = true` (safe anti-TSPU
    /// default) on network transitions, spawning an asynchronous 18 KB probe so uncapped networks
    /// recover automatically.
    pub fn on_network_changed(&self, vpn_active: bool) -> CoreResult<()> {
        clear_loopback_probe_cache();
        self.dns_resolver.set_vpn_active(vpn_active);
        self.dns_resolver.clear_cache();
        let loopback_now =
            self.force_no_proxy || is_loopback_origin_url(&self.state.read().active_origin);
        self.rebuild_http_clients(loopback_now)?;
        let (is_loopback, origin) = {
            let mut st = self.state.write();
            let loopback = url::Url::parse(&st.active_origin)
                .ok()
                .and_then(|p| p.host_str().map(is_loopback_host))
                .unwrap_or(false);
            if !loopback {
                st.route_16k_capped = true;
            }
            (loopback, st.active_origin.clone())
        };
        if !is_loopback
            && !is_port_443_or_cloudflare_url(&origin)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let cli = self.clone();
            handle.spawn(async move {
                let _ = cli.reprobe_active_origin_16k_cap().await;
            });
        }
        Ok(())
    }

    /// Probes the active origin with `/api/ping?probe=18k` and clears `route_16k_capped`
    /// if the path passes uncompressed >=18 KB frames cleanly. Returns `Some(false)` when
    /// proven uncapped, `Some(true)` when still capped, or `None` on probe error/timeout.
    pub async fn reprobe_active_origin_16k_cap(&self) -> Option<bool> {
        let origin = self.state.read().active_origin.clone();
        if is_port_443_or_cloudflare_url(&origin) {
            return Some(true);
        }
        let probe_url = format!("{origin}/api/ping?probe=18k");
        let resp = self
            .ephemeral_client()
            .get(&probe_url)
            .header("Accept-Encoding", "identity")
            .header("Connection", "close")
            .header("Cache-Control", "no-store")
            .timeout(Duration::from_millis(3_500))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return Some(true);
        }
        let val: Value = resp.json().await.ok()?;
        let ok = val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let pad_len = val.get("pad").and_then(|v| v.as_str()).map_or(0, str::len);
        if ok && pad_len >= PROBE_18K_MIN_PAD_LEN {
            let mut st = self.state.write();
            if st.active_origin.eq_ignore_ascii_case(&origin) && st.route_16k_capped {
                st.route_16k_capped = false;
                tracing::info!(
                    %origin,
                    pad_len,
                    "Cleared route_16k_capped after successful 18 KB probe"
                );
            }
            return Some(false);
        }
        Some(true)
    }

    /// Clears the DNS cache and rebuilds both `pooled` and `ephemeral` HTTP clients on transport
    /// reconnects without forcing `route_16k_capped = true` on uncapped direct origins.
    pub fn refresh_connections_on_reconnect(&self) -> CoreResult<()> {
        clear_loopback_probe_cache();
        self.dns_resolver.clear_cache();
        let loopback_now =
            self.force_no_proxy || is_loopback_origin_url(&self.state.read().active_origin);
        self.rebuild_http_clients(loopback_now)?;
        Ok(())
    }

    pub fn pooled_client(&self) -> reqwest::Client {
        self.pooled.read().clone()
    }

    /// Passively warms DNS cache and the pooled HTTP/TLS keep-alive socket before a voice call,
    /// throttled to once per 25s and isolated from origin failure/failover counters.
    pub async fn prewarm_voice_connections(&self) {
        const VOICE_PREWARM_COOLDOWN: Duration = Duration::from_secs(25);
        {
            let mut last = self.last_voice_prewarm.lock();
            if last.is_some_and(|t| t.elapsed() < VOICE_PREWARM_COOLDOWN) {
                return;
            }
            *last = Some(Instant::now());
        }

        let started = Instant::now();
        let (origin, capped) = {
            let st = self.state.read();
            (st.active_origin.clone(), st.route_16k_capped)
        };
        let origin_host = url::Url::parse(&origin)
            .ok()
            .and_then(|u| u.host_str().map(ToOwned::to_owned));
        let origin_is_loopback = origin_host.as_deref().is_some_and(is_loopback_host);
        let will_http_ping = !capped && !is_port_443_or_cloudflare_url(&origin);

        let dns_fut = async {
            if !will_http_ping
                && let Some(ref host) = origin_host
                && !is_loopback_host(host)
            {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.dns_resolver.resolve_host(host),
                )
                .await;
            }
            if !self.force_no_proxy
                && !origin_is_loopback
                && origin_host
                    .as_deref()
                    .is_none_or(|h| !h.eq_ignore_ascii_case("arlekin.com.ru"))
            {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.dns_resolver.resolve_host("arlekin.com.ru"),
                )
                .await;
            }
        };

        let http_fut = async {
            if will_http_ping {
                let ping_url = format!("{origin}/api/ping");
                let _ = self
                    .pooled_client()
                    .get(&ping_url)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await;
            }
        };

        tokio::join!(dns_fut, http_fut);
        tracing::debug!(
            target: "astra_voice_perf",
            stage = "prewarm_voice_connections",
            origin = %origin,
            pooled = will_http_ping,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Pre-warmed voice DNS and HTTP keep-alive"
        );
    }

    pub fn ephemeral_client(&self) -> reqwest::Client {
        self.ephemeral.read().clone()
    }

    /// Builds a `reqwest::Client` with automatic redirects disabled so the updater
    /// can validate every HTTP redirect target against trusted hosts before connecting.
    pub fn build_no_redirect_client(&self, pooled: bool) -> CoreResult<reqwest::Client> {
        let tls_cfg = build_astra_tls_config(true)?;
        let loopback_now =
            self.force_no_proxy || is_loopback_origin_url(&self.state.read().active_origin);
        let proxy_cfg = self.resolve_verified_proxy_config(loopback_now);
        let mut builder = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .use_preconfigured_tls(tls_cfg)
            .dns_resolver(self.dns_resolver.clone())
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(6));
        builder = if pooled {
            builder
                .tcp_keepalive(Duration::from_secs(30))
                .http2_keep_alive_interval(Duration::from_secs(20))
                .http2_keep_alive_timeout(Duration::from_secs(10))
                .http2_keep_alive_while_idle(true)
                .timeout(Duration::from_secs(20))
        } else {
            builder
                .pool_max_idle_per_host(0)
                .http1_only()
                .timeout(Duration::from_secs(18))
        };
        Ok(proxy_cfg.apply(builder).build()?)
    }

    pub fn dns_resolver(&self) -> Arc<AstraDnsResolver> {
        self.dns_resolver.clone()
    }

    pub fn proxy_url_for(&self, target_url: &str) -> Option<String> {
        if self.force_no_proxy {
            return None;
        }
        let is_cgi = std::env::var_os("REQUEST_METHOD").is_some();
        let (inputs, read_os_sys) = self.current_proxy_env_inputs();
        #[cfg(target_os = "windows")]
        let sys_proxy = if read_os_sys {
            read_windows_system_proxy()
        } else {
            None
        };
        #[cfg(not(target_os = "windows"))]
        let sys_proxy: Option<WindowsSystemProxyConfig> = {
            let _ = read_os_sys;
            None
        };

        let candidate = resolve_proxy_url_for_target_with_env_and_system(
            target_url,
            self.force_no_proxy,
            is_cgi,
            inputs.all_proxy.as_deref(),
            inputs.http_proxy.as_deref(),
            inputs.https_proxy.as_deref(),
            inputs.no_proxy.as_deref(),
            sys_proxy.as_ref(),
        )?;
        if is_loopback_proxy_reachable(&candidate, LOOPBACK_PROXY_PROBE_TIMEOUT) == Some(false) {
            tracing::warn!(
                proxy = %candidate,
                target = %target_url,
                timeout_ms = LOOPBACK_PROXY_PROBE_TIMEOUT.as_millis() as u64,
                "Local loopback proxy is unreachable; ignoring stale proxy for target and connecting directly"
            );
            return None;
        }
        Some(candidate)
    }

    pub fn active_origin(&self) -> String {
        self.state.read().active_origin.clone()
    }

    pub fn set_active_origin(&self, origin: impl Into<String>) {
        let clean = origin.into().trim_end_matches('/').to_string();
        let mut st = self.state.write();
        st.active_origin = clean;
    }

    pub fn subscribe_origin_changes(&self) -> broadcast::Receiver<MirrorDiscoveryResult> {
        self.origin_changed_tx.subscribe()
    }

    pub fn consecutive_origin_failures(&self) -> usize {
        self.consecutive_failures.load(Ordering::Acquire)
    }

    pub fn set_failover_candidates_override(&self, candidates: Option<Vec<MirrorCandidate>>) {
        *self.failover_candidates_override.write() = candidates;
    }

    pub fn set_failover_cooldown(&self, cooldown: Duration) {
        *self.failover_cooldown.write() = cooldown;
    }

    pub fn set_failover_threshold(&self, threshold: usize) {
        self.failover_threshold
            .store(threshold.max(1), Ordering::Release);
    }

    pub fn apply_discovered_mirror(&self, res: &MirrorDiscoveryResult) {
        let clean_origin = res.origin.trim_end_matches('/').to_string();
        let origin_changed = {
            let mut st = self.state.write();
            let changed = !st.active_origin.eq_ignore_ascii_case(&clean_origin);
            st.active_origin = clean_origin.clone();
            st.route_16k_capped = res.route_16k_capped;
            st.mirror_discovered = true;
            if let Some(ref tun) = res.fallback_tunnel
                && is_trusted_fallback_tunnel_origin(tun)
            {
                st.dynamic_tunnel_origin = Some(tun.trim_end_matches('/').to_string());
            }
            changed
        };
        if origin_changed {
            let _ = self
                .rebuild_http_clients(self.force_no_proxy || is_loopback_origin_url(&clean_origin));
        }
        self.consecutive_failures.store(0, Ordering::Release);
    }

    pub fn record_origin_success(&self, ok_origin: &str) {
        if self
            .state
            .read()
            .active_origin
            .eq_ignore_ascii_case(ok_origin.trim_end_matches('/'))
        {
            self.consecutive_failures.store(0, Ordering::Release);
        }
    }

    pub fn record_origin_failure(&self, failed_origin: &str) -> usize {
        if self
            .state
            .read()
            .active_origin
            .eq_ignore_ascii_case(failed_origin.trim_end_matches('/'))
        {
            self.consecutive_failures.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.consecutive_failures.load(Ordering::Acquire)
        }
    }

    pub fn bearer_token(&self) -> Option<String> {
        self.state.read().bearer_token.clone()
    }

    pub fn set_bearer_token(&self, token: Option<String>) {
        self.state.write().bearer_token = token;
    }

    pub fn is_route_16k_capped(&self) -> bool {
        let st = self.state.read();
        st.route_16k_capped || is_port_443_or_cloudflare_url(&st.active_origin)
    }

    pub fn set_route_16k_capped(&self, capped: bool) {
        self.state.write().route_16k_capped = capped;
    }

    pub fn has_discovered_mirror(&self) -> bool {
        self.state.read().mirror_discovered
    }

    /// Runs the 2-stage `?probe=18k` -> `/api/ping` mirror race and latches the winning origin
    /// and `route_16k_capped` flag into transport state.
    pub async fn discover_and_select_mirror(
        &self,
        custom_candidates: Option<&[MirrorCandidate]>,
    ) -> CoreResult<MirrorDiscoveryResult> {
        // Adaptive timeouts tolerant of high-RTT cellular & VPN links (6.5s Stage 1, 8.5s Stage 2).
        self.discover_and_select_mirror_with_timeouts(
            custom_candidates,
            Duration::from_millis(6_500),
            Duration::from_millis(8_500),
        )
        .await
    }

    /// Fast startup mirror discovery (~4.2s worst-case across Stage 1 + Stage 2) so offline
    /// startup enters cached workspace promptly without waiting 15+ seconds on the splash screen.
    pub async fn discover_and_select_mirror_fast(
        &self,
        custom_candidates: Option<&[MirrorCandidate]>,
    ) -> CoreResult<MirrorDiscoveryResult> {
        self.discover_and_select_mirror_with_timeouts(
            custom_candidates,
            Duration::from_millis(2_200),
            Duration::from_millis(2_000),
        )
        .await
    }

    pub async fn discover_and_select_mirror_with_timeouts(
        &self,
        custom_candidates: Option<&[MirrorCandidate]>,
        stage1_timeout: Duration,
        stage2_timeout: Duration,
    ) -> CoreResult<MirrorDiscoveryResult> {
        let dynamic = self.state.read().dynamic_tunnel_origin.clone();
        let default_list = default_mirror_candidates(dynamic.as_deref());
        let list = custom_candidates.unwrap_or(&default_list);

        self.dns_resolver.clear_cache();
        let ephemeral = self.ephemeral_client();
        let res = discover_best_mirror(&ephemeral, list, stage1_timeout, stage2_timeout).await?;
        self.apply_discovered_mirror(&res);
        Ok(res)
    }

    /// Automatically switches to another live mirror after repeated active-origin network/5xx
    /// failures, serialized by `failover_lock` + cooldown and guarded against unconfigured
    /// loopback tests.
    pub async fn try_auto_failover(&self) -> CoreResult<Option<MirrorDiscoveryResult>> {
        let override_list = self.failover_candidates_override.read().clone();
        if self.force_no_proxy && override_list.is_none() {
            return Ok(None);
        }

        let _guard = self.failover_lock.lock().await;
        let threshold = self.failover_threshold.load(Ordering::Acquire).max(1);
        if self.consecutive_failures.load(Ordering::Acquire) < threshold {
            return Ok(None);
        }

        let cooldown = *self.failover_cooldown.read();
        if !cooldown.is_zero()
            && self
                .last_failover_attempt
                .lock()
                .is_some_and(|t| t.elapsed() < cooldown)
        {
            return Ok(None);
        }
        *self.last_failover_attempt.lock() = Some(Instant::now());

        let (failed_origin, dynamic) = {
            let st = self.state.read();
            (st.active_origin.clone(), st.dynamic_tunnel_origin.clone())
        };
        let mut other_candidates: Vec<MirrorCandidate> = override_list
            .unwrap_or_else(|| default_mirror_candidates(dynamic.as_deref()))
            .into_iter()
            .filter(|c| {
                !c.origin
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(&failed_origin)
            })
            .collect();
        if other_candidates.is_empty() {
            return Ok(None);
        }
        if let Some(min_stagger) = other_candidates.iter().map(|c| c.stagger_ms).min()
            && min_stagger > 0
        {
            for cand in &mut other_candidates {
                cand.stagger_ms = cand.stagger_ms.saturating_sub(min_stagger);
            }
        }

        self.dns_resolver.clear_cache();
        let ephemeral = self.ephemeral_client();
        match discover_best_mirror(
            &ephemeral,
            &other_candidates,
            Duration::from_millis(3_000),
            Duration::from_millis(3_000),
        )
        .await
        {
            Ok(res) => {
                tracing::info!(
                    from_origin = %failed_origin,
                    to_origin = %res.origin,
                    latency_ms = res.latency_ms,
                    route_16k_capped = res.route_16k_capped,
                    "Auto mirror failover switched active origin"
                );
                self.apply_discovered_mirror(&res);
                let _ = self.origin_changed_tx.send(res.clone());
                Ok(Some(res))
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    %failed_origin,
                    "Auto mirror failover found no healthy alternative mirror"
                );
                Ok(None)
            }
        }
    }

    /// Runs the 2-stage `?probe=18k` -> `/api/ping` mirror race while prioritizing an optional
    /// user-configured preferred origin (e.g., from Android's Server URL field) at tier 0.
    pub async fn discover_and_select_mirror_with_preferred(
        &self,
        preferred_origin: Option<&str>,
    ) -> CoreResult<MirrorDiscoveryResult> {
        let dynamic = self.state.read().dynamic_tunnel_origin.clone();
        let mut list = default_mirror_candidates(dynamic.as_deref());
        if let Some(pref) = preferred_origin
            .map(str::trim)
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            list.retain(|c| !c.origin.eq_ignore_ascii_case(pref));
            list.insert(
                0,
                MirrorCandidate {
                    origin: pref.to_string(),
                    stagger_ms: 0,
                },
            );
        }
        self.discover_and_select_mirror(Some(&list)).await
    }

    pub async fn request_raw_str(
        &self,
        method: &str,
        path: &str,
        body_json: Option<&str>,
        include_auth: bool,
        extra_headers: &[(String, String)],
    ) -> CoreResult<RawHttpResponse> {
        let parsed = Method::from_bytes(method.trim().to_ascii_uppercase().as_bytes())
            .map_err(|_| CoreError::InvalidArgument(format!("invalid HTTP method: {method}")))?;
        self.request_raw(parsed, path, body_json, include_auth, extra_headers)
            .await
    }

    /// Low-level Anti-TSPU HTTP request that returns `RawHttpResponse` (including `retry_after` &
    /// `content_type` headers) without converting 4xx/5xx into `CoreError::HttpStatus`, allowing
    /// FFI/mobile callers to inspect exact backend error payloads and distinguish JSON 401/403 from HTML captive portals.
    pub async fn request_raw(
        &self,
        method: Method,
        path: &str,
        body_json: Option<&str>,
        include_auth: bool,
        extra_headers: &[(String, String)],
    ) -> CoreResult<RawHttpResponse> {
        self.request_raw_with_timeout(method, path, body_json, include_auth, extra_headers, None)
            .await
    }

    async fn request_raw_with_timeout(
        &self,
        method: Method,
        path: &str,
        body_json: Option<&str>,
        include_auth: bool,
        extra_headers: &[(String, String)],
        timeout_override: Option<Duration>,
    ) -> CoreResult<RawHttpResponse> {
        let effective_timeout = timeout_override.unwrap_or(self.timeout);
        let (state_origin, token, state_capped) = {
            let st = self.state.read();
            (
                st.active_origin.clone(),
                st.bearer_token.clone(),
                st.route_16k_capped,
            )
        };
        let (url, effective_origin, use_anti_tspu, is_active_origin_req) =
            if path.starts_with("http://") || path.starts_with("https://") {
                let target_origin = url::Url::parse(path)
                    .ok()
                    .map(|u| u.origin().ascii_serialization())
                    .filter(|o| o != "null")
                    .unwrap_or_else(|| state_origin.clone());
                let matches_active = target_origin.eq_ignore_ascii_case(&state_origin);
                let capped = (matches_active && state_capped)
                    || is_port_443_or_cloudflare_url(&target_origin);
                (path.to_string(), target_origin, capped, matches_active)
            } else {
                let rel = if path.starts_with('/') {
                    path.to_string()
                } else {
                    format!("/{path}")
                };
                let capped = state_capped || is_port_443_or_cloudflare_url(&state_origin);
                (
                    format!("{state_origin}{rel}"),
                    state_origin.clone(),
                    capped,
                    true,
                )
            };

        let extra_bearer = extra_headers.iter().find_map(|(k, v)| {
            if k.trim().eq_ignore_ascii_case("authorization") {
                v.trim().split_once(' ').and_then(|(scheme, tok)| {
                    scheme
                        .eq_ignore_ascii_case("bearer")
                        .then(|| tok.trim())
                        .filter(|s| !s.is_empty())
                })
            } else {
                None
            }
        });
        let slice_bearer = if include_auth {
            token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(extra_bearer)
        } else {
            extra_bearer
        };

        let client = if use_anti_tspu {
            self.ephemeral_client()
        } else {
            self.pooled_client()
        };

        let mut req = client.request(method, &url).timeout(effective_timeout);
        if include_auth
            && let Some(ref tok) = token
            && !tok.trim().is_empty()
        {
            req = req.bearer_auth(tok);
        }
        if use_anti_tspu {
            req = req
                .header(HEADER_ASTRA_SLICE, "1")
                .header("Connection", "close");
        }
        for (k, v) in extra_headers {
            if !k.trim().is_empty() {
                req = req.header(k.trim(), v.as_str());
            }
        }
        if let Some(body) = body_json {
            req = req
                .header("Content-Type", "application/json; charset=utf-8")
                .body(body.to_string());
        }

        let outcome: CoreResult<RawHttpResponse> = async {
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let bytes = resp.bytes().await?.to_vec();
            if (200..300).contains(&status)
                && let Some(envelope) = try_parse_sliced_envelope(&bytes)
            {
                let ephemeral = self.ephemeral_client();
                let reassembled = reassemble_sliced_response(
                    &ephemeral,
                    &effective_origin,
                    slice_bearer,
                    envelope,
                    effective_timeout,
                )
                .await?;
                return Ok(RawHttpResponse {
                    status,
                    bytes: reassembled,
                    active_origin: effective_origin,
                    via_slice: true,
                    retry_after,
                    content_type,
                });
            }
            Ok(RawHttpResponse {
                status,
                bytes,
                active_origin: effective_origin,
                via_slice: false,
                retry_after,
                content_type,
            })
        }
        .await;

        if is_active_origin_req {
            if let Ok(ref raw) = outcome
                && !raw.via_slice
                && (200..300).contains(&raw.status)
                && raw.bytes.len() >= PROBE_18K_MIN_PAD_LEN
                && state_capped
                && !is_port_443_or_cloudflare_url(&raw.active_origin)
            {
                let mut st = self.state.write();
                if st.active_origin.eq_ignore_ascii_case(&raw.active_origin) && st.route_16k_capped
                {
                    st.route_16k_capped = false;
                    tracing::info!(
                        origin = %raw.active_origin,
                        bytes = raw.bytes.len(),
                        "Cleared route_16k_capped after non-sliced >=18 KB response"
                    );
                }
            }
            let failed = match &outcome {
                Ok(raw) => raw.status >= 500,
                Err(_) => true,
            };
            if failed {
                let count = self.record_origin_failure(&state_origin);
                let threshold = self.failover_threshold.load(Ordering::Acquire).max(1);
                if count >= threshold
                    && (!self.force_no_proxy || self.failover_candidates_override.read().is_some())
                    && let Ok(guard) = self.failover_lock.try_lock()
                {
                    drop(guard);
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let cli = self.clone();
                        handle.spawn(async move {
                            let _ = cli.try_auto_failover().await;
                        });
                    }
                }
            } else {
                self.record_origin_success(&state_origin);
            }
        }

        outcome
    }

    /// Sends a JSON API request with automatic Anti-TSPU slicing (`X-Astra-Slice: 1` -> 4-worker `/api/slice`).
    pub async fn request_json<T: DeserializeOwned, B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> CoreResult<T> {
        let raw = self.request_bytes(method, path, body).await?;
        serde_json::from_slice(&raw).map_err(|e| CoreError::Serialization(e.to_string()))
    }

    /// Sends a JSON API request where empty `200 OK` / `204 No Content` responses are valid and yield `T::default()`.
    pub async fn request_json_or_empty<T: DeserializeOwned + Default, B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> CoreResult<T> {
        let raw = self.request_bytes(method, path, body).await?;
        let is_empty = raw.iter().all(|b| b.is_ascii_whitespace());
        if is_empty {
            return Ok(T::default());
        }
        serde_json::from_slice(&raw).map_err(|e| CoreError::Serialization(e.to_string()))
    }

    pub async fn request_bytes<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> CoreResult<Vec<u8>> {
        self.request_bytes_with_timeout(method, path, body, None)
            .await
    }

    async fn request_bytes_with_timeout<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        timeout_override: Option<Duration>,
    ) -> CoreResult<Vec<u8>> {
        let body_json = match body {
            Some(b) => Some(serde_json::to_string(b)?),
            None => None,
        };
        let raw = self
            .request_raw_with_timeout(
                method,
                path,
                body_json.as_deref(),
                true,
                &[],
                timeout_override,
            )
            .await?;
        let status = raw.status;
        if status == 429 {
            let err_text = String::from_utf8_lossy(&raw.bytes).to_string();
            let retry_after_secs = parse_retry_after_secs(raw.retry_after.as_deref(), &err_text);
            return Err(CoreError::RateLimited {
                retry_after_secs,
                body: err_text,
            });
        }
        if status == 401 {
            // Captive-portal / middlebox protection: only emit Unauthorized on authentic Astra JSON.
            if let Ok(val) = serde_json::from_slice::<Value>(&raw.bytes)
                && let Some(obj) = val.as_object()
                && (obj.contains_key("error") || obj.contains_key("success"))
            {
                return Err(CoreError::Unauthorized);
            }
            return Err(CoreError::Network(
                "non-JSON HTTP 401 from middlebox/captive portal".into(),
            ));
        }
        if !(200..300).contains(&status) {
            let err_text = String::from_utf8_lossy(&raw.bytes).to_string();
            if status == 403 {
                if let Ok(val) = serde_json::from_slice::<Value>(&raw.bytes)
                    && let Some(obj) = val.as_object()
                {
                    let is_server_scoped = obj
                        .get("serverScoped")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !is_server_scoped
                        && (obj.get("banned").and_then(|v| v.as_bool()).unwrap_or(false)
                            || obj
                                .get("error")
                                .or_else(|| obj.get("message"))
                                .and_then(|v| v.as_str())
                                .is_some_and(contains_ban_indicator))
                    {
                        let reason = obj
                            .get("error")
                            .or_else(|| obj.get("message"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("Ваш аккаунт заблокирован")
                            .to_string();
                        return Err(CoreError::Banned(reason));
                    }
                    return Err(CoreError::HttpStatus {
                        status,
                        body: err_text,
                    });
                }
                return Err(CoreError::Network(
                    "non-JSON HTTP 403 from middlebox/WAF/captive portal".into(),
                ));
            }
            return Err(CoreError::HttpStatus {
                status,
                body: err_text,
            });
        }

        Ok(raw.bytes)
    }

    /// Strict captive-portal-safe session verification shared by `AuthManager::restore_session`
    /// and `AstraCoreHandle::verify_session`. Never treats HTML 401/403 or `200 OK {}` as invalid token!
    pub async fn verify_session_strict(&self, token: &str) -> VerifySessionStrictResult {
        self.verify_session_strict_with_timeout(token, self.timeout)
            .await
    }

    pub async fn verify_session_strict_with_timeout(
        &self,
        token: &str,
        timeout: Duration,
    ) -> VerifySessionStrictResult {
        let body = json!({ "token": token }).to_string();
        let headers = vec![("Authorization".to_string(), format!("Bearer {token}"))];
        let raw = match self
            .request_raw_with_timeout(
                Method::POST,
                "/api/auth/verify-session",
                Some(&body),
                false,
                &headers,
                Some(timeout),
            )
            .await
        {
            Ok(res) => res,
            Err(err) => {
                return VerifySessionStrictResult::TransientNetwork(err.to_string());
            }
        };

        let parsed_val: Option<Value> = serde_json::from_slice(&raw.bytes).ok();
        if raw.status == 401 || raw.status == 403 {
            let Some(obj) = parsed_val.as_ref().and_then(|v| v.as_object()) else {
                return VerifySessionStrictResult::TransientNetwork(format!(
                    "non-JSON HTTP {} from middlebox/captive portal",
                    raw.status
                ));
            };
            if obj.get("banned").and_then(|v| v.as_bool()).unwrap_or(false)
                || obj
                    .get("error")
                    .or_else(|| obj.get("message"))
                    .and_then(|v| v.as_str())
                    .is_some_and(contains_ban_indicator)
            {
                let reason = obj
                    .get("error")
                    .or_else(|| obj.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Ваш аккаунт заблокирован")
                    .to_string();
                return VerifySessionStrictResult::Banned(reason);
            }
            if obj.contains_key("error") || obj.contains_key("success") {
                return VerifySessionStrictResult::InvalidToken;
            }
            return VerifySessionStrictResult::TransientNetwork(format!(
                "unexpected HTTP {} response",
                raw.status
            ));
        }
        if !(200..300).contains(&raw.status) {
            return VerifySessionStrictResult::TransientNetwork(format!("HTTP {}", raw.status));
        }
        let Some(obj) = parsed_val.as_ref().and_then(|v| v.as_object()) else {
            return VerifySessionStrictResult::TransientNetwork(
                "invalid JSON from verify-session".to_string(),
            );
        };
        if obj.get("banned").and_then(|v| v.as_bool()).unwrap_or(false) {
            let reason = obj
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Ваш аккаунт заблокирован")
                .to_string();
            return VerifySessionStrictResult::Banned(reason);
        }
        let success = obj
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if success && let Some(user_val) = obj.get("user") {
            match serde_json::from_value::<NexusUser>(user_val.clone()) {
                Ok(user) if !user.id.trim().is_empty() => {
                    if let Ok(user_json) = serde_json::to_string(user_val) {
                        return VerifySessionStrictResult::Valid {
                            user: Box::new(user),
                            user_json,
                        };
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    return VerifySessionStrictResult::TransientNetwork(format!(
                        "failed to parse verify-session user payload: {err}"
                    ));
                }
            }
        }
        if obj.contains_key("success") {
            return VerifySessionStrictResult::InvalidToken;
        }
        VerifySessionStrictResult::TransientNetwork(
            "incomplete verify-session payload (missing success/user)".to_string(),
        )
    }

    fn parse_auth_response(
        &self,
        status: u16,
        bytes: &[u8],
        require_token_on_success: bool,
        map_401_unauthorized: bool,
    ) -> CoreResult<AuthResponse> {
        let is_success = (200..300).contains(&status);
        match serde_json::from_slice::<AuthResponse>(bytes) {
            Ok(parsed) => {
                if is_success {
                    if let Some(ref tok) = parsed.token
                        && !tok.trim().is_empty()
                    {
                        self.set_bearer_token(Some(tok.clone()));
                        return Ok(parsed);
                    }
                    if !require_token_on_success {
                        return Ok(parsed);
                    }
                    if let Some(err) = parsed.error {
                        return Err(CoreError::HttpStatus { status, body: err });
                    }
                    return Err(CoreError::Protocol(format!(
                        "auth response (HTTP {status}) did not contain a session token"
                    )));
                }
                if parsed.requires_2fa.unwrap_or(false) {
                    return Ok(parsed);
                }
                if status == 403
                    && parsed
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("заблокирован"))
                {
                    return Err(CoreError::Banned(parsed.error.unwrap_or_default()));
                }
                if let Some(err) = parsed.error {
                    return Err(CoreError::HttpStatus { status, body: err });
                }
            }
            Err(err) if is_success => {
                return Err(CoreError::Serialization(format!(
                    "failed to parse auth response (HTTP {status}): {err}"
                )));
            }
            Err(_) => {}
        }

        if status == 401 && map_401_unauthorized {
            if let Ok(val) = serde_json::from_slice::<Value>(bytes)
                && let Some(obj) = val.as_object()
                && (obj.contains_key("error") || obj.contains_key("success"))
            {
                return Err(CoreError::Unauthorized);
            }
            return Err(CoreError::Network(
                "non-JSON HTTP 401 during login (possible captive portal)".into(),
            ));
        }
        Err(CoreError::HttpStatus {
            status,
            body: String::from_utf8_lossy(bytes).to_string(),
        })
    }

    // --- Typed REST API methods (100% compatible with existing Astra Nexus backend) ---

    /// Authenticates with username + password (+ optional 6-digit TOTP / backup code / tempToken).
    /// Properly preserves `requires2FA: true` even when the server responds with HTTP 401 on wrong TOTP.
    pub async fn login(&self, req: &AuthLoginRequest) -> CoreResult<AuthResponse> {
        let (origin, use_anti_tspu) = {
            let st = self.state.read();
            (
                st.active_origin.clone(),
                st.route_16k_capped || is_port_443_or_cloudflare_url(&st.active_origin),
            )
        };
        let client = if use_anti_tspu {
            self.ephemeral_client()
        } else {
            self.pooled_client()
        };

        // Fast-path `/api/auth/2fa/verify-login` when `temp_token` + TOTP or backup code are supplied
        // (matching Android `AstraApiClient.loginWith2faSupport`), falling back to `/api/auth/login` on 404.
        let clean_totp = req
            .totp_code
            .as_deref()
            .or(req.totp.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let clean_backup = req
            .backup_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let fallback_code = req.code.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let (Some(temp_tok), Some(primary_code)) = (
            req.temp_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            clean_totp.or(clean_backup).or(fallback_code),
        ) {
            let verify_url = format!("{origin}/api/auth/2fa/verify-login");
            let mut verify_body = json!({
                "tempToken": temp_tok,
                "code": primary_code,
            });
            if let Some(totp) = clean_totp {
                verify_body["totp"] = Value::String(totp.to_string());
                verify_body["totpCode"] = Value::String(totp.to_string());
            }
            if let Some(bk) = clean_backup {
                verify_body["backupCode"] = Value::String(bk.to_string());
            }
            let mut vb = client
                .post(&verify_url)
                .json(&verify_body)
                .timeout(self.timeout);
            if use_anti_tspu {
                vb = vb.header("Connection", "close");
            }
            match vb.send().await {
                Ok(vresp) => {
                    let vstatus = vresp.status().as_u16();
                    if vstatus == 429 {
                        let retry_hdr = vresp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.trim().to_string());
                        let vbytes = vresp.bytes().await?.to_vec();
                        let err_text = String::from_utf8_lossy(&vbytes).to_string();
                        return Err(CoreError::RateLimited {
                            retry_after_secs: parse_retry_after_secs(
                                retry_hdr.as_deref(),
                                &err_text,
                            ),
                            body: err_text,
                        });
                    }
                    if vstatus != 404 {
                        let vbytes = vresp.bytes().await?.to_vec();
                        return self.parse_auth_response(vstatus, &vbytes, false, false);
                    }
                }
                Err(err) if req.password.is_empty() => return Err(err.into()),
                Err(_) => {}
            }
        }

        if req.password.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Сессия подтверждения 2FA истекла. Введите пароль заново.".to_string(),
            ));
        }

        let url = format!("{origin}/api/auth/login");
        let mut builder = client.post(&url).json(req).timeout(self.timeout);
        if use_anti_tspu {
            builder = builder.header("Connection", "close");
        }
        let resp = builder.send().await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await?.to_vec();
        self.parse_auth_response(status, &bytes, false, true)
    }

    pub async fn register(
        &self,
        display_name: &str,
        username: &str,
        password: &str,
        avatar: &str,
    ) -> CoreResult<AuthResponse> {
        self.register_with_tg(display_name, username, password, avatar, None)
            .await
    }

    pub async fn register_with_tg(
        &self,
        display_name: &str,
        username: &str,
        password: &str,
        avatar: &str,
        tg_verification_token: Option<&str>,
    ) -> CoreResult<AuthResponse> {
        let (clean_display, clean_user) =
            crate::models::validate_register_inputs(display_name, username, password)
                .map_err(CoreError::InvalidArgument)?;
        let mut body = json!({
            "displayName": clean_display,
            "username": clean_user,
            "password": password,
            "avatar": avatar,
        });
        if let Some(tg_tok) = tg_verification_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["tgVerificationToken"] = Value::String(tg_tok.to_string());
        }
        let raw = self
            .request_raw(
                Method::POST,
                "/api/auth/register",
                Some(&body.to_string()),
                false,
                &[],
            )
            .await?;
        self.parse_auth_response(raw.status, &raw.bytes, true, false)
    }

    async fn request_raw_json<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        include_auth: bool,
    ) -> CoreResult<T> {
        let body_str = body.map(|v| v.to_string());
        let raw = self
            .request_raw(method, path, body_str.as_deref(), include_auth, &[])
            .await?;
        let status = raw.status;
        if status == 429 {
            let err_text = String::from_utf8_lossy(&raw.bytes).to_string();
            let retry_after_secs = parse_retry_after_secs(raw.retry_after.as_deref(), &err_text);
            return Err(CoreError::RateLimited {
                retry_after_secs,
                body: err_text,
            });
        }
        if !(200..300).contains(&status) {
            return Err(CoreError::HttpStatus {
                status,
                body: String::from_utf8_lossy(&raw.bytes).to_string(),
            });
        }
        serde_json::from_slice(&raw.bytes).map_err(|e| CoreError::Serialization(e.to_string()))
    }

    /// Public Telegram bot + MTProto proxy availability config (`GET /api/auth/tg-config`).
    pub async fn fetch_tg_auth_config(&self) -> CoreResult<crate::models::TgAuthConfigResponse> {
        self.request_raw_json(Method::GET, "/api/auth/tg-config", None, false)
            .await
    }

    /// Starts a registration Telegram phone-verification session (`POST /api/auth/tg-verify/start`).
    pub async fn start_tg_register_verify(
        &self,
        username: Option<&str>,
        with_proxy: bool,
    ) -> CoreResult<crate::models::TgVerifyStartResponse> {
        let mut body = json!({ "withProxy": with_proxy });
        if let Some(u) = username.map(str::trim).filter(|s| !s.is_empty()) {
            body["username"] = Value::String(u.to_ascii_lowercase());
        }
        self.request_raw_json(
            Method::POST,
            "/api/auth/tg-verify/start",
            Some(&body),
            false,
        )
        .await
    }

    /// Polls registration Telegram verification status (`GET /api/auth/tg-verify/status?token=...`).
    pub async fn poll_tg_register_verify_status(
        &self,
        token: &str,
    ) -> CoreResult<crate::models::TgVerifyStatusResponse> {
        let clean = token.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Токен проверки Telegram не может быть пустым".into(),
            ));
        }
        let path = format!(
            "/api/auth/tg-verify/status?token={}",
            urlencoding_component(clean)
        );
        self.request_raw_json(Method::GET, &path, None, false).await
    }

    /// Issues or rotates a 10-minute dynamic MTProto Fake-TLS secret (`POST /api/auth/tg-proxy`).
    pub async fn request_tg_temp_proxy(
        &self,
        token: Option<&str>,
        rotate: bool,
    ) -> CoreResult<crate::models::TgProxyInfo> {
        let mut body = json!({ "rotate": rotate });
        if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
            body["token"] = Value::String(tok.to_string());
        }
        let has_auth = self.bearer_token().is_some();
        self.request_raw_json(Method::POST, "/api/auth/tg-proxy", Some(&body), has_auth)
            .await
    }

    /// Requests a 6-digit password reset code sent to the user's linked Telegram DM (`POST /api/auth/tg-reset/request`).
    pub async fn request_tg_password_reset(
        &self,
        username: &str,
    ) -> CoreResult<crate::models::TgResetRequestResponse> {
        let clean = username.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument("Укажите логин аккаунта".into()));
        }
        let body = json!({ "username": clean });
        self.request_raw_json(
            Method::POST,
            "/api/auth/tg-reset/request",
            Some(&body),
            false,
        )
        .await
    }

    /// Fetches Telegram link status for the authenticated user (`GET /api/user/telegram/status`).
    pub async fn fetch_user_telegram_status(
        &self,
    ) -> CoreResult<crate::models::UserTelegramStatus> {
        self.request_json(
            Method::GET,
            "/api/user/telegram/status",
            Option::<&()>::None,
        )
        .await
    }

    /// Starts linking Telegram to the authenticated account (`POST /api/user/telegram/link/start`).
    pub async fn start_user_telegram_link(
        &self,
        with_proxy: bool,
    ) -> CoreResult<crate::models::TgVerifyStartResponse> {
        let body = json!({ "withProxy": with_proxy });
        self.request_json(Method::POST, "/api/user/telegram/link/start", Some(&body))
            .await
    }

    /// Polls link challenge status for the authenticated account (`GET /api/user/telegram/link/status`).
    pub async fn poll_user_telegram_link_status(
        &self,
        token: &str,
    ) -> CoreResult<crate::models::UserTelegramLinkStatusResponse> {
        let clean = token.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Токен привязки Telegram не может быть пустым".into(),
            ));
        }
        let path = format!(
            "/api/user/telegram/link/status?token={}",
            urlencoding_component(clean)
        );
        self.request_json(Method::GET, &path, Option::<&()>::None)
            .await
    }

    /// Unlinks Telegram after verifying password (and 2FA code if enabled) (`POST /api/user/telegram/unlink`).
    pub async fn unlink_user_telegram(
        &self,
        current_password: &str,
        totp_code: Option<&str>,
    ) -> CoreResult<crate::models::UnlinkTelegramResponse> {
        if current_password.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Введите текущий пароль для отвязки Telegram".into(),
            ));
        }
        let mut body = json!({ "currentPassword": current_password });
        if let Some(code) = totp_code.map(str::trim).filter(|s| !s.is_empty()) {
            body["totpCode"] = Value::String(code.to_string());
        }
        self.request_json(Method::POST, "/api/user/telegram/unlink", Some(&body))
            .await
    }

    /// Public password recovery endpoint (`POST /api/auth/reset-password`).
    /// Does not send a bearer token and keeps HTTP 401 as `CoreError::HttpStatus` so an invalid
    /// or expired reset code surfaces its exact error instead of triggering session revocation.
    pub async fn reset_password_with_code(
        &self,
        username: &str,
        reset_code: &str,
        new_password: &str,
    ) -> CoreResult<crate::models::ResetPasswordResponse> {
        let (clean_user, clean_code) =
            crate::models::validate_reset_password_inputs(username, reset_code, new_password)
                .map_err(CoreError::InvalidArgument)?;
        let req = crate::models::ResetPasswordRequest {
            username: clean_user,
            reset_code: clean_code,
            new_password: new_password.to_string(),
        };
        let body_json = serde_json::to_string(&req)?;
        let raw = self
            .request_raw(
                Method::POST,
                "/api/auth/reset-password",
                Some(&body_json),
                false,
                &[],
            )
            .await?;

        let status = raw.status;
        if status == 429 {
            let err_text = String::from_utf8_lossy(&raw.bytes).to_string();
            let retry_after_secs = parse_retry_after_secs(raw.retry_after.as_deref(), &err_text);
            return Err(CoreError::RateLimited {
                retry_after_secs,
                body: err_text,
            });
        }
        if !(200..300).contains(&status) {
            return Err(CoreError::HttpStatus {
                status,
                body: String::from_utf8_lossy(&raw.bytes).to_string(),
            });
        }
        if raw.bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(crate::models::ResetPasswordResponse {
                success: true,
                message: None,
                invalidated_sessions: 0,
            });
        }
        let val: Value = serde_json::from_slice(&raw.bytes)
            .map_err(|e| CoreError::Serialization(e.to_string()))?;
        if val.get("success").and_then(|v| v.as_bool()) == Some(false) {
            return Err(CoreError::HttpStatus {
                status,
                body: String::from_utf8_lossy(&raw.bytes).to_string(),
            });
        }
        let mut resp: crate::models::ResetPasswordResponse =
            serde_json::from_value(val).map_err(|e| CoreError::Serialization(e.to_string()))?;
        resp.success = true;
        Ok(resp)
    }

    pub async fn verify_session(&self, token: &str) -> CoreResult<VerifySessionResponse> {
        let prev = self.bearer_token();
        self.set_bearer_token(Some(token.to_string()));
        let body = json!({ "token": token });
        match self
            .request_json::<VerifySessionResponse, _>(
                Method::POST,
                "/api/auth/verify-session",
                Some(&body),
            )
            .await
        {
            Ok(res) => Ok(res),
            Err(err) => {
                self.set_bearer_token(prev);
                Err(err)
            }
        }
    }

    pub async fn logout(&self) -> CoreResult<()> {
        let token = self.bearer_token();
        if let Some(tok) = token {
            let body = json!({ "token": tok });
            let _ = self
                .request_bytes(Method::POST, "/api/auth/logout", Some(&body))
                .await;
        }
        self.set_bearer_token(None);
        Ok(())
    }

    pub async fn upload_e2ee_public_key(&self, public_key_b64: &str) -> CoreResult<()> {
        let body = json!({ "publicKey": public_key_b64 });
        let _ = self
            .request_bytes(Method::POST, "/api/user/e2ee-key", Some(&body))
            .await?;
        Ok(())
    }

    pub async fn init_qr_login(&self, device_info: &str) -> CoreResult<QrInitResponse> {
        let body = json!({ "deviceInfo": device_info });
        let mut res: QrInitResponse = self
            .request_json(Method::POST, "/api/auth/qr/init", Some(&body))
            .await?;
        res.qr_id = res.qr_id.trim().to_string();
        res.secret = res.secret.trim().to_string();
        res.payload = res.payload.trim().to_string();
        if res.qr_id.is_empty() && res.payload.is_empty() {
            return Err(CoreError::Protocol(
                "server returned empty QR login parameters".into(),
            ));
        }
        if res.payload.is_empty() {
            if res.secret.is_empty() {
                res.payload = format!("astra-qr:{}", res.qr_id);
            } else {
                res.payload = format!("astra-qr:{}:{}", res.qr_id, res.secret);
            }
        }
        Ok(res)
    }

    pub async fn poll_qr_login(&self, qr_id: &str, secret: &str) -> CoreResult<QrPollResponse> {
        let clean_id = qr_id.trim();
        let clean_secret = secret.trim();
        let rel_path = if !clean_secret.is_empty() {
            format!(
                "/api/auth/qr/poll?qrId={}&secret={}",
                urlencoding_component(clean_id),
                urlencoding_component(clean_secret)
            )
        } else {
            format!(
                "/api/auth/qr/status?token={}",
                urlencoding_component(clean_id)
            )
        };
        let extra = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ];
        let raw = self
            .request_raw(Method::GET, &rel_path, None, false, &extra)
            .await?;
        let status = raw.status;
        if status == 404 || status == 410 {
            return Ok(QrPollResponse {
                status: QrPollStatus::Expired,
                token: None,
                user: None,
            });
        }
        if !(200..300).contains(&status) {
            return Err(CoreError::HttpStatus {
                status,
                body: String::from_utf8_lossy(&raw.bytes).to_string(),
            });
        }
        let val: Value = serde_json::from_slice(&raw.bytes)
            .map_err(|e| CoreError::Network(format!("non-JSON QR poll response: {e}")))?;
        if !val.is_object() {
            return Err(CoreError::Network(
                "non-object QR poll JSON response".into(),
            ));
        }
        let raw_status = val
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let tok = val
            .get("token")
            .or_else(|| val.get("authToken"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let user = val
            .get("user")
            .cloned()
            .and_then(|u| serde_json::from_value::<NexusUser>(u).ok());
        if (raw_status == "approved"
            || val
                .get("approved")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || tok.is_some())
            && tok.is_some()
            && user.is_some()
        {
            return Ok(QrPollResponse {
                status: QrPollStatus::Approved,
                token: tok,
                user,
            });
        }
        if raw_status == "expired" {
            return Ok(QrPollResponse {
                status: QrPollStatus::Expired,
                token: None,
                user: None,
            });
        }
        Ok(QrPollResponse {
            status: QrPollStatus::Pending,
            token: None,
            user: None,
        })
    }

    fn parse_qr_token_parts(raw_qr_input: &str) -> CoreResult<(String, Option<String>)> {
        let trimmed = raw_qr_input.trim();
        let stripped = trimmed
            .strip_prefix("astra-qr:")
            .or_else(|| trimmed.strip_prefix("astra://qr-login/"))
            .or_else(|| trimmed.strip_prefix("astranexus://qr/"))
            .unwrap_or(trimmed);
        let mut parts = stripped.splitn(2, ':');
        let first = parts.next().unwrap_or("").trim();
        let second = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if first.is_empty() {
            return Err(CoreError::InvalidArgument("Некорректный QR-код".into()));
        }
        Ok((first.to_string(), second))
    }

    pub async fn preview_qr_login(
        &self,
        raw_qr_input: &str,
    ) -> CoreResult<crate::models::QrPreviewResponse> {
        let (qr_id, secret) = Self::parse_qr_token_parts(raw_qr_input)?;
        let mut path = format!(
            "/api/auth/qr/preview?qrId={}",
            urlencoding_component(&qr_id)
        );
        if let Some(sec) = secret {
            path.push_str("&secret=");
            path.push_str(&urlencoding_component(&sec));
        }
        self.request_json(Method::GET, &path, Option::<&()>::None)
            .await
    }

    pub async fn approve_qr_login(&self, raw_qr_input: &str) -> CoreResult<String> {
        let (first, second) = Self::parse_qr_token_parts(raw_qr_input)?;
        let mut body = json!({
            "token": first,
            "qrToken": first,
            "qrId": first,
            "code": first,
        });
        if let Some(sec) = second {
            body["secret"] = Value::String(sec);
        }
        let val: Value = self
            .request_json_or_empty(Method::POST, "/api/auth/qr/approve", Some(&body))
            .await?;
        Ok(val
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Вход на устройстве подтверждён!")
            .to_string())
    }

    /// Checks live username availability before registration (`GET /api/auth/check-username?username=...`).
    pub async fn check_username_availability(
        &self,
        username: &str,
    ) -> CoreResult<crate::models::UsernameAvailabilityResponse> {
        let clean = username.trim().to_ascii_lowercase();
        let path = format!(
            "/api/auth/check-username?username={}",
            urlencoding_component(&clean)
        );
        let extra = vec![("Accept".to_string(), "application/json".to_string())];
        let raw = self
            .request_raw(Method::GET, &path, None, false, &extra)
            .await?;
        if raw.status == 429 {
            let err_text = String::from_utf8_lossy(&raw.bytes).to_string();
            return Err(CoreError::RateLimited {
                retry_after_secs: parse_retry_after_secs(raw.retry_after.as_deref(), &err_text),
                body: err_text,
            });
        }
        if !(200..300).contains(&raw.status) {
            return Err(CoreError::HttpStatus {
                status: raw.status,
                body: String::from_utf8_lossy(&raw.bytes).to_string(),
            });
        }
        serde_json::from_slice(&raw.bytes).map_err(|e| CoreError::Serialization(e.to_string()))
    }

    pub async fn fetch_initial_data(&self) -> CoreResult<InitialDataResponse> {
        self.fetch_initial_data_with_timeout(self.timeout).await
    }

    pub async fn fetch_initial_data_with_timeout(
        &self,
        timeout: Duration,
    ) -> CoreResult<InitialDataResponse> {
        let raw = self
            .request_bytes_with_timeout::<()>(Method::GET, "/api/initial-data", None, Some(timeout))
            .await?;
        let mut data: InitialDataResponse =
            serde_json::from_slice(&raw).map_err(|e| CoreError::Serialization(e.to_string()))?;
        data.messages = data
            .messages
            .into_iter()
            .map(NexusMessage::normalize)
            .collect();
        Ok(data)
    }

    pub async fn fetch_contacts(&self) -> CoreResult<Vec<NexusUser>> {
        let val: Value = self
            .request_json::<Value, ()>(Method::GET, "/api/contacts", None)
            .await?;
        let arr = val
            .get("contacts")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![]));
        let contacts: Vec<NexusUser> = serde_json::from_value(arr)?;
        Ok(contacts)
    }

    /// Fetches a paginated history slice via `GET /api/messages/:channelId?limit=&before=`.
    pub async fn fetch_channel_messages(
        &self,
        channel_id: &str,
        limit: usize,
        before: Option<i64>,
    ) -> CoreResult<MessagesPage> {
        let clamped_limit = limit.clamp(1, 100);
        let mut path = format!(
            "/api/messages/{}?limit={clamped_limit}",
            urlencoding_component(channel_id)
        );
        if let Some(b) = before {
            path.push_str(&format!("&before={b}"));
        }
        let val: Value = self
            .request_json::<Value, ()>(Method::GET, &path, None)
            .await?;
        if val.is_array() {
            let list: Vec<NexusMessage> = serde_json::from_value(val)?;
            let mut normalized: Vec<NexusMessage> =
                list.into_iter().map(NexusMessage::normalize).collect();
            normalized.sort_by_key(|m| m.timestamp);
            return Ok(MessagesPage {
                has_more: normalized.len() >= clamped_limit,
                messages: normalized,
            });
        }
        let mut page: MessagesPage = serde_json::from_value(val)?;
        page.messages = page
            .messages
            .into_iter()
            .map(NexusMessage::normalize)
            .collect();
        page.messages.sort_by_key(|m| m.timestamp);
        Ok(page)
    }

    /// Searches non-E2EE message history on the server (`GET /api/messages/search?q=...&limit=...`).
    pub async fn search_messages(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<NexusMessage>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let clamped_limit = limit.clamp(1, 80);
        let mut path = format!(
            "/api/messages/search?q={}&limit={clamped_limit}",
            urlencoding_component(trimmed)
        );
        if let Some(ch) = channel_id
            && !ch.trim().is_empty()
        {
            let canon = crate::models::canonicalize_channel_id(ch);
            path.push_str(&format!("&channelId={}", urlencoding_component(&canon)));
        }
        let val: Value = self
            .request_json::<Value, ()>(Method::GET, &path, None)
            .await?;
        let raw_list: Vec<NexusMessage> = if val.is_array() {
            serde_json::from_value(val)?
        } else if let Some(arr) = val.get("messages").or_else(|| val.get("results")) {
            serde_json::from_value(arr.clone())?
        } else {
            Vec::new()
        };
        Ok(raw_list
            .into_iter()
            .map(NexusMessage::normalize)
            .filter(|m| !m.is_view_once())
            .collect())
    }

    pub async fn send_message_http(&self, req: &SendMessageRequest) -> CoreResult<NexusMessage> {
        let val: Value = self
            .request_json(Method::POST, "/api/messages/send", Some(req))
            .await?;
        let msg_val = val.get("message").cloned().unwrap_or(val);
        let msg: NexusMessage = serde_json::from_value(msg_val)?;
        Ok(msg.normalize())
    }

    pub async fn delete_message_http(
        &self,
        message_id: &str,
        channel_id: Option<&str>,
    ) -> CoreResult<Value> {
        let mut body = json!({
            "messageId": message_id,
            "id": message_id,
        });
        if let Some(ch) = channel_id
            && !ch.trim().is_empty()
        {
            body["channelId"] = Value::String(crate::models::canonicalize_channel_id(ch));
        }
        self.request_json_or_empty(Method::POST, "/api/messages/delete", Some(&body))
            .await
    }

    pub async fn consume_view_once(
        &self,
        channel_id: &str,
        message_id: &str,
    ) -> CoreResult<ViewOnceConsumeResponse> {
        let body = json!({ "channelId": channel_id, "messageId": message_id });
        let path = format!(
            "/api/messages/{}/consume-view-once",
            urlencoding_component(message_id.trim())
        );
        self.request_json(Method::POST, &path, Some(&body)).await
    }

    /// Dual-path HTTP mirror for mutating Socket.IO events (`POST /api/socket-action`).
    pub async fn socket_action(&self, event: &str, payload: &Value) -> CoreResult<Value> {
        let body = json!({ "event": event, "data": payload });
        self.request_json_or_empty(Method::POST, "/api/socket-action", Some(&body))
            .await
    }

    /// Delta polling fallback (`GET /api/background/sync?since=<ms>`).
    pub async fn background_sync(&self, since_ms: i64) -> CoreResult<BackgroundSyncPayload> {
        let path = format!("/api/background/sync?since={since_ms}");
        let mut payload: BackgroundSyncPayload = self
            .request_json::<BackgroundSyncPayload, ()>(Method::GET, &path, None)
            .await?;
        payload.messages = payload
            .messages
            .into_iter()
            .map(NexusMessage::normalize)
            .collect();
        Ok(payload)
    }

    /// Guaranteed HTTP signaling fallback for DM calls (`POST /api/dm/call`).
    /// Merges `action` into a flat JSON body matching `server.js:6113`.
    pub async fn dm_call_http(&self, action: &str, payload: &Value) -> CoreResult<Value> {
        let mut map = payload.as_object().cloned().unwrap_or_default();
        map.insert("action".to_string(), Value::String(action.to_string()));
        let body = Value::Object(map);
        self.request_json_or_empty(Method::POST, "/api/dm/call", Some(&body))
            .await
    }

    pub async fn fetch_livekit_token(&self, channel_id: &str) -> CoreResult<LivekitTokenResponse> {
        let started = Instant::now();
        let origin = self.active_origin();
        let pooled = !self.is_route_16k_capped();
        let body = json!({ "channelId": channel_id });
        let res: CoreResult<LivekitTokenResponse> = self
            .request_json(Method::POST, "/api/livekit/token", Some(&body))
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(tok) => {
                tracing::info!(
                    target: "astra_voice_perf",
                    stage = "http_livekit_token",
                    channel_id = %channel_id,
                    elapsed_ms,
                    origin = %origin,
                    pooled,
                    urls_count = tok.all_ws_urls().len(),
                    ice_servers_count = tok.ice_servers.len(),
                    "Fetched LiveKit token via HTTP"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "astra_voice_perf",
                    stage = "http_livekit_token",
                    channel_id = %channel_id,
                    elapsed_ms,
                    origin = %origin,
                    pooled,
                    %err,
                    "Failed to fetch LiveKit token via HTTP"
                );
            }
        }
        res
    }

    pub async fn refresh_livekit_token(
        &self,
        channel_id: &str,
    ) -> CoreResult<LivekitTokenResponse> {
        let body = json!({ "channelId": channel_id });
        self.request_json(Method::POST, "/api/livekit/refresh", Some(&body))
            .await
    }

    fn extract_optional_message(val: Value) -> Option<NexusMessage> {
        let msg_val = val.get("message").cloned().unwrap_or(val);
        serde_json::from_value::<NexusMessage>(msg_val)
            .ok()
            .filter(|m| !m.id.is_empty())
    }

    pub async fn create_poll(
        &self,
        channel_id: &str,
        question: &str,
        options: &[String],
        multiple: bool,
        anonymous: bool,
    ) -> CoreResult<Option<NexusMessage>> {
        let body = json!({
            "channelId": channel_id,
            "question": question,
            "options": options,
            "multiple": multiple,
            "anonymous": anonymous,
        });
        let val: Value = self
            .request_json_or_empty(Method::POST, "/api/polls/create", Some(&body))
            .await?;
        Ok(Self::extract_optional_message(val))
    }

    pub async fn create_tic_tac_toe(&self, channel_id: &str) -> CoreResult<Option<NexusMessage>> {
        let body = json!({
            "channelId": channel_id,
        });
        let res = self
            .request_json_or_empty::<Value, _>(Method::POST, "/api/games/ttt/create", Some(&body))
            .await;
        let val = match res {
            Ok(v) => v,
            Err(CoreError::HttpStatus { status: 404, .. }) => {
                self.request_json_or_empty(Method::POST, "/api/games/ttt", Some(&body))
                    .await?
            }
            Err(err) => return Err(err),
        };
        Ok(Self::extract_optional_message(val))
    }

    pub async fn vote_poll(
        &self,
        channel_id: &str,
        message_id: &str,
        poll_id: Option<&str>,
        option_ids: &[String],
    ) -> CoreResult<Option<NexusPoll>> {
        let mut body = json!({
            "channelId": channel_id,
            "messageId": message_id,
            "optionIds": option_ids,
        });
        if let Some(pid) = poll_id
            && !pid.is_empty()
        {
            body["pollId"] = Value::String(pid.to_string());
        }
        if let Some(first) = option_ids.first() {
            body["optionId"] = Value::String(first.clone());
        }
        let val: Value = self
            .request_json_or_empty(Method::POST, "/api/polls/vote", Some(&body))
            .await?;
        let poll_val = val
            .get("poll")
            .cloned()
            .or_else(|| val.get("message").and_then(|m| m.get("poll")).cloned());
        Ok(poll_val.and_then(|v| serde_json::from_value::<NexusPoll>(v).ok()))
    }

    pub async fn close_poll(
        &self,
        channel_id: &str,
        message_id: &str,
        poll_id: Option<&str>,
    ) -> CoreResult<Option<NexusPoll>> {
        let mut body = json!({
            "channelId": channel_id,
            "messageId": message_id,
        });
        if let Some(pid) = poll_id
            && !pid.is_empty()
        {
            body["pollId"] = Value::String(pid.to_string());
        }
        let val: Value = self
            .request_json_or_empty(Method::POST, "/api/polls/close", Some(&body))
            .await?;
        let poll_val = val
            .get("poll")
            .cloned()
            .or_else(|| val.get("message").and_then(|m| m.get("poll")).cloned());
        Ok(poll_val.and_then(|v| serde_json::from_value::<NexusPoll>(v).ok()))
    }

    pub async fn move_tic_tac_toe(
        &self,
        channel_id: &str,
        message_id: &str,
        cell_index: u8,
    ) -> CoreResult<Option<TicTacToeGame>> {
        let body = json!({
            "channelId": channel_id,
            "messageId": message_id,
            "cellIndex": cell_index,
            "index": cell_index,
            "cell": cell_index,
        });
        let path = format!("/api/games/ttt/{message_id}/move");
        let val: Value = self
            .request_json_or_empty(Method::POST, &path, Some(&body))
            .await?;
        let game_val = val
            .get("game")
            .cloned()
            .or_else(|| val.get("message").and_then(|m| m.get("game")).cloned());
        Ok(game_val.and_then(|v| serde_json::from_value::<TicTacToeGame>(v).ok()))
    }

    fn deserialize_wrapped_field<T: DeserializeOwned>(
        val: serde_json::Value,
        field: &str,
    ) -> CoreResult<T> {
        if let Some(inner) = val.get(field)
            && !inner.is_null()
        {
            Ok(serde_json::from_value(inner.clone())?)
        } else {
            Ok(serde_json::from_value(val)?)
        }
    }

    fn require_path_id<'a>(raw: &'a str, label: &str) -> CoreResult<&'a str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidUrl(format!("{label} cannot be empty")));
        }
        Ok(trimmed)
    }

    /// Updates the signed-in user's profile (`POST /api/user/profile`).
    pub async fn update_profile(
        &self,
        req: &crate::models::UpdateProfileRequest,
    ) -> CoreResult<NexusUser> {
        let mut last_err = None;
        for attempt in 0..3u32 {
            match self
                .request_json::<serde_json::Value, _>(Method::POST, "/api/user/profile", Some(req))
                .await
            {
                Ok(val) => return Self::deserialize_wrapped_field(val, "user"),
                Err(err) if attempt < 2 && matches!(err, CoreError::Network(_)) => {
                    last_err = Some(err);
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1))).await;
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| CoreError::Network("update profile failed".into())))
    }

    /// Fetches an arbitrary user's profile card (`GET /api/user/info/:id`).
    pub async fn fetch_user_info(&self, user_id: &str) -> CoreResult<NexusUser> {
        let id = Self::require_path_id(user_id, "user_id")?;
        let path = format!("/api/user/info/{}", urlencoding_component(id));
        let val: serde_json::Value = self
            .request_json(Method::GET, &path, Option::<&()>::None)
            .await?;
        Self::deserialize_wrapped_field(val, "user")
    }

    /// Fetches admin user telemetry (`GET /api/admin/users`) and merges user profiles into state.
    pub async fn fetch_admin_users(&self) -> CoreResult<Vec<crate::models::AdminUserRecord>> {
        #[derive(serde::Deserialize)]
        struct AdminUsersResp {
            #[serde(default)]
            users: Vec<crate::models::AdminUserRecord>,
        }
        let resp: AdminUsersResp = self
            .request_json(Method::GET, "/api/admin/users", Option::<&()>::None)
            .await?;
        Ok(resp.users)
    }

    /// Bans or unbans a user account (`POST /api/admin/toggle-ban`).
    pub async fn admin_toggle_ban(
        &self,
        user_id: &str,
        is_banned: bool,
    ) -> CoreResult<crate::models::AdminToggleBanResponse> {
        let id = Self::require_path_id(user_id, "user_id")?;
        let body = serde_json::json!({
            "userId": id,
            "isBanned": is_banned,
        });
        self.request_json(Method::POST, "/api/admin/toggle-ban", Some(&body))
            .await
    }

    /// Changes a user's role (`POST /api/admin/set-role`).
    pub async fn admin_set_role(&self, user_id: &str, role: &str) -> CoreResult<NexusUser> {
        let id = Self::require_path_id(user_id, "user_id")?;
        let role = Self::require_path_id(role, "role")?;
        let body = serde_json::json!({
            "userId": id,
            "role": role,
        });
        let val: serde_json::Value = self
            .request_json(Method::POST, "/api/admin/set-role", Some(&body))
            .await?;
        Self::deserialize_wrapped_field(val, "user")
    }

    /// Updates a user's custom title, color, and role badge visibility (`POST /api/admin/set-title`).
    pub async fn admin_set_title(
        &self,
        user_id: &str,
        custom_title: &str,
        custom_title_color: Option<&str>,
        hide_role_badge: Option<bool>,
    ) -> CoreResult<NexusUser> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SetTitleBody<'a> {
            user_id: &'a str,
            custom_title: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            custom_title_color: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            hide_role_badge: Option<bool>,
        }
        let id = Self::require_path_id(user_id, "user_id")?;
        let body = SetTitleBody {
            user_id: id,
            custom_title,
            custom_title_color,
            hide_role_badge,
        };
        let val: serde_json::Value = self
            .request_json(Method::POST, "/api/admin/set-title", Some(&body))
            .await?;
        Self::deserialize_wrapped_field(val, "user")
    }

    /// Permanently deletes a user account (non-ban) (`DELETE /api/admin/users/:id`).
    pub async fn admin_delete_user(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminDeleteUserResponse> {
        self.admin_delete_user_with_options(user_id, false).await
    }

    /// Permanently deletes a user account (non-ban), optionally bypassing the 30-day username quarantine.
    pub async fn admin_delete_user_with_options(
        &self,
        user_id: &str,
        release_username_immediately: bool,
    ) -> CoreResult<crate::models::AdminDeleteUserResponse> {
        let id = Self::require_path_id(user_id, "user_id")?;
        if id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || id.contains('?')
            || id.contains('#')
        {
            return Err(CoreError::InvalidArgument(
                "user_id contains invalid path characters".into(),
            ));
        }
        let mut path = format!("/api/admin/users/{}", urlencoding_component(id));
        if release_username_immediately {
            path.push_str("?releaseUsernameImmediately=1");
        }
        let mut resp: crate::models::AdminDeleteUserResponse = self
            .request_json_or_empty(Method::DELETE, &path, Option::<&()>::None)
            .await?;
        if resp.deleted_user_id.trim().is_empty() {
            resp.deleted_user_id = id.to_string();
        }
        if !resp.success {
            resp.success = true;
        }
        Ok(resp)
    }

    /// Generates a single-use password reset code for a user (`POST /api/admin/users/:id/reset-code`).
    pub async fn admin_create_reset_code(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminResetCodeResponse> {
        let id = Self::require_path_id(user_id, "user_id")?;
        if id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || id.contains('?')
            || id.contains('#')
        {
            return Err(CoreError::InvalidArgument(
                "user_id contains invalid path characters".into(),
            ));
        }
        let path = format!("/api/admin/users/{}/reset-code", urlencoding_component(id));
        let mut resp: crate::models::AdminResetCodeResponse = self
            .request_json(Method::POST, &path, Some(&serde_json::json!({})))
            .await?;
        if resp.reset_code.trim().is_empty() {
            return Err(CoreError::Protocol(
                "Сервер не вернул одноразовый код сброса".to_string(),
            ));
        }
        if resp.user_id.trim().is_empty() {
            resp.user_id = id.to_string();
        }
        resp.success = true;
        Ok(resp)
    }

    /// Resets a user's TOTP 2FA and revokes all of their sessions (`POST /api/admin/users/:id/reset-2fa`, developer-only).
    pub async fn admin_reset_user_2fa(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminReset2faResponse> {
        let id = Self::require_path_id(user_id, "user_id")?;
        if id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || id.contains('?')
            || id.contains('#')
        {
            return Err(CoreError::InvalidArgument(
                "user_id contains invalid path characters".into(),
            ));
        }
        let path = format!("/api/admin/users/{}/reset-2fa", urlencoding_component(id));
        let mut resp: crate::models::AdminReset2faResponse = self
            .request_json(Method::POST, &path, Some(&serde_json::json!({})))
            .await?;
        if resp.user_id.trim().is_empty() {
            resp.user_id = id.to_string();
        }
        resp.success = true;
        Ok(resp)
    }
    pub async fn fetch_server_health(&self) -> CoreResult<crate::models::ServerHealthReport> {
        self.request_json(Method::GET, "/api/admin/server-health", Option::<&()>::None)
            .await
    }

    /// Triggers an immediate server database/uploads backup (`POST /api/admin/backup-now`).
    pub async fn trigger_server_backup_now(
        &self,
    ) -> CoreResult<crate::models::TriggerBackupResponse> {
        self.request_json(
            Method::POST,
            "/api/admin/backup-now",
            Some(&serde_json::json!({})),
        )
        .await
    }

    /// Fetches feedback / bug tickets (`GET /api/feedback`).
    pub async fn fetch_feedback(&self) -> CoreResult<crate::models::FeedbackListResponse> {
        self.request_json(Method::GET, "/api/feedback", Option::<&()>::None)
            .await
    }

    /// Creates a feedback / bug ticket (`POST /api/feedback`).
    pub async fn create_feedback(
        &self,
        req: &crate::models::CreateFeedbackRequest,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        let val: serde_json::Value = self
            .request_json(Method::POST, "/api/feedback", Some(req))
            .await?;
        Self::deserialize_wrapped_field(val, "ticket")
    }

    /// Posts a reply to a feedback ticket (`POST /api/feedback/:id/reply`).
    pub async fn reply_feedback(
        &self,
        ticket_id: &str,
        req: &crate::models::ReplyFeedbackRequest,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        let id = Self::require_path_id(ticket_id, "ticket_id")?;
        let path = format!("/api/feedback/{}/reply", urlencoding_component(id));
        let val: serde_json::Value = self.request_json(Method::POST, &path, Some(req)).await?;
        Self::deserialize_wrapped_field(val, "ticket")
    }

    /// Updates a feedback ticket's status (`POST /api/feedback/:id/status`).
    pub async fn set_feedback_status(
        &self,
        ticket_id: &str,
        status: crate::models::FeedbackStatus,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        let id = Self::require_path_id(ticket_id, "ticket_id")?;
        let path = format!("/api/feedback/{}/status", urlencoding_component(id));
        let body = serde_json::json!({ "status": status.as_wire_str() });
        let val: serde_json::Value = self.request_json(Method::POST, &path, Some(&body)).await?;
        Self::deserialize_wrapped_field(val, "ticket")
    }

    /// Marks a feedback ticket as read (`POST /api/feedback/:id/read`).
    pub async fn mark_feedback_read(
        &self,
        ticket_id: &str,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        let id = Self::require_path_id(ticket_id, "ticket_id")?;
        let path = format!("/api/feedback/{}/read", urlencoding_component(id));
        let val: serde_json::Value = self
            .request_json(Method::POST, &path, Some(&serde_json::json!({})))
            .await?;
        Self::deserialize_wrapped_field(val, "ticket")
    }

    /// Deletes a feedback ticket (`DELETE /api/feedback/:id`).
    pub async fn delete_feedback(&self, ticket_id: &str) -> CoreResult<()> {
        let id = Self::require_path_id(ticket_id, "ticket_id")?;
        let path = format!("/api/feedback/{}", urlencoding_component(id));
        let _: serde_json::Value = self
            .request_json_or_empty::<serde_json::Value, ()>(Method::DELETE, &path, None)
            .await?;
        Ok(())
    }

    /// Changes the current user's password (`POST /api/user/change-password`).
    pub async fn change_password(
        &self,
        current_password: &str,
        new_password: &str,
    ) -> CoreResult<()> {
        crate::models::validate_password_with_label(new_password, "Новый пароль")
            .map_err(CoreError::InvalidArgument)?;
        let body = serde_json::json!({
            "currentPassword": current_password,
            "newPassword": new_password,
        });
        let _: serde_json::Value = self
            .request_json_or_empty(Method::POST, "/api/user/change-password", Some(&body))
            .await?;
        Ok(())
    }

    /// Fetches the current user's active sessions (`GET /api/user/sessions`).
    pub async fn fetch_user_sessions(&self) -> CoreResult<Vec<crate::models::ActiveSessionRecord>> {
        #[derive(serde::Deserialize)]
        struct SessionsResp {
            #[serde(default)]
            sessions: Vec<crate::models::ActiveSessionRecord>,
        }
        let resp: SessionsResp = self
            .request_json(Method::GET, "/api/user/sessions", Option::<&()>::None)
            .await?;
        Ok(resp.sessions)
    }

    /// Revokes one session or all other sessions (`POST /api/user/sessions/revoke`).
    pub async fn revoke_user_session(
        &self,
        req: &crate::models::RevokeSessionRequest,
    ) -> CoreResult<crate::models::RevokeSessionsResponse> {
        self.request_json(Method::POST, "/api/user/sessions/revoke", Some(req))
            .await
    }

    /// Fetches the current user's 2FA enrollment state (`GET /api/user/2fa/status`).
    pub async fn fetch_2fa_status(&self) -> CoreResult<crate::models::TwoFactorStatus> {
        self.request_json(Method::GET, "/api/user/2fa/status", Option::<&()>::None)
            .await
    }

    /// Initiates 2FA setup after verifying the account password (`POST /api/user/2fa/setup`).
    pub async fn setup_2fa(
        &self,
        password: &str,
    ) -> CoreResult<crate::models::TwoFactorSetupPayload> {
        let body = serde_json::json!({ "password": password });
        self.request_json(Method::POST, "/api/user/2fa/setup", Some(&body))
            .await
    }

    /// Confirms and enables TOTP 2FA with a 6-digit verification code (`POST /api/user/2fa/enable`).
    pub async fn enable_2fa(&self, code: &str) -> CoreResult<crate::models::TwoFactorStatus> {
        let body = serde_json::json!({ "code": code.trim() });
        self.request_json(Method::POST, "/api/user/2fa/enable", Some(&body))
            .await
    }

    /// Disables 2FA using the account password and a TOTP or backup code (`POST /api/user/2fa/disable`).
    pub async fn disable_2fa(
        &self,
        password: &str,
        code: &str,
    ) -> CoreResult<crate::models::TwoFactorStatus> {
        let body = serde_json::json!({
            "password": password,
            "code": code.trim(),
        });
        self.request_json(Method::POST, "/api/user/2fa/disable", Some(&body))
            .await
    }

    /// Regenerates 8 new single-use 2FA backup codes (`POST /api/user/2fa/backup-codes/regenerate`).
    pub async fn regenerate_2fa_backup_codes(
        &self,
        password: &str,
        code: &str,
    ) -> CoreResult<crate::models::TwoFactorBackupCodesRegenResponse> {
        if password.is_empty() || code.trim().is_empty() {
            return Err(CoreError::InvalidArgument(
                "Введите текущий пароль и 6-значный код 2FA".into(),
            ));
        }
        let body = serde_json::json!({
            "password": password,
            "code": code.trim(),
        });
        self.request_json(
            Method::POST,
            "/api/user/2fa/backup-codes/regenerate",
            Some(&body),
        )
        .await
    }

    /// Fetches status of self-service account recovery codes (`GET /api/user/recovery-codes/status`).
    pub async fn fetch_recovery_codes_status(
        &self,
    ) -> CoreResult<crate::models::RecoveryCodesStatus> {
        self.request_json(
            Method::GET,
            "/api/user/recovery-codes/status",
            Option::<&()>::None,
        )
        .await
    }

    /// Generates 8 single-use account recovery codes (`POST /api/user/recovery-codes/generate`).
    pub async fn generate_recovery_codes(
        &self,
        password: &str,
        totp_code: Option<&str>,
    ) -> CoreResult<crate::models::RecoveryCodesGenerateResponse> {
        if password.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Введите текущий пароль аккаунта".into(),
            ));
        }
        let mut body = serde_json::json!({ "password": password });
        if let Some(code) = totp_code.map(str::trim).filter(|s| !s.is_empty()) {
            body["totpCode"] = serde_json::Value::String(code.to_string());
        }
        self.request_json(
            Method::POST,
            "/api/user/recovery-codes/generate",
            Some(&body),
        )
        .await
    }

    /// Fetches `/api/app-versions` ONLY from a static trusted origin (NEVER `*.trycloudflare.com`,
    /// preserving WIN-1 security hardening). Loopback is permitted solely under `#[cfg(test)]`.
    pub async fn fetch_app_versions_authoritative(
        &self,
        static_origin: &str,
    ) -> CoreResult<AppVersionsManifest> {
        let clean_origin = validate_authoritative_manifest_origin(static_origin)?;
        let url = format!("{clean_origin}/api/app-versions");
        self.request_json::<AppVersionsManifest, ()>(Method::GET, &url, None)
            .await
    }

    /// Fetches available sticker packs (`GET /api/stickers`).
    pub async fn fetch_stickers(&self) -> CoreResult<Vec<crate::models::StickerPack>> {
        #[derive(serde::Deserialize)]
        struct StickersResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            packs: Vec<crate::models::StickerPack>,
        }
        let resp: StickersResp = self
            .request_json(Method::GET, "/api/stickers", Option::<&()>::None)
            .await?;
        Ok(resp.packs)
    }

    /// Fetches trending cached/Tenor GIFs (`GET /api/gifs/trending`).
    pub async fn fetch_trending_gifs(&self) -> CoreResult<Vec<crate::models::GifItem>> {
        #[derive(serde::Deserialize)]
        struct GifsResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            gifs: Vec<crate::models::GifItem>,
        }
        let resp: GifsResp = self
            .request_json(Method::GET, "/api/gifs/trending", Option::<&()>::None)
            .await?;
        Ok(resp.gifs)
    }

    /// Searches GIFs via the server Tenor proxy (`GET /api/gifs/search?q=...`), falling back to
    /// trending GIFs when `query.trim()` is empty.
    pub async fn search_gifs(&self, query: &str) -> CoreResult<Vec<crate::models::GifItem>> {
        let clean = query.trim();
        if clean.is_empty() {
            return self.fetch_trending_gifs().await;
        }
        #[derive(serde::Deserialize)]
        struct GifsResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            gifs: Vec<crate::models::GifItem>,
        }
        let path = format!("/api/gifs/search?q={}", urlencoding_component(clean));
        let resp: GifsResp = self
            .request_json(Method::GET, &path, Option::<&()>::None)
            .await?;
        Ok(resp.gifs)
    }

    /// Fetches the current user's synced favorite GIFs (`GET /api/user/favorite-gifs`).
    pub async fn fetch_favorite_gifs(&self) -> CoreResult<Vec<crate::models::GifItem>> {
        #[derive(serde::Deserialize)]
        struct FavGifsResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            gifs: Vec<crate::models::GifItem>,
        }
        let resp: FavGifsResp = self
            .request_json(Method::GET, "/api/user/favorite-gifs", Option::<&()>::None)
            .await?;
        Ok(crate::models::normalize_and_dedup_favorite_gifs(resp.gifs))
    }

    /// Adds or updates a personal favorite GIF (`POST /api/user/favorite-gifs`).
    pub async fn add_favorite_gif(
        &self,
        gif: &crate::models::GifItem,
    ) -> CoreResult<Vec<crate::models::GifItem>> {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct AddFavGifBody {
            action: &'static str,
            gif_id: String,
            id: String,
            full_url: String,
            url: String,
            preview_url: String,
            title: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            mp4_url: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            width: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            height: Option<u32>,
        }
        #[derive(serde::Deserialize)]
        struct FavGifsResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            gifs: Vec<crate::models::GifItem>,
        }

        let full_url = gif.canonical_full_url();
        let gif_id = gif.effective_id();
        let preview_url = gif.lightweight_preview_url();
        let title = if gif.title.trim().is_empty() {
            "GIF".to_string()
        } else {
            gif.title.trim().to_string()
        };
        let body = AddFavGifBody {
            action: "add",
            id: gif_id.clone(),
            gif_id,
            url: full_url.clone(),
            full_url,
            preview_url,
            title,
            mp4_url: gif.mp4_url.clone(),
            width: gif.width.filter(|&v| v > 0),
            height: gif.height.filter(|&v| v > 0),
        };
        let resp: FavGifsResp = self
            .request_json(Method::POST, "/api/user/favorite-gifs", Some(&body))
            .await?;
        Ok(crate::models::normalize_and_dedup_favorite_gifs(resp.gifs))
    }

    /// Removes a personal favorite GIF (`DELETE /api/user/favorite-gifs/:id`).
    pub async fn remove_favorite_gif(
        &self,
        gif_id: &str,
        full_url: Option<&str>,
    ) -> CoreResult<Vec<crate::models::GifItem>> {
        #[derive(serde::Deserialize)]
        struct FavGifsResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            gifs: Vec<crate::models::GifItem>,
        }
        let canon_url = full_url
            .map(crate::models::canonicalize_gif_full_url)
            .filter(|s| !s.is_empty());
        let resolved_id = if !gif_id.trim().is_empty() {
            gif_id.trim().to_string()
        } else if let Some(ref u) = canon_url {
            crate::models::derive_favorite_gif_id("", u)
        } else {
            String::new()
        };
        let encoded_id = urlencoding_component(if resolved_id.is_empty() {
            "_"
        } else {
            &resolved_id
        });
        let path = match canon_url {
            Some(ref u) => format!(
                "/api/user/favorite-gifs/{encoded_id}?url={}",
                urlencoding_component(u)
            ),
            None => format!("/api/user/favorite-gifs/{encoded_id}"),
        };
        let resp: FavGifsResp = self
            .request_json(Method::DELETE, &path, Option::<&()>::None)
            .await?;
        Ok(crate::models::normalize_and_dedup_favorite_gifs(resp.gifs))
    }

    /// Fetches server custom emojis (`GET /api/emojis`).
    pub async fn fetch_custom_emojis(&self) -> CoreResult<Vec<crate::models::CustomEmojiItem>> {
        #[derive(serde::Deserialize)]
        struct CustomEmojisResp {
            #[serde(default, deserialize_with = "crate::models::de_null_default")]
            emojis: Vec<crate::models::CustomEmojiItem>,
        }
        let resp: CustomEmojisResp = self
            .request_json(Method::GET, "/api/emojis", Option::<&()>::None)
            .await?;
        Ok(resp.emojis)
    }

    /// Fetches friends and pending incoming/outgoing friend requests (`GET /api/friends`).
    pub async fn fetch_friends(&self) -> CoreResult<crate::models::FriendsState> {
        self.request_json(Method::GET, "/api/friends", Option::<&()>::None)
            .await
    }

    /// Sends a friend request by `@username`, `username`, or `userId` (`POST /api/friends/request`).
    pub async fn send_friend_request(
        &self,
        username_or_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        self.send_friend_request_with_note(username_or_id, None)
            .await
    }

    /// Sends a friend request by `@username`, `username`, or `userId` with an optional 120-char note.
    pub async fn send_friend_request_with_note(
        &self,
        username_or_id: &str,
        note: Option<&str>,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = username_or_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Укажите @username или ID пользователя".into(),
            ));
        }
        let clean_note: String = note.unwrap_or("").trim().chars().take(120).collect();
        let body = if clean_note.is_empty() {
            serde_json::json!({ "username": clean })
        } else {
            serde_json::json!({ "username": clean, "note": clean_note })
        };
        self.request_json(Method::POST, "/api/friends/request", Some(&body))
            .await
    }

    /// Accepts an incoming friend request (`POST /api/friends/:id/accept`).
    pub async fn accept_friend_request(
        &self,
        request_or_user_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = request_or_user_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID заявки".into()));
        }
        let path = format!("/api/friends/{}/accept", encode_uri_segment(clean));
        self.request_json(
            Method::POST,
            &path,
            Some(&serde_json::json!({ "requestId": clean })),
        )
        .await
    }

    /// Declines an incoming friend request or cancels an outgoing request (`POST /api/friends/:id/decline`).
    pub async fn decline_friend_request(
        &self,
        request_or_user_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = request_or_user_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID заявки".into()));
        }
        let path = format!("/api/friends/{}/decline", encode_uri_segment(clean));
        self.request_json(
            Method::POST,
            &path,
            Some(&serde_json::json!({ "requestId": clean })),
        )
        .await
    }

    /// Removes a user from friends or cancels an outgoing request (`DELETE /api/friends/:id`).
    pub async fn remove_friend(
        &self,
        friend_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = friend_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя".into(),
            ));
        }
        let path = format!("/api/friends/{}", encode_uri_segment(clean));
        self.request_json(Method::DELETE, &path, Option::<&()>::None)
            .await
    }

    /// Blocks a user (`POST /api/users/:id/block`).
    pub async fn block_user(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя".into(),
            ));
        }
        let path = format!("/api/users/{}/block", encode_uri_segment(clean));
        self.request_json(Method::POST, &path, Some(&serde_json::json!({})))
            .await
    }

    /// Unblocks a user (`DELETE /api/users/:id/block`).
    pub async fn unblock_user(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::FriendActionResponse> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя".into(),
            ));
        }
        let path = format!("/api/users/{}/block", encode_uri_segment(clean));
        self.request_json(Method::DELETE, &path, Option::<&()>::None)
            .await
    }

    pub async fn download_media(
        &self,
        upload_rel_path: &str,
        preview: bool,
    ) -> CoreResult<DownloadedMedia> {
        let origin = self.active_origin();
        let token = self.bearer_token();
        let capped = self.is_route_16k_capped();
        let pooled = self.pooled_client();
        let ephemeral = self.ephemeral_client();
        download_media_chunked(
            &pooled,
            &ephemeral,
            &origin,
            token.as_deref(),
            upload_rel_path,
            preview,
            capped,
            self.timeout,
        )
        .await
    }

    pub async fn upload_attachment(
        &self,
        req: ChunkedUploadRequest<'_>,
    ) -> CoreResult<NexusAttachment> {
        let origin = self.active_origin();
        let token = self.bearer_token().ok_or(CoreError::Unauthorized)?;
        let capped = self.is_route_16k_capped();
        let pooled = self.pooled_client();
        let ephemeral = self.ephemeral_client();
        upload_attachment_chunked(
            &pooled,
            &ephemeral,
            &origin,
            &token,
            req,
            capped,
            self.timeout,
        )
        .await
    }

    // --- Multi-Server (Discord-style Servers, Categories, Channels, Roles, Members, Invites) ---

    pub async fn fetch_servers(&self) -> CoreResult<Vec<NexusServer>> {
        let val: Value = self
            .request_json(Method::GET, "/api/servers", Option::<&()>::None)
            .await?;
        if val.is_array() {
            Ok(serde_json::from_value(val)?)
        } else if let Some(arr) = val.get("servers") {
            Ok(serde_json::from_value(arr.clone())?)
        } else {
            Ok(Vec::new())
        }
    }

    pub async fn fetch_server(&self, server_id: &str) -> CoreResult<NexusServer> {
        let clean = server_id.trim();
        if clean.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/servers/{clean}"),
                Option::<&()>::None,
            )
            .await?;
        let srv_val = val.get("server").cloned().unwrap_or(val);
        Ok(serde_json::from_value(srv_val)?)
    }

    pub async fn create_server(
        &self,
        name: &str,
        icon_url: Option<&str>,
    ) -> CoreResult<NexusServer> {
        let clean_name = name.trim();
        if clean_name.chars().count() < 2 {
            return Err(CoreError::InvalidArgument(
                "Название сервера должно содержать минимум 2 символа".into(),
            ));
        }
        let mut body = json!({ "name": clean_name });
        if let Some(icon) = icon_url.map(str::trim).filter(|s| !s.is_empty()) {
            body["iconUrl"] = Value::String(icon.to_string());
        }
        let val: Value = self
            .request_json(Method::POST, "/api/servers", Some(&body))
            .await?;
        let srv_val = val.get("server").cloned().unwrap_or(val);
        Ok(serde_json::from_value(srv_val)?)
    }

    pub async fn update_server(
        &self,
        server_id: &str,
        name: Option<&str>,
        icon_url: Option<&str>,
    ) -> CoreResult<NexusServer> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let mut body = serde_json::Map::new();
        if let Some(n) = name {
            body.insert("name".into(), Value::String(n.trim().to_string()));
        }
        if let Some(ic) = icon_url {
            body.insert("iconUrl".into(), Value::String(ic.trim().to_string()));
        }
        let val: Value = self
            .request_json(
                Method::PATCH,
                &format!("/api/servers/{clean_id}"),
                Some(&Value::Object(body)),
            )
            .await?;
        let srv_val = val.get("server").cloned().unwrap_or(val);
        Ok(serde_json::from_value(srv_val)?)
    }

    pub async fn delete_server(&self, server_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }

    pub async fn leave_server(&self, server_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let _: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/leave"),
                Some(&json!({})),
            )
            .await?;
        Ok(())
    }

    pub async fn create_server_invite(
        &self,
        server_id: &str,
        max_uses: u32,
        expires_in_seconds: Option<u64>,
    ) -> CoreResult<ServerInvite> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let mut body = json!({ "maxUses": max_uses });
        if let Some(secs) = expires_in_seconds.filter(|&s| s > 0) {
            body["expiresInSeconds"] = Value::Number(secs.into());
        }
        let val: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/invites"),
                Some(&body),
            )
            .await?;
        let inv_val = val.get("invite").cloned().unwrap_or(val);
        Ok(serde_json::from_value(inv_val)?)
    }

    pub async fn fetch_server_invites(&self, server_id: &str) -> CoreResult<Vec<ServerInvite>> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/servers/{clean_id}/invites"),
                Option::<&()>::None,
            )
            .await?;
        if val.is_array() {
            Ok(serde_json::from_value(val)?)
        } else if let Some(arr) = val.get("invites") {
            Ok(serde_json::from_value(arr.clone())?)
        } else {
            Ok(Vec::new())
        }
    }

    pub async fn revoke_server_invite(&self, server_id: &str, code: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_code = normalize_invite_code(code);
        if clean_id.is_empty() || clean_code.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Некорректный код приглашения".into(),
            ));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}/invites/{clean_code}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }

    pub async fn preview_invite(&self, raw_code: &str) -> CoreResult<InvitePreview> {
        let code = normalize_invite_code(raw_code);
        if code.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Введите код или ссылку приглашения".into(),
            ));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/invites/{code}"),
                Option::<&()>::None,
            )
            .await?;
        let inv_val = val.get("invite").cloned().unwrap_or(val);
        Ok(serde_json::from_value(inv_val)?)
    }

    pub async fn join_invite(&self, raw_code: &str) -> CoreResult<NexusServer> {
        let code = normalize_invite_code(raw_code);
        if code.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Введите код или ссылку приглашения".into(),
            ));
        }
        let val: Value = self
            .request_json(
                Method::POST,
                &format!("/api/invites/{code}/join"),
                Some(&json!({})),
            )
            .await?;
        let srv_val = val.get("server").cloned().unwrap_or(val);
        Ok(serde_json::from_value(srv_val)?)
    }

    pub async fn create_server_category(
        &self,
        server_id: &str,
        name: &str,
        collapsed_default: bool,
    ) -> CoreResult<ChannelCategory> {
        let clean_id = server_id.trim();
        let clean_name = name.trim();
        if clean_id.is_empty() || clean_name.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Укажите название категории".into(),
            ));
        }
        let val: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/categories"),
                Some(&json!({
                    "name": clean_name,
                    "collapsedDefault": collapsed_default,
                })),
            )
            .await?;
        let cat_val = val.get("category").cloned().unwrap_or(val);
        Ok(serde_json::from_value(cat_val)?)
    }

    pub async fn update_server_category(
        &self,
        server_id: &str,
        category_id: &str,
        name: Option<&str>,
        position: Option<i32>,
        collapsed_default: Option<bool>,
    ) -> CoreResult<ChannelCategory> {
        let clean_id = server_id.trim();
        let clean_cat = category_id.trim();
        if clean_id.is_empty() || clean_cat.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID категории".into()));
        }
        let mut body = serde_json::Map::new();
        if let Some(n) = name {
            body.insert("name".into(), Value::String(n.trim().to_string()));
        }
        if let Some(p) = position {
            body.insert("position".into(), Value::Number(p.into()));
        }
        if let Some(c) = collapsed_default {
            body.insert("collapsedDefault".into(), Value::Bool(c));
        }
        let val: Value = self
            .request_json(
                Method::PATCH,
                &format!("/api/servers/{clean_id}/categories/{clean_cat}"),
                Some(&Value::Object(body)),
            )
            .await?;
        let cat_val = val.get("category").cloned().unwrap_or(val);
        Ok(serde_json::from_value(cat_val)?)
    }

    pub async fn delete_server_category(
        &self,
        server_id: &str,
        category_id: &str,
    ) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_cat = category_id.trim();
        if clean_id.is_empty() || clean_cat.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID категории".into()));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}/categories/{clean_cat}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }

    pub async fn create_server_channel(
        &self,
        server_id: &str,
        req: &CreateServerChannelRequest,
    ) -> CoreResult<NexusChannel> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() || req.name.trim().is_empty() {
            return Err(CoreError::InvalidArgument("Укажите название канала".into()));
        }
        let val: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/channels"),
                Some(req),
            )
            .await?;
        let ch_val = val.get("channel").cloned().unwrap_or(val);
        Ok(serde_json::from_value(ch_val)?)
    }

    pub async fn update_server_channel(
        &self,
        server_id: &str,
        channel_id: &str,
        req: &UpdateServerChannelRequest,
    ) -> CoreResult<NexusChannel> {
        let clean_id = server_id.trim();
        let clean_ch = channel_id.trim();
        if clean_id.is_empty() || clean_ch.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID канала".into()));
        }
        let val: Value = self
            .request_json(
                Method::PATCH,
                &format!("/api/servers/{clean_id}/channels/{clean_ch}"),
                Some(req),
            )
            .await?;
        let ch_val = val.get("channel").cloned().unwrap_or(val);
        Ok(serde_json::from_value(ch_val)?)
    }

    pub async fn delete_server_channel(&self, server_id: &str, channel_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_ch = channel_id.trim();
        if clean_id.is_empty() || clean_ch.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID канала".into()));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}/channels/{clean_ch}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }

    pub async fn fetch_server_roles(&self, server_id: &str) -> CoreResult<Vec<ServerRole>> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/servers/{clean_id}/roles"),
                Option::<&()>::None,
            )
            .await?;
        if val.is_array() {
            Ok(serde_json::from_value(val)?)
        } else if let Some(arr) = val.get("roles") {
            Ok(serde_json::from_value(arr.clone())?)
        } else {
            Ok(Vec::new())
        }
    }

    pub async fn create_server_role(
        &self,
        server_id: &str,
        req: &CreateRoleRequest,
    ) -> CoreResult<ServerRole> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() || req.name.trim().is_empty() {
            return Err(CoreError::InvalidArgument("Укажите название роли".into()));
        }
        let val: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/roles"),
                Some(req),
            )
            .await?;
        let role_val = val.get("role").cloned().unwrap_or(val);
        Ok(serde_json::from_value(role_val)?)
    }

    pub async fn update_server_role(
        &self,
        server_id: &str,
        role_id: &str,
        req: &UpdateRoleRequest,
    ) -> CoreResult<ServerRole> {
        let clean_id = server_id.trim();
        let clean_role = role_id.trim();
        if clean_id.is_empty() || clean_role.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID роли".into()));
        }
        let val: Value = self
            .request_json(
                Method::PATCH,
                &format!("/api/servers/{clean_id}/roles/{clean_role}"),
                Some(req),
            )
            .await?;
        let role_val = val.get("role").cloned().unwrap_or(val);
        Ok(serde_json::from_value(role_val)?)
    }

    pub async fn delete_server_role(&self, server_id: &str, role_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_role = role_id.trim();
        if clean_id.is_empty() || clean_role.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID роли".into()));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}/roles/{clean_role}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }

    pub async fn fetch_server_members(
        &self,
        server_id: &str,
    ) -> CoreResult<(Vec<ServerMember>, Vec<ServerBanRecord>)> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/servers/{clean_id}/members"),
                Option::<&()>::None,
            )
            .await?;
        let members = val
            .get("members")
            .and_then(|v| serde_json::from_value::<Vec<ServerMember>>(v.clone()).ok())
            .unwrap_or_default();
        let bans = val
            .get("bans")
            .and_then(|v| serde_json::from_value::<Vec<ServerBanRecord>>(v.clone()).ok())
            .unwrap_or_default();
        Ok((members, bans))
    }

    pub async fn set_server_member_roles(
        &self,
        server_id: &str,
        user_id: &str,
        role_ids: &[String],
    ) -> CoreResult<Vec<String>> {
        let clean_id = server_id.trim();
        let clean_uid = user_id.trim();
        if clean_id.is_empty() || clean_uid.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан участник сервера".into(),
            ));
        }
        let val: Value = self
            .request_json(
                Method::PUT,
                &format!("/api/servers/{clean_id}/members/{clean_uid}/roles"),
                Some(&json!({ "roleIds": role_ids })),
            )
            .await?;
        let applied = val
            .get("roleIds")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .unwrap_or_else(|| role_ids.to_vec());
        Ok(applied)
    }

    pub async fn kick_server_member(&self, server_id: &str, user_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_uid = user_id.trim();
        if clean_id.is_empty() || clean_uid.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан участник сервера".into(),
            ));
        }
        let _: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/members/{clean_uid}/kick"),
                Some(&json!({})),
            )
            .await?;
        Ok(())
    }

    pub async fn ban_server_member(
        &self,
        server_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_uid = user_id.trim();
        if clean_id.is_empty() || clean_uid.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан участник сервера".into(),
            ));
        }
        let body = json!({ "reason": reason.unwrap_or("").trim() });
        let _: Value = self
            .request_json(
                Method::POST,
                &format!("/api/servers/{clean_id}/members/{clean_uid}/ban"),
                Some(&body),
            )
            .await?;
        Ok(())
    }

    pub async fn fetch_server_bans(&self, server_id: &str) -> CoreResult<Vec<ServerBanRecord>> {
        let clean_id = server_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан ID сервера".into()));
        }
        let val: Value = self
            .request_json(
                Method::GET,
                &format!("/api/servers/{clean_id}/bans"),
                Option::<&()>::None,
            )
            .await?;
        if val.is_array() {
            Ok(serde_json::from_value(val)?)
        } else if let Some(arr) = val.get("bans") {
            Ok(serde_json::from_value(arr.clone())?)
        } else {
            Ok(Vec::new())
        }
    }

    pub async fn unban_server_member(&self, server_id: &str, user_id: &str) -> CoreResult<()> {
        let clean_id = server_id.trim();
        let clean_uid = user_id.trim();
        if clean_id.is_empty() || clean_uid.is_empty() {
            return Err(CoreError::InvalidArgument("Не указан пользователь".into()));
        }
        let _: Value = self
            .request_json(
                Method::DELETE,
                &format!("/api/servers/{clean_id}/bans/{clean_uid}"),
                Option::<&()>::None,
            )
            .await?;
        Ok(())
    }
}

fn validate_authoritative_manifest_origin_production(static_origin: &str) -> CoreResult<String> {
    let parsed = url::Url::parse(static_origin)?;
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() != "https" || !is_trusted_static_backend_host(host) {
        return Err(CoreError::UntrustedHost(format!(
            "refusing authoritative update manifest from untrusted origin: {static_origin}"
        )));
    }
    Ok(static_origin.trim_end_matches('/').to_string())
}

fn validate_authoritative_manifest_origin(static_origin: &str) -> CoreResult<String> {
    #[cfg(test)]
    {
        let parsed = url::Url::parse(static_origin)?;
        let host = parsed.host_str().unwrap_or("");
        if is_loopback_host(host) && matches!(parsed.scheme(), "http" | "https") {
            return Ok(static_origin.trim_end_matches('/').to_string());
        }
    }
    validate_authoritative_manifest_origin_production(static_origin)
}

fn is_trusted_fallback_tunnel_origin(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    is_valid_dynamic_tunnel_host(host) || is_trusted_static_backend_host(host)
}

fn parse_retry_after_secs(header_val: Option<&str>, body: &str) -> Option<u64> {
    if let Some(h) = header_val
        && let Ok(secs) = h.trim().parse::<u64>()
    {
        return Some(secs.clamp(1, 300));
    }
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        let from_json = val
            .get("retryAfterSec")
            .or_else(|| val.get("slowmodeRemaining"))
            .or_else(|| val.get("retryAfter"))
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.ceil() as u64)));
        if let Some(secs) = from_json {
            return Some(secs.clamp(1, 300));
        }
    }
    None
}

fn urlencoding_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::e2ee::encode_base64;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Minimal pure-tokio HTTP/1.1 mock server for deterministic Anti-TSPU integration tests.
    async fn spawn_mock_server<F, Fut>(handler: F) -> String
    where
        F: Fn(String, String, Vec<(String, String)>, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Vec<(String, String)>, Vec<u8>)> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };

                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.lines();
                    let first = lines.next().unwrap_or_default();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path = parts.next().unwrap_or("/").to_string();

                    let mut headers = Vec::new();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vl = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vl.parse().unwrap_or(0);
                            }
                            headers.push((kl, vl));
                        }
                    }

                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);

                    let (status, resp_headers, resp_body) = h(method, path, headers, body).await;
                    let mut out = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in resp_headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn mirror_probe_latches_16k_capped_when_probe_18k_fails() {
        let origin = spawn_mock_server(|_method, path, _hdrs, _body| async move {
            if path.contains("probe=18k") {
                (503, vec![], b"simulated 16k stall".to_vec())
            } else {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"serverName":"AstraTest"}"#.to_vec(),
                )
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        let cands = vec![MirrorCandidate {
            origin: origin.clone(),
            stagger_ms: 0,
        }];
        let res = client
            .discover_and_select_mirror(Some(&cands))
            .await
            .expect("discover");
        assert_eq!(res.origin, origin);
        assert!(res.route_16k_capped);
        assert!(client.is_route_16k_capped());
        assert_eq!(res.server_name.as_deref(), Some("AstraTest"));
    }

    #[tokio::test]
    async fn anti_tspu_slice_reassembly_preserves_bearer_and_omits_slice_header() {
        let full_payload = serde_json::to_vec(&json!({
            "channels": (0..400).map(|i| json!({"id": format!("ch_{i}"), "name": format!("Channel {i}")})).collect::<Vec<_>>()
        }))
        .unwrap();
        let full_arc = Arc::new(full_payload.clone());
        let saw_recursive_slice_hdr = Arc::new(AtomicBool::new(false));
        let slice_calls = Arc::new(AtomicUsize::new(0));

        let full_c = full_arc.clone();
        let bad_hdr = saw_recursive_slice_hdr.clone();
        let calls = slice_calls.clone();

        let origin = spawn_mock_server(move |_method, path, hdrs, _body| {
            let full = full_c.clone();
            let bad = bad_hdr.clone();
            let cnt = calls.clone();
            async move {
                let auth = hdrs
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                if auth != "Bearer tok_secret_123" {
                    return (403, vec![], b"missing bearer".to_vec());
                }
                let has_slice = hdrs.iter().any(|(k, _)| k == "x-astra-slice");

                if path.starts_with("/api/initial-data") {
                    assert!(has_slice, "initial request must send X-Astra-Slice: 1");
                    let first = &full[..2000];
                    let env = json!({
                        "__astraSliced": true,
                        "sliceId": "slc_test",
                        "totalBytes": full.len(),
                        "sliceLen": 2000,
                        "nextOffset": 2000,
                        "chunkB64": encode_base64(first),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&env).unwrap(),
                    );
                }

                if path.starts_with("/api/slice") {
                    if has_slice {
                        bad.store(true, Ordering::SeqCst);
                    }
                    cnt.fetch_add(1, Ordering::SeqCst);
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let len: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "len")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let end = (off + len).min(full.len());
                    let resp = json!({
                        "ok": true,
                        "offset": off,
                        "totalBytes": full.len(),
                        "done": end >= full.len(),
                        "chunkB64": encode_base64(&full[off..end]),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"not found".to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        client.set_bearer_token(Some("tok_secret_123".into()));
        client.set_route_16k_capped(true);

        let data = client.fetch_initial_data().await.expect("reassembled");
        assert_eq!(data.channels.len(), 400);
        assert!(!saw_recursive_slice_hdr.load(Ordering::SeqCst));
        assert!(slice_calls.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test]
    async fn chunked_media_download_and_view_once_upload_stepdown() {
        let media_bytes: Arc<Vec<u8>> =
            Arc::new((0..25_000usize).map(|i| (i % 251) as u8).collect());
        let uploaded_buf = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let saw_view_once_init = Arc::new(AtomicBool::new(false));
        let max_upload_chunk = Arc::new(AtomicUsize::new(0));

        let m_bytes = media_bytes.clone();
        let u_buf = uploaded_buf.clone();
        let vo_flag = saw_view_once_init.clone();
        let max_chk = max_upload_chunk.clone();

        let origin = spawn_mock_server(move |_method, path, hdrs, body| {
            let mb = m_bytes.clone();
            let ub = u_buf.clone();
            let vo = vo_flag.clone();
            let mc = max_chk.clone();
            async move {
                if path.starts_with("/api/media/chunk") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u.query_pairs().find(|(k, _)| k == "offset").unwrap().1.parse().unwrap();
                    let len: usize = u.query_pairs().find(|(k, _)| k == "len").unwrap().1.parse().unwrap();
                    // Simulate TSPU killing any chunk > 16 KB
                    if len > 16_000 {
                        return (502, vec![], b"tspu simulated drop".to_vec());
                    }
                    let end = (off + len).min(mb.len());
                    return (
                        200,
                        vec![
                            ("X-Total-Size".into(), mb.len().to_string()),
                            ("X-Mime-Type".into(), "image/webp".into()),
                        ],
                        mb[off..end].to_vec(),
                    );
                }

                if path == "/api/chat/upload/init" {
                    if hdrs.iter().any(|(k, v)| k == "x-astra-view-once" && v == "1") {
                        vo.store(true, Ordering::SeqCst);
                    }
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let total = v["totalSize"].as_u64().unwrap() as usize;
                    *ub.lock().await = vec![0u8; total];
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"uploadId":"upl_test_1","chunkSize":262144}"#.to_vec(),
                    );
                }

                if path.starts_with("/api/chat/upload/chunk") {
                    mc.fetch_max(body.len(), Ordering::SeqCst);
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u.query_pairs().find(|(k, _)| k == "offset").unwrap().1.parse().unwrap();
                    let mut guard = ub.lock().await;
                    guard[off..off + body.len()].copy_from_slice(&body);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }

                if path == "/api/chat/upload/complete" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"url":"/uploads/file_done.bin","fileName":"encrypted.bin","fileType":"application/AstraE2EE","viewOnce":true}"#.to_vec(),
                    );
                }
                (404, vec![], b"404".to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        client.set_bearer_token(Some("tok_up".into()));

        // Download starts un-capped (128 KB), fails >16 KB, steps down to 9.8 KB automatically
        let dl = client
            .download_media("/uploads/photo.webp", false)
            .await
            .expect("dl");
        assert!(dl.used_anti_tspu_stepdown);
        assert_eq!(dl.mime_type, "image/webp");
        assert_eq!(dl.bytes, *media_bytes);

        // Upload under 16 KB anti-TSPU sends <= 9200 B chunks and forwards X-Astra-View-Once: 1
        client.set_route_16k_capped(true);
        let payload: Vec<u8> = (0..22_000usize).map(|i| ((i * 7) % 256) as u8).collect();
        let att = client
            .upload_attachment(ChunkedUploadRequest {
                file_name: "encrypted.bin",
                mime_type: "application/AstraE2EE",
                data: &payload,
                view_once: true,
            })
            .await
            .expect("upload");

        assert_eq!(att.url, "/uploads/file_done.bin");
        assert!(saw_view_once_init.load(Ordering::SeqCst));
        assert!(max_upload_chunk.load(Ordering::SeqCst) <= 9_200);
        assert_eq!(*uploaded_buf.lock().await, payload);

        // Authoritative update manifest rejects trycloudflare
        let err = client
            .fetch_app_versions_authoritative(
                "https://species-council-scholar-slip.trycloudflare.com",
            )
            .await
            .expect_err("must reject trycloudflare");
        assert!(matches!(err, CoreError::UntrustedHost(_)));
    }

    #[tokio::test]
    async fn slice_rejects_spoofed_next_offset_and_validates_wire_contracts() {
        let saw_vo_path = Arc::new(AtomicBool::new(false));
        let saw_sa_data_key = Arc::new(AtomicBool::new(false));
        let vo_c = saw_vo_path.clone();
        let sa_c = saw_sa_data_key.clone();

        let origin = spawn_mock_server(move |_method, path, _headers, body| {
            let vo = vo_c.clone();
            let sa = sa_c.clone();
            async move {
                if path == "/api/spoof-slice" {
                    // Malicious envelope claiming nextOffset == totalBytes with empty chunkB64!
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"__astraSliced":true,"sliceId":"x","totalBytes":10000,"nextOffset":10000,"chunkB64":""}"#.to_vec(),
                    );
                }
                if path == "/api/messages/msg_42/consume-view-once" {
                    vo.store(true, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"messageId":"msg_42","text":"secret"}"#.to_vec(),
                    );
                }
                if path == "/api/socket-action" {
                    if let Ok(v) = serde_json::from_slice::<Value>(&body)
                        && v.get("data").is_some()
                        && v.get("payload").is_none()
                    {
                        sa.store(true, Ordering::SeqCst);
                    }
                    // Empty 204 No Content response must succeed cleanly via request_json_or_empty!
                    return (204, vec![], vec![]);
                }
                (404, vec![], br#"{"error":"not found"}"#.to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        client.set_bearer_token(Some("tok_test".into()));

        // Spoofed nextOffset >= totalBytes MUST fail as SlicedEnvelope (no NUL-fill bypass!)
        let err = client
            .request_bytes::<()>(Method::GET, "/api/spoof-slice", None)
            .await
            .expect_err("must reject spoofed nextOffset");
        assert!(matches!(err, CoreError::SlicedEnvelope(_)));

        // Wire contract alignment checks
        let vo = client
            .consume_view_once("dm:a_b", "msg_42")
            .await
            .expect("consume_view_once");
        assert!(vo.ok);
        assert!(saw_vo_path.load(Ordering::SeqCst));

        let sa = client
            .socket_action("chat:typing", &json!({"channelId": "general"}))
            .await
            .expect("socket_action 204");
        assert_eq!(sa, Value::Null);
        assert!(saw_sa_data_key.load(Ordering::SeqCst));

        // Untrusted fallbackTunnel validation
        assert!(!is_trusted_fallback_tunnel_origin(
            "https://evil.example.com"
        ));
        assert!(!is_trusted_fallback_tunnel_origin(
            "http://abc-123.trycloudflare.com"
        ));
        assert!(is_trusted_fallback_tunnel_origin(
            "https://abc-123.trycloudflare.com"
        ));
        assert!(is_trusted_fallback_tunnel_origin(
            "https://arlekin.com.ru:8443"
        ));
    }

    #[tokio::test]
    async fn mid_transfer_anti_tspu_stepdown_recovers_download_and_uncapped_upload() {
        // Media > 128 KB so chunk 0 succeeds at 128 KB and worker chunks must step down mid-transfer.
        let media_bytes: Arc<Vec<u8>> = Arc::new(
            (0..180_000usize)
                .map(|i| ((i * 13 + 7) % 251) as u8)
                .collect(),
        );
        let uploaded_buf = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let saw_large_upload_reject = Arc::new(AtomicBool::new(false));
        let saw_large_dl_worker_reject = Arc::new(AtomicBool::new(false));

        let mb = media_bytes.clone();
        let ub = uploaded_buf.clone();
        let up_rej = saw_large_upload_reject.clone();
        let dl_rej = saw_large_dl_worker_reject.clone();

        let origin = spawn_mock_server(move |_method, path, _hdrs, body| {
            let mb = mb.clone();
            let ub = ub.clone();
            let up_rej = up_rej.clone();
            let dl_rej = dl_rej.clone();
            async move {
                if path.starts_with("/api/media/chunk") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let len: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "len")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    // Allow probe chunk 0 (offset == 0) at 128 KB, then enforce 16 KB TSPU cap mid-transfer!
                    if off > 0 && len > 16_000 {
                        dl_rej.store(true, Ordering::SeqCst);
                        return (502, vec![], b"mid-transfer tspu drop".to_vec());
                    }
                    let end = (off + len).min(mb.len());
                    return (
                        200,
                        vec![
                            ("X-Total-Size".into(), mb.len().to_string()),
                            ("X-Mime-Type".into(), "application/octet-stream".into()),
                        ],
                        mb[off..end].to_vec(),
                    );
                }

                if path == "/api/chat/upload/init" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let total = v["totalSize"].as_u64().unwrap() as usize;
                    *ub.lock().await = vec![0u8; total];
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"uploadId":"upl_stepdown","chunkSize":262144}"#.to_vec(),
                    );
                }

                if path.starts_with("/api/chat/upload/chunk") {
                    if body.len() > 16_000 {
                        up_rej.store(true, Ordering::SeqCst);
                        return (502, vec![], b"upload tspu drop".to_vec());
                    }
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let mut guard = ub.lock().await;
                    guard[off..off + body.len()].copy_from_slice(&body);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }

                if path == "/api/chat/upload/complete" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"url":"/uploads/stepdown.bin"}"#.to_vec(),
                    );
                }
                (404, vec![], b"404".to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        client.set_bearer_token(Some("tok_stepdown".into()));
        assert!(!client.is_route_16k_capped());

        // 1. Download: probe chunk 0 succeeds at 128 KB, worker chunk must step down to 9.8 KB
        let dl = client
            .download_media("/uploads/big.bin", false)
            .await
            .expect("mid-transfer download step-down must succeed");
        assert!(saw_large_dl_worker_reject.load(Ordering::SeqCst));
        assert!(dl.used_anti_tspu_stepdown);
        assert_eq!(dl.bytes, *media_bytes);

        // 2. Upload: starts uncapped (route_16k_capped == false), first >16 KB chunk fails and must step down to 9.2 KB
        let payload: Vec<u8> = (0..40_000usize)
            .map(|i| ((i * 11 + 3) % 256) as u8)
            .collect();
        let att = client
            .upload_attachment(ChunkedUploadRequest {
                file_name: "big.bin",
                mime_type: "application/octet-stream",
                data: &payload,
                view_once: false,
            })
            .await
            .expect("uncapped upload must automatically step down to 9.2 KB");
        assert!(saw_large_upload_reject.load(Ordering::SeqCst));
        assert_eq!(att.url, "/uploads/stepdown.bin");
        assert_eq!(*uploaded_buf.lock().await, payload);
    }

    #[tokio::test]
    async fn chunked_download_and_upload_abort_remaining_workers_on_fatal_error() {
        let dl_requests = Arc::new(AtomicUsize::new(0));
        let up_requests = Arc::new(AtomicUsize::new(0));
        let dl_total = 600_000usize; // ~62 anti-TSPU chunks

        let dl_cnt = dl_requests.clone();
        let up_cnt = up_requests.clone();

        let origin = spawn_mock_server(move |_method, path, _hdrs, _body| {
            let dl_cnt = dl_cnt.clone();
            let up_cnt = up_cnt.clone();
            async move {
                if path.starts_with("/api/media/chunk") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let len: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "len")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    if off == 0 {
                        let end = len.min(dl_total);
                        return (
                            200,
                            vec![
                                ("X-Total-Size".into(), dl_total.to_string()),
                                ("X-Mime-Type".into(), "application/octet-stream".into()),
                            ],
                            vec![0xAA; end],
                        );
                    }
                    dl_cnt.fetch_add(1, Ordering::SeqCst);
                    if off == 9_800 {
                        return (404, vec![], b"missing chunk".to_vec());
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let end = (off + len).min(dl_total);
                    return (
                        200,
                        vec![("X-Total-Size".into(), dl_total.to_string())],
                        vec![0xBB; end - off],
                    );
                }

                if path == "/api/chat/upload/init" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"uploadId":"upl_abort","chunkSize":262144}"#.to_vec(),
                    );
                }

                if path.starts_with("/api/chat/upload/chunk") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    up_cnt.fetch_add(1, Ordering::SeqCst);
                    if off == 0 {
                        return (403, vec![], b"forbidden upload".to_vec());
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }

                (404, vec![], b"404".to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("client");
        client.set_bearer_token(Some("tok_abort".into()));
        client.set_route_16k_capped(true);

        // 1. Download: fatal 404 on chunk 1 must abort sibling workers instead of fetching all ~62 chunks
        let dl_err = client
            .download_media("/uploads/abort_test.bin", false)
            .await
            .expect_err("download must fail with 404");
        assert!(matches!(dl_err, CoreError::HttpStatus { status: 404, .. }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let dl_settled = dl_requests.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(220)).await;
        let dl_after = dl_requests.load(Ordering::SeqCst);
        assert_eq!(
            dl_settled, dl_after,
            "detached download workers kept issuing requests after fatal error"
        );
        assert!(
            dl_after <= 12,
            "expected aborted download workers to stop early, got {dl_after} requests"
        );

        // 2. Upload: fatal 403 on chunk 0 must abort sibling workers instead of uploading all ~44 chunks
        let payload = vec![0x55u8; 400_000];
        let up_err = client
            .upload_attachment(ChunkedUploadRequest {
                file_name: "abort.bin",
                mime_type: "application/octet-stream",
                data: &payload,
                view_once: false,
            })
            .await
            .expect_err("upload must fail with 403");
        assert!(matches!(up_err, CoreError::HttpStatus { status: 403, .. }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let up_settled = up_requests.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(220)).await;
        let up_after = up_requests.load(Ordering::SeqCst);
        assert_eq!(
            up_settled, up_after,
            "detached upload workers kept issuing requests after fatal error"
        );
        assert!(
            up_after <= 10,
            "expected aborted upload workers to stop early, got {up_after} requests"
        );
    }

    #[tokio::test]
    async fn slice_reassembly_forwards_extra_bearer_and_uses_target_url_origin() {
        // 1. Verify-session returns a SlicedEnvelope and requires the exact Authorization: Bearer header on /api/slice
        let verify_full = serde_json::to_vec(&json!({
            "success": true,
            "user": {
                "id": "usr_slice_auth",
                "username": "alice",
                "displayName": "Alice",
                "avatar": "🦊",
                "role": "user",
                "pinnedChannelIds": (0..120).map(|i| format!("ch_{i:04}")).collect::<Vec<_>>()
            }
        }))
        .unwrap();
        let verify_full_arc = Arc::new(verify_full);

        let verify_arc_c = verify_full_arc.clone();
        let active_hit_for_manifest_slice = Arc::new(AtomicBool::new(false));
        let active_hit_c = active_hit_for_manifest_slice.clone();

        let active_origin = spawn_mock_server(move |_method, path, hdrs, _body| {
            let full = verify_arc_c.clone();
            let hit = active_hit_c.clone();
            async move {
                let auth = hdrs
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                if path == "/api/auth/verify-session" {
                    if auth != "Bearer tok_verify_slice" {
                        return (401, vec![], br#"{"error":"missing auth"}"#.to_vec());
                    }
                    let first = &full[..128];
                    let env = json!({
                        "__astraSliced": true,
                        "sliceId": "slc_verify",
                        "totalBytes": full.len(),
                        "sliceLen": 512,
                        "nextOffset": first.len(),
                        "chunkB64": encode_base64(first),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&env).unwrap(),
                    );
                }
                if path.starts_with("/api/slice") {
                    if path.contains("slc_manifest") {
                        hit.store(true, Ordering::SeqCst);
                        return (404, vec![], br#"{"error":"wrong origin"}"#.to_vec());
                    }
                    if auth != "Bearer tok_verify_slice" {
                        return (403, vec![], br#"{"error":"slice auth mismatch"}"#.to_vec());
                    }
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let len: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "len")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let end = (off + len).min(full.len());
                    let resp = json!({
                        "ok": true,
                        "offset": off,
                        "totalBytes": full.len(),
                        "chunkB64": encode_base64(&full[off..end]),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"not found".to_vec())
            }
        })
        .await;

        // 2. Separate static origin serving /api/app-versions as a SlicedEnvelope
        let manifest_full = serde_json::to_vec(&json!({
            "windows": {
                "version": "2.9.9",
                "versionCode": 99,
                "url": "/uploads/win/Astra.exe",
                "sha256": "deadbeef",
                "notes": "x".repeat(1200)
            }
        }))
        .unwrap();
        let manifest_arc = Arc::new(manifest_full);
        let manifest_c = manifest_arc.clone();

        let static_origin = spawn_mock_server(move |_method, path, _hdrs, _body| {
            let full = manifest_c.clone();
            async move {
                if path == "/api/app-versions" {
                    let first = &full[..128];
                    let env = json!({
                        "__astraSliced": true,
                        "sliceId": "slc_manifest",
                        "totalBytes": full.len(),
                        "sliceLen": 512,
                        "nextOffset": first.len(),
                        "chunkB64": encode_base64(first),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&env).unwrap(),
                    );
                }
                if path.starts_with("/api/slice") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "offset")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let len: usize = u
                        .query_pairs()
                        .find(|(k, _)| k == "len")
                        .unwrap()
                        .1
                        .parse()
                        .unwrap();
                    let end = (off + len).min(full.len());
                    let resp = json!({
                        "ok": true,
                        "offset": off,
                        "totalBytes": full.len(),
                        "chunkB64": encode_base64(&full[off..end]),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"not found".to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&active_origin).expect("client");
        client.set_route_16k_capped(true);
        // Note: client.bearer_token() is None (just like startup restore_session -> verify_session_strict)
        match client.verify_session_strict("tok_verify_slice").await {
            VerifySessionStrictResult::Valid { user, .. } => {
                assert_eq!(user.id, "usr_slice_auth");
            }
            other => panic!("expected Valid on sliced verify-session, got {other:?}"),
        }

        let manifest = client
            .fetch_app_versions_authoritative(&static_origin)
            .await
            .expect(
                "sliced manifest from distinct static origin must reassemble from static_origin",
            );
        assert!(!active_hit_for_manifest_slice.load(Ordering::SeqCst));
        assert_eq!(manifest.windows.unwrap().version, "2.9.9");
    }

    #[tokio::test]
    async fn qr_poll_network_error_never_leaks_secret_or_token_query_params() {
        // Bind and immediately drop a loopback listener to obtain a deterministically closed port.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed_addr = listener.local_addr().expect("addr");
        drop(listener);

        let origin = format!("http://{closed_addr}");
        let client = AstraHttpClient::new(&origin).expect("client");

        let err1 = client
            .poll_qr_login("qr_public_id", "top_secret_qr_val_999")
            .await
            .expect_err("poll against closed port must fail");
        let msg1 = err1.to_string();
        assert!(
            !msg1.contains("top_secret_qr_val_999"),
            "QR secret leaked into error string: {msg1}"
        );
        assert!(
            !msg1.contains("secret="),
            "query string leaked into error string: {msg1}"
        );

        let err2 = client
            .poll_qr_login("legacy_secret_qr_tok_888", "")
            .await
            .expect_err("legacy poll against closed port must fail");
        let msg2 = err2.to_string();
        assert!(
            !msg2.contains("legacy_secret_qr_tok_888"),
            "QR legacy token leaked into error string: {msg2}"
        );
    }

    #[tokio::test]
    async fn profile_and_user_info_http_contracts_work_and_handle_errors() {
        use crate::models::UpdateProfileRequest;

        let origin = spawn_mock_server(|method, path, _headers, body| async move {
            let body_str = String::from_utf8_lossy(&body).to_string();
            match (method.as_str(), path.as_str()) {
                ("POST", "/api/user/profile") => {
                    let parsed: serde_json::Value = serde_json::from_str(&body_str).unwrap();
                    assert_eq!(parsed["displayName"], "Arlekin Prime");
                    assert_eq!(parsed["bannerPresetId"], "aurora");
                    let resp = serde_json::json!({
                        "success": true,
                        "user": {
                            "id": "usr_1",
                            "username": "arlekin",
                            "displayName": "Arlekin Prime",
                            "bannerPresetId": "aurora",
                            "statusEmoji": "🚀",
                            "statusText": "Building",
                            "hideRoleBadge": true
                        }
                    });
                    (200, vec![], resp.to_string().into_bytes())
                }
                ("GET", "/api/user/info/usr%2042") => {
                    let resp = serde_json::json!({
                        "user": {
                            "id": "usr 42",
                            "username": "bob",
                            "displayName": "Bob"
                        }
                    });
                    (200, vec![], resp.to_string().into_bytes())
                }
                ("GET", "/api/user/info/missing") => (
                    404,
                    vec![],
                    r#"{"error":"Пользователь не найден"}"#.as_bytes().to_vec(),
                ),
                _ => (404, vec![], br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).unwrap();
        client.set_bearer_token(Some("tok_test".to_string()));

        let updated = client
            .update_profile(&UpdateProfileRequest {
                display_name: Some("Arlekin Prime".to_string()),
                banner_preset_id: Some("aurora".to_string()),
                status_emoji: Some("🚀".to_string()),
                status_text: Some("Building".to_string()),
                hide_role_badge: Some(true),
                ..Default::default()
            })
            .await
            .expect("update_profile succeeds");
        assert_eq!(updated.display_name, "Arlekin Prime");
        assert_eq!(updated.banner_preset_id.as_deref(), Some("aurora"));
        assert_eq!(updated.hide_role_badge, Some(true));

        let fetched = client
            .fetch_user_info("usr 42")
            .await
            .expect("fetch_user_info escapes id");
        assert_eq!(fetched.id, "usr 42");
        assert_eq!(fetched.username, "bob");

        let err = client
            .fetch_user_info("missing")
            .await
            .expect_err("404 maps to CoreError");
        assert_eq!(err.api_error_message(), "Пользователь не найден");
    }

    #[tokio::test]
    async fn admin_endpoints_serialize_and_handle_forbidden_status() {
        let origin = spawn_mock_server(|method, path, _headers, body| async move {
            let body_json: serde_json::Value = if body.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null)
            };
            match (method.as_str(), path.as_str()) {
                ("GET", "/api/admin/users") => (
                    200,
                    vec![],
                    serde_json::json!({
                        "users": [{
                            "id": "usr_2",
                            "username": "mod",
                            "displayName": "Moderator",
                            "role": "moderator",
                            "sessions": [{"deviceInfo": "Windows", "ip": "1.2.3.4", "lastSeen": 1000}]
                        }]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                ("POST", "/api/admin/toggle-ban") => {
                    assert_eq!(body_json["userId"], "usr_2");
                    assert_eq!(body_json["isBanned"], true);
                    (200, vec![], br#"{"success":true,"isBanned":true}"#.to_vec())
                }
                ("POST", "/api/admin/set-role") => {
                    assert_eq!(body_json["userId"], "usr_2");
                    assert_eq!(body_json["role"], "user");
                    (
                        200,
                        vec![],
                        br#"{"user":{"id":"usr_2","username":"mod","role":"user"}}"#.to_vec(),
                    )
                }
                ("POST", "/api/admin/set-title") => {
                    assert_eq!(body_json["userId"], "usr_2");
                    assert_eq!(body_json["customTitle"], "VIP");
                    assert_eq!(body_json["customTitleColor"], "#10B981");
                    assert_eq!(body_json["hideRoleBadge"], true);
                    (
                        200,
                        vec![],
                        br##"{"user":{"id":"usr_2","username":"mod","customTitle":"VIP","customTitleColor":"#10B981","hideRoleBadge":true}}"##
                            .to_vec(),
                    )
                }
                ("GET", "/api/admin/server-health") => (
                    200,
                    vec![],
                    serde_json::json!({
                        "ok": true,
                        "cpuCount": 8,
                        "cpuPercent": 12.5,
                        "memTotalMb": 16384,
                        "memUsedMb": 4096,
                        "memPercent": 25,
                        "counts": {"users": 10, "onlineUsers": 3, "messages": 500},
                        "services": {"astra": "active"}
                    })
                    .to_string()
                    .into_bytes(),
                ),
                ("POST", "/api/admin/backup-now") => (
                    200,
                    vec![],
                    br#"{"success":true,"backups":[{"name":"b1.tar.gz","sizeBytes":2048,"createdAt":999}]}"#
                        .to_vec(),
                ),
                _ => (403, vec![], br#"{"error":"Forbidden"}"#.to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).unwrap();
        client.set_bearer_token(Some("tok_admin".to_string()));

        let users = client.fetch_admin_users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].sessions[0].ip, "1.2.3.4");

        let ban = client.admin_toggle_ban("usr_2", true).await.unwrap();
        assert!(ban.success && ban.is_banned);

        let role_user = client.admin_set_role("usr_2", "user").await.unwrap();
        assert_eq!(role_user.role, "user");

        let titled = client
            .admin_set_title("usr_2", "VIP", Some("#10B981"), Some(true))
            .await
            .unwrap();
        assert_eq!(titled.custom_title.as_deref(), Some("VIP"));
        assert_eq!(titled.custom_title_color.as_deref(), Some("#10B981"));
        assert_eq!(titled.hide_role_badge, Some(true));

        let health = client.fetch_server_health().await.unwrap();
        assert!(health.ok);
        assert_eq!(health.counts.users, 10);

        let backup = client.trigger_server_backup_now().await.unwrap();
        assert!(backup.success);
        assert_eq!(backup.backups.len(), 1);
    }

    #[tokio::test]
    async fn feedback_and_security_endpoints_roundtrip_and_handle_errors() {
        use crate::models::{
            CreateFeedbackRequest, FeedbackCategory, FeedbackStatus, ReplyFeedbackRequest,
            RevokeSessionRequest,
        };

        let origin = spawn_mock_server(|method, path, _headers, body| async move {
            let body_json: serde_json::Value = if body.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null)
            };
            let ticket = serde_json::json!({
                "id": "fb_1",
                "userId": "usr_1",
                "username": "arlekin",
                "category": "idea",
                "status": "open",
                "text": "Dark mode",
                "createdAt": 100,
                "updatedAt": 200
            });
            match (method.as_str(), path.as_str()) {
                ("GET", "/api/feedback") => (
                    200,
                    vec![],
                    serde_json::json!({"ok": true, "tickets": [ticket], "unreadCount": 1})
                        .to_string()
                        .into_bytes(),
                ),
                ("POST", "/api/feedback") => {
                    assert_eq!(body_json["attachments"][0]["fileName"], "bug.png");
                    let mut created = ticket.clone();
                    created["attachments"] = body_json["attachments"].clone();
                    (
                        200,
                        vec![],
                        serde_json::json!({"ticket": created})
                            .to_string()
                            .into_bytes(),
                    )
                }
                ("POST", "/api/feedback/fb_1/reply") => {
                    assert_eq!(body_json["attachments"][0]["fileName"], "fix.png");
                    (
                        200,
                        vec![],
                        serde_json::json!({
                            "ticket": {
                                "id": "fb_1",
                                "status": "answered",
                                "text": "Dark mode",
                                "replies": [{
                                    "id": "rep_1",
                                    "text": "Done",
                                    "isDeveloper": true,
                                    "attachments": body_json["attachments"],
                                    "timestamp": 250
                                }]
                            }
                        })
                        .to_string()
                        .into_bytes(),
                    )
                }
                ("POST", "/api/feedback/fb_1/status") => {
                    assert_eq!(body_json["status"], "resolved");
                    (
                        200,
                        vec![],
                        serde_json::json!({"ticket": {"id": "fb_1", "status": "resolved"}})
                            .to_string()
                            .into_bytes(),
                    )
                }
                ("POST", "/api/feedback/fb_1/read") => (
                    200,
                    vec![],
                    serde_json::json!({"ticket": {"id": "fb_1", "unreadByUser": false}})
                        .to_string()
                        .into_bytes(),
                ),
                ("DELETE", "/api/feedback/fb_1") => (200, vec![], Vec::new()),
                ("POST", "/api/user/change-password") => {
                    if body_json["currentPassword"] == "wrong" {
                        (
                            400,
                            vec![],
                            r#"{"error":"Неверный текущий пароль"}"#
                                .as_bytes()
                                .to_vec(),
                        )
                    } else if body_json["currentPassword"] == "expired" {
                        (401, vec![], br#"{"error":"Unauthorized"}"#.to_vec())
                    } else {
                        (200, vec![], br#"{"success":true}"#.to_vec())
                    }
                }
                ("GET", "/api/user/sessions") => (
                    200,
                    vec![],
                    br#"{"sessions":[{"id":"ses_1","deviceInfo":"Windows","ip":"127.0.0.1","isCurrent":true,"lastSeen":500}]}"#
                        .to_vec(),
                ),
                ("POST", "/api/user/sessions/revoke") => {
                    assert_eq!(body_json["revokeAllOthers"], true);
                    (
                        200,
                        vec![],
                        br#"{"success":true,"revokedCount":2,"sessions":[{"id":"ses_1","isCurrent":true}]}"#
                            .to_vec(),
                    )
                }
                ("GET", "/api/user/2fa/status") => (
                    200,
                    vec![],
                    br#"{"ok":true,"enabled":false,"backupCodesLeft":0}"#.to_vec(),
                ),
                ("POST", "/api/user/2fa/setup") => (
                    200,
                    vec![],
                    br#"{"ok":true,"secretBase32":"JBSWY3DPEHPK3PXP","otpauthUrl":"otpauth://totp/Astra","backupCodes":["AAA-111"]}"#
                        .to_vec(),
                ),
                ("POST", "/api/user/2fa/enable") => {
                    assert_eq!(body_json["code"], "123456");
                    (
                        200,
                        vec![],
                        br#"{"ok":true,"enabled":true,"backupCodesLeft":1}"#.to_vec(),
                    )
                }
                ("POST", "/api/user/2fa/disable") => (
                    200,
                    vec![],
                    br#"{"ok":true,"enabled":false,"backupCodesLeft":0}"#.to_vec(),
                ),
                _ => (404, vec![], br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).unwrap();
        client.set_bearer_token(Some("tok_user".to_string()));

        let list = client.fetch_feedback().await.unwrap();
        assert_eq!(list.tickets.len(), 1);
        assert_eq!(list.unread_count, 1);

        let created = client
            .create_feedback(&CreateFeedbackRequest {
                text: "Dark mode".to_string(),
                category: FeedbackCategory::Idea,
                attachments: vec![crate::models::NexusAttachment {
                    url: "/uploads/bug.png".to_string(),
                    file_name: Some("bug.png".to_string()),
                    file_type: Some("image/png".to_string()),
                    size: Some(512),
                    ..Default::default()
                }],
            })
            .await
            .unwrap();
        assert_eq!(created.id, "fb_1");
        assert_eq!(created.attachments.len(), 1);
        assert_eq!(created.attachments[0].file_name.as_deref(), Some("bug.png"));

        let replied = client
            .reply_feedback(
                "fb_1",
                &ReplyFeedbackRequest {
                    text: "Done".to_string(),
                    attachments: vec![crate::models::NexusAttachment {
                        url: "/uploads/fix.png".to_string(),
                        file_name: Some("fix.png".to_string()),
                        file_type: Some("image/png".to_string()),
                        size: Some(256),
                        ..Default::default()
                    }],
                    status: Some(FeedbackStatus::Answered),
                },
            )
            .await
            .unwrap();
        assert_eq!(replied.status, FeedbackStatus::Answered);
        assert_eq!(replied.replies[0].attachments.len(), 1);
        assert_eq!(
            replied.replies[0].attachments[0].file_name.as_deref(),
            Some("fix.png")
        );

        let resolved = client
            .set_feedback_status("fb_1", FeedbackStatus::Resolved)
            .await
            .unwrap();
        assert_eq!(resolved.status, FeedbackStatus::Resolved);

        let read = client.mark_feedback_read("fb_1").await.unwrap();
        assert!(!read.unread_by_user);

        client.delete_feedback("fb_1").await.unwrap();

        let pw_err = client
            .change_password("wrong", "new_pass_123")
            .await
            .expect_err("wrong current password returns 400");
        assert_eq!(pw_err.api_error_message(), "Неверный текущий пароль");
        let unauth_err = client
            .change_password("expired", "new_pass_123")
            .await
            .expect_err("401 maps to Unauthorized");
        assert!(matches!(unauth_err, CoreError::Unauthorized));
        client
            .change_password("old_pass", "new_pass_123")
            .await
            .unwrap();

        let sessions = client.fetch_user_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        let revoked = client
            .revoke_user_session(&RevokeSessionRequest {
                session_id: None,
                revoke_all_others: Some(true),
            })
            .await
            .unwrap();
        assert_eq!(revoked.revoked_count, 2);

        let s0 = client.fetch_2fa_status().await.unwrap();
        assert!(!s0.enabled);
        let setup = client.setup_2fa("pw").await.unwrap();
        assert_eq!(setup.secret_base32, "JBSWY3DPEHPK3PXP");
        let s1 = client.enable_2fa("123456").await.unwrap();
        assert!(s1.enabled);
        let s2 = client.disable_2fa("pw", "123456").await.unwrap();
        assert!(!s2.enabled);
    }

    #[tokio::test]
    async fn loopback_bypasses_configured_proxy_even_without_no_proxy_env() {
        assert_eq!(merge_loopback_no_proxy(None), LOOPBACK_NO_PROXY_LIST);
        assert_eq!(
            merge_loopback_no_proxy(Some("corp.local")),
            format!("corp.local,{LOOPBACK_NO_PROXY_LIST}")
        );
        assert_eq!(merge_loopback_no_proxy(Some(" corp.local, * ")), "*");

        // Obtain a deterministically closed TCP port to act as an unreachable proxy.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind closed");
        let closed_addr = closed_listener.local_addr().expect("closed addr");
        drop(closed_listener);
        let dead_proxy = format!("http://{closed_addr}");

        let live_origin = spawn_mock_server(|_method, path, _hdrs, _body| async move {
            if path == "/ping" {
                (200, vec![], b"pong".to_vec())
            } else {
                (404, vec![], b"nope".to_vec())
            }
        })
        .await;

        let client = apply_proxy_env_values(
            reqwest::Client::builder(),
            false,
            false,
            None,
            Some(&dead_proxy),
            Some(&dead_proxy),
            None,
        )
        .timeout(Duration::from_secs(2))
        .build()
        .expect("build loopback-safe client");

        let resp = client
            .get(format!("{live_origin}/ping"))
            .send()
            .await
            .expect("loopback request must bypass HTTP_PROXY even with NO_PROXY unset");
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.text().await.unwrap(), "pong");
    }

    #[tokio::test]
    async fn create_poll_and_ttt_endpoints_serialize_and_handle_fallback() {
        let calls = Arc::new(tokio::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let calls_srv = Arc::clone(&calls);

        let origin = spawn_mock_server(move |method, path, _hdrs, body| {
            let calls_srv = Arc::clone(&calls_srv);
            async move {
                let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                calls_srv.lock().await.push((path.clone(), json_body));
                match (method.as_str(), path.as_str()) {
                    ("POST", "/api/polls/create") => {
                        let resp = json!({
                            "success": true,
                            "message": {
                                "id": "msg_poll_1",
                                "channelId": "general",
                                "userId": "u1",
                                "text": "Опрос: Куда идём?",
                                "timestamp": 1700000000000i64,
                                "poll": {
                                    "id": "poll_1",
                                    "question": "Куда идём?",
                                    "multiple": true,
                                    "anonymous": false,
                                    "options": [
                                        { "id": "o1", "text": "Кафе", "count": 0 },
                                        { "id": "o2", "text": "Кино", "count": 0 }
                                    ]
                                }
                            }
                        });
                        (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            resp.to_string().into_bytes(),
                        )
                    }
                    ("POST", "/api/games/ttt/create") => (
                        404,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"error":"not found"}"#.to_vec(),
                    ),
                    ("POST", "/api/games/ttt") => {
                        let resp = json!({
                            "message": {
                                "id": "msg_ttt_1",
                                "channelId": "general",
                                "userId": "u1",
                                "text": "Крестики-нолики",
                                "timestamp": 1700000001000i64,
                                "game": {
                                    "kind": "ttt",
                                    "xUserId": "u1",
                                    "turn": "X",
                                    "board": [null, null, null, null, null, null, null, null, null]
                                }
                            }
                        });
                        (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            resp.to_string().into_bytes(),
                        )
                    }
                    _ => (404, vec![], Vec::new()),
                }
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_bearer_token(Some("tok_test".into()));

        let poll_msg = client
            .create_poll(
                "general",
                "Куда идём?",
                &["Кафе".into(), "Кино".into()],
                true,
                false,
            )
            .await
            .expect("create_poll")
            .expect("wrapped message");
        assert_eq!(poll_msg.id, "msg_poll_1");
        let poll = poll_msg.poll.expect("poll payload");
        assert_eq!(poll.question, "Куда идём?");
        assert!(poll.multiple);
        assert_eq!(poll.options.len(), 2);

        let ttt_msg = client
            .create_tic_tac_toe("general")
            .await
            .expect("create_tic_tac_toe with 404 fallback")
            .expect("ttt message");
        assert_eq!(ttt_msg.id, "msg_ttt_1");
        assert_eq!(ttt_msg.game.expect("ttt game").x_user_id, "u1");

        let recorded = calls.lock().await;
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].0, "/api/polls/create");
        assert_eq!(recorded[0].1["channelId"], "general");
        assert_eq!(recorded[0].1["question"], "Куда идём?");
        assert_eq!(recorded[1].0, "/api/games/ttt/create");
        assert_eq!(recorded[2].0, "/api/games/ttt");
        assert_eq!(recorded[2].1["channelId"], "general");
    }

    #[test]
    fn proxy_url_resolution_matches_scheme_and_respects_no_proxy_and_loopback() {
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "wss://arlekin.com.ru:8443/socket.io/",
                false,
                false,
                Some("socks5://127.0.0.1:1080"),
                Some("127.0.0.1:2080"),
                Some("http://127.0.0.1:2081"),
                None,
            )
            .as_deref(),
            Some("http://127.0.0.1:2081")
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "ws://arlekin.com.ru:8080/socket.io/",
                false,
                false,
                Some("socks5://127.0.0.1:1080"),
                Some("127.0.0.1:2080"),
                Some("http://127.0.0.1:2081"),
                None,
            )
            .as_deref(),
            Some("http://127.0.0.1:2080")
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "wss://arlekin.com.ru:8443/socket.io/",
                false,
                false,
                Some("socks5://127.0.0.1:1080"),
                None,
                None,
                Some(".example.com, *.internal"),
            )
            .as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "wss://sub.arlekin.com.ru:8443/socket.io/",
                false,
                false,
                None,
                None,
                Some("http://127.0.0.1:2080"),
                Some(".arlekin.com.ru"),
            ),
            None
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "ws://127.0.0.1:12345/socket.io/",
                false,
                false,
                Some("http://127.0.0.1:2080"),
                Some("http://127.0.0.1:2080"),
                Some("http://127.0.0.1:2080"),
                None,
            ),
            None
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env(
                "wss://31.57.13.130:8443/socket.io/",
                true,
                false,
                Some("http://127.0.0.1:2080"),
                None,
                Some("http://127.0.0.1:2080"),
                None,
            ),
            None
        );
        let _ = apply_proxy_env_values(
            reqwest::Client::builder(),
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .build()
        .expect("system-proxy enabled builder");
    }

    #[test]
    fn production_authoritative_manifest_origin_rejects_loopback_and_untrusted_hosts() {
        assert!(
            validate_authoritative_manifest_origin_production("http://127.0.0.1:8080").is_err()
        );
        assert!(
            validate_authoritative_manifest_origin_production("https://127.0.0.1:8443").is_err()
        );
        assert!(
            validate_authoritative_manifest_origin_production("http://arlekin.com.ru").is_err()
        );
        assert!(
            validate_authoritative_manifest_origin_production("https://foo.trycloudflare.com")
                .is_err()
        );
        assert_eq!(
            validate_authoritative_manifest_origin_production("https://arlekin.com.ru:8443/")
                .unwrap(),
            "https://arlekin.com.ru:8443"
        );
    }

    #[tokio::test]
    async fn fetch_stickers_gifs_and_custom_emojis_parse_wire_and_surface_errors() {
        let fail_status = Arc::new(AtomicUsize::new(0));
        let seen_paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let fail_srv = fail_status.clone();
        let seen_srv = seen_paths.clone();

        let origin = spawn_mock_server(move |_method, path, _headers, _body| {
            let fail_code = fail_srv.load(Ordering::Acquire);
            seen_srv.lock().push(path.clone());
            async move {
                if fail_code != 0 {
                    return (
                        fail_code as u16,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"Сервис временно недоступен"}"#.as_bytes().to_vec(),
                    );
                }
                if path == "/api/stickers" {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"packs":[{"id":"astra_neon","name":"Astra Neon","icon":"⚡","stickers":[{"id":"stk_voice","title":"Го в войс!","emoji":"🎙️","url":"/uploads/stickers/stk_voice.webp?v=2","width":512,"height":512,"extra":true}]}]}"#.as_bytes().to_vec(),
                    )
                } else if path == "/api/gifs/trending" {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"gifs":[{"id":"ten_1","title":"Cat Dance","url":"/uploads/gifcache/ten_1__cat.gif","previewUrl":"/uploads/gifcache/ten_1__cat.gif?preview=1","mp4Url":null,"width":320,"height":240}]}"#.to_vec(),
                    )
                } else if path.starts_with("/api/gifs/search?q=") {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"query":"кот lol","gifs":[{"id":"ten_2","title":"Funny Cat","url":"/uploads/gifcache/ten_2__funny.gif","previewUrl":"/uploads/gifcache/ten_2__funny.gif?preview=1"}]}"#.as_bytes().to_vec(),
                    )
                } else if path == "/api/emojis" {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"emojis":[{"id":"ce_1","name":"pepe_love","url":"/uploads/emojis/pepe.webp","animated":true}]}"#.to_vec(),
                    )
                } else {
                    (404, vec![], br#"{"error":"not found"}"#.to_vec())
                }
            }
        })
        .await;

        let client = AstraHttpClient::new(origin).expect("client");
        client.set_bearer_token(Some("tok_test".into()));

        let packs = client.fetch_stickers().await.expect("stickers");
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].id, "astra_neon");
        assert_eq!(
            packs[0].stickers[0].url,
            "/uploads/stickers/stk_voice.webp?v=2"
        );

        let trending = client.fetch_trending_gifs().await.expect("trending");
        assert_eq!(trending.len(), 1);
        assert_eq!(trending[0].id, "ten_1");
        assert_eq!(trending[0].width, Some(320));

        let empty_q = client
            .search_gifs("   ")
            .await
            .expect("empty delegates to trending");
        assert_eq!(empty_q[0].id, "ten_1");

        let searched = client.search_gifs("кот lol").await.expect("search");
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id, "ten_2");
        assert!(
            seen_paths
                .lock()
                .iter()
                .any(|p| p == "/api/gifs/search?q=%D0%BA%D0%BE%D1%82%20lol")
        );

        let emojis = client.fetch_custom_emojis().await.expect("emojis");
        assert_eq!(emojis.len(), 1);
        assert_eq!(emojis[0].name, "pepe_love");
        assert_eq!(emojis[0].animated, Some(true));

        fail_status.store(500, Ordering::Release);
        let err500 = client.fetch_stickers().await.unwrap_err();
        assert_eq!(err500.api_error_message(), "Сервис временно недоступен");

        fail_status.store(401, Ordering::Release);
        let err401 = client.search_gifs("cat").await.unwrap_err();
        assert!(matches!(err401, CoreError::Unauthorized));
    }

    #[tokio::test]
    async fn friends_endpoints_serialize_parse_wire_and_handle_errors() {
        let seen_requests = Arc::new(parking_lot::Mutex::new(
            Vec::<(String, String, Value)>::new(),
        ));
        let force_err = Arc::new(AtomicUsize::new(0));
        let seen_srv = seen_requests.clone();
        let err_srv = force_err.clone();

        let origin = spawn_mock_server(move |method, path, _headers, body| {
            let parsed_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            seen_srv
                .lock()
                .push((method.clone(), path.clone(), parsed_body));
            let err_code = err_srv.load(Ordering::Acquire);
            async move {
                if err_code == 400 {
                    return (
                        400,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"Заявка уже отправлена"}"#.as_bytes().to_vec(),
                    );
                }
                if err_code == 404 {
                    return (
                        404,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"Заявка не найдена"}"#.as_bytes().to_vec(),
                    );
                }
                match path.as_str() {
                    "/api/friends" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{
                            "friends":[{"id":"usr_bob","username":"bob","displayName":"Bob","isOnline":true}],
                            "incomingRequests":[{"id":"freq_in","fromUser":{"id":"usr_eva","username":"eva","displayName":"Eva"},"note":"Привет!","createdAt":1700}],
                            "outgoingRequests":[{"id":"freq_out","toUser":{"id":"usr_dan","username":"dan","displayName":"Dan"},"createdAt":1800}],
                            "blockedUsers":[{"userId":"usr_troll","user":{"id":"usr_troll","username":"troll","displayName":"Troll"},"createdAt":1900}]
                        }"#
                        .as_bytes()
                        .to_vec(),
                    ),
                    "/api/friends/request" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"success":true,"message":"Заявка в друзья отправлена пользователю @dan!"}"#
                            .as_bytes()
                            .to_vec(),
                    ),
                    "/api/friends/freq_in/accept" | "/api/friends/freq_out/decline" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true}"#.to_vec(),
                    ),
                    "/api/friends/usr_bob" if method == "DELETE" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"success":true,"message":"Удален из друзей"}"#
                            .as_bytes()
                            .to_vec(),
                    ),
                    "/api/users/usr_troll/block" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true,"message":"ok"}"#.to_vec(),
                    ),
                    _ => (404, vec![], br#"{"error":"unknown"}"#.to_vec()),
                }
            }
        })
        .await;

        let client = AstraHttpClient::new(origin).expect("client");
        client.set_bearer_token(Some("tok_test".into()));

        assert!(client.send_friend_request("   ").await.is_err());
        assert!(client.accept_friend_request("").await.is_err());
        assert!(client.decline_friend_request("").await.is_err());
        assert!(client.remove_friend("").await.is_err());

        let state = client.fetch_friends().await.expect("fetch friends");
        assert!(state.is_friend("usr_bob"));
        assert_eq!(
            state.relation_for("usr_bob"),
            crate::models::FriendshipStatus::Friend
        );
        assert_eq!(
            state.relation_for("usr_eva"),
            crate::models::FriendshipStatus::IncomingRequest {
                request_id: "freq_in".into()
            }
        );
        assert_eq!(
            state.relation_for("usr_dan"),
            crate::models::FriendshipStatus::OutgoingRequest {
                request_id: "freq_out".into()
            }
        );
        assert_eq!(
            state.relation_for("usr_other"),
            crate::models::FriendshipStatus::None
        );
        assert!(state.outgoing_requests[0].from_user.is_none());

        assert_eq!(
            state.relation_for("usr_troll"),
            crate::models::FriendshipStatus::Blocked
        );
        assert_eq!(state.incoming_requests[0].note, "Привет!");

        let req_resp = client
            .send_friend_request_with_note("dan", Some("Го играть"))
            .await
            .expect("send req");
        assert!(req_resp.success);
        assert!(
            client
                .accept_friend_request("freq_in")
                .await
                .expect("accept")
                .success
        );
        assert!(
            client
                .decline_friend_request("freq_out")
                .await
                .expect("decline")
                .success
        );
        let rem_resp = client.remove_friend("usr_bob").await.expect("remove");
        assert!(rem_resp.success);
        assert_eq!(rem_resp.message.as_deref(), Some("Удален из друзей"));
        assert!(client.block_user("usr_troll").await.expect("block").success);
        assert!(
            client
                .unblock_user("usr_troll")
                .await
                .expect("unblock")
                .success
        );

        assert!(
            classify_json_auth_http_error(
                403,
                r#"{"dmBlocked":true,"error":"Вы заблокировали пользователя"}"#
            )
            .is_none()
        );

        {
            let recorded = seen_requests.lock();
            assert_eq!(recorded[1].1, "/api/friends/request");
            assert_eq!(recorded[1].2["username"], "dan");
            assert_eq!(recorded[1].2["note"], "Го играть");
            assert_eq!(recorded[2].1, "/api/friends/freq_in/accept");
            assert_eq!(recorded[3].1, "/api/friends/freq_out/decline");
            assert_eq!(recorded[4].0, "DELETE");
            assert_eq!(recorded[4].1, "/api/friends/usr_bob");
            assert_eq!(recorded[5].0, "POST");
            assert_eq!(recorded[5].1, "/api/users/usr_troll/block");
            assert_eq!(recorded[6].0, "DELETE");
            assert_eq!(recorded[6].1, "/api/users/usr_troll/block");
        }

        force_err.store(400, Ordering::Release);
        let err400 = client.send_friend_request("dan").await.unwrap_err();
        assert_eq!(err400.api_error_message(), "Заявка уже отправлена");

        force_err.store(404, Ordering::Release);
        let err404 = client.accept_friend_request("missing").await.unwrap_err();
        assert_eq!(err404.api_error_message(), "Заявка не найдена");
    }

    #[tokio::test]
    async fn search_messages_encodes_query_normalizes_and_skips_view_once() {
        let seen_paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let force_err = Arc::new(AtomicUsize::new(0));
        let paths_srv = seen_paths.clone();
        let err_srv = force_err.clone();

        let origin = spawn_mock_server(move |_method, path, _headers, _body| {
            paths_srv.lock().push(path.clone());
            let err_code = err_srv.load(Ordering::Acquire);
            async move {
                if err_code == 500 {
                    return (
                        500,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"error":"search unavailable"}"#.to_vec(),
                    );
                }
                if path.contains("channelId=general") {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({
                            "messages": [
                                {
                                    "id": "m_1",
                                    "channelId": "general",
                                    "userId": "u1",
                                    "text": "привет мир",
                                    "timestamp": 100
                                },
                                {
                                    "id": "m_vo",
                                    "channelId": "general",
                                    "userId": "u1",
                                    "text": "секрет",
                                    "viewOnce": true,
                                    "timestamp": 200
                                }
                            ]
                        }))
                        .unwrap(),
                    );
                }
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::to_vec(&json!([
                        {
                            "id": "m_global",
                            "channelId": "dev",
                            "userId": "u2",
                            "text": "привет из dev",
                            "timestamp": 300
                        }
                    ]))
                    .unwrap(),
                )
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_bearer_token(Some("tok_s".into()));

        assert!(
            client
                .search_messages("   ", None, 20)
                .await
                .unwrap()
                .is_empty()
        );

        let ch_hits = client
            .search_messages("привет мир", Some("general"), 50)
            .await
            .expect("channel search");
        assert_eq!(ch_hits.len(), 1);
        assert_eq!(ch_hits[0].id, "m_1");

        let global_hits = client
            .search_messages("привет", None, 10)
            .await
            .expect("global search");
        assert_eq!(global_hits.len(), 1);
        assert_eq!(global_hits[0].id, "m_global");

        {
            let recorded = seen_paths.lock();
            assert_eq!(
                recorded[0],
                "/api/messages/search?q=%D0%BF%D1%80%D0%B8%D0%B2%D0%B5%D1%82%20%D0%BC%D0%B8%D1%80&limit=50&channelId=general"
            );
            assert_eq!(
                recorded[1],
                "/api/messages/search?q=%D0%BF%D1%80%D0%B8%D0%B2%D0%B5%D1%82&limit=10"
            );
        }

        force_err.store(500, Ordering::Release);
        assert!(client.search_messages("fail", None, 10).await.is_err());
    }

    #[tokio::test]
    async fn auto_failover_switches_to_live_mirror_after_consecutive_5xx_and_network_errors() {
        let pad = "a".repeat(18_500);
        let pad_b = pad.clone();
        let origin_bad = spawn_mock_server(move |_method, _path, _headers, _body| async move {
            (
                503,
                vec![("Content-Type".into(), "application/json".into())],
                br#"{"error":"upstream dead"}"#.to_vec(),
            )
        })
        .await;
        let origin_good = spawn_mock_server(move |_method, path, _headers, _body| {
            let p = pad_b.clone();
            async move {
                if path.starts_with("/api/ping") {
                    let body = if path.contains("probe=18k") {
                        json!({ "ok": true, "serverName": "MirrorB", "pad": p })
                    } else {
                        json!({ "ok": true, "serverName": "MirrorB" })
                    };
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&body).unwrap(),
                    );
                }
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"contacts":[]}"#.to_vec(),
                )
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin_bad).expect("http client");
        client.set_bearer_token(Some("tok_f".into()));
        client.set_failover_threshold(3);
        client.set_failover_cooldown(Duration::ZERO);
        client.set_failover_candidates_override(Some(vec![
            MirrorCandidate {
                origin: origin_bad.clone(),
                stagger_ms: 0,
            },
            MirrorCandidate {
                origin: origin_good.clone(),
                stagger_ms: 0,
            },
        ]));

        let mut origin_rx = client.subscribe_origin_changes();

        // 2 consecutive 503s must stay on mirror A without failing over yet
        assert!(client.fetch_contacts().await.is_err());
        assert_eq!(client.consecutive_origin_failures(), 1);
        assert_eq!(client.active_origin(), origin_bad);
        assert!(client.fetch_contacts().await.is_err());
        assert_eq!(client.consecutive_origin_failures(), 2);
        assert_eq!(client.active_origin(), origin_bad);

        // 3rd consecutive failure triggers automatic mirror failover to origin_good
        assert!(client.fetch_contacts().await.is_err());
        let switched = tokio::time::timeout(Duration::from_secs(4), origin_rx.recv())
            .await
            .expect("failover notification")
            .expect("recv");
        assert_eq!(switched.origin, origin_good);
        assert!(!switched.route_16k_capped);
        assert_eq!(client.active_origin(), origin_good);
        assert_eq!(client.consecutive_origin_failures(), 0);
        assert!(client.fetch_contacts().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn non_5xx_response_resets_consecutive_failure_counter() {
        let mode = Arc::new(AtomicUsize::new(503));
        let mode_srv = mode.clone();
        let origin = spawn_mock_server(move |_method, _path, _headers, _body| {
            let st = mode_srv.load(Ordering::Acquire);
            async move {
                if st == 503 {
                    (
                        503,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"error":"oops"}"#.to_vec(),
                    )
                } else {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"contacts":[]}"#.to_vec(),
                    )
                }
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        assert!(client.fetch_contacts().await.is_err());
        assert!(client.fetch_contacts().await.is_err());
        assert_eq!(client.consecutive_origin_failures(), 2);

        mode.store(200, Ordering::Release);
        assert!(client.fetch_contacts().await.is_ok());
        assert_eq!(client.consecutive_origin_failures(), 0);
    }

    #[tokio::test]
    async fn external_url_failures_do_not_increment_active_origin_failures() {
        let active_origin = spawn_mock_server(|_method, _path, _headers, _body| async move {
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                br#"{"contacts":[]}"#.to_vec(),
            )
        })
        .await;
        let external_origin = spawn_mock_server(|_method, _path, _headers, _body| async move {
            (
                503,
                vec![("Content-Type".into(), "application/json".into())],
                br#"{"error":"cdn blip"}"#.to_vec(),
            )
        })
        .await;

        let client = AstraHttpClient::new(&active_origin).expect("http client");
        let ext_url = format!("{external_origin}/giphy.gif");
        let raw = client
            .request_raw(Method::GET, &ext_url, None, false, &[])
            .await
            .expect("raw external request");
        assert_eq!(raw.status, 503);
        assert_eq!(client.consecutive_origin_failures(), 0);
    }

    #[test]
    fn reqwest_accepts_socks5_and_socks5h_proxy_urls() {
        assert!(reqwest::Proxy::http("socks5://127.0.0.1:1080").is_ok());
        assert!(reqwest::Proxy::https("socks5h://127.0.0.1:1080").is_ok());
        assert!(reqwest::Proxy::all("socks5://127.0.0.1:2080").is_ok());
    }

    #[test]
    fn windows_wininet_proxy_parser_handles_enable_schemes_overrides_and_env_precedence() {
        // Disabled WinINET returns empty config regardless of ProxyServer string.
        assert_eq!(
            parse_windows_wininet_proxy_settings(
                0,
                Some("http=127.0.0.1:2080;https=127.0.0.1:2080"),
                Some("127.*;<local>"),
            ),
            WindowsSystemProxyConfig::default()
        );

        // Per-scheme + SOCKS + wildcard override parsing.
        let cfg = parse_windows_wininet_proxy_settings(
            1,
            Some("http=127.0.0.1:8080;https=127.0.0.1:2080;socks=127.0.0.1:1080"),
            Some("127.*;192.168.*;<local>;*.corp.internal"),
        );
        assert_eq!(cfg.http_proxy.as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(cfg.https_proxy.as_deref(), Some("http://127.0.0.1:2080"));
        assert_eq!(cfg.all_proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(
            cfg.no_proxy.as_deref(),
            Some("127.0.0.0/8,192.168.0.0/16,<local>,*.corp.internal")
        );

        // System proxy resolves HTTPS & WSS via https_proxy, respects <local> & wildcards.
        assert_eq!(
            resolve_proxy_url_for_target_with_env_and_system(
                "wss://arlekin.com.ru:8443/socket.io/",
                false,
                false,
                None,
                None,
                None,
                None,
                Some(&cfg),
            )
            .as_deref(),
            Some("http://127.0.0.1:2080")
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env_and_system(
                "http://intranet/health",
                false,
                false,
                None,
                None,
                None,
                None,
                Some(&cfg),
            ),
            None
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env_and_system(
                "https://192.168.50.10:8443/api/ping",
                false,
                false,
                None,
                None,
                None,
                None,
                Some(&cfg),
            ),
            None
        );
        assert_eq!(
            resolve_proxy_url_for_target_with_env_and_system(
                "https://app.corp.internal/api/ping",
                false,
                false,
                None,
                None,
                None,
                None,
                Some(&cfg),
            ),
            None
        );

        // Explicit env vars override system proxy completely.
        assert_eq!(
            resolve_proxy_url_for_target_with_env_and_system(
                "wss://arlekin.com.ru:8443/socket.io/",
                false,
                false,
                Some("socks5://10.0.0.1:1080"),
                None,
                None,
                None,
                Some(&cfg),
            )
            .as_deref(),
            Some("socks5://10.0.0.1:1080")
        );

        // Bare host:port ProxyServer sets all_proxy; socks5h schemes preserve.
        let single = parse_windows_wininet_proxy_settings(1, Some("127.0.0.1:2080"), None);
        assert_eq!(single.all_proxy.as_deref(), Some("http://127.0.0.1:2080"));
    }

    #[tokio::test]
    async fn route_16k_capped_recovers_via_reprobe_and_large_non_sliced_response() {
        let large_json = format!("{{\"data\":\"{}\"}}", "x".repeat(19_000));
        let large_c = large_json.clone();
        let pad_ok = Arc::new(AtomicBool::new(false));
        let pad_flag = pad_ok.clone();
        let origin = spawn_mock_server(move |_method, path, _hdrs, _body| {
            let big = large_c.clone();
            let flag = pad_flag.load(Ordering::Acquire);
            async move {
                if path.starts_with("/api/ping") {
                    let body = if flag && path.contains("probe=18k") {
                        json!({ "ok": true, "pad": "p".repeat(18_500) })
                    } else {
                        json!({ "ok": true })
                    };
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&body).unwrap(),
                    );
                }
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    big.into_bytes(),
                )
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_route_16k_capped(true);
        assert_eq!(client.reprobe_active_origin_16k_cap().await, Some(true));
        assert!(client.is_route_16k_capped());

        // Passing 18 KB reprobe clears route_16k_capped.
        pad_ok.store(true, Ordering::Release);
        assert_eq!(client.reprobe_active_origin_16k_cap().await, Some(false));
        assert!(!client.is_route_16k_capped());

        // Large non-sliced response >= 18 KB also clears stale route_16k_capped.
        client.set_route_16k_capped(true);
        let raw = client
            .request_raw(Method::GET, "/api/messages", None, false, &[])
            .await
            .unwrap();
        assert!(!raw.via_slice);
        assert!(raw.bytes.len() >= PROBE_18K_MIN_PAD_LEN);
        assert!(!client.is_route_16k_capped());
    }

    #[tokio::test]
    async fn admin_delete_user_handles_full_json_aliases_empty_204_and_invalid_ids() {
        let origin = spawn_mock_server(|method, path, _hdrs, _body| async move {
            match (method.as_str(), path.as_str()) {
                ("DELETE", "/api/admin/users/usr_full") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"success":true,"deletedUserId":"usr_full","username":"bob","invalidatedSessions":3}"#.to_vec(),
                ),
                ("DELETE", "/api/admin/users/usr_alias") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"userId":"usr_alias"}"#.to_vec(),
                ),
                ("DELETE", "/api/admin/users/usr_empty") => (204, vec![], vec![]),
                _ => (
                    404,
                    vec![],
                    r#"{"error":"Пользователь не найден"}"#.as_bytes().to_vec(),
                ),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_bearer_token(Some("tok_admin".into()));

        let full = client.admin_delete_user("usr_full").await.unwrap();
        assert!(full.success);
        assert_eq!(full.deleted_user_id, "usr_full");
        assert_eq!(full.username.as_deref(), Some("bob"));
        assert_eq!(full.invalidated_sessions, 3);

        let alias = client.admin_delete_user("usr_alias").await.unwrap();
        assert!(alias.success);
        assert_eq!(alias.deleted_user_id, "usr_alias");
        assert_eq!(alias.invalidated_sessions, 0);

        let empty = client.admin_delete_user("usr_empty").await.unwrap();
        assert!(empty.success);
        assert_eq!(empty.deleted_user_id, "usr_empty");

        let empty_id_err = client.admin_delete_user("   ").await.unwrap_err();
        assert!(matches!(empty_id_err, CoreError::InvalidUrl(_)));

        let traversal_err = client.admin_delete_user("../admin").await.unwrap_err();
        assert!(matches!(traversal_err, CoreError::InvalidArgument(_)));

        let short_change_pw = client
            .change_password("old_pass_123", "short7")
            .await
            .unwrap_err();
        assert!(matches!(short_change_pw, CoreError::InvalidArgument(_)));

        let space_change_pw = client
            .change_password("old_pass_123", "        ")
            .await
            .unwrap_err();
        assert!(matches!(space_change_pw, CoreError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn admin_delete_user_with_options_and_2fa_verify_login_rate_limit_work() {
        let origin = spawn_mock_server(|method, path, _hdrs, _body| async move {
            match (method.as_str(), path.as_str()) {
                ("DELETE", "/api/admin/users/usr_rel?releaseUsernameImmediately=1") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"success":true,"deletedUserId":"usr_rel","username":"bob","invalidatedSessions":1,"usernameQuarantinedUntil":null}"#.to_vec(),
                ),
                ("POST", "/api/auth/2fa/verify-login") => (
                    429,
                    vec![
                        ("Content-Type".into(), "application/json".into()),
                        ("Retry-After".into(), "42".into()),
                    ],
                    br#"{"error":"Too many attempts"}"#.to_vec(),
                ),
                _ => (404, vec![], br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_bearer_token(Some("tok_admin".into()));

        let del = client
            .admin_delete_user_with_options("usr_rel", true)
            .await
            .unwrap();
        assert!(del.success);
        assert_eq!(del.username_quarantined_until, None);

        let rl = client
            .login(&AuthLoginRequest {
                username: String::new(),
                password: String::new(),
                totp_code: Some("123456".into()),
                totp: None,
                code: None,
                backup_code: None,
                temp_token: Some("tfa_123".into()),
                device_info: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            rl,
            CoreError::RateLimited {
                retry_after_secs: Some(42),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn reset_code_http_endpoints_and_error_handling() {
        let origin = spawn_mock_server(|method, path, hdrs, body| async move {
            let auth = hdrs
                .iter()
                .find(|(k, _)| k == "authorization")
                .map(|(_, v)| v.clone());
            match (method.as_str(), path.as_str()) {
                ("POST", "/api/admin/users/usr_bob/reset-code") => {
                    assert_eq!(auth.as_deref(), Some("Bearer tok_admin"));
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true,"userId":"usr_bob","resetCode":"RST8844K","expiresAt":1800000000}"#.to_vec(),
                    )
                }
                ("POST", "/api/admin/users/usr_empty_code/reset-code") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true}"#.to_vec(),
                ),
                ("POST", "/api/admin/users/usr_dev/reset-code") => (
                    403,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"error":"Нельзя сбросить пароль разработчика"}"#.as_bytes().to_vec(),
                ),
                ("POST", "/api/admin/users/usr_missing_route/reset-code") => (
                    404,
                    vec![("Content-Type".into(), "text/html".into())],
                    b"<!DOCTYPE html><html><body>Cannot POST /api/admin/users/usr_missing_route/reset-code</body></html>".to_vec(),
                ),
                ("POST", "/api/admin/users/usr_unknown/reset-code") => (
                    404,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"error":"Пользователь не найден"}"#.as_bytes().to_vec(),
                ),
                ("POST", "/api/auth/reset-password") => {
                    // Password recovery must never attach a stale local Bearer token.
                    assert!(auth.is_none(), "unexpected Authorization header: {auth:?}");
                    let val: Value = serde_json::from_slice(&body).unwrap();
                    let user = val["username"].as_str().unwrap_or_default();
                    let code = val["resetCode"].as_str().unwrap_or_default();
                    if user == "alice" && code == "RST8844K" {
                        (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            r#"{"success":true,"message":"Пароль обновлён","invalidatedSessions":2}"#
                                .as_bytes()
                                .to_vec(),
                        )
                    } else if code == "RATE1234" {
                        (
                            429,
                            vec![
                                ("Content-Type".into(), "application/json".into()),
                                ("Retry-After".into(), "15".into()),
                            ],
                            r#"{"error":"Слишком много попыток"}"#.as_bytes().to_vec(),
                        )
                    } else if code == "MISSING1" {
                        (
                            404,
                            vec![("Content-Type".into(), "text/plain".into())],
                            b"Not Found".to_vec(),
                        )
                    } else {
                        (
                            401,
                            vec![("Content-Type".into(), "application/json".into())],
                            r#"{"error":"Код сброса недействителен или истёк"}"#
                                .as_bytes()
                                .to_vec(),
                        )
                    }
                }
                _ => (404, vec![], b"{}".to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).expect("http client");
        client.set_bearer_token(Some("tok_admin".into()));

        let created = client.admin_create_reset_code("usr_bob").await.unwrap();
        assert!(created.success);
        assert_eq!(created.user_id, "usr_bob");
        assert_eq!(created.reset_code, "RST8844K");
        assert_eq!(created.expires_at, Some(1_800_000_000_000));

        let empty_code_err = client
            .admin_create_reset_code("usr_empty_code")
            .await
            .unwrap_err();
        assert!(matches!(empty_code_err, CoreError::Protocol(_)));

        let dev_err = client.admin_create_reset_code("usr_dev").await.unwrap_err();
        assert!(matches!(dev_err, CoreError::HttpStatus { status: 403, .. }));
        assert_eq!(
            format_reset_endpoint_http_error(&dev_err, "POST /api/admin/users/:id/reset-code"),
            "Нельзя сбросить пароль разработчика"
        );

        let missing_route_err = client
            .admin_create_reset_code("usr_missing_route")
            .await
            .unwrap_err();
        let html_404_msg = format_reset_endpoint_http_error(
            &missing_route_err,
            "POST /api/admin/users/:id/reset-code",
        );
        assert!(html_404_msg.contains("HTTP 404"));
        assert!(html_404_msg.contains("/api/admin/users/:id/reset-code"));

        let missing_user_err = client
            .admin_create_reset_code("usr_unknown")
            .await
            .unwrap_err();
        assert_eq!(
            format_reset_endpoint_http_error(
                &missing_user_err,
                "POST /api/admin/users/:id/reset-code"
            ),
            "Пользователь не найден"
        );

        assert!(matches!(
            client.admin_create_reset_code("   ").await.unwrap_err(),
            CoreError::InvalidUrl(_)
        ));
        assert!(matches!(
            client
                .admin_create_reset_code("../admin")
                .await
                .unwrap_err(),
            CoreError::InvalidArgument(_)
        ));

        // Reset password succeeds without sending the local Bearer token.
        let reset_ok = client
            .reset_password_with_code("  Alice ", " rst 8844k ", "NewStrongPass9")
            .await
            .unwrap();
        assert!(reset_ok.success);
        assert_eq!(reset_ok.invalidated_sessions, 2);

        // HTTP 401 invalid/expired code must surface as HttpStatus (not Unauthorized session wipe).
        let bad_code_err = client
            .reset_password_with_code("alice", "BADCODE1", "NewStrongPass9")
            .await
            .unwrap_err();
        assert!(matches!(
            bad_code_err,
            CoreError::HttpStatus { status: 401, .. }
        ));
        assert_eq!(
            format_reset_endpoint_http_error(&bad_code_err, "POST /api/auth/reset-password"),
            "Код сброса недействителен или истёк"
        );

        let rate_err = client
            .reset_password_with_code("alice", "RATE1234", "NewStrongPass9")
            .await
            .unwrap_err();
        assert!(matches!(rate_err, CoreError::RateLimited { .. }));

        let auth_404_err = client
            .reset_password_with_code("alice", "MISSING1", "NewStrongPass9")
            .await
            .unwrap_err();
        let auth_404_msg =
            format_reset_endpoint_http_error(&auth_404_err, "POST /api/auth/reset-password");
        assert!(auth_404_msg.contains("/api/auth/reset-password"));

        let local_invalid = client
            .reset_password_with_code("alice", "SHORT", "NewStrongPass9")
            .await
            .unwrap_err();
        assert!(matches!(local_invalid, CoreError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn p1p2_recovery_2fa_regen_qr_preview_check_username_and_reset_2fa_contracts() {
        let origin = spawn_mock_server(|method, path, _hdrs, body| async move {
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            match (method.as_str(), path.as_str()) {
                ("GET", "/api/auth/check-username?username=alice_1") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"ok":true,"available":true,"status":"available","username":"alice_1","reason":"Логин свободен"}"#.as_bytes().to_vec(),
                ),
                ("GET", "/api/auth/check-username?username=rate_me") => (
                    429,
                    vec![("Retry-After".into(), "15".into())],
                    br#"{"error":"Too many checks"}"#.to_vec(),
                ),
                ("GET", "/api/auth/qr/preview?qrId=qr_123&secret=sec_abc") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"qrId":"qr_123","status":"pending","deviceInfo":"Windows PC","ip":"198.51.100.7","createdAt":1000,"expiresAt":151000}"#.to_vec(),
                ),
                ("GET", "/api/user/recovery-codes/status") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"remaining":6,"total":8,"createdAt":1790000000000}"#.to_vec(),
                ),
                ("POST", "/api/user/recovery-codes/generate") => {
                    assert_eq!(v["password"], "Pass1234!");
                    assert_eq!(v["totpCode"], "123456");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"codes":["ABCD-EFGH-JKMN"],"remaining":8,"total":8,"createdAt":1790000000000}"#.to_vec(),
                    )
                }
                ("POST", "/api/user/2fa/backup-codes/regenerate") => {
                    assert_eq!(v["password"], "Pass1234!");
                    assert_eq!(v["code"], "654321");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"enabled":true,"backupCodes":["A1B2C3D4"],"backupCodesLeft":8}"#.to_vec(),
                    )
                }
                ("POST", "/api/admin/users/usr_target/reset-2fa") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"success":true,"userId":"usr_target","username":"bob","invalidatedSessions":3,"totpEnabled":false}"#.to_vec(),
                ),
                ("GET", "/api/auth/tg-config") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"botUsername":"astra_test_bot","botUrl":"https://t.me/astra_test_bot","requireTgVerification":true,"proxyEnabled":true,"proxyHost":"31.57.13.130","proxyPort":4443}"#.to_vec(),
                ),
                ("POST", "/api/auth/tg-verify/start") => {
                    assert_eq!(v["withProxy"], true);
                    assert_eq!(v["username"], "alice_7");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"token":"tg_tok_1","botUsername":"astra_test_bot","deepLink":"https://t.me/astra_test_bot?start=reg_tg_tok_1","expiresAt":1800000000000,"ttlSec":600,"status":"pending","proxy":{"ok":true,"server":"31.57.13.130","port":4443,"secret":"ee1234","proxyUrl":"tg://proxy?server=31.57.13.130&port=4443&secret=ee1234","domain":"www.cloudflare.com","expiresAt":1800000000000,"ttlSec":600,"reused":false}}"#.to_vec(),
                    )
                }
                ("GET", "/api/auth/tg-verify/status?token=tg_tok_1") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"status":"verified","verified":true,"expiresAt":1800000000000,"errorMessage":null}"#.to_vec(),
                ),
                ("POST", "/api/auth/register") => {
                    assert_eq!(v["tgVerificationToken"], "tg_tok_1");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"success":true,"token":"tok_new","user":{"id":"usr_new","username":"alice_7","displayName":"Alice","avatar":"🦊","role":"user"}}"#.as_bytes().to_vec(),
                    )
                }
                ("POST", "/api/auth/tg-proxy") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"server":"31.57.13.130","port":4443,"secret":"ee5678","proxyUrl":"tg://proxy?server=31.57.13.130&port=4443&secret=ee5678","domain":"www.cloudflare.com","expiresAt":1800000600000,"ttlSec":600,"reused":false}"#.to_vec(),
                ),
                ("POST", "/api/auth/tg-reset/request") => {
                    assert_eq!(v["username"], "alice_7");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"ok":true,"sent":true,"message":"Код отправлен"}"#.as_bytes().to_vec(),
                    )
                }
                ("GET", "/api/user/telegram/status") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"linked":false,"linkedAt":null,"botUsername":"astra_test_bot","requireTgVerification":false,"proxyEnabled":true}"#.to_vec(),
                ),
                ("POST", "/api/user/telegram/link/start") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"token":"tg_link_1","botUsername":"astra_test_bot","deepLink":"https://t.me/astra_test_bot?start=link_tg_link_1","expiresAt":1800000600000,"ttlSec":600,"status":"pending","proxy":null}"#.to_vec(),
                ),
                ("GET", "/api/user/telegram/link/status?token=tg_link_1") => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"status":"consumed","linked":true,"verified":true,"expiresAt":1800000600000,"errorMessage":null}"#.to_vec(),
                ),
                ("POST", "/api/user/telegram/unlink") => {
                    assert_eq!(v["currentPassword"], "Pass1234!");
                    assert_eq!(v["totpCode"], "123456");
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"linked":false}"#.to_vec(),
                    )
                }
                _ => (404, vec![], br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).unwrap();
        let avail = client
            .check_username_availability("  Alice_1 ")
            .await
            .unwrap();
        assert!(avail.available);
        assert_eq!(avail.status, "available");

        let rl = client
            .check_username_availability("rate_me")
            .await
            .unwrap_err();
        assert!(matches!(
            rl,
            CoreError::RateLimited {
                retry_after_secs: Some(15),
                ..
            }
        ));

        client.set_bearer_token(Some("tok_user".into()));
        let preview = client
            .preview_qr_login("astra-qr:qr_123:sec_abc")
            .await
            .unwrap();
        assert_eq!(preview.device_info, "Windows PC");
        assert_eq!(preview.ip, "198.51.100.7");

        let rec_st = client.fetch_recovery_codes_status().await.unwrap();
        assert_eq!(rec_st.remaining, 6);
        let rec_gen = client
            .generate_recovery_codes("Pass1234!", Some("123456"))
            .await
            .unwrap();
        assert_eq!(rec_gen.codes, vec!["ABCD-EFGH-JKMN"]);

        let bk_regen = client
            .regenerate_2fa_backup_codes("Pass1234!", "654321")
            .await
            .unwrap();
        assert_eq!(bk_regen.backup_codes_left, 8);

        let r2fa = client.admin_reset_user_2fa("usr_target").await.unwrap();
        assert!(r2fa.success);
        assert_eq!(r2fa.invalidated_sessions, 3);
        assert!(!r2fa.totp_enabled);

        let tg_cfg = client.fetch_tg_auth_config().await.unwrap();
        assert!(tg_cfg.require_tg_verification);
        assert_eq!(tg_cfg.bot_username, "astra_test_bot");

        let verify_start = client
            .start_tg_register_verify(Some("  Alice_7 "), true)
            .await
            .unwrap();
        assert_eq!(verify_start.token, "tg_tok_1");
        assert!(verify_start.proxy.is_some());

        let verify_poll = client
            .poll_tg_register_verify_status("tg_tok_1")
            .await
            .unwrap();
        assert!(verify_poll.verified);

        let reg = client
            .register_with_tg("Alice", "alice_7", "Secret123!", "🦊", Some("tg_tok_1"))
            .await
            .unwrap();
        assert_eq!(reg.token.as_deref(), Some("tok_new"));

        let proxy = client
            .request_tg_temp_proxy(Some("tg_tok_1"), false)
            .await
            .unwrap();
        assert_eq!(proxy.secret, "ee5678");

        let reset_req = client.request_tg_password_reset("Alice_7").await.unwrap();
        assert!(reset_req.sent);

        let tg_status = client.fetch_user_telegram_status().await.unwrap();
        assert!(!tg_status.linked);
        let link_start = client.start_user_telegram_link(false).await.unwrap();
        assert_eq!(link_start.token, "tg_link_1");
        let link_poll = client
            .poll_user_telegram_link_status("tg_link_1")
            .await
            .unwrap();
        assert!(link_poll.linked);
        let unlinked = client
            .unlink_user_telegram("Pass1234!", Some("123456"))
            .await
            .unwrap();
        assert!(!unlinked.linked);
    }

    #[tokio::test]
    async fn prewarm_voice_connections_warms_pooled_origin_and_throttles_without_failure_count() {
        let ping_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = ping_hits.clone();
        let origin = spawn_mock_server(move |method, path, _headers, _body| {
            let hits = hits_srv.clone();
            async move {
                if method == "GET" && path == "/api/ping" {
                    hits.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                (404, vec![], br#"{"error":"not found"}"#.to_vec())
            }
        })
        .await;

        let client = AstraHttpClient::new(&origin).unwrap();
        assert!(!client.is_route_16k_capped());
        client.prewarm_voice_connections().await;
        assert_eq!(ping_hits.load(Ordering::SeqCst), 1);
        assert_eq!(client.consecutive_origin_failures(), 0);

        // Repeated calls inside the 25s cooldown must be throttled no-ops.
        client.prewarm_voice_connections().await;
        assert_eq!(ping_hits.load(Ordering::SeqCst), 1);

        // Unreachable origin prewarm must never bump consecutive_origin_failures.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = listener.local_addr().unwrap();
        drop(listener);
        let dead_client = AstraHttpClient::new(format!("http://{dead_addr}")).unwrap();
        dead_client.prewarm_voice_connections().await;
        assert_eq!(dead_client.consecutive_origin_failures(), 0);
    }

    #[tokio::test]
    async fn dead_loopback_proxy_falls_back_to_direct_and_on_network_changed_rebuilds_ephemeral() {
        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_srv = direct_hits.clone();
        let direct_origin = spawn_mock_server(move |method, path, _hdrs, _body| {
            let hits = direct_hits_srv.clone();
            async move {
                if method == "GET" && (path == "/api/ping" || path.starts_with("/api/ping?")) {
                    hits.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"via":"direct"}"#.to_vec(),
                    );
                }
                if method == "GET" && path == "/api/slice" {
                    hits.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"via":"direct-ephemeral"}"#.to_vec(),
                    );
                }
                (404, vec![], br#"{"error":"not found"}"#.to_vec())
            }
        })
        .await;
        let direct_port = url::Url::parse(&direct_origin)
            .unwrap()
            .port()
            .expect("direct mock port");

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_srv = proxy_hits.clone();
        let live_proxy_origin = spawn_mock_server(move |_method, _path, _hdrs, _body| {
            let hits = proxy_hits_srv.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true,"via":"proxy"}"#.to_vec(),
                )
            }
        })
        .await;

        // Obtain a deterministically closed loopback port (simulating closed NekoBox 127.0.0.1:2080).
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind closed");
        let closed_port = closed_listener.local_addr().expect("closed addr").port();
        drop(closed_listener);
        let dead_127_proxy = format!("http://127.0.0.1:{closed_port}");
        let dead_localhost_proxy = format!("http://localhost:{closed_port}");

        assert_eq!(
            is_loopback_proxy_reachable(&live_proxy_origin, LOOPBACK_PROXY_PROBE_TIMEOUT),
            Some(true)
        );
        assert_eq!(
            is_loopback_proxy_reachable(&dead_127_proxy, LOOPBACK_PROXY_PROBE_TIMEOUT),
            Some(false)
        );
        assert_eq!(
            is_loopback_proxy_reachable(&dead_localhost_proxy, LOOPBACK_PROXY_PROBE_TIMEOUT),
            Some(false)
        );
        assert_eq!(
            is_loopback_proxy_reachable(
                "http://proxy.corp.example:3128",
                LOOPBACK_PROXY_PROBE_TIMEOUT
            ),
            None
        );

        // Use a non-loopback hostname resolved to 127.0.0.1 via AstraDnsResolver so reqwest does NOT
        // bypass the proxy via LOOPBACK_NO_PROXY_LIST.
        let non_loopback_origin = format!("http://astra-proxy-fallback.test:{direct_port}");
        let client = AstraHttpClient::new(&non_loopback_origin).expect("http client");

        // 1. Live local proxy -> `on_network_changed` rebuilds BOTH `pooled` and `ephemeral` to use it.
        client.set_test_proxy_env(
            None,
            Some(&live_proxy_origin),
            Some(&live_proxy_origin),
            None,
        );
        client
            .on_network_changed(true)
            .expect("network changed live proxy");
        client.dns_resolver().insert_test_cache_entry(
            "astra-proxy-fallback.test",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        );

        assert_eq!(
            client
                .proxy_url_for(&format!("{non_loopback_origin}/api/ping"))
                .as_deref(),
            Some(live_proxy_origin.as_str())
        );
        let pooled_via_proxy: Value = client
            .pooled_client()
            .get(format!("{non_loopback_origin}/api/ping"))
            .send()
            .await
            .expect("pooled via live proxy")
            .json()
            .await
            .unwrap();
        assert_eq!(pooled_via_proxy["via"], "proxy");

        let ephemeral_via_proxy: Value = client
            .ephemeral_client()
            .get(format!("{non_loopback_origin}/api/slice"))
            .send()
            .await
            .expect("ephemeral via live proxy")
            .json()
            .await
            .unwrap();
        assert_eq!(ephemeral_via_proxy["via"], "proxy");
        assert!(proxy_hits.load(Ordering::SeqCst) >= 2);

        // 2. Local proxy shuts down (stale 127.0.0.1 / localhost env vars left behind):
        //    `on_network_changed` probes loopback (~150ms), ignores dead proxy, and rebuilds
        //    BOTH `pooled` and `ephemeral` to connect directly.
        client.set_test_proxy_env(
            None,
            Some(&dead_127_proxy),
            Some(&dead_localhost_proxy),
            None,
        );
        client
            .on_network_changed(false)
            .expect("network changed dead loopback proxy");
        client.dns_resolver().insert_test_cache_entry(
            "astra-proxy-fallback.test",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        );

        assert_eq!(
            client.proxy_url_for(&format!("{non_loopback_origin}/api/ping")),
            None
        );
        assert_eq!(
            client.proxy_url_for("wss://arlekin.com.ru:8443/socket.io/"),
            None
        );

        let before_direct = direct_hits.load(Ordering::SeqCst);
        let pooled_direct: Value = client
            .pooled_client()
            .get(format!("{non_loopback_origin}/api/ping"))
            .send()
            .await
            .expect("pooled must fall back to direct connection when local proxy port is closed")
            .json()
            .await
            .unwrap();
        assert_eq!(pooled_direct["via"], "direct");

        let ephemeral_direct: Value = client
            .ephemeral_client()
            .get(format!("{non_loopback_origin}/api/slice"))
            .send()
            .await
            .expect("ephemeral must fall back to direct connection when local proxy port is closed")
            .json()
            .await
            .unwrap();
        assert_eq!(ephemeral_direct["via"], "direct-ephemeral");
        assert!(direct_hits.load(Ordering::SeqCst) >= before_direct + 2);
    }
}
