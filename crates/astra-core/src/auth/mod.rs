use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::oneshot;

use crate::crypto::E2eeIdentity;
use crate::error::{CoreError, CoreResult};
use crate::models::{
    AuthLoginRequest, InitialDataResponse, NexusChannel, NexusUser, QrInitResponse, QrPollStatus,
    make_dm_channel_id, make_saved_channel_id,
};
use crate::net::{AstraHttpClient, VerifySessionStrictResult};
use crate::realtime::{
    ClientEvent, RealtimeClient, RealtimeNotification, RealtimeStatus, RealtimeTransportMode,
    ServerEvent,
};
use crate::store::LocalStore;

pub const SECRET_KEY_AUTH_TOKEN: &str = "astra_session_token";
pub const META_KEY_CURRENT_USER_JSON: &str = "current_user_json";
pub const META_KEY_ACTIVE_ORIGIN: &str = "active_origin";
pub const META_KEY_ROUTE_16K_CAPPED: &str = "route_16k_capped";
pub const META_KEY_LAST_SYNC_MS: &str = "last_sync_ms";
pub const META_KEY_SERVER_NAME: &str = "server_name";

const LOGOUT_NETWORK_TIMEOUT: Duration = Duration::from_millis(2_500);
const VERIFY_SESSION_ONLINE_TIMEOUT: Duration = Duration::from_secs(5);
const VERIFY_SESSION_OFFLINE_PROBE_TIMEOUT: Duration = Duration::from_millis(1_800);
const RESTORE_INITIAL_DATA_TIMEOUT: Duration = Duration::from_secs(8);

fn is_transient_bootstrap_error(err: &CoreError) -> bool {
    match err {
        CoreError::Network(_)
        | CoreError::Tls(_)
        | CoreError::SlicedEnvelope(_)
        | CoreError::RateLimited { .. } => true,
        CoreError::HttpStatus { status, .. } => *status >= 500 || *status == 408 || *status == 429,
        _ => false,
    }
}

pub fn e2ee_private_key_secret_name(user_id: &str) -> String {
    format!("astra_e2ee_priv_{}", user_id.trim())
}

/// Tri-state result for secret lookups so transient Keystore/Keychain errors (locked screen,
/// `errSecInteractionNotAllowed`, CDHash re-sign) are NEVER conflated with a missing E2EE key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretReadResult {
    Found(Vec<u8>),
    NotFound,
    TransientError(String),
}

/// Platform-agnostic secret storage abstraction (implemented via Windows DPAPI, macOS Keychain,
/// Android Keystore, iOS Keychain, or in-memory map in tests).
pub trait SecretStore: Send + Sync {
    fn get_secret_status(&self, key: &str) -> SecretReadResult;

    fn get_secret(&self, key: &str) -> Option<Vec<u8>> {
        match self.get_secret_status(key) {
            SecretReadResult::Found(bytes) => Some(bytes),
            SecretReadResult::NotFound | SecretReadResult::TransientError(_) => None,
        }
    }

    fn set_secret(&self, key: &str, value: &[u8]) -> CoreResult<()>;
    fn delete_secret(&self, key: &str) -> CoreResult<()>;
}

/// In-memory `SecretStore` for unit tests and ephemeral sessions.
#[derive(Default)]
pub struct MemorySecretStore {
    inner: Mutex<HashMap<String, Vec<u8>>>,
}

impl SecretStore for MemorySecretStore {
    fn get_secret_status(&self, key: &str) -> SecretReadResult {
        match self.inner.lock().get(key).cloned() {
            Some(bytes) => SecretReadResult::Found(bytes),
            None => SecretReadResult::NotFound,
        }
    }

    fn set_secret(&self, key: &str, value: &[u8]) -> CoreResult<()> {
        self.inner.lock().insert(key.to_string(), value.to_vec());
        Ok(())
    }

