#![allow(unsafe_code)]

use std::sync::Arc;

use parking_lot::Mutex;
use thiserror::Error;

use astra_core::config::is_trusted_static_backend_host;
use astra_core::crypto::{E2eeIdentity, compute_safety_fingerprint};
use astra_core::error::CoreError;
use astra_core::models::{
    E2eeEnvelope, NexusChannel, NexusMessage, OutboxItem, OutboxState, canonicalize_channel_id,
};
use astra_core::net::AstraHttpClient;
use astra_core::store::LocalStore;

uniffi::setup_scaffolding!();

#[derive(Debug, Error, uniffi::Error)]
pub enum FfiError {
    #[error("network error: {msg}")]
    Network { msg: String },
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
}

impl From<CoreError> for FfiError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::Unauthorized => Self::Unauthorized,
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
    pub state: String,
    pub retry_count: u32,
    pub created_at: i64,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiCoreEvent {
    TransportUpdated {
        origin: String,
        route_16k_capped: bool,
    },
    MessageUpserted {
        channel_id: String,
        message_id: String,
    },
    ViewOnceConsumed {
        channel_id: String,
        message_id: String,
    },
}

/// Implemented on Android (Android Keystore) and iOS/macOS (Keychain Services).
#[uniffi::export(callback_interface)]
pub trait PlatformSecretStore: Send + Sync {
    fn get_secret(&self, key: String) -> Option<Vec<u8>>;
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

#[uniffi::export]
pub fn generate_e2ee_keypair() -> Result<FfiE2eeKeypair, FfiError> {
    let id = E2eeIdentity::generate()?;
    Ok(FfiE2eeKeypair {
        public_key_b64: id.public_key_base64().to_string(),
        private_scalar_bytes: id.to_raw_private_bytes().to_vec(),
    })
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
pub fn canonicalize_astra_channel_id(raw: String) -> String {
    canonicalize_channel_id(&raw)
}

#[uniffi::export]
pub fn is_trusted_static_update_host(host: String) -> bool {
    is_trusted_static_backend_host(&host)
}

#[derive(uniffi::Object)]
pub struct AstraCoreHandle {
    http: AstraHttpClient,
    store: LocalStore,
    secrets: Box<dyn PlatformSecretStore>,
    clock: Box<dyn PlatformClock>,
    listener: Mutex<Option<Box<dyn CoreEventListener>>>,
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
        Ok(Arc::new(Self {
            http,
            store,
            secrets,
            clock,
            listener: Mutex::new(None),
        }))
    }

    pub fn set_event_listener(&self, listener: Option<Box<dyn CoreEventListener>>) {
        *self.listener.lock() = listener;
    }

    pub fn set_bearer_token(&self, token: Option<String>) {
        if let Some(ref t) = token {
            let _ = self
                .secrets
                .set_secret("astra_auth_token".to_string(), t.as_bytes().to_vec());
        } else {
            self.secrets.delete_secret("astra_auth_token".to_string());
        }
        self.http.set_bearer_token(token);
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

    pub async fn discover_best_mirror(&self) -> Result<FfiMirrorStatus, FfiError> {
        let res = self.http.discover_and_select_mirror(None).await?;
        let _ = self.store.set_meta("active_origin", &res.origin);
        let _ = self.store.set_meta(
            "route_16k_capped",
            if res.route_16k_capped { "1" } else { "0" },
        );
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

    pub fn encrypt_dm_envelope_json(
        &self,
        private_scalar: Vec<u8>,
        plaintext: String,
        peer_pub_b64: String,
        dm_channel_id: String,
        extra_device_pubs: Vec<String>,
    ) -> Result<String, FfiError> {
        let id = E2eeIdentity::from_raw_private_bytes(&private_scalar)?;
        let env = id.encrypt_dm_text(
            &plaintext,
            &peer_pub_b64,
            &dm_channel_id,
            &extra_device_pubs,
        )?;
        serde_json::to_string(&env).map_err(|e| FfiError::Serialization { msg: e.to_string() })
    }

    pub fn decrypt_dm_envelope_json(
        &self,
        private_scalar: Vec<u8>,
        envelope_json: String,
        dm_channel_id: String,
        is_own_message: bool,
        peer_pub_fallback: Option<String>,
    ) -> Result<String, FfiError> {
        let id = E2eeIdentity::from_raw_private_bytes(&private_scalar)?;
        let env: E2eeEnvelope = serde_json::from_str(&envelope_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        Ok(id.decrypt_envelope(
            &env,
            &dm_channel_id,
            is_own_message,
            peer_pub_fallback.as_deref(),
        )?)
    }

    pub fn upsert_channel_json(&self, channel_json: String) -> Result<(), FfiError> {
        let ch: NexusChannel = serde_json::from_str(&channel_json)
            .map_err(|e| FfiError::Serialization { msg: e.to_string() })?;
        self.store.upsert_channels(&[ch])?;
        Ok(())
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

    pub fn list_messages(
        &self,
        channel_id: String,
        limit: u32,
    ) -> Result<Vec<FfiMessageItem>, FfiError> {
        let msgs = self.store.list_messages(&channel_id, limit as usize)?;
        Ok(msgs.into_iter().map(message_to_ffi).collect())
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
    ) -> Result<(), FfiError> {
        let now = self.clock.now_unix_ms();
        let safe_text = if is_e2ee {
            "🔒 Зашифрованное сообщение".to_string()
        } else {
            text
        };
        self.store.enqueue_outbox(&OutboxItem {
            client_temp_id,
            channel_id,
            text: safe_text,
            payload_json,
            state: OutboxState::Queued,
            retry_count: 0,
            last_error: None,
            created_at: now,
            updated_at: now,
        })?;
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
                state: o.state.as_str().to_string(),
                retry_count: o.retry_count,
                created_at: o.created_at,
            })
            .collect())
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
        self.secrets.delete_secret("astra_auth_token".to_string());
        self.store.wipe_sensitive_session_data()?;
        Ok(())
    }
}

impl AstraCoreHandle {
    fn emit_event(&self, ev: FfiCoreEvent) {
        if let Some(ref listener) = *self.listener.lock() {
            listener.on_core_event(ev);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MemSecrets(Mutex<HashMap<String, Vec<u8>>>);
    impl PlatformSecretStore for MemSecrets {
        fn get_secret(&self, key: String) -> Option<Vec<u8>> {
            self.0.lock().get(&key).cloned()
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

    #[test]
    fn ffi_handle_e2ee_and_sqlite_roundtrip() {
        let handle = AstraCoreHandle::new(
            ":memory:".into(),
            "https://arlekin.com.ru:8443".into(),
            Box::new(MemSecrets(Mutex::new(HashMap::new()))),
            Box::new(FixedClock(1_730_000_000_000)),
        )
        .expect("handle");

        assert_eq!(handle.schema_version().unwrap(), 1);
        assert!(!handle.is_route_16k_capped());

        let alice = generate_e2ee_keypair().unwrap();
        let bob = generate_e2ee_keypair().unwrap();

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
                bob.private_scalar_bytes,
                env_json,
                "dm:usr_2_usr_1".into(),
                false,
                None,
            )
            .unwrap();
        assert_eq!(dec, "Привет из Kotlin/Swift UniFFI!");

        handle
            .queue_outbox_message(
                "tmp_ffi_1".into(),
                "dm:usr_1_usr_2".into(),
                "Secret plaintext".into(),
                "{}".into(),
                true,
            )
            .unwrap();
        let outbox = handle.list_outbox_fifo().unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].text, "🔒 Зашифрованное сообщение");
    }
}
