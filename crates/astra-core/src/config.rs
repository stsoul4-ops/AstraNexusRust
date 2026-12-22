use url::Url;

/// Semantic version synchronized automatically with `[workspace.package].version` in `Cargo.toml`.
pub const APP_VERSION_NAME: &str = env!("CARGO_PKG_VERSION");
/// Monotonic integer version code — bump alongside `[workspace.package].version` in `Cargo.toml` on each release.
pub const APP_VERSION_CODE: u32 = 48;
pub const DEFAULT_USER_AGENT: &str = concat!("AstraNexus-Rust/", env!("CARGO_PKG_VERSION"));

pub const FALLBACK_TUNNEL_HOST: &str = "species-council-scholar-slip.trycloudflare.com";

pub const GITHUB_RELEASES_OWNER: &str = "stsoul4-ops";
pub const GITHUB_RELEASES_REPO: &str = "AstraNexusRust";
pub const GITHUB_RELEASES_LATEST_BASE: &str =
    "https://github.com/stsoul4-ops/AstraNexusRust/releases/latest/download";
pub const GITHUB_RELEASES_LATEST_MANIFEST_URL: &str =
    "https://github.com/stsoul4-ops/AstraNexusRust/releases/latest/download/latest.yml";
/// Optional Ed25519 public key (base64, 32 raw bytes) for verifying signed `latest.yml` manifests.
/// When `Some`, updates without a valid `ed25519Signature:` matching this key are rejected.
pub const UPDATE_MANIFEST_ED25519_PUBLIC_KEY_B64: Option<&str> = None;

pub const ALT_TLS_ORIGINS: &[&str] = &[
    "https://pampuganaramon.twilightparadox.com:8443",
    "https://arlekin.com.ru:8443",
    "https://pampuganaramon.twilightparadox.com:2053",
    "https://arlekin.com.ru:2053",
    "https://pampuganaramon.twilightparadox.com:9443",
    "https://arlekin.com.ru:9443",
];

pub const DIRECT_443_ORIGINS: &[&str] = &[
    "https://pampuganaramon.twilightparadox.com",
    "https://arlekin.com.ru",
    "https://31.57.13.130",
    "https://[2a13:d201:3:8a::1]",
];

pub const CLOUDFLARE_ORIGINS: &[&str] = &["https://www.arlekin.com.ru"];

pub const TRUSTED_DIRECT_IPS: &[&str] = &["31.57.13.130", "2a13:d201:3:8a::1"];

pub const TRUSTED_CERT_DOMAINS: &[&str] = &[
    "www.arlekin.com.ru",
    "arlekin.com.ru",
    "pampuganaramon.twilightparadox.com",
];

pub const DOH_ENDPOINTS: &[&str] = &[
    "https://1.1.1.1/dns-query",
    "https://8.8.8.8/resolve",
    "https://9.9.9.9:5053/dns-query",
];

/// Anti-TSPU 18 KB incompressible route probe minimum `pad` length.
pub const PROBE_18K_MIN_PAD_LEN: usize = 18_000;

/// `/api/slice` reassembly step size & hard ceiling (matches `server.js` & Apple/Android/Win).
pub const SLICE_REQUEST_LEN: usize = 7_800;
pub const MAX_SLICED_RESPONSE_BYTES: usize = 25 * 1024 * 1024;
pub const SLICE_WORKERS: usize = 4;

/// `/api/media/chunk` sizes & ceiling.
pub const MEDIA_CHUNK_SIZE_DIRECT: usize = 131_072;
pub const MEDIA_CHUNK_SIZE_ANTI_TSPU: usize = 9_800;
/// Safe Cloudflare ceiling: TLS cert chain (~5 KB) + CF/Node headers (~1 KB) + 7.2 KB stays well under 16 KB TSPU limit.
pub const MEDIA_CHUNK_SIZE_CLOUDFLARE_ANTI_TSPU: usize = 7_200;
pub const MEDIA_CHUNK_MAX_BYTES: usize = 105 * 1024 * 1024;
pub const MEDIA_DOWNLOAD_WORKERS_DIRECT: usize = 4;
pub const MEDIA_DOWNLOAD_WORKERS_ANTI_TSPU: usize = 6;