    fn delete_secret(&self, key: &str) -> CoreResult<()> {
        self.inner.lock().remove(key);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct BootstrapBundle {
    pub token: String,
    pub user: NexusUser,
    pub e2ee_identity: Arc<E2eeIdentity>,
    pub initial_data: InitialDataResponse,
    pub contacts: Vec<NexusUser>,
    pub offline_cached: bool,
}

#[derive(Debug, Clone)]
pub enum PasswordLoginOutcome {
    Authenticated(Box<BootstrapBundle>),
    Requires2FA {
        message: String,
        temp_token: Option<String>,
    },
    Invalid2FA {
        message: String,
        temp_token: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum SessionRestoreOutcome {
    Restored(Box<BootstrapBundle>),
    NeedsLogin,
    Banned(String),
    TransientSecretStoreError(String),
}

#[derive(Debug, Clone)]
pub enum QrApprovalOutcome {
    Approved { token: String, user: Box<NexusUser> },
    Expired,
    Cancelled,
    Error(String),
}

pub struct QrCancelGuard {
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl QrCancelGuard {
    pub fn cancel(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for QrCancelGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct QrLoginHandle {
    pub info: QrInitResponse,
    pub result_rx: oneshot::Receiver<QrApprovalOutcome>,
    pub cancel_guard: QrCancelGuard,
}

impl QrLoginHandle {
    pub fn split(
        self,
    ) -> (
        QrInitResponse,
        oneshot::Receiver<QrApprovalOutcome>,
        QrCancelGuard,
    ) {
        (self.info, self.result_rx, self.cancel_guard)
    }
}

/// Coordinates password + 2FA login, QR login (`qr:<id>`), saved session restoration,
/// OS-protected E2EE identity persistence, and `InitialData` + `Contacts` SQLite bootstrapping.
#[derive(Clone)]
pub struct AuthManager {
    http: AstraHttpClient,
    store: LocalStore,
    secrets: Arc<dyn SecretStore>,
    pending_2fa_temp_token: Arc<Mutex<Option<(String, String)>>>,
}

impl AuthManager {
    pub fn new(http: AstraHttpClient, store: LocalStore, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            http,
            store,
            secrets,
            pending_2fa_temp_token: Arc::new(Mutex::new(None)),
        }
    }

    pub fn http(&self) -> &AstraHttpClient {
        &self.http
    }

    pub fn store(&self) -> &LocalStore {
        &self.store
    }

    pub fn secrets(&self) -> Arc<dyn SecretStore> {
        self.secrets.clone()
    }

    /// Persists `identity` raw 32-byte scalar into OS `SecretStore` under `astra_e2ee_priv_<user_id>`.
    pub fn save_e2ee_identity(&self, user_id: &str, identity: &E2eeIdentity) -> CoreResult<()> {
        let secret_key = e2ee_private_key_secret_name(user_id);
        let mut raw_scalar = identity.to_raw_private_bytes();
        let res = self.secrets.set_secret(&secret_key, &raw_scalar);
        raw_scalar.fill(0);
        res
    }

    /// Loads existing P-256 identity for `user_id` from OS `SecretStore`, or generates and persists
    /// a brand-new identity ONLY when the key is genuinely absent (`SecretReadResult::NotFound`).
    /// Never overwrites an existing key on transient Keystore/Keychain errors!
    pub fn load_or_create_e2ee_identity(&self, user_id: &str) -> CoreResult<Arc<E2eeIdentity>> {
        let secret_key = e2ee_private_key_secret_name(user_id);
        match self.secrets.get_secret_status(&secret_key) {
            SecretReadResult::Found(raw_bytes) if !raw_bytes.is_empty() => {
                if raw_bytes.len() == 32
                    && let Ok(id) = E2eeIdentity::from_raw_private_bytes(&raw_bytes)
                {
                    return Ok(Arc::new(id));
                }
                if let Ok(id) = E2eeIdentity::from_pkcs8_der(&raw_bytes) {
                    return Ok(Arc::new(id));
                }
                return Err(CoreError::Crypto(format!(
                    "existing E2EE private key for '{user_id}' could not be decoded; refusing to overwrite"
                )));
            }
            SecretReadResult::TransientError(msg) => {
                return Err(CoreError::TransientSecretStore(format!(
                    "secret store temporarily unavailable while loading E2EE key: {msg}"
                )));
            }
            SecretReadResult::NotFound | SecretReadResult::Found(_) => {}
        }

        let fresh = E2eeIdentity::generate()?;
        self.save_e2ee_identity(user_id, &fresh)?;
        Ok(Arc::new(fresh))
    }

    /// Attempts to restore a previously saved session token from `SecretStore`:
    /// - Preserves any explicit `preferred_origin`; otherwise falls back to saved SQLite origin.
    /// - Calls `verify_session_strict` (captive-portal safe: never wipes on HTML 401/403 or `200 {}`).
    /// - On transient `SecretStore` failure: returns `TransientSecretStoreError` without logging out.
    /// - On transient offline network error: if SQLite holds a cached user + channels, returns
    ///   `Restored` with `offline_cached = true`.
    pub async fn restore_session(&self) -> CoreResult<SessionRestoreOutcome> {
        self.restore_session_with_preferred(None).await
    }

    pub async fn restore_session_with_preferred(
        &self,
        preferred_origin: Option<&str>,
    ) -> CoreResult<SessionRestoreOutcome> {
        self.restore_session_impl(
            preferred_origin,
            3,
            VERIFY_SESSION_ONLINE_TIMEOUT,
            Some(RESTORE_INITIAL_DATA_TIMEOUT),
        )
        .await
    }

    /// Startup restore used after the fast mirror probe: if mirror discovery failed offline,
    /// performs a single short verification attempt before immediately opening the cached SQLite workspace.
    pub async fn restore_session_startup(
        &self,
        mirror_probe_failed: bool,
    ) -> CoreResult<SessionRestoreOutcome> {
        if mirror_probe_failed {
            self.restore_session_impl(
                None,
                1,
                VERIFY_SESSION_OFFLINE_PROBE_TIMEOUT,
                Some(Duration::from_secs(6)),
            )
            .await
        } else {
            self.restore_session_impl(
                None,
                3,
                VERIFY_SESSION_ONLINE_TIMEOUT,
                Some(RESTORE_INITIAL_DATA_TIMEOUT),
            )
            .await
        }
    }

    async fn restore_session_impl(
        &self,
        preferred_origin: Option<&str>,
        max_verify_attempts: usize,
        verify_timeout: Duration,
        initial_data_timeout: Option<Duration>,
    ) -> CoreResult<SessionRestoreOutcome> {
        if let Some(pref) = preferred_origin
            .map(str::trim)
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            self.http.set_active_origin(pref);
        } else if !self.http.has_discovered_mirror()
            && let Ok(Some(saved_origin)) = self.store.get_meta(META_KEY_ACTIVE_ORIGIN)
            && !saved_origin.trim().is_empty()
        {
            self.http.set_active_origin(saved_origin);
        }
        // Only apply a stored "1" cap when no live probe has succeeded; never trust stale "0"
        // from a prior uncapped network or clobber a freshly probed mirror.
        if !self.http.has_discovered_mirror()
            && let Ok(Some(capped)) = self.store.get_meta(META_KEY_ROUTE_16K_CAPPED)
            && capped == "1"
        {
            self.http.set_route_16k_capped(true);
        }

        let token_bytes = match self.secrets.get_secret_status(SECRET_KEY_AUTH_TOKEN) {
            SecretReadResult::Found(bytes) => bytes,
            SecretReadResult::NotFound => return Ok(SessionRestoreOutcome::NeedsLogin),
            SecretReadResult::TransientError(msg) => {
                return Ok(SessionRestoreOutcome::TransientSecretStoreError(msg));
            }
        };
        let Ok(token) = String::from_utf8(token_bytes) else {
            let _ = self.secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
            return Ok(SessionRestoreOutcome::NeedsLogin);
        };
        let clean_token = token.trim().to_string();
        if clean_token.is_empty() {
            return Ok(SessionRestoreOutcome::NeedsLogin);
        }

        let max_attempts = max_verify_attempts.max(1);
        let verify_res = {
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                let res = self
                    .http
                    .verify_session_strict_with_timeout(&clean_token, verify_timeout)
                    .await;
                match &res {
                    VerifySessionStrictResult::TransientNetwork(err) if attempt < max_attempts => {
                        let backoff_ms = 250 * (attempt as u64);
                        tracing::debug!(
                            attempt,
                            backoff_ms,
                            %err,
                            "verify_session_strict transient error; retrying"
                        );
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    }
                    _ => break res,
                }
            }
        };

        match verify_res {
            VerifySessionStrictResult::Valid { user, .. } => {
                let verified_user = (*user).clone();
                match self
                    .complete_login_bootstrap_with_timeout(
                        clean_token.clone(),
                        *user,
                        initial_data_timeout,
                    )
                    .await
                {
                    Ok(bundle) => Ok(SessionRestoreOutcome::Restored(Box::new(bundle))),
                    Err(CoreError::Unauthorized) => {
                        self.wipe_local_session_keep_e2ee_key();
                        Ok(SessionRestoreOutcome::NeedsLogin)
                    }
                    Err(CoreError::Banned(reason)) => {
                        self.wipe_local_session_keep_e2ee_key();
                        Ok(SessionRestoreOutcome::Banned(reason))
                    }
                    Err(CoreError::TransientSecretStore(msg)) => {
                        Ok(SessionRestoreOutcome::TransientSecretStoreError(msg))
                    }
                    Err(err) if is_transient_bootstrap_error(&err) => {
                        tracing::warn!(
                            %err,
                            "fetch_initial_data failed transiently after verify_session; falling back to offline SQLite cache"
                        );
                        self.build_offline_cached_restore(clean_token, Some(verified_user))
                    }
                    Err(err) => Err(err),
                }
            }
            VerifySessionStrictResult::Banned(reason) => {
                self.wipe_local_session_keep_e2ee_key();
                Ok(SessionRestoreOutcome::Banned(reason))
            }
            VerifySessionStrictResult::InvalidToken => {
                self.wipe_local_session_keep_e2ee_key();
                Ok(SessionRestoreOutcome::NeedsLogin)
            }
            VerifySessionStrictResult::TransientNetwork(_err) => {
                self.build_offline_cached_restore(clean_token, None)
            }
        }
    }

    fn build_offline_cached_restore(
        &self,
        clean_token: String,
        verified_user: Option<NexusUser>,
    ) -> CoreResult<SessionRestoreOutcome> {
        if let Some(ref u) = verified_user {
            self.wipe_store_if_account_or_server_changed(&u.id);
        }
        let cached_user = self
            .store
            .get_meta(META_KEY_CURRENT_USER_JSON)
            .ok()
            .flatten()
            .and_then(|user_json| serde_json::from_str::<NexusUser>(&user_json).ok());
        let effective_user = match (verified_user, cached_user) {
            (Some(verified), _) => {
                if let Ok(user_json) = serde_json::to_string(&verified) {
                    let _ = self.store.set_meta(META_KEY_CURRENT_USER_JSON, &user_json);
                }
                verified
            }
            (None, Some(cached)) => cached,
            (None, None) => return Ok(SessionRestoreOutcome::NeedsLogin),
        };

        self.http.set_bearer_token(Some(clean_token.clone()));
        let e2ee_identity = match self.load_or_create_e2ee_identity(&effective_user.id) {
            Ok(id) => id,
            Err(CoreError::TransientSecretStore(msg)) => {
                return Ok(SessionRestoreOutcome::TransientSecretStoreError(msg));
            }
            Err(err) => return Err(err),
        };
        let cached_channels: Vec<NexusChannel> = self
            .store
            .list_channels()
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.channel)
            .collect();
        let cached_users = self.store.list_users().unwrap_or_default();
        let cached_servers = self.store.list_servers().unwrap_or_default();
        let server_name = self.store.get_meta(META_KEY_SERVER_NAME).ok().flatten();
        let bundle = BootstrapBundle {
            token: clean_token,
            user: effective_user.clone(),
            e2ee_identity,
            initial_data: InitialDataResponse {
                server_name,
                servers: cached_servers,
                user: Some(effective_user),
                channels: cached_channels,
                users: cached_users,
                ..Default::default()
            },
            contacts: Vec::new(),
            offline_cached: true,
        };
        Ok(SessionRestoreOutcome::Restored(Box::new(bundle)))
    }

    /// Password + optional 2FA/backup code login flow against `/api/auth/login`
    /// and `/api/auth/2fa/verify-login` (preserving `temp_token` across steps).
    pub async fn login_password(
        &self,
        username: &str,
        password: &str,
        totp_code: Option<&str>,
        backup_code: Option<&str>,
        temp_token: Option<&str>,
    ) -> CoreResult<PasswordLoginOutcome> {
        let clean_user = username.trim().to_ascii_lowercase();
        let (eff_totp, eff_backup) = split_2fa_code(totp_code, backup_code);
        let has_2fa_code = eff_totp.is_some() || eff_backup.is_some();

        let explicit_temp = temp_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let cached_temp = {
            let mut guard = self.pending_2fa_temp_token.lock();
            match guard.as_ref() {
                Some((u, t))
                    if (clean_user.is_empty() || u == &clean_user) && !t.trim().is_empty() =>
                {
                    Some(t.clone())
                }
                Some(_) if !clean_user.is_empty() => {
                    *guard = None;
                    None
                }
                _ => None,
            }
        };
        let effective_temp_token = explicit_temp.or(cached_temp);

        let is_2fa_step2_only = effective_temp_token.is_some() && has_2fa_code;
        if !is_2fa_step2_only && (clean_user.is_empty() || password.is_empty()) {
            return Err(CoreError::InvalidArgument(
                "Введите логин и пароль".to_string(),
            ));
        }

        let req = AuthLoginRequest {
            username: clean_user.clone(),
            password: password.to_string(),
            totp_code: eff_totp.clone(),
            totp: eff_totp.clone(),
            code: eff_totp.clone().or_else(|| eff_backup.clone()),
            backup_code: eff_backup,
            temp_token: effective_temp_token.clone(),
            device_info: Some("Astra Nexus Desktop (Rust GPUI)".to_string()),
        };

        let prev_bearer = self.http.bearer_token();
        let resp = match self.http.login(&req).await {
            Ok(r) => r,
            Err(
                err @ CoreError::HttpStatus {
                    status: 400 | 401, ..
                },
            ) if has_2fa_code => {
                let msg = err.api_error_message();
                let lower = msg.to_lowercase();
                if lower.contains("истек")
                    || lower.contains("истёк")
                    || lower.contains("expired")
                    || lower.contains("temp")
                {
                    *self.pending_2fa_temp_token.lock() = None;
                    return Err(err);
                }
                if let Some(ref t) = effective_temp_token {
                    *self.pending_2fa_temp_token.lock() = Some((clean_user, t.clone()));
                }
                return Ok(PasswordLoginOutcome::Invalid2FA {
                    message: msg,
                    temp_token: effective_temp_token,
                });
            }
            Err(err) => return Err(err),
        };

        if resp.requires_2fa.unwrap_or(false) {
            let msg = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| "Введите 6-значный код двухфакторной защиты (2FA)".to_string());
            let next_temp = resp
                .temp_token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .or(effective_temp_token);
            if let Some(ref t) = next_temp {
                *self.pending_2fa_temp_token.lock() = Some((clean_user, t.clone()));
            }
            if has_2fa_code {
                return Ok(PasswordLoginOutcome::Invalid2FA {
                    message: msg,
                    temp_token: next_temp,
                });
            }
            return Ok(PasswordLoginOutcome::Requires2FA {
                message: msg,
                temp_token: next_temp,
            });
        }

        let Some(token) = resp.token.filter(|t| !t.trim().is_empty()) else {
            self.http.set_bearer_token(prev_bearer);
            return Err(CoreError::Protocol("Сервер не вернул токен сессии".into()));
        };
        let Some(user) = resp.user else {
            self.http.set_bearer_token(prev_bearer);
            return Err(CoreError::Protocol(
                "Сервер не вернул профиль пользователя".into(),
            ));
        };

        let bundle = match self.complete_login_bootstrap(token, user).await {
            Ok(b) => b,
            Err(err) => {
                self.http.set_bearer_token(prev_bearer);
                return Err(err);
            }
        };
        *self.pending_2fa_temp_token.lock() = None;
        Ok(PasswordLoginOutcome::Authenticated(Box::new(bundle)))
    }

    /// Registers a new user via `POST /api/auth/register` and completes SQLite + E2EE bootstrap.
    pub async fn register_account(
        &self,
        display_name: &str,
        username: &str,
        password: &str,
        avatar: &str,
    ) -> CoreResult<BootstrapBundle> {
        self.register_account_with_tg(display_name, username, password, avatar, None)
            .await
    }

    /// Registers a new user with an optional verified Telegram registration challenge token.
    pub async fn register_account_with_tg(
        &self,
        display_name: &str,
        username: &str,
        password: &str,
        avatar: &str,
        tg_verification_token: Option<&str>,
    ) -> CoreResult<BootstrapBundle> {
        let (effective_display, clean_user) =
            crate::models::validate_register_inputs(display_name, username, password)
                .map_err(CoreError::InvalidArgument)?;
        let effective_avatar = if avatar.trim().is_empty() {
            "🦊"
        } else {
            avatar.trim()
        };

        let prev_bearer = self.http.bearer_token();
        let resp = match self
            .http
            .register_with_tg(
                &effective_display,
                &clean_user,
                password,
                effective_avatar,
                tg_verification_token,
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                self.http.set_bearer_token(prev_bearer);
                return Err(err);
            }
        };

        let Some(token) = resp.token.filter(|t| !t.trim().is_empty()) else {
            self.http.set_bearer_token(prev_bearer);
            return Err(CoreError::Protocol("Сервер не вернул токен сессии".into()));
        };
        let Some(user) = resp.user else {
            self.http.set_bearer_token(prev_bearer);
            return Err(CoreError::Protocol(
                "Сервер не вернул профиль пользователя".into(),
            ));
        };

        let bundle = match self.complete_login_bootstrap(token, user).await {
            Ok(b) => b,
            Err(err) => {
                self.http.set_bearer_token(prev_bearer);
                return Err(err);
            }
        };
        *self.pending_2fa_temp_token.lock() = None;
        Ok(bundle)
    }

    /// Checks username format, reserved words, conflicts, and quarantine (`GET /api/auth/check-username`).
    pub async fn check_username_availability(
        &self,
        username: &str,
    ) -> CoreResult<crate::models::UsernameAvailabilityResponse> {
        self.http.check_username_availability(username).await
    }

    /// Resets a forgotten account password using a one-time admin reset code or account recovery code
    /// (`POST /api/auth/reset-password`). Does not touch existing local E2EE private keys.
    pub async fn reset_password_with_code(
        &self,
        username: &str,
        reset_code: &str,
        new_password: &str,
    ) -> CoreResult<crate::models::ResetPasswordResponse> {
        self.http
            .reset_password_with_code(username, reset_code, new_password)
            .await
    }

    /// Starts a live QR login session:
    /// 1. Calls `POST /api/auth/qr/init` to obtain `{ qrId, secret, payload, expiresAt }`.
    /// 2. Opens an unauthenticated `RealtimeClient` (auto `PollingOnly` on `:443`/CF/16KB TSPU)
    ///    and emits `ClientEvent::QrWatch({ qrId, secret })` to join room `qr:<qrId>`.
    /// 3. Races `ServerEvent::QrApproved` against backup HTTP polling `GET /api/auth/qr/poll` (2.5s).
    pub async fn start_qr_login(&self, device_info: &str) -> CoreResult<QrLoginHandle> {
        let info = self.http.init_qr_login(device_info).await?;
        let (result_tx, result_rx) = oneshot::channel();
        let (cancel_tx, mut cancel_rx) = oneshot::channel();

        // Clone HTTP client WITHOUT bearer token so QR watcher socket connects unauthenticated
        let qr_http = AstraHttpClient::new(self.http.active_origin())?;
        qr_http.set_route_16k_capped(self.http.is_route_16k_capped());

        let rt = RealtimeClient::new(qr_http.clone(), RealtimeTransportMode::Auto);
        let mut rt_rx = rt.subscribe();
        rt.start();

        let qr_id = info.qr_id.clone();
        let secret = info.secret.clone();

        tokio::spawn(async move {
            let mut poll_interval = tokio::time::interval(Duration::from_millis(2_500));
            // Skip immediate tick so Socket.IO qr:watch gets first chance
            poll_interval.tick().await;

            let outcome = loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        break QrApprovalOutcome::Cancelled;
                    }
                    maybe_notif = rt_rx.recv() => {
                        match maybe_notif {
                            Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected { .. })) => {
                                let _ = rt.emit(ClientEvent::QrWatch(json!({
                                    "qrId": qr_id,
                                    "secret": secret,
                                }))).await;
                            }
                            Ok(RealtimeNotification::Event(ServerEvent::QrApproved(payload))) => {
                                let tok = payload
                                    .get("token")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned);
                                let user = payload
                                    .get("user")
                                    .cloned()
                                    .and_then(|u| serde_json::from_value::<NexusUser>(u).ok());
                                if let (Some(token), Some(user)) = (tok, user) {
                                    break QrApprovalOutcome::Approved {
                                        token,
                                        user: Box::new(user),
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                    _ = poll_interval.tick() => {
                        match qr_http.poll_qr_login(&qr_id, &secret).await {
                            Ok(poll) => match poll.status {
                                QrPollStatus::Approved => {
                                    if let (Some(token), Some(user)) = (poll.token, poll.user) {
                                        break QrApprovalOutcome::Approved {
                                            token,
                                            user: Box::new(user),
                                        };
                                    }
                                }
                                QrPollStatus::Expired => {
                                    break QrApprovalOutcome::Expired;
                                }
                                QrPollStatus::Pending => {}
                            },
                            Err(err) => {
                                tracing::debug!(%err, "QR poll transient error");
                            }
                        }
                    }
                }
            };

            rt.stop();
            let _ = result_tx.send(outcome);
        });

        Ok(QrLoginHandle {
            info,
            result_rx,
            cancel_guard: QrCancelGuard {
                cancel_tx: Some(cancel_tx),
            },
        })
    }

