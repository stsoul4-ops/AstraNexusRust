use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{
    DEFAULT_USER_AGENT, HEADER_ASTRA_SLICE, is_port_443_or_cloudflare_url,
    is_trusted_static_backend_host,
};
use crate::error::{CoreError, CoreResult};
use crate::models::{
    AppVersionsManifest, AuthLoginRequest, AuthResponse, BackgroundSyncPayload,
    InitialDataResponse, LivekitTokenResponse, MessagesPage, NexusAttachment, NexusMessage,
    NexusPoll, NexusUser, QrInitResponse, QrPollResponse, QrPollStatus, SendMessageRequest,
    VerifySessionResponse, ViewOnceConsumeResponse,
};
use crate::net::chunk::{
    ChunkedUploadRequest, DownloadedMedia, download_media_chunked, upload_attachment_chunked,
};
use crate::net::mirrors::{
    MirrorCandidate, MirrorDiscoveryResult, default_mirror_candidates, discover_best_mirror,
};
use crate::net::slice::{reassemble_sliced_response, try_parse_sliced_envelope};
use crate::net::tls::build_astra_tls_config;

#[derive(Debug, Clone)]
struct TransportState {
    active_origin: String,
    bearer_token: Option<String>,
    route_16k_capped: bool,
    dynamic_tunnel_origin: Option<String>,
}

/// Core Anti-TSPU HTTP client maintaining dual `reqwest` pools:
/// - `pooled`: keep-alive HTTP/1.1+HTTP/2 client for fast alt-TLS ports (`:8443/:2053/:9443`).
/// - `ephemeral`: zero-pool (`pool_max_idle_per_host(0)`, HTTP/1.1) client for `Connection: close`
///   anti-TSPU slicing, 9.2 KB/9.8 KB chunked transfers, and Engine.IO HTTP polling.
#[derive(Clone)]
pub struct AstraHttpClient {
    pooled: reqwest::Client,
    ephemeral: reqwest::Client,
    state: Arc<RwLock<TransportState>>,
    timeout: Duration,
}

impl AstraHttpClient {
    pub fn new(initial_origin: impl Into<String>) -> CoreResult<Self> {
        let tls_cfg = build_astra_tls_config(true)?;
        let pooled = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .use_preconfigured_tls(tls_cfg.clone())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .build()?;

        let ephemeral = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .use_preconfigured_tls(tls_cfg)
            .pool_max_idle_per_host(0)
            .http1_only()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .build()?;

        let origin = initial_origin.into().trim_end_matches('/').to_string();
        let capped = is_port_443_or_cloudflare_url(&origin);
        Ok(Self {
            pooled,
            ephemeral,
            state: Arc::new(RwLock::new(TransportState {
                active_origin: origin,
                bearer_token: None,
                route_16k_capped: capped,
                dynamic_tunnel_origin: None,
            })),
            timeout: Duration::from_secs(15),
        })
    }

    pub fn pooled_client(&self) -> &reqwest::Client {
        &self.pooled
    }

    pub fn ephemeral_client(&self) -> &reqwest::Client {
        &self.ephemeral
    }

    pub fn active_origin(&self) -> String {
        self.state.read().active_origin.clone()
    }

