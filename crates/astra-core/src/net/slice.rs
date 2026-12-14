use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::config::{MAX_SLICED_RESPONSE_BYTES, SLICE_REQUEST_LEN, SLICE_WORKERS};
use crate::crypto::e2ee::decode_base64_lenient;
use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlicedEnvelope {
    #[serde(rename = "__astraSliced")]
    pub astra_sliced: bool,
    pub slice_id: String,
    pub total_bytes: usize,
    #[serde(default)]
    pub slice_len: Option<usize>,
    #[serde(default)]
    pub next_offset: Option<usize>,
    #[serde(default)]
    pub chunk_b64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SliceChunkResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    total_bytes: usize,
    #[serde(default)]
    chunk_b64: String,
}

/// Attempts to parse a JSON body as an Astra Nexus anti-TSPU sliced envelope (`{"__astraSliced":true,...}`).
pub fn try_parse_sliced_envelope(body: &[u8]) -> Option<SlicedEnvelope> {
    if body.len() > 32 * 1024 {
        return None;
    }
    let env: SlicedEnvelope = serde_json::from_slice(body).ok()?;
    if env.astra_sliced && !env.slice_id.is_empty() {
        Some(env)
    } else {
        None
    }
}

/// Reassembles a sliced JSON response using up to `SLICE_WORKERS` (4) parallel ephemeral
/// `GET /api/slice?id=<id>&offset=<off>&len=7800` requests.
///
/// Security & Anti-TSPU invariants (matching `server.js` + Windows/Apple/Android):
/// - Sends the **exact same** `Authorization: Bearer` header (server validates `SHA256(token)`).
/// - **NEVER** sends `X-Astra-Slice` on `/api/slice` requests (prevents recursive slicing).
/// - Uses `Connection: close` ephemeral sockets so every single response stays safely under 16 KB.
/// - Enforces `MAX_SLICED_RESPONSE_BYTES` (25 MB) ceiling and verifies exact assembled length `== total_bytes`.
pub async fn reassemble_sliced_response(
    ephemeral_client: &reqwest::Client,
    origin: &str,
    bearer_token: Option<&str>,
    envelope: SlicedEnvelope,
    request_timeout: Duration,
) -> CoreResult<Vec<u8>> {
    let total_bytes = envelope.total_bytes;
    if total_bytes == 0 {
        return Ok(Vec::new());
    }
    if total_bytes > MAX_SLICED_RESPONSE_BYTES {
        return Err(CoreError::SizeLimitExceeded {
            actual: total_bytes,
            limit: MAX_SLICED_RESPONSE_BYTES,
        });
    }

    let first_chunk = if envelope.chunk_b64.is_empty() {
        Vec::new()
    } else {
        decode_base64_lenient(&envelope.chunk_b64)?
    };
    if first_chunk.len() > total_bytes {
        return Err(CoreError::SlicedEnvelope(format!(
            "initial slice chunk ({}) exceeds total_bytes ({total_bytes})",
            first_chunk.len()
        )));
    }

    let mut assembled = vec![0u8; total_bytes];
    assembled[..first_chunk.len()].copy_from_slice(&first_chunk);

    let start_offset = envelope.next_offset.unwrap_or(first_chunk.len());
    if start_offset >= total_bytes {
        return Ok(assembled);
    }

    let step = envelope
        .slice_len
        .unwrap_or(SLICE_REQUEST_LEN)
        .clamp(512, 8_200);
    let mut offsets = Vec::new();
    let mut cursor = start_offset;
    while cursor < total_bytes {
        offsets.push(cursor);
        cursor = cursor.saturating_add(step);
    }

    let sem = Arc::new(Semaphore::new(SLICE_WORKERS));
    let base = origin.trim_end_matches('/').to_string();
    let slice_id = envelope.slice_id;
    let token_owned = bearer_token.map(ToOwned::to_owned);

    let mut handles = Vec::with_capacity(offsets.len());
    for off in offsets {
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| CoreError::Network(e.to_string()))?;
        let cli = ephemeral_client.clone();
        let url = format!("{base}/api/slice?id={slice_id}&offset={off}&len={step}");
        let tok = token_owned.clone();

        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let mut last_err = CoreError::SlicedEnvelope("slice fetch failed".into());
            for attempt in 0..4u32 {
                let mut req = cli
                    .get(&url)
                    .header("Connection", "close")
                    .header("Cache-Control", "no-store")
                    .timeout(request_timeout);
                if let Some(ref t) = tok {
                    req = req.bearer_auth(t);
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        if !status.is_success() {
                            let body = resp.text().await.unwrap_or_default();
                            if status.as_u16() == 403 || status.as_u16() == 404 {
                                return Err(CoreError::HttpStatus {
                                    status: status.as_u16(),
                                    body,
                                });
                            }
                            last_err = CoreError::HttpStatus {
                                status: status.as_u16(),
                                body,
                            };
                        } else {
                            match resp.json::<SliceChunkResponse>().await {
                                Ok(parsed) if parsed.ok => {
                                    let bytes = decode_base64_lenient(&parsed.chunk_b64)?;
                                    return Ok((parsed.offset, parsed.total_bytes, bytes));
                                }
                                Ok(_) => {
                                    last_err =
                                        CoreError::SlicedEnvelope("slice chunk ok=false".into());
                                }
                                Err(e) => {
                                    last_err = CoreError::Serialization(e.to_string());
                                }
                            }
                        }
                    }
                    Err(e) => {
                        last_err = CoreError::Network(e.to_string());
                    }
                }
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(120 * u64::from(attempt + 1))).await;
                }
            }
            Err(last_err)
        }));
    }

    let mut received_end = first_chunk.len();
    for handle in handles {
        let (off, reported_total, bytes) = handle
            .await
            .map_err(|e| CoreError::Network(format!("slice worker panicked: {e}")))??;
        if reported_total != 0 && reported_total != total_bytes {
            return Err(CoreError::SlicedEnvelope(format!(
                "slice total mismatch: {reported_total} != {total_bytes}"
            )));
        }
        let end = off
            .checked_add(bytes.len())
            .ok_or_else(|| CoreError::SlicedEnvelope("slice offset overflow".into()))?;
        if end > total_bytes {
            return Err(CoreError::SlicedEnvelope(format!(
                "slice chunk [{off}..{end}) exceeds total_bytes ({total_bytes})"
            )));
        }
        assembled[off..end].copy_from_slice(&bytes);
        if end > received_end {
            received_end = end;
        }
    }

    if received_end != total_bytes {
        return Err(CoreError::SlicedEnvelope(format!(
            "incomplete sliced response: got {received_end} / {total_bytes} bytes"
        )));
    }
    Ok(assembled)
}