    /// Persists token, loads/uploads E2EE P-256 identity, downloads `InitialData` + `Contacts`,
    /// synthesizes DM channels, and persists the full snapshot into SQLite WAL `LocalStore`.
    pub async fn complete_login_bootstrap(
        &self,
        token: String,
        user: NexusUser,
    ) -> CoreResult<BootstrapBundle> {
        self.complete_login_bootstrap_with_timeout(token, user, None)
            .await
    }

    async fn complete_login_bootstrap_with_timeout(
        &self,
        token: String,
        user: NexusUser,
        initial_data_timeout: Option<Duration>,
    ) -> CoreResult<BootstrapBundle> {
        let prev_bearer = self.http.bearer_token();
        self.http.set_bearer_token(Some(token.clone()));

        let res = async {
            let e2ee_identity = self.load_or_create_e2ee_identity(&user.id)?;

            // Best-effort upload of our 65B uncompressed P-256 public key
            let key_upload = self
                .http
                .upload_e2ee_public_key(e2ee_identity.public_key_base64());
            let key_res = match initial_data_timeout {
                Some(t) => {
                    match tokio::time::timeout(t.min(Duration::from_secs(3)), key_upload).await {
                        Ok(r) => r,
                        Err(_) => Err(CoreError::Network("E2EE key upload timed out".into())),
                    }
                }
                None => key_upload.await,
            };
            if let Err(err) = key_res {
                tracing::warn!(%err, "Deferred E2EE public key upload");
            }

            // Fetch initial-data and contacts concurrently, bounded when restoring startup
            let (init_res, contacts_res) = match initial_data_timeout {
                Some(t) => {
                    let (ir, cr) = tokio::join!(
                        self.http.fetch_initial_data_with_timeout(t),
                        tokio::time::timeout(t, self.http.fetch_contacts())
                    );
                    let contacts = match cr {
                        Ok(Ok(list)) => Ok(list),
                        Ok(Err(err)) => Err(err),
                        Err(_) => Err(CoreError::Network("contacts timed out".into())),
                    };
                    (ir, contacts)
                }
                None => tokio::join!(self.http.fetch_initial_data(), self.http.fetch_contacts()),
            };
            let mut initial_data = init_res?;
            let contacts = contacts_res.unwrap_or_default();

            if initial_data.user.is_none() {
                initial_data.user = Some(user.clone());
            }

            // Account / server isolation: wipe prior SQLite rows if switching user or origin
            self.wipe_store_if_account_or_server_changed(&user.id);

            // Persist bootstrap snapshot into SQLite WAL BEFORE committing auth token into SecretStore
            self.persist_bootstrap_to_store(&user, &initial_data, &contacts)?;
            self.secrets
                .set_secret(SECRET_KEY_AUTH_TOKEN, token.as_bytes())?;

            Ok(BootstrapBundle {
                token,
                user,
                e2ee_identity,
                initial_data,
                contacts,
                offline_cached: false,
            })
        }
        .await;

        if res.is_err() {
            self.http.set_bearer_token(prev_bearer);
        }
        res
    }

