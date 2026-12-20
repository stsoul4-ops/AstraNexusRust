use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use tokio::sync::Semaphore;
use url::Url;

#[cfg(test)]
use crate::config::is_loopback_host;
use crate::config::{
    ALT_TLS_ORIGINS, APP_VERSION_NAME, CLOUDFLARE_ORIGINS, DIRECT_443_ORIGINS, HEADER_TOTAL_SIZE,
    MEDIA_CHUNK_SIZE_ANTI_TSPU, MEDIA_CHUNK_SIZE_DIRECT, is_port_443_or_cloudflare_url,
    is_trusted_static_backend_host,
};
use crate::error::{CoreError, CoreResult};
use crate::net::AstraHttpClient;

const RANGE_PROBE_BYTES: u64 = 32_768;
const MAX_INSTALLER_BYTES: u64 = 350 * 1024 * 1024;
const SMALL_CHUNK_WORKERS: usize = 6;
const DIRECT_CHUNK_WORKERS: usize = 4;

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
    pub size: Option<u64>,
    pub notes: Option<String>,
}

fn validate_trusted_static_update_origin_production(raw_origin: &str) -> CoreResult<String> {
    let parsed = Url::parse(raw_origin)?;
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() != "https" {
        return Err(CoreError::UntrustedHost(format!(
            "update origin must use https: {raw_origin}"
        )));
    }
    if !is_trusted_static_backend_host(host) {
        return Err(CoreError::UntrustedHost(format!(
            "refusing update manifest/hash from non-static host (trycloudflare rejected): {host}"
        )));
    }
    Ok(raw_origin.trim_end_matches('/').to_string())
}

/// Validates that an update manifest / hash origin is strictly a trusted static Astra host over HTTPS
/// (explicitly EXCLUDING `*.trycloudflare.com` per WIN-1 security hardening).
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

/// Strict allowlist for official Windows Setup / Portable installer paths (matching `electron/main.ts`).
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
    let Some(file) = pathname.strip_prefix("/uploads/win/") else {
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

/// Returns ordered list of static trusted update origins (alt-TLS -> direct 443 -> static CF).
/// Explicitly NEVER includes `*.trycloudflare.com`!
pub fn default_static_update_origins() -> Vec<String> {
    let mut out = Vec::new();
    for orig in ALT_TLS_ORIGINS
        .iter()
        .chain(DIRECT_443_ORIGINS.iter())
        .chain(CLOUDFLARE_ORIGINS.iter())
    {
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
        size,
        notes,
    })
}

pub fn parse_latest_yml_manifest(yml: &str) -> Option<ParsedUpdateManifest> {
    let mut version: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut setup_sha512: Option<String> = None;
    let mut setup_sha256: Option<String> = None;
    let mut portable_sha256: Option<String> = None;
    let mut size: Option<u64> = None;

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
        } else if let Some(rest) = line.strip_prefix("size:")
            && let Ok(n) = clean_val(rest).parse::<u64>()
        {
            size = Some(n);
        }
    }

    Some(ParsedUpdateManifest {
        version: version?,
        file_name,
        setup_sha256,
        setup_sha512,
        portable_sha256,
        size,
        notes: None,
    })
}

/// 3-stage Anti-TSPU Auto-Updater:
/// - **Stage 1**: Fetches update manifest & authoritative SHA-256/SHA-512 strictly from trusted static
///   Astra hosts (`is_trusted_static_backend_host`, NEVER `*.trycloudflare.com`), with anti-TSPU 9.8 KB
///   chunk fallback for manifest retrieval.
/// - **Stage 2**: Probes direct alt-port `Range: bytes=0-32767` (3.5s deadline) for fast `128 KB` chunk
///   streaming, automatically stepping down to `/api/media/chunk?close=1` (`9.8 KB`, 6 workers) with
///   resumable `.part` + `.resume.json` checkpoints on 16 KB TSPU networks.
/// - **Stage 3**: Verifies PE `MZ` header (for `.exe`) + streaming SHA-256 (and optional SHA-512)
///   against the static manifest before exposing the verified file for launch; deletes on mismatch.
#[derive(Clone)]
pub struct AntiTspuUpdater {
    http: AstraHttpClient,
    static_origins: Vec<String>,
    current_version: String,
    is_portable: bool,
}

