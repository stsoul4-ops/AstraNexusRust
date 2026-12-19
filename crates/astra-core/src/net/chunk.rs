use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::config::{
    HEADER_ASTRA_VIEW_ONCE, HEADER_MIME_TYPE, HEADER_TOTAL_SIZE, MAX_UPLOAD_BYTES,
    MEDIA_CHUNK_MAX_BYTES, MEDIA_CHUNK_SIZE_ANTI_TSPU, MEDIA_CHUNK_SIZE_DIRECT,
    MEDIA_DOWNLOAD_WORKERS_ANTI_TSPU, MEDIA_DOWNLOAD_WORKERS_DIRECT, UPLOAD_CHUNK_SIZE_ANTI_TSPU,
    UPLOAD_CHUNK_SIZE_DIRECT, UPLOAD_WORKERS,
};
use crate::error::{CoreError, CoreResult};
use crate::models::NexusAttachment;

#[derive(Debug, Clone)]
pub struct DownloadedMedia {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub used_anti_tspu_stepdown: bool,
}

#[derive(Debug, Clone)]
pub struct ChunkedUploadRequest<'a> {
    pub file_name: &'a str,
    pub mime_type: &'a str,
    pub data: &'a [u8],
    pub view_once: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadInitResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    upload_id: String,
    #[serde(default)]
    chunk_size: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadInitBody<'a> {
    file_name: &'a str,
    file_type: &'a str,
    total_size: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadCompleteBody<'a> {
    upload_id: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadCompleteWrapper {
    #[serde(default)]
    attachment: Option<NexusAttachment>,
    #[serde(flatten)]
    direct: NexusAttachment,
}