    pub(crate) fn wipe_store_if_account_or_server_changed(&self, user_id: &str) {
        let prev_user_id = self
            .store
            .get_meta(META_KEY_CURRENT_USER_JSON)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<NexusUser>(&raw).ok())
            .map(|u| u.id);
        let prev_origin = self.store.get_meta(META_KEY_ACTIVE_ORIGIN).ok().flatten();
        let cur_origin = self.http.active_origin();
        let user_changed = prev_user_id
            .as_deref()
            .is_some_and(|prev| !prev.is_empty() && prev != user_id);
        let server_changed = prev_origin.as_deref().is_some_and(|prev| {
            !prev.is_empty()
                && !prev.eq_ignore_ascii_case(&cur_origin)
                && !(is_trusted_astra_cluster_origin(prev)
                    && is_trusted_astra_cluster_origin(&cur_origin))
        });
        if user_changed || server_changed {
            let _ = self.store.wipe_sensitive_session_data();
        }
    }

    /// Signs out on the server (bounded by [`LOGOUT_NETWORK_TIMEOUT`] so offline logout never hangs),
    /// deletes `astra_session_token` from OS `SecretStore` (preserving `astra_e2ee_priv_<uid>` so
    /// E2EE history survives re-login), and wipes account-specific SQLite cache while keeping global prefs.
    pub async fn logout(&self) -> CoreResult<()> {
        self.logout_with_timeout(LOGOUT_NETWORK_TIMEOUT).await
    }

    pub async fn logout_with_timeout(&self, timeout: Duration) -> CoreResult<()> {
        if tokio::time::timeout(timeout, self.http.logout())
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "Logout HTTP request timed out; wiping local session immediately"
            );
        }
        self.wipe_local_session_keep_e2ee_key();
        Ok(())
    }

    pub fn wipe_local_session_keep_e2ee_key(&self) {
        *self.pending_2fa_temp_token.lock() = None;
        self.http.set_bearer_token(None);
        let _ = self.secrets.delete_secret(SECRET_KEY_AUTH_TOKEN);
        let _ = self.store.wipe_sensitive_session_data();
    }

    /// Wipes session secrets, local SQLite cache, and the deleted user's private E2EE key.
    pub fn wipe_local_account_deleted(&self, deleted_user_id: Option<&str>) {
        self.wipe_local_session_keep_e2ee_key();
        if let Some(uid) = deleted_user_id.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self
                .secrets
                .delete_secret(&e2ee_private_key_secret_name(uid));
        }
    }

    fn persist_bootstrap_to_store(
        &self,
        me: &NexusUser,
        init: &InitialDataResponse,
        contacts: &[NexusUser],
    ) -> CoreResult<()> {
        let _ = self
            .store
            .set_meta(META_KEY_ACTIVE_ORIGIN, &self.http.active_origin());
        let _ = self.store.set_meta(
            META_KEY_ROUTE_16K_CAPPED,
            if self.http.is_route_16k_capped() {
                "1"
            } else {
                "0"
            },
        );
        if let Ok(user_json) = serde_json::to_string(me) {
            let _ = self.store.set_meta(META_KEY_CURRENT_USER_JSON, &user_json);
        }
        if let Some(ref srv) = init.server_name {
            let _ = self.store.set_meta(META_KEY_SERVER_NAME, srv);
        }
        if let Some(ts) = init.server_time {
            let _ = self.store.set_meta(META_KEY_LAST_SYNC_MS, &ts.to_string());
        }

        // Merge users from me + init.users + init.online_users + contacts + userMeta E2EE keys
        let mut users_map: HashMap<String, NexusUser> = HashMap::new();
        users_map.insert(me.id.clone(), me.clone());
        for u in &init.users {
            users_map.insert(u.id.clone(), u.clone());
        }
        for u in &init.online_users {
            users_map.entry(u.id.clone()).or_insert_with(|| u.clone());
        }
        for c in contacts {
            users_map
                .entry(c.id.clone())
                .and_modify(|existing| {
                    if c.last_message_at.is_some() {
                        existing.last_message_at = c.last_message_at;
                    }
                    if c.e2ee_public_key.is_some() {
                        existing.e2ee_public_key = c.e2ee_public_key.clone();
                    }
                    if !c.e2ee_public_keys.is_empty() {
                        existing.e2ee_public_keys = c.e2ee_public_keys.clone();
                    }
                })
                .or_insert_with(|| c.clone());
        }
        for (uid, meta) in &init.user_meta {
            users_map
                .entry(uid.clone())
                .and_modify(|u| {
                    if meta.e2ee_public_key.is_some() {
                        u.e2ee_public_key = meta.e2ee_public_key.clone();
                    }
                    if !meta.e2ee_public_keys.is_empty() {
                        u.e2ee_public_keys = meta.e2ee_public_keys.clone();
                    }
                    if !meta.custom_avatar_url.is_empty() {
                        u.custom_avatar_url = Some(meta.custom_avatar_url.clone());
                    }
                    if meta.last_seen.is_some() {
                        u.last_seen = meta.last_seen;
                    }
                })
                .or_insert_with(|| NexusUser {
                    id: uid.clone(),
                    display_name: uid.clone(),
                    e2ee_public_key: meta.e2ee_public_key.clone(),
                    e2ee_public_keys: meta.e2ee_public_keys.clone(),
                    last_seen: meta.last_seen,
                    ..Default::default()
                });
        }
        let all_users: Vec<NexusUser> = users_map.values().cloned().collect();
        self.store.upsert_users(&all_users)?;

        if !init.servers.is_empty() {
            let _ = self.store.replace_servers(&init.servers);
        }

        // Build full channel list = server/group channels + Saved + synthesized DM channels for contacts
        let mut channels = init.channels.clone();
        let saved_id = make_saved_channel_id(&me.id);
        if !channels.iter().any(|c| c.id == saved_id) {
            channels.push(NexusChannel {
                id: saved_id,
                name: "Избранное".to_string(),
                kind: "saved".to_string(),
                icon: Some("🔖".to_string()),
                ..Default::default()
            });
        }
        for peer in contacts {
            if peer.id.is_empty() || peer.id == me.id {
                continue;
            }
            let dm_id = make_dm_channel_id(&me.id, &peer.id);
            if !channels.iter().any(|c| c.id == dm_id) {
                channels.push(NexusChannel {
                    id: dm_id.clone(),
                    name: peer.effective_display_name().to_string(),
                    kind: "dm".to_string(),
                    icon: Some(if peer.avatar.is_empty() {
                        "💬".to_string()
                    } else {
                        peer.avatar.clone()
                    }),
                    member_ids: vec![me.id.clone(), peer.id.clone()],
                    ..Default::default()
                });
            }
        }
        self.store.upsert_channels(&channels)?;

        // Persist lastMessageAtByChannel & contact last_message_at timestamps in one transaction
        let mut activity_batch: Vec<(String, i64)> = Vec::new();
        for (ch_id, ts) in &init.last_message_at_by_channel {
            activity_batch.push((ch_id.clone(), *ts));
        }
        for peer in contacts {
            if let Some(ts) = peer.last_message_at
                && ts > 0
                && peer.id != me.id
            {
                let dm_id = make_dm_channel_id(&me.id, &peer.id);
                activity_batch.push((dm_id, ts));
            }
        }
        let _ = self.store.update_channels_activity_batch(&activity_batch);

        // Persist messages (automatically scrubbed for E2EE / View-Once inside LocalStore!)
        if !init.messages.is_empty() {
            self.store.upsert_messages(&init.messages)?;
        }

        // Persist read receipts and account-scoped read cursors in transactions
        let mut receipt_batch: Vec<(String, String, i64)> = Vec::new();
        let mut own_cursor_batch: Vec<(String, i64, Option<String>)> = Vec::new();
        for (ch_id, by_user) in &init.read_receipts {
            for (uid, ts) in by_user {
                receipt_batch.push((ch_id.clone(), uid.clone(), *ts));
                if uid == &me.id && *ts > 0 {
                    own_cursor_batch.push((ch_id.clone(), *ts, None));
                }
            }
        }
        let _ = self.store.upsert_read_receipts_batch(&receipt_batch);
        let _ = self
            .store
            .upsert_account_read_cursors_batch(&me.id, &own_cursor_batch);

        Ok(())
    }
}

fn split_2fa_code(
    totp_code: Option<&str>,
    backup_code: Option<&str>,
) -> (Option<String>, Option<String>) {
    let explicit_backup = backup_code
        .map(|s| s.trim().replace([' ', '-'], ""))
        .filter(|s| !s.is_empty());
    if let Some(bk) = explicit_backup {
        let clean_totp = totp_code
            .map(|s| s.trim().replace([' ', '-'], ""))
            .filter(|s| !s.is_empty());
        return (clean_totp, Some(bk));
    }
    let Some(raw) = totp_code.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let compact = raw.replace([' ', '-'], "");
    if compact.len() == 6 && compact.chars().all(|c| c.is_ascii_digit()) {
        (Some(compact), None)
    } else {
        (None, Some(compact))
    }
}