impl AntiTspuUpdater {
    pub fn new(http: AstraHttpClient, is_portable: bool) -> Self {
        let mut origins = Vec::new();
        let active = http.active_origin();
        if let Ok(valid_active) = validate_trusted_static_update_origin(&active) {
            origins.push(valid_active);
        }
        for orig in default_static_update_origins() {
            if !origins.contains(&orig) {
                origins.push(orig);
            }
        }
        Self {
            http,
            static_origins: origins,
            current_version: APP_VERSION_NAME.to_string(),
            is_portable,
        }
    }

    pub fn with_custom_origins(
        http: AstraHttpClient,
        origins: Vec<String>,
        current_version: impl Into<String>,
        is_portable: bool,
    ) -> CoreResult<Self> {
        let mut validated = Vec::new();
        for orig in origins {
            let clean = validate_trusted_static_update_origin(&orig)?;
            if !validated.contains(&clean) {
                validated.push(clean);
            }
        }
        if validated.is_empty() {
            return Err(CoreError::UntrustedHost(
                "no trusted static update origins configured".into(),
            ));
        }
        Ok(Self {
            http,
            static_origins: validated,
            current_version: current_version.into(),
            is_portable,
        })
    }

    /// Stage 1: Probes trusted static hosts for `/api/app-versions`, `/uploads/astra-nexus-version.json`,
    /// `/api/media/chunk` (9.8 KB fallback), and `/uploads/win/latest.yml`.
    pub async fn check_for_update(&self) -> CoreResult<UpdateCheckOutcome> {
        let mut last_err: Option<String> = None;
        for origin in &self.static_origins {
            // Re-assert trust invariant before every network call
            let Ok(trusted_origin) = validate_trusted_static_update_origin(origin) else {
                continue;
            };
            match self.probe_single_static_origin(&trusted_origin).await {
                Ok(Some(manifest)) => {
                    if compare_semver(&manifest.version, &self.current_version) != Ordering::Greater
                    {
                        return Ok(UpdateCheckOutcome::UpToDate {
                            current_version: self.current_version.clone(),
                        });
                    }
                    let expected_sha256 = if self.is_portable {
                        manifest.portable_sha256.clone()
                    } else {
                        manifest.setup_sha256.clone()
                    };
                    let expected_sha512 = if self.is_portable {
                        None
                    } else {
                        manifest.setup_sha512.clone()
                    };
                    // Require at least one cryptographic hash from the static host!
                    if expected_sha256.is_none() && expected_sha512.is_none() {
                        last_err = Some(format!(
                            "manifest {} from {trusted_origin} missing SHA-256/SHA-512 hash",
                            manifest.version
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
                    return Ok(UpdateCheckOutcome::Available(UpdateArtifactInfo {
                        version: manifest.version,
                        origin: trusted_origin,
                        installer_path,
                        download_url,
                        sha256: expected_sha256,
                        sha512: expected_sha512,
                        expected_size: manifest.size,
                        is_portable: self.is_portable,
                        notes: manifest.notes,
                    }));
                }
                Ok(None) => {}
                Err(err) => {
                    last_err = Some(err.to_string());
                }
            }
        }
        Err(CoreError::Network(last_err.unwrap_or_else(|| {
            "Сервер обновлений временно недоступен".into()
        })))
    }

    async fn probe_single_static_origin(
        &self,
        origin: &str,
    ) -> CoreResult<Option<ParsedUpdateManifest>> {
        let ts = unix_now_ms();
        let client = self.http.ephemeral_client();
        let manifest_timeout = Duration::from_secs(10);

        // 1. JSON endpoints: /api/app-versions and /uploads/astra-nexus-version.json
        for path in ["/api/app-versions", "/uploads/astra-nexus-version.json"] {
            let url = format!("{origin}{path}?t={ts}");
            if let Ok(resp) = client
                .get(&url)
                .header("Accept", "application/json")
                .header("Connection", "close")
                .timeout(manifest_timeout)
                .send()
                .await
            {
                ensure_trusted_update_response_url(origin, resp.url())?;
                if resp.status().is_success()
                    && let Ok(text) = resp.text().await
                    && let Some(mf) = parse_version_json_manifest(&text)
                    && manifest_has_hash(&mf, self.is_portable)
                {
                    return Ok(Some(mf));
                }
            }
        }

        // 2. Anti-TSPU <= 9.8 KB multi-chunk fallback for /uploads/astra-nexus-version.json
        //    (handles manifests larger than 9.8 KB via X-Total-Size up to 256 KB).
        let mut manifest_bytes = Vec::new();
        let mut offset = 0usize;
        let mut expected_total: Option<usize> = None;
        for _ in 0..28 {
            let chunk_url = format!(
                "{origin}/api/media/chunk?path=%2Fuploads%2Fastra-nexus-version.json&offset={offset}&len={MEDIA_CHUNK_SIZE_ANTI_TSPU}&close=1&t={ts}"
            );
            let Ok(resp) = client
                .get(&chunk_url)
                .header("Accept", "application/octet-stream")
                .header("Connection", "close")
                .timeout(manifest_timeout)
                .send()
                .await
            else {
                manifest_bytes.clear();
                break;
            };
            ensure_trusted_update_response_url(origin, resp.url())?;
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
            return Ok(Some(mf));
        }

        // 3. Fallback: /uploads/win/latest.yml
        let yml_url = format!("{origin}/uploads/win/latest.yml?t={ts}");
        if let Ok(resp) = client
            .get(&yml_url)
            .header("Connection", "close")
            .timeout(manifest_timeout)
            .send()
            .await
        {
            ensure_trusted_update_response_url(origin, resp.url())?;
            if resp.status().is_success()
                && let Ok(text) = resp.text().await
                && let Some(mf) = parse_latest_yml_manifest(&text)
                && manifest_has_hash(&mf, self.is_portable)
            {
                return Ok(Some(mf));
            }
        }

        Ok(None)
    }

    /// Stages 2 & 3: Downloads the update artifact with fast 128 KB Range streaming or automatic
    /// 9.8 KB `/api/media/chunk` anti-TSPU step-down + `.resume.json` resumability, then strictly
    /// verifies PE `MZ` header and SHA-256 / SHA-512 before returning the ready file path.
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

        // Stage 2a: Probe direct 32 KB Range support if origin is not already known 16 KB-capped
        let direct_candidate =
            !self.http.is_route_16k_capped() && !is_port_443_or_cloudflare_url(&trusted_origin);

        let mut used_anti_tspu_chunks = !direct_candidate;
        let mut total_bytes: Option<u64> = None;

        if direct_candidate {
            progress_cb(UpdateDownloadProgress {
                percent: 1,
                downloaded_bytes: 0,
                total_bytes: artifact.expected_size.unwrap_or(0),
                stage_label: "Этап 2/3: Проба прямого потока 32 КБ...".into(),
            });
            match self.probe_range_32kb(&trusted_origin, &canonical_url).await {
                Ok(Some(total)) => {
                    total_bytes = Some(total);
                    used_anti_tspu_chunks = false;
                }
                Err(err @ CoreError::UntrustedHost(_)) => return Err(err),
                _ => {
                    // Automatic step-down to 9.8 KB anti-TSPU chunk mode
                    used_anti_tspu_chunks = true;
                }
            }
        }

        // Stage 2b: Download via fast 128 KB Range OR 9.8 KB /api/media/chunk (with automatic fallback)
        if !used_anti_tspu_chunks && let Some(total) = total_bytes {
            let fast_res = self
                .download_resumable_chunks(
                    &trusted_origin,
                    artifact,
                    &part_path,
                    &meta_path,
                    total,
                    MEDIA_CHUNK_SIZE_DIRECT,
                    false,
                    progress_cb.clone(),
                )
                .await;
            if let Err(err) = fast_res {
                if matches!(err, CoreError::UntrustedHost(_)) {
                    return Err(err);
                }
                used_anti_tspu_chunks = true;
            }
        }

        if used_anti_tspu_chunks {
            let chunk_total = self
                .probe_media_chunk_total(&trusted_origin, &artifact.installer_path)
                .await?;
            self.download_resumable_chunks(
                &trusted_origin,
                artifact,
                &part_path,
                &meta_path,
                chunk_total,
                MEDIA_CHUNK_SIZE_ANTI_TSPU,
                true,
                progress_cb.clone(),
            )
            .await?;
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

    async fn probe_range_32kb(
        &self,
        expected_origin: &str,
        download_url: &str,
    ) -> CoreResult<Option<u64>> {
        let resp = self
            .http
            .pooled_client()
            .get(download_url)
            .header("Range", format!("bytes=0-{}", RANGE_PROBE_BYTES - 1))
            .header("Accept-Encoding", "identity")
            .timeout(Duration::from_millis(3_500))
            .send()
            .await?;

        ensure_trusted_update_response_url(expected_origin, resp.url())?;
        if resp.status().as_u16() != 206 {
            return Ok(None);
        }
        let cr = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let total = parse_content_range_total(cr).unwrap_or(0);
        if total == 0 || total > MAX_INSTALLER_BYTES {
            return Ok(None);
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
        Ok(Some(total))
    }

    async fn probe_media_chunk_total(&self, origin: &str, installer_path: &str) -> CoreResult<u64> {
        let url = format!(
            "{origin}/api/media/chunk?path={}&offset=0&len=64&close=1",
            urlencoding_path(installer_path)
        );
        let resp = self
            .http
            .ephemeral_client()
            .get(&url)
            .header("Connection", "close")
            .timeout(Duration::from_secs(6))
            .send()
            .await?;
        ensure_trusted_update_response_url(origin, resp.url())?;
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
        Ok(total)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_resumable_chunks(
        &self,
        origin: &str,
        artifact: &UpdateArtifactInfo,
        part_path: &Path,
        meta_path: &Path,
        total_bytes: u64,
        step_len: usize,
        use_media_chunk_api: bool,
        progress_cb: Arc<dyn Fn(UpdateDownloadProgress) + Send + Sync>,
    ) -> CoreResult<()> {
        let total_chunks = (total_bytes as usize).div_ceil(step_len);
        let mut done_set = load_valid_resume_chunks(
            part_path,
            meta_path,
            total_bytes,
            step_len,
            artifact.sha256.as_deref(),
            artifact.sha512.as_deref(),
        );

        let file = if !done_set.is_empty() && part_path.exists() {
            OpenOptions::new().read(true).write(true).open(part_path)?
        } else {
            done_set.clear();
            let f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(part_path)?;
            f.set_len(total_bytes)?;
            f
        };

        let file = Arc::new(Mutex::new(file));
        let done = Arc::new(Mutex::new(done_set.clone()));
        let meta_save_lock = Arc::new(Mutex::new(()));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workers = if use_media_chunk_api {
            SMALL_CHUNK_WORKERS
        } else {
            DIRECT_CHUNK_WORKERS
        };
        let sem = Arc::new(Semaphore::new(workers));
        let stage_label = if use_media_chunk_api {
            "Этап 2/3: Anti-TSPU загрузка 9.8 КБ чанками..."
        } else {
            "Этап 2/3: Быстрая загрузка 128 КБ чанками..."
        };

        let pending_indices: Vec<usize> = (0..total_chunks)
            .filter(|idx| !done_set.contains(idx))
            .collect();
        let mut next_pos = 0usize;
        let mut join_set: tokio::task::JoinSet<CoreResult<()>> = tokio::task::JoinSet::new();

        let spawn_chunk = |join_set: &mut tokio::task::JoinSet<CoreResult<()>>, idx: usize| {
            let sem_c = sem.clone();
            let cancel_c = cancel.clone();
            let offset = (idx as u64) * (step_len as u64);
            let expected_len = ((total_bytes - offset) as usize).min(step_len);
            let client = if use_media_chunk_api {
                self.http.ephemeral_client().clone()
            } else {
                self.http.pooled_client()
            };
            let expected_origin = origin.to_string();
            let url = if use_media_chunk_api {
                format!(
                    "{origin}/api/media/chunk?path={}&offset={offset}&len={expected_len}&close=1",
                    urlencoding_path(&artifact.installer_path)
                )
            } else {
                format!("{origin}{}", artifact.installer_path)
            };
            let file_ref = file.clone();
            let done_ref = done.clone();
            let meta_lock_ref = meta_save_lock.clone();
            let meta_path_buf = meta_path.to_path_buf();
            let installer_path = artifact.installer_path.clone();
            let sha256_c = artifact.sha256.clone();
            let sha512_c = artifact.sha512.clone();
            let cb = progress_cb.clone();
            let stage_str = stage_label.to_string();

            join_set.spawn(async move {
                let _permit = sem_c
                    .acquire_owned()
                    .await
                    .map_err(|e| CoreError::Network(e.to_string()))?;
                if cancel_c.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(CoreError::Network("update download cancelled".into()));
                }
                let mut last_err = String::new();
                for attempt in 0..4u32 {
                    if cancel_c.load(std::sync::atomic::Ordering::Acquire) {
                        return Err(CoreError::Network("update download cancelled".into()));
                    }
                    let req = if use_media_chunk_api {
                        client
                            .get(&url)
                            .header("Connection", "close")
                            .timeout(Duration::from_secs(10))
                    } else {
                        client
                            .get(&url)
                            .header(
                                "Range",
                                format!("bytes={offset}-{}", offset + (expected_len as u64) - 1),
                            )
                            .header("Accept-Encoding", "identity")
                            .timeout(Duration::from_secs(12))
                    };
                    match req.send().await {
                        Ok(resp) => {
                            ensure_trusted_update_response_url(&expected_origin, resp.url())?;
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
                                if matches!(code, 401 | 403 | 404 | 410) {
                                    return Err(CoreError::HttpStatus {
                                        status: code,
                                        body: format!("fatal HTTP {code} on chunk {idx}"),
                                    });
                                }
                                last_err = format!("HTTP {code} on chunk {idx}");
                            } else {
                                match resp.bytes().await {
                                    Ok(bytes) if bytes.len() == expected_len => {
                                        if cancel_c.load(std::sync::atomic::Ordering::Acquire) {
                                            return Err(CoreError::Network(
                                                "update download cancelled".into(),
                                            ));
                                        }
                                        {
                                            let mut f = file_ref.lock();
                                            if cancel_c.load(std::sync::atomic::Ordering::Acquire) {
                                                return Err(CoreError::Network(
                                                    "update download cancelled".into(),
                                                ));
                                            }
                                            f.seek(SeekFrom::Start(offset))?;
                                            f.write_all(&bytes)?;
                                        }
                                        let (done_count, should_save) = {
                                            let mut d = done_ref.lock();
                                            d.insert(idx);
                                            (
                                                d.len(),
                                                d.len().is_multiple_of(8)
                                                    || d.len() == total_chunks,
                                            )
                                        };
                                        if should_save
                                            && !cancel_c.load(std::sync::atomic::Ordering::Acquire)
                                        {
                                            let _meta_guard = meta_lock_ref.lock();
                                            if !cancel_c.load(std::sync::atomic::Ordering::Acquire)
                                            {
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
                                                        installer_path,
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
                                        last_err = format!(
                                            "short chunk {idx}: got {} expected {expected_len}",
                                            bytes.len()
                                        );
                                    }
                                    Err(e) => last_err = e.to_string(),
                                }
                            }
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                    if attempt < 3 && !cancel_c.load(std::sync::atomic::Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1)))
                            .await;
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
                cancel.store(true, std::sync::atomic::Ordering::Release);
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return Err(err);
            }
            if next_pos < pending_indices.len() {
                spawn_chunk(&mut join_set, pending_indices[next_pos]);
                next_pos += 1;
            }
        }
        file.lock().flush()?;
        Ok(())
    }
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
        mf.portable_sha256.is_some()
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
) -> HashSet<usize> {
    let Ok(part_meta) = fs::metadata(part_path) else {
        return HashSet::new();
    };
    if part_meta.len() != total_bytes {
        return HashSet::new();
    }
    let Ok(raw) = fs::read_to_string(meta_path) else {
        return HashSet::new();
    };
    let Ok(meta) = serde_json::from_str::<ResumeMeta>(&raw) else {
        return HashSet::new();
    };
    if meta.total_bytes != total_bytes
        || meta.step_len != step_len
        || meta.sha256.as_deref() != expected_sha256
        || meta.sha512.as_deref() != expected_sha512
    {
        return HashSet::new();
    }
    let max_chunks = (total_bytes as usize).div_ceil(step_len);
    meta.done
        .into_iter()
        .filter(|&idx| idx < max_chunks)
        .collect()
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

        // 2 direct 128 KB chunks + extra bytes so Stage 2a spawns concurrent chunks
        let mut payload = vec![0x3Cu8; MEDIA_CHUNK_SIZE_DIRECT + 40_000];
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
        let artifact = UpdateArtifactInfo {
            version: "1.5.0".into(),
            origin: origin.clone(),
            download_url: format!("{origin}{installer_path}"),
            installer_path,
            sha256: Some(expected_sha256.clone()),
            sha512: None,
            expected_size: Some(payload_arc.len() as u64),
            is_portable: true,
            notes: None,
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
        let stage2a_res = updater
            .download_resumable_chunks(
                &origin,
                &artifact,
                &part_path,
                &meta_path,
                payload_arc.len() as u64,
                MEDIA_CHUNK_SIZE_DIRECT,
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
}
