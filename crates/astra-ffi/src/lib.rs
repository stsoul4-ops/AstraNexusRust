#![allow(unsafe_code)]

use std::sync::Arc;

use parking_lot::Mutex;
use thiserror::Error;

use astra_core::auth::{
    AuthManager, PasswordLoginOutcome, SECRET_KEY_AUTH_TOKEN, SecretReadResult, SecretStore,
    SessionRestoreOutcome,
};
use astra_core::config::{MAX_UPLOAD_BYTES, is_trusted_static_backend_host};
use astra_core::crypto::{
    AttachmentEncryptInput, E2eeIdentity, compute_safety_fingerprint, decrypt_attachment_bytes,
    encrypt_attachment_bytes,
};
use astra_core::error::{CoreError, CoreResult};
use astra_core::models::{
    AuthLoginRequest, E2eeAttachmentMetaItem, E2eeEnvelope, NexusChannel, NexusMessage, NexusUser,
    OutboxItem, OutboxState, QrPollStatus, canonicalize_channel_id,
};
use astra_core::net::{AstraHttpClient, ChunkedUploadRequest, VerifySessionStrictResult};
use astra_core::store::LocalStore;

uniffi::setup_scaffolding!();

static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Error, uniffi::Error)]
pub enum FfiError {
    #[error("network error: {msg}")]
    Network { msg: String },
    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("slice reassembly error: {msg}")]
    SliceReassembly { msg: String },
    #[error("rate limited (HTTP 429): {body}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        body: String,
    },
    #[error("transient secret store error: {msg}")]
    TransientSecretStore { msg: String },
    #[error("crypto error: {msg}")]
    Crypto { msg: String },
    #[error("storage error: {msg}")]
    Storage { msg: String },
    #[error("serialization error: {msg}")]
    Serialization { msg: String },
    #[error("invalid argument: {msg}")]
    InvalidArgument { msg: String },
    #[error("unauthorized")]
    Unauthorized,
    #[error("banned: {msg}")]
    Banned { msg: String },
}