/// `/api/chat/upload/{init,chunk,complete}` sizes & ceiling.
pub const UPLOAD_CHUNK_SIZE_DIRECT: usize = 262_144;
pub const UPLOAD_CHUNK_SIZE_ANTI_TSPU: usize = 9_200;
pub const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
pub const UPLOAD_WORKERS: usize = 4;

/// Engine.IO v4 HTTP polling POST batch limit (keeps every single request safely under 16 KB TSPU).
pub const POLLING_MAX_BATCH_BYTES: usize = 9_000;

/// LiveKit server JWT TTL is 30 minutes (1800s); proactively refresh at 75% (~22.5m).
pub const LIVEKIT_DEFAULT_TTL_SEC: u64 = 1_800;

/// Custom HTTP headers understood by the Astra Nexus backend.
pub const HEADER_ASTRA_SLICE: &str = "x-astra-slice";
pub const HEADER_ASTRA_VIEW_ONCE: &str = "x-astra-view-once";
pub const HEADER_BACKUP_PASSPHRASE_ENC: &str = "x-backup-passphrase-enc";
pub const HEADER_TOTAL_SIZE: &str = "x-total-size";
pub const HEADER_CHUNK_OFFSET: &str = "x-chunk-offset";
pub const HEADER_MIME_TYPE: &str = "x-mime-type";

pub fn default_backend_origins() -> Vec<String> {
    let mut out = Vec::with_capacity(
        ALT_TLS_ORIGINS.len() + DIRECT_443_ORIGINS.len() + CLOUDFLARE_ORIGINS.len() + 1,
    );
    out.extend(ALT_TLS_ORIGINS.iter().map(|s| (*s).to_string()));
    out.extend(DIRECT_443_ORIGINS.iter().map(|s| (*s).to_string()));
    out.extend(CLOUDFLARE_ORIGINS.iter().map(|s| (*s).to_string()));
    out.push(format!("https://{FALLBACK_TUNNEL_HOST}"));
    out
}

pub fn strip_host_brackets(host: &str) -> String {
    host.trim()
        .to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_string()
}

pub fn is_trusted_direct_ip(host: &str) -> bool {
    let clean = strip_host_brackets(host);
    TRUSTED_DIRECT_IPS.iter().any(|ip| *ip == clean)
}

pub fn is_valid_dynamic_tunnel_host(host: &str) -> bool {
    let clean = strip_host_brackets(host);
    let Some(prefix) = clean.strip_suffix(".trycloudflare.com") else {
        return false;
    };
    !prefix.is_empty()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !prefix.starts_with('-')
        && !prefix.ends_with('-')
}

/// Hosts trusted for authoritative update manifests & SHA-512/SHA-256 hash pinning.
/// Explicitly EXCLUDES `*.trycloudflare.com` (matches WIN-1 security hardening).
pub fn is_trusted_static_backend_host(host: &str) -> bool {
    let clean = strip_host_brackets(host);
    clean == "arlekin.com.ru"
        || clean.ends_with(".arlekin.com.ru")
        || clean == "pampuganaramon.twilightparadox.com"
        || is_trusted_direct_ip(&clean)
}

/// Hosts used by official GitHub Releases and its release-asset CDN redirects.
pub fn is_trusted_github_release_host(host: &str) -> bool {
    let clean = strip_host_brackets(host);
    clean == "github.com"
        || clean == "objects.githubusercontent.com"
        || clean == "release-assets.githubusercontent.com"
}

/// Ensures `github.com` update/redirect paths belong strictly to this repository's releases.
pub fn is_trusted_github_release_path(path: &str) -> bool {
    if path.contains("..") || path.contains('\\') {
        return false;
    }
    let clean = path.trim().to_ascii_lowercase();
    let expected_prefix = format!(
        "/{}/{}/releases/",
        GITHUB_RELEASES_OWNER.to_ascii_lowercase(),
        GITHUB_RELEASES_REPO.to_ascii_lowercase()
    );
    clean.starts_with(&expected_prefix)
}

/// Hosts trusted for regular API/media traffic (static hosts + configured TryCloudflare tunnel).
pub fn is_trusted_backend_host(host: &str, dynamic_tunnel_host: Option<&str>) -> bool {
    let clean = strip_host_brackets(host);
    if is_trusted_static_backend_host(&clean) || clean == FALLBACK_TUNNEL_HOST {
        return true;
    }
    if let Some(dyn_host) = dynamic_tunnel_host {
        let dyn_clean = strip_host_brackets(dyn_host);
        if is_valid_dynamic_tunnel_host(&dyn_clean) && clean == dyn_clean {
            return true;
        }
    }
    false
}