    pub fn set_active_origin(&self, origin: impl Into<String>) {
        let clean = origin.into().trim_end_matches('/').to_string();
        let mut st = self.state.write();
        st.active_origin = clean;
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

    /// Runs the 2-stage `?probe=18k` -> `/api/ping` mirror race and latches the winning origin
    /// and `route_16k_capped` flag into transport state.
    pub async fn discover_and_select_mirror(
        &self,
        custom_candidates: Option<&[MirrorCandidate]>,
    ) -> CoreResult<MirrorDiscoveryResult> {
        let dynamic = self.state.read().dynamic_tunnel_origin.clone();
        let default_list = default_mirror_candidates(dynamic.as_deref());
        let list = custom_candidates.unwrap_or(&default_list);

        let res = discover_best_mirror(
            &self.ephemeral,
            list,
            Duration::from_millis(3_800),
            Duration::from_millis(4_500),
        )
        .await?;

        {
            let mut st = self.state.write();
            st.active_origin = res.origin.clone();
            st.route_16k_capped = res.route_16k_capped;
            if let Some(ref tun) = res.fallback_tunnel {
                st.dynamic_tunnel_origin = Some(tun.clone());
            }
        }
        Ok(res)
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
    ) -> CoreResult<(u16, Vec<u8>, String, bool)> {
        let parsed = Method::from_bytes(method.trim().to_ascii_uppercase().as_bytes())
            .map_err(|_| CoreError::InvalidArgument(format!("invalid HTTP method: {method}")))?;
        self.request_raw(parsed, path, body_json, include_auth, extra_headers)
            .await
    }

    /// Low-level Anti-TSPU HTTP request that returns `(status, body_bytes, active_origin, via_slice)`
    /// without converting 4xx/5xx into `CoreError::HttpStatus`, allowing FFI/mobile callers to
    /// inspect exact backend error payloads and distinguish JSON 401/403 from HTML captive portals.
    pub async fn request_raw(
        &self,
        method: Method,
        path: &str,
        body_json: Option<&str>,
        include_auth: bool,
        extra_headers: &[(String, String)],
    ) -> CoreResult<(u16, Vec<u8>, String, bool)> {
        let (origin, token, use_anti_tspu) = {
            let st = self.state.read();
            (
                st.active_origin.clone(),
                st.bearer_token.clone(),
                st.route_16k_capped || is_port_443_or_cloudflare_url(&st.active_origin),
            )
        };
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            let rel = if path.starts_with('/') {
                path.to_string()
            } else {
                format!("/{path}")
            };
            format!("{origin}{rel}")
        };

        let client = if use_anti_tspu {
            &self.ephemeral
        } else {
            &self.pooled
        };

        let mut req = client.request(method, &url).timeout(self.timeout);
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

        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await?.to_vec();
        if (200..300).contains(&status)
            && let Some(envelope) = try_parse_sliced_envelope(&bytes)
        {
            let reassembled = reassemble_sliced_response(
                &self.ephemeral,
                &origin,
                if include_auth { token.as_deref() } else { None },
                envelope,
                self.timeout,
            )
            .await?;
            return Ok((status, reassembled, origin, true));
        }
        Ok((status, bytes, origin, false))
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

    pub async fn request_bytes<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> CoreResult<Vec<u8>> {
        let (origin, token, use_anti_tspu) = {
            let st = self.state.read();
            (
                st.active_origin.clone(),
                st.bearer_token.clone(),
                st.route_16k_capped || is_port_443_or_cloudflare_url(&st.active_origin),
            )
        };
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            let rel = if path.starts_with('/') {
                path.to_string()
            } else {
                format!("/{path}")
            };
            format!("{origin}{rel}")
        };

        let client = if use_anti_tspu {
            &self.ephemeral
        } else {
            &self.pooled
        };

        let mut req = client.request(method, &url).timeout(self.timeout);
        if let Some(ref tok) = token {
            req = req.bearer_auth(tok);
        }
        if use_anti_tspu {
            req = req
                .header(HEADER_ASTRA_SLICE, "1")
                .header("Connection", "close");
        }
        if let Some(b) = body {
            req = req.json(b);
        }

        let resp = req.send().await?;
        let status = resp.status();
        if status.as_u16() == 401 {
            return Err(CoreError::Unauthorized);
        }
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            if status.as_u16() == 403 && err_text.contains("заблокирован") {
                return Err(CoreError::Banned(err_text));
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body: err_text,
            });
        }

        let bytes = resp.bytes().await?.to_vec();
        if let Some(envelope) = try_parse_sliced_envelope(&bytes) {
            return reassemble_sliced_response(
                &self.ephemeral,
                &origin,
                token.as_deref(),
                envelope,
                self.timeout,
            )
            .await;
        }
        Ok(bytes)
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
            &self.ephemeral
        } else {
            &self.pooled
        };

        // Fast-path `/api/auth/2fa/verify-login` when `temp_token` + `totp_code` are both supplied
        // (matching Android `AstraApiClient.loginWith2faSupport`), falling back to `/api/auth/login` on 404.
        if let (Some(temp_tok), Some(code)) = (
            req.temp_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            req.totp_code
                .as_deref()
                .or(req.code.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            let verify_url = format!("{origin}/api/auth/2fa/verify-login");
            let verify_body = json!({
                "tempToken": temp_tok,
                "code": code,
                "totp": code,
                "totpCode": code,
            });
            let mut vb = client
                .post(&verify_url)
                .json(&verify_body)
                .timeout(self.timeout);
            if use_anti_tspu {
                vb = vb.header("Connection", "close");
            }
            if let Ok(vresp) = vb.send().await {
                let vstatus = vresp.status();
                if vstatus.as_u16() != 404 {
                    let vbytes = vresp.bytes().await?.to_vec();
                    if let Ok(parsed) = serde_json::from_slice::<AuthResponse>(&vbytes) {
                        if vstatus.is_success() {
                            if let Some(ref tok) = parsed.token {
                                self.set_bearer_token(Some(tok.clone()));
                            }
                            return Ok(parsed);
                        }
                        if parsed.requires_2fa.unwrap_or(false) {
                            return Ok(parsed);
                        }
                        if let Some(err) = parsed.error {
                            return Err(CoreError::HttpStatus {
                                status: vstatus.as_u16(),
                                body: err,
                            });
                        }
                    }
                    return Err(CoreError::HttpStatus {
                        status: vstatus.as_u16(),
                        body: String::from_utf8_lossy(&vbytes).to_string(),
                    });
                }
            }
        }

        let url = format!("{origin}/api/auth/login");
        let mut builder = client.post(&url).json(req).timeout(self.timeout);
        if use_anti_tspu {
            builder = builder.header("Connection", "close");
        }
        let resp = builder.send().await?;
        let status = resp.status();
        let bytes = resp.bytes().await?.to_vec();

        if let Ok(parsed) = serde_json::from_slice::<AuthResponse>(&bytes) {
            if status.is_success() {
                if let Some(ref tok) = parsed.token {
                    self.set_bearer_token(Some(tok.clone()));
                }
                return Ok(parsed);
            }
            if parsed.requires_2fa.unwrap_or(false) {
                return Ok(parsed);
            }
            if status.as_u16() == 403
                && parsed
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("заблокирован"))
            {
                return Err(CoreError::Banned(parsed.error.unwrap_or_default()));
            }
            if let Some(err) = parsed.error {
                return Err(CoreError::HttpStatus {
                    status: status.as_u16(),
                    body: err,
                });
            }
        }

        if status.as_u16() == 401 {
            return Err(CoreError::Unauthorized);
        }
        Err(CoreError::HttpStatus {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&bytes).to_string(),
        })
    }

    pub async fn register(
        &self,
        display_name: &str,
        username: &str,
        password: &str,
        avatar: &str,
    ) -> CoreResult<AuthResponse> {
        let body = json!({
            "displayName": display_name.trim(),
            "username": username.trim().to_ascii_lowercase(),
            "password": password,
            "avatar": avatar,
        });
        let (status, bytes, _, _) = self
            .request_raw(
                Method::POST,
                "/api/auth/register",
                Some(&body.to_string()),
                false,
                &[],
            )
            .await?;
        if let Ok(parsed) = serde_json::from_slice::<AuthResponse>(&bytes) {
            if (200..300).contains(&status)
                && parsed.token.as_deref().is_some_and(|t| !t.is_empty())
            {
                if let Some(ref tok) = parsed.token {
                    self.set_bearer_token(Some(tok.clone()));
                }
                return Ok(parsed);
            }
            if let Some(err) = parsed.error {
                return Err(CoreError::HttpStatus { status, body: err });
            }
        }
        Err(CoreError::HttpStatus {
            status,
            body: String::from_utf8_lossy(&bytes).to_string(),
        })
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
        let origin = self.active_origin();
        let clean_id = qr_id.trim();
        let clean_secret = secret.trim();
        let url = if !clean_secret.is_empty() {
            format!(
                "{origin}/api/auth/qr/poll?qrId={}&secret={}",
                urlencoding_component(clean_id),
                urlencoding_component(clean_secret)
            )
        } else {
            format!(
                "{origin}/api/auth/qr/status?token={}",
                urlencoding_component(clean_id)
            )
        };
        let resp = self
            .ephemeral
            .get(&url)
            .header("Accept", "application/json")
            .header("Connection", "close")
            .header("Cache-Control", "no-store")
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 404 || status == 410 {
            return Ok(QrPollResponse {
                status: QrPollStatus::Expired,
                token: None,
                user: None,
            });
        }
        if !resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status,
                body: resp.text().await.unwrap_or_default(),
            });
        }
        let val: Value = resp.json().await?;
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

    pub async fn approve_qr_login(&self, raw_qr_input: &str) -> CoreResult<String> {
        let trimmed = raw_qr_input.trim();
        let stripped = trimmed
            .strip_prefix("astra-qr:")
            .or_else(|| trimmed.strip_prefix("astranexus://qr/"))
            .unwrap_or(trimmed);
        let mut parts = stripped.splitn(2, ':');
        let first = parts.next().unwrap_or("").trim();
        let second = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if first.is_empty() {
            return Err(CoreError::InvalidArgument("Некорректный QR-код".into()));
        }
        let mut body = json!({
            "token": first,
            "qrToken": first,
            "qrId": first,
            "code": first,
        });
        if let Some(sec) = second {
            body["secret"] = Value::String(sec.to_string());
        }
        let val: Value = self
            .request_json(Method::POST, "/api/auth/qr/approve", Some(&body))
            .await?;
        Ok(val
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Вход на устройстве подтверждён!")
            .to_string())
    }

    pub async fn fetch_initial_data(&self) -> CoreResult<InitialDataResponse> {
        let mut data = self
            .request_json::<InitialDataResponse, ()>(Method::GET, "/api/initial-data", None)
            .await?;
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

    pub async fn send_message_http(&self, req: &SendMessageRequest) -> CoreResult<NexusMessage> {
        let val: Value = self
            .request_json(Method::POST, "/api/messages/send", Some(req))
            .await?;
        let msg_val = val.get("message").cloned().unwrap_or(val);
        let msg: NexusMessage = serde_json::from_value(msg_val)?;
        Ok(msg.normalize())
    }

    pub async fn consume_view_once(
        &self,
        channel_id: &str,
        message_id: &str,
    ) -> CoreResult<ViewOnceConsumeResponse> {
        let body = json!({ "channelId": channel_id, "messageId": message_id });
        self.request_json(Method::POST, "/api/messages/view-once/consume", Some(&body))
            .await
    }

    /// Dual-path HTTP mirror for mutating Socket.IO events (`POST /api/socket-action`).
    pub async fn socket_action(&self, event: &str, payload: &Value) -> CoreResult<Value> {
        let body = json!({ "event": event, "payload": payload });
        self.request_json(Method::POST, "/api/socket-action", Some(&body))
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
        self.request_json(Method::POST, "/api/dm/call", Some(&body))
            .await
    }

    pub async fn fetch_livekit_token(&self, channel_id: &str) -> CoreResult<LivekitTokenResponse> {
        let body = json!({ "channelId": channel_id });
        self.request_json(Method::POST, "/api/livekit/token", Some(&body))
            .await
    }

    pub async fn refresh_livekit_token(
        &self,
        channel_id: &str,
    ) -> CoreResult<LivekitTokenResponse> {
        let body = json!({ "channelId": channel_id });
        self.request_json(Method::POST, "/api/livekit/refresh", Some(&body))
            .await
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
            .request_json(Method::POST, "/api/polls/vote", Some(&body))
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
            .request_json(Method::POST, "/api/polls/close", Some(&body))
            .await?;
        let poll_val = val
            .get("poll")
            .cloned()
            .or_else(|| val.get("message").and_then(|m| m.get("poll")).cloned());
        Ok(poll_val.and_then(|v| serde_json::from_value::<NexusPoll>(v).ok()))
    }

    /// Fetches `/api/app-versions` ONLY from a static trusted origin (NEVER `*.trycloudflare.com`,
    /// preserving WIN-1 security hardening).
    pub async fn fetch_app_versions_authoritative(
        &self,
        static_origin: &str,
    ) -> CoreResult<AppVersionsManifest> {
        let parsed = url::Url::parse(static_origin)?;
        let host = parsed.host_str().unwrap_or("");
        if !is_trusted_static_backend_host(host) && !crate::config::is_loopback_host(host) {
            return Err(CoreError::UntrustedHost(format!(
                "refusing authoritative update manifest from non-static host: {host}"
            )));
        }
        let url = format!("{}/api/app-versions", static_origin.trim_end_matches('/'));
        self.request_json::<AppVersionsManifest, ()>(Method::GET, &url, None)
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
        download_media_chunked(
            &self.pooled,
            &self.ephemeral,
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
        upload_attachment_chunked(
            &self.pooled,
            &self.ephemeral,
            &origin,
            &token,
            req,
            capped,
            self.timeout,
        )
        .await
    }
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
}
