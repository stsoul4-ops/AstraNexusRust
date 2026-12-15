use std::time::{Duration, Instant};

use futures_util::future::select_all;
use serde::{Deserialize, Serialize};

use crate::config::{
    ALT_TLS_ORIGINS, CLOUDFLARE_ORIGINS, DIRECT_443_ORIGINS, FALLBACK_TUNNEL_HOST,
    PROBE_18K_MIN_PAD_LEN, is_port_443_or_cloudflare_url,
};
use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PingResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    fallback_tunnel: Option<String>,
    #[serde(default)]
    pad: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorDiscoveryResult {
    pub origin: String,
    pub latency_ms: u64,
    pub route_16k_capped: bool,
    pub server_name: Option<String>,
    pub fallback_tunnel: Option<String>,
}

/// Ordered candidate mirror with tier stagger delay matching Windows/Apple/Android discovery.
#[derive(Debug, Clone)]
pub struct MirrorCandidate {
    pub origin: String,
    pub stagger_ms: u64,
}

pub fn default_mirror_candidates(dynamic_tunnel_origin: Option<&str>) -> Vec<MirrorCandidate> {
    let mut list = Vec::new();
    for (idx, &o) in ALT_TLS_ORIGINS.iter().enumerate() {
        // Stagger alt-TLS pairs (:8443 -> :2053 -> :9443) so high-RTT/VPN links do not choke on
        // 12 simultaneous TLS handshakes while still racing rapidly.
        let stagger_ms = match idx {
            0 | 1 => 0,
            2 | 3 => 180,
            _ => 340,
        };
        list.push(MirrorCandidate {
            origin: o.to_string(),
            stagger_ms,
        });
    }
    for &o in DIRECT_443_ORIGINS {
        list.push(MirrorCandidate {
            origin: o.to_string(),
            stagger_ms: 520,
        });
    }
    for &o in CLOUDFLARE_ORIGINS {
        list.push(MirrorCandidate {
            origin: o.to_string(),
            stagger_ms: 700,
        });
    }
    if let Some(dyn_origin) = dynamic_tunnel_origin
        && !dyn_origin.trim().is_empty()
    {
        list.push(MirrorCandidate {
            origin: dyn_origin.trim().trim_end_matches('/').to_string(),
            stagger_ms: 700,
        });
    }
    let fallback = format!("https://{FALLBACK_TUNNEL_HOST}");
    if !list.iter().any(|c| c.origin == fallback) {
        list.push(MirrorCandidate {
            origin: fallback,
            stagger_ms: 820,
        });
    }
    list
}

/// Executes the 2-stage Anti-TSPU mirror race:
/// - **Stage 1:** `GET /api/ping?probe=18k` requiring `ok == true` and `pad.len() >= 18_000`.
///   If a mirror succeeds here, the path is NOT 16 KB TSPU-capped (`route_16k_capped = false`).
/// - **Stage 2:** Fallback `GET /api/ping` if every route stalled or failed the 18 KB probe.
///   Sets `route_16k_capped = true` so `X-Astra-Slice: 1`, `9.2 KB` upload chunks, `9.8 KB` media
///   chunks, and Socket.IO `polling`-only mode engage automatically.
pub async fn discover_best_mirror(
    ephemeral_client: &reqwest::Client,
    candidates: &[MirrorCandidate],
    stage1_timeout: Duration,
    stage2_timeout: Duration,
) -> CoreResult<MirrorDiscoveryResult> {
    if candidates.is_empty() {
        return Err(CoreError::Network("no mirror candidates configured".into()));
    }

    // Stage 1: 18 KB incompressible TSPU probe
    if let Ok(win) = race_probe(ephemeral_client, candidates, true, stage1_timeout).await {
        return Ok(win);
    }

    // Stage 2: lightweight /api/ping — route is 16 KB capped
    let mut fallback = race_probe(ephemeral_client, candidates, false, stage2_timeout).await?;
    fallback.route_16k_capped = true;
    Ok(fallback)
}

async fn race_probe(
    client: &reqwest::Client,
    candidates: &[MirrorCandidate],
    require_18k_probe: bool,
    timeout: Duration,
) -> CoreResult<MirrorDiscoveryResult> {
    let mut futs = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let cli = client.clone();
        let origin = cand.origin.trim_end_matches('/').to_string();
        let stagger = cand.stagger_ms;
        futs.push(Box::pin(async move {
            if stagger > 0 {
                tokio::time::sleep(Duration::from_millis(stagger)).await;
            }
            let started = Instant::now();
            let path = if require_18k_probe {
                format!("{origin}/api/ping?probe=18k")
            } else {
                format!("{origin}/api/ping")
            };
            let resp = cli
                .get(&path)
                .header("Accept-Encoding", "identity")
                .header("Connection", "close")
                .header("Cache-Control", "no-store")
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| CoreError::Network(format!("{origin}: {e}")))?;

            if !resp.status().is_success() {
                return Err(CoreError::HttpStatus {
                    status: resp.status().as_u16(),
                    body: origin,
                });
            }

            let parsed: PingResponse = resp
                .json()
                .await
                .map_err(|e| CoreError::Serialization(format!("{origin}: {e}")))?;
            if !parsed.ok {
                return Err(CoreError::Network(format!("{origin}: ok=false")));
            }
            if require_18k_probe {
                let pad_len = parsed.pad.as_deref().map_or(0, str::len);
                if pad_len < PROBE_18K_MIN_PAD_LEN {
                    return Err(CoreError::Network(format!(
                        "{origin}: 18k probe pad too short ({pad_len} < {PROBE_18K_MIN_PAD_LEN})"
                    )));
                }
            }

            let latency_ms = started.elapsed().as_millis() as u64;
            let capped = !require_18k_probe || is_port_443_or_cloudflare_url(&origin);
            Ok::<MirrorDiscoveryResult, CoreError>(MirrorDiscoveryResult {
                origin,
                latency_ms,
                route_16k_capped: capped,
                server_name: parsed.server_name,
                fallback_tunnel: parsed.fallback_tunnel,
            })
        }));
    }

    let mut remaining = futs;
    let mut last_err = CoreError::Network("all mirrors failed probe".into());
    while !remaining.is_empty() {
        let (res, _idx, rest) = select_all(remaining).await;
        match res {
            Ok(winner) => return Ok(winner),
            Err(err) => last_err = err,
        }
        remaining = rest;
    }
    Err(last_err)
}