fn is_trusted_astra_cluster_origin(raw_origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_origin.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    crate::config::is_trusted_static_backend_host(host)
        || crate::config::is_valid_dynamic_tunnel_host(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_auth_mock<F, Fut>(handler: F) -> String
    where
        F: Fn(String, String, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Vec<u8>)> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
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
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let hdr = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = hdr.lines();
                    let mut first = lines.next().unwrap_or_default().split_whitespace();
                    let method = first.next().unwrap_or("GET").to_string();
                    let path = first.next().unwrap_or("/").to_string();
                    let mut content_len = 0usize;
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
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

                    let (status, resp_body) = h(method, path, body).await;
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn password_2fa_login_restore_and_logout_preserve_e2ee_key() {
        let uploaded_e2ee = Arc::new(AtomicUsize::new(0));
        let uploaded_c = uploaded_e2ee.clone();

        let origin = spawn_auth_mock(move |_method, path, body| {
            let up = uploaded_c.clone();
            async move {
                if path == "/api/auth/login" {
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let totp = v.get("totpCode").and_then(|t| t.as_str()).unwrap_or("");
                    if totp.is_empty() {
                        return (
                            200,
                            r#"{"success":false,"requires2FA":true,"message":"Введите 6-значный код"}"#.as_bytes().to_vec(),
                        );
                    }
                    if totp != "123456" {
                        return (
                            401,
                            r#"{"error":"Неверный код 2FA","requires2FA":true}"#.as_bytes().to_vec(),
                        );
                    }
                    return (
                        200,
                        r#"{"success":true,"token":"tok_stage2_ok","user":{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"developer"}}"#.as_bytes().to_vec(),
                    );
                }
                if path == "/api/auth/verify-session" {
                    return (
                        200,
                        r#"{"success":true,"user":{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"developer"}}"#.as_bytes().to_vec(),
                    );
                }
                if path == "/api/user/e2ee-key" {
                    up.fetch_add(1, Ordering::SeqCst);
                    return (200, br#"{"ok":true}"#.to_vec());
                }
                if path == "/api/initial-data" {
                    return (
                        200,
                        r#"{"serverName":"Astra HQ","channels":[{"id":"general","name":"Основной","type":"text"}],"messages":[{"id":"m1","channelId":"general","userId":"usr_2","displayName":"Bob","text":"Hi","timestamp":1000}],"onlineUsers":[{"id":"usr_2","username":"bob","displayName":"Bob","avatar":"🚀","role":"user"}]}"#.as_bytes().to_vec(),
                    );
                }
                if path == "/api/contacts" {
                    return (
                        200,
                        r#"{"contacts":[{"id":"usr_2","username":"bob","displayName":"Bob","avatar":"🚀","role":"user","lastMessageAt":5000}]}"#.as_bytes().to_vec(),
                    );
                }
                if path == "/api/auth/logout" {
                    return (200, br#"{"ok":true}"#.to_vec());
                }
                (404, br#"{"error":"not found"}"#.to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http, store.clone(), secrets.clone());

        // 1. Without TOTP -> Requires2FA
        let step1 = auth
            .login_password("Alice", "pw", None, None, None)
            .await
            .unwrap();
        assert!(matches!(step1, PasswordLoginOutcome::Requires2FA { .. }));

        // 2. Wrong TOTP -> Invalid2FA (HTTP 401 with requires2FA: true preserved!)
        let step2 = auth
            .login_password("Alice", "pw", Some("000000"), None, None)
            .await
            .unwrap();
        assert!(matches!(step2, PasswordLoginOutcome::Invalid2FA { .. }));

        // 3. Valid TOTP -> Authenticated + E2EE key generated & uploaded + SQLite bootstrapped
        let step3 = auth
            .login_password("Alice", "pw", Some("123456"), None, None)
            .await
            .unwrap();
        let pub_key_first = match step3 {
            PasswordLoginOutcome::Authenticated(bundle) => {
                assert_eq!(bundle.token, "tok_stage2_ok");
                assert_eq!(bundle.initial_data.server_name.as_deref(), Some("Astra HQ"));
                assert_eq!(bundle.contacts.len(), 1);
                bundle.e2ee_identity.public_key_base64().to_string()
            }
            other => panic!("expected Authenticated, got {other:?}"),
        };
        assert_eq!(uploaded_e2ee.load(Ordering::SeqCst), 1);
        assert!(
            store
                .list_channels()
                .unwrap()
                .iter()
                .any(|c| c.channel.id == "dm:usr_1_usr_2")
        );

        // 4. Session restore reuses same token AND same persisted E2EE keypair
        let restored = auth.restore_session().await.unwrap();
        match restored {
            SessionRestoreOutcome::Restored(b) => {
                assert_eq!(b.e2ee_identity.public_key_base64(), pub_key_first);
            }
            other => panic!("expected Restored, got {other:?}"),
        }

        // 5. Logout clears auth token & SQLite cache but preserves E2EE private scalar
        auth.logout().await.unwrap();
        assert!(secrets.get_secret(SECRET_KEY_AUTH_TOKEN).is_none());
        assert!(
            secrets
                .get_secret(&e2ee_private_key_secret_name("usr_1"))
                .is_some()
        );
        assert!(store.list_channels().unwrap().is_empty());
    }

    #[tokio::test]
    async fn qr_login_approves_via_polling_room_watch() {
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_c = polls.clone();

        let origin = spawn_auth_mock(move |_method, path, _body| {
            let pc = polls_c.clone();
            async move {
                if path == "/api/auth/qr/init" {
                    return (
                        200,
                        br#"{"qrId":"qr_abc","secret":"sec_xyz","payload":"astra-qr:qr_abc:sec_xyz","expiresAt":9999999999999}"#.to_vec(),
                    );
                }
                if path.starts_with("/api/auth/qr/poll") {
                    let n = pc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return (200, br#"{"status":"pending"}"#.to_vec());
                    }
                    return (
                        200,
                        r#"{"status":"approved","token":"tok_qr_99","user":{"id":"usr_9","username":"neo","displayName":"Neo","avatar":"🕶️","role":"user"}}"#.as_bytes().to_vec(),
                    );
                }
                if path.starts_with("/socket.io/") {
                    // Simulate Engine.IO polling handshake delivering qr:approved directly over qr:qr_abc!
                    if !path.contains("sid=") {
                        return (
                            200,
                            br#"0{"sid":"sid_qr","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#.to_vec(),
                        );
                    }
                    if _method == "POST" {
                        return (200, b"ok".to_vec());
                    }
                    return (
                        200,
                        r#"42["qr:approved",{"token":"tok_qr_ws","user":{"id":"usr_9","username":"neo","displayName":"Neo","avatar":"🕶️","role":"user"}}]"#.as_bytes().to_vec(),
                    );
                }
                (404, br#"{}"#.to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_route_16k_capped(true); // force polling-only anti-TSPU path
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http, store, secrets);

        let handle = auth.start_qr_login("Astra Rust Test").await.unwrap();
        let (info, result_rx, _guard) = handle.split();
        assert_eq!(info.payload, "astra-qr:qr_abc:sec_xyz");

        let outcome = tokio::time::timeout(Duration::from_secs(5), result_rx)
            .await
            .expect("qr timeout")
            .expect("qr channel");
        match outcome {
            QrApprovalOutcome::Approved { token, user } => {
                assert_eq!(token, "tok_qr_ws");
                assert_eq!(user.username, "neo");
            }
            other => panic!("expected Approved, got {other:?}"),
        }
    }

    #[test]
    fn transient_secret_error_refuses_to_overwrite_e2ee_key() {
        struct LockedSecretStore;
        impl SecretStore for LockedSecretStore {
            fn get_secret_status(&self, _key: &str) -> SecretReadResult {
                SecretReadResult::TransientError("keystore locked".into())
            }
            fn set_secret(&self, _key: &str, _value: &[u8]) -> CoreResult<()> {
                panic!("set_secret MUST NOT be called when E2EE key read fails transiently!");
            }
            fn delete_secret(&self, _key: &str) -> CoreResult<()> {
                Ok(())
            }
        }

        let http = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let auth = AuthManager::new(http, store, Arc::new(LockedSecretStore));
        let err = auth.load_or_create_e2ee_identity("usr_1").unwrap_err();
        assert!(matches!(err, CoreError::TransientSecretStore(_)));
    }

    #[tokio::test]
    async fn restore_session_preserves_token_and_cache_on_captive_portal_html_401_403_and_empty_200()
     {
        for (status, body) in [
            (
                401u16,
                b"<html><body>Captive Portal Login</body></html>".to_vec(),
            ),
            (403u16, b"<html><body>WAF Blocked</body></html>".to_vec()),
            (200u16, b"{}".to_vec()),
        ] {
            let body_c = body.clone();
            let origin = spawn_auth_mock(move |_m, _p, _b| {
                let b = body_c.clone();
                async move { (status, b) }
            })
            .await;

            let http = AstraHttpClient::new(&origin).unwrap();
            let store = LocalStore::open_in_memory().unwrap();
            let cached_user = NexusUser {
                id: "usr_1".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            };
            store
                .set_meta(
                    META_KEY_CURRENT_USER_JSON,
                    &serde_json::to_string(&cached_user).unwrap(),
                )
                .unwrap();
            let secrets = Arc::new(MemorySecretStore::default());
            secrets
                .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_keep_me")
                .unwrap();

            let auth = AuthManager::new(http, store.clone(), secrets.clone());
            let outcome = auth.restore_session().await.unwrap();
            match outcome {
                SessionRestoreOutcome::Restored(b) => {
                    assert!(b.offline_cached);
                    assert_eq!(b.token, "tok_keep_me");
                }
                other => {
                    panic!("expected offline Restored for captive status {status}, got {other:?}")
                }
            }
            assert_eq!(
                secrets.get_secret(SECRET_KEY_AUTH_TOKEN).as_deref(),
                Some(b"tok_keep_me".as_slice())
            );
        }
    }

    #[tokio::test]
    async fn login_accepts_real_server_payload_with_dual_display_name_and_extra_fields() {
        let user_json = r##"{
            "id": "usr_arlekin_01",
            "username": "arlekin",
            "displayName": "Arlekin",
            "name": "Arlekin",
            "avatar": "/uploads/avatars/avatar_test.jpg",
            "role": "developer",
            "isBanned": false,
            "createdAt": 1794136457519,
            "bannerPresetId": "aurora",
            "statusEmoji": "💻 ",
            "statusText": "Работаю",
            "customAvatarUrl": "/uploads/avatars/avatar_test.jpg",
            "customTitle": "Основатель 🍷 ",
            "customTitleColor": "#EC4899",
            "hideRoleBadge": true,
            "lastSeen": 1797325010929,
            "activity": null,
            "e2eePublicKey": "BFakeKey1",
            "e2eePublicKeys": ["BFakeKey1", "BFakeKey2"],
            "unknownFutureField": { "v": 1 }
        }"##;
        let login_body = format!(
            r#"{{"success":true,"token":"tok_anonymized_test_token_000000","user":{user_json},"extraServerMeta":"ignored"}}"#
        );
        let verify_body = format!(r#"{{"success":true,"user":{user_json}}}"#);
        let init_body = format!(
            r##"{{
                "serverName": "Astra Nexus",
                "channels": [{{"id": "general", "name": "Основной", "type": "text"}}],
                "messages": [{{
                    "id": "msg_1",
                    "channelId": "general",
                    "text": "Привет!",
                    "timestamp": 1797325011000,
                    "user": {user_json}
                }}],
                "onlineUsers": [{user_json}],
                "userMeta": {{
                    "usr_arlekin_01": {{
                        "bannerPresetId": "aurora",
                        "statusEmoji": "💻 ",
                        "statusText": "Работаю",
                        "customAvatarUrl": "/uploads/avatars/avatar_test.jpg",
                        "customTitle": "Основатель 🍷 ",
                        "customTitleColor": "#EC4899",
                        "hideRoleBadge": true,
                        "lastSeen": 1797325010929,
                        "activity": null,
                        "e2eePublicKey": "BFakeKey1",
                        "e2eePublicKeys": ["BFakeKey1", "BFakeKey2"]
                    }}
                }},
                "pins": {{
                    "general": [{{
                        "id": "msg_1",
                        "authorName": "Arlekin",
                        "previewText": "Привет!",
                        "timestamp": 1797325011000
                    }}]
                }}
            }}"##
        );
        let contacts_body = format!(r#"{{"contacts":[{user_json}]}}"#);

        let origin = spawn_auth_mock(move |_method, path, _body| {
            let lb = login_body.clone();
            let vb = verify_body.clone();
            let ib = init_body.clone();
            let cb = contacts_body.clone();
            async move {
                match path.as_str() {
                    "/api/auth/login" => (200, lb.into_bytes()),
                    "/api/auth/verify-session" => (200, vb.into_bytes()),
                    "/api/user/e2ee-key" => (200, br#"{"ok":true}"#.to_vec()),
                    "/api/initial-data" => (200, ib.into_bytes()),
                    "/api/contacts" => (200, cb.into_bytes()),
                    _ => (404, br#"{"error":"not found"}"#.to_vec()),
                }
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http, store, secrets);

        let outcome = auth
            .login_password("arlekin", "pw", None, None, None)
            .await
            .unwrap();
        let bundle = match outcome {
            PasswordLoginOutcome::Authenticated(b) => b,
            other => panic!("expected Authenticated, got {other:?}"),
        };
        assert_eq!(bundle.token, "tok_anonymized_test_token_000000");
        assert_eq!(bundle.user.display_name, "Arlekin");
        assert_eq!(bundle.user.role, "developer");
        assert!(bundle.user.activity.is_none());
        assert_eq!(
            bundle.user.e2ee_public_keys,
            vec!["BFakeKey1".to_string(), "BFakeKey2".to_string()]
        );
        assert_eq!(bundle.user.hide_role_badge, Some(true));
        assert_eq!(bundle.user.custom_title_color.as_deref(), Some("#EC4899"));
        assert_eq!(bundle.initial_data.messages.len(), 1);
        assert_eq!(bundle.initial_data.messages[0].display_name, "Arlekin");

        let restored = auth.restore_session().await.unwrap();
        assert!(matches!(restored, SessionRestoreOutcome::Restored(_)));
    }

    #[tokio::test]
    async fn login_http_200_parse_error_never_returns_http_status_or_leaks_token() {
        let origin = spawn_auth_mock(|_method, path, _body| async move {
            if path == "/api/auth/login" {
                return (
                    200,
                    br#"{"success":true,"token":"tok_must_not_leak_in_err","user":12345}"#.to_vec(),
                );
            }
            (404, br#"{}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let req = AuthLoginRequest {
            username: "arlekin".to_string(),
            password: "pw".to_string(),
            totp_code: None,
            totp: None,
            code: None,
            backup_code: None,
            temp_token: None,
            device_info: None,
        };
        let err = http.login(&req).await.unwrap_err();
        match err {
            CoreError::Serialization(msg) => {
                assert!(!msg.contains("tok_must_not_leak_in_err"));
            }
            other => panic!("expected CoreError::Serialization, got {other:?}"),
        }
    }

    #[test]
    fn qr_init_accepts_dual_qr_id_and_qr_token_from_server() {
        let raw = r#"{"ok":true,"qrId":"qr_123","secret":"sec_456","qrToken":"astra-qr:qr_123:sec_456","expiresAt":1797325999000}"#;
        let parsed: QrInitResponse = serde_json::from_str(raw).expect("qr init");
        assert_eq!(parsed.qr_id, "qr_123");
        assert_eq!(parsed.secret, "sec_456");
        assert_eq!(parsed.payload, "astra-qr:qr_123:sec_456");
        assert_eq!(parsed.expires_at, Some(1797325999000));
    }

    #[tokio::test]
    async fn restore_session_preserves_freshly_discovered_mirror_over_stale_sqlite_origin() {
        // Closed loopback port simulating a dead previously saved mirror (e.g. expired trycloudflare / blocked :8443)
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_origin = format!("http://{}", dead_listener.local_addr().unwrap());
        drop(dead_listener);

        let live_origin = spawn_auth_mock(|_method, path, _body| async move {
            if path.starts_with("/api/ping") {
                let pad = "x".repeat(18_500);
                return (
                    200,
                    format!(r#"{{"ok":true,"serverName":"LiveMirror","pad":"{pad}"}}"#)
                        .into_bytes(),
                );
            }
            if path == "/api/auth/verify-session" {
                return (
                    200,
                    r#"{"success":true,"user":{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"user"}}"#
                        .as_bytes()
                        .to_vec(),
                );
            }
            if path == "/api/user/e2ee-key" {
                return (200, br#"{"ok":true}"#.to_vec());
            }
            if path == "/api/initial-data" {
                return (
                    200,
                    r#"{"serverName":"LiveMirror","channels":[{"id":"general","name":"General","type":"text"}]}"#
                        .as_bytes()
                        .to_vec(),
                );
            }
            if path == "/api/contacts" {
                return (200, br#"{"contacts":[]}"#.to_vec());
            }
            (404, br#"{"error":"not found"}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&dead_origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        store
            .set_meta(META_KEY_ACTIVE_ORIGIN, &dead_origin)
            .unwrap();
        store.set_meta(META_KEY_ROUTE_16K_CAPPED, "1").unwrap();
        let cached_user = NexusUser {
            id: "usr_1".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        store
            .set_meta(
                META_KEY_CURRENT_USER_JSON,
                &serde_json::to_string(&cached_user).unwrap(),
            )
            .unwrap();

        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_live_session")
            .unwrap();

        // Simulate desktop startup sequence: discover_and_select_mirror -> restore_session
        let cands = vec![crate::net::MirrorCandidate {
            origin: live_origin.clone(),
            stagger_ms: 0,
        }];
        let win = http.discover_and_select_mirror(Some(&cands)).await.unwrap();
        assert_eq!(win.origin, live_origin);
        assert!(!win.route_16k_capped);

        let auth = AuthManager::new(http.clone(), store, secrets);
        let outcome = auth.restore_session().await.unwrap();
        match outcome {
            SessionRestoreOutcome::Restored(bundle) => {
                assert!(
                    !bundle.offline_cached,
                    "restore_session clobbered live mirror with dead SQLite origin and fell back to offline cache"
                );
                assert_eq!(
                    bundle.initial_data.server_name.as_deref(),
                    Some("LiveMirror")
                );
            }
            other => panic!("expected online Restored on discovered live mirror, got {other:?}"),
        }
        assert_eq!(http.active_origin(), live_origin);
        assert!(
            !http.is_route_16k_capped(),
            "stale SQLite route_16k_capped=1 must not overwrite freshly probed uncapped route"
        );
    }

    #[tokio::test]
    async fn complete_login_bootstrap_defers_token_commit_on_initial_data_failure() {
        let origin = spawn_auth_mock(|_method, path, _body| async move {
            if path == "/api/auth/login" {
                return (
                    200,
                    r#"{"success":true,"token":"tok_user_b","user":{"id":"usr_b","username":"bob","displayName":"Bob","avatar":"🚀","role":"user"}}"#
                        .as_bytes()
                        .to_vec(),
                );
            }
            if path == "/api/user/e2ee-key" {
                return (200, br#"{"ok":true}"#.to_vec());
            }
            if path == "/api/initial-data" || path == "/api/auth/verify-session" {
                return (503, br#"{"error":"upstream unavailable"}"#.to_vec());
            }
            if path == "/api/contacts" {
                return (200, br#"{"contacts":[]}"#.to_vec());
            }
            (404, br#"{"error":"not found"}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let user_a = NexusUser {
            id: "usr_a".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        store
            .set_meta(
                META_KEY_CURRENT_USER_JSON,
                &serde_json::to_string(&user_a).unwrap(),
            )
            .unwrap();
        store
            .upsert_channels(&[NexusChannel {
                id: "dm:usr_a_friend".into(),
                name: "Alice Private DM".into(),
                kind: "dm".into(),
                ..Default::default()
            }])
            .unwrap();

        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http.clone(), store, secrets.clone());

        // User B login fails during /api/initial-data
        let err = auth
            .login_password("bob", "pw", None, None, None)
            .await
            .expect_err("login_password must fail when /api/initial-data returns 503");
        assert!(matches!(err, CoreError::HttpStatus { status: 503, .. }));

        // Token B MUST NOT be committed to SecretStore or left active in HTTP client
        assert!(
            secrets.get_secret(SECRET_KEY_AUTH_TOKEN).is_none(),
            "token_B was prematurely persisted to SecretStore despite failed bootstrap"
        );
        assert!(
            http.bearer_token().is_none(),
            "in-memory bearer token was not rolled back on failed bootstrap"
        );

        // Subsequent offline restore MUST NOT open user_A's cached chats under token_B
        let restore = auth.restore_session().await.unwrap();
        assert!(
            matches!(restore, SessionRestoreOutcome::NeedsLogin),
            "expected NeedsLogin after failed bootstrap, got {restore:?}"
        );
    }

    #[test]
    fn mirror_switch_within_trusted_astra_cluster_preserves_outbox_and_drafts() {
        use crate::models::{CloudDraftRecord, OutboxItem, OutboxState};

        let http = AstraHttpClient::new("https://arlekin.com.ru:8443").unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http.clone(), store.clone(), secrets);

        let user_1 = NexusUser {
            id: "usr_1".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let seed_local_state = |origin: &str| {
            store.set_meta(META_KEY_ACTIVE_ORIGIN, origin).unwrap();
            store
                .set_meta(
                    META_KEY_CURRENT_USER_JSON,
                    &serde_json::to_string(&user_1).unwrap(),
                )
                .unwrap();
            store
                .enqueue_outbox(&OutboxItem {
                    client_temp_id: "tmp_pending_1".into(),
                    channel_id: "general".into(),
                    text: "Offline message".into(),
                    payload_json: r#"{"channelId":"general","text":"Offline message"}"#.into(),
                    state: OutboxState::Queued,
                    retry_count: 0,
                    last_error: None,
                    created_at: 1000,
                    updated_at: 1000,
                })
                .unwrap();
            store
                .save_draft(
                    "general",
                    &CloudDraftRecord {
                        text: "Unsent draft".into(),
                        reply_to_id: None,
                        updated_at: 1000,
                    },
                    false,
                )
                .unwrap();
        };

        // 1. Switching between trusted mirrors of the same Astra cluster for the same user must preserve outbox & drafts
        seed_local_state("https://arlekin.com.ru:8443");
        for mirror in [
            "https://www.arlekin.com.ru",
            "https://pampuganaramon.twilightparadox.com:2053",
            "https://31.57.13.130",
            "https://species-council-scholar-slip.trycloudflare.com",
        ] {
            http.set_active_origin(mirror);
            auth.wipe_store_if_account_or_server_changed("usr_1");
            assert_eq!(
                store.list_outbox_fifo().unwrap().len(),
                1,
                "outbox wiped on trusted cluster mirror switch to {mirror}"
            );
            assert_eq!(
                store.load_draft("general").unwrap().map(|d| d.text),
                Some("Unsent draft".to_string()),
                "draft wiped on trusted cluster mirror switch to {mirror}"
            );
            store.set_meta(META_KEY_ACTIVE_ORIGIN, mirror).unwrap();
        }

        // 2. Switching to an external non-cluster server MUST still wipe outbox & drafts
        http.set_active_origin("https://other-selfhosted.example.com");
        auth.wipe_store_if_account_or_server_changed("usr_1");
        assert!(store.list_outbox_fifo().unwrap().is_empty());
        assert!(store.load_draft("general").unwrap().is_none());

        // 3. Switching user on the same trusted mirror MUST still wipe outbox & drafts
        seed_local_state("https://www.arlekin.com.ru");
        http.set_active_origin("https://www.arlekin.com.ru");
        auth.wipe_store_if_account_or_server_changed("usr_2");
        assert!(store.list_outbox_fifo().unwrap().is_empty());
        assert!(store.load_draft("general").unwrap().is_none());
    }

    #[tokio::test]
    async fn restore_session_retries_transient_verify_session_failure_and_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let verify_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = verify_hits.clone();
        let origin = spawn_auth_mock(move |_method, path, _body| {
            let hits = hits_c.clone();
            async move {
                match path.as_str() {
                    "/api/auth/verify-session" => {
                        let attempt = hits.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            (503, br#"{"error":"temporary gateway hiccup"}"#.to_vec())
                        } else {
                            (
                                200,
                                r#"{"success":true,"user":{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"user"}}"#
                                    .as_bytes()
                                    .to_vec(),
                            )
                        }
                    }
                    "/api/user/e2ee-key" => (200, br#"{"ok":true}"#.to_vec()),
                    "/api/initial-data" => (
                        200,
                        r#"{"serverName":"Astra","channels":[{"id":"general","name":"общий","type":"text"}],"users":[{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"user"}]}"#
                            .as_bytes()
                            .to_vec(),
                    ),
                    "/api/contacts" => (200, br#"{"contacts":[]}"#.to_vec()),
                    _ => (404, br#"{"error":"not found"}"#.to_vec()),
                }
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_retry_ok")
            .unwrap();
        let auth = AuthManager::new(http, store, secrets);

        let outcome = auth
            .restore_session()
            .await
            .expect("restore_session should retry transient verify-session errors");
        assert_eq!(verify_hits.load(Ordering::SeqCst), 3);
        match outcome {
            SessionRestoreOutcome::Restored(bundle) => {
                assert!(!bundle.offline_cached);
                assert_eq!(bundle.user.id, "usr_1");
            }
            other => panic!("expected online Restored after retries, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn login_password_2fa_preserves_temp_token_and_verifies_totp_and_backup_code() {
        let seen_verify_bodies: Arc<Mutex<Vec<serde_json::Value>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_c = seen_verify_bodies.clone();

        let origin = spawn_auth_mock(move |_method, path, body| {
            let sc = seen_c.clone();
            async move {
                if path == "/api/auth/login" {
                    return (
                        200,
                        r#"{"success":false,"requires2FA":true,"tempToken":"tmp_2fa_99","message":"Введите код 2FA"}"#
                            .as_bytes()
                            .to_vec(),
                    );
                }
                if path == "/api/auth/2fa/verify-login" {
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    sc.lock().push(v.clone());
                    let temp = v.get("tempToken").and_then(|s| s.as_str()).unwrap_or("");
                    assert_eq!(temp, "tmp_2fa_99");
                    if let Some(totp) = v.get("totpCode").and_then(|s| s.as_str()) {
                        if totp == "000000" {
                            return (
                                401,
                                r#"{"error":"Неверный код 2FA"}"#.as_bytes().to_vec(),
                            );
                        }
                        if totp == "654321" {
                            return (
                                200,
                                br#"{"success":true,"token":"tok_totp_ok","user":{"id":"u1","username":"alice","displayName":"Alice","avatar":"U","role":"user"}}"#
                                    .to_vec(),
                            );
                        }
                    }
                    if let Some(bk) = v.get("backupCode").and_then(|s| s.as_str())
                        && bk == "ABCD1234"
                    {
                        return (
                            200,
                            br#"{"success":true,"token":"tok_backup_ok","user":{"id":"u1","username":"alice","displayName":"Alice","avatar":"U","role":"user"}}"#
                                .to_vec(),
                        );
                    }
                    return (401, r#"{"error":"Неверный код"}"#.as_bytes().to_vec());
                }
                if path == "/api/user/e2ee-key" {
                    return (200, br#"{"ok":true}"#.to_vec());
                }
                if path == "/api/initial-data" {
                    return (
                        200,
                        br#"{"serverName":"Astra","channels":[],"messages":[],"onlineUsers":[]}"#
                            .to_vec(),
                    );
                }
                if path == "/api/contacts" {
                    return (200, br#"{"contacts":[]}"#.to_vec());
                }
                (404, br#"{"error":"not found"}"#.to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http, store, secrets);

        // Step 1: initial password request receives tempToken
        let step1 = auth
            .login_password("Alice", "pw", None, None, None)
            .await
            .unwrap();
        let temp_tok = match step1 {
            PasswordLoginOutcome::Requires2FA { temp_token, .. } => {
                assert_eq!(temp_token.as_deref(), Some("tmp_2fa_99"));
                temp_token
            }
            other => panic!("expected Requires2FA, got {other:?}"),
        };

        // Step 2: wrong code returns HTTP 401 -> mapped to Invalid2FA while STILL preserving temp_token
        let step2 = auth
            .login_password("Alice", "pw", Some("000000"), None, temp_tok.as_deref())
            .await
            .unwrap();
        let temp_after_err = match step2 {
            PasswordLoginOutcome::Invalid2FA {
                message,
                temp_token,
            } => {
                assert_eq!(message, "Неверный код 2FA");
                assert_eq!(temp_token.as_deref(), Some("tmp_2fa_99"));
                temp_token
            }
            other => panic!("expected Invalid2FA, got {other:?}"),
        };

        // Step 3: valid 6-digit TOTP succeeds via /api/auth/2fa/verify-login EVEN with empty password
        let step3 = auth
            .login_password(
                "Alice",
                "",
                Some("654 321"),
                None,
                temp_after_err.as_deref(),
            )
            .await
            .unwrap();
        assert!(matches!(step3, PasswordLoginOutcome::Authenticated(_)));

        // Step 4: backup code (auto-classified from single input & passed explicitly) hits verify-login with backupCode
        let step4_req = auth
            .login_password("Alice", "pw", None, None, None)
            .await
            .unwrap();
        assert!(matches!(
            step4_req,
            PasswordLoginOutcome::Requires2FA { .. }
        ));
        // Omit explicit temp_token -> cached pending_2fa_temp_token must still be reused!
        let step4_ok = auth
            .login_password("Alice", "pw", Some("ABCD-1234"), None, None)
            .await
            .unwrap();
        match step4_ok {
            PasswordLoginOutcome::Authenticated(bundle) => {
                assert_eq!(bundle.token, "tok_backup_ok");
            }
            other => panic!("expected Authenticated via backup code, got {other:?}"),
        }

        let sent = seen_verify_bodies.lock();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["totpCode"], "654321");
        assert_eq!(sent[2]["backupCode"], "ABCD1234");
        assert_eq!(sent[2]["code"], "ABCD1234");
        assert!(sent[2].get("totpCode").is_none());

        assert_eq!(
            split_2fa_code(Some(" abcd-1234 "), None),
            (None, Some("abcd1234".to_string()))
        );
        assert_eq!(
            split_2fa_code(Some(" 123-456 "), None),
            (Some("123456".to_string()), None)
        );
        assert_eq!(
            split_2fa_code(None, Some(" EFGH-5678 ")),
            (None, Some("EFGH5678".to_string()))
        );
    }

    #[tokio::test]
    async fn register_account_validates_registers_and_bootstraps_session() {
        let origin = spawn_auth_mock(move |_method, path, body| async move {
            if path == "/api/auth/register" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let user = v.get("username").and_then(|s| s.as_str()).unwrap_or("");
                if user == "taken" {
                    return (
                        400,
                        r#"{"error":"Пользователь с таким логином уже существует"}"#
                            .as_bytes()
                            .to_vec(),
                    );
                }
                assert_eq!(v["displayName"], "Ольга");
                assert_eq!(v["username"], "olga77");
                assert_eq!(v["avatar"], "🚀");
                return (
                    200,
                    r#"{"success":true,"token":"tok_reg_ok","user":{"id":"usr_new","username":"olga77","displayName":"Ольга","avatar":"🚀","role":"user"}}"#
                        .as_bytes()
                        .to_vec(),
                );
            }
            if path == "/api/user/e2ee-key" {
                return (200, br#"{"ok":true}"#.to_vec());
            }
            if path == "/api/initial-data" {
                return (
                    200,
                    r#"{"serverName":"Astra","channels":[{"id":"general","name":"Общий","type":"text"}],"users":[]}"#
                        .as_bytes()
                        .to_vec(),
                );
            }
            if path == "/api/contacts" {
                return (200, br#"{"contacts":[]}"#.to_vec());
            }
            (404, br#"{"error":"not found"}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let auth = AuthManager::new(http, store, secrets.clone());

        let short_pw_err = auth
            .register_account("Ольга", "olga77", "1234567", "🚀")
            .await
            .expect_err("short password must fail");
        assert_eq!(
            short_pw_err.api_error_message(),
            "Пароль должен содержать минимум 8 символов"
        );

        let reserved_user_err = auth
            .register_account("Admin", "admin", "pass1234", "🚀")
            .await
            .expect_err("reserved username must fail");
        assert!(
            reserved_user_err
                .api_error_message()
                .contains("зарезервирован")
        );

        let bad_syntax_err = auth
            .register_account("Bad", "al..ice", "pass1234", "🚀")
            .await
            .expect_err("double-dot username must fail");
        assert!(matches!(bad_syntax_err, CoreError::InvalidArgument(_)));

        let space_pw_err = auth
            .register_account("Space", "olga78", "        ", "🚀")
            .await
            .expect_err("whitespace-only password must fail");
        assert!(
            space_pw_err
                .api_error_message()
                .contains("только из пробелов")
        );

        let dup_err = auth
            .register_account("Taken", "taken", "pass1234", "🦊")
            .await
            .expect_err("duplicate registration should return 400 error");
        assert_eq!(
            dup_err.api_error_message(),
            "Пользователь с таким логином уже существует"
        );

        let bundle = auth
            .register_account(" Ольга ", " Olga77 ", "pass1234", "🚀")
            .await
            .unwrap();
        assert_eq!(bundle.token, "tok_reg_ok");
        assert_eq!(bundle.user.id, "usr_new");
        assert_eq!(
            secrets.get_secret(SECRET_KEY_AUTH_TOKEN).as_deref(),
            Some(b"tok_reg_ok".as_slice())
        );
    }

    #[tokio::test]
    async fn logout_times_out_promptly_when_server_stalls_and_still_wipes_local_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_stalled".to_string()));

        let store = LocalStore::open_in_memory().unwrap();
        store
            .set_meta(META_KEY_CURRENT_USER_JSON, r#"{"id":"usr_1"}"#)
            .unwrap();
        store
            .set_meta("desktop.appearance.v1", r#"{"amoledBlack":true}"#)
            .unwrap();

        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_stalled")
            .unwrap();

        let auth = AuthManager::new(http.clone(), store.clone(), secrets.clone());
        let started = std::time::Instant::now();
        auth.logout_with_timeout(Duration::from_millis(200))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "offline/stalled logout must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(http.bearer_token().is_none());
        assert_eq!(secrets.get_secret(SECRET_KEY_AUTH_TOKEN), None);
        assert!(
            store
                .get_meta(META_KEY_CURRENT_USER_JSON)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get_meta("desktop.appearance.v1").unwrap().as_deref(),
            Some(r#"{"amoledBlack":true}"#)
        );

        server.abort();
    }

    #[tokio::test]
    async fn restore_session_falls_back_to_offline_sqlite_when_initial_data_fails_after_verify() {
        let origin = spawn_auth_mock(|_method, path, _body| async move {
            match path.as_str() {
                "/api/auth/verify-session" => (
                    200,
                    r#"{"success":true,"user":{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"user"}}"#
                        .as_bytes()
                        .to_vec(),
                ),
                "/api/user/e2ee-key" => (200, br#"{"ok":true}"#.to_vec()),
                "/api/initial-data" => (
                    503,
                    br#"{"error":"temporary upstream failure"}"#.to_vec(),
                ),
                "/api/contacts" => (200, br#"{"contacts":[]}"#.to_vec()),
                _ => (404, br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        store.set_meta(META_KEY_SERVER_NAME, "AstraCache").unwrap();
        store
            .upsert_channels(&[NexusChannel {
                id: "general".into(),
                name: "общий".into(),
                kind: "text".into(),
                ..Default::default()
            }])
            .unwrap();

        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_verify_ok_init_fail")
            .unwrap();
        let auth = AuthManager::new(http, store, secrets.clone());

        let outcome = auth
            .restore_session()
            .await
            .expect("transient initial-data failure must fall back to SQLite offline workspace");
        match outcome {
            SessionRestoreOutcome::Restored(bundle) => {
                assert!(bundle.offline_cached);
                assert_eq!(bundle.user.id, "usr_1");
                assert_eq!(
                    bundle.initial_data.server_name.as_deref(),
                    Some("AstraCache")
                );
                assert!(
                    bundle
                        .initial_data
                        .channels
                        .iter()
                        .any(|c| c.id == "general")
                );
            }
            other => panic!("expected Restored offline_cached bundle, got {other:?}"),
        }
        assert_eq!(
            secrets.get_secret(SECRET_KEY_AUTH_TOKEN).as_deref(),
            Some(b"tok_verify_ok_init_fail".as_slice())
        );
    }

    #[tokio::test]
    async fn restore_session_startup_after_failed_probe_uses_fast_single_attempt_and_opens_offline_cache()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let verify_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = verify_hits.clone();
        let origin = spawn_auth_mock(move |_method, path, _body| {
            let hits = hits_c.clone();
            async move {
                if path == "/api/auth/verify-session" {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                (503, br#"{"error":"offline"}"#.to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        store
            .set_meta(
                META_KEY_CURRENT_USER_JSON,
                r#"{"id":"usr_1","username":"alice","displayName":"Alice","avatar":"🦊","role":"user"}"#,
            )
            .unwrap();
        store
            .upsert_channels(&[NexusChannel {
                id: "general".into(),
                name: "общий".into(),
                kind: "text".into(),
                ..Default::default()
            }])
            .unwrap();

        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_offline_fast")
            .unwrap();
        let auth = AuthManager::new(http, store, secrets);

        let started = std::time::Instant::now();
        let outcome = auth
            .restore_session_startup(true)
            .await
            .expect("offline fallback after failed mirror probe");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(verify_hits.load(Ordering::SeqCst), 1);
        match outcome {
            SessionRestoreOutcome::Restored(bundle) => {
                assert!(bundle.offline_cached);
                assert_eq!(bundle.user.id, "usr_1");
            }
            other => panic!("expected Restored offline bundle, got {other:?}"),
        }
    }
}
