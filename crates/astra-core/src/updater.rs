use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv6Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use url::Url;

#[cfg(test)]
use crate::config::is_loopback_host;
use crate::config::{
    ALT_TLS_ORIGINS, APP_VERSION_NAME, CLOUDFLARE_ORIGINS, DIRECT_443_ORIGINS,
    GITHUB_RELEASES_LATEST_BASE, HEADER_TOTAL_SIZE, MEDIA_CHUNK_SIZE_ANTI_TSPU,
    MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU, UPDATE_MANIFEST_ED25519_PUBLIC_KEY_B64,
    is_cloudflare_proxied_url, is_trusted_github_release_path, is_trusted_static_backend_host,
    strip_host_brackets,
};
use crate::error::{CoreError, CoreResult};
use crate::net::AstraHttpClient;

const RANGE_PROBE_BYTES: u64 = 32_768;
const MAX_INSTALLER_BYTES: u64 = 350 * 1024 * 1024;
/// Direct pooled HTTP `Range` chunk size (512 KiB — within 256 KiB..1 MiB sweet spot).
const UPDATER_DIRECT_RANGE_CHUNK_BYTES: usize = 512 * 1024;
/// High-concurrency worker pool for Anti-TSPU `/api/media/chunk` (7.2 / 9.8 KB) mode.
const SMALL_CHUNK_WORKERS: usize = 16;
/// Concurrent pooled HTTP `Range` workers (reusing keep-alive / HTTP/2 TLS sessions).
const DIRECT_CHUNK_WORKERS: usize = 6;
const CHUNK_MAX_ATTEMPTS: u32 = 5;
const RESUME_META_SAVE_CHUNK_INTERVAL: usize = 64;
const RESUME_META_SAVE_MIN_INTERVAL: Duration = Duration::from_millis(1_500);
const STATIC_MIRROR_MANIFEST_TIMEOUT: Duration = Duration::from_secs(4);
const GITHUB_MANIFEST_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_UPDATE_REDIRECTS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    Setup,
    Portable,
}

impl InstallMode {
    pub fn is_portable(self) -> bool {
        matches!(self, InstallMode::Portable)
    }
}

#[derive(Debug, Clone, Default)]
pub struct InstallModeSignals {
    pub env_override: Option<String>,
    pub exe_path: Option<PathBuf>,
    pub exe_dir_files: Vec<String>,
    pub registry_install_mode: Option<String>,
    pub registry_install_dirs: Vec<PathBuf>,
    pub setup_root_dirs: Vec<PathBuf>,
}

fn normalize_windows_dir(path: &Path) -> Option<String> {
    let raw = path.to_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let clean = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
    };
    let slash_norm = clean.replace('/', "\\");
    let trimmed = if slash_norm.len() == 3 && slash_norm.as_bytes()[1] == b':' {
        slash_norm
    } else {
        slash_norm.trim_end_matches('\\').to_string()
    };
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

pub fn detect_install_mode_from_signals(signals: &InstallModeSignals) -> InstallMode {
    if let Some(ref ov) = signals.env_override {
        match ov.trim().to_ascii_lowercase().as_str() {
            "setup" => return InstallMode::Setup,
            "portable" => return InstallMode::Portable,
            _ => {}
        }
    }

    let lower_files: Vec<String> = signals
        .exe_dir_files
        .iter()
        .map(|f| f.trim().to_ascii_lowercase())
        .filter(|f| !f.is_empty())
        .collect();

    if lower_files
        .iter()
        .any(|f| f == ".astra-setup" || f == "setup.marker")
    {
        return InstallMode::Setup;
    }
    if lower_files
        .iter()
        .any(|f| f == ".astra-portable" || f == "portable.marker")
    {
        return InstallMode::Portable;
    }

    if lower_files.iter().any(|f| {
        f == "unins000.exe"
            || f == "unins001.exe"
            || f == "uninstall.exe"
            || (f.starts_with("uninstall") && f.ends_with(".exe"))
    }) {
        return InstallMode::Setup;
    }

    let exe_dir = signals
        .exe_path
        .as_deref()
        .and_then(Path::parent)
        .and_then(normalize_windows_dir);
    let exe_name_lower = signals
        .exe_path
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if let Some(ref dir) = exe_dir
        && signals
            .registry_install_dirs
            .iter()
            .filter_map(|p| normalize_windows_dir(p))
            .any(|reg_dir| reg_dir == *dir)
    {
        return InstallMode::Setup;
    }

    if let Some(ref reg_mode) = signals.registry_install_mode {
        match reg_mode.trim().to_ascii_lowercase().as_str() {
            "portable" => return InstallMode::Portable,
            "setup" if !exe_name_lower.contains("portable") => return InstallMode::Setup,
            _ => {}
        }
    }

    if exe_name_lower.contains("portable") {
        return InstallMode::Portable;
    }

    if let Some(ref dir) = exe_dir {
        for root in &signals.setup_root_dirs {
            if let Some(root_norm) = normalize_windows_dir(root) {
                let prefix = format!("{root_norm}\\");
                if dir == &root_norm || dir.starts_with(&prefix) {
                    return InstallMode::Setup;
                }
            }
        }
    }

    InstallMode::Portable
}