/// Downloads a file via `GET /api/media/chunk?path=...&offset=...&len=...`.
/// Starts at 128 KB with keep-alive pooling on uncapped direct routes, and automatically steps
/// down to 9.8 KB on ephemeral `Connection: close` sockets when TSPU truncation/timeout occurs.
#[allow(clippy::too_many_arguments)]
pub async fn download_media_chunked(
    pooled_client: &reqwest::Client,
    ephemeral_client: &reqwest::Client,
    origin: &str,
    bearer_token: Option<&str>,
    upload_rel_path: &str,
    preview: bool,
    force_anti_tspu: bool,
    request_timeout: Duration,
) -> CoreResult<DownloadedMedia> {
    let clean_path = upload_rel_path.trim();
    if !clean_path.starts_with("/uploads/") && !clean_path.starts_with("/downloads/") {
        return Err(CoreError::InvalidArgument(format!(
            "media chunk path must start with /uploads/ or /downloads/: {clean_path}"
        )));
    }

    let mut anti_tspu = force_anti_tspu;
    let mut chunk_size = if anti_tspu {
        MEDIA_CHUNK_SIZE_ANTI_TSPU
    } else {
        MEDIA_CHUNK_SIZE_DIRECT
    };

    // Probe chunk 0 to discover X-Total-Size and X-Mime-Type (with automatic step-down to 9.8 KB).
    let (first_bytes, total_size, mime_type) = loop {
        let cli = if anti_tspu {
            ephemeral_client
        } else {
            pooled_client
        };
        match fetch_single_media_chunk(
            cli,
            origin,
            bearer_token,
            clean_path,
            0,
            chunk_size,
            preview,
            anti_tspu,
            request_timeout,
        )
        .await
        {
            Ok(res) => break res,
            Err(CoreError::HttpStatus { status, body })
                if matches!(status, 401 | 403 | 404 | 410) =>
            {
                return Err(CoreError::HttpStatus { status, body });
            }
            Err(_) if !anti_tspu => {
                anti_tspu = true;
                chunk_size = MEDIA_CHUNK_SIZE_ANTI_TSPU;
            }
            Err(err) => return Err(err),
        }
    };

    if total_size > MEDIA_CHUNK_MAX_BYTES {
        return Err(CoreError::SizeLimitExceeded {
            actual: total_size,
            limit: MEDIA_CHUNK_MAX_BYTES,
        });
    }
    if total_size == 0 || first_bytes.len() >= total_size {
        return Ok(DownloadedMedia {
            bytes: first_bytes[..total_size.min(first_bytes.len())].to_vec(),
            mime_type,
            used_anti_tspu_stepdown: anti_tspu,
        });
    }

    let mut buffer = vec![0u8; total_size];
    buffer[..first_bytes.len()].copy_from_slice(&first_bytes);

    let step_down_flag = Arc::new(AtomicBool::new(anti_tspu));
    let next_offset = Arc::new(AtomicUsize::new(first_bytes.len()));
    let workers = if anti_tspu {
        MEDIA_DOWNLOAD_WORKERS_ANTI_TSPU
    } else {
        MEDIA_DOWNLOAD_WORKERS_DIRECT
    };

    let shared_buf = Arc::new(tokio::sync::Mutex::new(buffer));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut join_set: JoinSet<CoreResult<()>> = JoinSet::new();

    for _ in 0..workers {
        let p_cli = pooled_client.clone();
        let e_cli = ephemeral_client.clone();
        let orig = origin.to_string();
        let tok = bearer_token.map(ToOwned::to_owned);
        let rel = clean_path.to_string();
        let flag = step_down_flag.clone();
        let cursor = next_offset.clone();
        let out_buf = shared_buf.clone();
        let cancel_c = cancel.clone();

        join_set.spawn(async move {
            loop {
                if cancel_c.load(Ordering::Acquire) {
                    break;
                }
                let use_small = flag.load(Ordering::Acquire);
                let req_len = if use_small {
                    MEDIA_CHUNK_SIZE_ANTI_TSPU
                } else {
                    MEDIA_CHUNK_SIZE_DIRECT
                };
                let off = cursor.fetch_add(req_len, Ordering::SeqCst);
                if off >= total_size {
                    break;
                }
                let expected = req_len.min(total_size - off);
                let mut filled = 0usize;

                while filled < expected {
                    if cancel_c.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let mut got = None;
                    let mut last_err = CoreError::Network("chunk retry exhausted".into());
                    for attempt in 0..5u32 {
                        if cancel_c.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let cur_small = flag.load(Ordering::Acquire);
                        let sub_len = if cur_small {
                            MEDIA_CHUNK_SIZE_ANTI_TSPU.min(expected - filled)
                        } else {
                            expected - filled
                        };
                        let c = if cur_small { &e_cli } else { &p_cli };
                        match fetch_single_media_chunk(
                            c,
                            &orig,
                            tok.as_deref(),
                            &rel,
                            off + filled,
                            sub_len,
                            preview,
                            cur_small,
                            request_timeout,
                        )
                        .await
                        {
                            Ok((bytes, _, _)) if !bytes.is_empty() => {
                                got = Some(bytes);
                                break;
                            }
                            Ok(_) => {
                                last_err = CoreError::Network("empty media chunk".into());
                            }
                            Err(CoreError::HttpStatus { status, body })
                                if matches!(status, 401 | 403 | 404 | 410) =>
                            {
                                return Err(CoreError::HttpStatus { status, body });
                            }
                            Err(CoreError::RateLimited {
                                retry_after_secs,
                                body,
                            }) => {
                                let wait_s = retry_after_secs.unwrap_or(2).clamp(1, 15);
                                tokio::time::sleep(Duration::from_secs(wait_s)).await;
                                last_err = CoreError::RateLimited {
                                    retry_after_secs,
                                    body,
                                };
                                continue;
                            }
                            Err(err) => {
                                flag.store(true, Ordering::Release);
                                last_err = err;
                            }
                        }
                        if attempt < 4 && !cancel_c.load(Ordering::Acquire) {
                            tokio::time::sleep(Duration::from_millis(120 * u64::from(attempt + 1)))
                                .await;
                        }
                    }
                    let chunk = got.ok_or(last_err)?;
                    let write_len = chunk.len().min(expected - filled);
                    {
                        let mut guard = out_buf.lock().await;
                        guard[off + filled..off + filled + write_len]
                            .copy_from_slice(&chunk[..write_len]);
                    }
                    filled += write_len;
                }
            }
            Ok::<(), CoreError>(())
        });
    }

    while let Some(joined) = join_set.join_next().await {
        let res = match joined {
            Ok(inner) => inner,
            Err(e) => Err(CoreError::Network(format!("download worker panicked: {e}"))),
        };
        if let Err(err) = res {
            cancel.store(true, Ordering::Release);
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
            return Err(err);
        }
    }

    let final_bytes = Arc::try_unwrap(shared_buf)
        .map_err(|_| CoreError::Network("download buffer still shared".into()))?
        .into_inner();

    Ok(DownloadedMedia {
        bytes: final_bytes,
        mime_type,
        used_anti_tspu_stepdown: step_down_flag.load(Ordering::Relaxed),
    })
}

