#![allow(unsafe_code)]

use std::collections::BTreeMap;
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
    decrypt_e2ee_key_backup, encrypt_attachment_bytes, encrypt_e2ee_key_backup,
};
use astra_core::error::{CoreError, CoreResult};
use astra_core::models::{
    AuthLoginRequest, E2eeAttachmentMetaItem, E2eeEnvelope, NexusChannel, NexusMessage, NexusUser,
    OutboxItem, OutboxState, QrPollStatus, canonicalize_channel_id, normalize_reset_code,
    validate_password, validate_register_inputs, validate_reset_password_inputs, validate_username,
};
use astra_core::net::{
    AstraHttpClient, ChunkedUploadRequest, VerifySessionStrictResult,
    format_reset_endpoint_http_error,
};
use astra_core::store::LocalStore;

uniffi::setup_scaffolding!();

static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const META_KEY_ANDROID_VOICE_DSP: &str = "astra.voice_dsp.v1";
const META_KEY_ANDROID_PEER_VOLUMES: &str = "astra.peer_volumes.v1";
const MAX_AUDIO_VOLUME_PCT: u32 = 200;
const SOFT_LIMITER_KNEE: f32 = 0.85;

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

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAdminDeleteUserResult {
    pub success: bool,
    pub deleted_user_id: String,
    pub username: Option<String>,
    pub invalidated_sessions: u32,
    pub username_quarantined_until: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAdminResetCodeResult {
    pub success: bool,
    pub user_id: String,
    pub reset_code: String,
    pub expires_at: Option<i64>,
    pub reset_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiResetPasswordResult {
    pub success: bool,
    pub message: Option<String>,
    pub invalidated_sessions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiUsernameAvailability {
    pub available: bool,
    pub status: String,
    pub username: String,
    pub reason: Option<String>,
    pub released_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiQrPreview {
    pub ok: bool,
    pub qr_id: String,
    pub status: String,
    pub device_info: String,
    pub ip: String,
    pub created_at: Option<i64>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiRecoveryCodesStatus {
    pub ok: bool,
    pub remaining: u32,
    pub total: u32,
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiRecoveryCodesGenerated {
    pub ok: bool,
    pub codes: Vec<String>,
    pub remaining: u32,
    pub total: u32,
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTwoFactorBackupRegen {
    pub ok: bool,
    pub enabled: bool,
    pub backup_codes: Vec<String>,
    pub backup_codes_left: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAdminReset2faResult {
    pub success: bool,
    pub user_id: String,
    pub username: Option<String>,
    pub invalidated_sessions: u32,
    pub totp_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTgAuthConfig {
    pub ok: bool,
    pub bot_username: String,
    pub bot_url: String,
    pub require_tg_verification: bool,
    pub proxy_enabled: bool,
    pub proxy_host: String,
    pub proxy_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTgProxyInfo {
    pub ok: bool,
    pub server: String,
    pub port: u16,
    pub secret: String,
    pub proxy_url: String,
    pub domain: String,
    pub expires_at: i64,
    pub ttl_sec: u32,
    pub reused: bool,
}

impl From<astra_core::models::TgProxyInfo> for FfiTgProxyInfo {
    fn from(v: astra_core::models::TgProxyInfo) -> Self {
        Self {
            ok: v.ok,
            server: v.server,
            port: v.port,
            secret: v.secret,
            proxy_url: v.proxy_url,
            domain: v.domain,
            expires_at: v.expires_at,
            ttl_sec: v.ttl_sec,
            reused: v.reused,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTgVerifyStart {
    pub ok: bool,
    pub token: String,
    pub bot_username: String,
    pub deep_link: String,
    pub expires_at: i64,
    pub ttl_sec: u32,
    pub status: String,
    pub proxy: Option<FfiTgProxyInfo>,
}

impl From<astra_core::models::TgVerifyStartResponse> for FfiTgVerifyStart {
    fn from(v: astra_core::models::TgVerifyStartResponse) -> Self {
        Self {
            ok: v.ok,
            token: v.token,
            bot_username: v.bot_username,
            deep_link: v.deep_link,
            expires_at: v.expires_at,
            ttl_sec: v.ttl_sec,
            status: v.status,
            proxy: v.proxy.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTgVerifyStatus {
    pub ok: bool,
    pub status: String,
    pub verified: bool,
    pub expires_at: i64,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTgResetRequestResult {
    pub ok: bool,
    pub sent: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiUserTelegramStatus {
    pub ok: bool,
    pub linked: bool,
    pub linked_at: Option<i64>,
    pub bot_username: String,
    pub require_tg_verification: bool,
    pub proxy_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiUserTgLinkStatus {
    pub ok: bool,
    pub status: String,
    pub linked: bool,
    pub verified: bool,
    pub expires_at: i64,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase", default)]
pub struct FfiVoiceDspSettings {
    pub input_gain_pct: u32,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub auto_gain_control: bool,
    pub ns_strength_pct: u32,
    pub voice_gate_pct: u32,
    pub eq_low_db: i32,
    pub eq_mid_db: i32,
    pub eq_high_db: i32,
    pub ptt_mode: bool,
}

impl Default for FfiVoiceDspSettings {
    fn default() -> Self {
        Self {
            input_gain_pct: 100,
            echo_cancellation: true,
            noise_suppression: true,
            auto_gain_control: true,
            ns_strength_pct: 90,
            voice_gate_pct: 20,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            ptt_mode: false,
        }
    }
}

impl FfiVoiceDspSettings {
    fn sanitized(self) -> Self {
        Self {
            input_gain_pct: self.input_gain_pct.min(MAX_AUDIO_VOLUME_PCT),
            echo_cancellation: self.echo_cancellation,
            noise_suppression: self.noise_suppression,
            auto_gain_control: self.auto_gain_control,
            ns_strength_pct: self.ns_strength_pct.min(100),
            voice_gate_pct: self.voice_gate_pct.min(80),
            eq_low_db: self.eq_low_db.clamp(-12, 12),
            eq_mid_db: self.eq_mid_db.clamp(-12, 12),
            eq_high_db: self.eq_high_db.clamp(-12, 12),
            ptt_mode: self.ptt_mode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPeerVolumeEntry {
    pub user_id: String,
    pub volume_pct: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiDecryptedE2eeBackup {
    pub user_id: String,
    pub username: String,
    pub public_key_b64: String,
    pub private_scalar_bytes: Vec<u8>,
    pub pkcs8_b64: String,
    pub created_at_ms: i64,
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

#[uniffi::export]
pub fn normalize_password_reset_code(raw: String) -> String {
    normalize_reset_code(&raw)
}

#[uniffi::export]
pub fn validate_password_reset_inputs(
    username: String,
    reset_code: String,
    new_password: String,
) -> Result<(), FfiError> {
    validate_reset_password_inputs(&username, &reset_code, &new_password)
        .map(|_| ())
        .map_err(|msg| FfiError::InvalidArgument { msg })
}

#[uniffi::export]
pub fn validate_username_input(username: String) -> Result<String, FfiError> {
    validate_username(&username).map_err(|msg| FfiError::InvalidArgument { msg })
}

#[uniffi::export]
pub fn validate_password_input(password: String) -> Result<(), FfiError> {
    validate_password(&password).map_err(|msg| FfiError::InvalidArgument { msg })
}

#[uniffi::export]
pub fn validate_register_inputs_ffi(
    display_name: String,
    username: String,
    password: String,
) -> Result<String, FfiError> {
    validate_register_inputs(&display_name, &username, &password)
        .map(|(_, clean_user)| clean_user)
        .map_err(|msg| FfiError::InvalidArgument { msg })
}

#[uniffi::export]
pub fn format_reset_endpoint_error(status: u16, body: String, endpoint_label: String) -> String {
    let err = CoreError::HttpStatus { status, body };
    format_reset_endpoint_http_error(&err, &endpoint_label)
}

#[inline]
fn soft_limit_sample_internal(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= SOFT_LIMITER_KNEE {
        return sample;
    }
    let headroom = 1.0 - SOFT_LIMITER_KNEE;
    let excess = abs - SOFT_LIMITER_KNEE;
    (sample.signum() * (SOFT_LIMITER_KNEE + headroom * (excess / headroom).tanh())).clamp(-1.0, 1.0)
}

#[uniffi::export]
pub fn apply_audio_gain_soft_limit_sample(sample: f32, gain_pct: u32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let clamped_pct = gain_pct.min(MAX_AUDIO_VOLUME_PCT);
    if clamped_pct == 0 {
        return 0.0;
    }
    if clamped_pct == 100 {
        return sample.clamp(-1.0, 1.0);
    }
    let gain = clamped_pct as f32 / 100.0;
    if clamped_pct < 100 {
        (sample.clamp(-1.0, 1.0) * gain).clamp(-1.0, 1.0)
    } else {
        soft_limit_sample_internal(sample * gain)
    }
}

#[uniffi::export]
pub fn process_pcm16_le_gain_soft_limit(pcm_le_bytes: Vec<u8>, gain_pct: u32) -> Vec<u8> {
    let clamped_pct = gain_pct.min(MAX_AUDIO_VOLUME_PCT);
    if clamped_pct == 100 {
        return pcm_le_bytes;
    }
    if clamped_pct == 0 {
        let mut out = pcm_le_bytes;
        let even_len = out.len() - (out.len() % 2);
        out[..even_len].fill(0);
        return out;
    }
    let mut out = Vec::with_capacity(pcm_le_bytes.len());
    let (chunks, rem) = pcm_le_bytes.as_chunks::<2>();
    for pair in chunks {
        let raw = i16::from_le_bytes(*pair);
        let norm = (f32::from(raw) / 32768.0).clamp(-1.0, 1.0);
        let scaled = apply_audio_gain_soft_limit_sample(norm, clamped_pct);
        let q = (scaled * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    if !rem.is_empty() {
        out.extend_from_slice(rem);
    }
    out
}

#[uniffi::export]
pub fn encrypt_e2ee_key_backup_bytes(
    private_scalar: Vec<u8>,
    user_id: String,
    username: String,
    passphrase: String,
    now_ms: i64,
) -> Result<Vec<u8>, FfiError> {
    let id = identity_from_scalar_or_pkcs8(&private_scalar)?;
    Ok(encrypt_e2ee_key_backup(
        &id,
        &user_id,
        &username,
        &passphrase,
        now_ms,
    )?)
}

#[uniffi::export]
pub fn decrypt_e2ee_key_backup_bytes(
    encrypted_bytes: Vec<u8>,
    passphrase: String,
) -> Result<FfiDecryptedE2eeBackup, FfiError> {
    let dec = decrypt_e2ee_key_backup(&encrypted_bytes, &passphrase)?;
    Ok(FfiDecryptedE2eeBackup {
        user_id: dec.user_id,
        username: dec.username,
        public_key_b64: dec.public_key_b64,
        private_scalar_bytes: dec.identity.to_raw_private_bytes().to_vec(),
        pkcs8_b64: dec.identity.to_pkcs8_base64()?,
        created_at_ms: dec.created_at_ms,
    })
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
        let clean_2fa = totp_code
            .map(|c| c.trim().replace([' ', '-'], ""))
            .filter(|c| !c.is_empty());
        let has_2fa = clean_2fa.is_some();
        let (eff_totp, eff_backup) = match clean_2fa.as_deref() {
            Some(code) if code.len() == 6 && code.chars().all(|ch| ch.is_ascii_digit()) => {
                (Some(code.to_string()), None)
            }
            Some(code) => (None, Some(code.to_string())),
            None => (None, None),
        };
        let clean_temp = temp_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let is_2fa_step2_only = clean_temp.is_some() && has_2fa;
        if !is_2fa_step2_only && (clean_user.is_empty() || password.is_empty()) {
            return Err(FfiError::InvalidArgument {
                msg: "Введите логин и пароль".to_string(),
            });
        }

        let req = AuthLoginRequest {
            username: clean_user,
            password,
            totp_code: eff_totp.clone(),
            totp: eff_totp.clone(),
            code: clean_2fa.clone(),
            backup_code: eff_backup,
            temp_token: clean_temp,
            device_info: Some(
                device_info
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Android • Astra Nexus (Rust Core)".to_string()),
            ),
        };

        let resp = match self.http.login(&req).await {
            Ok(r) => r,
            Err(
                err @ CoreError::HttpStatus {
                    status: 400 | 401, ..
                },
            ) if has_2fa => {
                let msg = err.api_error_message();
                let lower = msg.to_lowercase();
                if lower.contains("истек")
                    || lower.contains("истёк")
                    || lower.contains("expired")
                    || lower.contains("temp")
                {
                    return Err(err.into());
                }
                return Ok(FfiLoginOutcome::Invalid2Fa { message: msg });
            }
            Err(err) => return Err(err.into()),
        };
        if resp.requires_2fa.unwrap_or(false) {
            let msg = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| "Введите 6-значный код двухфакторной защиты (2FA)".to_string());
            if has_2fa {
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

    pub async fn verify_login_2fa(
        &self,
        temp_token: String,
        code: String,
        device_info: Option<String>,
    ) -> Result<FfiLoginOutcome, FfiError> {
        let clean_temp = temp_token.trim().to_string();
        let clean_code = code.trim().replace([' ', '-'], "");
        if clean_temp.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Сессия подтверждения 2FA истекла. Войдите заново.".to_string(),
            });
        }
        if clean_code.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Введите 6-значный код или резервный код 2FA".to_string(),
            });
        }
        self.login_password(
            String::new(),
            String::new(),
            Some(clean_code),
            Some(clean_temp),
            device_info,
        )
        .await
    }

    pub async fn register_account(
        &self,
        display_name: String,
        username: String,
        password: String,
        avatar: String,
    ) -> Result<FfiAuthResult, FfiError> {
        self.register_account_with_tg(display_name, username, password, avatar, None)
            .await
    }

    pub async fn register_account_with_tg(
        &self,
        display_name: String,
        username: String,
        password: String,
        avatar: String,
        tg_verification_token: Option<String>,
    ) -> Result<FfiAuthResult, FfiError> {
        let (clean_display, clean_user) =
            validate_register_inputs(&display_name, &username, &password)
                .map_err(|msg| FfiError::InvalidArgument { msg })?;
        let resp = self
            .http
            .register_with_tg(
                &clean_display,
                &clean_user,
                &password,
                &avatar,
                tg_verification_token.as_deref(),
            )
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

    pub async fn preview_qr_login(&self, raw_qr_input: String) -> Result<FfiQrPreview, FfiError> {
        let resp = self.http.preview_qr_login(&raw_qr_input).await?;
        Ok(FfiQrPreview {
            ok: resp.ok,
            qr_id: resp.qr_id,
            status: resp.status,
            device_info: resp.device_info,
            ip: resp.ip,
            created_at: resp.created_at,
            expires_at: resp.expires_at,
        })
    }

    pub async fn check_username_availability(
        &self,
        username: String,
    ) -> Result<FfiUsernameAvailability, FfiError> {
        let resp = self.auth.check_username_availability(&username).await?;
        Ok(FfiUsernameAvailability {
            available: resp.available,
            status: resp.status,
            username: resp.username,
            reason: resp.reason,
            released_at: resp.released_at,
        })
    }

    pub async fn fetch_recovery_codes_status(&self) -> Result<FfiRecoveryCodesStatus, FfiError> {
        let resp = self.http.fetch_recovery_codes_status().await?;
        Ok(FfiRecoveryCodesStatus {
            ok: resp.ok,
            remaining: resp.remaining,
            total: resp.total,
            created_at: resp.created_at,
        })
    }

    pub async fn generate_recovery_codes(
        &self,
        password: String,
        totp_code: Option<String>,
    ) -> Result<FfiRecoveryCodesGenerated, FfiError> {
        let resp = self
            .http
            .generate_recovery_codes(&password, totp_code.as_deref())
            .await?;
        Ok(FfiRecoveryCodesGenerated {
            ok: resp.ok,
            codes: resp.codes,
            remaining: resp.remaining,
            total: resp.total,
            created_at: resp.created_at,
        })
    }

    pub async fn regenerate_2fa_backup_codes(
        &self,
        password: String,
        code: String,
    ) -> Result<FfiTwoFactorBackupRegen, FfiError> {
        let resp = self
            .http
            .regenerate_2fa_backup_codes(&password, &code)
            .await?;
        Ok(FfiTwoFactorBackupRegen {
            ok: resp.ok,
            enabled: resp.enabled,
            backup_codes: resp.backup_codes,
            backup_codes_left: resp.backup_codes_left,
        })
    }

    pub async fn fetch_tg_auth_config(&self) -> Result<FfiTgAuthConfig, FfiError> {
        let r = self.http.fetch_tg_auth_config().await?;
        Ok(FfiTgAuthConfig {
            ok: r.ok,
            bot_username: r.bot_username,
            bot_url: r.bot_url,
            require_tg_verification: r.require_tg_verification,
            proxy_enabled: r.proxy_enabled,
            proxy_host: r.proxy_host,
            proxy_port: r.proxy_port,
        })
    }

    pub async fn start_tg_register_verify(
        &self,
        username: Option<String>,
        with_proxy: bool,
    ) -> Result<FfiTgVerifyStart, FfiError> {
        let r = self
            .http
            .start_tg_register_verify(username.as_deref(), with_proxy)
            .await?;
        Ok(r.into())
    }

    pub async fn poll_tg_register_verify_status(
        &self,
        token: String,
    ) -> Result<FfiTgVerifyStatus, FfiError> {
        let r = self.http.poll_tg_register_verify_status(&token).await?;
        Ok(FfiTgVerifyStatus {
            ok: r.ok,
            status: r.status,
            verified: r.verified,
            expires_at: r.expires_at,
            error_message: r.error_message,
        })
    }

    pub async fn request_tg_temp_proxy(
        &self,
        token: Option<String>,
        rotate: bool,
    ) -> Result<FfiTgProxyInfo, FfiError> {
        let r = self
            .http
            .request_tg_temp_proxy(token.as_deref(), rotate)
            .await?;
        Ok(r.into())
    }

    pub async fn request_tg_password_reset(
        &self,
        username: String,
    ) -> Result<FfiTgResetRequestResult, FfiError> {
        let r = self.http.request_tg_password_reset(&username).await?;
        Ok(FfiTgResetRequestResult {
            ok: r.ok,
            sent: r.sent,
            message: r.message,
        })
    }

    pub async fn fetch_user_telegram_status(&self) -> Result<FfiUserTelegramStatus, FfiError> {
        let r = self.http.fetch_user_telegram_status().await?;
        Ok(FfiUserTelegramStatus {
            ok: r.ok,
            linked: r.linked,
            linked_at: r.linked_at,
            bot_username: r.bot_username,
            require_tg_verification: r.require_tg_verification,
            proxy_enabled: r.proxy_enabled,
        })
    }

    pub async fn start_user_telegram_link(
        &self,
        with_proxy: bool,
    ) -> Result<FfiTgVerifyStart, FfiError> {
        let r = self.http.start_user_telegram_link(with_proxy).await?;
        Ok(r.into())
    }

    pub async fn poll_user_telegram_link_status(
        &self,
        token: String,
    ) -> Result<FfiUserTgLinkStatus, FfiError> {
        let r = self.http.poll_user_telegram_link_status(&token).await?;
        Ok(FfiUserTgLinkStatus {
            ok: r.ok,
            status: r.status,
            linked: r.linked,
            verified: r.verified,
            expires_at: r.expires_at,
            error_message: r.error_message,
        })
    }

    pub async fn unlink_user_telegram(
        &self,
        current_password: String,
        totp_code: Option<String>,
    ) -> Result<bool, FfiError> {
        let r = self
            .http
            .unlink_user_telegram(&current_password, totp_code.as_deref())
            .await?;
        Ok(r.linked)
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

    pub fn sync_current_user_meta(&self, user_json: String) -> Result<(), FfiError> {
        let parsed: NexusUser =
            serde_json::from_str(&user_json).map_err(|e| FfiError::InvalidArgument {
                msg: format!("invalid current user json: {e}"),
            })?;
        if parsed.id.trim().is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "current_user_json missing user id".to_string(),
            });
        }
        self.store.set_meta("current_user_json", &user_json)?;
        Ok(())
    }

    // --- Admin Non-Ban Account Deletion & One-Time Password Reset ---

    pub async fn admin_delete_user(
        &self,
        user_id: String,
    ) -> Result<FfiAdminDeleteUserResult, FfiError> {
        self.admin_delete_user_with_options(user_id, false).await
    }

    pub async fn admin_delete_user_with_options(
        &self,
        user_id: String,
        release_username_immediately: bool,
    ) -> Result<FfiAdminDeleteUserResult, FfiError> {
        let clean_id = user_id.trim().to_string();
        if clean_id.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Не указан ID пользователя для удаления".to_string(),
            });
        }
        self.ensure_admin_target_modifiable(
            &clean_id,
            "Нельзя удалить собственный аккаунт",
            "Нельзя удалить аккаунт разработчика",
        )
        .await?;

        let resp = self
            .http
            .admin_delete_user_with_options(&clean_id, release_username_immediately)
            .await?;
        let deleted_id = resp.deleted_user_id.clone();
        let store = self.store.clone();
        let deleted_id_for_db = deleted_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = store.delete_user(&deleted_id_for_db);
        })
        .await;

        Ok(FfiAdminDeleteUserResult {
            success: resp.success,
            deleted_user_id: deleted_id,
            username: resp.username,
            invalidated_sessions: resp.invalidated_sessions,
            username_quarantined_until: resp.username_quarantined_until,
        })
    }

    pub fn remove_deleted_user_from_cache(&self, user_id: String) -> Result<(), FfiError> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return Ok(());
        }
        self.store.delete_user(clean)?;
        Ok(())
    }

    pub fn wipe_local_account_deleted(&self, user_id: Option<String>) -> Result<(), FfiError> {
        self.http.set_bearer_token(None);
        self.auth.wipe_local_account_deleted(user_id.as_deref());
        self.emit_event(FfiCoreEvent::AuthStateChanged {
            authenticated: false,
            user_id: None,
            reason: Some("account_deleted".to_string()),
        });
        Ok(())
    }

    pub async fn admin_create_reset_code(
        &self,
        user_id: String,
    ) -> Result<FfiAdminResetCodeResult, FfiError> {
        let clean_id = user_id.trim().to_string();
        if clean_id.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Не указан ID пользователя для сброса пароля".to_string(),
            });
        }
        self.ensure_admin_target_modifiable(
            &clean_id,
            "Для смены собственного пароля используйте раздел «Безопасность» в настройках",
            "Нельзя создать код сброса пароля для разработчика",
        )
        .await?;

        let resp = self.http.admin_create_reset_code(&clean_id).await?;
        Ok(FfiAdminResetCodeResult {
            success: resp.success,
            user_id: resp.user_id,
            reset_code: resp.reset_code,
            expires_at: resp.expires_at,
            reset_url: resp.reset_url,
        })
    }

    pub async fn admin_reset_user_2fa(
        &self,
        user_id: String,
    ) -> Result<FfiAdminReset2faResult, FfiError> {
        let clean_id = user_id.trim().to_string();
        if clean_id.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "Не указан ID пользователя для сброса 2FA".to_string(),
            });
        }
        let store = self.store.clone();
        let caller_check = tokio::task::spawn_blocking(move || -> Result<(), String> {
            if let Ok(Some(raw)) = store.get_meta("current_user_json")
                && let Ok(me) = serde_json::from_str::<NexusUser>(&raw)
                && !me.role.trim().eq_ignore_ascii_case("developer")
            {
                return Err("Сброс 2FA пользователя доступен только разработчику".to_string());
            }
            Ok(())
        })
        .await
        .map_err(|e| FfiError::Storage {
            msg: format!("admin guard join error: {e}"),
        })?;
        caller_check.map_err(|msg| FfiError::InvalidArgument { msg })?;

        self.ensure_admin_target_modifiable(
            &clean_id,
            "Для отключения собственной 2FA используйте раздел «Безопасность»",
            "Нельзя сбросить 2FA другому разработчику",
        )
        .await?;

        let resp = self.http.admin_reset_user_2fa(&clean_id).await?;
        Ok(FfiAdminReset2faResult {
            success: resp.success,
            user_id: resp.user_id,
            username: resp.username,
            invalidated_sessions: resp.invalidated_sessions,
            totp_enabled: resp.totp_enabled,
        })
    }

    pub async fn reset_password_with_code(
        &self,
        username: String,
        reset_code: String,
        new_password: String,
    ) -> Result<FfiResetPasswordResult, FfiError> {
        let resp = self
            .auth
            .reset_password_with_code(&username, &reset_code, &new_password)
            .await?;
        Ok(FfiResetPasswordResult {
            success: resp.success,
            message: resp.message,
            invalidated_sessions: resp.invalidated_sessions,
        })
    }

    // --- Audio DSP & Per-User Volume Settings (Persistent Across Logout) ---

    pub fn get_voice_dsp_settings(&self) -> Result<FfiVoiceDspSettings, FfiError> {
        let raw = self.store.get_meta(META_KEY_ANDROID_VOICE_DSP)?;
        let parsed = raw
            .and_then(|s| serde_json::from_str::<FfiVoiceDspSettings>(&s).ok())
            .unwrap_or_default()
            .sanitized();
        Ok(parsed)
    }

    pub fn set_voice_dsp_settings(
        &self,
        settings: FfiVoiceDspSettings,
    ) -> Result<FfiVoiceDspSettings, FfiError> {
        let clean = settings.sanitized();
        let json = serde_json::to_string(&clean)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        self.store.set_meta(META_KEY_ANDROID_VOICE_DSP, &json)?;
        Ok(clean)
    }

    pub fn reset_input_gain_pct(&self) -> Result<FfiVoiceDspSettings, FfiError> {
        let mut settings = self.get_voice_dsp_settings()?;
        settings.input_gain_pct = 100;
        self.set_voice_dsp_settings(settings)
    }

    pub fn get_peer_volume_pct(&self, peer_user_id: String) -> Result<u32, FfiError> {
        let clean_uid = peer_user_id.trim();
        if clean_uid.is_empty() {
            return Ok(100);
        }
        let map = self.load_peer_volumes_map()?;
        Ok(map
            .get(clean_uid)
            .copied()
            .unwrap_or(100)
            .min(MAX_AUDIO_VOLUME_PCT))
    }

    pub fn set_peer_volume_pct(
        &self,
        peer_user_id: String,
        volume_pct: u32,
    ) -> Result<u32, FfiError> {
        let clean_uid = peer_user_id.trim();
        if clean_uid.is_empty() {
            return Err(FfiError::InvalidArgument {
                msg: "peer_user_id cannot be empty".to_string(),
            });
        }
        let clamped = volume_pct.min(MAX_AUDIO_VOLUME_PCT);
        let mut map = self.load_peer_volumes_map()?;
        if clamped == 100 {
            map.remove(clean_uid);
        } else {
            map.insert(clean_uid.to_string(), clamped);
        }
        let json = serde_json::to_string(&map)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        self.store.set_meta(META_KEY_ANDROID_PEER_VOLUMES, &json)?;
        Ok(clamped)
    }

    pub fn list_peer_volumes(&self) -> Result<Vec<FfiPeerVolumeEntry>, FfiError> {
        let map = self.load_peer_volumes_map()?;
        Ok(map
            .into_iter()
            .map(|(user_id, volume_pct)| FfiPeerVolumeEntry {
                user_id,
                volume_pct: volume_pct.min(MAX_AUDIO_VOLUME_PCT),
            })
            .collect())
    }
}

impl AstraCoreHandle {
    async fn ensure_admin_target_modifiable(
        &self,
        target_id: &str,
        self_error_msg: &'static str,
        dev_error_msg: &'static str,
    ) -> Result<(), FfiError> {
        let store = self.store.clone();
        let id_for_check = target_id.to_string();
        let guard_check = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let current_id = store
                .get_meta("current_user_json")
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<NexusUser>(&raw).ok())
                .map(|u| u.id);
            if current_id.as_deref() == Some(id_for_check.as_str()) {
                return Err(self_error_msg.to_string());
            }
            if let Ok(raw_users) = store.list_users_raw_json() {
                for raw in raw_users {
                    if let Ok(u) = serde_json::from_str::<NexusUser>(&raw)
                        && u.id == id_for_check
                        && matches!(
                            u.role.trim().to_ascii_lowercase().as_str(),
                            "developer" | "creator"
                        )
                    {
                        return Err(dev_error_msg.to_string());
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| FfiError::Storage {
            msg: format!("admin guard join error: {e}"),
        })?;
        guard_check.map_err(|msg| FfiError::InvalidArgument { msg })
    }

    fn load_peer_volumes_map(&self) -> Result<BTreeMap<String, u32>, FfiError> {
        let raw = self.store.get_meta(META_KEY_ANDROID_PEER_VOLUMES)?;
        let Some(raw_json) = raw else {
            return Ok(BTreeMap::new());
        };
        let parsed: BTreeMap<String, u32> = serde_json::from_str(&raw_json).unwrap_or_default();
        Ok(parsed
            .into_iter()
            .filter_map(|(k, v)| {
                let ck = k.trim().to_string();
                let cv = v.min(MAX_AUDIO_VOLUME_PCT);
                if ck.is_empty() || cv == 100 {
                    None
                } else {
                    Some((ck, cv))
                }
            })
            .collect())
    }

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

    #[tokio::test]
    async fn admin_delete_user_and_account_deleted_wipe_preserve_global_dsp_and_peer_volumes() {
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
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_str = String::from_utf8_lossy(&buf);
                    let first = req_str.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");
                    let (status, body) = match (method, path) {
                        ("DELETE", "/api/admin/users/usr_bob") => (
                            200,
                            r#"{"success":true,"deletedUserId":"usr_bob","username":"bob","invalidatedSessions":2,"usernameQuarantinedUntil":1732592000000}"#,
                        ),
                        ("DELETE", "/api/admin/users/usr_bob?releaseUsernameImmediately=1") => (
                            200,
                            r#"{"success":true,"deletedUserId":"usr_bob","username":"bob","invalidatedSessions":2,"usernameQuarantinedUntil":null}"#,
                        ),
                        ("POST", "/api/auth/2fa/verify-login") => (
                            200,
                            r#"{"success":true,"token":"tok_2fa_ok","user":{"id":"usr_me","username":"admin","displayName":"Admin","role":"admin"}}"#,
                        ),
                        _ => (404, r#"{"error":"Пользователь не найден"}"#),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

        handle.set_bearer_token(Some("tok_admin".into()));
        handle
            .sync_current_user_meta(
                r#"{"id":"usr_me","username":"admin","displayName":"Admin","role":"admin"}"#.into(),
            )
            .unwrap();
        assert!(matches!(
            handle.sync_current_user_meta("not json".into()),
            Err(FfiError::InvalidArgument { .. })
        ));
        handle
            .upsert_users_batch_json(
                r#"[
                    {"id":"usr_me","username":"admin","displayName":"Admin","role":"admin"},
                    {"id":"usr_dev","username":"arlekin","displayName":"Dev","role":"developer"},
                    {"id":"usr_creator","username":"founder","displayName":"Founder","role":"creator"},
                    {"id":"usr_bob","username":"bob","displayName":"Bob","role":"user"}
                ]"#
                .into(),
            )
            .unwrap();

        // Self-deletion and developer/creator deletion are blocked locally.
        assert!(matches!(
            handle.admin_delete_user("usr_me".into()).await,
            Err(FfiError::InvalidArgument { .. })
        ));
        assert!(matches!(
            handle.admin_delete_user("usr_dev".into()).await,
            Err(FfiError::InvalidArgument { .. })
        ));
        assert!(matches!(
            handle.admin_delete_user("usr_creator".into()).await,
            Err(FfiError::InvalidArgument { .. })
        ));

        // Deleting Bob calls DELETE /api/admin/users/usr_bob and cleans Bob from SQLite users cache.
        let del = handle.admin_delete_user("usr_bob".into()).await.unwrap();
        assert!(del.success);
        assert_eq!(del.deleted_user_id, "usr_bob");
        assert_eq!(del.username.as_deref(), Some("bob"));
        assert_eq!(del.invalidated_sessions, 2);
        assert_eq!(del.username_quarantined_until, Some(1_732_592_000_000));

        // Immediate-release delete passes ?releaseUsernameImmediately=1 and clears quarantine.
        let del_imm = handle
            .admin_delete_user_with_options("usr_bob".into(), true)
            .await
            .unwrap();
        assert!(del_imm.success);
        assert_eq!(del_imm.username_quarantined_until, None);

        // verify_login_2fa completes login without password using only temp_token + code.
        assert!(matches!(
            handle
                .verify_login_2fa("   ".into(), "123456".into(), None)
                .await,
            Err(FfiError::InvalidArgument { .. })
        ));
        let tfa_ok = handle
            .verify_login_2fa("tfa_token_1".into(), "123 456".into(), None)
            .await
            .unwrap();
        assert!(matches!(tfa_ok, FfiLoginOutcome::Authenticated { .. }));
        assert!(
            !handle
                .list_users_json()
                .unwrap()
                .iter()
                .any(|u| u.contains("usr_bob"))
        );

        // Store DSP & per-user volume settings, plus E2EE private key + cached messages, then trigger account-deleted wipe.
        handle
            .set_voice_dsp_settings(FfiVoiceDspSettings {
                input_gain_pct: 165,
                ptt_mode: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            handle
                .set_peer_volume_pct("usr_friend".into(), 145)
                .unwrap(),
            145
        );

        handle
            .secrets
            .set_secret(
                &astra_core::auth::e2ee_private_key_secret_name("usr_me"),
                b"secret_key",
            )
            .unwrap();
        handle
            .upsert_messages_batch_json(
                r#"[{"id":"m_priv","channelId":"general","userId":"usr_me","displayName":"Admin","text":"hi","timestamp":1730000001000}]"#.into(),
            )
            .unwrap();

        handle
            .wipe_local_account_deleted(Some("usr_me".into()))
            .unwrap();

        // Token, E2EE key, and messages are wiped; global DSP & per-user volumes survive logout/delete.
        assert!(matches!(
            handle.secrets.get_secret_status(SECRET_KEY_AUTH_TOKEN),
            SecretReadResult::NotFound
        ));
        assert!(matches!(
            handle
                .secrets
                .get_secret_status(&astra_core::auth::e2ee_private_key_secret_name("usr_me")),
            SecretReadResult::NotFound
        ));
        assert!(
            handle
                .list_messages_json("general".into(), 20)
                .unwrap()
                .is_empty()
        );
        assert_eq!(handle.get_voice_dsp_settings().unwrap().input_gain_pct, 165);
        assert!(handle.get_voice_dsp_settings().unwrap().ptt_mode);
        assert_eq!(
            handle.get_peer_volume_pct("usr_friend".into()).unwrap(),
            145
        );

        srv.abort();
    }

    #[tokio::test]
    async fn reset_code_and_reset_password_ffi_endpoints_handle_success_401_404_and_429() {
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
                    let hdr_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = hdr_str.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");
                    let mut content_len = 0usize;
                    let mut has_auth = false;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                            if k.trim().eq_ignore_ascii_case("authorization") {
                                has_auth = true;
                            }
                        }
                    }
                    let mut body_bytes = buf[header_end + 4..].to_vec();
                    while body_bytes.len() < content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        body_bytes.extend_from_slice(&tmp[..n]);
                    }
                    body_bytes.truncate(content_len);

                    let (status, extra_hdr, resp_body) = match (method, path) {
                        ("POST", "/api/admin/users/usr_bob/reset-code") => (
                            200,
                            "Content-Type: application/json\r\n",
                            r#"{"success":true,"userId":"usr_bob","resetCode":"RST8844K","expiresAt":1800000000,"resetUrl":"https://arlekin.com.ru/reset?u=bob&code=RST8844K"}"#,
                        ),
                        ("POST", "/api/admin/users/usr_404/reset-code") => (
                            404,
                            "Content-Type: text/html\r\n",
                            "<html>Cannot POST /api/admin/users/usr_404/reset-code</html>",
                        ),
                        ("POST", "/api/auth/reset-password") => {
                            assert!(!has_auth, "reset-password must never send Bearer header");
                            let val: serde_json::Value =
                                serde_json::from_slice(&body_bytes).unwrap();
                            match val["resetCode"].as_str().unwrap_or("") {
                                "RST8844K" => (
                                    200,
                                    "Content-Type: application/json\r\n",
                                    r#"{"success":true,"message":"Пароль обновлён","invalidatedSessions":3}"#,
                                ),
                                "RATE1234" => (
                                    429,
                                    "Content-Type: application/json\r\nRetry-After: 12\r\n",
                                    r#"{"error":"Слишком много попыток"}"#,
                                ),
                                _ => (
                                    401,
                                    "Content-Type: application/json\r\n",
                                    r#"{"error":"Код сброса недействителен"}"#,
                                ),
                            }
                        }
                        _ => (
                            404,
                            "Content-Type: application/json\r\n",
                            r#"{"error":"not found"}"#,
                        ),
                    };

                    let out = format!(
                        "HTTP/1.1 {status} OK\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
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
        handle.set_bearer_token(Some("tok_admin".into()));

        let created = handle
            .admin_create_reset_code("usr_bob".into())
            .await
            .unwrap();
        assert!(created.success);
        assert_eq!(created.reset_code, "RST8844K");
        assert_eq!(
            created.reset_url.as_deref(),
            Some("https://arlekin.com.ru/reset?u=bob&code=RST8844K")
        );

        let err_404 = handle
            .admin_create_reset_code("usr_404".into())
            .await
            .unwrap_err();
        match err_404 {
            FfiError::HttpStatus { status, body } => {
                assert_eq!(status, 404);
                let formatted = format_reset_endpoint_error(
                    status,
                    body,
                    "POST /api/admin/users/:id/reset-code".into(),
                );
                assert!(formatted.contains("HTTP 404"));
            }
            other => panic!("expected HttpStatus 404, got {other:?}"),
        }

        let err_401 = handle
            .reset_password_with_code("bob".into(), "BADCODE1".into(), "NewPass123".into())
            .await
            .unwrap_err();
        assert!(matches!(err_401, FfiError::HttpStatus { status: 401, .. }));

        let err_429 = handle
            .reset_password_with_code("bob".into(), "RATE1234".into(), "NewPass123".into())
            .await
            .unwrap_err();
        assert!(matches!(err_429, FfiError::RateLimited { .. }));

        let ok = handle
            .reset_password_with_code(" Bob ".into(), " rst 8844k ".into(), "NewPass123".into())
            .await
            .unwrap();
        assert!(ok.success);
        assert_eq!(ok.invalidated_sessions, 3);

        assert_eq!(
            normalize_password_reset_code(" ab 12-cd ".into()),
            "AB12-CD"
        );
        assert!(
            validate_password_reset_inputs("bob".into(), "RST8844K".into(), "secret1".into())
                .is_err()
        );
        assert!(
            validate_password_reset_inputs("bob".into(), "RST8844K".into(), "secret12".into())
                .is_ok()
        );

        srv.abort();
    }

    #[test]
    fn audio_gain_soft_limit_pcm16_dsp_settings_and_e2ee_backup_roundtrip() {
        assert_eq!(apply_audio_gain_soft_limit_sample(0.75, 0), 0.0);
        assert!((apply_audio_gain_soft_limit_sample(0.5, 100) - 0.5).abs() < 1e-6);
        let boosted = apply_audio_gain_soft_limit_sample(0.95, 200);
        assert!(boosted > 0.85 && boosted <= 1.0);
        assert_eq!(apply_audio_gain_soft_limit_sample(f32::NAN, 150), 0.0);

        let sample_pos = (16_384i16).to_le_bytes();
        let sample_neg = (-16_384i16).to_le_bytes();
        let pcm = vec![
            sample_pos[0],
            sample_pos[1],
            sample_neg[0],
            sample_neg[1],
            0x7F,
        ];
        assert_eq!(process_pcm16_le_gain_soft_limit(pcm.clone(), 100), pcm);
        let silenced = process_pcm16_le_gain_soft_limit(pcm.clone(), 0);
        assert_eq!(&silenced[..4], &[0, 0, 0, 0]);
        assert_eq!(silenced[4], 0x7F);
        let pcm_boosted = process_pcm16_le_gain_soft_limit(pcm, 200);
        let s0 = i16::from_le_bytes([pcm_boosted[0], pcm_boosted[1]]);
        assert!(s0 > 28_000);

        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "https://arlekin.com.ru:8443".into(),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        let saved_dsp = handle
            .set_voice_dsp_settings(FfiVoiceDspSettings {
                input_gain_pct: 250,
                ns_strength_pct: 120,
                voice_gate_pct: 95,
                eq_low_db: 20,
                eq_mid_db: -20,
                eq_high_db: 4,
                ptt_mode: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved_dsp.input_gain_pct, 200);
        assert_eq!(saved_dsp.ns_strength_pct, 100);
        assert_eq!(saved_dsp.voice_gate_pct, 80);
        assert_eq!(saved_dsp.eq_low_db, 12);
        assert_eq!(saved_dsp.eq_mid_db, -12);
        assert_eq!(handle.reset_input_gain_pct().unwrap().input_gain_pct, 100);

        assert_eq!(handle.get_peer_volume_pct("u2".into()).unwrap(), 100);
        assert_eq!(handle.set_peer_volume_pct("u2".into(), 230).unwrap(), 200);
        assert_eq!(handle.list_peer_volumes().unwrap().len(), 1);
        assert_eq!(handle.set_peer_volume_pct("u2".into(), 100).unwrap(), 100);
        assert!(handle.list_peer_volumes().unwrap().is_empty());

        let kp = generate_e2ee_keypair().unwrap();
        let backup = encrypt_e2ee_key_backup_bytes(
            kp.private_scalar_bytes.clone(),
            "usr_1".into(),
            "alice".into(),
            "StrongBackup1!".into(),
            1_730_000_000_000,
        )
        .unwrap();
        assert!(decrypt_e2ee_key_backup_bytes(backup.clone(), "WrongPass1!".into()).is_err());
        let dec = decrypt_e2ee_key_backup_bytes(backup, "StrongBackup1!".into()).unwrap();
        assert_eq!(dec.user_id, "usr_1");
        assert_eq!(dec.username, "alice");
        assert_eq!(dec.public_key_b64, kp.public_key_b64);
        assert_eq!(dec.private_scalar_bytes, kp.private_scalar_bytes);

        // Shared FFI auth validators & 2FA step-2 empty-password validation
        assert_eq!(
            validate_username_input("  Bob_7  ".into()).unwrap(),
            "bob_7"
        );
        assert!(validate_username_input("admin".into()).is_err());
        assert!(validate_username_input("ab..cd".into()).is_err());
        assert!(validate_password_input("1234567".into()).is_err());
        assert!(validate_password_input("        ".into()).is_err());
        validate_password_input("StrongPass8".into()).unwrap();
        assert_eq!(
            validate_register_inputs_ffi("  ".into(), "new_user".into(), "StrongPass8".into())
                .unwrap(),
            "new_user"
        );
        assert!(
            validate_password_reset_inputs("alice".into(), "ABCD1234".into(), "1234567".into())
                .is_err()
        );
    }

    #[tokio::test]
    async fn p1p2_ffi_methods_work_over_http_and_enforce_developer_guard() {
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
                    let hdr_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let first = hdr_str.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");
                    let (status, resp_body) = match (method, path) {
                        ("GET", "/api/auth/check-username?username=bob_7") => (
                            200,
                            r#"{"ok":true,"available":true,"status":"available","username":"bob_7","reason":"available"}"#,
                        ),
                        ("GET", "/api/auth/qr/preview?qrId=qr_9&secret=sec_9") => (
                            200,
                            r#"{"ok":true,"qrId":"qr_9","status":"pending","deviceInfo":"Windows PC","ip":"203.0.113.5","createdAt":100,"expiresAt":150100}"#,
                        ),
                        ("GET", "/api/user/recovery-codes/status") => (
                            200,
                            r#"{"ok":true,"remaining":5,"total":8,"createdAt":500}"#,
                        ),
                        ("POST", "/api/user/recovery-codes/generate") => (
                            200,
                            r#"{"ok":true,"codes":["QWER-TYUI-ASDF"],"remaining":8,"total":8,"createdAt":600}"#,
                        ),
                        ("POST", "/api/user/2fa/backup-codes/regenerate") => (
                            200,
                            r#"{"ok":true,"enabled":true,"backupCodes":["A1B2C3D4"],"backupCodesLeft":8}"#,
                        ),
                        ("POST", "/api/admin/users/usr_bob/reset-2fa") => (
                            200,
                            r#"{"success":true,"userId":"usr_bob","username":"bob","invalidatedSessions":2,"totpEnabled":false}"#,
                        ),
                        ("GET", "/api/auth/tg-config") => (
                            200,
                            r#"{"ok":true,"botUsername":"astra_ffi_bot","botUrl":"https://t.me/astra_ffi_bot","requireTgVerification":true,"proxyEnabled":true,"proxyHost":"31.57.13.130","proxyPort":4443}"#,
                        ),
                        ("POST", "/api/auth/tg-verify/start") => (
                            200,
                            r#"{"ok":true,"token":"ffi_tg_1","botUsername":"astra_ffi_bot","deepLink":"https://t.me/astra_ffi_bot?start=reg_ffi_tg_1","expiresAt":1800000000000,"ttlSec":600,"status":"pending","proxy":{"ok":true,"server":"31.57.13.130","port":4443,"secret":"ee0102","proxyUrl":"tg://proxy?server=31.57.13.130&port=4443&secret=ee0102","domain":"www.cloudflare.com","expiresAt":1800000000000,"ttlSec":600,"reused":false}}"#,
                        ),
                        ("GET", "/api/auth/tg-verify/status?token=ffi_tg_1") => (
                            200,
                            r#"{"ok":true,"status":"verified","verified":true,"expiresAt":1800000000000,"errorMessage":null}"#,
                        ),
                        ("POST", "/api/auth/register") => (
                            200,
                            r#"{"success":true,"token":"tok_ffi_reg","user":{"id":"usr_ffi_new","username":"bob_8","displayName":"Bob","avatar":"🦊","role":"user"}}"#,
                        ),
                        ("POST", "/api/auth/tg-proxy") => (
                            200,
                            r#"{"ok":true,"server":"31.57.13.130","port":4443,"secret":"ee0909","proxyUrl":"tg://proxy?server=31.57.13.130&port=4443&secret=ee0909","domain":"www.cloudflare.com","expiresAt":1800000600000,"ttlSec":600,"reused":true}"#,
                        ),
                        ("POST", "/api/auth/tg-reset/request") => {
                            (200, r#"{"ok":true,"sent":true,"message":"Отправлено"}"#)
                        }
                        ("GET", "/api/user/telegram/status") => (
                            200,
                            r#"{"ok":true,"linked":true,"linkedAt":1790000000000,"botUsername":"astra_ffi_bot","requireTgVerification":false,"proxyEnabled":true}"#,
                        ),
                        ("POST", "/api/user/telegram/link/start") => (
                            200,
                            r#"{"ok":true,"token":"ffi_link_1","botUsername":"astra_ffi_bot","deepLink":"https://t.me/astra_ffi_bot?start=link_ffi_link_1","expiresAt":1800000600000,"ttlSec":600,"status":"pending","proxy":null}"#,
                        ),
                        ("GET", "/api/user/telegram/link/status?token=ffi_link_1") => (
                            200,
                            r#"{"ok":true,"status":"consumed","linked":true,"verified":true,"expiresAt":1800000600000,"errorMessage":null}"#,
                        ),
                        ("POST", "/api/user/telegram/unlink") => {
                            (200, r#"{"ok":true,"linked":false}"#)
                        }
                        _ => (404, r#"{"error":"not found"}"#),
                    };
                    let out = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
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
        handle.set_bearer_token(Some("tok_dev".into()));

        let avail = handle
            .check_username_availability("bob_7".into())
            .await
            .unwrap();
        assert!(avail.available);

        let preview = handle
            .preview_qr_login("astra-qr:qr_9:sec_9".into())
            .await
            .unwrap();
        assert_eq!(preview.device_info, "Windows PC");
        assert_eq!(preview.ip, "203.0.113.5");

        let rec_st = handle.fetch_recovery_codes_status().await.unwrap();
        assert_eq!(rec_st.remaining, 5);
        assert_eq!(rec_st.total, 8);

        let rec_gen = handle
            .generate_recovery_codes("Pass1234!".into(), Some("123456".into()))
            .await
            .unwrap();
        assert_eq!(rec_gen.codes, vec!["QWER-TYUI-ASDF".to_string()]);

        let regen = handle
            .regenerate_2fa_backup_codes("Pass1234!".into(), "654321".into())
            .await
            .unwrap();
        assert_eq!(regen.backup_codes_left, 8);

        let admin_res = handle.admin_reset_user_2fa("usr_bob".into()).await.unwrap();
        assert!(admin_res.success);
        assert!(!admin_res.totp_enabled);
        assert_eq!(admin_res.invalidated_sessions, 2);

        // Non-developer user stored in current_user_json is blocked locally
        handle
            .sync_current_user_meta(
                r#"{"id":"usr_mod","username":"mod","displayName":"Mod","role":"admin"}"#.into(),
            )
            .unwrap();
        let blocked = handle
            .admin_reset_user_2fa("usr_bob".into())
            .await
            .unwrap_err();
        assert!(matches!(blocked, FfiError::InvalidArgument { .. }));

        let tg_cfg = handle.fetch_tg_auth_config().await.unwrap();
        assert!(tg_cfg.require_tg_verification);
        let tg_start = handle
            .start_tg_register_verify(Some("bob_8".into()), true)
            .await
            .unwrap();
        assert_eq!(tg_start.token, "ffi_tg_1");
        assert!(tg_start.proxy.is_some());
        let tg_poll = handle
            .poll_tg_register_verify_status("ffi_tg_1".into())
            .await
            .unwrap();
        assert!(tg_poll.verified);
        let reg = handle
            .register_account_with_tg(
                "Bob".into(),
                "bob_8".into(),
                "Secret123!".into(),
                "🦊".into(),
                Some("ffi_tg_1".into()),
            )
            .await
            .unwrap();
        assert_eq!(reg.token, "tok_ffi_reg");
        let proxy = handle.request_tg_temp_proxy(None, false).await.unwrap();
        assert!(proxy.reused);
        let reset_req = handle
            .request_tg_password_reset("bob_8".into())
            .await
            .unwrap();
        assert!(reset_req.sent);
        let tg_st = handle.fetch_user_telegram_status().await.unwrap();
        assert!(tg_st.linked);
        let link_st = handle.start_user_telegram_link(false).await.unwrap();
        assert_eq!(link_st.token, "ffi_link_1");
        let link_poll = handle
            .poll_user_telegram_link_status("ffi_link_1".into())
            .await
            .unwrap();
        assert!(link_poll.linked);
        let unlinked = handle
            .unlink_user_telegram("Pass1234!".into(), Some("123456".into()))
            .await
            .unwrap();
        assert!(!unlinked);

        srv.abort();
    }
}