pub fn detect_install_mode_for_exe(
    exe_path: Option<&Path>,
    registry_install_mode: Option<String>,
    registry_install_dirs: Vec<PathBuf>,
) -> InstallMode {
    let env_override = std::env::var("ASTRA_INSTALL_MODE").ok();
    let mut exe_dir_files = Vec::new();
    if let Some(dir) = exe_path.and_then(Path::parent)
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                exe_dir_files.push(name.to_string());
            }
        }
    }
    let mut setup_root_dirs = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            setup_root_dirs.push(PathBuf::from(val));
        }
    }
    if let Some(local_app) = std::env::var_os("LOCALAPPDATA")
        && !local_app.is_empty()
    {
        setup_root_dirs.push(PathBuf::from(local_app).join("Programs"));
    }

    detect_install_mode_from_signals(&InstallModeSignals {
        env_override,
        exe_path: exe_path.map(Path::to_path_buf),
        exe_dir_files,
        registry_install_mode,
        registry_install_dirs,
        setup_root_dirs,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateSourceKind {
    GitHubReleases,
    #[default]
    StaticMirror,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateArtifactInfo {
    pub version: String,
    pub origin: String,
    pub installer_path: String,
    pub download_url: String,
    pub sha256: Option<String>,
    pub sha512: Option<String>,
    pub expected_size: Option<u64>,
    pub is_portable: bool,
    pub notes: Option<String>,
    #[serde(default)]
    pub source: UpdateSourceKind,
    #[serde(default)]
    pub fallback_origins: Vec<String>,
    #[serde(default)]
    pub signature_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { current_version: String },
    Available(UpdateArtifactInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateDownloadProgress {
    pub percent: u8,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub stage_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUpdateFile {
    pub version: String,
    pub path: PathBuf,
    pub sha256_hex: String,
    pub size_bytes: u64,
    pub used_anti_tspu_chunks: bool,
    pub source: UpdateSourceKind,
    pub signature_verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeMeta {
    installer_path: String,
    total_bytes: u64,
    step_len: usize,
    sha256: Option<String>,
    sha512: Option<String>,
    done: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUpdateManifest {
    pub version: String,
    pub file_name: Option<String>,
    pub setup_sha256: Option<String>,
    pub setup_sha512: Option<String>,
    pub portable_sha256: Option<String>,
    pub portable_sha512: Option<String>,
    pub size: Option<u64>,
    pub portable_size: Option<u64>,
    pub notes: Option<String>,
    pub ed25519_signature: Option<String>,
}

fn validate_trusted_static_update_origin_production(raw_origin: &str) -> CoreResult<String> {
    let parsed = Url::parse(raw_origin)?;
    let host = strip_host_brackets(parsed.host_str().unwrap_or(""));
    if parsed.scheme() != "https" {
        return Err(CoreError::UntrustedHost(format!(
            "update origin must use https: {raw_origin}"
        )));
    }
    if is_trusted_static_backend_host(&host) {
        return Ok(raw_origin.trim_end_matches('/').to_string());
    }
    if host == "github.com" {
        let port_ok = parsed.port().is_none() || parsed.port() == Some(443);
        if port_ok && is_trusted_github_release_path(parsed.path()) {
            return Ok(raw_origin.trim_end_matches('/').to_string());
        }
        return Err(CoreError::UntrustedHost(format!(
            "refusing untrusted github update path: {raw_origin}"
        )));
    }
    if (host == "objects.githubusercontent.com" || host == "release-assets.githubusercontent.com")
        && (parsed.port().is_none() || parsed.port() == Some(443))
    {
        return Ok(raw_origin.trim_end_matches('/').to_string());
    }
    Err(CoreError::UntrustedHost(format!(
        "refusing update manifest/hash from untrusted host: {host}"
    )))
}

/// Validates that an update manifest / download URL belongs strictly to a trusted static
/// Astra host or our repository's official GitHub Releases / CDN hosts over HTTPS
/// (explicitly EXCLUDING `*.trycloudflare.com` and third-party GitHub repositories).
/// Loopback (`127.0.0.1` / `localhost`) is permitted solely under `#[cfg(test)]`.
pub fn validate_trusted_static_update_origin(raw_origin: &str) -> CoreResult<String> {
    #[cfg(test)]
    {
        let parsed = Url::parse(raw_origin)?;
        let host = parsed.host_str().unwrap_or("");
        if is_loopback_host(host) {
            if parsed.scheme() == "http" || parsed.scheme() == "https" {
                return Ok(raw_origin.trim_end_matches('/').to_string());
            }
            return Err(CoreError::UntrustedHost(format!(
                "invalid loopback update scheme: {}",
                parsed.scheme()
            )));
        }
    }
    validate_trusted_static_update_origin_production(raw_origin)
}

/// Strict allowlist for official Windows Setup / Portable installer paths on Astra mirrors
/// (`/uploads/win/...`, `/uploads/AstraNexus.exe`) and GitHub Releases assets (`/<file>.exe`).
pub fn is_allowed_windows_installer_path(pathname: &str, portable: bool) -> bool {
    if pathname.is_empty()
        || pathname.contains("..")
        || pathname.contains('\\')
        || pathname.contains('%')
    {
        return false;
    }
    if pathname == "/uploads/AstraNexus.exe" {
        return !portable;
    }
    let Some(file) = pathname
        .strip_prefix("/uploads/win/")
        .or_else(|| pathname.strip_prefix('/'))
    else {
        return false;
    };
    if file.contains('/') || !file.ends_with(".exe") {
        return false;
    }
    let expected_prefix = if portable {
        "AstraNexus-Portable-"
    } else {
        "AstraNexus-Setup-"
    };
    let Some(rest) = file.strip_prefix(expected_prefix) else {
        return false;
    };
    let stem = &rest[..rest.len() - 4];
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_non_loopback_ipv6_target(raw_origin: &str) -> Option<(Ipv6Addr, u16)> {
    let parsed = Url::parse(raw_origin).ok()?;
    let host = strip_host_brackets(parsed.host_str().unwrap_or(""));
    let IpAddr::V6(v6) = host.parse::<IpAddr>().ok()? else {
        return None;
    };
    if v6.is_loopback() {
        return None;
    }
    Some((v6, parsed.port_or_known_default().unwrap_or(443)))
}

/// Returns `true` when `raw_origin` uses a bare non-loopback IPv6 literal host (e.g. `https://[2a13:...]`).
pub fn is_non_loopback_ipv6_literal_origin(raw_origin: &str) -> bool {
    parse_non_loopback_ipv6_target(raw_origin).is_some()
}

/// Checks via a zero-packet UDP connect whether the local host has an IPv6 route to a bare
/// non-loopback IPv6 literal origin. Always returns `true` for domains, IPv4, and loopback.
pub fn has_ipv6_route_to_origin(raw_origin: &str) -> bool {
    let Some((v6, port)) = parse_non_loopback_ipv6_target(raw_origin) else {
        return true;
    };
    UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
        .and_then(|sock| sock.connect((v6, port)))
        .is_ok()
}

fn select_anti_tspu_chunk_size(origin: &str) -> usize {
    if is_cloudflare_proxied_url(origin) {
        MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU
    } else {
        MEDIA_CHUNK_SIZE_ANTI_TSPU
    }
}

fn is_retryable_chunk_stepdown_error(err: &CoreError) -> bool {
    !matches!(err, CoreError::UntrustedHost(_) | CoreError::Protocol(_))
        && !matches!(
            err,
            CoreError::HttpStatus { status, .. }
                if (400..500).contains(status) && *status != 408 && *status != 429
        )
}

fn format_mirror_scoped_error(origin: &str, err: CoreError) -> CoreError {
    match err {
        CoreError::Network(msg) => {
            if msg.contains(origin) {
                CoreError::Network(msg)
            } else {
                CoreError::Network(format!("{origin}: {msg}"))
            }
        }
        CoreError::Protocol(msg) => {
            if msg.contains(origin) {
                CoreError::Protocol(msg)
            } else {
                CoreError::Protocol(format!("{origin}: {msg}"))
            }
        }
        CoreError::HttpStatus { status, body } => CoreError::HttpStatus {
            status,
            body: if body.contains(origin) {
                body
            } else {
                format!("{origin}: {body}")
            },
        },
        other => other,
    }
}

fn select_most_relevant_mirror_error(
    errors: Vec<(String, CoreError)>,
    fallback_msg: &str,
) -> CoreError {
    let preferred_idx = errors
        .iter()
        .position(|(origin, _)| !is_non_loopback_ipv6_literal_origin(origin))
        .unwrap_or(0);
    if let Some((origin, err)) = errors.into_iter().nth(preferred_idx) {
        return format_mirror_scoped_error(&origin, err);
    }
    CoreError::Network(fallback_msg.to_string())
}

/// Returns ordered list of static trusted update origins (alt-TLS -> direct 443 -> static CF).
/// Explicitly NEVER includes `*.trycloudflare.com` and omits bare IPv6 literals when no IPv6 route exists.
pub fn default_static_update_origins() -> Vec<String> {
    let mut out = Vec::new();
    for orig in ALT_TLS_ORIGINS
        .iter()
        .chain(DIRECT_443_ORIGINS.iter())
        .chain(CLOUDFLARE_ORIGINS.iter())
    {
        if is_non_loopback_ipv6_literal_origin(orig) && !has_ipv6_route_to_origin(orig) {
            tracing::debug!(
                origin = %orig,
                "Omitting unreachable bare IPv6 origin from default update list"
            );
            continue;
        }
        if validate_trusted_static_update_origin(orig).is_ok()
            && !out.iter().any(|existing| existing == orig)
        {
            out.push((*orig).to_string());
        }
    }
    out
}

/// Compares dotted semantic versions (`1.4.20` > `1.4.19`, `1.5.0` > `1.4.99`).
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> Vec<u64> {
        let core = s
            .trim()
            .trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("");
        core.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let pa = parse(a);
    let pb = parse(b);
    let len = pa.len().max(pb.len()).max(3);
    for idx in 0..len {
        let va = pa.get(idx).copied().unwrap_or(0);
        let vb = pb.get(idx).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => continue,
            non_eq => return non_eq,
        }
    }
    Ordering::Equal
}

pub fn parse_version_json_manifest(raw: &str) -> Option<ParsedUpdateManifest> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let win = obj.get("windows").and_then(|v| v.as_object()).or_else(|| {
        obj.get("platforms")
            .and_then(|p| p.get("windows"))
            .and_then(|v| v.as_object())
    });
    let src = win.unwrap_or(obj);

    let version = src
        .get("versionName")
        .or_else(|| src.get("version"))
        .or_else(|| obj.get("versionName"))
        .or_else(|| obj.get("version"))
        .and_then(|v| v.as_str())?
        .trim()
        .to_string();
    if version.is_empty() {
        return None;
    }

    let clean_hex64 = |v: Option<&serde_json::Value>| -> Option<String> {
        let s = v?.as_str()?.trim().to_ascii_lowercase();
        if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(s)
        } else {
            None
        }
    };
    let clean_sha512 = |v: Option<&serde_json::Value>| -> Option<String> {
        let s = v?.as_str()?.trim();
        if s.len() >= 40
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        {
            Some(s.to_string())
        } else {
            None
        }
    };

    // Never inherit top-level Android APK sha256/sha512 when a dedicated `windows` block exists!
    let setup_sha256 = clean_hex64(if win.is_some() {
        src.get("sha256")
    } else {
        src.get("sha256").or_else(|| obj.get("sha256"))
    });
    let setup_sha512 = clean_sha512(if win.is_some() {
        src.get("sha512")
    } else {
        src.get("sha512").or_else(|| obj.get("sha512"))
    });
    let portable_sha256 = clean_hex64(if win.is_some() {
        src.get("portableSha256")
    } else {
        src.get("portableSha256")
            .or_else(|| obj.get("portableSha256"))
    });
    let portable_sha512 = clean_sha512(if win.is_some() {
        src.get("portableSha512")
    } else {
        src.get("portableSha512")
            .or_else(|| obj.get("portableSha512"))
    });
    let file_name = src
        .get("fileName")
        .or_else(|| src.get("setupUrl"))
        .or_else(|| src.get("url"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.rsplit('/').next())
        .filter(|s| s.ends_with(".exe"))
        .map(ToOwned::to_owned);
    let size = src
        .get("sizeBytes")
        .or_else(|| src.get("size"))
        .or_else(|| {
            if win.is_none() {
                obj.get("sizeBytes").or_else(|| obj.get("size"))
            } else {
                None
            }
        })
        .and_then(|v| v.as_u64());
    let mut portable_size = src
        .get("portableSizeBytes")
        .or_else(|| src.get("portableSize"))
        .or_else(|| {
            if win.is_none() {
                obj.get("portableSizeBytes")
                    .or_else(|| obj.get("portableSize"))
            } else {
                None
            }
        })
        .and_then(|v| v.as_u64());
    if portable_size.is_none()
        && file_name
            .as_deref()
            .is_some_and(|name| name.starts_with("AstraNexus-Portable-"))
    {
        portable_size = size;
    }
    let notes = src
        .get("changelog")
        .or_else(|| src.get("notes"))
        .or_else(|| obj.get("changelog"))
        .or_else(|| obj.get("notes"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);

    Some(ParsedUpdateManifest {
        version,
        file_name,
        setup_sha256,
        setup_sha512,
        portable_sha256,
        portable_sha512,
        size,
        portable_size,
        notes,
        ed25519_signature: None,
    })
}

/// Produces the canonical LF representation of `latest.yml` with any `ed25519Signature:`
/// line removed so manifest signing and signature verification hash identical bytes.
pub fn canonicalize_latest_yml_for_signature(yml: &str) -> String {
    let norm = yml.replace("\r\n", "\n");
    let kept: Vec<&str> = norm
        .lines()
        .filter(|line| !line.trim_start().starts_with("ed25519Signature:"))
        .collect();
    if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    }
}

/// Signs a `latest.yml` manifest with a 32-byte Ed25519 private seed and returns base64 signature.
pub fn sign_latest_yml_ed25519(yml: &str, seed_32: &[u8; 32]) -> CoreResult<String> {
    let key_pair = Ed25519KeyPair::from_seed_unchecked(seed_32)
        .map_err(|e| CoreError::Crypto(format!("invalid Ed25519 signing seed: {e}")))?;
    let canonical = canonicalize_latest_yml_for_signature(yml);
    let sig = key_pair.sign(canonical.as_bytes());
    Ok(BASE64.encode(sig.as_ref()))
}

/// Verifies the detached `ed25519Signature:` inside a `latest.yml` manifest against a
/// base64-encoded 32-byte Ed25519 public key.
pub fn verify_latest_yml_ed25519(yml: &str, sig_b64: &str, pubkey_b64: &str) -> CoreResult<()> {
    let pubkey_bytes = BASE64
        .decode(pubkey_b64.trim())
        .map_err(|e| CoreError::Crypto(format!("invalid Ed25519 public key base64: {e}")))?;
    if pubkey_bytes.len() != 32 {
        return Err(CoreError::Crypto(format!(
            "invalid Ed25519 public key length: {} (expected 32)",
            pubkey_bytes.len()
        )));
    }
    let sig_bytes = BASE64
        .decode(sig_b64.trim())
        .map_err(|e| CoreError::Crypto(format!("invalid Ed25519 signature base64: {e}")))?;
    if sig_bytes.len() != 64 {
        return Err(CoreError::Crypto(format!(
            "invalid Ed25519 signature length: {} (expected 64)",
            sig_bytes.len()
        )));
    }
    let canonical = canonicalize_latest_yml_for_signature(yml);
    UnparsedPublicKey::new(&ED25519, &pubkey_bytes)
        .verify(canonical.as_bytes(), &sig_bytes)
        .map_err(|_| CoreError::Crypto("update manifest Ed25519 signature mismatch".into()))
}

pub fn parse_latest_yml_manifest(yml: &str) -> Option<ParsedUpdateManifest> {
    let mut version: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut setup_sha512: Option<String> = None;
    let mut setup_sha256: Option<String> = None;
    let mut portable_sha256: Option<String> = None;
    let mut portable_sha512: Option<String> = None;
    let mut size: Option<u64> = None;
    let mut portable_size: Option<u64> = None;
    let mut ed25519_signature: Option<String> = None;

    for raw_line in yml.lines() {
        let line = raw_line.trim();
        let clean_val = |v: &str| v.trim().trim_matches('\'').trim_matches('"').to_string();
        if let Some(rest) = line.strip_prefix("version:") {
            let v = clean_val(rest);
            if !v.is_empty() {
                version = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("path:") {
            let v = clean_val(rest);
            if !v.is_empty() {
                file_name = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("- url:") {
            if file_name.is_none() {
                let v = clean_val(rest);
                if !v.is_empty() {
                    file_name = Some(v);
                }
            }
        } else if let Some(rest) = line.strip_prefix("sha512:") {
            let v = clean_val(rest);
            if v.len() >= 40 {
                setup_sha512 = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("sha256:") {
            let v = clean_val(rest).to_ascii_lowercase();
            if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                setup_sha256 = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("portableSha256:") {
            let v = clean_val(rest).to_ascii_lowercase();
            if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                portable_sha256 = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("portableSha512:") {
            let v = clean_val(rest);
            if v.len() >= 40 {
                portable_sha512 = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("ed25519Signature:") {
            let v = clean_val(rest);
            if !v.is_empty() {
                ed25519_signature = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("size:")
            && let Ok(n) = clean_val(rest).parse::<u64>()
        {
            size = Some(n);
        } else if let Some(rest) = line.strip_prefix("portableSize:")
            && let Ok(n) = clean_val(rest).parse::<u64>()
        {
            portable_size = Some(n);
        }
    }

    let file_looks_portable = file_name
        .as_deref()
        .is_some_and(|name| name.starts_with("AstraNexus-Portable-"));
    if file_looks_portable {
        if portable_sha512.is_none() {
            portable_sha512 = setup_sha512.clone();
        }
        if portable_sha256.is_none() {
            portable_sha256 = setup_sha256.clone();
        }
        if portable_size.is_none() {
            portable_size = size;
        }
    }

    Some(ParsedUpdateManifest {
        version: version?,
        file_name,
        setup_sha256,
        setup_sha512,
        portable_sha256,
        portable_sha512,
        size,
        portable_size,
        notes: None,
        ed25519_signature,
    })
}

/// 3-stage Anti-TSPU Auto-Updater with Mirrors-First source priority:
/// - **Stage 1**: Probes trusted static Astra server mirrors first (`/api/app-versions`,
///   `/uploads/astra-nexus-version.json`, 9.8 KB `/api/media/chunk`, `/uploads/win/latest.yml`)
///   with fast connect/timeout bounds, then automatically falls back to GitHub Releases
///   (`releases/latest/download/latest.yml`, zero GitHub API usage) only if all mirrors fail.
///   Enforces downgrade protection (`semver > current_version`) and optional Ed25519 signature checks.
/// - **Stage 2**: Validates every HTTP redirect hop against trusted hosts before connecting; downloads
///   via fast 128 KB Range chunks or Anti-TSPU 9.8 KB chunks (`/api/media/chunk?close=1` on mirrors,
///   `Range` + `Connection: close` on GitHub), falling back to GitHub Releases if mirrors fail (and
///   to server mirrors if GitHub was selected and fails).
/// - **Stage 3**: Verifies PE `MZ` header (for `.exe`) + streaming SHA-256 (and optional SHA-512)
///   against the authoritative manifest before exposing the verified file for launch; deletes on mismatch.
#[derive(Clone)]
pub struct AntiTspuUpdater {
    http: AstraHttpClient,
    github_release_base: Option<String>,
    github_timeout: Duration,
    static_origins: Vec<String>,
    current_version: String,
    is_portable: bool,
    ed25519_public_key_b64: Option<String>,
}

impl AntiTspuUpdater {
    pub fn new(http: AstraHttpClient, is_portable: bool) -> Self {
        let mut origins = Vec::new();
        let active = http.active_origin();
        // Only place the active session origin ahead of `ALT_TLS_ORIGINS` (`:8443`) when
        // it is an uncapped direct mirror; when the active route is in «18КБ» mode or
        // behind Cloudflare, prioritize direct `:8443` / `:443` mirrors first.
        if !http.is_route_16k_capped()
            && let Ok(valid_active) = validate_trusted_static_update_origin(&active)
            && !is_cloudflare_proxied_url(&valid_active)
        {
            origins.push(valid_active);
        }
        for orig in default_static_update_origins() {
            if !origins.contains(&orig) {
                origins.push(orig);
            }
        }
        Self {
            http,
            github_release_base: validate_trusted_static_update_origin(GITHUB_RELEASES_LATEST_BASE)
                .ok(),
            github_timeout: GITHUB_MANIFEST_TIMEOUT,
            static_origins: origins,
            current_version: APP_VERSION_NAME.to_string(),
            is_portable,
            ed25519_public_key_b64: UPDATE_MANIFEST_ED25519_PUBLIC_KEY_B64.map(str::to_string),
        }
    }

    pub fn with_custom_origins(
        http: AstraHttpClient,
        origins: Vec<String>,
        current_version: impl Into<String>,
        is_portable: bool,
    ) -> CoreResult<Self> {
        Self::with_github_and_mirrors(http, None, origins, current_version, is_portable)
    }

    /// Constructs an updater with an explicit optional GitHub Releases download base
    /// and ordered fallback static Astra mirror origins (used in production and integration tests).
    pub fn with_github_and_mirrors(
        http: AstraHttpClient,
        github_release_base: Option<String>,
        mirror_origins: Vec<String>,
        current_version: impl Into<String>,
        is_portable: bool,
    ) -> CoreResult<Self> {
        let validated_github = match github_release_base {
            Some(base) => Some(validate_trusted_static_update_origin(&base)?),
            None => None,
        };
        let mut validated_mirrors = Vec::new();
        for orig in mirror_origins {
            let clean = validate_trusted_static_update_origin(&orig)?;
            if !validated_mirrors.contains(&clean) {
                validated_mirrors.push(clean);
            }
        }
        if validated_github.is_none() && validated_mirrors.is_empty() {
            return Err(CoreError::UntrustedHost(
                "no trusted update sources configured".into(),
            ));
        }
        Ok(Self {
            http,
            github_release_base: validated_github,
            github_timeout: GITHUB_MANIFEST_TIMEOUT,
            static_origins: validated_mirrors,
            current_version: current_version.into(),
            is_portable,
            ed25519_public_key_b64: UPDATE_MANIFEST_ED25519_PUBLIC_KEY_B64.map(str::to_string),
        })
    }

    pub fn with_github_timeout(mut self, timeout: Duration) -> Self {
        self.github_timeout = timeout;
        self
    }

    pub fn with_ed25519_public_key(mut self, pubkey_b64: Option<String>) -> Self {
        self.ed25519_public_key_b64 = pubkey_b64
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    fn verify_yml_signature_if_configured(
        &self,
        raw_yml: &str,
        mf: &ParsedUpdateManifest,
    ) -> CoreResult<bool> {
        let Some(ref pubkey_b64) = self.ed25519_public_key_b64 else {
            return Ok(false);
        };
        let sig_b64 = mf.ed25519_signature.as_deref().ok_or_else(|| {
            CoreError::Crypto("update manifest missing required ed25519Signature".into())
        })?;
        verify_latest_yml_ed25519(raw_yml, sig_b64, pubkey_b64)?;
        Ok(true)
    }

    fn select_manifest_hashes(
        &self,
        mf: &ParsedUpdateManifest,
    ) -> (Option<String>, Option<String>) {
        if self.is_portable {
            (mf.portable_sha256.clone(), mf.portable_sha512.clone())
        } else {
            (mf.setup_sha256.clone(), mf.setup_sha512.clone())
        }
    }

    fn select_manifest_expected_size(&self, mf: &ParsedUpdateManifest) -> Option<u64> {
        if self.is_portable {
            mf.portable_size
        } else {
            mf.size
        }
    }

    /// Stage 1: Checks trusted static Astra mirrors first (fast-failing unreachable hosts),
    /// falling back automatically to GitHub Releases `latest.yml` only if all mirrors fail.
    pub async fn check_for_update(&self) -> CoreResult<UpdateCheckOutcome> {
        let client_ephemeral = self.http.build_no_redirect_client(false)?;
        let mut mirror_errors: Vec<(String, CoreError)> = Vec::new();
        let mut saw_mirror_up_to_date = false;

        // 1a. Primary source: trusted static Astra mirrors (active mirror first)
        for (idx, origin) in self.static_origins.iter().enumerate() {
            // Re-assert trust invariant before every network call
            let Ok(trusted_origin) = validate_trusted_static_update_origin(origin) else {
                continue;
            };
            if is_non_loopback_ipv6_literal_origin(&trusted_origin)
                && !has_ipv6_route_to_origin(&trusted_origin)
            {
                tracing::debug!(
                    origin = %trusted_origin,
                    "Skipping unreachable bare IPv6 update origin (no IPv6 route)"
                );
                continue;
            }
            match self
                .probe_single_static_origin(&client_ephemeral, &trusted_origin)
                .await
            {
                Ok(Some((manifest, signature_verified))) => {
                    if compare_semver(&manifest.version, &self.current_version) != Ordering::Greater
                    {
                        if self.github_release_base.is_none() {
                            return Ok(UpdateCheckOutcome::UpToDate {
                                current_version: self.current_version.clone(),
                            });
                        }
                        saw_mirror_up_to_date = true;
                        break;
                    }
                    let (expected_sha256, expected_sha512) = self.select_manifest_hashes(&manifest);
                    // Require at least one cryptographic hash from the static host!
                    if expected_sha256.is_none() && expected_sha512.is_none() {
                        mirror_errors.push((
                            trusted_origin.clone(),
                            CoreError::Protocol(format!(
                                "manifest {} from {trusted_origin} missing SHA-256/SHA-512 hash",
                                manifest.version
                            )),
                        ));
                        continue;
                    }
                    let installer_path = resolve_installer_path(
                        &manifest.version,
                        manifest.file_name.as_deref(),
                        self.is_portable,
                    );
                    if !is_allowed_windows_installer_path(&installer_path, self.is_portable) {
                        return Err(CoreError::UntrustedHost(format!(
                            "rejected disallowed installer path: {installer_path}"
                        )));
                    }
                    let download_url = format!("{trusted_origin}{installer_path}");
                    let fallback_origins = self
                        .static_origins
                        .iter()
                        .enumerate()
                        .filter(|&(i, _)| i != idx)
                        .map(|(_, o)| o.clone())
                        .collect();
                    let expected_size = self.select_manifest_expected_size(&manifest);
                    return Ok(UpdateCheckOutcome::Available(UpdateArtifactInfo {
                        version: manifest.version,
                        origin: trusted_origin,
                        installer_path,
                        download_url,
                        sha256: expected_sha256,
                        sha512: expected_sha512,
                        expected_size,
                        is_portable: self.is_portable,
                        notes: manifest.notes,
                        source: UpdateSourceKind::StaticMirror,
                        fallback_origins,
                        signature_verified,
                    }));
                }
                Ok(None) => {}
                Err(err @ (CoreError::UntrustedHost(_) | CoreError::Crypto(_))) => {
                    return Err(err);
                }
                Err(err) => {
                    tracing::warn!(
                        mirror = %trusted_origin,
                        error = %err,
                        "Static update mirror check failed; trying next mirror"
                    );
                    mirror_errors.push((trusted_origin, err));
                }
            }
        }

        // 1b. Fallback source: GitHub Releases (no rate-limited API)
        let mut gh_error: Option<CoreError> = None;
        if let Some(ref gh_base) = self.github_release_base {
            if saw_mirror_up_to_date {
                tracing::debug!(
                    "Static Astra mirror reported up-to-date; verifying against GitHub Releases"
                );
            } else if !self.static_origins.is_empty() {
                tracing::warn!(
                    mirror_errors = mirror_errors.len(),
                    "Static Astra mirrors failed update check; falling back to GitHub Releases"
                );
            }
            let trusted_gh_base = validate_trusted_static_update_origin(gh_base)?;
            match self
                .probe_github_release(&client_ephemeral, &trusted_gh_base)
                .await
            {
                Ok((manifest, signature_verified)) => {
                    if compare_semver(&manifest.version, &self.current_version) != Ordering::Greater
                    {
                        return Ok(UpdateCheckOutcome::UpToDate {
                            current_version: self.current_version.clone(),
                        });
                    }
                    let (expected_sha256, expected_sha512) = self.select_manifest_hashes(&manifest);
                    if expected_sha256.is_none() && expected_sha512.is_none() {
                        return Err(CoreError::Crypto(format!(
                            "GitHub manifest {} missing SHA-256/SHA-512 hash",
                            manifest.version
                        )));
                    } else {
                        let installer_path = resolve_github_installer_path(
                            &manifest.version,
                            manifest.file_name.as_deref(),
                            self.is_portable,
                        );
                        if !is_allowed_windows_installer_path(&installer_path, self.is_portable) {
                            return Err(CoreError::UntrustedHost(format!(
                                "rejected disallowed GitHub installer path: {installer_path}"
                            )));
                        }
                        let download_url = format!("{trusted_gh_base}{installer_path}");
                        let expected_size = self.select_manifest_expected_size(&manifest);
                        return Ok(UpdateCheckOutcome::Available(UpdateArtifactInfo {
                            version: manifest.version,
                            origin: trusted_gh_base,
                            installer_path,
                            download_url,
                            sha256: expected_sha256,
                            sha512: expected_sha512,
                            expected_size,
                            is_portable: self.is_portable,
                            notes: manifest.notes,
                            source: UpdateSourceKind::GitHubReleases,
                            fallback_origins: self.static_origins.clone(),
                            signature_verified,
                        }));
                    }
                }
                Err(err @ (CoreError::UntrustedHost(_) | CoreError::Crypto(_))) => {
                    return Err(err);
                }
                Err(err) => {
                    gh_error = Some(err);
                }
            }
        }

        if saw_mirror_up_to_date {
            return Ok(UpdateCheckOutcome::UpToDate {
                current_version: self.current_version.clone(),
            });
        }
        if !mirror_errors.is_empty() {
            return Err(select_most_relevant_mirror_error(
                mirror_errors,
                "Сервер обновлений временно недоступен",
            ));
        }
        Err(gh_error
            .unwrap_or_else(|| CoreError::Network("Сервер обновлений временно недоступен".into())))
    }

    async fn probe_github_release(
        &self,
        client: &reqwest::Client,
        gh_base: &str,
    ) -> CoreResult<(ParsedUpdateManifest, bool)> {
        let yml_url = format!("{gh_base}/latest.yml");
        let (resp, _) = send_with_trusted_redirects(
            client,
            gh_base,
            &yml_url,
            self.github_timeout,
            &[
                ("Accept", "text/plain, text/yaml, */*"),
                ("Cache-Control", "no-cache"),
                ("Connection", "close"),
            ],
        )
        .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body: format!("GitHub manifest HTTP {}", status.as_u16()),
            });
        }
        let text = resp.text().await?;
        let manifest = parse_latest_yml_manifest(&text).ok_or_else(|| {
            CoreError::Protocol("failed to parse latest.yml from GitHub Releases".into())
        })?;
        let sig_verified = self.verify_yml_signature_if_configured(&text, &manifest)?;
        if !manifest_has_hash(&manifest, self.is_portable) {
            return Err(CoreError::Crypto(format!(
                "GitHub latest.yml {} missing SHA-256/SHA-512 hash",
                manifest.version
            )));
        }
        Ok((manifest, sig_verified))
    }

    async fn probe_single_static_origin(
        &self,
        client: &reqwest::Client,
        origin: &str,
    ) -> CoreResult<Option<(ParsedUpdateManifest, bool)>> {
        let ts = unix_now_ms();
        let manifest_timeout = STATIC_MIRROR_MANIFEST_TIMEOUT;

        // When Ed25519 manifest signature enforcement is enabled, only signed `latest.yml`
        // manifests are accepted (preventing unsigned JSON fallback bypasses).
        if self.ed25519_public_key_b64.is_none() {
            // 1. JSON endpoints: /api/app-versions and /uploads/astra-nexus-version.json
            for path in ["/api/app-versions", "/uploads/astra-nexus-version.json"] {
                let url = format!("{origin}{path}?t={ts}");
                let res = send_with_trusted_redirects_detail(
                    client,
                    origin,
                    &url,
                    manifest_timeout,
                    &[("Accept", "application/json"), ("Connection", "close")],
                )
                .await;
                match res {
                    Ok((resp, _)) => {
                        if resp.status().is_success()
                            && let Ok(text) = resp.text().await
                            && let Some(mf) = parse_version_json_manifest(&text)
                            && manifest_has_hash(&mf, self.is_portable)
                        {
                            return Ok(Some((mf, false)));
                        }
                    }
                    Err(RedirectFailure {
                        err: err @ CoreError::UntrustedHost(_),
                        ..
                    }) => return Err(err),
                    Err(RedirectFailure {
                        err,
                        connect_failed: true,
                    }) => return Err(err),
                    Err(_) => {}
                }
            }

            // 2. Anti-TSPU <= 9.8 KB multi-chunk fallback for /uploads/astra-nexus-version.json
            //    (handles manifests larger than 9.8 KB via X-Total-Size up to 256 KB).
            let mut manifest_bytes = Vec::new();
            let mut offset = 0usize;
            let mut expected_total: Option<usize> = None;
            for chunk_idx in 0..28 {
                let chunk_url = format!(
                    "{origin}/api/media/chunk?path=%2Fuploads%2Fastra-nexus-version.json&offset={offset}&len={MEDIA_CHUNK_SIZE_ANTI_TSPU}&close=1&t={ts}"
                );
                let resp = match send_with_trusted_redirects_detail(
                    client,
                    origin,
                    &chunk_url,
                    manifest_timeout,
                    &[
                        ("Accept", "application/octet-stream"),
                        ("Connection", "close"),
                    ],
                )
                .await
                {
                    Ok((r, _)) => r,
                    Err(RedirectFailure {
                        err: err @ CoreError::UntrustedHost(_),
                        ..
                    }) => return Err(err),
                    Err(RedirectFailure {
                        err,
                        connect_failed: true,
                    }) if chunk_idx == 0 => return Err(err),
                    Err(_) => {
                        manifest_bytes.clear();
                        break;
                    }
                };
                if !resp.status().is_success() {
                    manifest_bytes.clear();
                    break;
                }
                if expected_total.is_none() {
                    expected_total = resp
                        .headers()
                        .get("x-total-size")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|&n| n > 0 && n <= 256 * 1024);
                }
                let Ok(chunk) = resp.bytes().await else {
                    manifest_bytes.clear();
                    break;
                };
                if chunk.is_empty() {
                    break;
                }
                manifest_bytes.extend_from_slice(&chunk);
                offset += chunk.len();
                if let Some(tot) = expected_total {
                    if offset >= tot {
                        manifest_bytes.truncate(tot);
                        break;
                    }
                } else if chunk.len() < MEDIA_CHUNK_SIZE_ANTI_TSPU {
                    break;
                }
            }
            if !manifest_bytes.is_empty()
                && let Ok(text) = String::from_utf8(manifest_bytes)
                && let Some(mf) = parse_version_json_manifest(&text)
                && manifest_has_hash(&mf, self.is_portable)
            {
                return Ok(Some((mf, false)));
            }
        }

        // 3. YAML manifest: /uploads/win/latest.yml
        let yml_url = format!("{origin}/uploads/win/latest.yml?t={ts}");
        match send_with_trusted_redirects_detail(
            client,
            origin,
            &yml_url,
            manifest_timeout,
            &[("Connection", "close")],
        )
        .await
        {
            Ok((resp, _)) => {
                if resp.status().is_success()
                    && let Ok(text) = resp.text().await
                    && let Some(mf) = parse_latest_yml_manifest(&text)
                    && manifest_has_hash(&mf, self.is_portable)
                {
                    let sig_verified = self.verify_yml_signature_if_configured(&text, &mf)?;
                    return Ok(Some((mf, sig_verified)));
                }
            }
            Err(RedirectFailure {
                err: err @ CoreError::UntrustedHost(_),
                ..
            }) => return Err(err),
            Err(RedirectFailure {
                err,
                connect_failed: true,
            }) => return Err(err),
            Err(_) => {}
        }

        Ok(None)
    }

    /// Stages 2 & 3: Downloads the update artifact from GitHub Releases or trusted static mirrors
    /// (with fast 128 KB Range streaming, 9.8 KB Anti-TSPU step-down, and automatic mirror fallback),
    /// validates downgrade/host/PE/SHA-256/SHA-512 invariants, and deletes corrupted artifacts.
    pub async fn download_and_verify<F>(
        &self,
        artifact: &UpdateArtifactInfo,
        dest_dir: &Path,
        require_pe_header: bool,
        on_progress: F,
    ) -> CoreResult<VerifiedUpdateFile>
    where
        F: Fn(UpdateDownloadProgress) + Send + Sync + 'static,
    {
        if compare_semver(&artifact.version, &self.current_version) != Ordering::Greater {
            return Err(CoreError::Protocol(format!(
                "refusing downgrade or non-newer update {} (current {})",
                artifact.version, self.current_version
            )));
        }
        let trusted_origin = validate_trusted_static_update_origin(&artifact.origin)?;
        if !is_allowed_windows_installer_path(&artifact.installer_path, artifact.is_portable) {
            return Err(CoreError::UntrustedHost(format!(
                "refusing disallowed installer path: {}",
                artifact.installer_path
            )));
        }
        let canonical_url = format!("{trusted_origin}{}", artifact.installer_path);
        if artifact.download_url.trim() != canonical_url {
            return Err(CoreError::UntrustedHost(format!(
                "refusing mismatched update download_url: {} != {canonical_url}",
                artifact.download_url
            )));
        }
        if artifact.sha256.is_none() && artifact.sha512.is_none() {
            return Err(CoreError::Crypto(
                "refusing update download without authoritative SHA-256 or SHA-512 hash".into(),
            ));
        }

        fs::create_dir_all(dest_dir)?;
        let file_name = artifact
            .installer_path
            .rsplit('/')
            .next()
            .unwrap_or("AstraNexus-Update.exe");
        let dest_path = dest_dir.join(file_name);
        let part_path = dest_dir.join(format!("{file_name}.resume.part"));
        let meta_path = dest_dir.join(format!("{file_name}.resume.json"));
        let progress_cb = Arc::new(on_progress);
        let client_pooled = self.http.build_no_redirect_client(true)?;
        let client_ephemeral = self.http.build_no_redirect_client(false)?;

        let mut actual_source = artifact.source;
        let used_anti_tspu_chunks: bool;

        if artifact.source == UpdateSourceKind::GitHubReleases {
            match self
                .download_from_github_release(
                    &client_pooled,
                    &client_ephemeral,
                    &trusted_origin,
                    &canonical_url,
                    artifact,
                    &part_path,
                    &meta_path,
                    progress_cb.clone(),
                )
                .await
            {
                Ok(anti_tspu) => {
                    used_anti_tspu_chunks = anti_tspu;
                }
                Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                Err(gh_err) => {
                    tracing::warn!(
                        error = %gh_err,
                        "GitHub Releases binary download failed; attempting fallback static Astra mirrors"
                    );
                    let fallback_mirrors = self.collect_fallback_mirrors(artifact, None);
                    if fallback_mirrors.is_empty() {
                        return Err(gh_err);
                    }
                    progress_cb(UpdateDownloadProgress {
                        percent: 2,
                        downloaded_bytes: 0,
                        total_bytes: artifact.expected_size.unwrap_or(0),
                        stage_label:
                            "Этап 2/3: GitHub недоступен — загрузка с резервного зеркала...".into(),
                    });
                    used_anti_tspu_chunks = self
                        .download_from_mirror_list(
                            &client_pooled,
                            &client_ephemeral,
                            &fallback_mirrors,
                            artifact,
                            &part_path,
                            &meta_path,
                            progress_cb.clone(),
                        )
                        .await?;
                    actual_source = UpdateSourceKind::StaticMirror;
                }
            }
        } else {
            let mut mirrors = vec![trusted_origin.clone()];
            mirrors.extend(self.collect_fallback_mirrors(artifact, Some(&trusted_origin)));
            match self
                .download_from_mirror_list(
                    &client_pooled,
                    &client_ephemeral,
                    &mirrors,
                    artifact,
                    &part_path,
                    &meta_path,
                    progress_cb.clone(),
                )
                .await
            {
                Ok(anti_tspu) => {
                    used_anti_tspu_chunks = anti_tspu;
                }
                Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                Err(mirror_err) => {
                    let Some(ref gh_base) = self.github_release_base else {
                        return Err(mirror_err);
                    };
                    tracing::warn!(
                        error = %mirror_err,
                        "Static Astra mirror binary download failed; attempting fallback GitHub Releases"
                    );
                    let trusted_gh_base = validate_trusted_static_update_origin(gh_base)?;
                    let gh_installer_path = resolve_github_installer_path(
                        &artifact.version,
                        Some(file_name),
                        artifact.is_portable,
                    );
                    if !is_allowed_windows_installer_path(&gh_installer_path, artifact.is_portable)
                    {
                        return Err(CoreError::UntrustedHost(format!(
                            "rejected disallowed GitHub fallback installer path: {gh_installer_path}"
                        )));
                    }
                    let gh_canonical_url = format!("{trusted_gh_base}{gh_installer_path}");
                    progress_cb(UpdateDownloadProgress {
                        percent: 2,
                        downloaded_bytes: 0,
                        total_bytes: artifact.expected_size.unwrap_or(0),
                        stage_label:
                            "Этап 2/3: Зеркала недоступны — загрузка с резервного GitHub Releases..."
                                .into(),
                    });
                    match self
                        .download_from_github_release(
                            &client_pooled,
                            &client_ephemeral,
                            &trusted_gh_base,
                            &gh_canonical_url,
                            artifact,
                            &part_path,
                            &meta_path,
                            progress_cb.clone(),
                        )
                        .await
                    {
                        Ok(anti_tspu) => {
                            used_anti_tspu_chunks = anti_tspu;
                            actual_source = UpdateSourceKind::GitHubReleases;
                        }
                        Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                        Err(gh_err) => {
                            tracing::warn!(
                                error = %gh_err,
                                mirror_error = %mirror_err,
                                "GitHub Releases fallback binary download also failed"
                            );
                            return Err(mirror_err);
                        }
                    }
                }
            }
        }

        // Stage 3: Strict PE header + SHA-256 / SHA-512 cryptographic verification
        progress_cb(UpdateDownloadProgress {
            percent: 99,
            downloaded_bytes: artifact.expected_size.unwrap_or(0),
            total_bytes: artifact.expected_size.unwrap_or(0),
            stage_label: "Этап 3/3: Проверка SHA-256 и заголовка PE...".into(),
        });

        let verified = match verify_downloaded_artifact(
            &part_path,
            artifact.sha256.as_deref(),
            artifact.sha512.as_deref(),
            require_pe_header,
        ) {
            Ok((sha256_hex, size_bytes)) => {
                if let Some(exp_size) = artifact.expected_size
                    && size_bytes != exp_size
                {
                    let _ = fs::remove_file(&part_path);
                    let _ = fs::remove_file(&meta_path);
                    return Err(CoreError::Crypto(format!(
                        "assembled update size mismatch: expected {exp_size}, got {size_bytes}"
                    )));
                }
                if dest_path.exists() {
                    let _ = fs::remove_file(&dest_path);
                }
                fs::rename(&part_path, &dest_path)?;
                let _ = fs::remove_file(&meta_path);
                VerifiedUpdateFile {
                    version: artifact.version.clone(),
                    path: dest_path,
                    sha256_hex,
                    size_bytes,
                    used_anti_tspu_chunks,
                    source: actual_source,
                    signature_verified: artifact.signature_verified,
                }
            }
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
                return Err(err);
            }
        };

        progress_cb(UpdateDownloadProgress {
            percent: 100,
            downloaded_bytes: verified.size_bytes,
            total_bytes: verified.size_bytes,
            stage_label: "Обновление проверено (SHA-256 OK)".into(),
        });

        Ok(verified)
    }

    fn collect_fallback_mirrors(
        &self,
        artifact: &UpdateArtifactInfo,
        exclude_origin: Option<&str>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for cand in artifact
            .fallback_origins
            .iter()
            .chain(self.static_origins.iter())
        {
            let Ok(valid) = validate_trusted_static_update_origin(cand) else {
                continue;
            };
            if exclude_origin.is_some_and(|ex| ex == valid) {
                continue;
            }
            if !out.contains(&valid) {
                out.push(valid);
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_from_github_release(
        &self,
        client_pooled: &reqwest::Client,
        client_ephemeral: &reqwest::Client,
        expected_origin: &str,
        canonical_url: &str,
        artifact: &UpdateArtifactInfo,
        part_path: &Path,
        meta_path: &Path,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<bool> {
        progress_cb(UpdateDownloadProgress {
            percent: 1,
            downloaded_bytes: 0,
            total_bytes: artifact.expected_size.unwrap_or(0),
            stage_label: "Этап 2/3: Проба прямого потока GitHub Releases (32 КБ)...".into(),
        });

        match self
            .probe_range_32kb(
                client_pooled,
                expected_origin,
                canonical_url,
                self.github_timeout,
            )
            .await
        {
            Ok(DirectProbeOutcome::RangeSupported {
                total,
                resolved_url,
            }) => {
                if let Some(exp) = artifact.expected_size
                    && exp != total
                {
                    return Err(CoreError::Protocol(format!(
                        "GitHub release size mismatch: expected {exp}, got {total}"
                    )));
                }
                let fast_res = self
                    .download_resumable_chunks(
                        client_pooled,
                        None,
                        expected_origin,
                        artifact,
                        &artifact.installer_path,
                        canonical_url,
                        Some(resolved_url.as_str()),
                        part_path,
                        meta_path,
                        total,
                        UPDATER_DIRECT_RANGE_CHUNK_BYTES,
                        false,
                        progress_cb.clone(),
                    )
                    .await;
                match fast_res {
                    Ok(()) => return Ok(false),
                    Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            Ok(DirectProbeOutcome::FullStreamSupported {
                total,
                resolved_url,
            }) => {
                if let Some(exp) = artifact.expected_size
                    && exp != total
                {
                    return Err(CoreError::Protocol(format!(
                        "GitHub release size mismatch: expected {exp}, got {total}"
                    )));
                }
                match self
                    .download_direct_stream(
                        client_pooled,
                        expected_origin,
                        resolved_url.as_str(),
                        part_path,
                        meta_path,
                        total,
                        progress_cb.clone(),
                    )
                    .await
                {
                    Ok(()) => return Ok(false),
                    Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            Ok(DirectProbeOutcome::Unsupported) => {}
            Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
            Err(_) => {}
        }

        // Anti-TSPU 9.8 KB HTTP Range chunks over ephemeral Connection: close connections on GitHub.
        let (total, resolved_url) = self
            .probe_range_64b(
                client_ephemeral,
                expected_origin,
                canonical_url,
                self.github_timeout,
            )
            .await?;
        if let Some(exp) = artifact.expected_size
            && exp != total
        {
            return Err(CoreError::Protocol(format!(
                "GitHub release size mismatch: expected {exp}, got {total}"
            )));
        }
        self.download_resumable_chunks(
            client_ephemeral,
            None,
            expected_origin,
            artifact,
            &artifact.installer_path,
            canonical_url,
            Some(resolved_url.as_str()),
            part_path,
            meta_path,
            total,
            MEDIA_CHUNK_SIZE_ANTI_TSPU,
            false,
            progress_cb,
        )
        .await?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_from_mirror_list(
        &self,
        client_pooled: &reqwest::Client,
        client_ephemeral: &reqwest::Client,
        mirrors: &[String],
        artifact: &UpdateArtifactInfo,
        part_path: &Path,
        meta_path: &Path,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<bool> {
        let mirror_installer_path =
            resolve_mirror_installer_path(&artifact.installer_path, artifact.is_portable)?;
        let mut errors: Vec<(String, CoreError)> = Vec::new();

        for mirror_origin in mirrors {
            let Ok(trusted_origin) = validate_trusted_static_update_origin(mirror_origin) else {
                continue;
            };
            if is_non_loopback_ipv6_literal_origin(&trusted_origin)
                && !has_ipv6_route_to_origin(&trusted_origin)
            {
                tracing::debug!(
                    mirror = %trusted_origin,
                    "Skipping unreachable bare IPv6 mirror during download (no IPv6 route)"
                );
                continue;
            }
            match self
                .download_from_single_mirror(
                    client_pooled,
                    client_ephemeral,
                    &trusted_origin,
                    &mirror_installer_path,
                    artifact,
                    part_path,
                    meta_path,
                    progress_cb.clone(),
                )
                .await
            {
                Ok(anti_tspu) => return Ok(anti_tspu),
                Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                Err(err) => {
                    tracing::warn!(
                        mirror = %trusted_origin,
                        error = %err,
                        "Static update mirror download failed; trying next mirror"
                    );
                    errors.push((trusted_origin, err));
                }
            }
        }

        Err(select_most_relevant_mirror_error(
            errors,
            "Не удалось скачать обновление с резервных зеркал",
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_from_single_mirror(
        &self,
        client_pooled: &reqwest::Client,
        client_ephemeral: &reqwest::Client,
        trusted_origin: &str,
        mirror_installer_path: &str,
        artifact: &UpdateArtifactInfo,
        part_path: &Path,
        meta_path: &Path,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<bool> {
        let canonical_url = format!("{trusted_origin}{mirror_installer_path}");
        // Always probe direct pooled streaming / 512 KB `Range` FIRST on every direct mirror
        // (`arlekin.com.ru:8443`, `pampuganaramon.twilightparadox.com:8443`, `31.57.13.130`,
        // `arlekin.com.ru`, etc.), even if the active chat session had `route_16k_capped` set.
        let direct_candidate =
            !is_cloudflare_proxied_url(trusted_origin) || !self.http.is_route_16k_capped();

        if direct_candidate {
            progress_cb(UpdateDownloadProgress {
                percent: 1,
                downloaded_bytes: 0,
                total_bytes: artifact.expected_size.unwrap_or(0),
                stage_label: "Этап 2/3: Проба прямого потока 32 КБ...".into(),
            });
            match self
                .probe_range_32kb(
                    client_pooled,
                    trusted_origin,
                    &canonical_url,
                    Duration::from_millis(4_500),
                )
                .await
            {
                Ok(DirectProbeOutcome::RangeSupported {
                    total,
                    resolved_url,
                }) => {
                    if let Some(exp) = artifact.expected_size
                        && exp != total
                    {
                        return Err(CoreError::Protocol(format!(
                            "mirror artifact size mismatch: expected {exp}, got {total}"
                        )));
                    }

                    let fast_res = self
                        .download_resumable_chunks(
                            client_pooled,
                            None,
                            trusted_origin,
                            artifact,
                            mirror_installer_path,
                            &canonical_url,
                            Some(resolved_url.as_str()),
                            part_path,
                            meta_path,
                            total,
                            UPDATER_DIRECT_RANGE_CHUNK_BYTES,
                            false,
                            progress_cb.clone(),
                        )
                        .await;
                    match fast_res {
                        Ok(()) => return Ok(false),
                        Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                        Err(err) => {
                            tracing::warn!(
                                mirror = %trusted_origin,
                                stage = "range_512kb",
                                error = %err,
                                "Mirror direct 512 KB pooled Range download failed; stepping down to /api/media/chunk"
                            );
                        }
                    }
                }
                Ok(DirectProbeOutcome::FullStreamSupported {
                    total,
                    resolved_url,
                }) => {
                    if let Some(exp) = artifact.expected_size
                        && exp != total
                    {
                        return Err(CoreError::Protocol(format!(
                            "mirror artifact size mismatch: expected {exp}, got {total}"
                        )));
                    }

                    match self
                        .download_direct_stream(
                            client_pooled,
                            trusted_origin,
                            resolved_url.as_str(),
                            part_path,
                            meta_path,
                            total,
                            progress_cb.clone(),
                        )
                        .await
                    {
                        Ok(()) => return Ok(false),
                        Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                        Err(err) => {
                            tracing::warn!(
                                mirror = %trusted_origin,
                                stage = "direct_stream",
                                error = %err,
                                "Mirror direct full-stream download failed; stepping down to /api/media/chunk"
                            );
                        }
                    }
                }
                Ok(DirectProbeOutcome::Unsupported) => {}
                Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                Err(err) => {
                    tracing::warn!(
                        mirror = %trusted_origin,
                        stage = "range_32kb",
                        error = %err,
                        "Mirror 32 KB Range probe failed; stepping down to /api/media/chunk"
                    );
                }
            }
        }

        let chunk_total = match self
            .probe_media_chunk_total(
                client_pooled,
                client_ephemeral,
                trusted_origin,
                mirror_installer_path,
            )
            .await
        {
            Ok(total) => total,
            Err(err) => {
                tracing::warn!(
                    mirror = %trusted_origin,
                    stage = "media_chunk_probe",
                    error = %err,
                    "Mirror /api/media/chunk probe failed"
                );
                return Err(err);
            }
        };
        if let Some(exp) = artifact.expected_size
            && exp != chunk_total
        {
            return Err(CoreError::Protocol(format!(
                "mirror artifact size mismatch: expected {exp}, got {chunk_total}"
            )));
        }

        let initial_step = select_anti_tspu_chunk_size(trusted_origin);
        let initial_stage = if initial_step <= MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU {
            "media_chunk_7200"
        } else {
            "media_chunk_9800"
        };
        match self
            .download_resumable_chunks(
                client_pooled,
                Some(client_ephemeral),
                trusted_origin,
                artifact,
                mirror_installer_path,
                &canonical_url,
                None,
                part_path,
                meta_path,
                chunk_total,
                initial_step,
                true,
                progress_cb.clone(),
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(err)
                if initial_step > MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU
                    && is_retryable_chunk_stepdown_error(&err) =>
            {
                tracing::warn!(
                    mirror = %trusted_origin,
                    stage = initial_stage,
                    error = %err,
                    "Mirror 9.8 KB anti-TSPU chunks failed; stepping down to 7.2 KB chunks"
                );
                progress_cb(UpdateDownloadProgress {
                    percent: 2,
                    downloaded_bytes: 0,
                    total_bytes: chunk_total,
                    stage_label: "Этап 2/3: Anti-TSPU загрузка 7.2 КБ чанками (16 потоков)..."
                        .into(),
                });
                if let Err(err_7200) = self
                    .download_resumable_chunks(
                        client_pooled,
                        Some(client_ephemeral),
                        trusted_origin,
                        artifact,
                        mirror_installer_path,
                        &canonical_url,
                        None,
                        part_path,
                        meta_path,
                        chunk_total,
                        MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU,
                        true,
                        progress_cb,
                    )
                    .await
                {
                    tracing::warn!(
                        mirror = %trusted_origin,
                        stage = "media_chunk_7200",
                        error = %err_7200,
                        "Mirror 7.2 KB anti-TSPU chunk download failed"
                    );
                    return Err(err_7200);
                }
                Ok(true)
            }
            Err(err) => {
                tracing::warn!(
                    mirror = %trusted_origin,
                    stage = initial_stage,
                    error = %err,
                    "Mirror anti-TSPU chunk download failed"
                );
                Err(err)
            }
        }
    }

    async fn probe_range_32kb(
        &self,
        client: &reqwest::Client,
        expected_origin: &str,
        download_url: &str,
        timeout: Duration,
    ) -> CoreResult<DirectProbeOutcome> {
        let range_hdr = format!("bytes=0-{}", RANGE_PROBE_BYTES - 1);
        let (resp, resolved_url) = send_with_trusted_redirects(
            client,
            expected_origin,
            download_url,
            timeout,
            &[("Range", &range_hdr), ("Accept-Encoding", "identity")],
        )
        .await?;

        let status = resp.status().as_u16();
        if status == 200 {
            if let Some(total) = resp.content_length()
                && total > 0
                && total <= MAX_INSTALLER_BYTES
            {
                return Ok(DirectProbeOutcome::FullStreamSupported {
                    total,
                    resolved_url,
                });
            }
            return Ok(DirectProbeOutcome::Unsupported);
        }
        if status != 206 {
            return Ok(DirectProbeOutcome::Unsupported);
        }
        let cr = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let total = parse_content_range_total(cr).unwrap_or(0);
        if total == 0 || total > MAX_INSTALLER_BYTES {
            return Ok(DirectProbeOutcome::Unsupported);
        }
        let expected_read = RANGE_PROBE_BYTES.min(total);
        let mut bytes_read = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(item) = stream.next().await {
            let chunk = item?;
            bytes_read = bytes_read.saturating_add(chunk.len() as u64);
        }
        if bytes_read < expected_read {
            return Err(CoreError::Network(format!(
                "Range 32KB probe truncated by TSPU ({bytes_read}/{expected_read} B)"
            )));
        }
        Ok(DirectProbeOutcome::RangeSupported {
            total,
            resolved_url,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_direct_stream(
        &self,
        client: &reqwest::Client,
        expected_origin: &str,
        download_url: &str,
        part_path: &Path,
        meta_path: &Path,
        expected_total: u64,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<()> {
        let (resp, _) = send_with_trusted_redirects(
            client,
            expected_origin,
            download_url,
            Duration::from_secs(300),
            &[("Accept-Encoding", "identity")],
        )
        .await?;
        if !resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status: resp.status().as_u16(),
                body: format!("direct stream HTTP {}", resp.status().as_u16()),
            });
        }
        let _ = fs::remove_file(meta_path);
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(part_path)?;

        let mut downloaded = 0u64;
        let started = Instant::now();
        let mut stream = resp.bytes_stream();
        loop {
            let read_timeout = if downloaded < RANGE_PROBE_BYTES {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(15)
            };
            let next_item = tokio::time::timeout(read_timeout, stream.next())
                .await
                .map_err(|_| {
                    CoreError::Network(format!(
                        "direct stream stalled at {downloaded}/{expected_total} B"
                    ))
                })?;
            let Some(item) = next_item else {
                break;
            };
            let chunk = item?;
            if downloaded.saturating_add(chunk.len() as u64) > expected_total {
                return Err(CoreError::Protocol(format!(
                    "direct stream exceeded expected size {expected_total}"
                )));
            }
            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;
            if downloaded < RANGE_PROBE_BYTES && started.elapsed() > Duration::from_secs(6) {
                return Err(CoreError::Network(
                    "direct stream throttled below 32 KB (possible TSPU cap)".into(),
                ));
            }
            let pct = (((downloaded * 98) / expected_total.max(1)) as u8).clamp(1, 98);
            progress_cb(UpdateDownloadProgress {
                percent: pct,
                downloaded_bytes: downloaded,
                total_bytes: expected_total,
                stage_label: "Этап 2/3: Прямая потоковая загрузка...".into(),
            });
        }
        if downloaded != expected_total {
            return Err(CoreError::Network(format!(
                "direct stream truncated ({downloaded}/{expected_total} B)"
            )));
        }
        file.flush()?;
        Ok(())
    }

    async fn probe_range_64b(
        &self,
        client: &reqwest::Client,
        expected_origin: &str,
        download_url: &str,
        timeout: Duration,
    ) -> CoreResult<(u64, Url)> {
        let (resp, resolved_url) = send_with_trusted_redirects(
            client,
            expected_origin,
            download_url,
            timeout,
            &[
                ("Range", "bytes=0-63"),
                ("Accept-Encoding", "identity"),
                ("Connection", "close"),
            ],
        )
        .await?;

        if resp.status().as_u16() != 206 {
            return Err(CoreError::HttpStatus {
                status: resp.status().as_u16(),
                body: format!(
                    "expected HTTP 206 for Range probe, got {}",
                    resp.status().as_u16()
                ),
            });
        }
        let cr = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let total = parse_content_range_total(cr).unwrap_or(0);
        if total == 0 || total > MAX_INSTALLER_BYTES {
            return Err(CoreError::Protocol(format!(
                "invalid installer total size in Content-Range: {cr}"
            )));
        }
        let _ = resp.bytes().await?;
        Ok((total, resolved_url))
    }

    async fn probe_media_chunk_total(
        &self,
        client_pooled: &reqwest::Client,
        client_ephemeral: &reqwest::Client,
        origin: &str,
        installer_path: &str,
    ) -> CoreResult<u64> {
        let pooled_url = format!(
            "{origin}/api/media/chunk?path={}&offset=0&len=64",
            urlencoding_path(installer_path)
        );
        let resp = match send_with_trusted_redirects(
            client_pooled,
            origin,
            &pooled_url,
            Duration::from_secs(5),
            &[],
        )
        .await
        {
            Ok((r, _)) => r,
            Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
            Err(_) => {
                let close_url = format!("{pooled_url}&close=1");
                let (r, _) = send_with_trusted_redirects(
                    client_ephemeral,
                    origin,
                    &close_url,
                    Duration::from_secs(6),
                    &[("Connection", "close")],
                )
                .await?;
                r
            }
        };
        if !resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        let total: u64 = resp
            .headers()
            .get(HEADER_TOTAL_SIZE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if total == 0 || total > MAX_INSTALLER_BYTES {
            return Err(CoreError::Protocol(format!(
                "invalid installer total size: {total}"
            )));
        }
        let _ = resp.bytes().await;
        Ok(total)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_resumable_chunks(
        &self,
        client: &reqwest::Client,
        ephemeral_fallback_client: Option<&reqwest::Client>,
        expected_origin: &str,
        artifact: &UpdateArtifactInfo,
        installer_path: &str,
        canonical_download_url: &str,
        resolved_download_url: Option<&str>,
        part_path: &Path,
        meta_path: &Path,
        total_bytes: u64,
        step_len: usize,
        use_media_chunk_api: bool,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<()> {
        let total_chunks = (total_bytes as usize).div_ceil(step_len);
        let (mut done_set, converted_step_len) = load_valid_resume_chunks(
            part_path,
            meta_path,
            total_bytes,
            step_len,
            artifact.sha256.as_deref(),
            artifact.sha512.as_deref(),
        );

        let file = if !done_set.is_empty() && part_path.exists() {
            if converted_step_len {
                let mut snapshot: Vec<usize> = done_set.iter().copied().collect();
                snapshot.sort_unstable();
                save_resume_meta(
                    meta_path,
                    &ResumeMeta {
                        installer_path: artifact.installer_path.clone(),
                        total_bytes,
                        step_len,
                        sha256: artifact.sha256.clone(),
                        sha512: artifact.sha512.clone(),
                        done: snapshot,
                    },
                );
            }
            OpenOptions::new().read(true).write(true).open(part_path)?
        } else {
            done_set.clear();
            let _ = fs::remove_file(meta_path);
            let f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(part_path)?;
            f.set_len(total_bytes)?;
            f
        };

        let file = Arc::new(file);
        let done = Arc::new(Mutex::new(done_set.clone()));
        let meta_save_state = Arc::new(Mutex::new(Instant::now()));
        let cancel = Arc::new(AtomicBool::new(false));
        let force_ephemeral = Arc::new(AtomicBool::new(false));
        let workers = if step_len <= MEDIA_CHUNK_SIZE_ANTI_TSPU {
            SMALL_CHUNK_WORKERS
        } else {
            DIRECT_CHUNK_WORKERS
        };
        let sem = Arc::new(Semaphore::new(workers));
        let stage_label = if step_len <= MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU {
            "Этап 2/3: Anti-TSPU загрузка 7.2 КБ чанками (16 потоков)..."
        } else if step_len <= MEDIA_CHUNK_SIZE_ANTI_TSPU {
            "Этап 2/3: Anti-TSPU загрузка 9.8 КБ чанками (16 потоков)..."
        } else {
            "Этап 2/3: Быстрая загрузка 512 КБ чанками..."
        };

        let pending_indices: Vec<usize> = (0..total_chunks)
            .filter(|idx| !done_set.contains(idx))
            .collect();
        let mut next_pos = 0usize;
        let mut join_set: tokio::task::JoinSet<CoreResult<()>> = tokio::task::JoinSet::new();
        let active_resolved_url = Arc::new(parking_lot::RwLock::new(
            resolved_download_url
                .unwrap_or(canonical_download_url)
                .to_string(),
        ));
        let encoded_installer_path = use_media_chunk_api.then(|| urlencoding_path(installer_path));

        let persist_resume_snapshot = |done_ref: &Mutex<HashSet<usize>>| {
            let snapshot: Vec<usize> = {
                let d = done_ref.lock();
                if d.is_empty() {
                    return;
                }
                let mut v: Vec<usize> = d.iter().copied().collect();
                v.sort_unstable();
                v
            };
            save_resume_meta(
                meta_path,
                &ResumeMeta {
                    installer_path: artifact.installer_path.clone(),
                    total_bytes,
                    step_len,
                    sha256: artifact.sha256.clone(),
                    sha512: artifact.sha512.clone(),
                    done: snapshot,
                },
            );
        };

        let spawn_chunk = |join_set: &mut tokio::task::JoinSet<CoreResult<()>>, idx: usize| {
            let sem_c = sem.clone();
            let cancel_c = cancel.clone();
            let force_ephemeral_c = force_ephemeral.clone();
            let offset = (idx as u64) * (step_len as u64);
            let expected_len = ((total_bytes - offset) as usize).min(step_len);
            let pooled_client = client.clone();
            let fallback_client = ephemeral_fallback_client.cloned();
            let expected_origin = expected_origin.to_string();
            let canonical_url = canonical_download_url.to_string();
            let resolved_url_lock = active_resolved_url.clone();
            let media_chunk_base_url = encoded_installer_path.as_ref().map(|enc_path| {
                format!("{expected_origin}/api/media/chunk?path={enc_path}&offset={offset}&len={expected_len}")
            });
            let file_ref = file.clone();
            let done_ref = done.clone();
            let meta_state_ref = meta_save_state.clone();
            let meta_path_buf = meta_path.to_path_buf();
            let installer_path_owned = artifact.installer_path.clone();
            let sha256_c = artifact.sha256.clone();
            let sha512_c = artifact.sha512.clone();
            let cb = progress_cb.clone();
            let stage_str = stage_label.to_string();

            join_set.spawn(async move {
                let _permit = sem_c
                    .acquire_owned()
                    .await
                    .map_err(|e| CoreError::Network(e.to_string()))?;
                if cancel_c.load(AtomicOrdering::Acquire) {
                    return Err(CoreError::Network("update download cancelled".into()));
                }
                let mut last_err = String::new();
                for attempt in 0..CHUNK_MAX_ATTEMPTS {
                    if cancel_c.load(AtomicOrdering::Acquire) {
                        return Err(CoreError::Network("update download cancelled".into()));
                    }
                    let use_ephemeral_now = fallback_client.is_some()
                        && force_ephemeral_c.load(AtomicOrdering::Acquire);
                    let mut used_req_url: Option<String> = None;
                    let send_res = if let Some(ref base_url) = media_chunk_base_url {
                        if use_ephemeral_now && let Some(ref eph_client) = fallback_client {
                            let close_url = format!("{base_url}&close=1");
                            send_with_trusted_redirects(
                                eph_client,
                                &expected_origin,
                                &close_url,
                                Duration::from_secs(10),
                                &[("Connection", "close")],
                            )
                            .await
                        } else {
                            send_with_trusted_redirects(
                                &pooled_client,
                                &expected_origin,
                                base_url,
                                Duration::from_secs(8),
                                &[],
                            )
                            .await
                        }
                    } else {
                        let range_hdr =
                            format!("bytes={offset}-{}", offset + (expected_len as u64) - 1);
                        let req_url = resolved_url_lock.read().clone();
                        used_req_url = Some(req_url.clone());
                        let res = if step_len <= MEDIA_CHUNK_SIZE_ANTI_TSPU {
                            send_with_trusted_redirects(
                                &pooled_client,
                                &expected_origin,
                                &req_url,
                                Duration::from_secs(10),
                                &[
                                    ("Range", &range_hdr),
                                    ("Accept-Encoding", "identity"),
                                    ("Connection", "close"),
                                ],
                            )
                            .await
                        } else {
                            send_with_trusted_redirects(
                                &pooled_client,
                                &expected_origin,
                                &req_url,
                                Duration::from_secs(25),
                                &[("Range", &range_hdr), ("Accept-Encoding", "identity")],
                            )
                            .await
                        };
                        match res {
                            Ok((resp, final_url)) => {
                                if final_url.as_str() != req_url {
                                    let mut guard = resolved_url_lock.write();
                                    if *guard == req_url || guard.as_str() == canonical_url {
                                        *guard = final_url.to_string();
                                    }
                                }
                                Ok((resp, final_url))
                            }
                            Err(e) => Err(e),
                        }
                    };

                    match send_res {
                        Ok((resp, _)) => {
                            let status = resp.status();
                            // In Range mode require strictly HTTP 206 Partial Content so a proxy/server
                            // ignoring Range never streams the entire 100 MB installer into RAM!
                            let status_ok = if use_media_chunk_api {
                                status.is_success()
                            } else {
                                status == reqwest::StatusCode::PARTIAL_CONTENT
                            };
                            if !status_ok {
                                let code = status.as_u16();
                                if !use_media_chunk_api
                                    && matches!(code, 403 | 410)
                                    && used_req_url
                                        .as_deref()
                                        .is_some_and(|u| u != canonical_url.as_str())
                                {
                                    // Refresh expired signed CDN URL back through canonical URL once (CAS against req_url).
                                    if let Some(ref req_url) = used_req_url {
                                        let mut guard = resolved_url_lock.write();
                                        if guard.as_str() == req_url.as_str() {
                                            *guard = canonical_url.clone();
                                        }
                                    }
                                    last_err = format!(
                                        "HTTP {code} on signed CDN chunk {idx}; refreshing URL"
                                    );
                                } else if matches!(code, 401 | 403 | 404 | 410) {
                                    return Err(CoreError::HttpStatus {
                                        status: code,
                                        body: format!("fatal HTTP {code} on chunk {idx}"),
                                    });
                                } else {
                                    last_err = format!("HTTP {code} on chunk {idx}");
                                }
                            } else {
                                match resp.bytes().await {
                                    Ok(bytes) if bytes.len() == expected_len => {
                                        if cancel_c.load(AtomicOrdering::Acquire) {
                                            return Err(CoreError::Network(
                                                "update download cancelled".into(),
                                            ));
                                        }
                                        write_all_at(&file_ref, &bytes, offset)?;
                                        let (done_count, hit_chunk_interval) = {
                                            let mut d = done_ref.lock();
                                            d.insert(idx);
                                            (
                                                d.len(),
                                                d.len().is_multiple_of(
                                                    RESUME_META_SAVE_CHUNK_INTERVAL,
                                                ) || d.len() == total_chunks,
                                            )
                                        };
                                        if hit_chunk_interval
                                            && !cancel_c.load(AtomicOrdering::Acquire)
                                        {
                                            let mut last_saved = meta_state_ref.lock();
                                            if (done_count == total_chunks
                                                || last_saved.elapsed()
                                                    >= RESUME_META_SAVE_MIN_INTERVAL)
                                                && !cancel_c.load(AtomicOrdering::Acquire)
                                            {
                                                *last_saved = Instant::now();
                                                let snapshot: Vec<usize> = {
                                                    let d = done_ref.lock();
                                                    let mut v: Vec<usize> =
                                                        d.iter().copied().collect();
                                                    v.sort_unstable();
                                                    v
                                                };
                                                save_resume_meta(
                                                    &meta_path_buf,
                                                    &ResumeMeta {
                                                        installer_path: installer_path_owned,
                                                        total_bytes,
                                                        step_len,
                                                        sha256: sha256_c,
                                                        sha512: sha512_c,
                                                        done: snapshot,
                                                    },
                                                );
                                            }
                                        }
                                        let dl_bytes = ((done_count as u64) * (step_len as u64))
                                            .min(total_bytes);
                                        let pct = (((dl_bytes * 98) / total_bytes.max(1)) as u8)
                                            .clamp(1, 98);
                                        cb(UpdateDownloadProgress {
                                            percent: pct,
                                            downloaded_bytes: dl_bytes,
                                            total_bytes,
                                            stage_label: stage_str,
                                        });
                                        return Ok::<(), CoreError>(());
                                    }
                                    Ok(bytes) => {
                                        if !use_ephemeral_now && fallback_client.is_some() {
                                            force_ephemeral_c.store(true, AtomicOrdering::Release);
                                        }
                                        last_err = format!(
                                            "short chunk {idx}: got {} expected {expected_len}",
                                            bytes.len()
                                        );
                                    }
                                    Err(e) => {
                                        if !use_ephemeral_now && fallback_client.is_some() {
                                            force_ephemeral_c.store(true, AtomicOrdering::Release);
                                        }
                                        last_err = e.to_string();
                                    }
                                }
                            }
                        }
                        Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                        Err(e) => {
                            if !use_ephemeral_now && fallback_client.is_some() {
                                force_ephemeral_c.store(true, AtomicOrdering::Release);
                            }
                            last_err = e.to_string();
                        }
                    }
                    if attempt + 1 < CHUNK_MAX_ATTEMPTS && !cancel_c.load(AtomicOrdering::Acquire) {
                        #[cfg(test)]
                        let delay_ms = 25 * u64::from(attempt + 1);
                        #[cfg(not(test))]
                        let delay_ms = 150 * u64::from(attempt + 1) + ((idx as u64 % 7) * 20);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
                Err(CoreError::Network(format!(
                    "chunk {idx} failed after retries: {last_err}"
                )))
            });
        };

        while next_pos < pending_indices.len() && join_set.len() < workers * 2 {
            spawn_chunk(&mut join_set, pending_indices[next_pos]);
            next_pos += 1;
        }

        while let Some(joined) = join_set.join_next().await {
            let res = match joined {
                Ok(r) => r,
                Err(e) => Err(CoreError::Network(format!(
                    "updater worker join error: {e}"
                ))),
            };
            if let Err(err) = res {
                cancel.store(true, AtomicOrdering::Release);
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                persist_resume_snapshot(&done);
                return Err(err);
            }
            if next_pos < pending_indices.len() {
                spawn_chunk(&mut join_set, pending_indices[next_pos]);
                next_pos += 1;
            }
        }
        persist_resume_snapshot(&done);
        file.sync_data()?;
        Ok(())
    }
}

enum DirectProbeOutcome {
    RangeSupported { total: u64, resolved_url: Url },
    FullStreamSupported { total: u64, resolved_url: Url },
    Unsupported,
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let written = file.seek_write(buf, offset)?;
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write chunk bytes at offset",
                ));
            }
            buf = &buf[written..];
            offset += written as u64;
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        while !buf.is_empty() {
            let written = file.write_at(buf, offset)?;
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write chunk bytes at offset",
                ));
            }
            buf = &buf[written..];
            offset += written as u64;
        }
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        use std::io::{Seek, SeekFrom};
        let mut clone = file.try_clone()?;
        clone.seek(SeekFrom::Start(offset))?;
        clone.write_all(buf)
    }
}

struct RedirectFailure {
    err: CoreError,
    connect_failed: bool,
}

async fn send_with_trusted_redirects(
    client: &reqwest::Client,
    expected_origin: &str,
    initial_url: &str,
    timeout: Duration,
    extra_headers: &[(&str, &str)],
) -> CoreResult<(reqwest::Response, Url)> {
    send_with_trusted_redirects_detail(client, expected_origin, initial_url, timeout, extra_headers)
        .await
        .map_err(|failure| failure.err)
}

async fn send_with_trusted_redirects_detail(
    client: &reqwest::Client,
    expected_origin: &str,
    initial_url: &str,
    timeout: Duration,
    extra_headers: &[(&str, &str)],
) -> Result<(reqwest::Response, Url), RedirectFailure> {
    let mut cur_url = Url::parse(initial_url).map_err(|err| RedirectFailure {
        err: err.into(),
        connect_failed: false,
    })?;
    ensure_trusted_update_response_url(expected_origin, &cur_url).map_err(|err| {
        RedirectFailure {
            err,
            connect_failed: false,
        }
    })?;
    let deadline = Instant::now() + timeout;

    for _hop in 0..=MAX_UPDATE_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RedirectFailure {
                err: CoreError::Network(format!("update request timed out for {cur_url}")),
                connect_failed: false,
            });
        }
        let mut req = client.get(cur_url.clone()).timeout(remaining);
        for &(k, v) in extra_headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|err| {
            let connect_failed = err.is_connect();
            RedirectFailure {
                err: err.into(),
                connect_failed,
            }
        })?;
        ensure_trusted_update_response_url(expected_origin, resp.url()).map_err(|err| {
            RedirectFailure {
                err,
                connect_failed: false,
            }
        })?;
        if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let Some(loc_hdr) = resp.headers().get(reqwest::header::LOCATION) else {
                return Err(RedirectFailure {
                    err: CoreError::Protocol(format!(
                        "redirect {} missing Location header from {}",
                        resp.status().as_u16(),
                        cur_url
                    )),
                    connect_failed: false,
                });
            };
            let loc_str = loc_hdr.to_str().map_err(|_| RedirectFailure {
                err: CoreError::UntrustedHost("invalid non-UTF-8 redirect Location header".into()),
                connect_failed: false,
            })?;
            let next_url = cur_url.join(loc_str).map_err(|err| RedirectFailure {
                err: err.into(),
                connect_failed: false,
            })?;
            ensure_trusted_update_response_url(expected_origin, &next_url).map_err(|err| {
                RedirectFailure {
                    err,
                    connect_failed: false,
                }
            })?;
            cur_url = next_url;
            continue;
        }
        return Ok((resp, cur_url));
    }

    Err(RedirectFailure {
        err: CoreError::Network("too many update redirects".into()),
        connect_failed: false,
    })
}

/// Stage 3 cryptographic verifier: checks PE `MZ` header (if required) and exact SHA-256 / SHA-512 match.
pub fn verify_downloaded_artifact(
    path: &Path,
    expected_sha256: Option<&str>,
    expected_sha512: Option<&str>,
    require_pe_header: bool,
) -> CoreResult<(String, u64)> {
    if expected_sha256.is_none() && expected_sha512.is_none() {
        return Err(CoreError::Crypto(
            "cannot verify update without SHA-256 or SHA-512 reference hash".into(),
        ));
    }

    let mut file = File::open(path)?;
    let mut sha256 = Sha256::new();
    let mut sha512 = expected_sha512.map(|_| Sha512::new());
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let mut header = [0u8; 2];
    let mut header_len = 0usize;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if header_len < 2 {
            let take = (2 - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        sha256.update(&buf[..n]);
        if let Some(ref mut h512) = sha512 {
            h512.update(&buf[..n]);
        }
        total += n as u64;
    }

    if total == 0 {
        return Err(CoreError::Crypto("downloaded update file is empty".into()));
    }
    if require_pe_header && (header_len < 2 || header != *b"MZ") {
        return Err(CoreError::Crypto(
            "downloaded Windows installer failed PE 'MZ' header check".into(),
        ));
    }

    let actual_sha256 = encode_hex_lower(&sha256.finalize());
    if let Some(exp256) = expected_sha256 {
        let clean_exp = exp256.trim().to_ascii_lowercase();
        if actual_sha256 != clean_exp {
            return Err(CoreError::Crypto(format!(
                "SHA-256 mismatch: expected {clean_exp}, got {actual_sha256}"
            )));
        }
    }
    if let (Some(exp512), Some(h512)) = (expected_sha512, sha512) {
        let actual_b64 = BASE64.encode(h512.finalize());
        if actual_b64 != exp512.trim() {
            return Err(CoreError::Crypto(format!(
                "SHA-512 mismatch: expected {}, got {actual_b64}",
                exp512.trim()
            )));
        }
    }

    Ok((actual_sha256, total))
}

fn ensure_trusted_update_response_url(expected_origin: &str, response_url: &Url) -> CoreResult<()> {
    validate_trusted_static_update_origin(response_url.as_str())?;
    #[cfg(test)]
    if let Ok(expected) = Url::parse(expected_origin)
        && expected.host_str().is_some_and(is_loopback_host)
        && (response_url.scheme() != expected.scheme()
            || response_url.host_str() != expected.host_str()
            || response_url.port_or_known_default() != expected.port_or_known_default())
    {
        return Err(CoreError::UntrustedHost(format!(
            "refusing cross-origin update redirect from {expected_origin} to {response_url}"
        )));
    }
    #[cfg(not(test))]
    let _ = expected_origin;
    Ok(())
}

fn manifest_has_hash(mf: &ParsedUpdateManifest, is_portable: bool) -> bool {
    if is_portable {
        mf.portable_sha256.is_some() || mf.portable_sha512.is_some()
    } else {
        mf.setup_sha256.is_some() || mf.setup_sha512.is_some()
    }
}

fn resolve_installer_path(version: &str, file_hint: Option<&str>, is_portable: bool) -> String {
    if is_portable {
        return format!("/uploads/win/AstraNexus-Portable-{version}.exe");
    }
    if let Some(name) = file_hint {
        let candidate = format!("/uploads/win/{}", name.trim_start_matches('/'));
        if is_allowed_windows_installer_path(&candidate, false) {
            return candidate;
        }
    }
    format!("/uploads/win/AstraNexus-Setup-{version}.exe")
}

fn resolve_github_installer_path(
    version: &str,
    file_hint: Option<&str>,
    is_portable: bool,
) -> String {
    if let Some(name) = file_hint {
        let file = name.trim().trim_start_matches('/');
        let candidate = format!("/{file}");
        if is_allowed_windows_installer_path(&candidate, is_portable) {
            return candidate;
        }
    }
    if is_portable {
        format!("/AstraNexus-Portable-{version}.exe")
    } else {
        format!("/AstraNexus-Setup-{version}.exe")
    }
}

fn resolve_mirror_installer_path(installer_path: &str, is_portable: bool) -> CoreResult<String> {
    if installer_path.starts_with("/uploads/")
        && is_allowed_windows_installer_path(installer_path, is_portable)
    {
        return Ok(installer_path.to_string());
    }
    let file_name = installer_path.rsplit('/').next().unwrap_or("");
    let candidate = format!("/uploads/win/{file_name}");
    if !is_allowed_windows_installer_path(&candidate, is_portable) {
        return Err(CoreError::UntrustedHost(format!(
            "refusing disallowed mirror fallback path: {candidate}"
        )));
    }
    Ok(candidate)
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

fn load_valid_resume_chunks(
    part_path: &Path,
    meta_path: &Path,
    total_bytes: u64,
    step_len: usize,
    expected_sha256: Option<&str>,
    expected_sha512: Option<&str>,
) -> (HashSet<usize>, bool) {
    if total_bytes == 0 || step_len == 0 {
        return (HashSet::new(), false);
    }
    let Ok(part_meta) = fs::metadata(part_path) else {
        return (HashSet::new(), false);
    };
    if part_meta.len() != total_bytes {
        return (HashSet::new(), false);
    }
    let Ok(raw) = fs::read_to_string(meta_path) else {
        return (HashSet::new(), false);
    };
    let Ok(meta) = serde_json::from_str::<ResumeMeta>(&raw) else {
        return (HashSet::new(), false);
    };
    if meta.total_bytes != total_bytes
        || meta.step_len == 0
        || meta.sha256.as_deref() != expected_sha256
        || meta.sha512.as_deref() != expected_sha512
    {
        return (HashSet::new(), false);
    }
    let max_chunks = (total_bytes as usize).div_ceil(step_len);
    if meta.step_len == step_len {
        let valid = meta
            .done
            .into_iter()
            .filter(|&idx| idx < max_chunks)
            .collect();
        return (valid, false);
    }

    // Convert completed byte ranges across different `step_len` tiers (e.g. 512 KiB -> 9.8 KB -> 7.2 KB)
    // without zeroing `.resume.part`!
    let old_step = meta.step_len as u64;
    let old_max_chunks = total_bytes.div_ceil(old_step) as usize;
    let mut intervals: Vec<(u64, u64)> = meta
        .done
        .into_iter()
        .filter(|&idx| idx < old_max_chunks)
        .map(|idx| {
            let start = (idx as u64).saturating_mul(old_step);
            let end = start.saturating_add(old_step).min(total_bytes);
            (start, end)
        })
        .filter(|(s, e)| s < e)
        .collect();
    if intervals.is_empty() {
        return (HashSet::new(), false);
    }
    intervals.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }

    let new_step = step_len as u64;
    let mut converted = HashSet::new();
    let mut seg_idx = 0usize;
    for new_idx in 0..max_chunks {
        let start = (new_idx as u64).saturating_mul(new_step);
        let end = start.saturating_add(new_step).min(total_bytes);
        while seg_idx < merged.len() && merged[seg_idx].1 < end {
            seg_idx += 1;
        }
        if seg_idx < merged.len() && merged[seg_idx].0 <= start && end <= merged[seg_idx].1 {
            converted.insert(new_idx);
        }
    }
    let did_convert = !converted.is_empty();
    (converted, did_convert)
}

fn save_resume_meta(path: &Path, meta: &ResumeMeta) {
    if let Ok(json) = serde_json::to_string(meta) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn urlencoding_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GITHUB_RELEASES_OWNER, GITHUB_RELEASES_REPO};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn rejects_trycloudflare_and_untrusted_paths() {
        assert!(validate_trusted_static_update_origin("https://arlekin.com.ru:8443").is_ok());
        assert!(
            validate_trusted_static_update_origin("https://pampuganaramon.twilightparadox.com")
                .is_ok()
        );
        assert!(
            validate_trusted_static_update_origin(
                "https://species-council-scholar-slip.trycloudflare.com"
            )
            .is_err()
        );
        assert!(validate_trusted_static_update_origin("http://arlekin.com.ru").is_err());
        assert!(validate_trusted_static_update_origin_production("http://127.0.0.1:8080").is_err());
        assert!(
            validate_trusted_static_update_origin_production("https://127.0.0.1:8443").is_err()
        );
        assert!(validate_trusted_static_update_origin_production("http://localhost:3000").is_err());
        assert!(
            validate_trusted_static_update_origin_production("https://arlekin.com.ru:8443").is_ok()
        );

        assert!(is_allowed_windows_installer_path(
            "/uploads/win/AstraNexus-Setup-1.5.0.exe",
            false
        ));
        assert!(is_allowed_windows_installer_path(
            "/uploads/win/AstraNexus-Portable-1.5.0.exe",
            true
        ));
        assert!(!is_allowed_windows_installer_path(
            "/uploads/win/../evil.exe",
            false
        ));
        assert!(!is_allowed_windows_installer_path(
            "/uploads/win/malware.exe",
            false
        ));

        assert_eq!(compare_semver("1.4.20", "1.4.19"), Ordering::Greater);
        assert_eq!(compare_semver("1.4.19", "1.4.19"), Ordering::Equal);
        assert_eq!(compare_semver("1.4.9", "1.4.19"), Ordering::Less);
    }

    #[test]
    fn parses_json_and_latest_yml_manifests() {
        let sha256 = "a".repeat(64);
        let json_raw = format!(
            r#"{{"windows":{{"version":"1.5.0","sha256":"{sha256}","portableSha256":"{sha256}","size":42000}}}}"#
        );
        let mf = parse_version_json_manifest(&json_raw).expect("json manifest");
        assert_eq!(mf.version, "1.5.0");
        assert_eq!(mf.setup_sha256.as_deref(), Some(sha256.as_str()));
        assert_eq!(mf.portable_sha256.as_deref(), Some(sha256.as_str()));

        let yml = format!(
            "version: 1.5.1\npath: AstraNexus-Setup-1.5.1.exe\nsha512: {}\nportableSha256: {sha256}\nsize: 12345\n",
            "B".repeat(64)
        );
        let yml_mf = parse_latest_yml_manifest(&yml).expect("yml manifest");
        assert_eq!(yml_mf.version, "1.5.1");
        assert_eq!(
            yml_mf.file_name.as_deref(),
            Some("AstraNexus-Setup-1.5.1.exe")
        );
        assert_eq!(yml_mf.portable_sha256.as_deref(), Some(sha256.as_str()));
    }

    #[tokio::test]
    async fn three_stage_anti_tspu_updater_stepdown_and_sha256_verification() {
        // Synthetic PE payload (> 32 KB so it requires multiple 9.8 KB chunks!)
        let mut payload = vec![0x5Au8; 36_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let payload_arc = Arc::new(payload);
        let sha_for_srv = expected_sha256.clone();

        // Mock server: simulates 16 KB TSPU cap on direct Range download (returns 503),
        // while serving /api/app-versions and /api/media/chunk cleanly!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = payload_arc.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = p_srv.clone();
                let sha = sha_for_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.starts_with("/api/app-versions") {
                        let body = format!(
                            r#"{{"windows":{{"version":"1.5.0","portableSha256":"{sha}","sha256":"{sha}","size":{}}}}}"#,
                            data.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/api/media/chunk") {
                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = 9800usize;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(9800);
                                }
                            }
                        }
                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        // Direct download blocked -> triggers Stage 2 automatic 9.8 KB step-down!
                        let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin], "1.4.19", true).unwrap();

        let check = updater.check_for_update().await.expect("stage 1 check");
        let UpdateCheckOutcome::Available(artifact) = check else {
            panic!("expected Available update");
        };
        assert_eq!(artifact.version, "1.5.0");
        assert_eq!(artifact.sha256.as_deref(), Some(expected_sha256.as_str()));

        let tmp_dir = std::env::temp_dir().join(format!("astra_upd_test_{}", unix_now_ms()));
        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("stage 2+3 download & verify");
        assert!(verified.used_anti_tspu_chunks);
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, payload_arc.len() as u64);
        assert!(verified.path.exists());

        // Tampered SHA-256 MUST fail verification and delete the file!
        let mut tampered = artifact.clone();
        tampered.sha256 = Some("0".repeat(64));
        let err = updater
            .download_and_verify(&tampered, &tmp_dir, true, |_| {})
            .await;
        assert!(err.is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }

    #[test]
    fn parses_v2_manifest_size_bytes_and_never_inherits_android_sha256() {
        let android_sha = "1".repeat(64);
        let win_sha = "2".repeat(64);
        let raw = format!(
            r#"{{
              "versionName": "2.0.1",
              "sha256": "{android_sha}",
              "windows": {{
                "versionName": "1.4.19",
                "setupUrl": "/uploads/win/AstraNexus-Setup-1.4.19.exe",
                "sizeBytes": 99414933,
                "changelog": "Windows 1.4.19"
              }}
            }}"#
        );
        let mf = parse_version_json_manifest(&raw).expect("manifest");
        assert_eq!(mf.version, "1.4.19");
        assert_eq!(mf.size, Some(99_414_933));
        assert_eq!(mf.notes.as_deref(), Some("Windows 1.4.19"));
        assert_eq!(mf.file_name.as_deref(), Some("AstraNexus-Setup-1.4.19.exe"));
        // MUST NOT fall back to root Android sha256!
        assert_eq!(mf.setup_sha256, None);

        let raw_with_win_sha = raw.replace(
            r#""sizeBytes": 99414933,"#,
            &format!(r#""sha256": "{win_sha}", "sizeBytes": 99414933,"#),
        );
        let mf2 = parse_version_json_manifest(&raw_with_win_sha).expect("manifest 2");
        assert_eq!(mf2.setup_sha256.as_deref(), Some(win_sha.as_str()));
    }

    #[tokio::test]
    async fn download_and_verify_rejects_mismatched_download_url_without_contacting_it() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let mut payload = vec![0x5Au8; 40_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));

        // Trusted origin listener (not expected to be used because download_url is tampered)
        let trusted_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trusted_addr = trusted_listener.local_addr().unwrap();

        // Rogue server that MUST NEVER receive any HTTP request
        let rogue_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rogue_addr = rogue_listener.local_addr().unwrap();
        let rogue_hits = Arc::new(AtomicUsize::new(0));
        let rogue_hits_srv = rogue_hits.clone();
        let payload_arc = Arc::new(payload);
        let rogue_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = rogue_listener.accept().await else {
                    break;
                };
                rogue_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                let data = payload_arc.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len() - 1,
                        data.len(),
                        data.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                });
            }
        });

        let trusted_origin = format!("http://{trusted_addr}");
        let http = AstraHttpClient::new(&trusted_origin).unwrap();
        let updater = AntiTspuUpdater::with_custom_origins(
            http,
            vec![trusted_origin.clone()],
            "1.4.19",
            true,
        )
        .unwrap();

        let tampered_artifact = UpdateArtifactInfo {
            version: "1.5.0".into(),
            origin: trusted_origin,
            installer_path: "/uploads/win/AstraNexus-Portable-1.5.0.exe".into(),
            download_url: format!("http://{rogue_addr}/uploads/win/AstraNexus-Portable-1.5.0.exe"),
            sha256: Some(expected_sha256),
            sha512: None,
            expected_size: Some(40_000),
            is_portable: true,
            notes: None,
            source: UpdateSourceKind::StaticMirror,
            fallback_origins: Vec::new(),
            signature_verified: false,
        };

        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_upd_tampered_url_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let res = updater
            .download_and_verify(&tampered_artifact, &tmp_dir, true, |_| {})
            .await;

        assert!(
            matches!(res, Err(CoreError::UntrustedHost(_))),
            "expected CoreError::UntrustedHost for mismatched download_url, got: {res:?}"
        );
        assert_eq!(
            rogue_hits.load(AtomicOrdering::SeqCst),
            0,
            "rogue download_url must never be contacted"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
        rogue_srv.abort();
        drop(trusted_listener);
    }

    #[tokio::test]
    async fn check_for_update_rejects_redirect_to_untrusted_origin() {
        let fake_sha = "a".repeat(64);
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let fake_sha_srv = fake_sha.clone();
        let target_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = target_listener.accept().await else {
                    break;
                };
                let sha = fake_sha_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = format!(
                        r#"{{"windows":{{"version":"9.9.9","portableSha256":"{sha}","size":42000}}}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = redirect_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/api/app-versions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://{redirect_addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin], "1.4.19", true).unwrap();

        let res = updater.check_for_update().await;
        assert!(
            res.is_err(),
            "check_for_update must reject manifest delivered via untrusted cross-origin redirect, got: {res:?}"
        );

        assert!(
            ensure_trusted_update_response_url(
                "https://arlekin.com.ru:8443",
                &Url::parse("https://evil.trycloudflare.com/api/app-versions").unwrap(),
            )
            .is_err()
        );
        assert!(
            ensure_trusted_update_response_url(
                "https://arlekin.com.ru:8443",
                &Url::parse("http://arlekin.com.ru/api/app-versions").unwrap(),
            )
            .is_err()
        );
        assert!(
            ensure_trusted_update_response_url(
                "https://arlekin.com.ru:8443",
                &Url::parse("https://www.arlekin.com.ru/api/app-versions").unwrap(),
            )
            .is_ok()
        );

        redirect_srv.abort();
        target_srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stage2a_abort_drains_inflight_workers_before_stage2b_fallback() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::sync::Notify;

        // 2 direct 512 KB chunks + extra bytes so Stage 2a spawns concurrent chunks
        let mut payload = vec![0x3Cu8; UPDATER_DIRECT_RANGE_CHUNK_BYTES + 40_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let payload_arc = Arc::new(payload);

        let chunk0_in_progress = Arc::new(Notify::new());
        let cb_entered = Arc::new(AtomicBool::new(false));
        let worker_active = Arc::new(AtomicBool::new(false));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = payload_arc.clone();
        let notify_srv = chunk0_in_progress.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = p_srv.clone();
                let notify = notify_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.starts_with("/api/media/chunk") {
                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = MEDIA_CHUNK_SIZE_ANTI_TSPU;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(MEDIA_CHUNK_SIZE_ANTI_TSPU);
                                }
                            }
                        }
                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                        return;
                    }

                    let range_hdr = req_str
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .unwrap_or("");
                    if let Some((_, spec)) = range_hdr.split_once("bytes=")
                        && let Some((s, e)) = spec.trim().split_once('-')
                        && let (Ok(start), Ok(end_inc)) = (s.parse::<usize>(), e.parse::<usize>())
                    {
                        if start == 0 {
                            let end = (end_inc + 1).min(data.len());
                            let slice = &data[start..end];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                end - 1,
                                data.len(),
                                slice.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                            return;
                        }
                        // Wait until chunk 0 is actively executing inside its worker before failing chunk 1
                        let _ = tokio::time::timeout(Duration::from_millis(200), notify.notified())
                            .await;
                    }
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin.clone()], "1.4.19", true)
                .unwrap();

        let installer_path = "/uploads/win/AstraNexus-Portable-1.5.0.exe".to_string();
        let canonical_url = format!("{origin}{installer_path}");
        let artifact = UpdateArtifactInfo {
            version: "1.5.0".into(),
            origin: origin.clone(),
            download_url: canonical_url.clone(),
            installer_path: installer_path.clone(),
            sha256: Some(expected_sha256.clone()),
            sha512: None,
            expected_size: Some(payload_arc.len() as u64),
            is_portable: true,
            notes: None,
            source: UpdateSourceKind::StaticMirror,
            fallback_origins: Vec::new(),
            signature_verified: false,
        };

        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_upd_drain_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let part_path = tmp_dir.join("test.resume.part");
        let meta_path = tmp_dir.join("test.resume.json");

        // 1. Direct Stage 2a failure must drain every spawned worker before returning Err.
        // Relay the wakeup through a non-Tokio OS thread so it enters Tokio's global queue
        // rather than getting trapped in the sleeping worker's non-stealable LIFO slot.
        let (tx_entered, rx_entered) = std::sync::mpsc::channel::<()>();
        let notify_relay = chunk0_in_progress.clone();
        let relay_thread = std::thread::spawn(move || {
            if rx_entered.recv().is_ok() {
                notify_relay.notify_one();
            }
        });
        let entered_cb = cb_entered.clone();
        let active_cb = worker_active.clone();
        let tx_cb = Mutex::new(Some(tx_entered));
        let test_client = updater.http.build_no_redirect_client(true).unwrap();
        let stage2a_res = updater
            .download_resumable_chunks(
                &test_client,
                None,
                &origin,
                &artifact,
                &installer_path,
                &canonical_url,
                None,
                &part_path,
                &meta_path,
                payload_arc.len() as u64,
                UPDATER_DIRECT_RANGE_CHUNK_BYTES,
                false,
                Arc::new(move |_| {
                    entered_cb.store(true, AtomicOrdering::SeqCst);
                    active_cb.store(true, AtomicOrdering::SeqCst);
                    if let Some(tx) = tx_cb.lock().take() {
                        let _ = tx.send(());
                    }
                    std::thread::sleep(Duration::from_millis(120));
                    active_cb.store(false, AtomicOrdering::SeqCst);
                }),
            )
            .await;
        let _ = relay_thread.join();
        assert!(stage2a_res.is_err());
        assert!(
            cb_entered.load(AtomicOrdering::SeqCst),
            "chunk 0 worker must have entered progress callback before chunk 1 failed: {stage2a_res:?}"
        );
        assert!(
            !worker_active.load(AtomicOrdering::SeqCst),
            "Stage 2a returned Err while a spawned worker was still active and holding file handles"
        );

        // 2. End-to-end download_and_verify cleanly falls back from failed Stage 2a to Stage 2b 9.8 KB
        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("Stage 2a -> Stage 2b fallback must succeed with valid SHA-256");
        assert!(verified.used_anti_tspu_chunks);
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, payload_arc.len() as u64);

        let _ = fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }

    #[test]
    fn detect_install_mode_honors_markers_uninstallers_registry_and_portable_names() {
        let pf = PathBuf::from(r"C:\Program Files");
        let pf_x86 = PathBuf::from(r"C:\Program Files (x86)");
        let local_prog = PathBuf::from(r"C:\Users\Arlekin\AppData\Local\Programs");
        let setup_roots = vec![pf, pf_x86, local_prog];

        // 1. Default portable fallback
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"D:\Tools\astra-desktop.exe")),
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Portable
        );

        // 2. Program Files / LocalAppData\Programs directory -> Setup
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(
                    r"C:\Program Files\Astra Nexus\astra-desktop.exe"
                )),
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Setup
        );
        // Unrelated directory sharing prefix without backslash must NOT match Program Files
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(
                    r"C:\Program Files Portable\astra-desktop.exe"
                )),
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Portable
        );

        // 3. Running a Portable exe from Downloads while Setup is registered in HKLM/HKCU stays Portable!
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(
                    r"C:\Users\Arlekin\Downloads\AstraNexus-Portable-2.0.1.exe"
                )),
                registry_install_mode: Some("setup".into()),
                registry_install_dirs: vec![PathBuf::from(r"D:\Apps\AstraNexus")],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Portable
        );

        // 4. Matching registry InstallLocation -> Setup (case & slash insensitive, \\?\ stripped)
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"\\?\d:\Apps\AstraNexus\astra-desktop.exe")),
                registry_install_dirs: vec![PathBuf::from(r"D:/Apps/AstraNexus/")],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Setup
        );

        // 5. Uninstaller binary in exe dir -> Setup even outside Program Files
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"D:\CustomInstall\astra-desktop.exe")),
                exe_dir_files: vec!["astra-desktop.exe".into(), "unins000.exe".into()],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Setup
        );
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"D:\CustomInstall\astra-desktop.exe")),
                exe_dir_files: vec!["Uninstall Astra Nexus.exe".into()],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Setup
        );

        // 6. Explicit marker files override directory / uninstaller heuristics
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"C:\Program Files\Astra\astra-desktop.exe")),
                exe_dir_files: vec![".astra-portable".into(), "unins000.exe".into()],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Portable
        );
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                exe_path: Some(PathBuf::from(r"D:\Downloads\AstraNexus-Portable-2.0.exe")),
                exe_dir_files: vec![".astra-setup".into()],
                setup_root_dirs: setup_roots.clone(),
                ..Default::default()
            }),
            InstallMode::Setup
        );

        // 7. Environment override takes highest precedence
        assert_eq!(
            detect_install_mode_from_signals(&InstallModeSignals {
                env_override: Some("setup".into()),
                exe_path: Some(PathBuf::from(r"D:\Downloads\AstraNexus-Portable-2.0.exe")),
                exe_dir_files: vec![".astra-portable".into()],
                setup_root_dirs: setup_roots,
                ..Default::default()
            }),
            InstallMode::Setup
        );
    }

    #[test]
    fn github_release_origin_and_redirect_validation() {
        assert!(
            validate_trusted_static_update_origin_production(
                "https://github.com/stsoul4-ops/AstraNexusRust/releases/latest/download"
            )
            .is_ok()
        );
        assert!(
            validate_trusted_static_update_origin_production(
                "https://github.com/stsoul4-ops/AstraNexusRust/releases/download/v2.0.2/AstraNexus-Portable-2.0.2.exe"
            )
            .is_ok()
        );
        assert!(
            validate_trusted_static_update_origin_production(
                "https://objects.githubusercontent.com/github-production-release-asset/12345"
            )
            .is_ok()
        );
        assert!(
            validate_trusted_static_update_origin_production(
                "https://release-assets.githubusercontent.com/github-production-release-asset/12345"
            )
            .is_ok()
        );
        // Arbitrary third-party repos and non-HTTPS schemes must be rejected.
        assert!(
            validate_trusted_static_update_origin_production(
                "https://github.com/attacker/AstraNexusRust/releases/latest/download"
            )
            .is_err()
        );
        assert!(
            validate_trusted_static_update_origin_production(
                "http://objects.githubusercontent.com/foo"
            )
            .is_err()
        );
        assert!(
            validate_trusted_static_update_origin_production(
                "https://species-council-scholar-slip.trycloudflare.com"
            )
            .is_err()
        );

        assert!(is_allowed_windows_installer_path(
            "/AstraNexus-Portable-2.0.2.exe",
            true
        ));
        assert!(is_allowed_windows_installer_path(
            "/AstraNexus-Setup-2.0.2.exe",
            false
        ));
        assert!(!is_allowed_windows_installer_path(
            "/AstraNexus-Portable-2.0.2.exe",
            false
        ));
        assert!(!is_allowed_windows_installer_path("/../evil.exe", true));
    }

    #[tokio::test]
    async fn github_releases_update_succeeds_and_blocks_downgrade() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let mut payload = vec![0x4Au8; 40_960];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let expected_sha512 = BASE64.encode(Sha512::digest(&payload));
        let payload_arc = Arc::new(payload);

        let gh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = gh_listener.local_addr().unwrap();
        let sha256_gh = expected_sha256.clone();
        let sha512_gh = expected_sha512.clone();
        let data_gh = payload_arc.clone();
        let gh_hits = Arc::new(AtomicUsize::new(0));
        let gh_hits_srv = gh_hits.clone();
        let gh_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = gh_listener.accept().await else {
                    break;
                };
                gh_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                let s256 = sha256_gh.clone();
                let s512 = sha512_gh.clone();
                let data = data_gh.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.ends_with("/latest.yml") {
                        let yml = format!(
                            "version: 2.0.2\nfiles:\n  - url: AstraNexus-Portable-2.0.2.exe\n    sha512: {s512}\n    size: {}\npath: AstraNexus-Portable-2.0.2.exe\nsha512: {s512}\nsha256: {s256}\nportableSha256: {s256}\n",
                            data.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{yml}",
                            yml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if target.ends_with("/AstraNexus-Portable-2.0.2.exe")
                        && !target.starts_with("/cdn/")
                    {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{gh_addr}/cdn/AstraNexus-Portable-2.0.2.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/cdn/AstraNexus-Portable-2.0.2.exe") {
                        let range_hdr = req_str
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                            .unwrap_or("");
                        if let Some((_, spec)) = range_hdr.split_once("bytes=")
                            && let Some((s, e)) = spec.trim().split_once('-')
                            && let (Ok(start), Ok(end_inc)) =
                                (s.parse::<usize>(), e.parse::<usize>())
                        {
                            let end = (end_inc + 1).min(data.len());
                            let slice = &data[start..end];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                end - 1,
                                data.len(),
                                slice.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                            return;
                        }
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        let mirror_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mirror_addr = mirror_listener.local_addr().unwrap();
        let sha256_m = expected_sha256.clone();
        let sha512_m = expected_sha512.clone();
        let data_m = payload_arc.clone();
        let mirror_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mirror_listener.accept().await else {
                    break;
                };
                let s256 = sha256_m.clone();
                let s512 = sha512_m.clone();
                let data = data_m.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    if target.starts_with("/api/app-versions") {
                        let body = format!(
                            r#"{{"windows":{{"version":"2.0.2","portableSha256":"{s256}","portableSha512":"{s512}","size":{}}}}}"#,
                            data.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if target.starts_with("/api/media/chunk") {
                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = MEDIA_CHUNK_SIZE_ANTI_TSPU;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(MEDIA_CHUNK_SIZE_ANTI_TSPU);
                                }
                            }
                        }
                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        let gh_base = format!(
            "http://{gh_addr}/{GITHUB_RELEASES_OWNER}/{GITHUB_RELEASES_REPO}/releases/latest/download"
        );
        let mirror_origin = format!("http://{mirror_addr}");
        let http = AstraHttpClient::new(&mirror_origin).unwrap();

        // When a static mirror is healthy, GitHub MUST NOT be contacted at all.
        let mirror_first_updater = AntiTspuUpdater::with_github_and_mirrors(
            http.clone(),
            Some(gh_base.clone()),
            vec![mirror_origin.clone()],
            "2.0.1",
            true,
        )
        .unwrap();
        let UpdateCheckOutcome::Available(mirror_art) = mirror_first_updater
            .check_for_update()
            .await
            .expect("mirror-first check")
        else {
            panic!("expected Available update from StaticMirror");
        };
        assert_eq!(mirror_art.source, UpdateSourceKind::StaticMirror);
        assert_eq!(
            gh_hits.load(AtomicOrdering::SeqCst),
            0,
            "GitHub must not be queried when primary static mirror succeeds"
        );

        let tmp_dir =
            std::env::temp_dir().join(format!("astra_gh_upd_ok_{}", uuid::Uuid::new_v4().simple()));
        let verified_mirror = mirror_first_updater
            .download_and_verify(&mirror_art, &tmp_dir, true, |_| {})
            .await
            .expect("mirror download & verify");
        assert_eq!(verified_mirror.source, UpdateSourceKind::StaticMirror);
        assert_eq!(gh_hits.load(AtomicOrdering::SeqCst), 0);
        let _ = fs::remove_dir_all(&tmp_dir);

        // When no static mirrors are configured/healthy, GitHub Releases fallback succeeds + blocks downgrades.
        let updater = AntiTspuUpdater::with_github_and_mirrors(
            http.clone(),
            Some(gh_base.clone()),
            Vec::new(),
            "2.0.1",
            true,
        )
        .unwrap();

        let outcome = updater.check_for_update().await.expect("github check");
        let UpdateCheckOutcome::Available(artifact) = outcome else {
            panic!("expected Available update from GitHub Releases");
        };
        assert_eq!(artifact.source, UpdateSourceKind::GitHubReleases);
        assert_eq!(artifact.version, "2.0.2");
        assert_eq!(artifact.installer_path, "/AstraNexus-Portable-2.0.2.exe");
        assert_eq!(artifact.sha256.as_deref(), Some(expected_sha256.as_str()));
        assert_eq!(artifact.sha512.as_deref(), Some(expected_sha512.as_str()));
        assert!(gh_hits.load(AtomicOrdering::SeqCst) >= 1);

        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("github download & verify");
        assert_eq!(verified.source, UpdateSourceKind::GitHubReleases);
        assert!(!verified.used_anti_tspu_chunks);
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, payload_arc.len() as u64);

        // Downgrade protection: equal and newer local versions stay UpToDate and refuse download.
        let same_ver_updater = AntiTspuUpdater::with_github_and_mirrors(
            http.clone(),
            Some(gh_base.clone()),
            Vec::new(),
            "2.0.2",
            true,
        )
        .unwrap();
        assert!(matches!(
            same_ver_updater.check_for_update().await.unwrap(),
            UpdateCheckOutcome::UpToDate { .. }
        ));
        assert!(matches!(
            same_ver_updater
                .download_and_verify(&artifact, &tmp_dir, true, |_| {})
                .await,
            Err(CoreError::Protocol(_))
        ));

        let newer_local_updater = AntiTspuUpdater::with_github_and_mirrors(
            http,
            Some(gh_base),
            Vec::new(),
            "2.0.3",
            true,
        )
        .unwrap();
        assert!(matches!(
            newer_local_updater.check_for_update().await.unwrap(),
            UpdateCheckOutcome::UpToDate { .. }
        ));

        let _ = fs::remove_dir_all(&tmp_dir);
        gh_srv.abort();
        mirror_srv.abort();
    }

    #[tokio::test]
    async fn mirror_and_github_bidirectional_fallback_on_404_5xx_timeout_and_binary_failure() {
        use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};

        let mut payload = vec![0x6Cu8; 28_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let expected_sha512 = BASE64.encode(Sha512::digest(&payload));
        let payload_arc = Arc::new(payload);

        // GitHub modes: 0 => healthy (used when mirrors fail), 1 => 503 on binary (triggers mirror fallback),
        // 2 => 503 on latest.yml (verifies mirror check still succeeds without hanging on dead GitHub).
        let gh_mode = Arc::new(AtomicU8::new(0));
        let gh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = gh_listener.local_addr().unwrap();
        let gh_mode_srv = gh_mode.clone();
        let sha256_gh = expected_sha256.clone();
        let sha512_gh = expected_sha512.clone();
        let data_gh = payload_arc.clone();
        let gh_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = gh_listener.accept().await else {
                    break;
                };
                let mode = gh_mode_srv.load(AtomicOrdering::SeqCst);
                let s256 = sha256_gh.clone();
                let s512 = sha512_gh.clone();
                let data = data_gh.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if mode != 2 && target.ends_with("/latest.yml") {
                        let yml = format!(
                            "version: 2.0.5\npath: AstraNexus-Portable-2.0.5.exe\nsha512: {s512}\nportableSha256: {s256}\nsize: {}\n",
                            data.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{yml}",
                            yml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if mode == 0 && target.ends_with("/AstraNexus-Portable-2.0.5.exe") {
                        let range_hdr = req_str
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                            .unwrap_or("");
                        if let Some((_, spec)) = range_hdr.split_once("bytes=")
                            && let Some((s, e)) = spec.trim().split_once('-')
                            && let (Ok(start), Ok(end_inc)) =
                                (s.parse::<usize>(), e.parse::<usize>())
                        {
                            let end = (end_inc + 1).min(data.len());
                            let slice = &data[start..end];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                end - 1,
                                data.len(),
                                slice.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                            return;
                        }
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        // Mirror modes: 0 => 404, 1 => 503, 2 => healthy manifest + binary chunk,
        // 3 => healthy manifest JSON, 503 binary (triggers GitHub binary fallback!).
        let mirror_mode = Arc::new(AtomicU8::new(0));
        let mirror_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mirror_addr = mirror_listener.local_addr().unwrap();
        let mirror_mode_srv = mirror_mode.clone();
        let sha256_m = expected_sha256.clone();
        let data_m = payload_arc.clone();
        let mirror_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mirror_listener.accept().await else {
                    break;
                };
                let mode = mirror_mode_srv.load(AtomicOrdering::SeqCst);
                let s256 = sha256_m.clone();
                let data = data_m.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if mode == 0 {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else if mode == 1 {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else if target.starts_with("/api/app-versions") {
                        let body = format!(
                            r#"{{"windows":{{"version":"2.0.5","portableSha256":"{s256}","size":{}}}}}"#,
                            data.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if mode == 2 && target.starts_with("/api/media/chunk") {
                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = MEDIA_CHUNK_SIZE_ANTI_TSPU;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(MEDIA_CHUNK_SIZE_ANTI_TSPU);
                                }
                            }
                        }
                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        let gh_base = format!(
            "http://{gh_addr}/{GITHUB_RELEASES_OWNER}/{GITHUB_RELEASES_REPO}/releases/latest/download"
        );
        let mirror_origin = format!("http://{mirror_addr}");
        let http = AstraHttpClient::new(&mirror_origin).unwrap();
        let updater = AntiTspuUpdater::with_github_and_mirrors(
            http,
            Some(gh_base),
            vec![mirror_origin.clone()],
            "2.0.1",
            true,
        )
        .unwrap()
        .with_github_timeout(Duration::from_millis(250));

        // 1. When mirrors return 404 or 503, check falls back to GitHub Releases.
        gh_mode.store(0, AtomicOrdering::SeqCst);
        for (m_mode, label) in [(0u8, "404"), (1u8, "503")] {
            mirror_mode.store(m_mode, AtomicOrdering::SeqCst);
            let outcome = updater
                .check_for_update()
                .await
                .unwrap_or_else(|e| panic!("GitHub fallback on mirror {label} failed: {e}"));
            let UpdateCheckOutcome::Available(art) = outcome else {
                panic!("expected GitHub fallback Available for mirror {label}");
            };
            assert_eq!(art.source, UpdateSourceKind::GitHubReleases);
            assert_eq!(art.version, "2.0.5");
        }

        // 2. When GitHub is completely unavailable (mode 2), mirror check + download still succeed cleanly.
        gh_mode.store(2, AtomicOrdering::SeqCst);
        mirror_mode.store(2, AtomicOrdering::SeqCst);
        let UpdateCheckOutcome::Available(mirror_art) = updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available artifact from StaticMirror when GitHub is down");
        };
        assert_eq!(mirror_art.source, UpdateSourceKind::StaticMirror);

        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_gh_fallback_dl_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let verified_from_mirror = updater
            .download_and_verify(&mirror_art, &tmp_dir, true, |_| {})
            .await
            .expect("mirror binary download must succeed when GitHub is down");
        assert_eq!(verified_from_mirror.source, UpdateSourceKind::StaticMirror);
        assert!(verified_from_mirror.used_anti_tspu_chunks);
        assert_eq!(verified_from_mirror.sha256_hex, expected_sha256);

        // 3. Mirror manifest succeeds, mirror binary returns 503 -> automatic GitHub binary fallback!
        let _ = fs::remove_dir_all(&tmp_dir);
        gh_mode.store(0, AtomicOrdering::SeqCst);
        mirror_mode.store(3, AtomicOrdering::SeqCst);
        let UpdateCheckOutcome::Available(mirror_manifest_art) =
            updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available artifact from StaticMirror in mode 3");
        };
        assert_eq!(mirror_manifest_art.source, UpdateSourceKind::StaticMirror);
        let verified_from_gh = updater
            .download_and_verify(&mirror_manifest_art, &tmp_dir, true, |_| {})
            .await
            .expect("binary fallback from failed mirror to GitHub must succeed");
        assert_eq!(verified_from_gh.source, UpdateSourceKind::GitHubReleases);
        assert_eq!(verified_from_gh.sha256_hex, expected_sha256);

        // 4. GitHub manifest succeeds, GitHub binary returns 503 -> automatic mirror binary fallback!
        let _ = fs::remove_dir_all(&tmp_dir);
        gh_mode.store(1, AtomicOrdering::SeqCst);
        mirror_mode.store(0, AtomicOrdering::SeqCst);
        let UpdateCheckOutcome::Available(gh_artifact) = updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available artifact from GitHub");
        };
        assert_eq!(gh_artifact.source, UpdateSourceKind::GitHubReleases);
        assert_eq!(gh_artifact.fallback_origins, vec![mirror_origin]);
        mirror_mode.store(2, AtomicOrdering::SeqCst);
        let verified_gh_to_mirror = updater
            .download_and_verify(&gh_artifact, &tmp_dir, true, |_| {})
            .await
            .expect("binary fallback from failed GitHub to mirror must succeed");
        assert_eq!(verified_gh_to_mirror.source, UpdateSourceKind::StaticMirror);
        assert!(verified_gh_to_mirror.used_anti_tspu_chunks);
        assert_eq!(verified_gh_to_mirror.sha256_hex, expected_sha256);

        let _ = fs::remove_dir_all(&tmp_dir);
        gh_srv.abort();
        mirror_srv.abort();
    }

    #[tokio::test]
    async fn github_releases_rejects_untrusted_redirect_and_sha256_mismatch() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

        let mut payload = vec![0x7Eu8; 24_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let good_sha256 = encode_hex_lower(&Sha256::digest(&payload));

        let rogue_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rogue_addr = rogue_listener.local_addr().unwrap();
        let rogue_hits = Arc::new(AtomicUsize::new(0));
        let rogue_hits_srv = rogue_hits.clone();
        let rogue_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = rogue_listener.accept().await else {
                    break;
                };
                rogue_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let redirect_manifest = Arc::new(AtomicBool::new(true));
        let redirect_binary = Arc::new(AtomicBool::new(false));
        let corrupt_binary = Arc::new(AtomicBool::new(false));

        let gh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = gh_listener.local_addr().unwrap();
        let r_mf = redirect_manifest.clone();
        let r_bin = redirect_binary.clone();
        let c_bin = corrupt_binary.clone();
        let sha_srv = good_sha256.clone();
        let payload_arc = Arc::new(payload);
        let gh_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = gh_listener.accept().await else {
                    break;
                };
                let do_redir_mf = r_mf.load(AtomicOrdering::SeqCst);
                let do_redir_bin = r_bin.load(AtomicOrdering::SeqCst);
                let do_corrupt = c_bin.load(AtomicOrdering::SeqCst);
                let s256 = sha_srv.clone();
                let mut data = (*payload_arc).clone();
                if do_corrupt {
                    data[128] ^= 0xFF;
                }
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.ends_with("/latest.yml") {
                        if do_redir_mf {
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://{rogue_addr}/latest.yml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let yml = format!(
                                "version: 2.0.4\npath: AstraNexus-Portable-2.0.4.exe\nportableSha256: {s256}\nsize: {}\n",
                                data.len()
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{yml}",
                                yml.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    } else if target.ends_with("/AstraNexus-Portable-2.0.4.exe") {
                        if do_redir_bin {
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://{rogue_addr}/evil.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let range_hdr = req_str
                                .lines()
                                .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                                .unwrap_or("");
                            if let Some((_, spec)) = range_hdr.split_once("bytes=")
                                && let Some((s, e)) = spec.trim().split_once('-')
                                && let (Ok(start), Ok(end_inc)) =
                                    (s.parse::<usize>(), e.parse::<usize>())
                            {
                                let end = (end_inc + 1).min(data.len());
                                let slice = &data[start..end];
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    end - 1,
                                    data.len(),
                                    slice.len()
                                );
                                let _ = sock.write_all(header.as_bytes()).await;
                                let _ = sock.write_all(slice).await;
                            }
                        }
                    }
                });
            }
        });

        let gh_base = format!(
            "http://{gh_addr}/{GITHUB_RELEASES_OWNER}/{GITHUB_RELEASES_REPO}/releases/latest/download"
        );
        let http = AstraHttpClient::new(format!("http://{gh_addr}")).unwrap();
        let updater = AntiTspuUpdater::with_github_and_mirrors(
            http,
            Some(gh_base),
            Vec::new(),
            "2.0.1",
            true,
        )
        .unwrap();

        // 1. Manifest redirect to untrusted origin MUST fail before contacting rogue host.
        let mf_err = updater.check_for_update().await;
        assert!(
            matches!(mf_err, Err(CoreError::UntrustedHost(_))),
            "expected UntrustedHost on manifest redirect, got: {mf_err:?}"
        );
        assert_eq!(rogue_hits.load(AtomicOrdering::SeqCst), 0);

        // 2. Binary download redirect to untrusted origin MUST fail before contacting rogue host.
        redirect_manifest.store(false, AtomicOrdering::SeqCst);
        redirect_binary.store(true, AtomicOrdering::SeqCst);
        let UpdateCheckOutcome::Available(artifact) = updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available artifact");
        };
        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_gh_untrusted_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let dl_redir_err = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await;
        assert!(
            matches!(dl_redir_err, Err(CoreError::UntrustedHost(_))),
            "expected UntrustedHost on binary redirect, got: {dl_redir_err:?}"
        );
        assert_eq!(rogue_hits.load(AtomicOrdering::SeqCst), 0);

        // 3. Corrupted binary bytes MUST fail SHA-256 check and leave no artifact files behind.
        redirect_binary.store(false, AtomicOrdering::SeqCst);
        corrupt_binary.store(true, AtomicOrdering::SeqCst);
        let sha_err = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await;
        assert!(
            matches!(sha_err, Err(CoreError::Crypto(_))),
            "expected Crypto SHA-256 mismatch error, got: {sha_err:?}"
        );
        assert!(!tmp_dir.join("AstraNexus-Portable-2.0.4.exe").exists());
        assert!(
            !tmp_dir
                .join("AstraNexus-Portable-2.0.4.exe.resume.part")
                .exists()
        );
        assert!(
            !tmp_dir
                .join("AstraNexus-Portable-2.0.4.exe.resume.json")
                .exists()
        );

        let _ = fs::remove_dir_all(&tmp_dir);
        gh_srv.abort();
        rogue_srv.abort();
    }

    #[tokio::test]
    async fn ed25519_manifest_signature_roundtrip_and_tamper_rejection() {
        use aws_lc_rs::signature::KeyPair;
        use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};

        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let pub_b64 = BASE64.encode(kp.public_key().as_ref());

        let sha256 = "c".repeat(64);
        let unsigned_yml = format!(
            "version: 2.0.9\npath: AstraNexus-Portable-2.0.9.exe\nportableSha256: {sha256}\nsize: 55000\n"
        );
        let sig_b64 = sign_latest_yml_ed25519(&unsigned_yml, &seed).unwrap();
        let signed_yml = format!("{unsigned_yml}ed25519Signature: {sig_b64}\n");
        let parsed = parse_latest_yml_manifest(&signed_yml).unwrap();
        assert_eq!(parsed.ed25519_signature.as_deref(), Some(sig_b64.as_str()));
        verify_latest_yml_ed25519(&signed_yml, &sig_b64, &pub_b64).unwrap();

        let tampered_yml = signed_yml.replace("size: 55000", "size: 55001");
        assert!(matches!(
            verify_latest_yml_ed25519(&tampered_yml, &sig_b64, &pub_b64),
            Err(CoreError::Crypto(_))
        ));

        // 0 = signed valid, 1 = tampered body, 2 = unsigned manifest
        let srv_mode = Arc::new(AtomicU8::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mode_srv = srv_mode.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let body = match mode_srv.load(AtomicOrdering::SeqCst) {
                    0 => signed_yml.clone(),
                    1 => tampered_yml.clone(),
                    _ => unsigned_yml.clone(),
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gh_base = format!(
            "http://{addr}/{GITHUB_RELEASES_OWNER}/{GITHUB_RELEASES_REPO}/releases/latest/download"
        );
        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
        let updater = AntiTspuUpdater::with_github_and_mirrors(
            http,
            Some(gh_base),
            Vec::new(),
            "2.0.1",
            true,
        )
        .unwrap()
        .with_ed25519_public_key(Some(pub_b64));

        srv_mode.store(0, AtomicOrdering::SeqCst);
        let UpdateCheckOutcome::Available(art) = updater.check_for_update().await.unwrap() else {
            panic!("expected verified Available update");
        };
        assert!(art.signature_verified);

        srv_mode.store(1, AtomicOrdering::SeqCst);
        assert!(matches!(
            updater.check_for_update().await,
            Err(CoreError::Crypto(_))
        ));

        srv_mode.store(2, AtomicOrdering::SeqCst);
        assert!(matches!(
            updater.check_for_update().await,
            Err(CoreError::Crypto(_))
        ));

        srv.abort();
    }

    #[tokio::test]
    async fn dual_artifact_latest_yml_serves_both_setup_and_portable_independently() {
        let setup_sha256 = "1".repeat(64);
        let setup_sha512 = "A".repeat(88);
        let portable_sha256 = "2".repeat(64);
        let portable_sha512 = "B".repeat(88);

        let dual_yml = format!(
            "version: 2.0.9\nfiles:\n  - url: AstraNexus-Setup-2.0.9.exe\n    sha512: {setup_sha512}\n    size: 72000000\npath: AstraNexus-Setup-2.0.9.exe\nsha512: {setup_sha512}\nsha256: {setup_sha256}\nsize: 72000000\nportableSha256: {portable_sha256}\nportableSha512: {portable_sha512}\nportableSize: 69500000\nreleaseDate: '2026-12-21T03:00:00.000Z'\n"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let yml_srv = dual_yml.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let body = yml_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let gh_base = format!(
            "http://{addr}/{GITHUB_RELEASES_OWNER}/{GITHUB_RELEASES_REPO}/releases/latest/download"
        );
        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();

        let setup_updater = AntiTspuUpdater::with_github_and_mirrors(
            http.clone(),
            Some(gh_base.clone()),
            Vec::new(),
            "2.0.1",
            false,
        )
        .unwrap();
        let UpdateCheckOutcome::Available(setup_art) =
            setup_updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available Setup update");
        };
        assert!(!setup_art.is_portable);
        assert_eq!(setup_art.installer_path, "/AstraNexus-Setup-2.0.9.exe");
        assert_eq!(setup_art.sha256.as_deref(), Some(setup_sha256.as_str()));
        assert_eq!(setup_art.sha512.as_deref(), Some(setup_sha512.as_str()));
        assert_eq!(setup_art.expected_size, Some(72_000_000));

        let portable_updater = AntiTspuUpdater::with_github_and_mirrors(
            http,
            Some(gh_base),
            Vec::new(),
            "2.0.1",
            true,
        )
        .unwrap();
        let UpdateCheckOutcome::Available(portable_art) =
            portable_updater.check_for_update().await.unwrap()
        else {
            panic!("expected Available Portable update");
        };
        assert!(portable_art.is_portable);
        assert_eq!(
            portable_art.installer_path,
            "/AstraNexus-Portable-2.0.9.exe"
        );
        assert_eq!(
            portable_art.sha256.as_deref(),
            Some(portable_sha256.as_str())
        );
        assert_eq!(
            portable_art.sha512.as_deref(),
            Some(portable_sha512.as_str())
        );
        assert_eq!(portable_art.expected_size, Some(69_500_000));

        srv.abort();
    }

    #[test]
    fn select_anti_tspu_chunk_size_uses_7200_for_cloudflare_and_9800_for_direct() {
        assert_eq!(
            select_anti_tspu_chunk_size("https://www.arlekin.com.ru"),
            MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU
        );
        assert_eq!(
            select_anti_tspu_chunk_size("https://species-council-scholar-slip.trycloudflare.com"),
            MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU
        );
        assert_eq!(
            select_anti_tspu_chunk_size("https://arlekin.com.ru:8443"),
            MEDIA_CHUNK_SIZE_ANTI_TSPU
        );
        assert_eq!(
            select_anti_tspu_chunk_size("https://pampuganaramon.twilightparadox.com:8443"),
            MEDIA_CHUNK_SIZE_ANTI_TSPU
        );
        assert_eq!(
            select_anti_tspu_chunk_size("https://31.57.13.130"),
            MEDIA_CHUNK_SIZE_ANTI_TSPU
        );

        assert!(is_non_loopback_ipv6_literal_origin(
            "https://[2a13:d201:3:8a::1]"
        ));
        assert!(is_non_loopback_ipv6_literal_origin(
            "https://[2a13:d201:3:8a::1]:8443"
        ));
        assert!(!is_non_loopback_ipv6_literal_origin("https://[::1]:8443"));
        assert!(!is_non_loopback_ipv6_literal_origin("https://31.57.13.130"));
        assert!(!is_non_loopback_ipv6_literal_origin(
            "https://www.arlekin.com.ru"
        ));
    }

    #[test]
    fn mirror_error_selection_prefers_first_ipv4_error_over_trailing_ipv6_error() {
        let errs = vec![
            (
                "https://www.arlekin.com.ru".to_string(),
                CoreError::Network("chunk 0 failed after retries: timed out".to_string()),
            ),
            (
                "https://pampuganaramon.twilightparadox.com:8443".to_string(),
                CoreError::Network("connect timed out".to_string()),
            ),
            (
                "https://[2a13:d201:3:8a::1]".to_string(),
                CoreError::Network(
                    "error sending request for url (https://[2a13:d201:3:8a::1]/api/media/chunk)"
                        .to_string(),
                ),
            ),
        ];
        let picked = select_most_relevant_mirror_error(errs, "fallback");
        let msg = picked.to_string();
        assert!(
            msg.contains("https://www.arlekin.com.ru"),
            "expected IPv4/domain error, got: {msg}"
        );
        assert!(
            !msg.contains("2a13:d201"),
            "trailing bare IPv6 error must not mask earlier IPv4 error: {msg}"
        );

        let trailing_ipv4 = vec![
            (
                "https://[2a13:d201:3:8a::1]".to_string(),
                CoreError::Network("ipv6 unreachable".to_string()),
            ),
            (
                "https://arlekin.com.ru:8443".to_string(),
                CoreError::Network("direct timed out".to_string()),
            ),
        ];
        let picked_non_v6 = select_most_relevant_mirror_error(trailing_ipv4, "fallback");
        assert!(
            picked_non_v6
                .to_string()
                .contains("https://arlekin.com.ru:8443")
        );
    }

    #[tokio::test]
    async fn media_chunk_steps_down_from_9800_to_7200_and_verifies_sha256() {
        let mut payload = vec![0x4Du8; 32_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let payload_arc = Arc::new(payload);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = payload_arc.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = data_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if target.starts_with("/api/media/chunk") {
                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = MEDIA_CHUNK_SIZE_ANTI_TSPU;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(MEDIA_CHUNK_SIZE_ANTI_TSPU);
                                }
                            }
                        }
                        // Probe (len=64) and 7.2 KB step-down succeed; 9.8 KB simulates 16 KB TSPU 503/drop!
                        if len > MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin.clone()], "2.0.1", false)
                .unwrap();

        let installer_path = "/uploads/win/AstraNexus-Setup-2.0.2.exe".to_string();
        let artifact = UpdateArtifactInfo {
            version: "2.0.2".into(),
            origin: origin.clone(),
            installer_path: installer_path.clone(),
            download_url: format!("{origin}{installer_path}"),
            sha256: Some(expected_sha256.clone()),
            sha512: None,
            expected_size: Some(payload_arc.len() as u64),
            is_portable: false,
            notes: None,
            source: UpdateSourceKind::StaticMirror,
            fallback_origins: Vec::new(),
            signature_verified: false,
        };

        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_upd_step7200_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("9.8 KB failure must step down to 7.2 KB chunks and verify SHA-256");
        assert!(verified.used_anti_tspu_chunks);
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, payload_arc.len() as u64);

        let _ = fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn direct_mirror_uses_512kb_pooled_range_without_reopening_socket_even_when_16k_capped() {
        use std::sync::atomic::AtomicUsize;

        // ~3.2 MB synthetic PE payload -> 7 chunks of 512 KiB with distinct byte pattern per offset.
        let total_len = UPDATER_DIRECT_RANGE_CHUNK_BYTES * 6 + 96_000;
        let mut payload: Vec<u8> = (0..total_len)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 9)) & 0xFF) as u8)
            .collect();
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let payload_arc = Arc::new(payload);

        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let range_requests = Arc::new(AtomicUsize::new(0));
        let max_range_span = Arc::new(AtomicUsize::new(0));
        let media_chunk_hits = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = payload_arc.clone();
        let conns_srv = accepted_conns.clone();
        let reqs_srv = range_requests.clone();
        let span_srv = max_range_span.clone();
        let chunk_hits_srv = media_chunk_hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                conns_srv.fetch_add(1, AtomicOrdering::SeqCst);
                let data = data_srv.clone();
                let reqs = reqs_srv.clone();
                let max_span = span_srv.clone();
                let chunk_hits = chunk_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    // Serve multiple HTTP/1.1 keep-alive requests over the SAME TCP connection!
                    loop {
                        let mut filled = 0usize;
                        let header_end = loop {
                            let Ok(n) = sock.read(&mut buf[filled..]).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            filled += n;
                            if let Some(pos) =
                                buf[..filled].windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                break pos + 4;
                            }
                            if filled == buf.len() {
                                return;
                            }
                        };
                        let req_str = String::from_utf8_lossy(&buf[..header_end]);
                        let first_line = req_str.lines().next().unwrap_or("");
                        let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                        if target.starts_with("/api/media/chunk") {
                            chunk_hits.fetch_add(1, AtomicOrdering::SeqCst);
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                        let range_hdr = req_str
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                            .unwrap_or("");
                        if let Some((_, spec)) = range_hdr.split_once("bytes=")
                            && let Some((s, e)) = spec.trim().split_once('-')
                            && let (Ok(start), Ok(end_inc)) =
                                (s.parse::<usize>(), e.parse::<usize>())
                        {
                            reqs.fetch_add(1, AtomicOrdering::SeqCst);
                            let end = (end_inc + 1).min(data.len());
                            let slice = &data[start..end];
                            max_span.fetch_max(slice.len(), AtomicOrdering::SeqCst);
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                end - 1,
                                data.len(),
                                slice.len()
                            );
                            if sock.write_all(header.as_bytes()).await.is_err()
                                || sock.write_all(slice).await.is_err()
                            {
                                return;
                            }
                        } else {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                    }
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        // Simulate active «зеркало 18КБ» session flag — direct mirror must STILL probe & use 512 KB Range!
        http.set_route_16k_capped(true);
        assert!(http.is_route_16k_capped());

        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin.clone()], "2.0.1", false)
                .unwrap();
        let installer_path = "/uploads/win/AstraNexus-Setup-2.0.3.exe".to_string();
        let artifact = UpdateArtifactInfo {
            version: "2.0.3".into(),
            origin: origin.clone(),
            installer_path: installer_path.clone(),
            download_url: format!("{origin}{installer_path}"),
            sha256: Some(expected_sha256.clone()),
            sha512: None,
            expected_size: Some(payload_arc.len() as u64),
            is_portable: false,
            notes: None,
            source: UpdateSourceKind::StaticMirror,
            fallback_origins: Vec::new(),
            signature_verified: false,
        };

        let tmp_dir = std::env::temp_dir().join(format!(
            "astra_upd_direct512_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("direct mirror 512 KB pooled Range download must succeed");

        assert!(!verified.used_anti_tspu_chunks);
        assert_eq!(media_chunk_hits.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(
            max_range_span.load(AtomicOrdering::SeqCst),
            UPDATER_DIRECT_RANGE_CHUNK_BYTES
        );
        let total_reqs = range_requests.load(AtomicOrdering::SeqCst);
        let total_conns = accepted_conns.load(AtomicOrdering::SeqCst);
        assert!(
            total_conns < total_reqs,
            "expected pooled keep-alive connection reuse (conns={total_conns} < reqs={total_reqs})"
        );
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, payload_arc.len() as u64);

        let _ = fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn anti_tspu_parallel_16_workers_retry_only_failed_chunks_and_verify_offset_sha256() {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicUsize;

        // 360 KB synthetic PE payload -> 37 chunks of 9.8 KB with non-repeating offset-dependent bytes.
        let total_len = 360_000usize;
        let mut payload: Vec<u8> = (0..total_len)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 7) ^ (i >> 15)) & 0xFF) as u8)
            .collect();
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected_sha256 = encode_hex_lower(&Sha256::digest(&payload));
        let payload_arc = Arc::new(payload);

        let active_inflight = Arc::new(AtomicUsize::new(0));
        let peak_inflight = Arc::new(AtomicUsize::new(0));
        let hits_by_offset: Arc<Mutex<HashMap<usize, usize>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_srv = payload_arc.clone();
        let active_srv = active_inflight.clone();
        let peak_srv = peak_inflight.clone();
        let hits_srv = hits_by_offset.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = data_srv.clone();
                let active = active_srv.clone();
                let peak = peak_srv.clone();
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    loop {
                        let mut filled = 0usize;
                        let header_end = loop {
                            let Ok(n) = sock.read(&mut buf[filled..]).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            filled += n;
                            if let Some(pos) =
                                buf[..filled].windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                break pos + 4;
                            }
                            if filled == buf.len() {
                                return;
                            }
                        };
                        let req_str = String::from_utf8_lossy(&buf[..header_end]);
                        let first_line = req_str.lines().next().unwrap_or("");
                        let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                        let want_close = target.contains("close=1")
                            || req_str
                                .lines()
                                .any(|l| l.eq_ignore_ascii_case("connection: close"));

                        if !target.starts_with("/api/media/chunk") {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }

                        let query = target.split('?').nth(1).unwrap_or("");
                        let mut offset = 0usize;
                        let mut len = MEDIA_CHUNK_SIZE_ANTI_TSPU;
                        for pair in query.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "offset" {
                                    offset = v.parse().unwrap_or(0);
                                } else if k == "len" {
                                    len = v.parse().unwrap_or(MEDIA_CHUNK_SIZE_ANTI_TSPU);
                                }
                            }
                        }

                        // Count non-probe chunk downloads and inject transient errors on chunks 4, 15, 29.
                        if len > 64 {
                            let cur = active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                            peak.fetch_max(cur, AtomicOrdering::SeqCst);
                            let attempt_num = {
                                let mut map = hits.lock();
                                let entry = map.entry(offset).or_insert(0);
                                *entry += 1;
                                *entry
                            };
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            active.fetch_sub(1, AtomicOrdering::SeqCst);

                            let chunk_idx = offset / MEDIA_CHUNK_SIZE_ANTI_TSPU;
                            if matches!(chunk_idx, 4 | 15 | 29) && attempt_num == 1 {
                                let _ = sock
                                    .write_all(
                                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                                return;
                            }
                        }

                        let end = (offset + len).min(data.len());
                        let slice = &data[offset..end];
                        let conn_hdr = if want_close { "close" } else { "keep-alive" };
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        if sock.write_all(header.as_bytes()).await.is_err()
                            || sock.write_all(slice).await.is_err()
                            || want_close
                        {
                            return;
                        }
                    }
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let updater =
            AntiTspuUpdater::with_custom_origins(http, vec![origin.clone()], "2.0.1", false)
                .unwrap();

        let installer_path = "/uploads/win/AstraNexus-Setup-2.0.3.exe".to_string();
        let artifact = UpdateArtifactInfo {
            version: "2.0.3".into(),
            origin: origin.clone(),
            installer_path: installer_path.clone(),
            download_url: format!("{origin}{installer_path}"),
            sha256: Some(expected_sha256.clone()),
            sha512: None,
            expected_size: Some(payload_arc.len() as u64),
            is_portable: false,
            notes: None,
            source: UpdateSourceKind::StaticMirror,
            fallback_origins: Vec::new(),
            signature_verified: false,
        };

        let tmp_dir =
            std::env::temp_dir().join(format!("astra_upd_par16_{}", uuid::Uuid::new_v4().simple()));
        let verified = updater
            .download_and_verify(&artifact, &tmp_dir, true, |_| {})
            .await
            .expect("16-worker parallel Anti-TSPU download with per-chunk retry must succeed");

        assert!(verified.used_anti_tspu_chunks);
        assert_eq!(verified.sha256_hex, expected_sha256);
        assert_eq!(verified.size_bytes, total_len as u64);

        let observed_peak = peak_inflight.load(AtomicOrdering::SeqCst);
        assert!(
            observed_peak > 6,
            "expected >6 concurrent chunk workers (16-worker pool), observed peak={observed_peak}"
        );

        let map = hits_by_offset.lock();
        let total_chunks = total_len.div_ceil(MEDIA_CHUNK_SIZE_ANTI_TSPU);
        assert_eq!(map.len(), total_chunks);
        for idx in 0..total_chunks {
            let off = idx * MEDIA_CHUNK_SIZE_ANTI_TSPU;
            let count = map.get(&off).copied().unwrap_or(0);
            if matches!(idx, 4 | 15 | 29) {
                assert_eq!(count, 2, "failed chunk {idx} must be retried once");
            } else {
                assert_eq!(count, 1, "healthy chunk {idx} must NOT be re-downloaded");
            }
        }

        let _ = fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }
}