impl From<CoreError> for FfiError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::Unauthorized => Self::Unauthorized,
            CoreError::Banned(msg) => Self::Banned { msg },
            CoreError::HttpStatus { status, body } => Self::HttpStatus { status, body },
            CoreError::SlicedEnvelope(msg) => Self::SliceReassembly { msg },
            CoreError::RateLimited {
                retry_after_secs,
                body,
            } => Self::RateLimited {
                retry_after_secs,
                body,
            },
            CoreError::TransientSecretStore(msg) => Self::TransientSecretStore { msg },
            CoreError::Crypto(msg)
            | CoreError::InvalidBase64(msg)
            | CoreError::InvalidPublicKey(msg)
            | CoreError::DecryptionFailed(msg) => Self::Crypto { msg },
            CoreError::Storage(msg) => Self::Storage { msg },
            CoreError::Serialization(msg) => Self::Serialization { msg },
            CoreError::InvalidArgument(msg) | CoreError::InvalidUrl(msg) => {
                Self::InvalidArgument { msg }
            }
            other => Self::Network {
                msg: other.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiHeaderPair {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiHttpResponse {
    pub status: u16,
    pub body: String,
    pub active_origin: String,
    pub via_slice: bool,
    pub retry_after: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiMirrorStatus {
    pub origin: String,
    pub latency_ms: u64,
    pub route_16k_capped: bool,
    pub server_name: Option<String>,
    pub fallback_tunnel: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSafetyFingerprint {
    pub emojis: Vec<String>,
    pub groups: Vec<String>,
    pub formatted_digits: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiE2eeKeypair {
    pub public_key_b64: String,
    pub private_scalar_bytes: Vec<u8>,
    pub pkcs8_b64: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiEncryptedAttachment {
    pub ciphertext: Vec<u8>,
    pub key_b64: String,
    pub iv_b64: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiPeerPinStatus {
    pub key_changed: bool,
    pub verified: bool,
    pub previous_key: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiAuthResult {
    pub token: String,
    pub user_json: String,
    pub active_origin: String,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiLoginOutcome {
    Authenticated {
        token: String,
        user_json: String,
        active_origin: String,
    },
    Requires2Fa {
        message: String,
        temp_token: Option<String>,
    },
    Invalid2Fa {
        message: String,
    },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiQrSession {
    pub qr_id: String,
    pub secret: String,
    pub payload: String,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiQrPollOutcome {
    Pending,
    Approved { token: String, user_json: String },
    Expired,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiVerifySessionOutcome {
    Valid { user_json: String },
    InvalidToken,
    Banned { reason: String },
    NetworkError { message: String },
    TransientSecretStoreError { message: String },
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSessionRestoreOutcome {
    Restored {
        token: String,
        user_json: String,
        initial_data_json: String,
        contacts_json: String,
        offline_cached: bool,
        active_origin: String,
    },
    NeedsLogin,
    Banned {
        reason: String,
    },
    TransientSecretStoreError {
        message: String,
    },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiChunkUploadResult {
    pub attachment_json: String,
    pub e2ee_key_b64: Option<String>,
    pub e2ee_iv_b64: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiMediaDownloadResult {
    pub file_path: String,
    pub mime_type: String,
    pub bytes_written: u64,
    pub used_anti_tspu_stepdown: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiChannelSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub icon: Option<String>,
    pub last_activity_ms: i64,
    pub unread_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiMessageItem {
    pub id: String,
    pub channel_id: String,
    pub user_id: String,
    pub display_name: String,
    pub text: String,
    pub timestamp: i64,
    pub is_e2ee: bool,
    pub view_once: bool,
    pub view_once_consumed: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiOutboxItem {
    pub client_temp_id: String,
    pub channel_id: String,
    pub text: String,
    pub payload_json: String,
    pub state: String,
    pub retry_count: u32,
    pub last_error: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiCoreEvent {
    TransportUpdated {
        origin: String,
        route_16k_capped: bool,
    },
    AuthStateChanged {
        authenticated: bool,
        user_id: Option<String>,
        reason: Option<String>,
    },
    MessageUpserted {
        channel_id: String,
        message_id: String,
    },
    OutboxStatusChanged {
        client_temp_id: String,
        channel_id: String,
        state: String,
        error: Option<String>,
    },
    PeerKeyChanged {
        peer_user_id: String,
        previous_pub_b64: String,
        observed_pub_b64: String,
    },
    ViewOnceConsumed {
        channel_id: String,
        message_id: String,
    },
}

/// Tri-state secret read outcome across UniFFI so transient Keystore/Keychain errors
/// (locked device, `errSecInteractionNotAllowed`, CDHash re-sign) are NEVER treated as missing keys.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSecretReadResult {
    Found { bytes: Vec<u8> },
    NotFound,
    TransientError { message: String },
}

/// Implemented on Android (Android Keystore AES-256-GCM) and iOS/macOS (Keychain Services).
#[uniffi::export(callback_interface)]
pub trait PlatformSecretStore: Send + Sync {
    fn get_secret(&self, key: String) -> FfiSecretReadResult;
    fn set_secret(&self, key: String, value: Vec<u8>) -> bool;
    fn delete_secret(&self, key: String);
}

/// Platform monotonic/wall clock hook injected by Kotlin / Swift hosts.
#[uniffi::export(callback_interface)]
pub trait PlatformClock: Send + Sync {
    fn now_unix_ms(&self) -> i64;
}

/// Reactive state notification sink delivered back to Kotlin Flow / Swift `@MainActor`.
#[uniffi::export(callback_interface)]
pub trait CoreEventListener: Send + Sync {
    fn on_core_event(&self, event: FfiCoreEvent);
}

struct FfiSecretStoreAdapter {
    inner: Box<dyn PlatformSecretStore>,
}

impl SecretStore for FfiSecretStoreAdapter {
    fn get_secret_status(&self, key: &str) -> SecretReadResult {
        match self.inner.get_secret(key.to_string()) {
            FfiSecretReadResult::Found { bytes } => SecretReadResult::Found(bytes),
            FfiSecretReadResult::NotFound => SecretReadResult::NotFound,
            FfiSecretReadResult::TransientError { message } => {
                SecretReadResult::TransientError(message)
            }
        }
    }

    fn set_secret(&self, key: &str, value: &[u8]) -> CoreResult<()> {
        if self.inner.set_secret(key.to_string(), value.to_vec()) {
            Ok(())
        } else {
            Err(CoreError::Storage(format!(
                "platform secret store rejected write for key '{key}'"
            )))
        }
    }

    fn delete_secret(&self, key: &str) -> CoreResult<()> {
        self.inner.delete_secret(key.to_string());
        Ok(())
    }
}

fn identity_to_ffi(id: &E2eeIdentity) -> Result<FfiE2eeKeypair, FfiError> {
    Ok(FfiE2eeKeypair {
        public_key_b64: id.public_key_base64().to_string(),
        private_scalar_bytes: id.to_raw_private_bytes().to_vec(),
        pkcs8_b64: id.to_pkcs8_base64()?,
    })
}

fn identity_from_scalar_or_pkcs8(raw: &[u8]) -> Result<E2eeIdentity, FfiError> {
    if raw.len() == 32 {
        return Ok(E2eeIdentity::from_raw_private_bytes(raw)?);
    }
    Ok(E2eeIdentity::from_pkcs8_der(raw)?)
}

// --- Stateless Crypto & Utility Exports ---

#[uniffi::export]
pub fn generate_e2ee_keypair() -> Result<FfiE2eeKeypair, FfiError> {
    let id = E2eeIdentity::generate()?;
    identity_to_ffi(&id)
}

#[uniffi::export]
pub fn import_e2ee_keypair_pkcs8(pkcs8_b64: String) -> Result<FfiE2eeKeypair, FfiError> {
    let id = E2eeIdentity::from_pkcs8_base64(&pkcs8_b64)?;
    identity_to_ffi(&id)
}

#[uniffi::export]
pub fn export_e2ee_keypair_pkcs8(private_scalar: Vec<u8>) -> Result<String, FfiError> {
    let id = identity_from_scalar_or_pkcs8(&private_scalar)?;
    Ok(id.to_pkcs8_base64()?)
}

#[uniffi::export]
pub fn compute_safety_number(
    uid_a: String,
    pub_a: String,
    uid_b: String,
    pub_b: String,
) -> FfiSafetyFingerprint {
    let fp = compute_safety_fingerprint(&uid_a, &pub_a, &uid_b, &pub_b);
    FfiSafetyFingerprint {
        emojis: fp.emojis,
        groups: fp.groups,
        formatted_digits: fp.formatted_digits,
    }
}

#[uniffi::export]
pub fn encrypt_dm_envelope_stateless_json(
    private_scalar: Vec<u8>,
    plaintext: String,
    peer_pub_b64: String,
    dm_channel_id: String,
    extra_device_pubs: Vec<String>,
) -> Result<String, FfiError> {
    let id = identity_from_scalar_or_pkcs8(&private_scalar)?;
    let env = id.encrypt_dm_text(
        &plaintext,
        &peer_pub_b64,
        &dm_channel_id,
        &extra_device_pubs,
    )?;
    serde_json::to_string(&env).map_err(|e| FfiError::Serialization { msg: e.to_string() })
}

#[uniffi::export]
pub fn decrypt_dm_envelope_stateless_json(
    private_scalar: Vec<u8>,
    envelope_json: String,
    dm_channel_id: String,
    is_own_message: bool,
    peer_pub_fallback: Option<String>,
) -> Result<String, FfiError> {
    let id = identity_from_scalar_or_pkcs8(&private_scalar)?;
    let env: E2eeEnvelope = serde_json::from_str(&envelope_json)
        .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
    Ok(id.decrypt_envelope(
        &env,
        &dm_channel_id,
        is_own_message,
        peer_pub_fallback.as_deref(),
    )?)
}

#[uniffi::export]
pub fn encrypt_attachment_bytes_stateless(
    plaintext: Vec<u8>,
) -> Result<FfiEncryptedAttachment, FfiError> {
    let res = encrypt_attachment_bytes(
        &plaintext,
        AttachmentEncryptInput {
            mime: None,
            name: None,
            width: None,
            height: None,
            blur: None,
            spoiler: false,
        },
    )?;
    Ok(FfiEncryptedAttachment {
        ciphertext: res.ciphertext,
        key_b64: res.meta.k,
        iv_b64: res.meta.iv,
    })
}

#[uniffi::export]
pub fn decrypt_attachment_bytes_stateless(
    ciphertext: Vec<u8>,
    key_b64: String,
    iv_b64: String,
) -> Result<Vec<u8>, FfiError> {
    let meta = E2eeAttachmentMetaItem {
        k: key_b64,
        iv: iv_b64,
        mime: String::new(),
        name: String::new(),
        w: None,
        h: None,
        blur: None,
        spoiler: None,
    };
    Ok(decrypt_attachment_bytes(&ciphertext, &meta)?)
}

#[uniffi::export]
pub fn canonicalize_astra_channel_id(raw: String) -> String {
    canonicalize_channel_id(&raw)
}

#[uniffi::export]
pub fn is_trusted_static_update_host(host: String) -> bool {
    is_trusted_static_backend_host(&host)
}

// --- Stateful Core Handle ---

#[derive(uniffi::Object)]
pub struct AstraCoreHandle {
    http: AstraHttpClient,
    store: LocalStore,
    secrets: Arc<FfiSecretStoreAdapter>,
    auth: AuthManager,
    clock: Box<dyn PlatformClock>,
    listener: Mutex<Option<Arc<dyn CoreEventListener>>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl AstraCoreHandle {
    #[uniffi::constructor]
    pub fn new(
        db_path: String,
        initial_origin: String,
        secrets: Box<dyn PlatformSecretStore>,
        clock: Box<dyn PlatformClock>,
    ) -> Result<Arc<Self>, FfiError> {
        let store = if db_path == ":memory:" {
            LocalStore::open_in_memory()?
        } else {
            LocalStore::open(&db_path)?
        };
        let http = AstraHttpClient::new(initial_origin)?;
        let secret_adapter = Arc::new(FfiSecretStoreAdapter { inner: secrets });
        let auth = AuthManager::new(http.clone(), store.clone(), secret_adapter.clone());
        Ok(Arc::new(Self {
            http,
            store,
            secrets: secret_adapter,
            auth,
            clock,
            listener: Mutex::new(None),
        }))
    }

    pub fn set_event_listener(&self, listener: Option<Box<dyn CoreEventListener>>) {
        let next: Option<Arc<dyn CoreEventListener>> = listener.map(Arc::from);
        let old = std::mem::replace(&mut *self.listener.lock(), next);
        // Drop previous foreign listener strictly OUTSIDE `self.listener` lock to prevent re-entrant FFI deadlock!
        drop(old);
    }

    pub fn on_network_changed(&self, vpn_active: bool) -> Result<(), FfiError> {
        self.http.on_network_changed(vpn_active)?;
        let origin = self.http.active_origin();
        let capped = self.http.is_route_16k_capped();
        let _ = self
            .store
            .set_meta("route_16k_capped", if capped { "1" } else { "0" });
        self.emit_event(FfiCoreEvent::TransportUpdated {
            origin,
            route_16k_capped: capped,
        });
        Ok(())
    }

    pub fn set_bearer_token(&self, token: Option<String>) {
        if let Some(ref t) = token {
            let clean = t.trim();
            if clean.is_empty() {
                let _ = self.secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
                self.http.set_bearer_token(None);
                return;
            }
            let _ = self
                .secrets
                .set_secret(SECRET_KEY_AUTH_TOKEN, clean.as_bytes());
            self.http.set_bearer_token(Some(clean.to_string()));
        } else {
            let _ = self.secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
            self.http.set_bearer_token(None);
        }
    }

    /// Synchronizes an already-persisted bearer token into the in-memory HTTP client without
    /// rewriting AndroidKeyStore (preserves `AND-5`/`AND-7` write minimization).
    pub fn set_bearer_token_in_memory(&self, token: Option<String>) {
        let clean = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self.http.set_bearer_token(clean);
    }

    pub fn set_active_origin(&self, origin: String) {
        let clean = origin.trim().trim_end_matches('/').to_string();
        if clean.is_empty() {
            return;
        }
        let prev_origin = self.http.active_origin();
        let prev_capped = self.http.is_route_16k_capped();
        if prev_origin == clean {
            return;
        }
        self.http.set_active_origin(&clean);
        let capped = self.http.is_route_16k_capped();
        let _ = self.store.set_meta("active_origin", &clean);
        if capped != prev_capped {
            let _ = self
                .store
                .set_meta("route_16k_capped", if capped { "1" } else { "0" });
        }
        self.emit_event(FfiCoreEvent::TransportUpdated {
            origin: clean,
            route_16k_capped: capped,
        });
    }

    pub fn set_route_16k_capped(&self, capped: bool) {
        let prev_capped = self.http.is_route_16k_capped();
        self.http.set_route_16k_capped(capped);
        let new_capped = self.http.is_route_16k_capped();
        if prev_capped == new_capped {
            return;
        }
        let _ = self
            .store
            .set_meta("route_16k_capped", if new_capped { "1" } else { "0" });
        self.emit_event(FfiCoreEvent::TransportUpdated {
            origin: self.http.active_origin(),
            route_16k_capped: new_capped,
        });
    }

    pub fn active_origin(&self) -> String {
        self.http.active_origin()
    }

    pub fn is_route_16k_capped(&self) -> bool {
        self.http.is_route_16k_capped()
    }

    pub fn schema_version(&self) -> Result<u32, FfiError> {
        Ok(self.store.schema_version()?)
    }

    pub fn get_meta(&self, key: String) -> Result<Option<String>, FfiError> {
        Ok(self.store.get_meta(&key)?)
    }

    pub fn set_meta(&self, key: String, value: String) -> Result<(), FfiError> {
        self.store.set_meta(&key, &value)?;
        Ok(())
    }

    // --- Anti-TSPU Discovery & HTTP/Slice/Chunk ---

    pub async fn discover_best_mirror(
        &self,
        preferred_origin: Option<String>,
    ) -> Result<FfiMirrorStatus, FfiError> {
        let res = self
            .http
            .discover_and_select_mirror_with_preferred(preferred_origin.as_deref())
            .await?;
        let store = self.store.clone();
        let origin_for_meta = res.origin.clone();
        let capped_for_meta = res.route_16k_capped;
        let _ = tokio::task::spawn_blocking(move || {
            let _ = store.set_meta("active_origin", &origin_for_meta);
            let _ = store.set_meta("route_16k_capped", if capped_for_meta { "1" } else { "0" });
        })
        .await;
        self.emit_event(FfiCoreEvent::TransportUpdated {
            origin: res.origin.clone(),
            route_16k_capped: res.route_16k_capped,
        });
        Ok(FfiMirrorStatus {
            origin: res.origin,
            latency_ms: res.latency_ms,
            route_16k_capped: res.route_16k_capped,
            server_name: res.server_name,
            fallback_tunnel: res.fallback_tunnel,
        })
    }

    pub async fn api_request_json(
        &self,
        method: String,
        path: String,
        body_json: Option<String>,
        include_auth: bool,
        extra_headers: Vec<FfiHeaderPair>,
    ) -> Result<FfiHttpResponse, FfiError> {
        let headers: Vec<(String, String)> = extra_headers
            .into_iter()
            .map(|h| (h.name, h.value))
            .collect();
        let raw = self
            .http
            .request_raw_str(&method, &path, body_json.as_deref(), include_auth, &headers)
            .await?;
        let body = String::from_utf8_lossy(&raw.bytes).to_string();
        Ok(FfiHttpResponse {
            status: raw.status,
            body,
            active_origin: raw.active_origin,
            via_slice: raw.via_slice,
            retry_after: raw.retry_after,
            content_type: raw.content_type,
        })
    }

    pub async fn background_sync_json(&self, since_ms: i64) -> Result<String, FfiError> {
        let payload = self.http.background_sync(since_ms).await?;
        let serialized = serde_json::to_string(&payload)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;

        // Coalesce MessageUpserted notifications to at most 1 per channel so bursts cannot flood FFI event buffers.
        let mut latest_msg_by_channel: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for m in &payload.messages {
            latest_msg_by_channel.insert(canonicalize_channel_id(&m.channel_id), m.id.clone());
        }

        let store = self.store.clone();
        let channels = payload.channels;
        let messages = payload.messages;
        let deleted_ids = payload.deleted_message_ids;
        let cleared_channels = payload.cleared_channel_ids;
        let server_time = payload.server_time;
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(ref chs) = channels
                && !chs.is_empty()
            {
                let _ = store.upsert_channels(chs);
            }
            if !messages.is_empty() {
                let _ = store.upsert_messages(&messages);
            }
            let _ = store.delete_messages_batch(&deleted_ids);
            let _ = store.clear_channels_batch(&cleared_channels);
            if server_time > 0 {
                let _ = store.set_meta("last_sync_ms", &server_time.to_string());
            }
        })
        .await;

        for (channel_id, message_id) in latest_msg_by_channel {
            self.emit_event(FfiCoreEvent::MessageUpserted {
                channel_id,
                message_id,
            });
        }
        Ok(serialized)
    }

    // --- Authentication (Password + 2FA + Register + QR + Session Restore/Logout) ---

    pub async fn login_password(
        &self,
        username: String,
        password: String,
        totp_code: Option<String>,
        temp_token: Option<String>,
        device_info: Option<String>,
    ) -> Result<FfiLoginOutcome, FfiError> {
        let clean_user = username.trim().to_ascii_lowercase();
        if clean_user.is_empty() || password.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Введите логин и пароль".to_string(),
            });
        }
        let clean_totp = totp_code
            .map(|c| c.trim().replace([' ', '-'], ""))
            .filter(|c| !c.is_empty());
        let clean_temp = temp_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        let req = AuthLoginRequest {
            username: clean_user,
            password,
            totp_code: clean_totp.clone(),
            totp: clean_totp.clone(),
            code: clean_totp.clone(),
            backup_code: None,
            temp_token: clean_temp,
            device_info: Some(
                device_info
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Android • Astra Nexus (Rust Core)".to_string()),
            ),
        };

        let resp = self.http.login(&req).await?;
        if resp.requires_2fa.unwrap_or(false) {
            let msg = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| "Введите 6-значный код двухфакторной защиты (2FA)".to_string());
            if clean_totp.is_some() {
                return Ok(FfiLoginOutcome::Invalid2Fa { message: msg });
            }
            return Ok(FfiLoginOutcome::Requires2Fa {
                message: msg,
                temp_token: resp.temp_token,
            });
        }

        let token =
            resp.token
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| FfiError::Network {
                    msg: "Сервер не вернул токен сессии".to_string(),
                })?;
        let user = resp.user.ok_or_else(|| FfiError::Network {
            msg: "Сервер не вернул профиль пользователя".to_string(),
        })?;

        let user_json = serde_json::to_string(&user)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        let user_id = user.id.clone();
        // Keep token in memory only here; mobile hosts commit OS Keystore/Keychain after host validation
        // so Keystore rollback / double Keychain writes never occur.
        self.set_bearer_token_in_memory(Some(token.clone()));
        let store = self.store.clone();
        let user_json_clone = user_json.clone();
        let user_for_db = user;
        let _ = tokio::task::spawn_blocking(move || {
            let prev_uid = store
                .get_meta("current_user_json")
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<NexusUser>(&raw).ok())
                .map(|u| u.id);
            if prev_uid
                .as_deref()
                .is_some_and(|prev| !prev.is_empty() && prev != user_for_db.id)
            {
                let _ = store.wipe_sensitive_session_data();
            }
            let _ = store.set_meta("current_user_json", &user_json_clone);
            let _ = store.upsert_users(std::slice::from_ref(&user_for_db));
        })
        .await;
        self.emit_event(FfiCoreEvent::AuthStateChanged {
            authenticated: true,
            user_id: Some(user_id),
            reason: None,
        });

        Ok(FfiLoginOutcome::Authenticated {
            token,
            user_json,
            active_origin: self.http.active_origin(),
        })
    }

    pub async fn register_account(
        &self,
        display_name: String,
        username: String,
        password: String,
        avatar: String,
    ) -> Result<FfiAuthResult, FfiError> {
        let resp = self
            .http
            .register(&display_name, &username, &password, &avatar)
            .await?;
        let token =
            resp.token
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| FfiError::Network {
                    msg: "Сервер не вернул токен после регистрации".to_string(),
                })?;
        let user = resp.user.ok_or_else(|| FfiError::Network {
            msg: "Сервер не вернул профиль пользователя".to_string(),
        })?;
        let user_json = serde_json::to_string(&user)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        let user_id = user.id.clone();
        self.set_bearer_token_in_memory(Some(token.clone()));
        let store = self.store.clone();
        let user_json_clone = user_json.clone();
        let user_for_db = user;
        let _ = tokio::task::spawn_blocking(move || {
            let prev_uid = store
                .get_meta("current_user_json")
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<NexusUser>(&raw).ok())
                .map(|u| u.id);
            if prev_uid
                .as_deref()
                .is_some_and(|prev| !prev.is_empty() && prev != user_for_db.id)
            {
                let _ = store.wipe_sensitive_session_data();
            }
            let _ = store.set_meta("current_user_json", &user_json_clone);
            let _ = store.upsert_users(std::slice::from_ref(&user_for_db));
        })
        .await;
        self.emit_event(FfiCoreEvent::AuthStateChanged {
            authenticated: true,
            user_id: Some(user_id),
            reason: None,
        });
        Ok(FfiAuthResult {
            token,
            user_json,
            active_origin: self.http.active_origin(),
        })
    }

    pub async fn init_qr_login(&self, device_info: String) -> Result<FfiQrSession, FfiError> {
        let info = self.http.init_qr_login(&device_info).await?;
        Ok(FfiQrSession {
            qr_id: info.qr_id,
            secret: info.secret,
            payload: info.payload,
            expires_at: info.expires_at,
        })
    }

    pub async fn poll_qr_login(
        &self,
        qr_id: String,
        secret: String,
    ) -> Result<FfiQrPollOutcome, FfiError> {
        let resp = self.http.poll_qr_login(&qr_id, &secret).await?;
        match resp.status {
            QrPollStatus::Pending => Ok(FfiQrPollOutcome::Pending),
            QrPollStatus::Expired => Ok(FfiQrPollOutcome::Expired),
            QrPollStatus::Approved => {
                let token = resp.token.ok_or_else(|| FfiError::Network {
                    msg: "QR approved without token".to_string(),
                })?;
                let user = resp.user.ok_or_else(|| FfiError::Network {
                    msg: "QR approved without user".to_string(),
                })?;
                let user_json = serde_json::to_string(&user)
                    .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
                Ok(FfiQrPollOutcome::Approved { token, user_json })
            }
        }
    }

    pub async fn approve_qr_login(&self, raw_qr_input: String) -> Result<String, FfiError> {
        Ok(self.http.approve_qr_login(&raw_qr_input).await?)
    }

    pub async fn verify_session(
        &self,
        explicit_token: Option<String>,
    ) -> Result<FfiVerifySessionOutcome, FfiError> {
        let token = if let Some(t) = explicit_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .or_else(|| self.http.bearer_token())
        {
            t
        } else {
            let secrets = self.secrets.clone();
            let read_res = tokio::task::spawn_blocking(move || {
                secrets.get_secret_status(SECRET_KEY_AUTH_TOKEN)
            })
            .await
            .map_err(|e| FfiError::Storage {
                msg: format!("secret read join error: {e}"),
            })?;
            match read_res {
                SecretReadResult::Found(bytes) => {
                    match String::from_utf8(bytes)
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        Some(t) => t,
                        None => return Ok(FfiVerifySessionOutcome::InvalidToken),
                    }
                }
                SecretReadResult::NotFound => return Ok(FfiVerifySessionOutcome::InvalidToken),
                SecretReadResult::TransientError(message) => {
                    return Ok(FfiVerifySessionOutcome::TransientSecretStoreError { message });
                }
            }
        };

        match self.http.verify_session_strict(&token).await {
            VerifySessionStrictResult::Valid { user, user_json } => {
                self.http.set_bearer_token(Some(token));
                let store = self.store.clone();
                let u_clone = user_json.clone();
                let user_for_db = *user;
                let _ = tokio::task::spawn_blocking(move || {
                    let prev_uid = store
                        .get_meta("current_user_json")
                        .ok()
                        .flatten()
                        .and_then(|raw| serde_json::from_str::<NexusUser>(&raw).ok())
                        .map(|u| u.id);
                    if prev_uid
                        .as_deref()
                        .is_some_and(|prev| !prev.is_empty() && prev != user_for_db.id)
                    {
                        let _ = store.wipe_sensitive_session_data();
                    }
                    let _ = store.set_meta("current_user_json", &u_clone);
                    let _ = store.upsert_users(std::slice::from_ref(&user_for_db));
                })
                .await;
                Ok(FfiVerifySessionOutcome::Valid { user_json })
            }
            VerifySessionStrictResult::InvalidToken => Ok(FfiVerifySessionOutcome::InvalidToken),
            VerifySessionStrictResult::Banned(reason) => {
                Ok(FfiVerifySessionOutcome::Banned { reason })
            }
            VerifySessionStrictResult::TransientNetwork(message) => {
                Ok(FfiVerifySessionOutcome::NetworkError { message })
            }
        }
    }

    pub async fn restore_session(
        &self,
        preferred_origin: Option<String>,
    ) -> Result<FfiSessionRestoreOutcome, FfiError> {
        match self
            .auth
            .restore_session_with_preferred(preferred_origin.as_deref())
            .await?
        {
            SessionRestoreOutcome::NeedsLogin => {
                self.emit_event(FfiCoreEvent::AuthStateChanged {
                    authenticated: false,
                    user_id: None,
                    reason: None,
                });
                Ok(FfiSessionRestoreOutcome::NeedsLogin)
            }
            SessionRestoreOutcome::Banned(reason) => {
                self.emit_event(FfiCoreEvent::AuthStateChanged {
                    authenticated: false,
                    user_id: None,
                    reason: Some(reason.clone()),
                });
                Ok(FfiSessionRestoreOutcome::Banned { reason })
            }
            SessionRestoreOutcome::TransientSecretStoreError(message) => {
                Ok(FfiSessionRestoreOutcome::TransientSecretStoreError { message })
            }
            SessionRestoreOutcome::Restored(bundle) => {
                let user_json = serde_json::to_string(&bundle.user)
                    .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
                let initial_data_json = serde_json::to_string(&bundle.initial_data)
                    .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
                let contacts_json = serde_json::to_string(&bundle.contacts)
                    .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
                self.emit_event(FfiCoreEvent::AuthStateChanged {
                    authenticated: true,
                    user_id: Some(bundle.user.id.clone()),
                    reason: None,
                });
                Ok(FfiSessionRestoreOutcome::Restored {
                    token: bundle.token,
                    user_json,
                    initial_data_json,
                    contacts_json,
                    offline_cached: bundle.offline_cached,
                    active_origin: self.http.active_origin(),
                })
            }
        }
    }

    pub async fn logout_session(&self) -> Result<(), FfiError> {
        let _ = self.http.logout().await;
        let secrets = self.secrets.clone();
        let store = self.store.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
            let _ = store.wipe_sensitive_session_data();
        })
        .await;
        self.emit_event(FfiCoreEvent::AuthStateChanged {
            authenticated: false,
            user_id: None,
            reason: Some("logout".to_string()),
        });
        Ok(())
    }

    // --- Anti-TSPU Chunked Media Upload & Download ---

    pub async fn upload_file_chunked(
        &self,
        file_path: String,
        file_name: String,
        mime_type: String,
        view_once: bool,
        encrypt_e2ee: bool,
    ) -> Result<FfiChunkUploadResult, FfiError> {
        let meta = tokio::fs::metadata(&file_path)
            .await
            .map_err(|e| FfiError::Storage {
                msg: format!("failed to inspect upload file '{file_path}': {e}"),
            })?;
        let file_len = meta.len();
        if file_len == 0 {
            return Err(FfiError::InvalidArgument {
                msg: "cannot upload empty file".to_string(),
            });
        }
        let max_allowed = MAX_UPLOAD_BYTES.saturating_sub(if encrypt_e2ee { 16 } else { 0 });
        if file_len > max_allowed as u64 {
            return Err(CoreError::SizeLimitExceeded {
                actual: usize::try_from(file_len).unwrap_or(usize::MAX),
                limit: max_allowed,
            }
            .into());
        }

        let raw_bytes = tokio::fs::read(&file_path)
            .await
            .map_err(|e| FfiError::Storage {
                msg: format!("failed to read upload file '{file_path}': {e}"),
            })?;
        if raw_bytes.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "cannot upload empty file".to_string(),
            });
        }
        if raw_bytes.len() > max_allowed {
            return Err(CoreError::SizeLimitExceeded {
                actual: raw_bytes.len(),
                limit: max_allowed,
            }
            .into());
        }

        let (upload_bytes, wire_name, wire_mime, e2ee_key_b64, e2ee_iv_b64) = if encrypt_e2ee {
            let mime_for_enc = mime_type.clone();
            let name_for_enc = file_name.clone();
            let enc = tokio::task::spawn_blocking(move || {
                let res = encrypt_attachment_bytes(
                    &raw_bytes,
                    AttachmentEncryptInput {
                        mime: Some(mime_for_enc),
                        name: Some(name_for_enc),
                        width: None,
                        height: None,
                        blur: None,
                        spoiler: false,
                    },
                );
                drop(raw_bytes);
                res
            })
            .await
            .map_err(|e| FfiError::Crypto {
                msg: format!("attachment encryption task failed: {e}"),
            })??;
            (
                enc.ciphertext,
                "encrypted.bin".to_string(),
                "application/AstraE2EE".to_string(),
                Some(enc.meta.k),
                Some(enc.meta.iv),
            )
        } else {
            (raw_bytes, file_name, mime_type, None, None)
        };

        let att = self
            .http
            .upload_attachment(ChunkedUploadRequest {
                file_name: &wire_name,
                mime_type: &wire_mime,
                data: &upload_bytes,
                view_once,
            })
            .await?;

        let attachment_json = serde_json::to_string(&att)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        Ok(FfiChunkUploadResult {
            attachment_json,
            e2ee_key_b64,
            e2ee_iv_b64,
        })
    }

    pub async fn download_media_chunked_to_file(
        &self,
        url_or_path: String,
        dest_path: String,
        preview: bool,
        max_bytes: u64,
    ) -> Result<FfiMediaDownloadResult, FfiError> {
        let rel_path = normalize_media_rel_path(&url_or_path);
        let dl = self.http.download_media(&rel_path, preview).await?;
        if max_bytes > 0 && (dl.bytes.len() as u64) > max_bytes {
            return Err(FfiError::Network {
                msg: format!(
                    "media exceeds max_bytes limit ({} > {max_bytes})",
                    dl.bytes.len()
                ),
            });
        }
        if let Some(parent) = std::path::Path::new(&dest_path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let seq = TMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = format!("{dest_path}.astra_ffi_tmp.{}_{}", std::process::id(), seq);
        if let Err(e) = tokio::fs::write(&tmp_path, &dl.bytes).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(FfiError::Storage {
                msg: format!("failed to write media temp file: {e}"),
            });
        }
        if let Err(e) = tokio::fs::rename(&tmp_path, &dest_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(FfiError::Storage {
                msg: format!("failed to persist media file '{dest_path}': {e}"),
            });
        }
        Ok(FfiMediaDownloadResult {
            file_path: dest_path,
            mime_type: dl.mime_type,
            bytes_written: dl.bytes.len() as u64,
            used_anti_tspu_stepdown: dl.used_anti_tspu_stepdown,
        })
    }

    // --- E2EE & TOFU Peer Pins ---

    pub fn encrypt_dm_envelope_json(
        &self,
        private_scalar: Vec<u8>,
        plaintext: String,
        peer_pub_b64: String,
        dm_channel_id: String,
        extra_device_pubs: Vec<String>,
    ) -> Result<String, FfiError> {
        encrypt_dm_envelope_stateless_json(
            private_scalar,
            plaintext,
            peer_pub_b64,
            dm_channel_id,
            extra_device_pubs,
        )
    }

    pub fn decrypt_dm_envelope_json(
        &self,
        private_scalar: Vec<u8>,
        envelope_json: String,
        dm_channel_id: String,
        is_own_message: bool,
        peer_pub_fallback: Option<String>,
    ) -> Result<String, FfiError> {
        decrypt_dm_envelope_stateless_json(
            private_scalar,
            envelope_json,
            dm_channel_id,
            is_own_message,
            peer_pub_fallback,
        )
    }

    pub fn encrypt_attachment_bytes(
        &self,
        plaintext: Vec<u8>,
    ) -> Result<FfiEncryptedAttachment, FfiError> {
        encrypt_attachment_bytes_stateless(plaintext)
    }

    pub fn decrypt_attachment_bytes(
        &self,
        ciphertext: Vec<u8>,
        key_b64: String,
        iv_b64: String,
    ) -> Result<Vec<u8>, FfiError> {
        decrypt_attachment_bytes_stateless(ciphertext, key_b64, iv_b64)
    }

    pub fn inspect_e2ee_peer_pin(
        &self,
        owner_user_id: String,
        peer_user_id: String,
        observed_pub_b64: String,
    ) -> Result<FfiPeerPinStatus, FfiError> {
        let now = self.clock.now_unix_ms();
        let st = self.store.inspect_peer_key_pin(
            &owner_user_id,
            &peer_user_id,
            &observed_pub_b64,
            now,
        )?;
        if st.key_changed
            && let Some(ref prev) = st.previous_key
        {
            self.emit_event(FfiCoreEvent::PeerKeyChanged {
                peer_user_id,
                previous_pub_b64: prev.clone(),
                observed_pub_b64,
            });
        }
        Ok(FfiPeerPinStatus {
            key_changed: st.key_changed,
            verified: st.verified,
            previous_key: st.previous_key,
        })
    }

    pub fn trust_e2ee_peer_pin(
        &self,
        owner_user_id: String,
        peer_user_id: String,
        pub_b64: String,
        verified: bool,
    ) -> Result<(), FfiError> {
        let now = self.clock.now_unix_ms();
        self.store
            .trust_peer_key_pin(&owner_user_id, &peer_user_id, &pub_b64, verified, now)?;
        Ok(())
    }

    // --- Local SQLite WAL + FTS5 + Outbox ---

    pub fn upsert_channel_json(&self, channel_json: String) -> Result<(), FfiError> {
        let ch: NexusChannel = serde_json::from_str(&channel_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        self.store.upsert_channels(&[ch])?;
        Ok(())
    }

    pub fn upsert_channels_batch_json(&self, channels_json: String) -> Result<u32, FfiError> {
        let channels: Vec<NexusChannel> = serde_json::from_str(&channels_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        let count = channels.len() as u32;
        self.store.upsert_channels(&channels)?;
        Ok(count)
    }

    pub fn upsert_users_batch_json(&self, users_json: String) -> Result<u32, FfiError> {
        let users: Vec<NexusUser> = serde_json::from_str(&users_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        let count = users.len() as u32;
        self.store.upsert_users(&users)?;
        Ok(count)
    }

    pub fn list_users_json(&self) -> Result<Vec<String>, FfiError> {
        Ok(self.store.list_users_raw_json()?)
    }

    pub fn upsert_message_json(&self, message_json: String) -> Result<(), FfiError> {
        let msg: NexusMessage = serde_json::from_str::<NexusMessage>(&message_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?
            .normalize();
        let ch_id = canonicalize_channel_id(&msg.channel_id);
        let msg_id = msg.id.clone();
        self.store.upsert_message(&msg)?;
        self.emit_event(FfiCoreEvent::MessageUpserted {
            channel_id: ch_id,
            message_id: msg_id,
        });
        Ok(())
    }

    pub fn upsert_messages_batch_json(&self, messages_json: String) -> Result<u32, FfiError> {
        let raw_msgs: Vec<NexusMessage> = serde_json::from_str(&messages_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        let normalized: Vec<NexusMessage> =
            raw_msgs.into_iter().map(NexusMessage::normalize).collect();
        let count = normalized.len() as u32;
        self.store.upsert_messages(&normalized)?;
        Ok(count)
    }

    pub fn list_channels(&self) -> Result<Vec<FfiChannelSummary>, FfiError> {
        let rows = self.store.list_channels()?;
        Ok(rows
            .into_iter()
            .map(|r| FfiChannelSummary {
                id: r.channel.id,
                name: r.channel.name,
                kind: r.channel.kind,
                icon: r.channel.icon,
                last_activity_ms: r.last_activity_ms,
                unread_count: r.unread_count,
            })
            .collect())
    }

    pub fn list_channels_json(&self) -> Result<Vec<String>, FfiError> {
        Ok(self.store.list_channels_raw_json()?)
    }

    pub fn list_messages(
        &self,
        channel_id: String,
        limit: u32,
    ) -> Result<Vec<FfiMessageItem>, FfiError> {
        let msgs = self.store.list_messages(&channel_id, limit as usize)?;
        Ok(msgs.into_iter().map(message_to_ffi).collect())
    }

    pub fn list_messages_json(
        &self,
        channel_id: String,
        limit: u32,
    ) -> Result<Vec<String>, FfiError> {
        Ok(self
            .store
            .list_messages_raw_json(&channel_id, limit as usize)?)
    }

    pub fn delete_message(&self, message_id: String) -> Result<(), FfiError> {
        self.store.delete_message(&message_id)?;
        Ok(())
    }

    pub fn clear_channel_messages(&self, channel_id: String) -> Result<(), FfiError> {
        self.store.clear_channel_messages(&channel_id)?;
        Ok(())
    }

    pub fn search_messages_fts(
        &self,
        query: String,
        channel_id: Option<String>,
        limit: u32,
    ) -> Result<Vec<FfiMessageItem>, FfiError> {
        let msgs = self
            .store
            .search_messages_fts(&query, channel_id.as_deref(), limit as usize)?;
        Ok(msgs.into_iter().map(message_to_ffi).collect())
    }

    pub fn queue_outbox_message(
        &self,
        client_temp_id: String,
        channel_id: String,
        text: String,
        payload_json: String,
        is_e2ee: bool,
        created_at_ms: Option<i64>,
    ) -> Result<(), FfiError> {
        let now = self.clock.now_unix_ms();
        let created_at = created_at_ms.filter(|&t| t > 0).unwrap_or(now);
        let safe_text = if is_e2ee {
            "🔒 Зашифрованное сообщение".to_string()
        } else {
            text
        };
        let canon_ch = canonicalize_channel_id(&channel_id);
        self.store.enqueue_outbox(&OutboxItem {
            client_temp_id: client_temp_id.clone(),
            channel_id: canon_ch.clone(),
            text: safe_text,
            payload_json,
            state: OutboxState::Queued,
            retry_count: 0,
            last_error: None,
            created_at,
            updated_at: now,
        })?;
        self.emit_event(FfiCoreEvent::OutboxStatusChanged {
            client_temp_id,
            channel_id: canon_ch,
            state: OutboxState::Queued.as_str().to_string(),
            error: None,
        });
        Ok(())
    }

    pub fn list_outbox_fifo(&self) -> Result<Vec<FfiOutboxItem>, FfiError> {
        let list = self.store.list_outbox_fifo()?;
        Ok(list
            .into_iter()
            .map(|o| FfiOutboxItem {
                client_temp_id: o.client_temp_id,
                channel_id: o.channel_id,
                text: o.text,
                payload_json: o.payload_json,
                state: o.state.as_str().to_string(),
                retry_count: o.retry_count,
                last_error: o.last_error,
                created_at: o.created_at,
            })
            .collect())
    }

    pub fn update_outbox_state(
        &self,
        client_temp_id: String,
        channel_id: String,
        state: String,
        retry_count: u32,
        last_error: Option<String>,
    ) -> Result<(), FfiError> {
        let parsed = OutboxState::parse_str(&state);
        let now = self.clock.now_unix_ms();
        self.store.update_outbox_state(
            &client_temp_id,
            parsed,
            retry_count,
            last_error.as_deref(),
            now,
        )?;
        self.emit_event(FfiCoreEvent::OutboxStatusChanged {
            client_temp_id,
            channel_id: canonicalize_channel_id(&channel_id),
            state: parsed.as_str().to_string(),
            error: last_error,
        });
        Ok(())
    }

    pub fn remove_outbox_item(&self, client_temp_id: String) -> Result<(), FfiError> {
        self.store.remove_outbox(&client_temp_id)?;
        Ok(())
    }

    pub fn mark_view_once_consumed(
        &self,
        channel_id: String,
        message_id: String,
    ) -> Result<(), FfiError> {
        self.store.mark_view_once_consumed(&message_id, None)?;
        self.emit_event(FfiCoreEvent::ViewOnceConsumed {
            channel_id: canonicalize_channel_id(&channel_id),
            message_id,
        });
        Ok(())
    }

    pub fn wipe_sensitive_session_data(&self) -> Result<(), FfiError> {
        let _ = self.secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
        self.http.set_bearer_token(None);
        self.store.wipe_sensitive_session_data()?;
        Ok(())
    }
}

impl AstraCoreHandle {
    fn emit_event(&self, ev: FfiCoreEvent) {
        // Clone Arc under lock and release immediately before crossing FFI boundary!
        let listener = self.listener.lock().clone();
        if let Some(listener) = listener {
            listener.on_core_event(ev);
        }
    }
}

fn normalize_media_rel_path(url_or_path: &str) -> String {
    let trimmed = url_or_path.trim();
    if trimmed.starts_with("/uploads/") || trimmed.starts_with("/downloads/") {
        return trimmed.to_string();
    }
    if let Some(idx) = trimmed.find("/uploads/") {
        return trimmed[idx..].to_string();
    }
    if let Some(idx) = trimmed.find("/downloads/") {
        return trimmed[idx..].to_string();
    }
    if trimmed.starts_with("uploads/") || trimmed.starts_with("downloads/") {
        return format!("/{trimmed}");
    }
    trimmed.to_string()
}

fn message_to_ffi(m: NexusMessage) -> FfiMessageItem {
    let is_e2ee = m.is_e2ee();
    let view_once = m.is_view_once();
    let view_once_consumed = m.view_once_consumed.unwrap_or(false);
    let display = m.display_text().to_string();
    FfiMessageItem {
        id: m.id,
        channel_id: m.channel_id,
        user_id: m.user_id,
        display_name: m.display_name,
        text: display,
        timestamp: m.timestamp,
        is_e2ee,
        view_once,
        view_once_consumed,
    }
}

// Keep unused import check clean when `PasswordLoginOutcome` is referenced in tests or future hooks.
#[allow(dead_code)]
fn _assert_auth_types_linked(_: Option<PasswordLoginOutcome>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MemSecrets(Mutex<HashMap<String, Vec<u8>>>);
    impl PlatformSecretStore for MemSecrets {
        fn get_secret(&self, key: String) -> FfiSecretReadResult {
            match self.0.lock().get(&key).cloned() {
                Some(bytes) => FfiSecretReadResult::Found { bytes },
                None => FfiSecretReadResult::NotFound,
            }
        }
        fn set_secret(&self, key: String, value: Vec<u8>) -> bool {
            self.0.lock().insert(key, value);
            true
        }
        fn delete_secret(&self, key: String) {
            self.0.lock().remove(&key);
        }
    }

    struct FixedClock(i64);
    impl PlatformClock for FixedClock {
        fn now_unix_ms(&self) -> i64 {
            self.0
        }
    }

    struct CountingListener(AtomicUsize);
    impl CoreEventListener for CountingListener {
        fn on_core_event(&self, _event: FfiCoreEvent) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn ffi_handle_e2ee_pkcs8_attachments_pins_and_sqlite_roundtrip() {
        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "https://arlekin.com.ru:8443".into(),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        handle.set_event_listener(Some(Box::new(CountingListener(AtomicUsize::new(0)))));

        assert_eq!(
            handle.schema_version().unwrap(),
            astra_core::store::CURRENT_SCHEMA_VERSION
        );
        assert!(!handle.is_route_16k_capped());

        // 1. Keypair generation + PKCS#8 roundtrip (AndroidKeyStore backward-compatibility)
        let alice = generate_e2ee_keypair().unwrap();
        let alice_from_pkcs8 = import_e2ee_keypair_pkcs8(alice.pkcs8_b64.clone()).unwrap();
        assert_eq!(alice_from_pkcs8.public_key_b64, alice.public_key_b64);
        assert_eq!(
            alice_from_pkcs8.private_scalar_bytes,
            alice.private_scalar_bytes
        );
        assert_eq!(
            export_e2ee_keypair_pkcs8(alice.private_scalar_bytes.clone()).unwrap(),
            alice.pkcs8_b64
        );

        let bob = generate_e2ee_keypair().unwrap();

        // 2. DM E2EE envelope + Safety Number
        let env_json = handle
            .encrypt_dm_envelope_json(
                alice.private_scalar_bytes.clone(),
                "Привет из Kotlin/Swift UniFFI!".into(),
                bob.public_key_b64.clone(),
                "dm:usr_1_usr_2".into(),
                vec![],
            )
            .unwrap();
        let dec = handle
            .decrypt_dm_envelope_json(
                bob.private_scalar_bytes.clone(),
                env_json,
                "dm:usr_2_usr_1".into(),
                false,
                None,
            )
            .unwrap();
        assert_eq!(dec, "Привет из Kotlin/Swift UniFFI!");

        let fp_a = compute_safety_number(
            "usr_1".into(),
            alice.public_key_b64.clone(),
            "usr_2".into(),
            bob.public_key_b64.clone(),
        );
        let fp_b = compute_safety_number(
            "usr_2".into(),
            bob.public_key_b64.clone(),
            "usr_1".into(),
            alice.public_key_b64.clone(),
        );
        assert_eq!(fp_a.emojis, fp_b.emojis);
        assert_eq!(fp_a.formatted_digits, fp_b.formatted_digits);
        assert_eq!(fp_a.emojis.len(), 6);
        assert_eq!(fp_a.groups.len(), 6);

        // 3. E2EE attachment roundtrip
        let raw_media = b"binary-photo-payload-0123456789".to_vec();
        let enc_att = handle.encrypt_attachment_bytes(raw_media.clone()).unwrap();
        assert_ne!(enc_att.ciphertext, raw_media);
        let dec_att = handle
            .decrypt_attachment_bytes(enc_att.ciphertext, enc_att.key_b64, enc_att.iv_b64)
            .unwrap();
        assert_eq!(dec_att, raw_media);

        // 4. TOFU peer key pin change detection & verification
        let p1 = handle
            .inspect_e2ee_peer_pin("usr_1".into(), "usr_2".into(), bob.public_key_b64.clone())
            .unwrap();
        assert!(!p1.key_changed);
        assert!(!p1.verified);

        let bob_rotated = generate_e2ee_keypair().unwrap();
        let p2 = handle
            .inspect_e2ee_peer_pin(
                "usr_1".into(),
                "usr_2".into(),
                bob_rotated.public_key_b64.clone(),
            )
            .unwrap();
        assert!(p2.key_changed);
        assert_eq!(
            p2.previous_key.as_deref(),
            Some(bob.public_key_b64.as_str())
        );

        handle
            .trust_e2ee_peer_pin(
                "usr_1".into(),
                "usr_2".into(),
                bob_rotated.public_key_b64.clone(),
                true,
            )
            .unwrap();
        let p3 = handle
            .inspect_e2ee_peer_pin("usr_1".into(), "usr_2".into(), bob_rotated.public_key_b64)
            .unwrap();
        assert!(!p3.key_changed);
        assert!(p3.verified);

        // 5. Batch SQLite WAL + FTS5 + Outbox + meta
        handle
            .upsert_channels_batch_json(r#"[{"id":"general","name":"Общий","type":"text"}]"#.into())
            .unwrap();
        handle
            .upsert_messages_batch_json(
                r#"[{"id":"m1","channelId":"general","userId":"usr_1","displayName":"Alice","text":"Проверка полнотекстового поиска FTS5","timestamp":1730000001000}]"#.into(),
            )
            .unwrap();
        let raw_msgs = handle.list_messages_json("general".into(), 50).unwrap();
        assert_eq!(raw_msgs.len(), 1);
        let hits = handle
            .search_messages_fts("полнотекстового".into(), Some("general".into()), 20)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "m1");

        handle
            .queue_outbox_message(
                "tmp_ffi_1".into(),
                "dm:usr_1_usr_2".into(),
                "Secret plaintext".into(),
                r#"{"clientTempId":"tmp_ffi_1"}"#.into(),
                true,
                None,
            )
            .unwrap();
        let outbox = handle.list_outbox_fifo().unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].text, "🔒 Зашифрованное сообщение");
        assert_eq!(outbox[0].payload_json, r#"{"clientTempId":"tmp_ffi_1"}"#);
        handle.remove_outbox_item("tmp_ffi_1".into()).unwrap();
        assert!(handle.list_outbox_fifo().unwrap().is_empty());

        handle
            .set_meta("legacy_android_cache_migrated".into(), "1".into())
            .unwrap();
        assert_eq!(
            handle
                .get_meta("legacy_android_cache_migrated".into())
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn reentrant_event_listener_never_deadlocks_and_deduplicates_origin_writes() {
        use std::sync::Weak;

        struct ReentrantListener {
            handle_slot: Mutex<Weak<AstraCoreHandle>>,
            calls: Arc<AtomicUsize>,
        }
        impl CoreEventListener for ReentrantListener {
            fn on_core_event(&self, _event: FfiCoreEvent) {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0
                    && let Some(h) = self.handle_slot.lock().upgrade()
                {
                    // Re-enter AstraCoreHandle synchronously from inside on_core_event!
                    // Previously deadlocked permanently on non-reentrant parking_lot::Mutex!
                    h.set_active_origin("https://arlekin.com.ru:2053".into());
                    h.set_event_listener(None);
                }
            }
        }

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "https://arlekin.com.ru:8443".into(),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        let calls = Arc::new(AtomicUsize::new(0));
        let listener = ReentrantListener {
            handle_slot: Mutex::new(Arc::downgrade(&handle)),
            calls: calls.clone(),
        };
        handle.set_event_listener(Some(Box::new(listener)));

        // Identical origin -> must be a no-op (zero events!)
        handle.set_active_origin("https://arlekin.com.ru:8443".into());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Changing origin triggers callback which synchronously re-enters set_active_origin + set_event_listener(None)
        handle.set_active_origin("https://arlekin.com.ru:9443".into());
        assert!(calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(handle.active_origin(), "https://arlekin.com.ru:2053");
    }

    #[tokio::test]
    async fn transient_secret_store_error_preserves_session_and_never_triggers_invalid_token() {
        struct FlakySecrets;
        impl PlatformSecretStore for FlakySecrets {
            fn get_secret(&self, _key: String) -> FfiSecretReadResult {
                FfiSecretReadResult::TransientError {
                    message: "errSecInteractionNotAllowed".into(),
                }
            }
            fn set_secret(&self, _key: String, _value: Vec<u8>) -> bool {
                panic!("must never overwrite secret during transient read error!");
            }
            fn delete_secret(&self, _key: String) {
                panic!("must never delete secret during transient read error!");
            }
        }

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "https://arlekin.com.ru:8443".into(),
            Box::new(FlakySecrets),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        let ver = handle.verify_session(None).await.expect("verify");
        assert!(matches!(
            ver,
            FfiVerifySessionOutcome::TransientSecretStoreError { .. }
        ));

        let res = handle.restore_session(None).await.expect("restore");
        assert!(matches!(
            res,
            FfiSessionRestoreOutcome::TransientSecretStoreError { .. }
        ));
    }

    #[tokio::test]
    async fn verify_session_wipes_previous_user_sqlite_data_on_account_switch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"success":true,"user":{"id":"usr_b","username":"bob","displayName":"Bob"}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            format!("http://{addr}"),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        // Populate SQLite with User A's cached session data
        handle
            .set_meta(
                "current_user_json".into(),
                r#"{"id":"usr_a","username":"alice","displayName":"Alice"}"#.into(),
            )
            .unwrap();
        handle
            .upsert_channels_batch_json(
                r#"[{"id":"dm:usr_a_usr_z","name":"Secret DM","type":"dm"}]"#.into(),
            )
            .unwrap();
        handle
            .upsert_messages_batch_json(
                r#"[{"id":"m_a1","channelId":"dm:usr_a_usr_z","userId":"usr_a","displayName":"Alice","text":"Alice private message","timestamp":1730000001000}]"#.into(),
            )
            .unwrap();
        handle
            .queue_outbox_message(
                "tmp_a1".into(),
                "dm:usr_a_usr_z".into(),
                "Queued by Alice".into(),
                r#"{"clientTempId":"tmp_a1"}"#.into(),
                false,
                None,
            )
            .unwrap();

        let outcome = handle
            .verify_session(Some("token_bob".into()))
            .await
            .expect("verify_session");
        assert!(matches!(outcome, FfiVerifySessionOutcome::Valid { .. }));

        assert!(
            handle.list_channels().unwrap().is_empty(),
            "User A's channels must be wiped when verify_session switches to User B"
        );
        assert!(
            handle
                .list_messages("dm:usr_a_usr_z".into(), 50)
                .unwrap()
                .is_empty(),
            "User A's messages must be wiped when verify_session switches to User B"
        );
        assert!(
            handle.list_outbox_fifo().unwrap().is_empty(),
            "User A's outbox must be wiped when verify_session switches to User B"
        );
        let cur_user = handle
            .get_meta("current_user_json".into())
            .unwrap()
            .unwrap();
        assert!(cur_user.contains("usr_b"));
        let users = handle.list_users_json().unwrap();
        assert!(
            users.iter().any(|u| u.contains("usr_b")),
            "User B must be upserted into SQLite users table"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn upload_file_chunked_rejects_empty_and_oversized_files_before_reading() {
        use astra_core::config::MAX_UPLOAD_BYTES;

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "http://127.0.0.1:1".into(),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        let base = std::env::temp_dir().join(format!(
            "astra_ffi_upload_size_test_{}_{}",
            std::process::id(),
            1_730_000_000_000u64
        ));
        std::fs::create_dir_all(&base).unwrap();

        // 1. Empty 0-byte file must be rejected as InvalidArgument before hitting auth/network
        let empty_path = base.join("empty.bin");
        std::fs::File::create(&empty_path).unwrap();
        let empty_res = handle
            .upload_file_chunked(
                empty_path.to_string_lossy().into_owned(),
                "empty.bin".into(),
                "application/octet-stream".into(),
                false,
                false,
            )
            .await;
        assert!(
            matches!(empty_res, Err(FfiError::InvalidArgument { .. })),
            "expected InvalidArgument for empty file before auth/network, got: {empty_res:?}"
        );

        // 2. Sparse file > MAX_UPLOAD_BYTES must fail with SizeLimitExceeded BEFORE reading or auth
        let oversized_path = base.join("oversized.bin");
        let f_over = std::fs::File::create(&oversized_path).unwrap();
        f_over.set_len((MAX_UPLOAD_BYTES + 1) as u64).unwrap();
        let over_res = handle
            .upload_file_chunked(
                oversized_path.to_string_lossy().into_owned(),
                "oversized.bin".into(),
                "video/mp4".into(),
                false,
                false,
            )
            .await;
        assert!(
            matches!(over_res, Err(FfiError::Network { ref msg }) if msg.contains("size limit exceeded")),
            "expected SizeLimitExceeded before reading oversized file, got: {over_res:?}"
        );

        // 3. Sparse file of exact MAX_UPLOAD_BYTES with encrypt_e2ee=true exceeds limit due to 16B GCM tag
        let exact_e2ee_path = base.join("exact_e2ee.bin");
        let f_exact = std::fs::File::create(&exact_e2ee_path).unwrap();
        f_exact.set_len(MAX_UPLOAD_BYTES as u64).unwrap();
        let e2ee_res = handle
            .upload_file_chunked(
                exact_e2ee_path.to_string_lossy().into_owned(),
                "exact_e2ee.bin".into(),
                "video/mp4".into(),
                false,
                true,
            )
            .await;
        assert!(
            matches!(e2ee_res, Err(FfiError::Network { ref msg }) if msg.contains("size limit exceeded")),
            "expected SizeLimitExceeded accounting for 16B AES-GCM tag before reading, got: {e2ee_res:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn download_media_chunked_to_file_uses_unique_temp_files_and_cleans_up() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Arc<Vec<u8>> = Arc::new((0..32_768usize).map(|i| (i % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = payload.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = p_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let query = target.split('?').nth(1).unwrap_or("");
                    let mut offset = 0usize;
                    let mut len = data.len();
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            if k == "offset" {
                                offset = v.parse().unwrap_or(0);
                            } else if k == "len" {
                                len = v.parse().unwrap_or(data.len());
                            }
                        }
                    }
                    let end = (offset + len).min(data.len());
                    let slice = &data[offset..end];
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Total-Size: {}\r\nX-Mime-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            format!("http://{addr}"),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        let base = std::env::temp_dir().join(format!(
            "astra_ffi_dl_tmp_test_{}_{}",
            std::process::id(),
            1_730_000_000_001u64
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let dest = base.join("media.bin");
        let dest_str = dest.to_string_lossy().into_owned();

        // 1. Pre-existing fixed `.astra_ffi_tmp` collision must NOT break downloads
        //    (proves each download uses a per-call unique temp filename).
        let legacy_fixed_tmp = base.join("media.bin.astra_ffi_tmp");
        std::fs::create_dir_all(&legacy_fixed_tmp).unwrap();

        let mut tasks = Vec::new();
        for _ in 0..6 {
            let h = handle.clone();
            let d = dest_str.clone();
            tasks.push(tokio::spawn(async move {
                h.download_media_chunked_to_file("/uploads/test_media.bin".into(), d, false, 0)
                    .await
            }));
        }
        for t in tasks {
            let res = t.await.unwrap().expect("concurrent download must succeed");
            assert_eq!(res.bytes_written, payload.len() as u64);
        }
        assert_eq!(std::fs::read(&dest).unwrap(), *payload);

        // 2. When rename fails (dest is a directory), download returns Err and leaves no `.astra_ffi_tmp.*` behind.
        let dir_dest = base.join("cannot_overwrite_dir");
        std::fs::create_dir_all(&dir_dest).unwrap();
        let err = handle
            .download_media_chunked_to_file(
                "/uploads/test_media.bin".into(),
                dir_dest.to_string_lossy().into_owned(),
                false,
                0,
            )
            .await;
        assert!(matches!(err, Err(FfiError::Storage { .. })));

        for entry in std::fs::read_dir(&base).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".astra_ffi_tmp."),
                "unexpected leftover temp file: {name}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
        srv.abort();
    }
}