pub fn is_loopback_host(host: &str) -> bool {
    let clean = strip_host_brackets(host);
    clean == "localhost"
        || clean.ends_with(".localhost")
        || clean
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn is_cloudflare_proxied_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let clean = strip_host_brackets(host);
    clean == "www.arlekin.com.ru" || clean.ends_with(".trycloudflare.com")
}

/// Returns true for Cloudflare-proxied mirrors OR any non-loopback HTTPS endpoint on default port 443
/// (Russian TSPU commonly caps TLS streams on port 443 to ~16 KB).
pub fn is_port_443_or_cloudflare_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if is_loopback_host(host) {
        return false;
    }
    if is_cloudflare_proxied_url(raw_url) {
        return true;
    }
    parsed.scheme() == "https" && parsed.port_or_known_default() == Some(443)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_trust_excludes_trycloudflare() {
        assert!(is_trusted_static_backend_host("arlekin.com.ru"));
        assert!(is_trusted_static_backend_host("www.arlekin.com.ru"));
        assert!(is_trusted_static_backend_host(
            "pampuganaramon.twilightparadox.com"
        ));
        assert!(is_trusted_static_backend_host("31.57.13.130"));
        assert!(is_trusted_static_backend_host("[2a13:d201:3:8a::1]"));
        assert!(!is_trusted_static_backend_host(FALLBACK_TUNNEL_HOST));
        assert!(!is_trusted_static_backend_host("evil.example.com"));
        assert!(!is_trusted_static_backend_host("github.com"));
    }

    #[test]
    fn github_release_host_and_path_validation() {
        assert!(is_trusted_github_release_host("github.com"));
        assert!(is_trusted_github_release_host("GitHub.COM"));
        assert!(is_trusted_github_release_host(
            "objects.githubusercontent.com"
        ));
        assert!(is_trusted_github_release_host(
            "release-assets.githubusercontent.com"
        ));
        assert!(!is_trusted_github_release_host("api.github.com"));
        assert!(!is_trusted_github_release_host("raw.githubusercontent.com"));
        assert!(!is_trusted_github_release_host("evil.example.com"));

        assert!(is_trusted_github_release_path(
            "/stsoul4-ops/AstraNexusRust/releases/latest/download/latest.yml"
        ));
        assert!(is_trusted_github_release_path(
            "/stsoul4-ops/astranexusrust/releases/download/v2.0.2/AstraNexus-Portable-2.0.2.exe"
        ));
        assert!(!is_trusted_github_release_path(
            "/attacker/AstraNexusRust/releases/latest/download/latest.yml"
        ));
        assert!(!is_trusted_github_release_path(
            "/stsoul4-ops/AstraNexusRust/archive/main.zip"
        ));
        assert!(!is_trusted_github_release_path(
            "/stsoul4-ops/AstraNexusRust/releases/../evil"
        ));
    }

    #[test]
    fn dynamic_tunnel_validation_and_port_443_detection() {
        assert!(is_valid_dynamic_tunnel_host(FALLBACK_TUNNEL_HOST));
        assert!(!is_valid_dynamic_tunnel_host("bad..trycloudflare.com"));
        assert!(!is_valid_dynamic_tunnel_host("-leading.trycloudflare.com"));
        assert!(is_trusted_backend_host(FALLBACK_TUNNEL_HOST, None));

        assert!(!is_port_443_or_cloudflare_url(
            "https://arlekin.com.ru:8443"
        ));
        assert!(!is_port_443_or_cloudflare_url(
            "https://pampuganaramon.twilightparadox.com:2053"
        ));
        assert!(is_port_443_or_cloudflare_url("https://arlekin.com.ru"));
        assert!(is_port_443_or_cloudflare_url("https://www.arlekin.com.ru"));
        assert!(is_port_443_or_cloudflare_url("https://31.57.13.130"));
        assert!(!is_port_443_or_cloudflare_url("http://127.0.0.1:3000"));
        assert!(!is_port_443_or_cloudflare_url("https://localhost:443"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.42"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("app.localhost"));
        assert!(!is_loopback_host("arlekin.com.ru"));
    }
}