fn build_media_chunk_url(
    origin: &str,
    rel_path: &str,
    offset: usize,
    len: usize,
    preview: bool,
    use_close: bool,
) -> CoreResult<url::Url> {
    let base = origin.trim_end_matches('/');
    let mut url = url::Url::parse(&format!("{base}/api/media/chunk"))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("path", rel_path);
        qp.append_pair("offset", &offset.to_string());
        qp.append_pair("len", &len.to_string());
        if use_close {
            qp.append_pair("close", "1");
        }
        if preview {
            qp.append_pair("preview", "1");
        }
    }
    Ok(url)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_single_media_chunk(
    client: &reqwest::Client,
    origin: &str,
    bearer_token: Option<&str>,
    rel_path: &str,
    offset: usize,
    len: usize,
    preview: bool,
    use_close: bool,
    timeout: Duration,
) -> CoreResult<(Vec<u8>, usize, String)> {
    let url = build_media_chunk_url(origin, rel_path, offset, len, preview, use_close)?;

    let mut req = client.get(url).timeout(timeout);
    if use_close {
        req = req.header("Connection", "close");
    }
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }

    let resp = req.send().await?;
    let status = resp.status();
    if status.as_u16() == 429 {
        let ra = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|s| s.clamp(1, 300));
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::RateLimited {
            retry_after_secs: ra,
            body,
        });
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            body,
        });
    }

    let total_size = resp
        .headers()
        .get(HEADER_TOTAL_SIZE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let content_type_hdr = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = resp
        .headers()
        .get(HEADER_MIME_TYPE)
        .or_else(|| resp.headers().get(reqwest::header::CONTENT_TYPE))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let bytes = resp.bytes().await?.to_vec();
    // Reject captive-portal / proxy HTML pages masquerading as HTTP 200 media chunks.
    if total_size == 0
        && !rel_path.to_ascii_lowercase().ends_with(".html")
        && !rel_path.to_ascii_lowercase().ends_with(".htm")
        && (content_type_hdr.starts_with("text/html") || looks_like_html_page(&bytes))
    {
        return Err(CoreError::Network(
            "captive-portal HTML received instead of media chunk".into(),
        ));
    }
    let effective_total = if total_size > 0 {
        total_size
    } else {
        offset + bytes.len()
    };
    Ok((bytes, effective_total, mime))
}

