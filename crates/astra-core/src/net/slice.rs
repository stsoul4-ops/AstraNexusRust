use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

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
/// - Enforces `MAX_SLICED_RESPONSE_BYTES` (25 MB) ceiling, strict contiguous offset/length coverage
///   (zero NUL-fill gaps), percent-encoded `slice_id`, and fail-fast cancellation via `JoinSet`.
/// - Always surfaces errors as `CoreError::SlicedEnvelope` so FFI maps to `FfiError::SliceReassembly`
///   and mobile callers never replay a non-idempotent mutation after partial server delivery.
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
        return Err(CoreError::SlicedEnvelope(format!(
            "sliced response exceeds size limit: {total_bytes} > {MAX_SLICED_RESPONSE_BYTES}"
        )));
    }

    let first_chunk = if envelope.chunk_b64.is_empty() {
        Vec::new()
    } else {
        decode_base64_lenient(&envelope.chunk_b64)
            .map_err(|e| CoreError::SlicedEnvelope(format!("invalid initial slice base64: {e}")))?
    };
    if first_chunk.len() > total_bytes {
        return Err(CoreError::SlicedEnvelope(format!(
            "initial slice chunk ({}) exceeds total_bytes ({total_bytes})",
            first_chunk.len()
        )));
    }

    let start_offset = envelope.next_offset.unwrap_or(first_chunk.len());
    if start_offset != first_chunk.len() {
        return Err(CoreError::SlicedEnvelope(format!(
            "invalid nextOffset ({start_offset}) != initial chunk length ({})",
            first_chunk.len()
        )));
    }

    let mut assembled = vec![0u8; total_bytes];
    assembled[..first_chunk.len()].copy_from_slice(&first_chunk);
    if start_offset == total_bytes {
        return Ok(assembled);
    }

    let step = envelope
        .slice_len
        .unwrap_or(SLICE_REQUEST_LEN)
        .clamp(512, 8_200);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = start_offset;
    while cursor < total_bytes {
        let expected_len = (total_bytes - cursor).min(step);
        ranges.push((cursor, expected_len));
        cursor = cursor.saturating_add(expected_len);
    }

    let sem = Arc::new(Semaphore::new(SLICE_WORKERS));
    let cancel = Arc::new(AtomicBool::new(false));
    let base = origin.trim_end_matches('/').to_string();
    let encoded_slice_id = encode_uri_component(&envelope.slice_id);
    let token_owned = bearer_token.map(ToOwned::to_owned);

    type SliceChunkJoinSet = JoinSet<CoreResult<(usize, usize, usize, Vec<u8>)>>;
    let mut join_set: SliceChunkJoinSet = JoinSet::new();
    let mut next_idx = 0usize;
    let mut total_written = first_chunk.len();

    // Prime up to `SLICE_WORKERS` tasks and dynamically feed the JoinSet so fatal 4xx aborts immediately!
    let spawn_one = |join_set: &mut SliceChunkJoinSet,
                     off: usize,
                     expected_len: usize| {
        let sem_c = sem.clone();
        let cancel_c = cancel.clone();
        let cli = ephemeral_client.clone();
        let url = format!("{base}/api/slice?id={encoded_slice_id}&offset={off}&len={expected_len}");
        let tok = token_owned.clone();
        join_set.spawn(async move {
            let _permit = sem_c
                .acquire_owned()
                .await
                .map_err(|e| CoreError::SlicedEnvelope(format!("slice semaphore closed: {e}")))?;
            if cancel_c.load(Ordering::Acquire) {
                return Err(CoreError::SlicedEnvelope("slice reassembly cancelled".into()));
            }
            let mut last_err = CoreError::SlicedEnvelope("slice fetch failed".into());
            for attempt in 0..4u32 {
                if cancel_c.load(Ordering::Acquire) {
                    return Err(CoreError::SlicedEnvelope("slice reassembly cancelled".into()));
                }
                let mut req = cli
                    .get(&url)
                    .header("Connection", "close")
                    .header("Cache-Control", "no-store")
                    .timeout(request_timeout);
                if let Some(ref t) = tok {
                    req = req.bearer_auth(t);
                }
                let mut retry_delay_ms = 120 * u64::from(attempt + 1);
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        if status == 429 {
                            let ra = resp
                                .headers()
                                .get(reqwest::header::RETRY_AFTER)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .unwrap_or(1)
                                .clamp(1, 15);
                            retry_delay_ms = ra * 1_000;
                            last_err = CoreError::SlicedEnvelope(format!(
                                "slice HTTP 429 at offset {off} (retry-after {ra}s)"
                            ));
                        } else if !(200..300).contains(&status) {
                            let body = resp.text().await.unwrap_or_default();
                            if matches!(status, 400 | 401 | 403 | 404 | 410) {
                                return Err(CoreError::SlicedEnvelope(format!(
                                    "fatal slice HTTP {status} at offset {off}: {body}"
                                )));
                            }
                            last_err = CoreError::SlicedEnvelope(format!(
                                "slice HTTP {status} at offset {off}: {body}"
                            ));
                        } else {
                            match resp.json::<SliceChunkResponse>().await {
                                Ok(parsed) if parsed.ok => {
                                    let bytes = decode_base64_lenient(&parsed.chunk_b64).map_err(
                                        |e| {
                                            CoreError::SlicedEnvelope(format!(
                                                "invalid slice chunk base64 at offset {off}: {e}"
                                            ))
                                        },
                                    )?;
                                    if parsed.offset != off {
                                        return Err(CoreError::SlicedEnvelope(format!(
                                            "slice offset mismatch: expected {off}, got {}",
                                            parsed.offset
                                        )));
                                    }
                                    if bytes.len() != expected_len {
                                        return Err(CoreError::SlicedEnvelope(format!(
                                            "slice length mismatch at offset {off}: expected {expected_len}, got {}",
                                            bytes.len()
                                        )));
                                    }
                                    return Ok((off, expected_len, parsed.total_bytes, bytes));
                                }
                                Ok(_) => {
                                    last_err = CoreError::SlicedEnvelope(format!(
                                        "slice chunk ok=false at offset {off}"
                                    ));
                                }
                                Err(e) => {
                                    last_err = CoreError::SlicedEnvelope(format!(
                                        "slice chunk JSON parse error at offset {off}: {e}"
                                    ));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        last_err = CoreError::SlicedEnvelope(format!(
                            "slice network error at offset {off}: {e}"
                        ));
                    }
                }
                if attempt < 3 && !cancel_c.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
                }
            }
            Err(last_err)
        });
    };

    while next_idx < ranges.len() && join_set.len() < SLICE_WORKERS * 2 {
        let (off, len) = ranges[next_idx];
        next_idx += 1;
        spawn_one(&mut join_set, off, len);
    }

    while let Some(joined) = join_set.join_next().await {
        let res = match joined {
            Ok(inner) => inner,
            Err(e) => Err(CoreError::SlicedEnvelope(format!(
                "slice worker panicked: {e}"
            ))),
        };
        let (off, expected_len, reported_total, bytes) = match res {
            Ok(tuple) => tuple,
            Err(err) => {
                cancel.store(true, Ordering::Release);
                join_set.abort_all();
                return Err(err);
            }
        };
        if reported_total != 0 && reported_total != total_bytes {
            cancel.store(true, Ordering::Release);
            join_set.abort_all();
            return Err(CoreError::SlicedEnvelope(format!(
                "slice total mismatch: {reported_total} != {total_bytes}"
            )));
        }
        let end = off
            .checked_add(expected_len)
            .ok_or_else(|| CoreError::SlicedEnvelope("slice offset overflow".into()))?;
        if end > total_bytes || bytes.len() != expected_len {
            cancel.store(true, Ordering::Release);
            join_set.abort_all();
            return Err(CoreError::SlicedEnvelope(format!(
                "slice chunk [{off}..{end}) invalid for total_bytes ({total_bytes})"
            )));
        }
        assembled[off..end].copy_from_slice(&bytes);
        total_written = total_written.saturating_add(bytes.len());

        if next_idx < ranges.len() {
            let (next_off, next_len) = ranges[next_idx];
            next_idx += 1;
            spawn_one(&mut join_set, next_off, next_len);
        }
    }

    if total_written != total_bytes {
        return Err(CoreError::SlicedEnvelope(format!(
            "incomplete sliced response: wrote {total_written} / {total_bytes} bytes"
        )));
    }
    Ok(assembled)
}

fn encode_uri_component(s: &str) -> String {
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