/// Uploads a binary attachment via `/api/chat/upload/init` -> 4-worker `/api/chat/upload/chunk`
/// (256 KB direct, automatic step-down to **9.2 KB** with `Connection: close` under 16 KB TSPU)
/// -> `/api/chat/upload/complete`, forwarding `X-Astra-View-Once: 1` when `req.view_once` is set.
pub async fn upload_attachment_chunked(
    pooled_client: &reqwest::Client,
    ephemeral_client: &reqwest::Client,
    origin: &str,
    bearer_token: &str,
    req: ChunkedUploadRequest<'_>,
    force_anti_tspu: bool,
    request_timeout: Duration,
) -> CoreResult<NexusAttachment> {
    let total_size = req.data.len();
    if total_size == 0 {
        return Err(CoreError::InvalidArgument(
            "cannot upload empty file".into(),
        ));
    }
    if total_size > MAX_UPLOAD_BYTES {
        return Err(CoreError::SizeLimitExceeded {
            actual: total_size,
            limit: MAX_UPLOAD_BYTES,
        });
    }

    let base = origin.trim_end_matches('/');
    let init_cli = if force_anti_tspu {
        ephemeral_client
    } else {
        pooled_client
    };

    let mut init_req = init_cli
        .post(format!("{base}/api/chat/upload/init"))
        .bearer_auth(bearer_token)
        .header("Connection", "close")
        .json(&UploadInitBody {
            file_name: req.file_name,
            file_type: req.mime_type,
            total_size,
        })
        .timeout(request_timeout);
    if req.view_once {
        init_req = init_req.header(HEADER_ASTRA_VIEW_ONCE, "1");
    }

    let init_resp = init_req.send().await?;
    if !init_resp.status().is_success() {
        let status = init_resp.status().as_u16();
        let body = init_resp.text().await.unwrap_or_default();
        return Err(CoreError::HttpStatus { status, body });
    }
    let init_json: UploadInitResponse = init_resp.json().await?;
    if !init_json.ok || init_json.upload_id.is_empty() {
        return Err(CoreError::Network("upload init failed".into()));
    }
    let upload_id = init_json.upload_id;

    let server_hint = init_json
        .chunk_size
        .unwrap_or(UPLOAD_CHUNK_SIZE_DIRECT)
        .clamp(UPLOAD_CHUNK_SIZE_ANTI_TSPU, UPLOAD_CHUNK_SIZE_DIRECT);

    let step_down_flag = Arc::new(AtomicBool::new(force_anti_tspu));
    let data_arc: Arc<[u8]> = Arc::from(req.data);
    let cursor = Arc::new(AtomicUsize::new(0));
    let sem = Arc::new(Semaphore::new(UPLOAD_WORKERS));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut join_set: JoinSet<CoreResult<()>> = JoinSet::new();

    for _ in 0..UPLOAD_WORKERS {
        let p_cli = pooled_client.clone();
        let e_cli = ephemeral_client.clone();
        let base_owned = base.to_string();
        let tok = bearer_token.to_string();
        let upl_id = upload_id.clone();
        let bytes_ref = data_arc.clone();
        let flag = step_down_flag.clone();
        let off_cursor = cursor.clone();
        let permit_sem = sem.clone();
        let cancel_c = cancel.clone();

        join_set.spawn(async move {
            let _permit = permit_sem
                .acquire_owned()
                .await
                .map_err(|e| CoreError::Network(e.to_string()))?;

            loop {
                if cancel_c.load(Ordering::Acquire) {
                    break;
                }
                let use_small = flag.load(Ordering::Acquire);
                let chunk_len = if use_small {
                    UPLOAD_CHUNK_SIZE_ANTI_TSPU
                } else {
                    server_hint
                };
                let start = off_cursor.fetch_add(chunk_len, Ordering::SeqCst);
                if start >= total_size {
                    break;
                }
                let end = (start + chunk_len).min(total_size);
                let mut pos = start;

                while pos < end {
                    if cancel_c.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let encoded_upl = encode_query_component(&upl_id);
                    let url = format!(
                        "{base_owned}/api/chat/upload/chunk?uploadId={encoded_upl}&offset={pos}"
                    );

                    let mut sent_len: Option<usize> = None;
                    let mut last_err = CoreError::Network("upload chunk failed".into());
                    for attempt in 0..5u32 {
                        if cancel_c.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let cur_small = flag.load(Ordering::Acquire);
                        let sub_len = if cur_small {
                            UPLOAD_CHUNK_SIZE_ANTI_TSPU.min(end - pos)
                        } else {
                            end - pos
                        };
                        let cli = if cur_small { &e_cli } else { &p_cli };
                        let slice = bytes_ref[pos..pos + sub_len].to_vec();
                        let send_res = cli
                            .post(&url)
                            .bearer_auth(&tok)
                            .header("Content-Type", "application/octet-stream")
                            .header("Connection", "close")
                            .body(slice)
                            .timeout(request_timeout)
                            .send()
                            .await;
                        match send_res {
                            Ok(resp) if resp.status().is_success() => {
                                sent_len = Some(sub_len);
                                break;
                            }
                            Ok(resp) => {
                                let status = resp.status().as_u16();
                                let ra = resp
                                    .headers()
                                    .get(reqwest::header::RETRY_AFTER)
                                    .and_then(|v| v.to_str().ok())
                                    .and_then(|s| s.trim().parse::<u64>().ok())
                                    .map(|s| s.clamp(1, 15));
                                let body = resp.text().await.unwrap_or_default();
                                if matches!(status, 401 | 403 | 404 | 413) {
                                    return Err(CoreError::HttpStatus { status, body });
                                }
                                if status == 429 {
                                    let wait_s = ra.unwrap_or(2);
                                    tokio::time::sleep(Duration::from_secs(wait_s)).await;
                                    last_err = CoreError::RateLimited {
                                        retry_after_secs: ra,
                                        body,
                                    };
                                    continue;
                                }
                                flag.store(true, Ordering::Release);
                                last_err = CoreError::HttpStatus { status, body };
                            }
                            Err(err) => {
                                flag.store(true, Ordering::Release);
                                last_err = CoreError::from(err);
                            }
                        }
                        if attempt < 4 && !cancel_c.load(Ordering::Acquire) {
                            tokio::time::sleep(Duration::from_millis(120 * u64::from(attempt + 1)))
                                .await;
                        }
                    }

                    let Some(advanced) = sent_len else {
                        return Err(last_err);
                    };
                    pos += advanced;
                }
            }
            Ok::<(), CoreError>(())
        });
    }

    while let Some(joined) = join_set.join_next().await {
        let res = match joined {
            Ok(inner) => inner,
            Err(e) => Err(CoreError::Network(format!("upload worker panicked: {e}"))),
        };
        if let Err(err) = res {
            cancel.store(true, Ordering::Release);
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
            return Err(err);
        }
    }

    let complete_cli = if step_down_flag.load(Ordering::Relaxed) {
        ephemeral_client
    } else {
        pooled_client
    };
    let mut comp_req = complete_cli
        .post(format!("{base}/api/chat/upload/complete"))
        .bearer_auth(bearer_token)
        .header("Connection", "close")
        .json(&UploadCompleteBody {
            upload_id: &upload_id,
        })
        .timeout(request_timeout);
    if req.view_once {
        comp_req = comp_req.header(HEADER_ASTRA_VIEW_ONCE, "1");
    }

    let comp_resp = comp_req.send().await?;
    if !comp_resp.status().is_success() {
        let status = comp_resp.status().as_u16();
        let body = comp_resp.text().await.unwrap_or_default();
        return Err(CoreError::HttpStatus { status, body });
    }
    let wrapper: UploadCompleteWrapper = comp_resp.json().await?;
    let att = wrapper.attachment.unwrap_or(wrapper.direct);
    if att.url.trim().is_empty() {
        return Err(CoreError::Protocol(
            "upload complete response missing attachment url".into(),
        ));
    }
    Ok(att)
}

fn looks_like_html_page(bytes: &[u8]) -> bool {
    let prefix = std::str::from_utf8(&bytes[..bytes.len().min(256)])
        .unwrap_or("")
        .trim_start()
        .to_ascii_lowercase();
    prefix.starts_with("<!doctype html") || prefix.starts_with("<html")
}

fn encode_query_component(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_chunk_url_omits_close_for_keepalive_and_keeps_preview_flag() {
        let keepalive_url = build_media_chunk_url(
            "https://arlekin.com.ru:8443/",
            "/uploads/gifcache/test.gif",
            0,
            131_072,
            true,
            false,
        )
        .expect("url");
        let query = keepalive_url.query().unwrap_or("");
        assert!(!query.contains("close=1"), "keepalive query={query}");
        assert!(query.contains("preview=1"), "preview query={query}");

        let anti_tspu_url = build_media_chunk_url(
            "https://www.arlekin.com.ru",
            "/uploads/gifcache/test.gif",
            9_800,
            9_800,
            false,
            true,
        )
        .expect("url");
        let anti_q = anti_tspu_url.query().unwrap_or("");
        assert!(anti_q.contains("close=1"), "anti_tspu query={anti_q}");
        assert!(!anti_q.contains("preview=1"), "anti_tspu query={anti_q}");
    }
}
