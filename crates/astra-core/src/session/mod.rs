use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};
use uuid::Uuid;

use crate::auth::{
    BootstrapBundle, META_KEY_ACTIVE_ORIGIN, META_KEY_CURRENT_USER_JSON, META_KEY_LAST_SYNC_MS,
    META_KEY_ROUTE_16K_CAPPED, SecretStore, e2ee_private_key_secret_name,
};
use crate::crypto::{
    AttachmentEncryptInput, E2EE_ATTACHMENT_FILENAME, E2EE_ATTACHMENT_MIME, E2eeIdentity,
    SafetyFingerprint, compute_safety_fingerprint, decrypt_attachment_bytes,
    decrypt_e2ee_key_backup, encrypt_attachment_bytes, encrypt_e2ee_key_backup,
    format_payload_with_meta, parse_p256_public_key,
};
use crate::error::{CoreError, CoreResult};
use crate::models::{
    ChannelCategory, CreateRoleRequest, CreateServerChannelRequest, CustomEmojiItem, DmCallBanner,
    E2eeAttachmentMetaItem, E2eeEnvelope, FriendActionResponse, FriendRequestItem, FriendsState,
    GifItem, InvitePreview, LivekitTokenResponse, NexusAttachment, NexusChannel, NexusMessage,
    NexusPoll, NexusServer, NexusUser, OutboxState, PinnedMessageRecord, ReplyToInfo,
    SendMessageRequest, ServerBanRecord, ServerInvite, ServerMember, ServerRole, StickerPack,
    SyncCallSignal, TicTacToeGame, UpdateRoleRequest, UpdateServerChannelRequest, UserCustomMeta,
    VIEW_ONCE_CONSUMED_TEXT, VoicePeerState, canonicalize_channel_id,
};
use crate::net::{AstraHttpClient, ChunkedUploadRequest, MirrorDiscoveryResult};
use crate::realtime::{
    ClientEvent, RealtimeClient, RealtimeNotification, RealtimeStatus, RealtimeTransportMode,
    ServerEvent,
};
use crate::reducer::{AppState, CoreAction, CoreEffect, reduce};
use crate::store::{LocalStore, PeerKeyPinStatus};
use crate::time::parse_utc_timestamp_value;

pub const REALTIME_INBOUND_STALL_TIMEOUT: Duration = Duration::from_secs(55);
pub const CALL_RINGING_MAX_TTL_MS: i64 = 48_000;

pub fn should_force_reconnect_on_stall(
    realtime_connected: bool,
    inbound_age: Option<Duration>,
    stall_timeout: Duration,
) -> bool {
    realtime_connected && inbound_age.is_some_and(|age| age >= stall_timeout)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMessageNotice {
    pub message_id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub is_dm: bool,
    pub sender_name: String,
    pub preview_text: Option<String>,
    pub is_e2ee: bool,
    pub is_view_once: bool,
    pub attachment_hint: Option<String>,
    pub hide_preview_from_account: bool,
}

#[derive(Debug, Clone)]
pub enum SessionUiEvent {
    StateChanged,
    SessionRevoked,
    AccountBanned(String),
    AccountDeleted(String),
    UserDeleted(String),
    IncomingMessageNotification(Box<IncomingMessageNotice>),
    MirrorSwitched(MirrorDiscoveryResult),
    IncomingCall(Box<DmCallBanner>),
    CallAccepted {
        channel_id: String,
        with_video: bool,
    },
    CallEnded {
        channel_id: String,
        reason: String,
    },
    VoiceKicked {
        channel_id: String,
    },
    StickersInvalidated,
    FeedbackUpdated(Box<crate::models::FeedbackTicket>),
    FeedbackDeleted(String),
    FeedbackRefreshRequested,
    Notice(String),
}

struct OutgoingAttachmentQueueSpec {
    canon: String,
    temp_id: String,
    display_text: String,
    is_e2ee: bool,
    view_once: bool,
    uploaded_att: NexusAttachment,
    attachments_list: Option<Vec<NexusAttachment>>,
    effective_plaintext: String,
    reply_to: Option<ReplyToInfo>,
}

#[derive(Debug, Clone)]
pub struct OpenedViewOncePayload {
    pub message_id: String,
    pub channel_id: String,
    pub text: String,
    pub media_bytes: Option<Vec<u8>>,
    pub mime_type: String,
    pub file_name: String,
    pub consumed: bool,
    pub author_preview: bool,
}

#[derive(Debug, Clone)]
struct PendingE2eePayload {
    plaintext: String,
    attachment: Option<NexusAttachment>,
}

#[derive(Debug, Clone)]
pub struct DecryptedAttachmentBytes {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct E2eeBackupImportSummary {
    pub public_key_b64: String,
    pub redecrypted_messages: usize,
    pub server_synced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmSafetyInfo {
    pub channel_id: String,
    pub peer_user_id: String,
    pub peer_display_name: String,
    pub peer_public_key: String,
    pub my_public_key: String,
    pub fingerprint: SafetyFingerprint,
    pub pin_status: PeerKeyPinStatus,
}

/// Live session orchestrator tying `RealtimeClient` (WS / `polling-only` anti-TSPU),
/// `AstraHttpClient`, `LocalStore` (SQLite WAL), `E2eeIdentity` (RAM decryption/encryption),
/// `AppState` reducer, delta sync (`/api/background/sync`), and background `outbox` delivery worker.
#[derive(Clone)]
pub struct AstraSessionEngine {
    http: AstraHttpClient,
    realtime: RealtimeClient,
    store: LocalStore,
    e2ee: Arc<RwLock<Arc<E2eeIdentity>>>,
    current_user: NexusUser,
    token: String,
    state: Arc<RwLock<AppState>>,
    ram_e2ee_outbox: Arc<Mutex<HashMap<String, PendingE2eePayload>>>,
    outbox_flush_lock: Arc<tokio::sync::Mutex<()>>,
    outbox_retry_not_before_ms: Arc<Mutex<HashMap<String, i64>>>,
    outbox_notify: Arc<Notify>,
    ui_tx: broadcast::Sender<SessionUiEvent>,
    running: Arc<AtomicBool>,
    active_voice_muted: Arc<AtomicBool>,
    stop_txs: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
    last_typing_sent_ms: Arc<Mutex<HashMap<String, i64>>>,
    rt_handle: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    delta_sync_in_flight: Arc<AtomicBool>,
    delta_sync_pending: Arc<AtomicBool>,
    notified_message_ids: Arc<Mutex<VecDeque<String>>>,
    processed_call_signal_keys: Arc<Mutex<VecDeque<String>>>,
}

impl AstraSessionEngine {
    pub fn from_bootstrap(
        http: AstraHttpClient,
        store: LocalStore,
        bundle: BootstrapBundle,
    ) -> Self {
        let realtime = RealtimeClient::new(http.clone(), RealtimeTransportMode::Auto);
        let (ui_tx, _) = broadcast::channel(256);

        let mut app_state = AppState {
            active_origin: http.active_origin(),
            route_16k_capped: http.is_route_16k_capped(),
            transport_label: if http.is_route_16k_capped() {
                "16 KB Anti-TSPU (Slice + Polling)".to_string()
            } else {
                "Direct Alt-TLS".to_string()
            },
            ..Default::default()
        };

        // Pre-load persisted read receipts + account-scoped cursors BEFORE Bootstrap so stale or
        // empty server receipts never wipe known local progress on restart or full re-login.
        if let Ok(all_receipts) = store.list_all_read_receipts() {
            for (ch_id, by_user) in all_receipts {
                let entry = app_state.read_receipts.entry(ch_id).or_default();
                for (uid, ts) in by_user {
                    entry
                        .entry(uid)
                        .and_modify(|cur| *cur = (*cur).max(ts))
                        .or_insert(ts);
                }
            }
        }
        if let Ok(account_cursors) = store.list_account_read_cursors(&bundle.user.id) {
            for (ch_id, cursor) in account_cursors {
                app_state
                    .read_receipts
                    .entry(ch_id.clone())
                    .or_default()
                    .entry(bundle.user.id.clone())
                    .and_modify(|cur| *cur = (*cur).max(cursor.last_read_at))
                    .or_insert(cursor.last_read_at);
                if let Some(msg_id) = cursor.last_read_message_id {
                    app_state.last_read_message_ids.insert(ch_id, msg_id);
                }
            }
        }

        let mut init_data = bundle.initial_data;
        if init_data.user.is_none() {
            init_data.user = Some(bundle.user.clone());
        }
        if init_data.servers.is_empty()
            && let Ok(cached_srvs) = store.list_servers()
            && !cached_srvs.is_empty()
        {
            init_data.servers = cached_srvs;
        }
        let _ = reduce(&mut app_state, CoreAction::Bootstrap(Box::new(init_data)));
        let _ = reduce(&mut app_state, CoreAction::ApplyContacts(bundle.contacts));

        // Hydrate cached SQLite messages WITHOUT incrementing unread counters or rewriting rows
        if let Ok(stored_channels) = store.list_channels() {
            for row in stored_channels {
                let cached_msgs = store.list_messages(&row.channel.id, 60).unwrap_or_default();
                if row.last_activity_ms > 0
                    && (bundle.offline_cached || !row.channel.is_dm() || !cached_msgs.is_empty())
                {
                    app_state
                        .last_activity_by_channel
                        .entry(row.channel.id.clone())
                        .and_modify(|cur| *cur = (*cur).max(row.last_activity_ms))
                        .or_insert(row.last_activity_ms);
                }
                if !cached_msgs.is_empty() {
                    let decrypted: Vec<NexusMessage> = cached_msgs
                        .into_iter()
                        .map(|m| decrypt_with_state_keys(&bundle.e2ee_identity, &app_state, &m))
                        .collect();
                    let _ = reduce(
                        &mut app_state,
                        CoreAction::HydrateCachedMessages {
                            channel_id: row.channel.id.clone(),
                            messages: decrypted,
                        },
                    );
                }
            }
        }
        // Also decrypt any messages loaded directly from initial-data in RAM
        let all_channels: Vec<String> = app_state.messages_by_channel.keys().cloned().collect();
        for ch_id in all_channels {
            let peer_pub = app_state
                .dm_peer_for_channel(&ch_id)
                .and_then(|u| u.e2ee_public_key.clone());
            if let Some(list) = app_state.messages_by_channel.get_mut(&ch_id) {
                for m in list.iter_mut() {
                    if m.is_e2ee()
                        && !m.is_view_once()
                        && m.decrypted_text.is_none()
                        && let Ok(dec) = bundle.e2ee_identity.decrypt_message_if_needed(
                            m,
                            &bundle.user.id,
                            peer_pub.as_deref(),
                        )
                    {
                        *m = dec;
                    }
                }
            }
        }
        if let Ok(outbox_items) = store.list_outbox_fifo() {
            app_state.outbox = outbox_items;
        }
        if let Ok(Some(last_sync)) = store.get_meta(META_KEY_LAST_SYNC_MS)
            && let Ok(ts) = last_sync.parse::<i64>()
        {
            app_state.last_sync_ms = app_state.last_sync_ms.max(ts);
        }

        // Reconcile initial unread counts strictly against persisted + server read cursors,
        // establishing a local baseline for legacy channels with no cursor yet.
        let finalize_effects = reduce(&mut app_state, CoreAction::FinalizeBootstrapReadState);
        for eff in finalize_effects {
            if let CoreEffect::PersistReadReceipt {
                channel_id,
                user_id,
                timestamp_ms,
            } = eff
            {
                let _ = store.upsert_read_receipt(&channel_id, &user_id, timestamp_ms);
                if user_id == bundle.user.id {
                    let msg_id = app_state
                        .last_read_message_ids
                        .get(&channel_id)
                        .map(String::as_str);
                    let _ = store.upsert_account_read_cursor(
                        &bundle.user.id,
                        &channel_id,
                        timestamp_ms,
                        msg_id,
                    );
                }
            }
        }
        for ch in &app_state.channels {
            let last_act = app_state
                .last_activity_by_channel
                .get(&ch.id)
                .copied()
                .unwrap_or(0);
            let unread = app_state.unread_counts.get(&ch.id).copied().unwrap_or(0);
            let mentions = app_state
                .unread_mentions
                .get(&ch.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let _ = store.update_channel_activity(&ch.id, last_act, Some(unread), Some(mentions));
        }

        Self {
            http,
            realtime,
            store,
            e2ee: Arc::new(RwLock::new(bundle.e2ee_identity)),
            current_user: bundle.user,
            token: bundle.token,
            state: Arc::new(RwLock::new(app_state)),
            ram_e2ee_outbox: Arc::new(Mutex::new(HashMap::new())),
            outbox_flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            outbox_retry_not_before_ms: Arc::new(Mutex::new(HashMap::new())),
            outbox_notify: Arc::new(Notify::new()),
            ui_tx,
            running: Arc::new(AtomicBool::new(false)),
            active_voice_muted: Arc::new(AtomicBool::new(false)),
            stop_txs: Arc::new(Mutex::new(Vec::new())),
            last_typing_sent_ms: Arc::new(Mutex::new(HashMap::new())),
            rt_handle: Arc::new(Mutex::new(None)),
            delta_sync_in_flight: Arc::new(AtomicBool::new(false)),
            delta_sync_pending: Arc::new(AtomicBool::new(false)),
            notified_message_ids: Arc::new(Mutex::new(VecDeque::with_capacity(256))),
            processed_call_signal_keys: Arc::new(Mutex::new(VecDeque::with_capacity(128))),
        }
    }

    pub fn subscribe_ui(&self) -> broadcast::Receiver<SessionUiEvent> {
        self.ui_tx.subscribe()
    }

    pub fn snapshot_state(&self) -> AppState {
        self.state.read().clone()
    }

    pub fn http(&self) -> &AstraHttpClient {
        &self.http
    }

    pub fn store(&self) -> &LocalStore {
        &self.store
    }

    #[cfg(test)]
    pub(crate) fn realtime_client(&self) -> &RealtimeClient {
        &self.realtime
    }

    fn resolve_rt_handle(&self) -> Option<tokio::runtime::Handle> {
        self.rt_handle
            .lock()
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
    }

    pub fn spawn_background_delta_sync(&self) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        self.delta_sync_pending.store(true, Ordering::Release);
        if self
            .delta_sync_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(handle) = self.resolve_rt_handle() else {
            self.delta_sync_pending.store(false, Ordering::Release);
            self.delta_sync_in_flight.store(false, Ordering::Release);
            return;
        };
        let eng = self.clone();
        handle.spawn(async move {
            loop {
                eng.delta_sync_pending.store(false, Ordering::Release);
                if !eng.running.load(Ordering::Acquire) {
                    break;
                }
                let _ = eng.sync_delta_now().await;
                if !eng.delta_sync_pending.load(Ordering::Acquire) {
                    break;
                }
            }
            eng.delta_sync_in_flight.store(false, Ordering::Release);
            if eng.delta_sync_pending.load(Ordering::Acquire) && eng.running.load(Ordering::Acquire)
            {
                eng.spawn_background_delta_sync();
            }
            eng.outbox_notify.notify_one();
        });
    }

    fn current_e2ee(&self) -> Arc<E2eeIdentity> {
        self.e2ee.read().clone()
    }

    pub fn e2ee_public_key_b64(&self) -> String {
        self.current_e2ee().public_key_base64().to_string()
    }

    /// Encrypts the active P-256 E2EE identity into a passphrase-protected backup JSON blob
    /// (`PBKDF2-HMAC-SHA256` + `AES-256-GCM`), never writing private key bytes in plaintext.
    pub fn export_e2ee_key_backup(&self, passphrase: &str) -> CoreResult<Vec<u8>> {
        let e2ee = self.current_e2ee();
        let username = {
            let st = self.state.read();
            st.current_user
                .as_ref()
                .map(|u| u.username.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| self.current_user.username.clone())
        };
        encrypt_e2ee_key_backup(
            &e2ee,
            &self.current_user.id,
            &username,
            passphrase,
            unix_now_ms(),
        )
    }

    /// Decrypts and verifies a passphrase-protected E2EE key backup, persists the recovered key
    /// to OS `SecretStore` (if supplied), swaps the active RAM identity, re-decrypts cached E2EE
    /// messages in memory, and best-effort uploads the restored public key to the server.
    pub async fn import_e2ee_key_backup(
        &self,
        backup_bytes: &[u8],
        passphrase: &str,
        secrets: Option<Arc<dyn SecretStore>>,
    ) -> CoreResult<E2eeBackupImportSummary> {
        let bytes_owned = backup_bytes.to_vec();
        let pass_owned = passphrase.to_string();
        let decrypted =
            tokio::task::spawn_blocking(move || decrypt_e2ee_key_backup(&bytes_owned, &pass_owned))
                .await
                .map_err(|e| {
                    CoreError::Crypto(format!("E2EE backup decrypt task failed: {e}"))
                })??;

        let backup_uid = decrypted.user_id.trim();
        if !backup_uid.is_empty() && backup_uid != self.current_user.id {
            let cur_username = {
                let st = self.state.read();
                st.current_user
                    .as_ref()
                    .map(|u| u.username.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| self.current_user.username.clone())
            };
            let backup_uname = if decrypted.username.trim().is_empty() {
                backup_uid
            } else {
                decrypted.username.trim()
            };
            return Err(CoreError::InvalidArgument(format!(
                "Бэкап принадлежит другому аккаунту (@{backup_uname}), текущий аккаунт: @{cur_username}"
            )));
        }

        if let Some(secret_store) = secrets {
            let secret_key = e2ee_private_key_secret_name(&self.current_user.id);
            let mut raw = decrypted.identity.to_raw_private_bytes();
            let save_res = secret_store.set_secret(&secret_key, &raw);
            raw.fill(0);
            save_res?;
        }

        let new_e2ee = Arc::new(decrypted.identity);
        let new_pub = new_e2ee.public_key_base64().to_string();
        *self.e2ee.write() = new_e2ee.clone();

        let redecrypted_messages = {
            let me_id = self.current_user.id.clone();
            let mut st = self.state.write();
            if let Some(ref mut cur) = st.current_user {
                cur.e2ee_public_key = Some(new_pub.clone());
                if !cur.e2ee_public_keys.iter().any(|k| k == &new_pub) {
                    cur.e2ee_public_keys.push(new_pub.clone());
                }
            }
            if let Some(me_entry) = st.users.get_mut(&me_id) {
                me_entry.e2ee_public_key = Some(new_pub.clone());
                if !me_entry.e2ee_public_keys.iter().any(|k| k == &new_pub) {
                    me_entry.e2ee_public_keys.push(new_pub.clone());
                }
            }

            let mut peer_pubs_by_channel: HashMap<String, Option<String>> = HashMap::new();
            for ch_id in st.messages_by_channel.keys() {
                let peer_pub = st
                    .dm_peer_for_channel(ch_id)
                    .and_then(|u| u.e2ee_public_key.as_deref())
                    .map(str::to_string);
                peer_pubs_by_channel.insert(ch_id.clone(), peer_pub);
            }

            let mut count = 0usize;
            for (ch_id, list) in &mut st.messages_by_channel {
                let peer_pub = peer_pubs_by_channel.get(ch_id).and_then(|p| p.as_deref());
                for msg in list.iter_mut() {
                    if !msg.is_e2ee() || msg.is_view_once() {
                        continue;
                    }
                    msg.decrypted_text = None;
                    msg.e2ee_att_meta = None;
                    if let Ok(dec) = new_e2ee.decrypt_message_if_needed(msg, &me_id, peer_pub) {
                        if dec.decrypted_text.is_some() {
                            count += 1;
                        }
                        *msg = dec;
                    }
                }
            }
            count
        };

        let server_synced = match self.http.upload_e2ee_public_key(&new_pub).await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, "Restored E2EE key locally; deferred server public key sync");
                false
            }
        };

        self.notify_ui();
        Ok(E2eeBackupImportSummary {
            public_key_b64: new_pub,
            redecrypted_messages,
            server_synced,
        })
    }

    /// Starts the live Realtime connection, heartbeat/delta-sync watchdog, and Outbox worker
    /// on the current Tokio runtime.
    ///
    /// Prefer [`Self::start_on`] when calling from a non-Tokio thread (such as a GUI/UI thread).
    pub fn start(&self) {
        self.start_on(&tokio::runtime::Handle::current());
    }

    /// Starts the live Realtime connection, heartbeat/delta-sync watchdog, and Outbox worker
    /// on the provided Tokio runtime `handle` (safe from non-Tokio UI threads).
    pub fn start_on(&self, handle: &tokio::runtime::Handle) {
        *self.rt_handle.lock() = Some(handle.clone());
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        // Subscribe BEFORE spawning the realtime connection loop so early Connected events are never missed.
        let rt_rx = self.realtime.subscribe();
        let origin_rx = self.http.subscribe_origin_changes();
        self.realtime.start_on(handle);

        let (rt_stop_tx, rt_stop_rx) = oneshot::channel();
        let (hb_stop_tx, hb_stop_rx) = oneshot::channel();
        let (ob_stop_tx, ob_stop_rx) = oneshot::channel();
        let (or_stop_tx, or_stop_rx) = oneshot::channel();
        {
            let mut guard = self.stop_txs.lock();
            guard.push(rt_stop_tx);
            guard.push(hb_stop_tx);
            guard.push(ob_stop_tx);
            guard.push(or_stop_tx);
        }

        let me_rt = self.clone();
        handle.spawn(async move { me_rt.run_realtime_consumer(rt_rx, rt_stop_rx).await });

        let me_hb = self.clone();
        handle.spawn(async move { me_hb.run_heartbeat_and_sync_loop(hb_stop_rx).await });

        let me_ob = self.clone();
        handle.spawn(async move { me_ob.run_outbox_worker(ob_stop_rx).await });

        let me_or = self.clone();
        handle.spawn(async move { me_or.run_origin_switch_watcher(origin_rx, or_stop_rx).await });

        self.outbox_notify.notify_one();
    }

    pub fn stop(&self) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        self.realtime.stop();
        let txs: Vec<oneshot::Sender<()>> = std::mem::take(&mut *self.stop_txs.lock());
        for tx in txs {
            let _ = tx.send(());
        }
        self.ram_e2ee_outbox.lock().clear();
        self.reset_local_call_state(None);
    }

    /// Updates transport state + SQLite metadata and immediately restarts `RealtimeClient` onto `res.origin`.
    pub fn apply_mirror_switch(&self, res: &MirrorDiscoveryResult, emit_ui_event: bool) {
        self.http.apply_discovered_mirror(res);
        let label = if res.route_16k_capped {
            "16 KB Anti-TSPU (Slice + Polling)".to_string()
        } else {
            "Direct Alt-TLS".to_string()
        };
        {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::UpdateTransportStatus {
                    origin: res.origin.clone(),
                    route_16k_capped: res.route_16k_capped,
                    label,
                },
            );
        }
        let _ = self
            .store
            .set_meta(META_KEY_ACTIVE_ORIGIN, res.origin.trim_end_matches('/'));
        let _ = self.store.set_meta(
            META_KEY_ROUTE_16K_CAPPED,
            if res.route_16k_capped { "1" } else { "0" },
        );

        if self.running.load(Ordering::Acquire)
            && let Some(handle) = self
                .rt_handle
                .lock()
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            self.realtime.start_on(&handle);
            let eng = self.clone();
            handle.spawn(async move {
                let _ = eng.sync_delta_now().await;
                eng.outbox_notify.notify_one();
            });
        }
        if emit_ui_event {
            let _ = self.ui_tx.send(SessionUiEvent::MirrorSwitched(res.clone()));
        }
        self.notify_ui();
    }

    /// Flushes DNS/connection pools after OS network/VPN changes, updates transport status,
    /// and immediately restarts `RealtimeClient` if the session is running.
    pub fn on_network_changed(&self, vpn_active: bool) -> CoreResult<()> {
        self.http.on_network_changed(vpn_active)?;
        let origin = self.http.active_origin();
        let capped = self.http.is_route_16k_capped();
        let label = if capped {
            "16 KB Anti-TSPU (Slice + Polling)".to_string()
        } else {
            "Direct Alt-TLS".to_string()
        };
        {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::UpdateTransportStatus {
                    origin,
                    route_16k_capped: capped,
                    label,
                },
            );
        }
        let _ = self
            .store
            .set_meta(META_KEY_ROUTE_16K_CAPPED, if capped { "1" } else { "0" });

        if self.running.load(Ordering::Acquire)
            && let Some(handle) = self
                .rt_handle
                .lock()
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            self.realtime.start_on(&handle);
        }
        self.notify_ui();
        Ok(())
    }

    async fn run_origin_switch_watcher(
        self,
        mut rx: broadcast::Receiver<MirrorDiscoveryResult>,
        mut stop_rx: oneshot::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                msg = rx.recv() => {
                    match msg {
                        Ok(res) => {
                            self.apply_mirror_switch(&res, true);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    /// Selects a server on the rail and activates its first text channel if current active channel belongs elsewhere.
    pub async fn select_server(&self, server_id: &str) {
        let clean = server_id.trim().to_string();
        if clean.is_empty() {
            return;
        }
        let now = unix_now_ms();
        let (effects, next_active_ch) = {
            let mut st = self.state.write();
            let effs = reduce(
                &mut st,
                CoreAction::SetActiveServer {
                    server_id: clean,
                    now_ms: now,
                },
            );
            (effs, st.active_channel_id.clone())
        };
        self.apply_effects(effects).await;
        self.notify_ui();

        if let Some(canon) = next_active_ch {
            let _ = self
                .realtime
                .emit(ClientEvent::ClientPresenceState(json!({
                    "visible": true,
                    "channelId": canon,
                    "activeChannelId": canon,
                })))
                .await;
            if let Ok(page) = self.http.fetch_channel_messages(&canon, 50, None).await {
                let e2ee = self.current_e2ee();
                let decrypted: Vec<NexusMessage> = {
                    let st = self.state.read();
                    page.messages
                        .iter()
                        .map(|m| decrypt_with_state_keys(&e2ee, &st, m))
                        .collect()
                };
                let effs = {
                    let mut st = self.state.write();
                    reduce(
                        &mut st,
                        CoreAction::PrependOlderMessages {
                            channel_id: canon,
                            messages: decrypted,
                            has_more: page.has_more,
                        },
                    )
                };
                self.apply_effects(effs).await;
                self.notify_ui();
            }
        }
    }

    // --- Multi-Server Management Methods ---

    pub async fn refresh_servers(&self) -> CoreResult<Vec<NexusServer>> {
        let servers = self.http.fetch_servers().await?;
        let _ = self.store.replace_servers(&servers);
        {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::ReplaceServers(servers.clone()));
        }
        self.notify_ui();
        Ok(servers)
    }

    pub async fn refresh_single_server(&self, server_id: &str) -> CoreResult<NexusServer> {
        let srv = self.http.fetch_server(server_id).await?;
        self.apply_upserted_server(srv.clone(), false).await;
        Ok(srv)
    }

    async fn apply_upserted_server(&self, srv: NexusServer, select_it: bool) {
        let _ = self.store.upsert_server(&srv);
        if !srv.channels.is_empty() {
            let _ = self.store.upsert_channels(&srv.channels);
        }
        let srv_id = srv.id.clone();
        let effs = {
            let mut st = self.state.write();
            let mut e = reduce(&mut st, CoreAction::UpsertServer(Box::new(srv)));
            if select_it {
                e.extend(reduce(
                    &mut st,
                    CoreAction::SetActiveServer {
                        server_id: srv_id,
                        now_ms: unix_now_ms(),
                    },
                ));
            }
            e
        };
        self.apply_effects(effs).await;
        self.notify_ui();
    }

    pub async fn create_server(
        &self,
        name: &str,
        icon_url: Option<&str>,
    ) -> CoreResult<NexusServer> {
        let srv = self.http.create_server(name, icon_url).await?;
        self.apply_upserted_server(srv.clone(), true).await;
        Ok(srv)
    }

    pub async fn update_server(
        &self,
        server_id: &str,
        name: Option<&str>,
        icon_url: Option<&str>,
    ) -> CoreResult<NexusServer> {
        let srv = self.http.update_server(server_id, name, icon_url).await?;
        self.apply_upserted_server(srv.clone(), false).await;
        Ok(srv)
    }

    pub async fn delete_server(&self, server_id: &str) -> CoreResult<()> {
        self.http.delete_server(server_id).await?;
        let _ = self.store.delete_server(server_id);
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::RemoveServer {
                    server_id: server_id.trim().to_string(),
                    channel_ids: Vec::new(),
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();
        Ok(())
    }

    pub async fn leave_server(&self, server_id: &str) -> CoreResult<()> {
        self.http.leave_server(server_id).await?;
        let _ = self.store.delete_server(server_id);
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::RemoveServer {
                    server_id: server_id.trim().to_string(),
                    channel_ids: Vec::new(),
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();
        Ok(())
    }

    pub async fn create_server_invite(
        &self,
        server_id: &str,
        max_uses: u32,
        expires_in_seconds: Option<u64>,
    ) -> CoreResult<ServerInvite> {
        let inv = self
            .http
            .create_server_invite(server_id, max_uses, expires_in_seconds)
            .await?;
        if let Ok(mut cached) = self.store.list_server_invites(server_id) {
            cached.retain(|x| x.code != inv.code);
            cached.insert(0, inv.clone());
            let _ = self.store.replace_server_invites(server_id, &cached);
        }
        Ok(inv)
    }

    pub async fn fetch_server_invites(&self, server_id: &str) -> CoreResult<Vec<ServerInvite>> {
        match self.http.fetch_server_invites(server_id).await {
            Ok(list) => {
                let _ = self.store.replace_server_invites(server_id, &list);
                Ok(list)
            }
            Err(err) => {
                if let Ok(cached) = self.store.list_server_invites(server_id)
                    && !cached.is_empty()
                {
                    return Ok(cached);
                }
                Err(err)
            }
        }
    }

    pub async fn revoke_server_invite(&self, server_id: &str, code: &str) -> CoreResult<()> {
        self.http.revoke_server_invite(server_id, code).await?;
        if let Ok(mut cached) = self.store.list_server_invites(server_id) {
            cached.retain(|x| !x.code.eq_ignore_ascii_case(code.trim()));
            let _ = self.store.replace_server_invites(server_id, &cached);
        }
        Ok(())
    }

    pub async fn preview_invite(&self, raw_code: &str) -> CoreResult<InvitePreview> {
        self.http.preview_invite(raw_code).await
    }

    pub async fn join_invite(&self, raw_code: &str) -> CoreResult<NexusServer> {
        let srv = self.http.join_invite(raw_code).await?;
        self.apply_upserted_server(srv.clone(), true).await;
        Ok(srv)
    }

    pub async fn create_server_category(
        &self,
        server_id: &str,
        name: &str,
        collapsed_default: bool,
    ) -> CoreResult<ChannelCategory> {
        let cat = self
            .http
            .create_server_category(server_id, name, collapsed_default)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(cat)
    }

    pub async fn update_server_category(
        &self,
        server_id: &str,
        category_id: &str,
        name: Option<&str>,
        position: Option<i32>,
        collapsed_default: Option<bool>,
    ) -> CoreResult<ChannelCategory> {
        let cat = self
            .http
            .update_server_category(server_id, category_id, name, position, collapsed_default)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(cat)
    }

    pub async fn delete_server_category(
        &self,
        server_id: &str,
        category_id: &str,
    ) -> CoreResult<()> {
        self.http
            .delete_server_category(server_id, category_id)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(())
    }

    pub async fn create_server_channel(
        &self,
        server_id: &str,
        req: &CreateServerChannelRequest,
    ) -> CoreResult<NexusChannel> {
        let ch = self.http.create_server_channel(server_id, req).await?;
        let _ = self.store.upsert_channels(std::slice::from_ref(&ch));
        {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::ApplyChannelCreated(ch.clone()));
        }
        let _ = self.refresh_single_server(server_id).await;
        Ok(ch)
    }

    pub async fn update_server_channel(
        &self,
        server_id: &str,
        channel_id: &str,
        req: &UpdateServerChannelRequest,
    ) -> CoreResult<NexusChannel> {
        let ch = self
            .http
            .update_server_channel(server_id, channel_id, req)
            .await?;
        let _ = self.store.upsert_channels(std::slice::from_ref(&ch));
        {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::ApplyChannelUpdated(ch.clone()));
        }
        let _ = self.refresh_single_server(server_id).await;
        Ok(ch)
    }

    pub async fn delete_server_channel(&self, server_id: &str, channel_id: &str) -> CoreResult<()> {
        self.http
            .delete_server_channel(server_id, channel_id)
            .await?;
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::ApplyChannelDeleted {
                    channel_id: channel_id.to_string(),
                },
            )
        };
        self.apply_effects(effs).await;
        let _ = self.refresh_single_server(server_id).await;
        Ok(())
    }

    pub async fn create_server_role(
        &self,
        server_id: &str,
        req: &CreateRoleRequest,
    ) -> CoreResult<ServerRole> {
        let role = self.http.create_server_role(server_id, req).await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(role)
    }

    pub async fn update_server_role(
        &self,
        server_id: &str,
        role_id: &str,
        req: &UpdateRoleRequest,
    ) -> CoreResult<ServerRole> {
        let role = self
            .http
            .update_server_role(server_id, role_id, req)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(role)
    }

    pub async fn delete_server_role(&self, server_id: &str, role_id: &str) -> CoreResult<()> {
        self.http.delete_server_role(server_id, role_id).await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(())
    }

    pub async fn fetch_server_members_and_bans(
        &self,
        server_id: &str,
    ) -> CoreResult<(Vec<ServerMember>, Vec<ServerBanRecord>)> {
        self.http.fetch_server_members(server_id).await
    }

    pub async fn set_server_member_roles(
        &self,
        server_id: &str,
        user_id: &str,
        role_ids: &[String],
    ) -> CoreResult<Vec<String>> {
        let next = self
            .http
            .set_server_member_roles(server_id, user_id, role_ids)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(next)
    }

    pub async fn kick_server_member(&self, server_id: &str, user_id: &str) -> CoreResult<()> {
        self.http.kick_server_member(server_id, user_id).await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(())
    }

    pub async fn ban_server_member(
        &self,
        server_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> CoreResult<()> {
        self.http
            .ban_server_member(server_id, user_id, reason)
            .await?;
        let _ = self.refresh_single_server(server_id).await;
        Ok(())
    }

    pub async fn fetch_server_bans(&self, server_id: &str) -> CoreResult<Vec<ServerBanRecord>> {
        self.http.fetch_server_bans(server_id).await
    }

    pub async fn unban_server_member(&self, server_id: &str, user_id: &str) -> CoreResult<()> {
        self.http.unban_server_member(server_id, user_id).await
    }

    /// Selects a channel, resets unreads, sends read receipt + presence, and refreshes latest page from server.
    pub async fn select_channel(&self, channel_id: &str) {
        let canon = canonicalize_channel_id(channel_id);
        let now = unix_now_ms();
        let effects = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::SetActiveChannel {
                    channel_id: canon.clone(),
                    now_ms: now,
                },
            )
        };
        self.apply_effects(effects).await;
        let _ = self
            .realtime
            .emit(ClientEvent::ClientPresenceState(json!({
                "visible": true,
                "channelId": canon,
                "activeChannelId": canon,
            })))
            .await;
        self.notify_ui();

        // Fetch fresh page from server (non-fatal if offline)
        if let Ok(page) = self.http.fetch_channel_messages(&canon, 50, None).await {
            let e2ee = self.current_e2ee();
            let decrypted: Vec<NexusMessage> = {
                let st = self.state.read();
                page.messages
                    .iter()
                    .map(|m| decrypt_with_state_keys(&e2ee, &st, m))
                    .collect()
            };
            let effs = {
                let mut st = self.state.write();
                reduce(
                    &mut st,
                    CoreAction::PrependOlderMessages {
                        channel_id: canon,
                        messages: decrypted,
                        has_more: page.has_more,
                    },
                )
            };
            self.apply_effects(effs).await;
            self.notify_ui();
        }
    }

    /// Loads an older page of history (`GET /api/messages/:channelId?before=<oldestTs>&limit=50`).
    pub async fn load_older_messages(&self, channel_id: &str) -> CoreResult<usize> {
        let canon = canonicalize_channel_id(channel_id);
        let (oldest_ts, already_loading, has_more) = {
            let st = self.state.read();
            (
                st.oldest_timestamp_for_channel(&canon),
                st.loading_older_by_channel.contains(&canon),
                st.has_more_messages(&canon),
            )
        };
        if already_loading || !has_more {
            return Ok(0);
        }

        {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::SetLoadingOlder {
                    channel_id: canon.clone(),
                    loading: true,
                },
            );
        }
        self.notify_ui();

        match self
            .http
            .fetch_channel_messages(&canon, 50, oldest_ts)
            .await
        {
            Ok(page) => {
                let count = page.messages.len();
                let e2ee = self.current_e2ee();
                let decrypted: Vec<NexusMessage> = {
                    let st = self.state.read();
                    page.messages
                        .iter()
                        .map(|m| decrypt_with_state_keys(&e2ee, &st, m))
                        .collect()
                };
                let effs = {
                    let mut st = self.state.write();
                    reduce(
                        &mut st,
                        CoreAction::PrependOlderMessages {
                            channel_id: canon,
                            messages: decrypted,
                            has_more: page.has_more,
                        },
                    )
                };
                self.apply_effects(effs).await;
                self.notify_ui();
                Ok(count)
            }
            Err(err) => {
                {
                    let mut st = self.state.write();
                    reduce(
                        &mut st,
                        CoreAction::SetLoadingOlder {
                            channel_id: canon,
                            loading: false,
                        },
                    );
                }
                self.notify_ui();
                Err(err)
            }
        }
    }

    /// Queues an outgoing text message into optimistic UI state + SQLite `outbox` (with E2EE plaintext
    /// stored strictly in RAM!) and wakes the background outbox worker immediately.
    pub async fn send_text_message(&self, channel_id: &str, text: String) -> CoreResult<String> {
        self.send_text_message_with_reply(channel_id, text, None)
            .await
    }

    pub async fn send_text_message_with_reply(
        &self,
        channel_id: &str,
        text: String,
        reply_to: Option<ReplyToInfo>,
    ) -> CoreResult<String> {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidArgument("empty message".into()));
        }
        let canon = canonicalize_channel_id(channel_id);
        let temp_id = format!("tmp_{}", Uuid::new_v4().simple());
        let now = unix_now_ms();
        let is_e2ee = self.should_encrypt_channel(&canon);

        if is_e2ee {
            self.ram_e2ee_outbox.lock().insert(
                temp_id.clone(),
                PendingE2eePayload {
                    plaintext: trimmed.clone(),
                    attachment: None,
                },
            );
        }

        let safe_reply = if is_e2ee {
            scrub_reply_for_e2ee(reply_to)
        } else {
            reply_to
        };
        let wire_preview = if is_e2ee {
            "🔒 Зашифрованное сообщение".to_string()
        } else {
            trimmed.clone()
        };
        let payload_json = serde_json::to_string(&SendMessageRequest {
            channel_id: canon.clone(),
            text: wire_preview,
            client_temp_id: Some(temp_id.clone()),
            reply_to: safe_reply.clone(),
            internal_requires_e2ee: if is_e2ee { Some(true) } else { None },
            ..Default::default()
        })?;

        let effects = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::QueueOutgoingMessage {
                    client_temp_id: temp_id.clone(),
                    channel_id: canon,
                    text: trimmed,
                    payload_json,
                    timestamp_ms: now,
                    is_e2ee,
                    reply_to: safe_reply,
                },
            )
        };
        self.apply_effects(effects).await;
        self.notify_ui();
        self.outbox_notify.notify_one();
        Ok(temp_id)
    }

    /// Uploads a binary attachment through the chunked Anti-TSPU uploader (`/api/chat/upload/*`,
    /// 9.2 KB step-down) — encrypting the file + metadata via E2EE in DM channels — and queues
    /// the resulting message through `outbox` / `POST /api/messages/send`.
    pub async fn send_attachment_message(
        &self,
        channel_id: &str,
        caption: String,
        file_name: String,
        mime_type: String,
        data: Vec<u8>,
    ) -> CoreResult<String> {
        self.send_attachment_message_with_reply(
            channel_id, caption, file_name, mime_type, data, None,
        )
        .await
    }

    pub async fn send_attachment_message_with_reply(
        &self,
        channel_id: &str,
        caption: String,
        file_name: String,
        mime_type: String,
        data: Vec<u8>,
        reply_to: Option<ReplyToInfo>,
    ) -> CoreResult<String> {
        self.send_attachment_message_with_options(
            channel_id, caption, file_name, mime_type, data, reply_to, false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_attachment_message_with_options(
        &self,
        channel_id: &str,
        caption: String,
        file_name: String,
        mime_type: String,
        data: Vec<u8>,
        reply_to: Option<ReplyToInfo>,
        view_once: bool,
    ) -> CoreResult<String> {
        let canon = canonicalize_channel_id(channel_id);
        let temp_id = format!("tmp_{}", Uuid::new_v4().simple());
        let is_e2ee = self.should_encrypt_channel(&canon);

        let (uploaded_att, effective_plaintext) = if is_e2ee {
            let enc = encrypt_attachment_bytes(
                &data,
                AttachmentEncryptInput {
                    mime: Some(mime_type.clone()),
                    name: Some(file_name.clone()),
                    width: None,
                    height: None,
                    blur: None,
                    spoiler: false,
                },
            )?;
            let mut att = self
                .http
                .upload_attachment(ChunkedUploadRequest {
                    file_name: E2EE_ATTACHMENT_FILENAME,
                    mime_type: E2EE_ATTACHMENT_MIME,
                    data: &enc.ciphertext,
                    view_once,
                })
                .await?;
            att.encrypted = Some(true);
            att.size = Some(data.len() as u64);
            if view_once {
                att.view_once = Some(true);
                att.blur_data_url = None;
                att.thumb_url = None;
            }
            let meta_payload = format_payload_with_meta(&[enc.meta], caption.trim());
            (att, meta_payload)
        } else {
            let mut att = self
                .http
                .upload_attachment(ChunkedUploadRequest {
                    file_name: &file_name,
                    mime_type: &mime_type,
                    data: &data,
                    view_once,
                })
                .await?;
            if att.file_name.is_none() {
                att.file_name = Some(file_name.clone());
            }
            if att.file_type.is_none() {
                att.file_type = Some(mime_type.clone());
            }
            if att.size.is_none() {
                att.size = Some(data.len() as u64);
            }
            if view_once {
                att.view_once = Some(true);
                att.blur_data_url = None;
                att.thumb_url = None;
            }
            (att, caption.trim().to_string())
        };

        let display_text = if is_e2ee {
            if view_once || caption.trim().is_empty() {
                if view_once {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    format!("🔒 Файл: {file_name}")
                }
            } else {
                caption.trim().to_string()
            }
        } else if view_once {
            "🔥 Одноразовое сообщение".to_string()
        } else if caption.trim().is_empty() {
            file_name
        } else {
            caption.trim().to_string()
        };
        let attachments_list = view_once.then(|| vec![uploaded_att.clone()]);

        self.finalize_outgoing_attachment_queue(OutgoingAttachmentQueueSpec {
            canon,
            temp_id,
            display_text,
            is_e2ee,
            view_once,
            uploaded_att,
            attachments_list,
            effective_plaintext,
            reply_to,
        })
        .await
    }

    /// Sends a pre-uploaded sticker or GIF attachment (plain chat passes direct `/uploads/...`
    /// metadata with zero re-upload; E2EE DM downloads the asset, encrypts in RAM, uploads
    /// `encrypted.bin`, and preserves original filename/dimensions in `_e2eeAttMeta`).
    pub async fn send_remote_media_message_with_reply(
        &self,
        channel_id: &str,
        mut attachment: NexusAttachment,
        reply_to: Option<ReplyToInfo>,
    ) -> CoreResult<String> {
        if attachment.url.trim().is_empty() {
            return Err(CoreError::InvalidArgument(
                "attachment url cannot be empty".into(),
            ));
        }
        let canon = canonicalize_channel_id(channel_id);
        let temp_id = format!("tmp_{}", Uuid::new_v4().simple());
        let is_e2ee = self.should_encrypt_channel(&canon);

        if is_e2ee {
            if self.collect_e2ee_target_keys(&canon).0.is_none() {
                return Err(CoreError::Crypto(
                    "Невозможно отправить медиа в E2EE-чат: публичный ключ собеседника ещё не опубликован.".into(),
                ));
            }
            let rel_path = extract_upload_rel_path(&attachment.url)?;
            let media = self.http.download_media(&rel_path, false).await?;
            if media.bytes.is_empty() {
                return Err(CoreError::Network(
                    "Сервер вернул пустой файл при загрузке медиа.".into(),
                ));
            }
            let mime = attachment
                .file_type
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    (!media.mime_type.trim().is_empty()).then_some(media.mime_type.clone())
                });
            let enc = encrypt_attachment_bytes(
                &media.bytes,
                AttachmentEncryptInput {
                    mime,
                    name: attachment.file_name.clone(),
                    width: attachment.width,
                    height: attachment.height,
                    blur: None,
                    spoiler: false,
                },
            )?;
            let mut att = self
                .http
                .upload_attachment(ChunkedUploadRequest {
                    file_name: E2EE_ATTACHMENT_FILENAME,
                    mime_type: E2EE_ATTACHMENT_MIME,
                    data: &enc.ciphertext,
                    view_once: false,
                })
                .await?;
            att.encrypted = Some(true);
            att.size = Some(media.bytes.len() as u64);
            let meta_payload = format_payload_with_meta(&[enc.meta], "");
            self.finalize_outgoing_attachment_queue(OutgoingAttachmentQueueSpec {
                canon,
                temp_id,
                display_text: String::new(),
                is_e2ee: true,
                view_once: false,
                uploaded_att: att,
                attachments_list: None,
                effective_plaintext: meta_payload,
                reply_to,
            })
            .await
        } else {
            attachment.encrypted = None;
            let atts_vec = Some(vec![attachment.clone()]);
            self.finalize_outgoing_attachment_queue(OutgoingAttachmentQueueSpec {
                canon,
                temp_id,
                display_text: String::new(),
                is_e2ee: false,
                view_once: false,
                uploaded_att: attachment,
                attachments_list: atts_vec,
                effective_plaintext: String::new(),
                reply_to,
            })
            .await
        }
    }

    async fn finalize_outgoing_attachment_queue(
        &self,
        spec: OutgoingAttachmentQueueSpec,
    ) -> CoreResult<String> {
        let now = unix_now_ms();
        let OutgoingAttachmentQueueSpec {
            canon,
            temp_id,
            display_text,
            is_e2ee,
            view_once,
            uploaded_att,
            attachments_list,
            effective_plaintext,
            reply_to,
        } = spec;
        if is_e2ee {
            self.ram_e2ee_outbox.lock().insert(
                temp_id.clone(),
                PendingE2eePayload {
                    plaintext: effective_plaintext.clone(),
                    attachment: Some(uploaded_att.clone()),
                },
            );
        }
        let safe_reply = if is_e2ee {
            scrub_reply_for_e2ee(reply_to)
        } else if view_once {
            reply_to.map(|mut r| {
                r.snippet = "🔥 Одноразовое сообщение".to_string();
                r
            })
        } else {
            reply_to
        };
        let wire_req = SendMessageRequest {
            channel_id: canon.clone(),
            text: if is_e2ee {
                "🔒 Зашифрованное медиа".to_string()
            } else {
                effective_plaintext
            },
            client_temp_id: Some(temp_id.clone()),
            attachment: Some(uploaded_att),
            attachments: attachments_list,
            reply_to: safe_reply.clone(),
            view_once: view_once.then_some(true),
            internal_requires_e2ee: if is_e2ee { Some(true) } else { None },
            ..Default::default()
        };
        let payload_json = serde_json::to_string(&wire_req)?;

        let effects = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::QueueOutgoingMessage {
                    client_temp_id: temp_id.clone(),
                    channel_id: canon,
                    text: display_text,
                    payload_json,
                    timestamp_ms: now,
                    is_e2ee,
                    reply_to: safe_reply,
                },
            )
        };
        self.apply_effects(effects).await;
        self.notify_ui();
        self.outbox_notify.notify_one();
        Ok(temp_id)
    }

    // --- Chat Parity Actions: Reactions, Pins, Polls, Local FTS5 Search, E2EE Safety Number ---

    pub async fn toggle_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
        added: bool,
    ) {
        let canon = canonicalize_channel_id(channel_id);
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::ApplyReactionDelta {
                    channel_id: Some(canon.clone()),
                    message_id: message_id.to_string(),
                    emoji: emoji.to_string(),
                    user_id: self.current_user.id.clone(),
                    added,
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();

        let payload = json!({
            "channelId": canon,
            "messageId": message_id,
            "emoji": emoji,
            "userId": self.current_user.id,
            "added": added,
        });
        if self
            .realtime
            .emit(ClientEvent::ChatReaction(payload.clone()))
            .await
            .is_err()
        {
            let _ = self.http.socket_action("chat:reaction", &payload).await;
        }
    }

    pub async fn toggle_pin_message(
        &self,
        channel_id: &str,
        message_id: &str,
        pinned: bool,
        author_name: String,
        preview_text: String,
        timestamp: i64,
    ) {
        let canon = canonicalize_channel_id(channel_id);
        let effective_preview = {
            let mut st = self.state.write();
            let is_e2ee_channel = st
                .channels
                .iter()
                .find(|c| c.id == canon)
                .is_some_and(NexusChannel::is_dm)
                && st
                    .dm_peer_for_channel(&canon)
                    .and_then(|u| u.e2ee_public_key.as_deref())
                    .is_some_and(|k| !k.trim().is_empty());
            let msg_is_e2ee = st
                .messages_by_channel
                .get(&canon)
                .and_then(|list| list.iter().find(|m| m.id == message_id))
                .is_some_and(NexusMessage::is_e2ee);
            let sanitized_preview = if is_e2ee_channel || msg_is_e2ee {
                "🔒 Зашифрованное сообщение".to_string()
            } else {
                preview_text
            };
            let pin_rec = if pinned {
                Some(PinnedMessageRecord {
                    id: message_id.to_string(),
                    channel_id: canon.clone(),
                    author_name: author_name.clone(),
                    preview_text: sanitized_preview.clone(),
                    timestamp,
                    pinned_at: Some(unix_now_ms()),
                })
            } else {
                None
            };
            reduce(
                &mut st,
                CoreAction::ApplyPinMessage {
                    channel_id: canon.clone(),
                    message_id: message_id.to_string(),
                    pinned,
                    pin: pin_rec,
                },
            );
            sanitized_preview
        };
        self.notify_ui();

        let payload = if pinned {
            json!({
                "channelId": canon,
                "messageId": message_id,
                "authorName": author_name,
                "previewText": effective_preview,
                "timestamp": timestamp,
                "pinned": true,
            })
        } else {
            json!({
                "channelId": canon,
                "messageId": message_id,
                "pinned": false,
            })
        };
        if self
            .realtime
            .emit(ClientEvent::ChatPinMessage(payload.clone()))
            .await
            .is_err()
        {
            let _ = self.http.socket_action("chat:pin_message", &payload).await;
        }
    }

    pub async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        new_text: String,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        let trimmed = new_text.trim().to_string();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Текст сообщения не может быть пустым".into(),
            ));
        }

        let (effective_canon, prev_msg, prev_pin, peer_has_e2ee) = {
            let st = self.state.read();
            let mut found: Option<(String, NexusMessage)> = if !canon.is_empty() {
                st.messages_by_channel
                    .get(&canon)
                    .and_then(|list| list.iter().find(|m| m.id == message_id))
                    .map(|m| (canon.clone(), m.clone()))
            } else {
                None
            };
            if found.is_none() {
                for (ch_id, list) in &st.messages_by_channel {
                    if let Some(m) = list.iter().find(|m| m.id == message_id) {
                        found = Some((ch_id.clone(), m.clone()));
                        break;
                    }
                }
            }
            let Some((ch_found, msg)) = found else {
                return Err(CoreError::InvalidArgument("Сообщение не найдено".into()));
            };
            let pin = st
                .pinned_messages
                .get(&ch_found)
                .and_then(|pins| pins.iter().find(|p| p.id == message_id).cloned());
            let peer_e2ee = ch_found.starts_with("dm:")
                && st
                    .dm_peer_for_channel(&ch_found)
                    .and_then(|u| u.e2ee_public_key.as_deref())
                    .is_some_and(|k| parse_p256_public_key(k).is_ok());
            (ch_found, msg, pin, peer_e2ee)
        };

        if prev_msg.user_id != self.current_user.id {
            return Err(CoreError::InvalidArgument(
                "Можно редактировать только свои сообщения".into(),
            ));
        }
        if prev_msg.id.starts_with("tmp_") || prev_msg.delivery_state.is_some() {
            return Err(CoreError::InvalidArgument(
                "Нельзя редактировать неотправленное сообщение".into(),
            ));
        }
        if prev_msg.is_view_once() {
            return Err(CoreError::InvalidArgument(
                "View-Once сообщения нельзя редактировать".into(),
            ));
        }
        if prev_msg.call_info.is_some() {
            return Err(CoreError::InvalidArgument(
                "Карточку звонка нельзя редактировать".into(),
            ));
        }

        let is_dm_e2ee =
            effective_canon.starts_with("dm:") && (prev_msg.is_e2ee() || peer_has_e2ee);
        let (wire_text, e2ee_env, decrypted_text, e2ee_att_meta) = if is_dm_e2ee {
            let (peer_pub_opt, extra_pubs) = self.collect_e2ee_target_keys(&effective_canon);
            let peer_pub = peer_pub_opt
                .or_else(|| {
                    prev_msg
                        .e2ee
                        .as_ref()
                        .and_then(|e| e.recipient_pub.clone())
                        .filter(|k| parse_p256_public_key(k).is_ok())
                })
                .ok_or_else(|| {
                    CoreError::Crypto(
                        "Невозможно зашифровать изменение: публичный ключ E2EE собеседника отсутствует или недействителен.".into(),
                    )
                })?;
            let raw_plain = match prev_msg.e2ee_att_meta.as_deref() {
                Some(meta) if !meta.is_empty() => format_payload_with_meta(meta, &trimmed),
                _ => trimmed.clone(),
            };
            let env = self.current_e2ee().encrypt_dm_text(
                &raw_plain,
                &peer_pub,
                &effective_canon,
                &extra_pubs,
            )?;
            (
                "🔒 Зашифрованное сообщение (E2EE)".to_string(),
                Some(env),
                Some(trimmed.clone()),
                prev_msg.e2ee_att_meta.clone(),
            )
        } else {
            (trimmed.clone(), None, None, None)
        };

        let edited_at = unix_now_ms();
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::ApplyMessageEdited {
                    channel_id: effective_canon.clone(),
                    message_id: message_id.to_string(),
                    edited_text: wire_text.clone(),
                    edited_at,
                    e2ee: e2ee_env.clone(),
                    decrypted_text,
                    e2ee_att_meta,
                    attachments: None,
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();

        let mut payload = json!({
            "channelId": effective_canon,
            "messageId": message_id,
            "newText": wire_text,
            "editedText": wire_text,
        });
        if let Some(ref env) = e2ee_env {
            payload["e2ee"] = serde_json::to_value(env)?;
        }

        if let Err(err) = self
            .realtime
            .emit(ClientEvent::ChatEditMessage(payload))
            .await
        {
            {
                let mut st = self.state.write();
                if let Some(list) = st.messages_by_channel.get_mut(&effective_canon)
                    && let Some(slot) = list.iter_mut().find(|m| m.id == message_id)
                {
                    *slot = prev_msg.clone();
                }
                if let Some(ref old_pin) = prev_pin
                    && let Some(pins) = st.pinned_messages.get_mut(&effective_canon)
                    && let Some(pin_slot) = pins.iter_mut().find(|p| p.id == message_id)
                {
                    *pin_slot = old_pin.clone();
                }
            }
            let _ = self.store.upsert_message(&prev_msg);
            self.notify_ui();
            return Err(err);
        }

        Ok(())
    }

    pub async fn delete_failed_message(
        &self,
        channel_id: &str,
        client_temp_id: &str,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.ram_e2ee_outbox.lock().remove(client_temp_id);
        self.outbox_retry_not_before_ms
            .lock()
            .remove(client_temp_id);
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::DeleteMessage {
                    channel_id: canon,
                    message_id: client_temp_id.to_string(),
                },
            )
        };
        self.apply_effects(effs).await;
        let _ = self.store.remove_outbox(client_temp_id);
        let _ = self.store.delete_message(client_temp_id);
        self.notify_ui();
        Ok(())
    }

    pub async fn delete_message(&self, channel_id: &str, message_id: &str) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        let (is_local_or_outbox, effective_canon, prev_msg, prev_pin) = {
            let st = self.state.read();
            let mut found: Option<(String, NexusMessage)> = if !canon.is_empty() {
                st.messages_by_channel
                    .get(&canon)
                    .and_then(|list| list.iter().find(|m| m.id == message_id))
                    .map(|m| (canon.clone(), m.clone()))
            } else {
                None
            };
            if found.is_none() {
                for (ch_id, list) in &st.messages_by_channel {
                    if let Some(m) = list.iter().find(|m| m.id == message_id) {
                        found = Some((ch_id.clone(), m.clone()));
                        break;
                    }
                }
            }
            let in_outbox = st.outbox.iter().any(|o| o.client_temp_id == message_id);
            let is_local = message_id.starts_with("tmp_")
                || in_outbox
                || found
                    .as_ref()
                    .is_some_and(|(_, m)| m.delivery_state.is_some());
            let ch_found = found
                .as_ref()
                .map(|(ch, _)| ch.clone())
                .unwrap_or_else(|| canon.clone());
            let pin = st
                .pinned_messages
                .get(&ch_found)
                .and_then(|pins| pins.iter().find(|p| p.id == message_id).cloned());
            (is_local, ch_found, found.map(|(_, m)| m), pin)
        };

        if is_local_or_outbox {
            return self
                .delete_failed_message(&effective_canon, message_id)
                .await;
        }

        if let Some(ref msg) = prev_msg
            && msg.user_id != self.current_user.id
            && !self.current_user.is_staff()
        {
            return Err(CoreError::InvalidArgument(
                "Можно удалять только свои сообщения".into(),
            ));
        }

        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::DeleteMessage {
                    channel_id: effective_canon.clone(),
                    message_id: message_id.to_string(),
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();

        let send_res = match self
            .http
            .delete_message_http(message_id, Some(&effective_canon))
            .await
        {
            Ok(_) => Ok(()),
            Err(CoreError::HttpStatus { status, ref body })
                if status == 405
                    || (status == 404
                        && (body.contains("Cannot POST") || body.trim().is_empty())) =>
            {
                self.realtime
                    .emit(ClientEvent::AdminDeleteMessage(json!({
                        "messageId": message_id,
                        "channelId": effective_canon,
                    })))
                    .await
            }
            Err(err) => Err(err),
        };

        if let Err(err) = send_res {
            if let Some(ref restored) = prev_msg {
                {
                    let mut st = self.state.write();
                    let list = st
                        .messages_by_channel
                        .entry(effective_canon.clone())
                        .or_default();
                    if !list.iter().any(|m| m.id == restored.id) {
                        list.push(restored.clone());
                        list.sort_by_key(|m| m.timestamp);
                    }
                    if let Some(ref old_pin) = prev_pin {
                        let pins = st
                            .pinned_messages
                            .entry(effective_canon.clone())
                            .or_default();
                        if !pins.iter().any(|p| p.id == old_pin.id) {
                            pins.push(old_pin.clone());
                        }
                    }
                }
                let _ = self.store.upsert_message(restored);
                self.notify_ui();
            }
            return Err(err);
        }

        Ok(())
    }

    pub async fn retry_failed_message(
        &self,
        channel_id: &str,
        client_temp_id: &str,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        self.outbox_retry_not_before_ms
            .lock()
            .remove(client_temp_id);

        if self.store.has_outbox_item(client_temp_id).unwrap_or(false) {
            let row = self
                .store
                .list_outbox_fifo()?
                .into_iter()
                .find(|r| r.client_temp_id == client_temp_id);
            if let Some(item) = row {
                if let Ok(req) = serde_json::from_str::<SendMessageRequest>(&item.payload_json) {
                    let must_encrypt = req.internal_requires_e2ee.unwrap_or(false)
                        || (req.e2ee.is_none()
                            && (req.text == "🔒 Зашифрованное сообщение"
                                || req.text == "🔒 Зашифрованное медиа"));
                    if must_encrypt && !self.ram_e2ee_outbox.lock().contains_key(client_temp_id) {
                        let recovered = {
                            let st = self.state.read();
                            st.messages_by_channel
                                .values()
                                .flat_map(|list| list.iter())
                                .find(|m| {
                                    m.id == client_temp_id
                                        || m.client_temp_id.as_deref() == Some(client_temp_id)
                                })
                                .and_then(|m| {
                                    m.decrypted_text.as_ref().map(|pt| {
                                        let effective = match m.e2ee_att_meta.as_deref() {
                                            Some(meta) if !meta.is_empty() => {
                                                format_payload_with_meta(meta, pt)
                                            }
                                            _ => pt.clone(),
                                        };
                                        (effective, m.attachment.clone())
                                    })
                                })
                        };
                        if let Some((effective_plain, att)) = recovered {
                            self.ram_e2ee_outbox.lock().insert(
                                client_temp_id.to_string(),
                                PendingE2eePayload {
                                    plaintext: effective_plain,
                                    attachment: att.or(req.attachment),
                                },
                            );
                        } else {
                            return Err(CoreError::Crypto(
                                "E2EE-сообщение было потеряно после перезапуска — отправьте его заново."
                                    .into(),
                            ));
                        }
                    }
                }

                let effs = {
                    let mut st = self.state.write();
                    reduce(
                        &mut st,
                        CoreAction::RetryOutboxMessage {
                            client_temp_id: client_temp_id.to_string(),
                            channel_id: item.channel_id.clone(),
                            now_ms: unix_now_ms(),
                        },
                    )
                };
                self.apply_effects(effs).await;
                self.notify_ui();
                self.outbox_notify.notify_one();
                return Ok(());
            }
        }

        // Terminal failure case where outbox SQLite row was removed, but failed message remains in RAM.
        let (target_ch, retry_text, reply_to) = {
            let st = self.state.read();
            let mut found: Option<(String, NexusMessage)> = if !canon.is_empty() {
                st.messages_by_channel
                    .get(&canon)
                    .and_then(|list| {
                        list.iter().find(|m| {
                            m.id == client_temp_id
                                || m.client_temp_id.as_deref() == Some(client_temp_id)
                        })
                    })
                    .map(|m| (canon.clone(), m.clone()))
            } else {
                None
            };
            if found.is_none() {
                for (ch_id, list) in &st.messages_by_channel {
                    if let Some(m) = list.iter().find(|m| {
                        m.id == client_temp_id
                            || m.client_temp_id.as_deref() == Some(client_temp_id)
                    }) {
                        found = Some((ch_id.clone(), m.clone()));
                        break;
                    }
                }
            }
            let Some((ch_found, msg)) = found else {
                return Err(CoreError::InvalidArgument(
                    "Упавшее сообщение не найдено".into(),
                ));
            };
            if msg.attachment.is_some() || msg.attachments.as_ref().is_some_and(|a| !a.is_empty()) {
                return Err(CoreError::InvalidArgument(
                    "Вложение не удалось отправить — прикрепите и отправьте файл заново.".into(),
                ));
            }
            if msg.is_e2ee() && msg.decrypted_text.is_none() {
                return Err(CoreError::Crypto(
                    "Исходный текст E2EE-сообщения недоступен — отправьте его заново.".into(),
                ));
            }
            let text = msg
                .decrypted_text
                .clone()
                .or_else(|| msg.edited_text.clone())
                .unwrap_or_else(|| msg.text.clone());
            if text.trim().is_empty()
                || text == "🔒 Зашифрованное сообщение"
                || text == "🔒 Зашифрованное сообщение (E2EE)"
                || text == "🔒 Зашифрованное медиа"
            {
                return Err(CoreError::InvalidArgument(
                    "Невозможно повторить отправку этого сообщения — отправьте его заново.".into(),
                ));
            }
            (ch_found, text, msg.reply_to)
        };

        self.delete_failed_message(&target_ch, client_temp_id)
            .await?;
        self.send_text_message_with_reply(&target_ch, retry_text, reply_to)
            .await?;
        Ok(())
    }

    pub async fn vote_poll(
        &self,
        channel_id: &str,
        message_id: &str,
        poll_id: Option<&str>,
        option_ids: Vec<String>,
    ) -> CoreResult<Option<NexusPoll>> {
        let canon = canonicalize_channel_id(channel_id);
        let updated = self
            .http
            .vote_poll(&canon, message_id, poll_id, &option_ids)
            .await?;
        if let Some(ref poll) = updated {
            let effs = {
                let mut st = self.state.write();
                reduce(
                    &mut st,
                    CoreAction::ApplyPollUpdated {
                        channel_id: Some(canon),
                        message_id: message_id.to_string(),
                        poll: poll.clone(),
                    },
                )
            };
            self.apply_effects(effs).await;
            self.notify_ui();
        }
        Ok(updated)
    }

    pub async fn close_poll(
        &self,
        channel_id: &str,
        message_id: &str,
        poll_id: Option<&str>,
    ) -> CoreResult<Option<NexusPoll>> {
        let canon = canonicalize_channel_id(channel_id);
        let updated = self.http.close_poll(&canon, message_id, poll_id).await?;
        let poll_to_apply = updated.or_else(|| {
            let st = self.state.read();
            let find_in = |list: &[NexusMessage]| {
                list.iter()
                    .find(|m| m.id == message_id)
                    .and_then(|m| m.poll.clone())
            };
            let mut fallback = st
                .messages_by_channel
                .get(&canon)
                .and_then(|list| find_in(list))
                .or_else(|| {
                    st.messages_by_channel
                        .values()
                        .find_map(|list| find_in(list))
                })?;
            fallback.closed = true;
            Some(fallback)
        });
        if let Some(ref poll) = poll_to_apply {
            let effs = {
                let mut st = self.state.write();
                reduce(
                    &mut st,
                    CoreAction::ApplyPollUpdated {
                        channel_id: Some(canon),
                        message_id: message_id.to_string(),
                        poll: poll.clone(),
                    },
                )
            };
            self.apply_effects(effs).await;
            self.notify_ui();
        }
        Ok(poll_to_apply)
    }

    async fn apply_received_message(&self, msg: NexusMessage) {
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::ReceiveMessage(msg))
        };
        self.apply_effects(effs).await;
        self.notify_ui();
    }

    pub async fn create_poll(
        &self,
        channel_id: &str,
        question: String,
        options: Vec<String>,
        multiple: bool,
        anonymous: bool,
    ) -> CoreResult<Option<NexusMessage>> {
        let canon = canonicalize_channel_id(channel_id);
        let created = self
            .http
            .create_poll(&canon, &question, &options, multiple, anonymous)
            .await?;
        if let Some(ref msg) = created {
            self.apply_received_message(msg.clone()).await;
        }
        Ok(created)
    }

    pub async fn create_tic_tac_toe(&self, channel_id: &str) -> CoreResult<Option<NexusMessage>> {
        let canon = canonicalize_channel_id(channel_id);
        let created = self.http.create_tic_tac_toe(&canon).await?;
        if let Some(ref msg) = created {
            self.apply_received_message(msg.clone()).await;
        }
        Ok(created)
    }

    pub async fn play_tic_tac_toe_move(
        &self,
        channel_id: &str,
        message_id: &str,
        cell_index: u8,
    ) -> CoreResult<Option<TicTacToeGame>> {
        let canon = canonicalize_channel_id(channel_id);
        let http_res = self
            .http
            .move_tic_tac_toe(&canon, message_id, cell_index)
            .await;
        let updated = match http_res {
            Ok(game) => game,
            Err(err) => {
                let payload = json!({
                    "channelId": canon,
                    "messageId": message_id,
                    "cellIndex": cell_index,
                    "index": cell_index,
                    "cell": cell_index,
                });
                if self
                    .realtime
                    .emit(ClientEvent::GameTttMove(payload))
                    .await
                    .is_ok()
                {
                    return Ok(None);
                }
                return Err(err);
            }
        };
        if let Some(ref game) = updated {
            let effs = {
                let mut st = self.state.write();
                reduce(
                    &mut st,
                    CoreAction::ApplyGameUpdated {
                        channel_id: Some(canon),
                        message_id: message_id.to_string(),
                        game: game.clone(),
                    },
                )
            };
            self.apply_effects(effs).await;
            self.notify_ui();
        }
        Ok(updated)
    }

    /// Searches local non-E2EE, non-View-Once message history via SQLite FTS5 (`messages_fts`).
    pub fn search_messages_local(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<NexusMessage>> {
        self.store.search_messages_fts(query, channel_id, limit)
    }

    /// Searches in-RAM messages (including already-decrypted E2EE messages, edited text, and attachment filenames),
    /// strictly skipping un-decrypted E2EE placeholders and View-Once messages.
    pub fn search_messages_in_memory(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Vec<NexusMessage> {
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() || limit == 0 {
            return Vec::new();
        }
        let target_canon = channel_id
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(canonicalize_channel_id);
        let st = self.state.read();
        let mut by_id: HashMap<String, NexusMessage> = HashMap::new();

        let lists: Vec<&Vec<NexusMessage>> = if let Some(ref canon) = target_canon {
            st.messages_by_channel.get(canon).into_iter().collect()
        } else {
            st.messages_by_channel.values().collect()
        };

        for list in lists {
            for msg in list {
                if msg.is_view_once() {
                    continue;
                }
                if msg.is_e2ee() && msg.decrypted_text.is_none() {
                    continue;
                }
                let mut haystack = msg.display_text().to_lowercase();
                if let Some(ref att) = msg.attachment
                    && let Some(ref fname) = att.file_name
                {
                    haystack.push(' ');
                    haystack.push_str(&fname.to_lowercase());
                }
                if let Some(ref atts) = msg.attachments {
                    for att in atts {
                        if let Some(ref fname) = att.file_name {
                            haystack.push(' ');
                            haystack.push_str(&fname.to_lowercase());
                        }
                    }
                }
                if let Some(ref metas) = msg.e2ee_att_meta {
                    for meta in metas {
                        if !meta.name.trim().is_empty() {
                            haystack.push(' ');
                            haystack.push_str(&meta.name.to_lowercase());
                        }
                    }
                }
                if tokens.iter().all(|tok| haystack.contains(tok)) {
                    by_id.insert(msg.id.clone(), msg.clone());
                }
            }
        }

        let mut out: Vec<NexusMessage> = by_id.into_values().collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.timestamp));
        out.truncate(limit);
        out
    }

    /// Merges SQLite FTS5 results with in-memory decrypted E2EE & recent message results.
    pub fn search_messages_local_with_e2ee(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Vec<NexusMessage> {
        let mut by_id: HashMap<String, NexusMessage> = HashMap::new();
        if let Ok(fts_hits) = self.store.search_messages_fts(query, channel_id, limit) {
            for msg in fts_hits {
                by_id.insert(msg.id.clone(), msg);
            }
        }
        for msg in self.search_messages_in_memory(query, channel_id, limit) {
            // Prefer RAM copy so decrypted_text and latest edits take precedence.
            by_id.insert(msg.id.clone(), msg);
        }
        let mut out: Vec<NexusMessage> = by_id.into_values().collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.timestamp));
        out.truncate(limit);
        out
    }

    /// Searches server history (`GET /api/messages/search`), refusing to send queries for E2EE channels.
    pub async fn search_messages_server(
        &self,
        query: &str,
        channel_id: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<NexusMessage>> {
        if let Some(ch) = channel_id.map(str::trim).filter(|c| !c.is_empty()) {
            let canon = canonicalize_channel_id(ch);
            let is_e2ee_channel = {
                let st = self.state.read();
                let dm_has_e2ee = canon.starts_with("dm:")
                    && st
                        .dm_peer_for_channel(&canon)
                        .and_then(|u| u.e2ee_public_key.as_deref())
                        .is_some_and(|k| !k.trim().is_empty());
                let msgs_have_e2ee = st
                    .messages_by_channel
                    .get(&canon)
                    .is_some_and(|list| list.iter().any(NexusMessage::is_e2ee));
                dm_has_e2ee || msgs_have_e2ee
            };
            if is_e2ee_channel {
                return Ok(Vec::new());
            }
        }
        let hits = self.http.search_messages(query, channel_id, limit).await?;
        Ok(hits
            .into_iter()
            .filter(|m| !m.is_view_once() && !(m.is_e2ee() && m.decrypted_text.is_none()))
            .collect())
    }

    /// Computes the deterministic Safety Number (6 emojis + 6x4 digits) and TOFU pin status
    /// from `e2ee_peer_pins` for the DM peer in `channel_id`.
    pub fn inspect_dm_safety_info(&self, channel_id: &str) -> Option<DmSafetyInfo> {
        let canon = canonicalize_channel_id(channel_id);
        let peer = {
            let st = self.state.read();
            st.dm_peer_for_channel(&canon).cloned()?
        };
        let peer_pub = peer
            .e2ee_public_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())?
            .to_string();
        let my_pub = self.current_e2ee().public_key_base64().to_string();
        let fingerprint =
            compute_safety_fingerprint(&self.current_user.id, &my_pub, &peer.id, &peer_pub);
        let pin_status = self
            .store
            .inspect_peer_key_pin(&self.current_user.id, &peer.id, &peer_pub, unix_now_ms())
            .unwrap_or(PeerKeyPinStatus {
                key_changed: false,
                verified: false,
                previous_key: None,
            });
        Some(DmSafetyInfo {
            channel_id: canon,
            peer_user_id: peer.id.clone(),
            peer_display_name: peer.effective_display_name().to_string(),
            peer_public_key: peer_pub,
            my_public_key: my_pub,
            fingerprint,
            pin_status,
        })
    }

    /// Marks the current DM peer's E2EE public key as manually verified in `e2ee_peer_pins`.
    pub fn verify_dm_peer_key(&self, channel_id: &str) -> CoreResult<DmSafetyInfo> {
        let info = self.inspect_dm_safety_info(channel_id).ok_or_else(|| {
            CoreError::InvalidArgument("У собеседника отсутствует активный ключ E2EE".into())
        })?;
        self.store.mark_peer_key_verified(
            &self.current_user.id,
            &info.peer_user_id,
            &info.peer_public_key,
            unix_now_ms(),
        )?;
        self.inspect_dm_safety_info(channel_id)
            .ok_or_else(|| CoreError::Storage("failed to reload peer pin status".into()))
    }

    /// Downloads an attachment via `/api/media/chunk?close=1` (with 9.8 KB anti-TSPU step-down)
    /// and decrypts it purely in RAM if E2EE metadata is provided.
    pub async fn download_and_decrypt_attachment(
        &self,
        attachment: &NexusAttachment,
        e2ee_meta: Option<&E2eeAttachmentMetaItem>,
    ) -> CoreResult<DecryptedAttachmentBytes> {
        let rel_path = extract_upload_rel_path(&attachment.url)?;
        let dl = self.http.download_media(&rel_path, false).await?;
        if let Some(meta) = e2ee_meta {
            let plain = decrypt_attachment_bytes(&dl.bytes, meta)?;
            Ok(DecryptedAttachmentBytes {
                bytes: plain,
                mime_type: meta.mime.clone(),
                file_name: meta.name.clone(),
            })
        } else {
            let file_name = attachment
                .file_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    rel_path
                        .rsplit('/')
                        .next()
                        .unwrap_or("attachment.bin")
                        .to_string()
                });
            let mime_type = attachment
                .file_type
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(dl.mime_type);
            Ok(DecryptedAttachmentBytes {
                bytes: dl.bytes,
                mime_type,
                file_name,
            })
        }
    }

    pub async fn mark_view_once_consumed_local(
        &self,
        channel_id: &str,
        message_id: &str,
        consumed_by: Option<Vec<String>>,
    ) {
        let canon = canonicalize_channel_id(channel_id);
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::MarkViewOnceConsumed {
                    channel_id: canon,
                    message_id: message_id.to_string(),
                    consumed_by,
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();
    }

    async fn fetch_view_once_media_bytes(&self, media_url: &str) -> CoreResult<(Vec<u8>, String)> {
        if let Ok(rel_path) = extract_upload_rel_path(media_url) {
            let dl = self.http.download_media(&rel_path, false).await?;
            return Ok((dl.bytes, dl.mime_type));
        }
        let clean = media_url.trim();
        let rel_req = if clean.starts_with('/') {
            clean.to_string()
        } else {
            let parsed = url::Url::parse(clean)?;
            let mut path = parsed.path().to_string();
            if let Some(q) = parsed.query() {
                path.push('?');
                path.push_str(q);
            }
            path
        };
        let bytes = self
            .http
            .request_bytes::<()>(reqwest::Method::GET, &rel_req, None)
            .await?;
        Ok((bytes, String::new()))
    }

    /// Opens and consumes a View-Once message via `POST /api/messages/:id/consume-view-once`,
    /// decrypting any E2EE payload/media strictly in ephemeral RAM without persisting plaintext
    /// or media bytes to `AppState` or disk cache.
    pub async fn open_and_consume_view_once(
        &self,
        channel_id: &str,
        message_id: &str,
    ) -> CoreResult<OpenedViewOncePayload> {
        let canon = canonicalize_channel_id(channel_id);
        let (orig_msg, peer_pub) = {
            let st = self.state.read();
            let found = st
                .messages_by_channel
                .get(&canon)
                .and_then(|list| list.iter().find(|m| m.id == message_id))
                .or_else(|| {
                    st.messages_by_channel
                        .values()
                        .flat_map(|list| list.iter())
                        .find(|m| m.id == message_id)
                })
                .cloned();
            let eff_ch = found
                .as_ref()
                .map(|m| canonicalize_channel_id(&m.channel_id))
                .unwrap_or_else(|| canon.clone());
            let peer = st
                .dm_peer_for_channel(&eff_ch)
                .and_then(|u| u.e2ee_public_key.clone());
            (found, peer)
        };
        let me_id = self.current_user.id.clone();

        let consume_res = match self.http.consume_view_once(&canon, message_id).await {
            Ok(res) => res,
            Err(err) => {
                let is_already_gone = matches!(
                    err,
                    CoreError::HttpStatus {
                        status: 403 | 404 | 410,
                        ..
                    }
                ) || {
                    let msg = err.api_error_message().to_lowercase();
                    msg.contains("просмотрен")
                        || msg.contains("не найден")
                        || msg.contains("already")
                };
                if is_already_gone {
                    self.mark_view_once_consumed_local(&canon, message_id, None)
                        .await;
                }
                return Err(err);
            }
        };

        let author_preview = consume_res.author_preview.unwrap_or(false);
        let will_consume = !author_preview && consume_res.consumed != Some(false);
        let already_gone = consume_res.already_consumed.unwrap_or(false)
            || (!consume_res.ok
                && consume_res.text.is_none()
                && consume_res.media_url.is_none()
                && consume_res.attachment.is_none()
                && consume_res.attachments.as_ref().is_none_or(Vec::is_empty)
                && consume_res.e2ee.is_none());

        let mut merged_by = orig_msg
            .as_ref()
            .and_then(|m| m.view_once_consumed_by.clone())
            .unwrap_or_default();
        if let Some(ref server_by) = consume_res.view_once_consumed_by {
            for uid in server_by {
                if !merged_by.contains(uid) {
                    merged_by.push(uid.clone());
                }
            }
        }
        if will_consume && !me_id.is_empty() && !merged_by.contains(&me_id) {
            merged_by.push(me_id.clone());
        }
        let consumed_by_opt = (!merged_by.is_empty()).then_some(merged_by);

        if already_gone {
            self.mark_view_once_consumed_local(&canon, message_id, consumed_by_opt)
                .await;
            let err_msg = consume_res
                .error
                .unwrap_or_else(|| "Одноразовое сообщение уже просмотрено".to_string());
            return Err(CoreError::HttpStatus {
                status: 410,
                body: json!({ "error": err_msg }).to_string(),
            });
        }

        if will_consume {
            self.mark_view_once_consumed_local(&canon, message_id, consumed_by_opt)
                .await;
        }

        let res_att = consume_res.attachment.clone().or_else(|| {
            consume_res
                .attachments
                .as_ref()
                .and_then(|v| v.first().cloned())
        });
        let orig_att = orig_msg.as_ref().and_then(|m| {
            m.attachment
                .clone()
                .or_else(|| m.attachments.as_ref().and_then(|v| v.first().cloned()))
        });

        let eff_channel = consume_res
            .channel_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(canonicalize_channel_id)
            .unwrap_or_else(|| canon.clone());

        let e2ee_identity = self.current_e2ee();
        let inferred_own = orig_msg.as_ref().is_some_and(|m| m.user_id == me_id)
            || consume_res
                .e2ee
                .as_ref()
                .and_then(|e| e.sender_pub.as_deref())
                .is_some_and(|sp| sp == e2ee_identity.public_key_base64());
        let mut probe = NexusMessage {
            id: message_id.to_string(),
            channel_id: eff_channel.clone(),
            user_id: if inferred_own {
                me_id.clone()
            } else {
                orig_msg
                    .as_ref()
                    .map(|m| m.user_id.clone())
                    .unwrap_or_default()
            },
            e2ee: consume_res
                .e2ee
                .clone()
                .or_else(|| orig_msg.as_ref().and_then(|m| m.e2ee.clone())),
            attachment: res_att.clone().or_else(|| orig_att.clone()),
            attachments: consume_res
                .attachments
                .clone()
                .or_else(|| orig_msg.as_ref().and_then(|m| m.attachments.clone())),
            view_once: Some(true),
            ..Default::default()
        };
        probe.decrypted_text = None;
        probe.e2ee_att_meta = None;

        let effective_media_url = [
            consume_res.media_url.as_deref(),
            res_att.as_ref().map(|a| a.url.as_str()),
            orig_att.as_ref().map(|a| a.url.as_str()),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

        let (effective_text, effective_e2ee_meta) = if probe.e2ee.is_some() {
            match e2ee_identity.decrypt_message_if_needed(&probe, &me_id, peer_pub.as_deref()) {
                Ok(dec) => (
                    dec.decrypted_text.unwrap_or_default(),
                    dec.e2ee_att_meta.and_then(|v| v.into_iter().next()),
                ),
                Err(_) => {
                    let needs_att_key = res_att
                        .as_ref()
                        .or(orig_att.as_ref())
                        .is_some_and(|a| a.encrypted.unwrap_or(false));
                    if effective_media_url.is_empty() || needs_att_key {
                        return Err(CoreError::Crypto(
                            "Не удалось расшифровать одноразовое сообщение (E2EE)".into(),
                        ));
                    }
                    (String::new(), None)
                }
            }
        } else {
            let fallback_text = consume_res
                .text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && !is_view_once_placeholder_text(t))
                .or_else(|| {
                    orig_msg
                        .as_ref()
                        .map(|m| m.text.trim())
                        .filter(|t| !t.is_empty() && !is_view_once_placeholder_text(t))
                })
                .unwrap_or("")
                .to_string();
            (fallback_text, None)
        };

        let effective_mime = pick_specific_mime(&[
            effective_e2ee_meta.as_ref().map(|m| m.mime.as_str()),
            consume_res.mime_type.as_deref(),
            res_att.as_ref().and_then(|a| a.file_type.as_deref()),
            orig_att.as_ref().and_then(|a| a.file_type.as_deref()),
        ]);
        let url_tail = effective_media_url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .filter(|s| !s.trim().is_empty());
        let effective_file_name = pick_specific_file_name(&[
            effective_e2ee_meta.as_ref().map(|m| m.name.as_str()),
            consume_res.file_name.as_deref(),
            res_att.as_ref().and_then(|a| a.file_name.as_deref()),
            orig_att.as_ref().and_then(|a| a.file_name.as_deref()),
            url_tail,
        ]);

        let needs_decrypt = effective_e2ee_meta.is_some()
            || probe
                .attachment
                .as_ref()
                .is_some_and(|a| a.encrypted.unwrap_or(false))
            || effective_mime.eq_ignore_ascii_case("application/astrae2ee");

        let (media_bytes, final_mime) = if effective_media_url.is_empty() {
            (None, effective_mime)
        } else {
            let (raw_bytes, dl_mime) = self
                .fetch_view_once_media_bytes(&effective_media_url)
                .await?;
            let plain = if needs_decrypt {
                let meta = effective_e2ee_meta.as_ref().ok_or_else(|| {
                    CoreError::Crypto("Не удалось получить ключ расшифровки вложения".into())
                })?;
                decrypt_attachment_bytes(&raw_bytes, meta)?
            } else {
                raw_bytes
            };
            let refined_mime = pick_specific_mime(&[
                (!effective_mime.is_empty()).then_some(effective_mime.as_str()),
                (!dl_mime.trim().is_empty()).then_some(dl_mime.as_str()),
            ]);
            (Some(plain), refined_mime)
        };

        if media_bytes.is_none() && effective_text.trim().is_empty() {
            return Err(CoreError::Network(
                "Содержимое одноразового сообщения недоступно".into(),
            ));
        }

        Ok(OpenedViewOncePayload {
            message_id: message_id.to_string(),
            channel_id: eff_channel,
            text: effective_text,
            media_bytes,
            mime_type: final_mime,
            file_name: effective_file_name,
            consumed: will_consume,
            author_preview,
        })
    }

    /// Throttled `chat:typing` emitter (at most once every 2.5 seconds per channel).
    pub async fn send_typing(&self, channel_id: &str) {
        let canon = canonicalize_channel_id(channel_id);
        let now = unix_now_ms();
        {
            let mut guard = self.last_typing_sent_ms.lock();
            if let Some(&last) = guard.get(&canon)
                && now - last < 2_500
            {
                return;
            }
            guard.insert(canon.clone(), now);
        }
        let _ = self
            .realtime
            .emit(ClientEvent::ChatTyping(json!({
                "channelId": canon,
                "userId": self.current_user.id,
                "displayName": self.current_user.effective_display_name(),
            })))
            .await;
    }

    /// Triggers an immediate HTTP delta sync (`GET /api/background/sync?since=<last_sync_ms>`).
    pub async fn sync_delta_now(&self) -> CoreResult<usize> {
        let since = {
            let st = self.state.read();
            if st.last_sync_ms > 0 {
                st.last_sync_ms.saturating_sub(2_000)
            } else {
                unix_now_ms().saturating_sub(60_000)
            }
        };
        let mut payload = match self.realtime.poll_background_sync(since).await {
            Ok(p) => p,
            Err(CoreError::Unauthorized) => {
                self.stop();
                let _ = self.ui_tx.send(SessionUiEvent::SessionRevoked);
                return Err(CoreError::Unauthorized);
            }
            Err(CoreError::Banned(reason)) => {
                self.stop();
                let _ = self
                    .ui_tx
                    .send(SessionUiEvent::AccountBanned(reason.clone()));
                return Err(CoreError::Banned(reason));
            }
            Err(CoreError::HttpStatus {
                status: status @ (401 | 403),
                body,
            }) => match crate::net::client::classify_json_auth_http_error(status, &body) {
                Some(CoreError::Banned(reason)) => {
                    self.stop();
                    let _ = self
                        .ui_tx
                        .send(SessionUiEvent::AccountBanned(reason.clone()));
                    return Err(CoreError::Banned(reason));
                }
                Some(CoreError::Unauthorized) => {
                    self.stop();
                    let _ = self.ui_tx.send(SessionUiEvent::SessionRevoked);
                    return Err(CoreError::Unauthorized);
                }
                _ => return Err(CoreError::HttpStatus { status, body }),
            },
            Err(err) => return Err(err),
        };
        let count = payload.messages.len();
        let e2ee = self.current_e2ee();
        {
            let st = self.state.read();
            payload.messages = payload
                .messages
                .iter()
                .map(|m| decrypt_with_state_keys(&e2ee, &st, m))
                .collect();
        }
        let server_ts = payload.server_time;
        let sync_call_signals = std::mem::take(&mut payload.call_signals);
        let server_incoming_call = payload.incoming_call.clone().filter(|v| !v.is_null());
        let (effs, notices, msg_call_channels) = {
            let mut st = self.state.write();
            let brand_new_msgs: Vec<NexusMessage> = payload
                .messages
                .iter()
                .filter(|msg| !message_exists_in_state(&st, msg))
                .cloned()
                .collect();
            let effs = reduce(&mut st, CoreAction::ApplyBackgroundSync(payload));
            let msg_call_channels: Vec<(String, i64)> = brand_new_msgs
                .iter()
                .filter(|msg| msg.call_info.is_some())
                .map(|msg| (canonicalize_channel_id(&msg.channel_id), msg.timestamp))
                .filter(|(ch, _)| ch.starts_with("dm:"))
                .collect();
            let notices: Vec<IncomingMessageNotice> = brand_new_msgs
                .into_iter()
                .filter_map(|msg| {
                    let canon = canonicalize_channel_id(&msg.channel_id);
                    let own_read_ts = st
                        .current_user_id
                        .as_deref()
                        .and_then(|me| {
                            st.read_receipts
                                .get(&canon)
                                .and_then(|map| map.get(me).copied())
                        })
                        .unwrap_or(0);
                    build_incoming_message_notice(&st, &msg, own_read_ts)
                })
                .collect();
            (effs, notices, msg_call_channels)
        };
        if server_ts > 0 {
            let _ = self
                .store
                .set_meta(META_KEY_LAST_SYNC_MS, &server_ts.to_string());
        }
        self.apply_effects(effs).await;
        for (canon, msg_ts) in msg_call_channels {
            self.reconcile_call_history_message(&canon, msg_ts);
        }
        self.reconcile_sync_call_signals(sync_call_signals, server_incoming_call);
        let skip = notices.len().saturating_sub(3);
        for (idx, notice) in notices.into_iter().enumerate() {
            if self.mark_message_notified(&notice.message_id) && idx >= skip {
                let _ = self
                    .ui_tx
                    .send(SessionUiEvent::IncomingMessageNotification(Box::new(
                        notice,
                    )));
            }
        }
        self.notify_ui();
        Ok(count)
    }

    fn mark_message_notified(&self, message_id: &str) -> bool {
        let clean = message_id.trim();
        if clean.is_empty() || clean.starts_with("tmp_") {
            return false;
        }
        let mut guard = self.notified_message_ids.lock();
        if guard.iter().any(|existing| existing == clean) {
            return false;
        }
        if guard.len() >= 512 {
            guard.pop_front();
        }
        guard.push_back(clean.to_string());
        true
    }

    // --- Voice Channels & DM Call Signaling (100% compatible with server.js & LiveKit SFU) ---

    pub async fn prewarm_voice_connections(&self) {
        self.http.prewarm_voice_connections().await;
    }

    pub async fn fetch_livekit_token(&self, channel_id: &str) -> CoreResult<LivekitTokenResponse> {
        let started = Instant::now();
        let canon = canonicalize_channel_id(channel_id);
        let res = self.http.fetch_livekit_token(&canon).await;
        tracing::info!(
            target: "astra_voice_perf",
            stage = "fetch_livekit_token",
            channel_id = %canon,
            elapsed_ms = started.elapsed().as_millis() as u64,
            ok = res.is_ok(),
            "Session fetch_livekit_token completed"
        );
        res
    }

    pub async fn refresh_livekit_token(
        &self,
        channel_id: &str,
    ) -> CoreResult<LivekitTokenResponse> {
        let canon = canonicalize_channel_id(channel_id);
        self.http.refresh_livekit_token(&canon).await
    }

    pub fn clear_active_voice_channel(&self) {
        self.realtime.set_active_voice(false);
        self.active_voice_muted.store(false, Ordering::SeqCst);
        {
            let mut st = self.state.write();
            if st.active_voice_channel_id.is_some() || st.active_call_id.is_some() {
                reduce(&mut st, CoreAction::SetActiveVoiceChannel(None));
                reduce(&mut st, CoreAction::SetActiveCallId(None));
            }
        }
        self.notify_ui();
    }

    /// Unified local call/voice reset used across exit, failure, timeout, and shutdown paths so
    /// `incoming_call`, `outgoing_call`, and `active_voice_channel_id` never stay stuck in `astra-core`.
    pub fn reset_local_call_state(&self, channel_filter: Option<&str>) -> bool {
        let canon_filter = channel_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(canonicalize_channel_id);
        let mut changed = false;
        {
            let mut st = self.state.write();
            if st
                .incoming_call
                .as_ref()
                .is_some_and(|c| canon_filter.as_deref().is_none_or(|f| c.channel_id == f))
            {
                reduce(&mut st, CoreAction::SetIncomingCall(None));
                changed = true;
            }
            if st
                .outgoing_call
                .as_ref()
                .is_some_and(|c| canon_filter.as_deref().is_none_or(|f| c.channel_id == f))
            {
                reduce(&mut st, CoreAction::SetOutgoingCall(None));
                changed = true;
            }
            if st
                .active_voice_channel_id
                .as_deref()
                .is_some_and(|ch| canon_filter.as_deref().is_none_or(|f| ch == f))
            {
                self.realtime.set_active_voice(false);
                self.active_voice_muted.store(false, Ordering::SeqCst);
                reduce(&mut st, CoreAction::SetActiveVoiceChannel(None));
                reduce(&mut st, CoreAction::SetActiveCallId(None));
                changed = true;
            } else if canon_filter.is_none() {
                self.realtime.set_active_voice(false);
                self.active_voice_muted.store(false, Ordering::SeqCst);
                if st.active_call_id.is_some() {
                    reduce(&mut st, CoreAction::SetActiveCallId(None));
                    changed = true;
                }
            } else if st.active_call_id.is_some() && st.active_voice_channel_id.is_none() {
                reduce(&mut st, CoreAction::SetActiveCallId(None));
                changed = true;
            }
        }
        if changed {
            self.notify_ui();
        }
        changed
    }

    /// Purges expired incoming/outgoing call banners older than `max_age_ms` so missed cancel/end
    /// events cannot keep subsequent `start_dm_call` attempts blocked.
    pub fn purge_expired_ringing_calls(&self, now_ms: i64, max_age_ms: i64) -> bool {
        let mut changed = false;
        {
            let mut st = self.state.write();
            if st.incoming_call.as_ref().is_some_and(|c| {
                c.started_at > 0 && now_ms.saturating_sub(c.started_at) > max_age_ms
            }) {
                reduce(&mut st, CoreAction::SetIncomingCall(None));
                changed = true;
            }
            if st.outgoing_call.as_ref().is_some_and(|c| {
                c.started_at > 0 && now_ms.saturating_sub(c.started_at) > max_age_ms
            }) {
                reduce(&mut st, CoreAction::SetOutgoingCall(None));
                changed = true;
            }
        }
        if changed {
            self.notify_ui();
        }
        changed
    }

    fn has_processed_call_signal(&self, key: &str) -> bool {
        self.processed_call_signal_keys
            .lock()
            .iter()
            .any(|k| k == key)
    }

    fn mark_call_signal_processed(&self, key: &str) -> bool {
        let clean = key.trim();
        if clean.is_empty() {
            return false;
        }
        let mut guard = self.processed_call_signal_keys.lock();
        if guard.iter().any(|existing| existing == clean) {
            return false;
        }
        if guard.len() >= 256 {
            guard.pop_front();
        }
        guard.push_back(clean.to_string());
        true
    }

    fn reconcile_call_termination(
        &self,
        canon_ch: &str,
        sig_call_id: Option<&str>,
        reason: String,
    ) {
        let mut superseded = false;
        let mut matched_banner = false;
        {
            let mut st = self.state.write();
            if let Some(ref inc) = st.incoming_call
                && (canon_ch.is_empty() || inc.channel_id == canon_ch)
            {
                if let Some(cid) = sig_call_id
                    && !inc.call_id.is_empty()
                    && inc.call_id != cid
                {
                    superseded = true;
                } else {
                    reduce(&mut st, CoreAction::SetIncomingCall(None));
                    matched_banner = true;
                }
            }
            if let Some(ref out) = st.outgoing_call
                && (canon_ch.is_empty() || out.channel_id == canon_ch)
            {
                if let Some(cid) = sig_call_id
                    && !out.call_id.is_empty()
                    && out.call_id != cid
                {
                    superseded = true;
                } else {
                    reduce(&mut st, CoreAction::SetOutgoingCall(None));
                    matched_banner = true;
                }
            }
            if !superseded
                && !matched_banner
                && let (Some(cid), Some(active_cid)) = (sig_call_id, st.active_call_id.as_deref())
                && !active_cid.is_empty()
            {
                if active_cid != cid {
                    superseded = true;
                } else {
                    reduce(&mut st, CoreAction::SetActiveCallId(None));
                }
            }
            if !superseded {
                if !canon_ch.is_empty() && st.active_voice_channel_id.as_deref() == Some(canon_ch) {
                    self.realtime.set_active_voice(false);
                    self.active_voice_muted.store(false, Ordering::SeqCst);
                    reduce(&mut st, CoreAction::SetActiveVoiceChannel(None));
                    reduce(&mut st, CoreAction::SetActiveCallId(None));
                } else if matched_banner
                    && let Some(cid) = sig_call_id
                    && st.active_call_id.as_deref() == Some(cid)
                {
                    reduce(&mut st, CoreAction::SetActiveCallId(None));
                }
            }
        }
        if !superseded {
            let _ = self.ui_tx.send(SessionUiEvent::CallEnded {
                channel_id: canon_ch.to_string(),
                reason,
            });
            self.notify_ui();
        }
    }

    fn reconcile_call_history_message(&self, canon_ch: &str, msg_ts: i64) {
        if !canon_ch.starts_with("dm:") {
            return;
        }
        let mut cleared = false;
        {
            let mut st = self.state.write();
            if st.incoming_call.as_ref().is_some_and(|inc| {
                inc.channel_id == canon_ch && inc.started_at <= msg_ts.saturating_add(2_000)
            }) {
                reduce(&mut st, CoreAction::SetIncomingCall(None));
                cleared = true;
            }
            if st.outgoing_call.as_ref().is_some_and(|out| {
                out.channel_id == canon_ch && out.started_at <= msg_ts.saturating_add(2_000)
            }) {
                reduce(&mut st, CoreAction::SetOutgoingCall(None));
                cleared = true;
            }
        }
        if cleared {
            let _ = self.ui_tx.send(SessionUiEvent::CallEnded {
                channel_id: canon_ch.to_string(),
                reason: "Звонок завершён".into(),
            });
            self.notify_ui();
        }
    }

    fn parse_incoming_call_banner(&self, val: &Value, now_ms: i64) -> Option<DmCallBanner> {
        let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
        let canon_ch = canonicalize_channel_id(ch);
        if canon_ch.is_empty() {
            return None;
        }
        let caller_obj = val.get("caller");
        let caller_id = val
            .get("callerId")
            .or_else(|| caller_obj.and_then(|c| c.get("id")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let caller_name = val
            .get("callerName")
            .or_else(|| caller_obj.and_then(|c| c.get("displayName")))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Собеседник")
            .to_string();
        let call_id = val
            .get("callId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let with_video = val
            .get("withVideo")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let started_at = val
            .get("startedAt")
            .and_then(parse_utc_timestamp_value)
            .unwrap_or(now_ms);
        Some(DmCallBanner {
            call_id,
            channel_id: canon_ch,
            caller_id,
            caller_name,
            target_user_id: self.current_user.id.clone(),
            with_video,
            started_at,
            incoming: true,
        })
    }

    fn reconcile_sync_call_signals(
        &self,
        signals: Vec<SyncCallSignal>,
        server_incoming_call: Option<Value>,
    ) {
        let now_ms = unix_now_ms();
        for sig in signals {
            let canon = if sig.channel_id.trim().is_empty() {
                continue;
            } else {
                canonicalize_channel_id(&sig.channel_id)
            };
            let status = sig.status.trim().to_ascii_lowercase();
            if status.is_empty() {
                continue;
            }
            let call_id_opt = sig
                .call_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let sync_key = format!(
                "sync:{canon}:{status}:{}:{}",
                call_id_opt.unwrap_or(""),
                sig.at.unwrap_or(0)
            );
            if !self.mark_call_signal_processed(&sync_key) {
                continue;
            }
            match status.as_str() {
                "canceled" | "declined" | "ended" => {
                    if let Some(cid) = call_id_opt {
                        let ws_key = format!("call_done:{canon}:{cid}");
                        if self.has_processed_call_signal(&ws_key) {
                            continue;
                        }
                        self.mark_call_signal_processed(&ws_key);
                    }
                    let default_reason = match status.as_str() {
                        "declined" => "Звонок отклонён",
                        "canceled" => "Звонок отменён",
                        _ => "Звонок завершён",
                    };
                    let reason = sig
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_reason)
                        .to_string();
                    self.reconcile_call_termination(&canon, call_id_opt, reason);
                }
                "accepted" => {
                    if let Some(cid) = call_id_opt {
                        let ws_key = format!("call_acc:{canon}:{cid}");
                        if self.has_processed_call_signal(&ws_key) {
                            continue;
                        }
                    }
                    let glare_resolved = sig.glare_resolved.unwrap_or(false);
                    let should_emit = {
                        let mut st = self.state.write();
                        let matches_out = st.outgoing_call.as_ref().is_some_and(|out| {
                            out.channel_id == canon
                                && call_id_opt
                                    .is_none_or(|cid| out.call_id.is_empty() || out.call_id == cid)
                        });
                        let matches_glare_inc = glare_resolved
                            && st.incoming_call.as_ref().is_some_and(|inc| {
                                inc.channel_id == canon
                                    && call_id_opt.is_none_or(|cid| {
                                        inc.call_id.is_empty() || inc.call_id == cid
                                    })
                            });
                        if matches_out || matches_glare_inc {
                            let eff_cid = call_id_opt
                                .map(ToOwned::to_owned)
                                .or_else(|| {
                                    st.outgoing_call
                                        .as_ref()
                                        .filter(|o| o.channel_id == canon && !o.call_id.is_empty())
                                        .map(|o| o.call_id.clone())
                                })
                                .or_else(|| {
                                    st.incoming_call
                                        .as_ref()
                                        .filter(|i| i.channel_id == canon && !i.call_id.is_empty())
                                        .map(|i| i.call_id.clone())
                                });
                            if matches_out {
                                reduce(&mut st, CoreAction::SetOutgoingCall(None));
                            }
                            if matches_glare_inc {
                                reduce(&mut st, CoreAction::SetIncomingCall(None));
                            }
                            if eff_cid.is_some() {
                                reduce(&mut st, CoreAction::SetActiveCallId(eff_cid));
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if should_emit {
                        if let Some(cid) = call_id_opt {
                            self.mark_call_signal_processed(&format!("call_acc:{canon}:{cid}"));
                        }
                        let _ = self.ui_tx.send(SessionUiEvent::CallAccepted {
                            channel_id: canon,
                            with_video: sig.with_video.unwrap_or(false),
                        });
                        self.notify_ui();
                    }
                }
                _ => {}
            }
        }
        if let Some(inc_val) = server_incoming_call
            && let Some(banner) = self.parse_incoming_call_banner(&inc_val, now_ms)
        {
            self.purge_expired_ringing_calls(now_ms, CALL_RINGING_MAX_TTL_MS);
            let expired = banner.started_at > 0
                && now_ms.saturating_sub(banner.started_at) > CALL_RINGING_MAX_TTL_MS;
            let already_handled = !banner.call_id.is_empty()
                && (self.has_processed_call_signal(&format!(
                    "call_done:{}:{}",
                    banner.channel_id, banner.call_id
                )) || self.has_processed_call_signal(&format!(
                    "call_acc:{}:{}",
                    banner.channel_id, banner.call_id
                )));
            if !expired && !already_handled {
                let mut emit_banner: Option<DmCallBanner> = None;
                let mut cleared_stale_ch: Option<String> = None;
                {
                    let mut st = self.state.write();
                    let active_matches = !banner.call_id.is_empty()
                        && st.active_call_id.as_deref() == Some(banner.call_id.as_str());
                    if !active_matches
                        && st.active_voice_channel_id.is_none()
                        && st.outgoing_call.is_none()
                    {
                        let is_same = st.incoming_call.as_ref().is_some_and(|existing| {
                            (!banner.call_id.is_empty() && existing.call_id == banner.call_id)
                                || (existing.call_id.is_empty()
                                    && existing.channel_id == banner.channel_id
                                    && existing.caller_id == banner.caller_id)
                        });
                        if !is_same {
                            if let Some(ref prev) = st.incoming_call
                                && prev.channel_id != banner.channel_id
                            {
                                cleared_stale_ch = Some(prev.channel_id.clone());
                            }
                            reduce(&mut st, CoreAction::SetIncomingCall(Some(banner.clone())));
                            emit_banner = Some(banner);
                        }
                    }
                }
                if let Some(stale_ch) = cleared_stale_ch {
                    let _ = self.ui_tx.send(SessionUiEvent::CallEnded {
                        channel_id: stale_ch,
                        reason: "Звонок завершён".into(),
                    });
                }
                if let Some(new_banner) = emit_banner {
                    let _ = self
                        .ui_tx
                        .send(SessionUiEvent::IncomingCall(Box::new(new_banner)));
                    self.notify_ui();
                }
            }
        } else {
            let mut cleared_ch: Option<String> = None;
            {
                let mut st = self.state.write();
                if let Some(ref inc) = st.incoming_call
                    && now_ms.saturating_sub(inc.started_at) > 3_000
                {
                    cleared_ch = Some(inc.channel_id.clone());
                    reduce(&mut st, CoreAction::SetIncomingCall(None));
                }
            }
            if let Some(ch) = cleared_ch {
                let _ = self.ui_tx.send(SessionUiEvent::CallEnded {
                    channel_id: ch,
                    reason: "Звонок завершён".into(),
                });
                self.notify_ui();
            }
        }
    }

    pub async fn join_voice_signaling(
        &self,
        channel_id: &str,
        is_muted: bool,
        sfu: bool,
        has_camera: bool,
        has_screen: bool,
    ) {
        let canon = canonicalize_channel_id(channel_id);
        self.realtime.set_active_voice(true);
        self.active_voice_muted.store(is_muted, Ordering::SeqCst);
        {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::SetActiveVoiceChannel(Some(canon.clone())),
            );
        }
        let has_video = has_camera || has_screen;
        let realtime_connected = self.state.read().realtime_connected;
        let sig_started = Instant::now();
        let emit_ok = self
            .realtime
            .emit(ClientEvent::VoiceJoin(json!({
                "channelId": canon,
                "sfu": sfu,
                "isMuted": is_muted,
                "hasVideo": has_video,
                "hasCamera": has_camera,
                "hasScreen": has_screen,
                "token": self.token,
            })))
            .await
            .is_ok();
        tracing::info!(
            target: "astra_voice_perf",
            stage = "join_voice_signaling",
            channel_id = %canon,
            elapsed_ms = sig_started.elapsed().as_millis() as u64,
            emit_ok,
            realtime_connected,
            "Emitted Socket.IO voice:join signaling"
        );
        self.notify_ui();
    }

    pub async fn leave_voice_signaling(&self) {
        self.realtime.set_active_voice(false);
        self.active_voice_muted.store(false, Ordering::SeqCst);
        {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::SetActiveVoiceChannel(None));
        }
        let _ = self.realtime.emit(ClientEvent::VoiceLeave(json!({}))).await;
        self.notify_ui();
    }

    pub async fn shutdown_voice_and_calls(
        &self,
        active_room: Option<String>,
        dm_peer: Option<String>,
        outgoing: Option<DmCallBanner>,
        incoming: Option<DmCallBanner>,
    ) {
        self.realtime.set_active_voice(false);
        let tracked_voice = self.state.read().active_voice_channel_id.clone();
        let room_to_leave = active_room.or(tracked_voice);
        if let Some(ref room_id) = room_to_leave {
            self.leave_voice_signaling().await;
            if room_id.starts_with("dm:")
                && let Some(peer) = dm_peer
            {
                self.cancel_or_end_dm_call(room_id, &peer, false).await;
            }
        } else {
            self.clear_active_voice_channel();
        }
        if let Some(out) = outgoing {
            self.cancel_or_end_dm_call(&out.channel_id, &out.target_user_id, true)
                .await;
        }
        if let Some(inc) = incoming {
            self.decline_dm_call(&inc.channel_id, &inc.caller_id).await;
        }
        self.stop();
    }

    pub async fn emit_voice_mute_state(&self, is_muted: bool) {
        self.active_voice_muted.store(is_muted, Ordering::SeqCst);
        let _ = self
            .realtime
            .emit(ClientEvent::VoiceMuteState(json!({ "isMuted": is_muted })))
            .await;
    }

    pub async fn emit_voice_sfu_state(&self, sfu: bool) {
        let _ = self
            .realtime
            .emit(ClientEvent::VoiceSfuState(json!({ "sfu": sfu })))
            .await;
    }

    pub async fn emit_voice_video_state(&self, kind: &str, has_camera: bool, has_screen: bool) {
        let _ = self
            .realtime
            .emit(ClientEvent::VoiceVideoState(json!({
                "kind": kind,
                "hasVideo": has_camera || has_screen,
                "hasCamera": has_camera,
                "hasScreen": has_screen,
            })))
            .await;
    }

    pub async fn emit_voice_speaking(&self, is_speaking: bool) {
        let _ = self
            .realtime
            .emit(ClientEvent::VoiceSpeaking(
                json!({ "isSpeaking": is_speaking }),
            ))
            .await;
    }

    /// Starts an outgoing DM call via dual-path (`dm:call_start` ack -> fallback `POST /api/dm/call`).
    /// For audio calls `with_video` MUST be `false` so camera never auto-enables.
    pub async fn start_dm_call(
        &self,
        channel_id: &str,
        target_user_id: &str,
        with_video: bool,
    ) -> CoreResult<DmCallBanner> {
        let now = unix_now_ms();
        self.purge_expired_ringing_calls(now, CALL_RINGING_MAX_TTL_MS);
        let canon = canonicalize_channel_id(channel_id);
        let call_id = format!("call_{}", Uuid::new_v4().simple());
        let banner = DmCallBanner {
            call_id: call_id.clone(),
            channel_id: canon.clone(),
            caller_id: self.current_user.id.clone(),
            caller_name: self.current_user.effective_display_name().to_string(),
            target_user_id: target_user_id.to_string(),
            with_video,
            started_at: now,
            incoming: false,
        };
        {
            let mut st = self.state.write();
            if st.outgoing_call.is_some()
                || st.incoming_call.is_some()
                || st.active_voice_channel_id.is_some()
            {
                return Err(CoreError::InvalidArgument(
                    "Уже идёт активный звонок или вызов".into(),
                ));
            }
            reduce(&mut st, CoreAction::SetOutgoingCall(Some(banner.clone())));
        }
        self.notify_ui();

        let payload = json!({
            "channelId": canon,
            "targetUserId": target_user_id,
            "withVideo": with_video,
            "callId": call_id,
            "startedAt": now,
        });
        let sent = self
            .realtime
            .emit_with_ack(
                ClientEvent::DmCallStart(payload.clone()),
                Duration::from_secs(4),
            )
            .await;
        if sent.is_err()
            && let Err(err) = self.http.dm_call_http("start", &payload).await
        {
            let mut rolled_back = false;
            {
                let mut st = self.state.write();
                if st
                    .outgoing_call
                    .as_ref()
                    .is_some_and(|b| b.call_id == call_id)
                {
                    reduce(&mut st, CoreAction::SetOutgoingCall(None));
                    rolled_back = true;
                }
            }
            if rolled_back {
                self.notify_ui();
            }
            return Err(err);
        }
        Ok(banner)
    }

    pub async fn accept_dm_call(
        &self,
        channel_id: &str,
        target_user_id: &str,
        with_video: bool,
    ) -> CoreResult<()> {
        let canon = canonicalize_channel_id(channel_id);
        let accepted_call_id = {
            let mut st = self.state.write();
            let cid = st
                .incoming_call
                .as_ref()
                .filter(|c| c.channel_id == canon && !c.call_id.is_empty())
                .map(|c| c.call_id.clone());
            if st
                .incoming_call
                .as_ref()
                .is_some_and(|c| c.channel_id == canon)
            {
                reduce(&mut st, CoreAction::SetIncomingCall(None));
            }
            if st
                .outgoing_call
                .as_ref()
                .is_some_and(|c| c.channel_id == canon)
            {
                reduce(&mut st, CoreAction::SetOutgoingCall(None));
            }
            if cid.is_some() {
                reduce(&mut st, CoreAction::SetActiveCallId(cid.clone()));
            }
            cid
        };
        self.notify_ui();

        let mut payload = json!({
            "channelId": canon,
            "targetUserId": target_user_id,
            "withVideo": with_video,
        });
        if let (Some(cid), Some(obj)) = (&accepted_call_id, payload.as_object_mut()) {
            obj.insert("callId".to_string(), Value::String(cid.clone()));
        }
        let sent = self
            .realtime
            .emit_with_ack(
                ClientEvent::DmCallAccept(payload.clone()),
                Duration::from_secs(4),
            )
            .await;
        if sent.is_err()
            && let Err(err) = self.http.dm_call_http("accept", &payload).await
        {
            let call_gone = matches!(
                err,
                CoreError::HttpStatus {
                    status: 404 | 409 | 410,
                    ..
                }
            );
            self.reset_local_call_state(Some(&canon));
            if call_gone {
                let _ = self.ui_tx.send(SessionUiEvent::CallEnded {
                    channel_id: canon,
                    reason: "Вызов уже завершён".into(),
                });
            }
            return Err(err);
        }
        Ok(())
    }

    pub async fn decline_dm_call(&self, channel_id: &str, target_user_id: &str) {
        let canon = canonicalize_channel_id(channel_id);
        {
            let mut st = self.state.write();
            if st
                .incoming_call
                .as_ref()
                .is_some_and(|c| canon.is_empty() || c.channel_id == canon)
            {
                reduce(&mut st, CoreAction::SetIncomingCall(None));
            }
        }
        self.notify_ui();

        let payload = json!({
            "channelId": canon,
            "targetUserId": target_user_id,
        });
        if self
            .realtime
            .emit_with_ack(
                ClientEvent::DmCallDecline(payload.clone()),
                Duration::from_secs(3),
            )
            .await
            .is_err()
        {
            let _ = self.http.dm_call_http("decline", &payload).await;
        }
    }

    pub async fn cancel_or_end_dm_call(
        &self,
        channel_id: &str,
        target_user_id: &str,
        is_cancel: bool,
    ) {
        let canon = canonicalize_channel_id(channel_id);
        self.reset_local_call_state(Some(&canon));

        let payload = json!({
            "channelId": canon,
            "targetUserId": target_user_id,
        });
        let ev = if is_cancel {
            ClientEvent::DmCallCancel(payload.clone())
        } else {
            ClientEvent::DmCallEnd(payload.clone())
        };
        if self
            .realtime
            .emit_with_ack(ev, Duration::from_secs(3))
            .await
            .is_err()
        {
            let _ = self
                .http
                .dm_call_http(if is_cancel { "cancel" } else { "end" }, &payload)
                .await;
        }
    }

    pub async fn confirm_dm_call_connected(&self, channel_id: &str, target_user_id: &str) {
        let canon = canonicalize_channel_id(channel_id);
        if canon.is_empty() || target_user_id.trim().is_empty() {
            return;
        }
        let payload = json!({
            "channelId": canon,
            "targetUserId": target_user_id,
        });
        if self
            .realtime
            .emit_with_ack(
                ClientEvent::DmCallConnected(payload.clone()),
                Duration::from_secs(3),
            )
            .await
            .is_err()
        {
            let _ = self.http.dm_call_http("connected", &payload).await;
        }
    }

    fn should_encrypt_channel(&self, canon_channel_id: &str) -> bool {
        if !canon_channel_id.starts_with("dm:") {
            return false;
        }
        let st = self.state.read();
        st.dm_peer_for_channel(canon_channel_id)
            .and_then(|u| u.e2ee_public_key.as_deref())
            .is_some_and(|k| parse_p256_public_key(k).is_ok())
    }

    async fn run_realtime_consumer(
        self,
        mut rx: broadcast::Receiver<RealtimeNotification>,
        mut stop_rx: oneshot::Receiver<()>,
    ) {
        let mut has_connected_once = false;
        let mut consecutive_rt_drops = 0usize;
        let mut last_rt_origin = self.http.active_origin();

        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                notif = rx.recv() => {
                    match notif {
                        Ok(RealtimeNotification::StatusChanged(status)) => {
                            let cur_origin = self.http.active_origin();
                            if !cur_origin.eq_ignore_ascii_case(&last_rt_origin) {
                                last_rt_origin = cur_origin.clone();
                                consecutive_rt_drops = 0;
                            }
                            match status {
                                RealtimeStatus::Connected { transport, .. } => {
                                    consecutive_rt_drops = 0;
                                    self.http.record_origin_success(&cur_origin);
                                    let is_reconnect = has_connected_once;
                                    has_connected_once = true;
                                    {
                                        let mut st = self.state.write();
                                        reduce(&mut st, CoreAction::SetRealtimeConnection {
                                            connected: true,
                                            transport: transport.to_string(),
                                        });
                                    }
                                    self.emit_user_login_and_presence().await;
                                    self.notify_ui();
                                    if is_reconnect {
                                        self.spawn_background_delta_sync();
                                    }
                                    self.outbox_notify.notify_one();
                                }
                                RealtimeStatus::Connecting => {
                                    let mut st = self.state.write();
                                    reduce(&mut st, CoreAction::SetRealtimeConnection {
                                        connected: false,
                                        transport: "connecting".into(),
                                    });
                                    drop(st);
                                    self.notify_ui();
                                }
                                RealtimeStatus::Reconnecting { reason } => {
                                    {
                                        let mut st = self.state.write();
                                        reduce(&mut st, CoreAction::SetRealtimeConnection {
                                            connected: false,
                                            transport: format!("reconnecting ({reason})"),
                                        });
                                    }
                                    self.notify_ui();

                                    consecutive_rt_drops += 1;
                                    let http_count = self.http.record_origin_failure(&cur_origin);
                                    if consecutive_rt_drops >= 3 || http_count >= 3 {
                                        consecutive_rt_drops = 0;
                                        if let Some(handle) = self
                                            .rt_handle
                                            .lock()
                                            .clone()
                                            .or_else(|| tokio::runtime::Handle::try_current().ok())
                                        {
                                            let http_c = self.http.clone();
                                            handle.spawn(async move {
                                                let _ = http_c.try_auto_failover().await;
                                            });
                                        }
                                    }
                                }
                                RealtimeStatus::Disconnected => {
                                    let mut st = self.state.write();
                                    reduce(&mut st, CoreAction::SetRealtimeConnection {
                                        connected: false,
                                        transport: "disconnected".into(),
                                    });
                                    drop(st);
                                    self.notify_ui();
                                }
                            }
                        }
                        Ok(RealtimeNotification::Event(ev)) => {
                            self.handle_server_event(ev).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            self.spawn_background_delta_sync();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    async fn emit_user_login_and_presence(&self) {
        let u = self
            .state
            .read()
            .current_user
            .clone()
            .unwrap_or_else(|| self.current_user.clone());
        let _ = self
            .realtime
            .emit(ClientEvent::UserLogin(json!({
                "id": u.id,
                "username": u.username,
                "displayName": u.effective_display_name(),
                "avatar": u.avatar,
                "customAvatarUrl": u.custom_avatar_url,
                "role": u.role,
                "token": self.token,
                "isBanned": u.is_banned,
                "createdAt": u.created_at,
            })))
            .await;

        let active_ch = self.state.read().active_channel_id.clone();
        let _ = self
            .realtime
            .emit(ClientEvent::ClientPresenceState(json!({
                "visible": true,
                "channelId": active_ch,
                "activeChannelId": active_ch,
            })))
            .await;

        // Re-join voice room signaling automatically after reconnect
        let active_voice = self.state.read().active_voice_channel_id.clone();
        if let Some(voice_ch) = active_voice {
            let is_muted = self.active_voice_muted.load(Ordering::Acquire);
            let _ = self
                .realtime
                .emit(ClientEvent::VoiceJoin(json!({
                    "channelId": voice_ch,
                    "sfu": true,
                    "isMuted": is_muted,
                    "hasVideo": false,
                    "hasCamera": false,
                    "hasScreen": false,
                    "token": self.token,
                })))
                .await;
        }
    }

    async fn handle_server_event(&self, ev: ServerEvent) {
        let now = unix_now_ms();
        match ev {
            ServerEvent::AuthSessionRevoked(_) => {
                let _ = self.ui_tx.send(SessionUiEvent::SessionRevoked);
            }
            ServerEvent::AuthBanned(v) => {
                let reason = v
                    .get("reason")
                    .or_else(|| v.get("error"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("Ваш аккаунт заблокирован")
                    .to_string();
                let _ = self.ui_tx.send(SessionUiEvent::AccountBanned(reason));
            }
            ServerEvent::AdminUserDeleted(val) => {
                let deleted_id = val
                    .as_str()
                    .or_else(|| {
                        val.get("userId")
                            .or_else(|| val.get("deletedUserId"))
                            .or_else(|| val.get("id"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .unwrap_or("");
                if deleted_id.is_empty() {
                    return;
                }
                if deleted_id == self.current_user.id {
                    let reason = val
                        .get("reason")
                        .or_else(|| val.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(
                            "Ваш аккаунт был удалён администратором. Вы можете зарегистрироваться заново.",
                        )
                        .to_string();
                    self.stop();
                    let _ = self.ui_tx.send(SessionUiEvent::AccountDeleted(reason));
                } else {
                    let deleted_owned = deleted_id.to_string();
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::RemoveUser {
                                user_id: deleted_owned.clone(),
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    let _ = self.ui_tx.send(SessionUiEvent::UserDeleted(deleted_owned));
                    self.notify_ui();
                }
            }
            ServerEvent::ChatMessage(val) => {
                if let Ok(raw_msg) = serde_json::from_value::<NexusMessage>(val) {
                    let norm = raw_msg.normalize();
                    let e2ee = self.current_e2ee();
                    let dec = {
                        let st = self.state.read();
                        decrypt_with_state_keys(&e2ee, &st, &norm)
                    };
                    let canon = canonicalize_channel_id(&dec.channel_id);
                    let msg_for_notice = dec.clone();
                    let is_call_history_msg = dec.call_info.is_some();
                    let msg_ts = dec.timestamp;
                    let (effs, notice_opt) = {
                        let mut st = self.state.write();
                        let already_exists = message_exists_in_state(&st, &msg_for_notice);
                        let own_read_ts = st
                            .current_user_id
                            .as_deref()
                            .and_then(|me| {
                                st.read_receipts
                                    .get(&canon)
                                    .and_then(|map| map.get(me).copied())
                            })
                            .unwrap_or(0);
                        let effs = reduce(&mut st, CoreAction::ReceiveMessage(dec));
                        let notice = if !already_exists {
                            build_incoming_message_notice(&st, &msg_for_notice, own_read_ts)
                        } else {
                            None
                        };
                        (effs, notice)
                    };
                    self.apply_effects(effs).await;
                    if is_call_history_msg {
                        self.reconcile_call_history_message(&canon, msg_ts);
                    }
                    if let Some(notice) = notice_opt
                        && self.mark_message_notified(&notice.message_id)
                    {
                        let _ =
                            self.ui_tx
                                .send(SessionUiEvent::IncomingMessageNotification(Box::new(
                                    notice,
                                )));
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ChatEditMessage(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = val
                    .get("messageId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let edited = val
                    .get("newText")
                    .or_else(|| val.get("editedText"))
                    .or_else(|| val.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let edited_at = val
                    .get("editedAt")
                    .and_then(parse_utc_timestamp_value)
                    .unwrap_or(now);
                let e2ee_opt: Option<E2eeEnvelope> = val
                    .get("e2ee")
                    .filter(|v| !v.is_null())
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                if !mid.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        let (dec_text, dec_meta, dec_atts) = if let Some(ref env) = e2ee_opt {
                            let canon_ch = if !ch.trim().is_empty() {
                                Some(canonicalize_channel_id(ch))
                            } else {
                                None
                            };
                            let existing = canon_ch
                                .as_deref()
                                .and_then(|cid| st.messages_by_channel.get(cid))
                                .and_then(|list| list.iter().find(|m| m.id == mid))
                                .or_else(|| {
                                    st.messages_by_channel
                                        .values()
                                        .flat_map(|list| list.iter())
                                        .find(|m| m.id == mid)
                                })
                                .cloned();
                            if let Some(mut probe) = existing {
                                probe.text = edited.to_string();
                                probe.edited_text = Some(edited.to_string());
                                probe.edited_at = Some(edited_at);
                                probe.e2ee = Some(env.clone());
                                probe.decrypted_text = None;
                                let e2ee = self.current_e2ee();
                                let dec = decrypt_with_state_keys(&e2ee, &st, &probe);
                                (dec.decrypted_text, dec.e2ee_att_meta, dec.attachments)
                            } else {
                                (None, None, None)
                            }
                        } else {
                            (None, None, None)
                        };
                        reduce(
                            &mut st,
                            CoreAction::ApplyMessageEdited {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                                edited_text: edited.to_string(),
                                edited_at,
                                e2ee: e2ee_opt,
                                decrypted_text: dec_text,
                                e2ee_att_meta: dec_meta,
                                attachments: dec_atts,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatMessageDeleted(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = val
                    .as_str()
                    .or_else(|| {
                        val.get("messageId")
                            .or_else(|| val.get("id"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("");
                if !mid.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::DeleteMessage {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatMessagesBulkDeleted(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let ids: Vec<String> = val
                    .get("messageIds")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if !ids.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::BulkDeleteMessages {
                                channel_id: ch.to_string(),
                                message_ids: ids,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatChannelCleared(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                if !ch.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ClearChannel {
                                channel_id: ch.to_string(),
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatReaction(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let mid = val.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                if !mid.is_empty() {
                    if let Some(r_val) = val.get("reactions").cloned()
                        && let Ok(reactions) =
                            serde_json::from_value::<HashMap<String, Vec<String>>>(r_val)
                        && let Some(channel_id) = ch
                    {
                        let effs = {
                            let mut st = self.state.write();
                            reduce(
                                &mut st,
                                CoreAction::ApplyReactionUpdated {
                                    channel_id,
                                    message_id: mid.to_string(),
                                    reactions,
                                },
                            )
                        };
                        self.apply_effects(effs).await;
                        self.notify_ui();
                    } else if let Some(emoji) = val.get("emoji").and_then(|v| v.as_str())
                        && let Some(uid) = val.get("userId").and_then(|v| v.as_str())
                        && !emoji.is_empty()
                        && !uid.is_empty()
                    {
                        let added = val.get("added").and_then(|v| v.as_bool()).unwrap_or(true);
                        let effs = {
                            let mut st = self.state.write();
                            reduce(
                                &mut st,
                                CoreAction::ApplyReactionDelta {
                                    channel_id: ch,
                                    message_id: mid.to_string(),
                                    emoji: emoji.to_string(),
                                    user_id: uid.to_string(),
                                    added,
                                },
                            )
                        };
                        self.apply_effects(effs).await;
                        self.notify_ui();
                    }
                }
            }
            ServerEvent::ChatPinMessage(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = val
                    .get("messageId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let pinned = val.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
                if !ch.is_empty() && !mid.is_empty() {
                    let pin = if pinned {
                        Some(PinnedMessageRecord {
                            id: mid.to_string(),
                            channel_id: canonicalize_channel_id(ch),
                            author_name: val
                                .get("authorName")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Участник")
                                .to_string(),
                            preview_text: val
                                .get("previewText")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            timestamp: val
                                .get("timestamp")
                                .and_then(parse_utc_timestamp_value)
                                .unwrap_or(now),
                            pinned_at: val
                                .get("pinnedAt")
                                .and_then(parse_utc_timestamp_value)
                                .or(Some(now)),
                        })
                    } else {
                        None
                    };
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyPinMessage {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                                pinned,
                                pin,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ChatPollUpdated(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let mid = val.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                if !mid.is_empty()
                    && let Some(p_val) = val.get("poll").cloned()
                    && let Ok(poll) = serde_json::from_value::<NexusPoll>(p_val)
                {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyPollUpdated {
                                channel_id: ch,
                                message_id: mid.to_string(),
                                poll,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatGameUpdated(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let mid = val.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                if !mid.is_empty()
                    && let Some(g_val) = val.get("game").cloned()
                    && let Ok(game) = serde_json::from_value::<TicTacToeGame>(g_val)
                {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyGameUpdated {
                                channel_id: ch,
                                message_id: mid.to_string(),
                                game,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatViewOnceConsumed(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = val.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let by = val
                    .get("viewOnceConsumedBy")
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
                if !mid.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::MarkViewOnceConsumed {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                                consumed_by: by,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatTyping(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                let name = val
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !ch.is_empty() && !uid.is_empty() {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyTypingEvent {
                                channel_id: ch.to_string(),
                                user_id: uid.to_string(),
                                display_name: name.to_string(),
                                now_ms: now,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ChatRead(val) => {
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                let ts = val
                    .get("timestamp")
                    .and_then(parse_utc_timestamp_value)
                    .unwrap_or(now);
                if !ch.is_empty() && !uid.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::UpdateReadReceipt {
                                channel_id: ch.to_string(),
                                user_id: uid.to_string(),
                                timestamp_ms: ts,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::UsersOnline(val) => {
                let mut ids = Vec::new();
                let mut hydrated_users = Vec::new();
                if let Value::Array(arr) = val {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let clean = s.trim();
                            if !clean.is_empty() {
                                ids.push(clean.to_string());
                            }
                            continue;
                        }
                        if let Some(obj_id) = item
                            .get("id")
                            .or_else(|| item.get("userId"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            ids.push(obj_id.to_string());
                        }
                        if item.is_object()
                            && let Ok(user) = serde_json::from_value::<NexusUser>(item)
                            && !user.id.trim().is_empty()
                        {
                            hydrated_users.push(user);
                        }
                    }
                }
                {
                    let mut st = self.state.write();
                    for u in hydrated_users {
                        reduce(&mut st, CoreAction::MergePartialUser(u));
                    }
                    reduce(&mut st, CoreAction::SetOnlineUsers(ids));
                }
                self.notify_ui();
            }
            ServerEvent::UserPresence(val) => {
                let uid = val
                    .get("userId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !uid.is_empty() {
                    let online = val
                        .get("online")
                        .or_else(|| val.get("isOnline"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let last_seen = val.get("lastSeen").and_then(parse_utc_timestamp_value);
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyUserPresence {
                                user_id: uid.to_string(),
                                online,
                                last_seen,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::UserCustomMeta(val) => {
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                if !uid.is_empty()
                    && let Ok(meta) = serde_json::from_value::<UserCustomMeta>(val.clone())
                {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyUserCustomMeta {
                                user_id: uid.to_string(),
                                meta,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ServerCreated(val) | ServerEvent::ServerUpdated(val) => {
                let srv_val = val.get("server").cloned().unwrap_or(val);
                if let Ok(srv) = serde_json::from_value::<NexusServer>(srv_val)
                    && !srv.id.trim().is_empty()
                {
                    self.apply_upserted_server(srv, false).await;
                }
            }
            ServerEvent::ServerDeleted(val) => {
                let srv_id = val
                    .get("serverId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !srv_id.is_empty() {
                    let ch_ids = val
                        .get("channelIds")
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                        .unwrap_or_default();
                    let _ = self.store.delete_server(&srv_id);
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::RemoveServer {
                                server_id: srv_id,
                                channel_ids: ch_ids,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ServerMemberJoined(val) => {
                let srv_id = val
                    .get("serverId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mem_val = val.get("member").cloned().unwrap_or(val);
                if !srv_id.is_empty()
                    && let Ok(member) = serde_json::from_value::<ServerMember>(mem_val)
                    && !member.user_id.trim().is_empty()
                {
                    let updated_srv = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyServerMemberJoined {
                                server_id: srv_id.clone(),
                                member: Box::new(member),
                            },
                        );
                        st.server_by_id(&srv_id).cloned()
                    };
                    if let Some(ref srv) = updated_srv {
                        let _ = self.store.upsert_server(srv);
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ServerMemberLeft(val) => {
                let srv_id = val
                    .get("serverId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let uid = val
                    .get("userId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !srv_id.is_empty() && !uid.is_empty() {
                    if uid == self.current_user.id {
                        let _ = self.store.delete_server(&srv_id);
                        let effs = {
                            let mut st = self.state.write();
                            reduce(
                                &mut st,
                                CoreAction::RemoveServer {
                                    server_id: srv_id,
                                    channel_ids: Vec::new(),
                                },
                            )
                        };
                        self.apply_effects(effs).await;
                    } else {
                        let updated_srv = {
                            let mut st = self.state.write();
                            reduce(
                                &mut st,
                                CoreAction::ApplyServerMemberLeft {
                                    server_id: srv_id.clone(),
                                    user_id: uid,
                                },
                            );
                            st.server_by_id(&srv_id).cloned()
                        };
                        if let Some(ref srv) = updated_srv {
                            let _ = self.store.upsert_server(srv);
                        }
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::RoleUpdated(val) => {
                let srv_id = val
                    .get("serverId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !srv_id.is_empty() {
                    let roles = val
                        .get("roles")
                        .and_then(|v| serde_json::from_value::<Vec<ServerRole>>(v.clone()).ok())
                        .unwrap_or_default();
                    let member_roles = val.get("userId").and_then(|v| v.as_str()).and_then(|uid| {
                        val.get("roleIds")
                            .and_then(|r| serde_json::from_value::<Vec<String>>(r.clone()).ok())
                            .map(|rids| (uid.to_string(), rids))
                    });
                    let updated_srv = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyServerRolesUpdated {
                                server_id: srv_id.clone(),
                                roles,
                                member_roles,
                            },
                        );
                        st.server_by_id(&srv_id).cloned()
                    };
                    if let Some(ref srv) = updated_srv {
                        let _ = self.store.upsert_server(srv);
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ChannelCreated(val)
            | ServerEvent::ChannelUpdated(val)
            | ServerEvent::GroupUpdated(val) => {
                let ch_val = val
                    .get("channel")
                    .or_else(|| val.get("group"))
                    .cloned()
                    .unwrap_or(val);
                if let Ok(ch) = serde_json::from_value::<NexusChannel>(ch_val) {
                    let _ = self.store.upsert_channels(std::slice::from_ref(&ch));
                    let updated_srv = {
                        let mut st = self.state.write();
                        let sid = ch.server_id.clone();
                        reduce(&mut st, CoreAction::ApplyChannelCreated(ch));
                        sid.and_then(|id| st.server_by_id(&id).cloned())
                    };
                    if let Some(ref srv) = updated_srv {
                        let _ = self.store.upsert_server(srv);
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::ChannelDeleted(val) => {
                let ch = val
                    .get("channelId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !ch.is_empty() {
                    let srv_id_opt = val
                        .get("serverId")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    let (effs, updated_srv) = {
                        let mut st = self.state.write();
                        let effs = reduce(
                            &mut st,
                            CoreAction::ApplyChannelDeleted {
                                channel_id: ch.to_string(),
                            },
                        );
                        let srv = srv_id_opt.and_then(|id| st.server_by_id(&id).cloned());
                        (effs, srv)
                    };
                    if let Some(ref srv) = updated_srv {
                        let _ = self.store.upsert_server(srv);
                    }
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::ChatError(val) => {
                if let Some(msg) = val
                    .get("message")
                    .or_else(|| val.get("error"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let _ = self.ui_tx.send(SessionUiEvent::Notice(msg.to_string()));
                }
            }
            ServerEvent::VoiceAuthRequired(_) => {
                self.emit_user_login_and_presence().await;
            }
            ServerEvent::VoiceStateUpdate(val) => {
                if let Some(obj) = val.as_object() {
                    let mut map: HashMap<String, Vec<VoicePeerState>> = HashMap::new();
                    for (ch_id, peers_val) in obj {
                        if let Ok(peers) =
                            serde_json::from_value::<Vec<VoicePeerState>>(peers_val.clone())
                        {
                            map.insert(ch_id.clone(), peers);
                        }
                    }
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::ApplyVoiceStateUpdate(map));
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoicePeerJoined(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.state.read().active_voice_channel_id.clone())
                    .unwrap_or_default();
                let peer_val = val.get("user").cloned().unwrap_or(val);
                if !ch.is_empty()
                    && let Ok(peer) = serde_json::from_value::<VoicePeerState>(peer_val)
                    && !peer.user_id.is_empty()
                {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyVoicePeerJoined {
                                channel_id: ch,
                                peer,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoicePeerLeft(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.state.read().active_voice_channel_id.clone())
                    .unwrap_or_default();
                let uid = val
                    .get("userId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let sock = val
                    .get("socketId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                if !ch.is_empty() {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyVoicePeerLeft {
                                channel_id: ch,
                                user_id: uid,
                                socket_id: sock,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoiceMuteState(val) => {
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                let muted = val
                    .get("isMuted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !uid.is_empty() {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyVoicePeerMute {
                                user_id: uid.to_string(),
                                is_muted: muted,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoiceVideoState(val) => {
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                if !uid.is_empty() {
                    let has_camera = val
                        .get("hasCamera")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let has_screen = val
                        .get("hasScreen")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let has_video = val
                        .get("hasVideo")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(has_camera || has_screen);
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyVoicePeerVideo {
                                user_id: uid.to_string(),
                                has_video,
                                has_camera,
                                has_screen,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoiceSpeaking(val) => {
                let uid = val.get("userId").and_then(|v| v.as_str()).unwrap_or("");
                let speaking = val
                    .get("isSpeaking")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !uid.is_empty() {
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyVoicePeerSpeaking {
                                user_id: uid.to_string(),
                                is_speaking: speaking,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::VoiceKicked(val) => {
                self.realtime.set_active_voice(false);
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.state.read().active_voice_channel_id.clone())
                    .unwrap_or_default();
                {
                    let mut st = self.state.write();
                    reduce(&mut st, CoreAction::SetActiveVoiceChannel(None));
                }
                let _ = self
                    .ui_tx
                    .send(SessionUiEvent::VoiceKicked { channel_id: ch });
                self.notify_ui();
            }
            ServerEvent::DmIncomingCall(val) => {
                if let Some(banner) = self.parse_incoming_call_banner(&val, now) {
                    self.purge_expired_ringing_calls(now, CALL_RINGING_MAX_TTL_MS);
                    let (is_duplicate, is_busy) = {
                        let st = self.state.read();
                        let dup = st.incoming_call.as_ref().is_some_and(|existing| {
                            (!banner.call_id.is_empty() && existing.call_id == banner.call_id)
                                || (existing.channel_id == banner.channel_id
                                    && existing.caller_id == banner.caller_id)
                        });
                        let busy = !dup
                            && (st.active_voice_channel_id.is_some()
                                || st.outgoing_call.is_some()
                                || st.incoming_call.is_some());
                        (dup, busy)
                    };
                    if is_duplicate {
                        return;
                    }
                    if is_busy {
                        let busy_engine = self.clone();
                        let busy_ch = banner.channel_id;
                        let busy_caller = banner.caller_id;
                        tokio::spawn(async move {
                            let payload = json!({
                                "channelId": busy_ch,
                                "targetUserId": busy_caller,
                                "reason": "busy",
                            });
                            if busy_engine
                                .realtime
                                .emit_with_ack(
                                    ClientEvent::DmCallDecline(payload.clone()),
                                    Duration::from_secs(3),
                                )
                                .await
                                .is_err()
                            {
                                let _ = busy_engine.http.dm_call_http("decline", &payload).await;
                            }
                        });
                        return;
                    }
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::SetIncomingCall(Some(banner.clone())));
                    }
                    let _ = self
                        .ui_tx
                        .send(SessionUiEvent::IncomingCall(Box::new(banner)));
                    self.notify_ui();
                }
            }
            ServerEvent::DmCallAccepted(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let canon_ch = canonicalize_channel_id(&ch);
                if canon_ch.is_empty() {
                    return;
                }
                let with_video = val
                    .get("withVideo")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let glare_resolved = val
                    .get("glareResolved")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let sig_call_id = val
                    .get("callId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let should_emit = {
                    let mut st = self.state.write();
                    let matches_out = st.outgoing_call.as_ref().is_some_and(|out| {
                        out.channel_id == canon_ch
                            && sig_call_id
                                .is_none_or(|cid| out.call_id.is_empty() || out.call_id == cid)
                    });
                    let matches_glare_inc = glare_resolved
                        && st.incoming_call.as_ref().is_some_and(|inc| {
                            inc.channel_id == canon_ch
                                && sig_call_id
                                    .is_none_or(|cid| inc.call_id.is_empty() || inc.call_id == cid)
                        });
                    if matches_out || matches_glare_inc {
                        let eff_cid = sig_call_id
                            .map(ToOwned::to_owned)
                            .or_else(|| {
                                st.outgoing_call
                                    .as_ref()
                                    .filter(|o| o.channel_id == canon_ch && !o.call_id.is_empty())
                                    .map(|o| o.call_id.clone())
                            })
                            .or_else(|| {
                                st.incoming_call
                                    .as_ref()
                                    .filter(|i| i.channel_id == canon_ch && !i.call_id.is_empty())
                                    .map(|i| i.call_id.clone())
                            });
                        if matches_out {
                            reduce(&mut st, CoreAction::SetOutgoingCall(None));
                        }
                        if matches_glare_inc {
                            reduce(&mut st, CoreAction::SetIncomingCall(None));
                        }
                        if eff_cid.is_some() {
                            reduce(&mut st, CoreAction::SetActiveCallId(eff_cid));
                        }
                        true
                    } else {
                        false
                    }
                };
                if should_emit {
                    if let Some(cid) = sig_call_id {
                        self.mark_call_signal_processed(&format!("call_acc:{canon_ch}:{cid}"));
                    }
                    let _ = self.ui_tx.send(SessionUiEvent::CallAccepted {
                        channel_id: canon_ch,
                        with_video,
                    });
                    self.notify_ui();
                }
            }
            ServerEvent::DmCallDeclined(val)
            | ServerEvent::DmCallCanceled(val)
            | ServerEvent::DmCallEnded(val) => {
                let ch = val
                    .get("channelId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let canon_ch = if ch.trim().is_empty() {
                    String::new()
                } else {
                    canonicalize_channel_id(&ch)
                };
                let sig_call_id = val
                    .get("callId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let reason = val
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Звонок завершён")
                    .to_string();
                if !canon_ch.is_empty()
                    && let Some(ref cid) = sig_call_id
                {
                    self.mark_call_signal_processed(&format!("call_done:{canon_ch}:{cid}"));
                }
                self.reconcile_call_termination(&canon_ch, sig_call_id.as_deref(), reason);
            }
            ServerEvent::StickersUpdated(_) | ServerEvent::StickersPackAdded(_) => {
                let _ = self.ui_tx.send(SessionUiEvent::StickersInvalidated);
            }
            ServerEvent::FriendsUpdated(_) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let eng = self.clone();
                    handle.spawn(async move {
                        let _ = eng.refresh_friends().await;
                    });
                }
            }
            ServerEvent::FriendAccepted(val) => {
                let user_id = val
                    .get("userId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let friend = val
                    .get("friend")
                    .and_then(|v| serde_json::from_value::<NexusUser>(v.clone()).ok());
                if !user_id.is_empty() || friend.is_some() {
                    let uid = if !user_id.is_empty() {
                        user_id
                    } else {
                        friend.as_ref().map(|u| u.id.clone()).unwrap_or_default()
                    };
                    let friend_label = friend
                        .as_ref()
                        .map(|u| u.effective_display_name().to_string());
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyFriendAccepted {
                                user_id: uid,
                                friend,
                            },
                        );
                    }
                    if let Some(lbl) = friend_label {
                        let _ = self.ui_tx.send(SessionUiEvent::Notice(format!(
                            "👥 Вы и {lbl} теперь друзья!"
                        )));
                    }
                    self.notify_ui();
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let eng = self.clone();
                    handle.spawn(async move {
                        let _ = eng.refresh_friends().await;
                    });
                }
            }
            ServerEvent::FriendRemoved(val) => {
                let user_id = val
                    .get("userId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !user_id.is_empty() {
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::ApplyFriendRemoved { user_id });
                    }
                    self.notify_ui();
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let eng = self.clone();
                    handle.spawn(async move {
                        let _ = eng.refresh_friends().await;
                    });
                }
            }
            ServerEvent::FriendPresence(val) => {
                let user_id = val
                    .get("userId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !user_id.is_empty() {
                    let online = val.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
                    let last_seen = val.get("lastSeen").and_then(parse_utc_timestamp_value);
                    let status_emoji = val
                        .get("statusEmoji")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    let status_text = val
                        .get("statusText")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    let activity = val
                        .get("activity")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyFriendPresence {
                                user_id,
                                online,
                                last_seen,
                                status_emoji,
                                status_text,
                                activity,
                            },
                        );
                    }
                    self.notify_ui();
                }
            }
            ServerEvent::FeedbackUpdated(val) => {
                if let Some(ticket) = parse_feedback_updated_payload(val) {
                    let _ = self
                        .ui_tx
                        .send(SessionUiEvent::FeedbackUpdated(Box::new(ticket)));
                } else {
                    let _ = self.ui_tx.send(SessionUiEvent::FeedbackRefreshRequested);
                }
            }
            ServerEvent::FeedbackDeleted(val) => {
                if let Some(ticket_id) = parse_feedback_deleted_id(val) {
                    let _ = self.ui_tx.send(SessionUiEvent::FeedbackDeleted(ticket_id));
                } else {
                    let _ = self.ui_tx.send(SessionUiEvent::FeedbackRefreshRequested);
                }
            }
            ServerEvent::FriendsRequestReceived(val) | ServerEvent::FriendRequest(val) => {
                if let Ok(req) = serde_json::from_value::<FriendRequestItem>(val)
                    && (!req.id.trim().is_empty() || req.from_user.is_some())
                {
                    let from_id = req
                        .from_user
                        .as_ref()
                        .map(|u| u.id.clone())
                        .unwrap_or_else(|| req.user_id.clone());
                    let already_known = {
                        let st = self.state.read();
                        (!from_id.is_empty()
                            && st.friends_state.incoming_request_from(&from_id).is_some())
                            || st
                                .friends_state
                                .incoming_requests
                                .iter()
                                .any(|r| r.id == req.id)
                    };
                    let sender_label = req
                        .from_user
                        .as_ref()
                        .map(|u| {
                            let disp = u.effective_display_name();
                            if u.username.trim().is_empty() {
                                disp.to_string()
                            } else {
                                format!("{disp} (@{})", u.username.trim())
                            }
                        })
                        .unwrap_or_else(|| "Пользователь".to_string());
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::ApplyIncomingFriendRequest(req));
                    }
                    if !already_known {
                        let _ = self.ui_tx.send(SessionUiEvent::Notice(format!(
                            "👥 Новая заявка в друзья от {sender_label}"
                        )));
                    }
                    self.notify_ui();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let eng = self.clone();
                        handle.spawn(async move {
                            let _ = eng.refresh_friends().await;
                        });
                    }
                }
            }
            ServerEvent::UserFavoriteGifs(val) => {
                let parsed: Option<Vec<GifItem>> = val
                    .get("gifs")
                    .and_then(|v| serde_json::from_value::<Vec<GifItem>>(v.clone()).ok())
                    .or_else(|| serde_json::from_value::<Vec<GifItem>>(val).ok());
                if let Some(gifs) = parsed {
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::SetFavoriteGifs(gifs));
                    }
                    self.notify_ui();
                }
            }
            _ => {}
        }
    }

    async fn run_heartbeat_and_sync_loop(self, mut stop_rx: oneshot::Receiver<()>) {
        let mut typing_prune = tokio::time::interval(Duration::from_secs(2));
        let mut sync_tick = tokio::time::interval(Duration::from_secs(5));
        sync_tick.tick().await;
        let mut connected_ticks: u32 = 0;
        let mut disconnected_ticks: u32 = 0;

        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = typing_prune.tick() => {
                    let had_typing = !self.state.read().typing_by_channel.is_empty();
                    if had_typing {
                        {
                            let mut st = self.state.write();
                            reduce(&mut st, CoreAction::PruneExpiredTyping { now_ms: unix_now_ms() });
                        }
                        self.notify_ui();
                    }
                }
                _ = sync_tick.tick() => {
                    let connected = self.state.read().realtime_connected;
                    if connected {
                        disconnected_ticks = 0;
                        connected_ticks = connected_ticks.saturating_add(1);
                        let inbound_age = self.realtime.last_inbound_age();
                        if should_force_reconnect_on_stall(
                            true,
                            inbound_age,
                            REALTIME_INBOUND_STALL_TIMEOUT,
                        ) {
                            tracing::warn!(
                                inbound_age_ms = ?inbound_age.map(|d| d.as_millis()),
                                "Realtime inbound stream stalled past watchdog; forcing reconnect and delta sync"
                            );
                            if let Some(handle) = self.resolve_rt_handle() {
                                self.realtime.force_reconnect_on(&handle);
                            }
                            self.spawn_background_delta_sync();
                            connected_ticks = 0;
                            continue;
                        }
                        if connected_ticks.is_multiple_of(3) {
                            let active_ch = self.state.read().active_channel_id.clone();
                            let _ = self.realtime.emit(ClientEvent::ClientPresenceState(json!({
                                "visible": true,
                                "channelId": active_ch,
                                "activeChannelId": active_ch,
                            }))).await;
                        }
                    } else {
                        connected_ticks = 0;
                        disconnected_ticks = disconnected_ticks.saturating_add(1);
                        let cur_origin = self.http.active_origin();
                        match self.sync_delta_now().await {
                            Ok(_) => {
                                self.http.record_origin_success(&cur_origin);
                                if disconnected_ticks >= 4 {
                                    tracing::warn!(
                                        origin = %cur_origin,
                                        disconnected_ticks,
                                        "Realtime disconnected >=20s while HTTP is reachable; forcing fresh reconnect"
                                    );
                                    disconnected_ticks = 0;
                                    if let Some(handle) = self.resolve_rt_handle() {
                                        self.realtime.force_reconnect_on(&handle);
                                    }
                                }
                            }
                            Err(CoreError::Unauthorized | CoreError::Banned(_)) => break,
                            Err(err) => {
                                let fails = self.http.record_origin_failure(&cur_origin);
                                tracing::debug!(%err, fails, "Delta sync failed while realtime disconnected");
                                if fails >= 3
                                    && let Some(handle) = self.resolve_rt_handle()
                                {
                                    let http_c = self.http.clone();
                                    handle.spawn(async move {
                                        let _ = http_c.try_auto_failover().await;
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    async fn run_outbox_worker(self, mut stop_rx: oneshot::Receiver<()>) {
        let mut retry_tick = tokio::time::interval(Duration::from_secs(4));
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = self.outbox_notify.notified() => {}
                _ = retry_tick.tick() => {}
            }
            self.flush_outbox_once().await;
        }
    }

    /// Processes all pending SQLite `outbox` items in FIFO order (encrypting E2EE payloads in RAM).
    /// Serialized via `outbox_flush_lock` so concurrent callers can never double-send the same row.
    pub async fn flush_outbox_once(&self) {
        let _flush_guard = self.outbox_flush_lock.lock().await;
        let items = match self.store.list_outbox_fifo() {
            Ok(v) => v,
            Err(_) => return,
        };
        let now = unix_now_ms();
        let mut blocked_channels: HashSet<String> = HashSet::new();

        for item in items {
            if !self
                .store
                .has_outbox_item(&item.client_temp_id)
                .unwrap_or(false)
            {
                self.ram_e2ee_outbox.lock().remove(&item.client_temp_id);
                self.outbox_retry_not_before_ms
                    .lock()
                    .remove(&item.client_temp_id);
                continue;
            }
            if item.retry_count >= 8 {
                self.mark_outbox_failed_terminal(&item, "Превышен лимит попыток отправки")
                    .await;
                continue;
            }
            if blocked_channels.contains(&item.channel_id) {
                continue;
            }
            if let Some(&not_before) = self
                .outbox_retry_not_before_ms
                .lock()
                .get(&item.client_temp_id)
                && now < not_before
            {
                blocked_channels.insert(item.channel_id.clone());
                continue;
            }
            // Exponential backoff for previously failed items: 1s, 2s, 4s, 8s, 15s
            if item.retry_count > 0 {
                let wait_ms = (1_000i64 << (item.retry_count - 1).min(4)).min(15_000);
                if now - item.updated_at < wait_ms {
                    blocked_channels.insert(item.channel_id.clone());
                    continue;
                }
            }

            let Ok(mut req) = serde_json::from_str::<SendMessageRequest>(&item.payload_json) else {
                self.mark_outbox_failed_terminal(&item, "Некорректный формат элемента outbox")
                    .await;
                continue;
            };
            req.client_temp_id = Some(item.client_temp_id.clone());

            let must_encrypt = req.internal_requires_e2ee.unwrap_or(false)
                || (req.e2ee.is_none()
                    && (req.text == "🔒 Зашифрованное сообщение"
                        || req.text == "🔒 Зашифрованное медиа"));
            // Never transmit internal outbox metadata over the wire.
            req.internal_requires_e2ee = None;

            // If RAM E2EE plaintext exists for this temp ID, encrypt freshly against peer's current keys!
            let ram_pending = self
                .ram_e2ee_outbox
                .lock()
                .get(&item.client_temp_id)
                .cloned();
            if must_encrypt {
                let Some(pending) = ram_pending else {
                    // App restarted before E2EE outbox item was sent; plaintext was never written to disk.
                    // Fail permanently and remove from SQLite so we NEVER transmit an unencrypted placeholder!
                    self.mark_outbox_failed_terminal(
                        &item,
                        "E2EE-сообщение не было отправлено до перезапуска и требует повторной отправки",
                    )
                    .await;
                    continue;
                };
                let (peer_pub, extra_pubs) = self.collect_e2ee_target_keys(&item.channel_id);
                let Some(peer_key) = peer_pub else {
                    self.mark_outbox_failed(
                        &item,
                        "Публичный ключ E2EE собеседника временно недоступен",
                    )
                    .await;
                    blocked_channels.insert(item.channel_id.clone());
                    continue;
                };
                match self.current_e2ee().encrypt_dm_text(
                    &pending.plaintext,
                    &peer_key,
                    &item.channel_id,
                    &extra_pubs,
                ) {
                    Ok(env) => {
                        req.e2ee = Some(env);
                        req.text = if pending.attachment.is_some() {
                            "🔒 Зашифрованное медиа".to_string()
                        } else {
                            "🔒 Зашифрованное сообщение".to_string()
                        };
                        if let Some(reply) = req.reply_to.as_mut() {
                            reply.snippet = "🔒 Зашифрованное сообщение".to_string();
                        }
                        if let Some(ref att) = pending.attachment {
                            req.attachment = Some(att.clone());
                        }
                    }
                    Err(err) => {
                        self.mark_outbox_failed(&item, &err.to_string()).await;
                        blocked_channels.insert(item.channel_id.clone());
                        continue;
                    }
                }
            }

            match self.http.send_message_http(&req).await {
                Ok(mut server_msg) => {
                    self.outbox_retry_not_before_ms
                        .lock()
                        .remove(&item.client_temp_id);
                    if let Some(pending) = self.ram_e2ee_outbox.lock().remove(&item.client_temp_id)
                    {
                        if !req.view_once.unwrap_or(false) && !server_msg.is_view_once() {
                            server_msg = crate::crypto::apply_decoded_plaintext_to_message(
                                &server_msg,
                                &pending.plaintext,
                            );
                        } else {
                            server_msg.view_once = Some(true);
                            server_msg.decrypted_text = None;
                            server_msg.e2ee_att_meta = None;
                        }
                    } else if req.view_once.unwrap_or(false) {
                        server_msg.view_once = Some(true);
                        server_msg.decrypted_text = None;
                        server_msg.e2ee_att_meta = None;
                    }
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::OutgoingMessageAcked {
                                client_temp_id: item.client_temp_id.clone(),
                                server_message: server_msg,
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
                Err(CoreError::RateLimited {
                    retry_after_secs,
                    body,
                }) => {
                    // Honor slowmode / rate-limit Retry-After without burning fatal retry budget!
                    let delay_ms = (retry_after_secs.unwrap_or(5).clamp(1, 300) as i64) * 1_000;
                    self.outbox_retry_not_before_ms
                        .lock()
                        .insert(item.client_temp_id.clone(), unix_now_ms() + delay_ms);
                    let _ = self.store.update_outbox_state(
                        &item.client_temp_id,
                        OutboxState::Queued,
                        item.retry_count,
                        Some(&format!("Ограничение скорости (429): {body}")),
                        unix_now_ms(),
                    );
                    blocked_channels.insert(item.channel_id.clone());
                }
                Err(CoreError::Unauthorized) => {
                    self.mark_outbox_failed(&item, "Сессия истекла (401)").await;
                    let _ = self.ui_tx.send(SessionUiEvent::SessionRevoked);
                    return;
                }
                Err(CoreError::Banned(reason)) => {
                    self.mark_outbox_failed(&item, &reason).await;
                    let _ = self.ui_tx.send(SessionUiEvent::AccountBanned(reason));
                    return;
                }
                Err(CoreError::HttpStatus { status, body })
                    if matches!(status, 400 | 403 | 404 | 413 | 422) =>
                {
                    self.mark_outbox_failed_terminal(&item, &format!("HTTP {status}: {body}"))
                        .await;
                }
                Err(err) => {
                    self.mark_outbox_failed(&item, &err.to_string()).await;
                    blocked_channels.insert(item.channel_id.clone());
                }
            }
        }
    }

    async fn mark_outbox_failed(&self, item: &crate::models::OutboxItem, err: &str) {
        if !self
            .store
            .has_outbox_item(&item.client_temp_id)
            .unwrap_or(false)
        {
            return;
        }
        let now = unix_now_ms();
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::OutgoingMessageFailed {
                    client_temp_id: item.client_temp_id.clone(),
                    channel_id: item.channel_id.clone(),
                    error: err.to_string(),
                    now_ms: now,
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();
    }

    async fn mark_outbox_failed_terminal(&self, item: &crate::models::OutboxItem, err: &str) {
        if !self
            .store
            .has_outbox_item(&item.client_temp_id)
            .unwrap_or(false)
        {
            return;
        }
        self.ram_e2ee_outbox.lock().remove(&item.client_temp_id);
        self.outbox_retry_not_before_ms
            .lock()
            .remove(&item.client_temp_id);
        let now = unix_now_ms();
        let effs = {
            let mut st = self.state.write();
            let effs = reduce(
                &mut st,
                CoreAction::OutgoingMessageFailed {
                    client_temp_id: item.client_temp_id.clone(),
                    channel_id: item.channel_id.clone(),
                    error: err.to_string(),
                    now_ms: now,
                },
            );
            st.outbox
                .retain(|o| o.client_temp_id != item.client_temp_id);
            effs
        };
        self.apply_effects(effs).await;
        let _ = self.store.remove_outbox(&item.client_temp_id);
        let _ = self.store.delete_message(&item.client_temp_id);
        self.notify_ui();
    }

    fn collect_e2ee_target_keys(&self, channel_id: &str) -> (Option<String>, Vec<String>) {
        let st = self.state.read();
        let mut extras = Vec::new();
        if let Some(me) = st.users.get(&self.current_user.id) {
            extras.extend(
                me.e2ee_public_keys
                    .iter()
                    .filter(|k| parse_p256_public_key(k).is_ok())
                    .cloned(),
            );
        }
        let Some(peer) = st.dm_peer_for_channel(channel_id) else {
            return (None, extras);
        };
        let primary = peer
            .e2ee_public_key
            .clone()
            .filter(|k| parse_p256_public_key(k).is_ok());
        extras.extend(
            peer.e2ee_public_keys
                .iter()
                .filter(|k| parse_p256_public_key(k).is_ok())
                .cloned(),
        );
        (primary, extras)
    }

    async fn apply_effects(&self, effects: Vec<CoreEffect>) {
        for eff in effects {
            match eff {
                CoreEffect::PersistMessage(m) => {
                    let _ = self.store.upsert_message(&m);
                }
                CoreEffect::DeleteMessageFromStore { message_id } => {
                    let _ = self.store.delete_message(&message_id);
                }
                CoreEffect::DeleteUserFromStore { user_id } => {
                    let _ = self.store.delete_user(&user_id);
                }
                CoreEffect::ClearChannelInStore { channel_id } => {
                    let _ = self.store.clear_channel_messages(&channel_id);
                }
                CoreEffect::MarkViewOnceConsumedInStore {
                    message_id,
                    consumed_by,
                } => {
                    let _ = self.store.mark_view_once_consumed(&message_id, consumed_by);
                }
                CoreEffect::EnqueueOutbox(item) => {
                    let _ = self.store.enqueue_outbox(&item);
                }
                CoreEffect::MarkOutboxFailedInStore {
                    client_temp_id,
                    error,
                    now_ms,
                } => {
                    if let Ok(items) = self.store.list_outbox_fifo()
                        && let Some(row) = items
                            .into_iter()
                            .find(|o| o.client_temp_id == client_temp_id)
                    {
                        let _ = self.store.update_outbox_state(
                            &client_temp_id,
                            OutboxState::Failed,
                            row.retry_count.saturating_add(1),
                            Some(&error),
                            now_ms,
                        );
                    }
                }
                CoreEffect::ResetOutboxForRetry {
                    client_temp_id,
                    now_ms,
                } => {
                    let _ = self.store.update_outbox_state(
                        &client_temp_id,
                        OutboxState::Sending,
                        0,
                        None,
                        now_ms,
                    );
                }
                CoreEffect::RemoveOutbox { client_temp_id } => {
                    self.ram_e2ee_outbox.lock().remove(&client_temp_id);
                    self.outbox_retry_not_before_ms
                        .lock()
                        .remove(&client_temp_id);
                    let _ = self.store.remove_outbox(&client_temp_id);
                }
                CoreEffect::PersistReadReceipt {
                    channel_id,
                    user_id,
                    timestamp_ms,
                } => {
                    let _ = self
                        .store
                        .upsert_read_receipt(&channel_id, &user_id, timestamp_ms);
                    if user_id == self.current_user.id {
                        let (msg_id, unread, mentions, last_act) = {
                            let st = self.state.read();
                            (
                                st.last_read_message_ids.get(&channel_id).cloned(),
                                st.unread_counts.get(&channel_id).copied().unwrap_or(0),
                                st.unread_mentions
                                    .get(&channel_id)
                                    .cloned()
                                    .unwrap_or_default(),
                                st.last_activity_by_channel
                                    .get(&channel_id)
                                    .copied()
                                    .unwrap_or(0),
                            )
                        };
                        let _ = self.store.upsert_account_read_cursor(
                            &self.current_user.id,
                            &channel_id,
                            timestamp_ms,
                            msg_id.as_deref(),
                        );
                        let _ = self.store.update_channel_activity(
                            &channel_id,
                            last_act,
                            Some(unread),
                            Some(&mentions),
                        );
                    }
                }
                CoreEffect::SendReadReceipt {
                    channel_id,
                    timestamp_ms,
                } => {
                    let _ = self
                        .realtime
                        .emit(ClientEvent::ChatRead(json!({
                            "channelId": channel_id,
                            "timestamp": timestamp_ms,
                        })))
                        .await;
                }
                CoreEffect::EvictE2eePlaintext { .. } => {}
            }
        }
    }

    /// Uploads an avatar file via chunked upload so the resulting URL can be passed to `update_profile`.
    pub async fn upload_profile_avatar(
        &self,
        file_name: &str,
        mime_type: &str,
        data: &[u8],
    ) -> CoreResult<crate::models::NexusAttachment> {
        self.http
            .upload_attachment(ChunkedUploadRequest {
                file_name,
                mime_type,
                data,
                view_once: false,
            })
            .await
    }

    fn persist_updated_user(&self, user: &NexusUser) {
        let _ = self.store.upsert_users(std::slice::from_ref(user));
        let is_me = self.state.read().current_user_id.as_deref() == Some(user.id.as_str());
        if is_me && let Ok(user_json) = serde_json::to_string(user) {
            let _ = self.store.set_meta(META_KEY_CURRENT_USER_JSON, &user_json);
        }
    }

    /// Updates the signed-in user's profile (`POST /api/user/profile`) and updates local state.
    pub async fn update_profile(
        &self,
        req: crate::models::UpdateProfileRequest,
    ) -> CoreResult<crate::models::NexusUser> {
        let user = self.http.update_profile(&req).await?;
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::UpsertUser(user.clone()))
        };
        self.apply_effects(effs).await;
        self.persist_updated_user(&user);
        self.notify_ui();
        Ok(user)
    }

    /// Fetches a user's profile card (`GET /api/user/info/:id`) and merges it into `users`.
    pub async fn fetch_user_info(&self, user_id: &str) -> CoreResult<crate::models::NexusUser> {
        let user = self.http.fetch_user_info(user_id).await?;
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::UpsertUser(user.clone()))
        };
        self.apply_effects(effs).await;
        self.persist_updated_user(&user);
        self.notify_ui();
        Ok(user)
    }

    /// Fetches admin user telemetry (`GET /api/admin/users`) and merges user profiles into state.
    pub async fn fetch_admin_users(&self) -> CoreResult<Vec<crate::models::AdminUserRecord>> {
        let users = self.http.fetch_admin_users().await?;
        let effs = {
            let mut st = self.state.write();
            let mut all = Vec::new();
            for rec in &users {
                all.extend(reduce(
                    &mut st,
                    CoreAction::MergePartialUser(rec.user.clone()),
                ));
            }
            all
        };
        self.apply_effects(effs).await;
        self.notify_ui();
        Ok(users)
    }

    /// Bans or unbans a user account (`POST /api/admin/toggle-ban`) and updates local state.
    pub async fn admin_toggle_ban(
        &self,
        user_id: &str,
        is_banned: bool,
    ) -> CoreResult<crate::models::AdminToggleBanResponse> {
        let resp = self.http.admin_toggle_ban(user_id, is_banned).await?;
        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::SetUserBanned {
                    user_id: user_id.trim().to_string(),
                    is_banned: resp.is_banned,
                },
            )
        };
        self.apply_effects(effs).await;
        self.notify_ui();
        Ok(resp)
    }

    /// Updates a user's role (`POST /api/admin/set-role`) and merges the returned user.
    pub async fn admin_set_role(
        &self,
        user_id: &str,
        role: &str,
    ) -> CoreResult<crate::models::NexusUser> {
        let user = self.http.admin_set_role(user_id, role).await?;
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::UpsertUser(user.clone()))
        };
        self.apply_effects(effs).await;
        self.persist_updated_user(&user);
        self.notify_ui();
        Ok(user)
    }

    /// Updates a user's custom title/color/badge flag (`POST /api/admin/set-title`) and updates state.
    pub async fn admin_set_title(
        &self,
        user_id: &str,
        custom_title: &str,
        custom_title_color: Option<&str>,
        hide_role_badge: Option<bool>,
    ) -> CoreResult<crate::models::NexusUser> {
        let user = self
            .http
            .admin_set_title(user_id, custom_title, custom_title_color, hide_role_badge)
            .await?;
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::UpsertUser(user.clone()))
        };
        self.apply_effects(effs).await;
        self.persist_updated_user(&user);
        self.notify_ui();
        Ok(user)
    }

    /// Permanently deletes a user account (non-ban) (`DELETE /api/admin/users/:id`) and updates state.
    pub async fn admin_delete_user(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminDeleteUserResponse> {
        self.admin_delete_user_with_options(user_id, false).await
    }

    /// Permanently deletes a user account (non-ban), optionally releasing its username immediately.
    pub async fn admin_delete_user_with_options(
        &self,
        user_id: &str,
        release_username_immediately: bool,
    ) -> CoreResult<crate::models::AdminDeleteUserResponse> {
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя для удаления".to_string(),
            ));
        }
        if clean_id == self.current_user.id {
            return Err(CoreError::InvalidArgument(
                "Нельзя удалить собственный аккаунт".to_string(),
            ));
        }
        let mut resp = self
            .http
            .admin_delete_user_with_options(clean_id, release_username_immediately)
            .await?;
        let deleted_id = if resp.deleted_user_id.trim().is_empty() {
            clean_id.to_string()
        } else {
            resp.deleted_user_id.trim().to_string()
        };
        resp.deleted_user_id = deleted_id.clone();

        let effs = {
            let mut st = self.state.write();
            reduce(
                &mut st,
                CoreAction::RemoveUser {
                    user_id: deleted_id.clone(),
                },
            )
        };
        self.apply_effects(effs).await;
        let _ = self.ui_tx.send(SessionUiEvent::UserDeleted(deleted_id));
        self.notify_ui();
        Ok(resp)
    }

    /// Creates a one-time password reset code (`POST /api/admin/users/:id/reset-code`).
    pub async fn admin_create_reset_code(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminResetCodeResponse> {
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя для сброса пароля".to_string(),
            ));
        }
        if clean_id == self.current_user.id {
            return Err(CoreError::InvalidArgument(
                "Для смены собственного пароля используйте раздел «Безопасность» в настройках"
                    .to_string(),
            ));
        }
        let is_developer = {
            let st = self.state.read();
            st.users
                .get(clean_id)
                .is_some_and(|u| u.role.trim().eq_ignore_ascii_case("developer"))
        };
        if is_developer {
            return Err(CoreError::InvalidArgument(
                "Нельзя создать код сброса пароля для разработчика".to_string(),
            ));
        }
        self.http.admin_create_reset_code(clean_id).await
    }

    /// Resets a target user's 2FA and revokes all of their sessions (`POST /api/admin/users/:id/reset-2fa`).
    pub async fn admin_reset_user_2fa(
        &self,
        user_id: &str,
    ) -> CoreResult<crate::models::AdminReset2faResponse> {
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Err(CoreError::InvalidArgument(
                "Не указан ID пользователя для сброса 2FA".to_string(),
            ));
        }
        if clean_id == self.current_user.id {
            return Err(CoreError::InvalidArgument(
                "Для управления своей 2FA используйте раздел «Безопасность»".to_string(),
            ));
        }
        let is_developer = {
            let st = self.state.read();
            st.users
                .get(clean_id)
                .is_some_and(|u| u.role.trim().eq_ignore_ascii_case("developer"))
        };
        if is_developer {
            return Err(CoreError::InvalidArgument(
                "Нельзя сбросить 2FA для аккаунта разработчика".to_string(),
            ));
        }
        self.http.admin_reset_user_2fa(clean_id).await
    }

    /// Completes password recovery with a one-time reset code (`POST /api/auth/reset-password`).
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

    /// Fetches server host/runtime metrics and backups (`GET /api/admin/server-health`).
    pub async fn fetch_server_health(&self) -> CoreResult<crate::models::ServerHealthReport> {
        self.http.fetch_server_health().await
    }

    /// Triggers an immediate server backup (`POST /api/admin/backup-now`).
    pub async fn trigger_server_backup_now(
        &self,
    ) -> CoreResult<crate::models::TriggerBackupResponse> {
        self.http.trigger_server_backup_now().await
    }

    /// Uploads an attachment file via chunked upload (`POST /api/media/upload`) for reuse
    /// outside encrypted channels (e.g. feedback tickets and replies).
    pub async fn upload_media_attachment(
        &self,
        file_name: &str,
        mime_type: &str,
        data: &[u8],
    ) -> CoreResult<NexusAttachment> {
        let mut att = self
            .http
            .upload_attachment(ChunkedUploadRequest {
                file_name,
                mime_type,
                data,
                view_once: false,
            })
            .await?;
        if att.file_name.is_none() {
            att.file_name = Some(file_name.to_string());
        }
        if att.file_type.is_none() {
            att.file_type = Some(mime_type.to_string());
        }
        if att.size.is_none() {
            att.size = Some(data.len() as u64);
        }
        Ok(att)
    }

    /// Fetches feedback / bug tickets (`GET /api/feedback`).
    pub async fn fetch_feedback(&self) -> CoreResult<crate::models::FeedbackListResponse> {
        self.http.fetch_feedback().await
    }

    /// Creates a feedback / bug ticket (`POST /api/feedback`).
    pub async fn create_feedback(
        &self,
        req: crate::models::CreateFeedbackRequest,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        self.http.create_feedback(&req).await
    }

    /// Replies to a feedback ticket (`POST /api/feedback/:id/reply`).
    pub async fn reply_feedback(
        &self,
        ticket_id: &str,
        req: crate::models::ReplyFeedbackRequest,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        self.http.reply_feedback(ticket_id, &req).await
    }

    /// Updates a feedback ticket's status (`POST /api/feedback/:id/status`).
    pub async fn set_feedback_status(
        &self,
        ticket_id: &str,
        status: crate::models::FeedbackStatus,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        self.http.set_feedback_status(ticket_id, status).await
    }

    /// Marks a feedback ticket as read (`POST /api/feedback/:id/read`).
    pub async fn mark_feedback_read(
        &self,
        ticket_id: &str,
    ) -> CoreResult<crate::models::FeedbackTicket> {
        self.http.mark_feedback_read(ticket_id).await
    }

    /// Deletes a feedback ticket (`DELETE /api/feedback/:id`).
    pub async fn delete_feedback(&self, ticket_id: &str) -> CoreResult<()> {
        self.http.delete_feedback(ticket_id).await
    }

    /// Changes the current user's password (`POST /api/user/change-password`).
    pub async fn change_password(
        &self,
        current_password: &str,
        new_password: &str,
    ) -> CoreResult<()> {
        self.http
            .change_password(current_password, new_password)
            .await
    }

    /// Lists the current user's active sessions (`GET /api/user/sessions`).
    pub async fn fetch_user_sessions(&self) -> CoreResult<Vec<crate::models::ActiveSessionRecord>> {
        self.http.fetch_user_sessions().await
    }

    /// Revokes one session or all other sessions (`POST /api/user/sessions/revoke`).
    pub async fn revoke_user_session(
        &self,
        req: crate::models::RevokeSessionRequest,
    ) -> CoreResult<crate::models::RevokeSessionsResponse> {
        self.http.revoke_user_session(&req).await
    }

    /// Fetches TOTP 2FA status (`GET /api/user/2fa/status`).
    pub async fn fetch_2fa_status(&self) -> CoreResult<crate::models::TwoFactorStatus> {
        self.http.fetch_2fa_status().await
    }

    /// Initiates TOTP 2FA setup (`POST /api/user/2fa/setup`).
    pub async fn setup_2fa(
        &self,
        password: &str,
    ) -> CoreResult<crate::models::TwoFactorSetupPayload> {
        self.http.setup_2fa(password).await
    }

    /// Enables TOTP 2FA with a verification code (`POST /api/user/2fa/enable`).
    pub async fn enable_2fa(&self, code: &str) -> CoreResult<crate::models::TwoFactorStatus> {
        self.http.enable_2fa(code).await
    }

    /// Disables TOTP 2FA using the account password and a verification/backup code (`POST /api/user/2fa/disable`).
    pub async fn disable_2fa(
        &self,
        password: &str,
        code: &str,
    ) -> CoreResult<crate::models::TwoFactorStatus> {
        self.http.disable_2fa(password, code).await
    }

    /// Regenerates 8 new single-use 2FA backup codes (`POST /api/user/2fa/backup-codes/regenerate`).
    pub async fn regenerate_2fa_backup_codes(
        &self,
        password: &str,
        code: &str,
    ) -> CoreResult<crate::models::TwoFactorBackupCodesRegenResponse> {
        self.http.regenerate_2fa_backup_codes(password, code).await
    }

    /// Fetches status of self-service account recovery codes (`GET /api/user/recovery-codes/status`).
    pub async fn fetch_recovery_codes_status(
        &self,
    ) -> CoreResult<crate::models::RecoveryCodesStatus> {
        self.http.fetch_recovery_codes_status().await
    }

    /// Generates 8 new single-use account recovery codes (`POST /api/user/recovery-codes/generate`).
    pub async fn generate_recovery_codes(
        &self,
        password: &str,
        totp_code: Option<&str>,
    ) -> CoreResult<crate::models::RecoveryCodesGenerateResponse> {
        self.http.generate_recovery_codes(password, totp_code).await
    }

    /// Fetches metadata for a desktop QR challenge before approving (`GET /api/auth/qr/preview`).
    pub async fn preview_qr_login(
        &self,
        raw_qr_input: &str,
    ) -> CoreResult<crate::models::QrPreviewResponse> {
        self.http.preview_qr_login(raw_qr_input).await
    }

    /// Fetches the current user's Telegram link status (`GET /api/user/telegram/status`).
    pub async fn fetch_user_telegram_status(
        &self,
    ) -> CoreResult<crate::models::UserTelegramStatus> {
        self.http.fetch_user_telegram_status().await
    }

    /// Starts Telegram account linking for the authenticated user (`POST /api/user/telegram/link/start`).
    pub async fn start_user_telegram_link(
        &self,
        with_proxy: bool,
    ) -> CoreResult<crate::models::TgVerifyStartResponse> {
        self.http.start_user_telegram_link(with_proxy).await
    }

    /// Polls Telegram account link status (`GET /api/user/telegram/link/status`).
    pub async fn poll_user_telegram_link_status(
        &self,
        token: &str,
    ) -> CoreResult<crate::models::UserTelegramLinkStatusResponse> {
        self.http.poll_user_telegram_link_status(token).await
    }

    /// Unlinks Telegram from the current user (`POST /api/user/telegram/unlink`).
    pub async fn unlink_user_telegram(
        &self,
        current_password: &str,
        totp_code: Option<&str>,
    ) -> CoreResult<crate::models::UnlinkTelegramResponse> {
        self.http
            .unlink_user_telegram(current_password, totp_code)
            .await
    }

    /// Issues or rotates a temporary 10-minute MTProto Fake-TLS secret (`POST /api/auth/tg-proxy`).
    pub async fn request_tg_temp_proxy(
        &self,
        token: Option<&str>,
        rotate: bool,
    ) -> CoreResult<crate::models::TgProxyInfo> {
        self.http.request_tg_temp_proxy(token, rotate).await
    }

    pub async fn fetch_stickers(&self) -> CoreResult<Vec<StickerPack>> {
        self.http.fetch_stickers().await
    }

    pub async fn fetch_trending_gifs(&self) -> CoreResult<Vec<GifItem>> {
        self.http.fetch_trending_gifs().await
    }

    pub async fn search_gifs(&self, query: &str) -> CoreResult<Vec<GifItem>> {
        self.http.search_gifs(query).await
    }

    pub async fn fetch_favorite_gifs(&self) -> CoreResult<Vec<GifItem>> {
        let gifs = self.http.fetch_favorite_gifs().await?;
        let normalized = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::SetFavoriteGifs(gifs));
            st.favorite_gifs.clone()
        };
        self.notify_ui();
        Ok(normalized)
    }

    pub async fn add_favorite_gif(&self, gif: &GifItem) -> CoreResult<Vec<GifItem>> {
        let gifs = self.http.add_favorite_gif(gif).await?;
        let normalized = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::SetFavoriteGifs(gifs));
            st.favorite_gifs.clone()
        };
        self.notify_ui();
        Ok(normalized)
    }

    pub async fn remove_favorite_gif(
        &self,
        gif_id: &str,
        full_url: Option<&str>,
    ) -> CoreResult<Vec<GifItem>> {
        let gifs = self.http.remove_favorite_gif(gif_id, full_url).await?;
        let normalized = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::SetFavoriteGifs(gifs));
            st.favorite_gifs.clone()
        };
        self.notify_ui();
        Ok(normalized)
    }

    pub async fn fetch_custom_emojis(&self) -> CoreResult<Vec<CustomEmojiItem>> {
        self.http.fetch_custom_emojis().await
    }

    pub async fn refresh_friends(&self) -> CoreResult<FriendsState> {
        let state = self.http.fetch_friends().await?;
        let missing_dm_peers = {
            let mut guard = self.state.write();
            reduce(&mut guard, CoreAction::ApplyFriendsState(state.clone()));
            guard.missing_dm_peer_ids()
        };
        self.notify_ui();
        if !missing_dm_peers.is_empty() {
            let eng = self.clone();
            tokio::spawn(async move {
                eng.hydrate_missing_dm_peers(missing_dm_peers).await;
            });
        }
        Ok(state)
    }

    pub async fn hydrate_missing_dm_peers(&self, peer_ids: Vec<String>) {
        for pid in peer_ids.into_iter().take(15) {
            let _ = self.fetch_user_info(&pid).await;
        }
    }

    async fn finish_friend_action(
        &self,
        resp: FriendActionResponse,
        default_message: &str,
    ) -> CoreResult<String> {
        let _ = self.refresh_friends().await;
        Ok(resp
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_message)
            .to_string())
    }

    pub async fn send_friend_request(&self, username_or_id: &str) -> CoreResult<String> {
        self.send_friend_request_with_note(username_or_id, None)
            .await
    }

    pub async fn send_friend_request_with_note(
        &self,
        username_or_id: &str,
        note: Option<&str>,
    ) -> CoreResult<String> {
        let resp = self
            .http
            .send_friend_request_with_note(username_or_id, note)
            .await?;
        self.finish_friend_action(resp, "Запрос дружбы отправлен")
            .await
    }

    pub async fn accept_friend_request(&self, request_id: &str) -> CoreResult<String> {
        let resp = self.http.accept_friend_request(request_id).await?;
        self.finish_friend_action(resp, "Заявка в друзья принята!")
            .await
    }

    pub async fn decline_friend_request(&self, request_id: &str) -> CoreResult<String> {
        let resp = self.http.decline_friend_request(request_id).await?;
        self.finish_friend_action(resp, "Заявка в друзья отклонена")
            .await
    }

    pub async fn remove_friend(&self, friend_id: &str) -> CoreResult<String> {
        let resp = self.http.remove_friend(friend_id).await?;
        self.finish_friend_action(resp, "Удалён из друзей").await
    }

    pub async fn block_user(&self, user_id: &str) -> CoreResult<String> {
        let resp = self.http.block_user(user_id).await?;
        self.finish_friend_action(resp, "Пользователь заблокирован")
            .await
    }

    pub async fn unblock_user(&self, user_id: &str) -> CoreResult<String> {
        let resp = self.http.unblock_user(user_id).await?;
        self.finish_friend_action(resp, "Пользователь разблокирован")
            .await
    }

    fn notify_ui(&self) {
        let _ = self.ui_tx.send(SessionUiEvent::StateChanged);
    }
}

fn scrub_reply_for_e2ee(reply: Option<ReplyToInfo>) -> Option<ReplyToInfo> {
    reply.map(|mut r| {
        r.snippet = "🔒 Зашифрованное сообщение".to_string();
        r
    })
}

fn decrypt_with_state_keys(
    e2ee: &E2eeIdentity,
    state: &AppState,
    msg: &NexusMessage,
) -> NexusMessage {
    if !msg.is_e2ee() || msg.is_view_once() {
        return msg.clone();
    }
    let me_id = state.current_user_id.as_deref().unwrap_or("");
    let peer_pub = state
        .dm_peer_for_channel(&msg.channel_id)
        .and_then(|u| u.e2ee_public_key.as_deref());
    e2ee.decrypt_message_if_needed(msg, me_id, peer_pub)
        .unwrap_or_else(|_| msg.clone())
}

fn message_exists_in_state(state: &AppState, msg: &NexusMessage) -> bool {
    let canon = canonicalize_channel_id(&msg.channel_id);
    state.messages_by_channel.get(&canon).is_some_and(|list| {
        list.iter().any(|m| {
            m.id == msg.id
                || msg
                    .client_temp_id
                    .as_deref()
                    .is_some_and(|tid| m.id == tid || m.client_temp_id.as_deref() == Some(tid))
        })
    })
}

fn classify_attachment_hint(msg: &NexusMessage) -> Option<String> {
    let first_att = msg
        .attachment
        .as_ref()
        .or_else(|| msg.attachments.as_ref().and_then(|v| v.first()))?;
    let meta = msg.e2ee_att_meta.as_ref().and_then(|v| v.first());
    let name_lower = meta
        .map(|m| m.name.as_str())
        .or(first_att.file_name.as_deref())
        .unwrap_or(first_att.url.as_str())
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let url_lower = first_att
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or(&first_att.url)
        .to_ascii_lowercase();
    let mime_lower = meta
        .map(|m| m.mime.as_str())
        .or(first_att.file_type.as_deref())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if name_lower.contains("sticker_") || url_lower.contains("/uploads/stickers/") {
        return Some("🖼️ Стикер".to_string());
    }
    if name_lower.contains("videonote_") || url_lower.contains("videonote_") {
        return Some("📹 Видеокружок".to_string());
    }
    if name_lower.contains("voice_")
        || url_lower.contains("voice_")
        || mime_lower.starts_with("audio/")
        || [".m4a", ".mp3", ".ogg", ".wav", ".aac", ".opus"]
            .iter()
            .any(|ext| name_lower.ends_with(ext))
    {
        return Some("🎤 Голосовое сообщение".to_string());
    }
    if mime_lower.starts_with("video/")
        || [".mp4", ".webm", ".mov", ".mkv"]
            .iter()
            .any(|ext| name_lower.ends_with(ext) || url_lower.ends_with(ext))
    {
        return Some("🎬 Видео".to_string());
    }
    if mime_lower.starts_with("image/")
        || [".png", ".jpg", ".jpeg", ".webp", ".gif"]
            .iter()
            .any(|ext| name_lower.ends_with(ext) || url_lower.ends_with(ext))
    {
        return Some("🖼️ Изображение".to_string());
    }
    Some("📎 Вложение".to_string())
}

fn unwrap_single_event_arg(val: Value) -> Value {
    match val {
        Value::Array(mut items) if !items.is_empty() => items.remove(0),
        other => other,
    }
}

fn parse_feedback_updated_payload(val: Value) -> Option<crate::models::FeedbackTicket> {
    let val = unwrap_single_event_arg(val);
    let ticket_val = match val {
        Value::Object(mut map) => {
            if let Some(inner) = map.remove("ticket")
                && !inner.is_null()
            {
                inner
            } else {
                Value::Object(map)
            }
        }
        _ => return None,
    };
    let ticket: crate::models::FeedbackTicket = serde_json::from_value(ticket_val).ok()?;
    if ticket.id.trim().is_empty() {
        return None;
    }
    let is_stub = ticket.text.is_empty()
        && ticket.attachments.is_empty()
        && ticket.user_id.is_empty()
        && ticket.created_at == 0
        && ticket.updated_at == 0
        && ticket.replies.is_empty();
    if is_stub {
        return None;
    }
    Some(ticket)
}

fn parse_feedback_deleted_id(val: Value) -> Option<String> {
    let val = unwrap_single_event_arg(val);
    let raw = match val {
        Value::String(s) => Some(s),
        Value::Object(mut map) => map
            .remove("id")
            .or_else(|| map.remove("ticketId"))
            .or_else(|| map.remove("ticket_id"))
            .or_else(|| {
                map.remove("ticket").and_then(|v| match v {
                    Value::Object(mut t) => t.remove("id"),
                    _ => None,
                })
            })
            .and_then(|v| v.as_str().map(ToOwned::to_owned)),
        _ => None,
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_incoming_message_notice(
    state: &AppState,
    msg: &NexusMessage,
    own_read_ts: i64,
) -> Option<IncomingMessageNotice> {
    let clean_id = msg.id.trim();
    if clean_id.is_empty() || clean_id.starts_with("tmp_") {
        return None;
    }
    if msg.silent.unwrap_or(false) {
        return None;
    }
    if state.current_user_id.as_deref() == Some(msg.user_id.as_str()) {
        return None;
    }
    let canon = canonicalize_channel_id(&msg.channel_id);
    if canon.is_empty() || state.is_channel_muted(&canon) {
        return None;
    }
    if own_read_ts > 0 && msg.timestamp > 0 && msg.timestamp <= own_read_ts {
        return None;
    }

    let sender_name = if !msg.display_name.trim().is_empty() {
        msg.display_name.trim().to_string()
    } else if let Some(u) = state.users.get(&msg.user_id) {
        u.effective_display_name().to_string()
    } else if let Some(ref uname) = msg.username
        && !uname.trim().is_empty()
    {
        uname.trim().to_string()
    } else {
        "Пользователь".to_string()
    };

    let is_dm = canon.starts_with("dm:");
    let channel_name = if is_dm {
        state
            .dm_peer_for_channel(&canon)
            .map(|u| u.effective_display_name().to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| sender_name.clone())
    } else {
        state
            .channels
            .iter()
            .find(|c| c.id == canon)
            .map(|c| c.name.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| canon.clone())
    };

    let is_e2ee = msg.is_e2ee();
    let is_view_once = msg.is_view_once();
    let preview_text = if is_view_once {
        None
    } else if is_e2ee {
        msg.decrypted_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    } else {
        let raw = msg.display_text().trim();
        if raw.is_empty() {
            None
        } else {
            Some(raw.to_string())
        }
    };
    let attachment_hint = if is_view_once {
        None
    } else {
        classify_attachment_hint(msg)
    };

    Some(IncomingMessageNotice {
        message_id: clean_id.to_string(),
        channel_id: canon,
        channel_name,
        is_dm,
        sender_name,
        preview_text,
        is_e2ee,
        is_view_once,
        attachment_hint,
        hide_preview_from_account: state.hide_notification_preview,
    })
}

fn is_view_once_placeholder_text(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == VIEW_ONCE_CONSUMED_TEXT
        || trimmed == "🔥 Одноразовое сообщение"
        || trimmed == "🔒 Зашифрованное сообщение"
        || trimmed == "🔒 Зашифрованное медиа"
        || trimmed == "🔒 Зашифрованное сообщение (E2EE)"
}

fn is_generic_mime(mime: &str) -> bool {
    let clean = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    clean.is_empty() || clean == "application/octet-stream" || clean == "application/astrae2ee"
}

fn pick_specific_mime(candidates: &[Option<&str>]) -> String {
    let mut fallback = None;
    for raw in candidates.iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(trimmed.to_string());
        }
        if !is_generic_mime(trimmed) {
            return trimmed.to_string();
        }
    }
    fallback.unwrap_or_else(|| "application/octet-stream".to_string())
}

fn is_generic_file_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "file"
        || lower == "attachment"
        || lower == "attachment.bin"
        || lower == "encrypted.bin"
}

fn pick_specific_file_name(candidates: &[Option<&str>]) -> String {
    let mut fallback = None;
    for raw in candidates.iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(trimmed.to_string());
        }
        if !is_generic_file_name(trimmed) {
            return trimmed.to_string();
        }
    }
    fallback.unwrap_or_else(|| "view_once.bin".to_string())
}

fn extract_upload_rel_path(raw_url: &str) -> CoreResult<String> {
    let clean = raw_url.trim();
    if clean.starts_with("/uploads/") || clean.starts_with("/downloads/") {
        return Ok(clean.split(['?', '#']).next().unwrap_or(clean).to_string());
    }
    if let Ok(parsed) = url::Url::parse(clean) {
        let p = parsed.path();
        if p.starts_with("/uploads/") || p.starts_with("/downloads/") {
            return Ok(p.to_string());
        }
    }
    Err(CoreError::InvalidUrl(format!(
        "unsupported attachment path: {clean}"
    )))
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_session_mock<F, Fut>(handler: F) -> String
    where
        F: Fn(String, String, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Vec<(String, String)>, Vec<u8>)> + Send,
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

                    let (status, headers, resp_body) = h(method, path, body).await;
                    let mut head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn outbox_worker_encrypts_dm_in_ram_retries_and_uploads_e2ee_attachment() {
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = Arc::new(E2eeIdentity::generate().unwrap());
        let bob_pub = bob.public_key_base64().to_string();

        let send_attempts = Arc::new(AtomicUsize::new(0));
        let uploaded_blob = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let last_sent_body = Arc::new(tokio::sync::Mutex::new(Value::Null));

        let attempts_c = send_attempts.clone();
        let blob_c = uploaded_blob.clone();
        let last_c = last_sent_body.clone();

        let origin = spawn_session_mock(move |_method, path, body| {
            let att = attempts_c.clone();
            let blb = blob_c.clone();
            let lst = last_c.clone();
            async move {
                if path == "/api/messages/send" {
                    let n = att.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First send transiently fails (503) to test Outbox retry!
                        return (503, vec![], br#"{"error":"temporary"}"#.to_vec());
                    }
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    *lst.lock().await = req.clone();
                    let msg = json!({
                        "id": format!("srv_{n}"),
                        "channelId": req["channelId"],
                        "userId": "usr_alice",
                        "displayName": "Alice",
                        "text": req["text"],
                        "e2ee": req["e2ee"],
                        "attachment": req["attachment"],
                        "clientTempId": req["clientTempId"],
                        "timestamp": 2000 + (n as i64),
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({"success": true, "message": msg})).unwrap(),
                    );
                }
                if path == "/api/chat/upload/init" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let total = v["totalSize"].as_u64().unwrap() as usize;
                    *blb.lock().await = vec![0u8; total];
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"uploadId":"upl_e2ee","chunkSize":262144}"#.to_vec(),
                    );
                }
                if path.starts_with("/api/chat/upload/chunk") {
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u.query_pairs().find(|(k, _)| k == "offset").unwrap().1.parse().unwrap();
                    let mut guard = blb.lock().await;
                    guard[off..off + body.len()].copy_from_slice(&body);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                if path == "/api/chat/upload/complete" {
                    // Production server returns `fileUrl`!
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true,"fileUrl":"/uploads/file_enc_1.bin","fileName":"encrypted.bin","fileType":"application/AstraE2EE"}"#.to_vec(),
                    );
                }
                if path.starts_with("/api/media/chunk") {
                    let guard = blb.lock().await;
                    let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let off: usize = u.query_pairs().find(|(k, _)| k == "offset").unwrap().1.parse().unwrap();
                    let len: usize = u.query_pairs().find(|(k, _)| k == "len").unwrap().1.parse().unwrap();
                    let end = (off + len).min(guard.len());
                    return (
                        200,
                        vec![
                            ("X-Total-Size".into(), guard.len().to_string()),
                            ("X-Mime-Type".into(), "application/AstraE2EE".into()),
                        ],
                        guard[off..end].to_vec(),
                    );
                }
                if path.starts_with("/api/background/sync") {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"serverTime":9000,"messages":[{"id":"sync_1","channelId":"general","userId":"usr_bob","displayName":"Bob","text":"Delta msg","timestamp":8500}],"onlineUsers":[{"id":"usr_bob","displayName":"Bob"}]}"#.to_vec(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_test".into()));
        http.set_route_16k_capped(true);
        let store = LocalStore::open_in_memory().unwrap();

        let bundle = BootstrapBundle {
            token: "tok_test".into(),
            user: NexusUser {
                id: "usr_alice".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: alice,
            initial_data: crate::models::InitialDataResponse {
                channels: vec![NexusChannel {
                    id: "general".into(),
                    name: "Основной".into(),
                    kind: "text".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            contacts: vec![NexusUser {
                id: "usr_bob".into(),
                username: "bob".into(),
                display_name: "Bob".into(),
                e2ee_public_key: Some(bob_pub),
                ..Default::default()
            }],
            offline_cached: false,
        };

        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);

        // 1. Send E2EE DM text -> SQLite outbox holds masked text (never plaintext!)
        let tid = engine
            .send_text_message("dm:usr_alice_usr_bob", "Секрет из RAM".into())
            .await
            .unwrap();
        let disk_outbox = store.list_outbox_fifo().unwrap();
        assert_eq!(disk_outbox.len(), 1);
        assert_eq!(disk_outbox[0].text, "🔒 Зашифрованное сообщение");

        // First flush fails with 503 -> retry_count increments to 1
        engine.flush_outbox_once().await;
        assert_eq!(store.list_outbox_fifo().unwrap()[0].retry_count, 1);

        // Wait backoff & retry -> succeeds, server gets valid E2EE envelope decryptable by Bob!
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        engine.flush_outbox_once().await;
        assert!(store.list_outbox_fifo().unwrap().is_empty());

        let sent_json = last_sent_body.lock().await.clone();
        assert_eq!(sent_json["clientTempId"].as_str(), Some(tid.as_str()));
        let env: crate::models::E2eeEnvelope =
            serde_json::from_value(sent_json["e2ee"].clone()).unwrap();
        let bob_decrypted = bob
            .decrypt_envelope(&env, "dm:usr_alice_usr_bob", false, None)
            .unwrap();
        assert_eq!(bob_decrypted, "Секрет из RAM");

        // 2. End-to-end E2EE attachment upload (9.2 KB anti-TSPU) + download (9.8 KB) + RAM decrypt!
        let orig_file: Vec<u8> = (0..18_500usize).map(|i| ((i * 13) % 256) as u8).collect();
        engine
            .send_attachment_message(
                "dm:usr_alice_usr_bob",
                "Документ".into(),
                "secret_doc.png".into(),
                "image/png".into(),
                orig_file.clone(),
            )
            .await
            .unwrap();
        engine.flush_outbox_once().await;

        let snap = engine.snapshot_state();
        let dm_msgs = &snap.messages_by_channel["dm:usr_alice_usr_bob"];
        let att_msg = dm_msgs.last().unwrap();
        assert_eq!(att_msg.display_text(), "Документ");
        let meta = att_msg.e2ee_att_meta.as_ref().unwrap().first().unwrap();
        let att = att_msg.attachment.as_ref().unwrap();
        assert_eq!(att.url, "/uploads/file_enc_1.bin");

        let dl = engine
            .download_and_decrypt_attachment(att, Some(meta))
            .await
            .unwrap();
        assert_eq!(dl.file_name, "secret_doc.png");
        assert_eq!(dl.mime_type, "image/png");
        assert_eq!(dl.bytes, orig_file);

        // 3. Delta background sync pulls missed message & online status
        let synced = engine.sync_delta_now().await.unwrap();
        assert_eq!(synced, 1);
        let snap2 = engine.snapshot_state();
        assert!(snap2.is_user_online("usr_bob"));
        assert!(
            snap2.messages_by_channel["general"]
                .iter()
                .any(|m| m.id == "sync_1")
        );
    }

    #[tokio::test]
    async fn voice_token_refresh_and_audio_dm_call_contract() {
        let last_dm_call = Arc::new(tokio::sync::Mutex::new(Value::Null));
        let dm_c = last_dm_call.clone();

        let origin = spawn_session_mock(move |_method, path, body| {
            let dm_ref = dm_c.clone();
            async move {
                if path == "/api/livekit/token" || path == "/api/livekit/refresh" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({
                            "enabled": true,
                            "url": "wss://arlekin.com.ru:8443/livekit",
                            "fallbackUrls": [
                                "wss://pampuganaramon.twilightparadox.com:8443/livekit",
                                "wss://www.arlekin.com.ru/livekit"
                            ],
                            "token": if path.ends_with("refresh") { "jwt_refreshed" } else { "jwt_initial" },
                            "room": "voice-lobby",
                            "expiresInSec": 1800,
                            "iceServers": [{"urls": ["turn:31.57.13.130:3478"]}]
                        }))
                        .unwrap(),
                    );
                }
                if path == "/api/dm/call" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    *dm_ref.lock().await = v;
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true}"#.to_vec(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_voice".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_voice".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);

        let tok = engine.fetch_livekit_token("voice-lobby").await.unwrap();
        assert_eq!(tok.token, "jwt_initial");
        assert_eq!(tok.ttl_seconds, Some(1800));
        assert_eq!(tok.all_ws_urls().len(), 3);
        assert_eq!(tok.all_ws_urls()[0], "wss://arlekin.com.ru:8443/livekit");

        let refreshed = engine.refresh_livekit_token("voice-lobby").await.unwrap();
        assert_eq!(refreshed.token, "jwt_refreshed");

        // Audio DM call MUST pass flat body with action="start" & withVideo=false
        let banner = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", false)
            .await
            .unwrap();
        assert_eq!(banner.channel_id, "dm:usr_a_usr_b");
        assert!(!banner.with_video);
        let sent = last_dm_call.lock().await.clone();
        assert_eq!(sent["action"].as_str(), Some("start"));
        assert_eq!(sent["withVideo"].as_bool(), Some(false));
        assert_eq!(sent["targetUserId"].as_str(), Some("usr_b"));

        // Incoming voice state & speaking updates propagate to AppState
        engine
            .handle_server_event(ServerEvent::VoiceStateUpdate(json!({
                "voice-lobby": [{
                    "id": "usr_b",
                    "displayName": "Bob",
                    "isMuted": false,
                    "hasScreen": true,
                    "sfu": true
                }]
            })))
            .await;
        engine
            .handle_server_event(ServerEvent::VoiceSpeaking(json!({
                "userId": "usr_b",
                "isSpeaking": true
            })))
            .await;

        let snap = engine.snapshot_state();
        let peers = &snap.voice_states["voice-lobby"];
        assert_eq!(peers.len(), 1);
        assert!(peers[0].is_speaking);
        assert!(peers[0].has_screen);
    }

    #[tokio::test]
    async fn chat_parity_reactions_pins_polls_fts5_and_e2ee_safety_number() {
        let http = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let peer_identity = E2eeIdentity::generate().unwrap();
        let peer_pub = peer_identity.public_key_base64().to_string();

        let bundle = BootstrapBundle {
            token: "tok_parity".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: crate::models::InitialDataResponse {
                channels: vec![
                    NexusChannel {
                        id: "general".into(),
                        name: "Основной".into(),
                        kind: "text".into(),
                        ..Default::default()
                    },
                    NexusChannel {
                        id: "dm:usr_a_usr_b".into(),
                        name: "Bob".into(),
                        kind: "dm".into(),
                        ..Default::default()
                    },
                ],
                users: vec![NexusUser {
                    id: "usr_b".into(),
                    username: "bob".into(),
                    display_name: "Bob".into(),
                    e2ee_public_key: Some(peer_pub.clone()),
                    ..Default::default()
                }],
                messages: vec![NexusMessage {
                    id: "msg_1".into(),
                    channel_id: "general".into(),
                    user_id: "usr_b".into(),
                    display_name: "Bob".into(),
                    text: "Привет Astra Nexus FTS5 поиск".into(),
                    timestamp: 1000,
                    ..Default::default()
                }],
                ..Default::default()
            },
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);

        // Persist bootstrap message into SQLite FTS5
        engine
            .store
            .upsert_messages(&engine.snapshot_state().messages_by_channel["general"])
            .unwrap();

        // 1. Delta reaction add + remove
        engine
            .handle_server_event(ServerEvent::ChatReaction(json!({
                "messageId": "msg_1",
                "emoji": "🔥",
                "userId": "usr_b",
                "added": true
            })))
            .await;
        assert_eq!(
            engine.snapshot_state().messages_by_channel["general"][0]
                .reactions
                .as_ref()
                .unwrap()["🔥"],
            vec!["usr_b".to_string()]
        );
        engine
            .handle_server_event(ServerEvent::ChatReaction(json!({
                "messageId": "msg_1",
                "emoji": "🔥",
                "userId": "usr_b",
                "added": false
            })))
            .await;
        assert!(
            engine.snapshot_state().messages_by_channel["general"][0]
                .reactions
                .as_ref()
                .unwrap()
                .is_empty()
        );

        // 2. Pin & unpin
        engine
            .handle_server_event(ServerEvent::ChatPinMessage(json!({
                "channelId": "general",
                "messageId": "msg_1",
                "authorName": "Bob",
                "previewText": "Привет Astra Nexus FTS5 поиск",
                "timestamp": 1000,
                "pinned": true
            })))
            .await;
        assert_eq!(engine.snapshot_state().pinned_messages["general"].len(), 1);
        engine
            .handle_server_event(ServerEvent::ChatPinMessage(json!({
                "channelId": "general",
                "messageId": "msg_1",
                "pinned": false
            })))
            .await;
        assert!(
            !engine
                .snapshot_state()
                .pinned_messages
                .contains_key("general")
        );

        // 3. Poll update
        engine
            .handle_server_event(ServerEvent::ChatPollUpdated(json!({
                "channelId": "general",
                "messageId": "msg_1",
                "poll": {
                    "id": "poll_1",
                    "question": "Выкатываем Rust?",
                    "options": [{ "id": "opt_1", "text": "Да!", "count": 5, "voterIds": ["usr_b"] }],
                    "totalVotes": 5
                }
            })))
            .await;
        assert_eq!(
            engine.snapshot_state().messages_by_channel["general"][0]
                .poll
                .as_ref()
                .unwrap()
                .total_votes,
            5
        );

        // 3b. Tic-Tac-Toe game update
        engine
            .handle_server_event(ServerEvent::ChatGameUpdated(json!({
                "channelId": "general",
                "messageId": "msg_1",
                "game": {
                    "kind": "ttt",
                    "board": ["X", null, "O", null, "X", null, null, null, null],
                    "xUserId": "usr_a",
                    "xName": "Alice",
                    "oUserId": "usr_b",
                    "oName": "Bob",
                    "turn": "O",
                    "winner": null,
                    "winningLine": []
                }
            })))
            .await;
        let updated_game = engine.snapshot_state().messages_by_channel["general"][0]
            .game
            .clone()
            .expect("game updated");
        assert_eq!(updated_game.kind, "ttt");
        assert_eq!(updated_game.turn, "O");
        assert_eq!(updated_game.board[0].as_deref(), Some("X"));

        // 4. Local FTS5 search
        let hits = engine
            .search_messages_local("FTS5", Some("general"), 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "msg_1");

        // 5. E2EE Safety Number + TOFU e2ee_peer_pins verification
        let info = engine
            .inspect_dm_safety_info("dm:usr_b_usr_a")
            .expect("safety info");
        assert_eq!(info.fingerprint.emojis.len(), 6);
        assert_eq!(info.fingerprint.groups.len(), 6);
        assert!(!info.pin_status.verified);
        assert!(!info.pin_status.key_changed);

        let verified = engine.verify_dm_peer_key("dm:usr_a_usr_b").unwrap();
        assert!(verified.pin_status.verified);
    }

    #[tokio::test]
    async fn outbox_blocks_unencrypted_e2ee_placeholder_after_restart_and_removes_reconciled_rows()
    {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let send_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = send_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = hits_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    h.fetch_add(1, Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let now = unix_now_ms();

        // Simulate persisted E2EE outbox row after app restart (ram_e2ee_outbox is EMPTY!)
        let persisted_req = SendMessageRequest {
            channel_id: "dm:usr_a_usr_b".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            client_temp_id: Some("tmp_restart_e2ee".into()),
            internal_requires_e2ee: Some(true),
            ..Default::default()
        };
        store
            .enqueue_outbox(&crate::models::OutboxItem {
                client_temp_id: "tmp_restart_e2ee".into(),
                channel_id: "dm:usr_a_usr_b".into(),
                text: "🔒 Зашифрованное сообщение".into(),
                payload_json: serde_json::to_string(&persisted_req).unwrap(),
                state: OutboxState::Queued,
                retry_count: 0,
                last_error: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        // Also seed a normal outbox row that will be reconciled via incoming Socket.IO message
        let reconciled_req = SendMessageRequest {
            channel_id: "general".into(),
            text: "Already on server".into(),
            client_temp_id: Some("tmp_reconciled_1".into()),
            ..Default::default()
        };
        store
            .enqueue_outbox(&crate::models::OutboxItem {
                client_temp_id: "tmp_reconciled_1".into(),
                channel_id: "general".into(),
                text: "Already on server".into(),
                payload_json: serde_json::to_string(&reconciled_req).unwrap(),
                state: OutboxState::Queued,
                retry_count: 0,
                last_error: None,
                created_at: now + 1,
                updated_at: now + 1,
            })
            .unwrap();

        let bundle = BootstrapBundle {
            token: "tok_outbox".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: crate::models::InitialDataResponse::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);

        // 1. Incoming real server message with matching clientTempId MUST delete SQLite outbox row!
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "srv_msg_99",
                "clientTempId": "tmp_reconciled_1",
                "channelId": "general",
                "userId": "usr_a",
                "displayName": "Alice",
                "text": "Already on server",
                "timestamp": now + 100
            })))
            .await;
        assert!(
            !store
                .list_outbox_fifo()
                .unwrap()
                .iter()
                .any(|o| o.client_temp_id == "tmp_reconciled_1"),
            "reconciled message must be removed from SQLite outbox"
        );

        // 2. Flushing outbox MUST NOT send unencrypted E2EE placeholder over HTTP!
        engine.flush_outbox_once().await;
        assert_eq!(
            send_hits.load(Ordering::SeqCst),
            0,
            "E2EE placeholder MUST NEVER be transmitted unencrypted after restart"
        );
        assert!(
            store.list_outbox_fifo().unwrap().is_empty(),
            "orphaned post-restart E2EE outbox row must be removed"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn start_subscribes_realtime_before_starting_and_delivers_user_login() {
        let user_login_hits = Arc::new(AtomicUsize::new(0));
        let login_c = user_login_hits.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let hits = login_c.clone();
            async move {
                if path.starts_with("/socket.io/") {
                    if method == "GET" && !path.contains("sid=") {
                        return (
                            200,
                            vec![],
                            br#"0{"sid":"sess_sub_1","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#.to_vec(),
                        );
                    }
                    if method == "POST" {
                        let text = String::from_utf8_lossy(&body);
                        if text.contains("user:login") {
                            hits.fetch_add(1, Ordering::SeqCst);
                        }
                        return (200, vec![], b"ok".to_vec());
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    return (200, vec![], b"6".to_vec());
                }
                (404, vec![], Vec::new())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_sub_race".into()));
        http.set_route_16k_capped(true);
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_sub_race".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);
        engine.start();

        // Consumer MUST already be subscribed before realtime connection task can emit Connected.
        assert!(
            engine.realtime.subscriber_count() >= 1,
            "realtime consumer must be subscribed synchronously before realtime.start()"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if engine.snapshot_state().realtime_connected
                && user_login_hits.load(Ordering::SeqCst) >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(engine.snapshot_state().realtime_connected);
        assert!(user_login_hits.load(Ordering::SeqCst) >= 1);
        engine.stop();
    }

    #[tokio::test]
    async fn e2ee_reply_snippet_is_scrubbed_from_outbox_sqlite_and_wire() {
        let captured_wire_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let bodies_c = captured_wire_bodies.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let bodies = bodies_c.clone();
            async move {
                if method == "POST" && path == "/api/messages/send" {
                    let body_str = String::from_utf8_lossy(&body).to_string();
                    bodies.lock().push(body_str.clone());
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let resp = json!({
                        "message": {
                            "id": "srv_e2ee_reply_1",
                            "channelId": v["channelId"],
                            "userId": "usr_a",
                            "displayName": "Alice",
                            "text": v["text"],
                            "timestamp": 2000,
                            "clientTempId": v["clientTempId"],
                            "e2ee": v["e2ee"],
                            "replyTo": v["replyTo"],
                        }
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let my_id = Arc::new(E2eeIdentity::generate().unwrap());
        let peer_id = Arc::new(E2eeIdentity::generate().unwrap());

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_e2ee_reply".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_a".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            e2ee_public_key: Some(my_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let peer = NexusUser {
            id: "usr_b".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some(peer_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let bundle = BootstrapBundle {
            token: "tok_e2ee_reply".into(),
            user: me.clone(),
            e2ee_identity: my_id,
            initial_data: crate::models::InitialDataResponse {
                user: Some(me),
                users: vec![peer.clone()],
                ..Default::default()
            },
            contacts: vec![peer],
            offline_cached: false,
        };

        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);
        let secret_snippet = "UltraSecretReplyPlaintext42";

        engine
            .send_text_message_with_reply(
                "dm:usr_a_usr_b",
                "Secret follow-up".into(),
                Some(ReplyToInfo {
                    id: Some("msg_orig".into()),
                    author_name: "Bob".into(),
                    snippet: secret_snippet.into(),
                }),
            )
            .await
            .expect("queue e2ee reply");

        // 1. SQLite outbox.payload_json MUST NOT contain plaintext reply snippet
        let outbox = store.list_outbox_fifo().unwrap();
        assert_eq!(outbox.len(), 1);
        assert!(
            !outbox[0].payload_json.contains(secret_snippet),
            "E2EE reply snippet leaked into SQLite outbox.payload_json: {}",
            outbox[0].payload_json
        );

        // 2. SQLite messages.raw_json (optimistic) MUST NOT contain plaintext reply snippet
        let disk_before = store.list_messages_raw_json("dm:usr_a_usr_b", 10).unwrap();
        assert!(
            disk_before.iter().all(|raw| !raw.contains(secret_snippet)),
            "E2EE reply snippet leaked into SQLite messages.raw_json: {disk_before:?}"
        );

        // 3. Wire body sent to POST /api/messages/send MUST NOT contain plaintext reply snippet
        engine.flush_outbox_once().await;
        let sent_bodies = captured_wire_bodies.lock().clone();
        assert_eq!(sent_bodies.len(), 1);
        assert!(
            !sent_bodies[0].contains(secret_snippet),
            "E2EE reply snippet leaked in plaintext over HTTP wire: {}",
            sent_bodies[0]
        );

        // 4. Direct SQLite upsert of an E2EE or View-Once message with reply_to.snippet must scrub it
        let raw_e2ee = NexusMessage {
            id: "srv_direct_e2ee".into(),
            channel_id: "dm:usr_a_usr_b".into(),
            user_id: "usr_b".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            timestamp: 3000,
            e2ee: Some(crate::models::E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "aaaa".into(),
                ct: "bbbb".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            reply_to: Some(ReplyToInfo {
                id: Some("msg_orig".into()),
                author_name: "Alice".into(),
                snippet: "ServerEchoedSecret99".into(),
            }),
            ..Default::default()
        };
        store.upsert_message(&raw_e2ee).unwrap();
        let disk_after = store.list_messages_raw_json("dm:usr_a_usr_b", 20).unwrap();
        assert!(
            disk_after
                .iter()
                .all(|raw| !raw.contains("ServerEchoedSecret99")),
            "E2EE reply_to.snippet was not scrubbed by scrub_for_offline_storage: {disk_after:?}"
        );
    }

    #[tokio::test]
    async fn flush_outbox_skips_reconciled_items_and_never_corrupts_delivered_messages() {
        let sent_temp_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let m1_in_flight = Arc::new(Notify::new());
        let release_m1 = Arc::new(Notify::new());
        let m4_in_flight = Arc::new(Notify::new());
        let release_m4 = Arc::new(Notify::new());

        let sent_c = sent_temp_ids.clone();
        let m1_in_c = m1_in_flight.clone();
        let m1_rel_c = release_m1.clone();
        let m4_in_c = m4_in_flight.clone();
        let m4_rel_c = release_m4.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let sent = sent_c.clone();
            let m1_in = m1_in_c.clone();
            let m1_rel = m1_rel_c.clone();
            let m4_in = m4_in_c.clone();
            let m4_rel = m4_rel_c.clone();
            async move {
                if method == "POST" && path == "/api/messages/send" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let tid = v["clientTempId"].as_str().unwrap_or("").to_string();
                    let text = v["text"].as_str().unwrap_or("").to_string();
                    sent.lock().push(tid.clone());

                    if text == "first_msg" {
                        m1_in.notify_one();
                        m1_rel.notified().await;
                    } else if text == "fourth_msg" {
                        m4_in.notify_one();
                        m4_rel.notified().await;
                        return (502, vec![], b"gateway timeout after persist".to_vec());
                    }

                    let resp = json!({
                        "message": {
                            "id": format!("srv_{tid}"),
                            "channelId": v["channelId"],
                            "userId": "usr_a",
                            "displayName": "Alice",
                            "text": v["text"],
                            "timestamp": 2000,
                            "clientTempId": tid,
                        }
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let my_id = Arc::new(E2eeIdentity::generate().unwrap());
        let peer_id = Arc::new(E2eeIdentity::generate().unwrap());
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_race".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_a".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            e2ee_public_key: Some(my_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let peer = NexusUser {
            id: "usr_b".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some(peer_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let bundle = BootstrapBundle {
            token: "tok_race".into(),
            user: me.clone(),
            e2ee_identity: my_id,
            initial_data: crate::models::InitialDataResponse {
                user: Some(me),
                users: vec![peer.clone()],
                ..Default::default()
            },
            contacts: vec![peer],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);

        // Part A: Queue M1 (plain), M2 (plain), M3 (E2EE)
        let tid1 = engine
            .send_text_message("general", "first_msg".into())
            .await
            .unwrap();
        let tid2 = engine
            .send_text_message("general", "second_msg".into())
            .await
            .unwrap();
        let tid3 = engine
            .send_text_message("dm:usr_a_usr_b", "secret_third".into())
            .await
            .unwrap();

        let eng_flush = engine.clone();
        let flush_task = tokio::spawn(async move {
            eng_flush.flush_outbox_once().await;
        });

        // Wait until M1 is in-flight (items snapshot [M1, M2, M3] already loaded)
        m1_in_flight.notified().await;

        // Reconcile M2 and M3 via Socket.IO before M1 finishes
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "srv_reconciled_m2",
                "channelId": "general",
                "userId": "usr_a",
                "displayName": "Alice",
                "text": "second_msg",
                "timestamp": 2002,
                "clientTempId": tid2,
            })))
            .await;
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "srv_reconciled_m3",
                "channelId": "dm:usr_a_usr_b",
                "userId": "usr_a",
                "displayName": "Alice",
                "text": "🔒 Зашифрованное сообщение",
                "timestamp": 2003,
                "clientTempId": tid3,
            })))
            .await;

        release_m1.notify_one();
        flush_task.await.unwrap();

        assert_eq!(
            *sent_temp_ids.lock(),
            vec![tid1.clone()],
            "reconciled M2/M3 must not be re-sent from stale outbox snapshot"
        );
        let snap_a = engine.snapshot_state();
        let m3_state = snap_a
            .messages_by_channel
            .get("dm:usr_a_usr_b")
            .unwrap()
            .iter()
            .find(|m| m.id == "srv_reconciled_m3")
            .unwrap();
        assert!(
            m3_state.delivery_state.is_none(),
            "already-delivered E2EE message M3 was corrupted to {:?}",
            m3_state.delivery_state
        );

        // Part B: Single message M4 reconciled via Socket.IO before HTTP returns 502
        let tid4 = engine
            .send_text_message("general", "fourth_msg".into())
            .await
            .unwrap();
        let eng_flush2 = engine.clone();
        let flush_task2 = tokio::spawn(async move {
            eng_flush2.flush_outbox_once().await;
        });
        m4_in_flight.notified().await;

        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "srv_reconciled_m4",
                "channelId": "general",
                "userId": "usr_a",
                "displayName": "Alice",
                "text": "fourth_msg",
                "timestamp": 2004,
                "clientTempId": tid4,
            })))
            .await;
        release_m4.notify_one();
        flush_task2.await.unwrap();

        assert!(
            store.list_outbox_fifo().unwrap().is_empty(),
            "reconciled outbox item M4 must stay removed after late HTTP 502"
        );
        let snap_b = engine.snapshot_state();
        let m4_state = snap_b
            .messages_by_channel
            .get("general")
            .unwrap()
            .iter()
            .find(|m| m.id == "srv_reconciled_m4")
            .unwrap();
        assert!(
            m4_state.delivery_state.is_none(),
            "already-delivered message M4 was corrupted to {:?}",
            m4_state.delivery_state
        );
    }

    #[tokio::test]
    async fn flush_outbox_preserves_per_channel_fifo_on_retry_without_blocking_other_channels() {
        let delivered = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let m1_attempts = Arc::new(AtomicUsize::new(0));
        let del_c = delivered.clone();
        let m1_c = m1_attempts.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let del = del_c.clone();
            let m1_att = m1_c.clone();
            async move {
                if method == "POST" && path == "/api/messages/send" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let ch = v["channelId"].as_str().unwrap_or("").to_string();
                    let text = v["text"].as_str().unwrap_or("").to_string();
                    let tid = v["clientTempId"].as_str().unwrap_or("").to_string();

                    if text == "M1_first" && m1_att.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (502, vec![], b"temporary 502".to_vec());
                    }

                    del.lock().push((ch.clone(), text.clone()));
                    let resp = json!({
                        "message": {
                            "id": format!("srv_{tid}"),
                            "channelId": ch,
                            "userId": "usr_a",
                            "displayName": "Alice",
                            "text": text,
                            "timestamp": 2000,
                            "clientTempId": tid,
                        }
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&resp).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_fifo".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_fifo".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);

        let tid1 = engine
            .send_text_message("general", "M1_first".into())
            .await
            .unwrap();
        let _tid2 = engine
            .send_text_message("general", "M2_second".into())
            .await
            .unwrap();
        let _tid3 = engine
            .send_text_message("other", "M3_other".into())
            .await
            .unwrap();

        // Flush 1: M1 gets 502 -> M2 in "general" MUST wait, M3 in "other" proceeds
        engine.flush_outbox_once().await;
        assert_eq!(
            *delivered.lock(),
            vec![("other".to_string(), "M3_other".to_string())],
            "M2 in 'general' must not leapfrog transiently failed M1"
        );

        // Flush 2 immediately during M1's backoff window -> M2 STILL must not leapfrog M1
        engine.flush_outbox_once().await;
        assert_eq!(
            *delivered.lock(),
            vec![("other".to_string(), "M3_other".to_string())],
            "M2 in 'general' must not leapfrog M1 while M1 is in backoff"
        );

        // Expire M1's backoff and flush again -> M1 then M2 strictly in FIFO order
        store
            .update_outbox_state(&tid1, OutboxState::Failed, 1, Some("502"), 0)
            .unwrap();
        engine.flush_outbox_once().await;
        assert_eq!(
            *delivered.lock(),
            vec![
                ("other".to_string(), "M3_other".to_string()),
                ("general".to_string(), "M1_first".to_string()),
                ("general".to_string(), "M2_second".to_string()),
            ]
        );
        assert!(store.list_outbox_fifo().unwrap().is_empty());
    }

    #[tokio::test]
    async fn terminal_outbox_failures_clean_sqlite_tmp_rows_and_unacked_messages_skip_fts5() {
        let origin = spawn_session_mock(|method, path, body| async move {
            if method == "POST" && path == "/api/messages/send" {
                let v: Value = serde_json::from_slice(&body).unwrap();
                if v["channelId"].as_str() == Some("general") {
                    return (400, vec![], br#"{"error":"message rejected"}"#.to_vec());
                }
                let tid = v["clientTempId"].as_str().unwrap_or("");
                let resp = json!({
                    "message": {
                        "id": format!("srv_{tid}"),
                        "channelId": v["channelId"],
                        "userId": "usr_a",
                        "displayName": "Alice",
                        "text": v["text"],
                        "timestamp": 2000,
                        "clientTempId": tid,
                        "e2ee": v["e2ee"],
                    }
                });
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::to_vec(&resp).unwrap(),
                );
            }
            (404, vec![], b"{}".to_vec())
        })
        .await;

        let my_id = Arc::new(E2eeIdentity::generate().unwrap());
        let peer_id = Arc::new(E2eeIdentity::generate().unwrap());
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_clean".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_a".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            e2ee_public_key: Some(my_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let peer = NexusUser {
            id: "usr_b".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some(peer_id.public_key_base64().to_string()),
            ..Default::default()
        };
        let bundle = BootstrapBundle {
            token: "tok_clean".into(),
            user: me.clone(),
            e2ee_identity: my_id,
            initial_data: crate::models::InitialDataResponse {
                user: Some(me),
                users: vec![peer.clone()],
                ..Default::default()
            },
            contacts: vec![peer],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store.clone(), bundle);

        // 1. Unacked optimistic rows (both plain and E2EE) MUST NOT be indexed in FTS5
        let plain_tid = engine
            .send_text_message("general", "OptimisticUnackedToken777".into())
            .await
            .unwrap();
        let _e2ee_tid = engine
            .send_text_message("dm:usr_a_usr_b", "SecretPendingMsg".into())
            .await
            .unwrap();
        assert!(
            store
                .search_messages_fts("OptimisticUnackedToken777", None, 10)
                .unwrap()
                .is_empty(),
            "unacked optimistic plaintext tmp_ row must not be indexed in FTS5"
        );
        assert!(
            store
                .search_messages_fts("Зашифрованное", None, 10)
                .unwrap()
                .is_empty(),
            "unacked optimistic E2EE tmp_ row must not be indexed in FTS5"
        );

        // 2. Seed an exhausted retry_count=8 row and a post-restart orphaned E2EE row in SQLite
        store
            .upsert_message(&NexusMessage {
                id: "tmp_exhausted_8".into(),
                channel_id: "general".into(),
                user_id: "usr_a".into(),
                text: "ExhaustedRetryMsg".into(),
                timestamp: 1500,
                client_temp_id: Some("tmp_exhausted_8".into()),
                delivery_state: Some(crate::models::DeliveryState::Sending),
                ..Default::default()
            })
            .unwrap();
        store
            .enqueue_outbox(&crate::models::OutboxItem {
                client_temp_id: "tmp_exhausted_8".into(),
                channel_id: "general".into(),
                text: "ExhaustedRetryMsg".into(),
                payload_json: serde_json::to_string(&SendMessageRequest {
                    channel_id: "general".into(),
                    text: "ExhaustedRetryMsg".into(),
                    client_temp_id: Some("tmp_exhausted_8".into()),
                    ..Default::default()
                })
                .unwrap(),
                state: OutboxState::Failed,
                retry_count: 8,
                last_error: Some("network".into()),
                created_at: 1500,
                updated_at: 1500,
            })
            .unwrap();

        store
            .upsert_message(&NexusMessage {
                id: "tmp_orphan_e2ee".into(),
                channel_id: "dm:usr_a_usr_b".into(),
                user_id: "usr_a".into(),
                text: "🔒 Зашифрованное сообщение".into(),
                timestamp: 1600,
                client_temp_id: Some("tmp_orphan_e2ee".into()),
                delivery_state: Some(crate::models::DeliveryState::Sending),
                ..Default::default()
            })
            .unwrap();
        store
            .enqueue_outbox(&crate::models::OutboxItem {
                client_temp_id: "tmp_orphan_e2ee".into(),
                channel_id: "dm:usr_a_usr_b".into(),
                text: "🔒 Зашифрованное сообщение".into(),
                payload_json: serde_json::to_string(&SendMessageRequest {
                    channel_id: "dm:usr_a_usr_b".into(),
                    text: "🔒 Зашифрованное сообщение".into(),
                    client_temp_id: Some("tmp_orphan_e2ee".into()),
                    internal_requires_e2ee: Some(true),
                    ..Default::default()
                })
                .unwrap(),
                state: OutboxState::Queued,
                retry_count: 0,
                last_error: None,
                created_at: 1600,
                updated_at: 1600,
            })
            .unwrap();

        // Flush: plain_tid gets HTTP 400 (terminal), tmp_exhausted_8 has retry_count>=8, tmp_orphan_e2ee has no RAM plaintext
        engine.flush_outbox_once().await;

        assert!(
            store.list_outbox_fifo().unwrap().is_empty(),
            "all terminal/exhausted outbox rows must be removed from SQLite outbox"
        );
        let gen_msgs = store.list_messages("general", 20).unwrap();
        assert!(
            !gen_msgs.iter().any(|m| m.id == plain_tid),
            "HTTP 400 terminally failed tmp_ row must be deleted from SQLite messages"
        );
        assert!(
            !gen_msgs.iter().any(|m| m.id == "tmp_exhausted_8"),
            "retry_count>=8 exhausted tmp_ row must be deleted from SQLite messages"
        );
        let dm_msgs = store.list_messages("dm:usr_a_usr_b", 20).unwrap();
        assert!(
            !dm_msgs.iter().any(|m| m.id == "tmp_orphan_e2ee"),
            "orphaned post-restart E2EE tmp_ row must be deleted from SQLite messages"
        );
    }

    #[test]
    fn session_engine_start_on_from_non_tokio_thread_does_not_panic() {
        assert!(tokio::runtime::Handle::try_current().is_err());

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let http = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_sync_start".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: crate::models::InitialDataResponse::default(),
            contacts: vec![],
            offline_cached: false,
        };

        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);
        assert!(tokio::runtime::Handle::try_current().is_err());

        engine.start_on(rt.handle());
        assert!(tokio::runtime::Handle::try_current().is_err());

        engine.stop();
        rt.shutdown_timeout(std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn restart_and_relogin_preserve_read_state_and_count_only_new_messages() {
        let store = LocalStore::open_in_memory().unwrap();
        let e2ee = Arc::new(E2eeIdentity::generate().unwrap());
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            ..Default::default()
        };
        let channels = vec![
            NexusChannel {
                id: "general".into(),
                name: "Основной".into(),
                kind: "text".into(),
                ..Default::default()
            },
            NexusChannel {
                id: "dev".into(),
                name: "Разработка".into(),
                kind: "text".into(),
                ..Default::default()
            },
            NexusChannel {
                id: "dm:usr_bob_usr_me".into(),
                name: "Bob".into(),
                kind: "dm".into(),
                member_ids: vec!["usr_me".into(), "usr_bob".into()],
                ..Default::default()
            },
        ];

        // 1. Seed initial history into SQLite and run first bootstrap
        let old_msgs: Vec<NexusMessage> = (1..=5)
            .map(|i| NexusMessage {
                id: format!("bob_{i}"),
                channel_id: "dm:usr_bob_usr_me".into(),
                user_id: "usr_bob".into(),
                text: format!("Old DM {i}"),
                timestamp: i * 600,
                ..Default::default()
            })
            .chain((1..=5).map(|i| NexusMessage {
                id: format!("dev_{i}"),
                channel_id: "dev".into(),
                user_id: "usr_bob".into(),
                text: format!("Old Dev {i}"),
                timestamp: i * 500,
                ..Default::default()
            }))
            .collect();
        store.upsert_channels(&channels).unwrap();
        store.upsert_messages(&old_msgs).unwrap();

        let http1 = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine1 = AstraSessionEngine::from_bootstrap(
            http1,
            store.clone(),
            BootstrapBundle {
                token: "tok_1".into(),
                user: me.clone(),
                e2ee_identity: e2ee.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me.clone()),
                    channels: channels.clone(),
                    messages: old_msgs.clone(),
                    ..Default::default()
                },
                contacts: vec![bob.clone()],
                offline_cached: false,
            },
        );
        // First bootstrap without server readReceipts must establish baseline (0 unread on old history)
        let st1 = engine1.snapshot_state();
        assert_eq!(st1.unread_counts.get("dm:usr_bob_usr_me"), Some(&0));
        assert_eq!(st1.unread_counts.get("dev"), Some(&0));

        // Open Bob's DM to explicitly advance and persist read cursor up to 3000
        engine1.select_channel("dm:usr_bob_usr_me").await;

        // 2. Simulate full app restart (same SQLite, empty server readReceipts, cached old messages)
        let http2 = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine2 = AstraSessionEngine::from_bootstrap(
            http2,
            store.clone(),
            BootstrapBundle {
                token: "tok_2".into(),
                user: me.clone(),
                e2ee_identity: e2ee.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me.clone()),
                    channels: channels.clone(),
                    messages: old_msgs.clone(),
                    ..Default::default()
                },
                contacts: vec![bob.clone()],
                offline_cached: false,
            },
        );
        let st2 = engine2.snapshot_state();
        assert_eq!(st2.unread_counts.get("dm:usr_bob_usr_me"), Some(&0));
        assert_eq!(st2.unread_counts.get("dev"), Some(&0));

        // 3. Simulate full logout + re-login (`wipe_sensitive_session_data`) where server omits
        // readReceipts but sends old read msgs (<=3000), own newer msg (3500), and 1 new peer msg (4000)
        store.wipe_sensitive_session_data().unwrap();
        let mut relogin_msgs = old_msgs;
        relogin_msgs.push(NexusMessage {
            id: "my_3500".into(),
            channel_id: "dm:usr_bob_usr_me".into(),
            user_id: "usr_me".into(),
            text: "My own message".into(),
            timestamp: 3500,
            ..Default::default()
        });
        relogin_msgs.push(NexusMessage {
            id: "bob_4000".into(),
            channel_id: "dm:usr_bob_usr_me".into(),
            user_id: "usr_bob".into(),
            text: "Brand new message after logout".into(),
            timestamp: 4000,
            ..Default::default()
        });

        let http3 = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine3 = AstraSessionEngine::from_bootstrap(
            http3,
            store,
            BootstrapBundle {
                token: "tok_3".into(),
                user: me.clone(),
                e2ee_identity: e2ee,
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels,
                    messages: relogin_msgs,
                    ..Default::default()
                },
                contacts: vec![bob],
                offline_cached: false,
            },
        );
        let st3 = engine3.snapshot_state();
        assert_eq!(
            st3.unread_counts.get("dm:usr_bob_usr_me"),
            Some(&1),
            "only the new peer message after persisted cursor (ts=4000) must be unread"
        );
        assert_eq!(st3.unread_counts.get("dev"), Some(&0));
    }

    #[tokio::test]
    async fn toggle_pin_message_redacts_e2ee_preview_in_state_and_payload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = captured_bodies.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let sink = captured_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some((_, body)) = raw.split_once("\r\n\r\n") {
                        sink.lock().push(body.to_string());
                    }
                    let resp_body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
        http.set_bearer_token(Some("tok_pin".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some("BPublicKey123".into()),
            ..Default::default()
        };
        let e2ee_dm_id = "dm:usr_bob_usr_me";
        let channels = vec![
            NexusChannel {
                id: "general".into(),
                name: "Основной".into(),
                kind: "text".into(),
                ..Default::default()
            },
            NexusChannel {
                id: e2ee_dm_id.into(),
                name: "Bob".into(),
                kind: "dm".into(),
                member_ids: vec!["usr_me".into(), "usr_bob".into()],
                ..Default::default()
            },
        ];
        let messages = vec![
            NexusMessage {
                id: "m_dm_secret".into(),
                channel_id: e2ee_dm_id.into(),
                user_id: "usr_bob".into(),
                text: "[🔒 Зашифрованное сообщение]".into(),
                decrypted_text: Some("секретный пароль от сейфа".into()),
                e2ee: Some(crate::models::E2eeEnvelope {
                    alg: "P256-AES256GCM".into(),
                    iv: "iv_test".into(),
                    ct: "ct_test".into(),
                    sender_pub: None,
                    recipient_pub: None,
                    envelopes: None,
                }),
                timestamp: 1000,
                ..Default::default()
            },
            NexusMessage {
                id: "m_pub_1".into(),
                channel_id: "general".into(),
                user_id: "usr_bob".into(),
                text: "Обычный открытый текст".into(),
                timestamp: 2000,
                ..Default::default()
            },
        ];
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_pin".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels,
                    messages,
                    ..Default::default()
                },
                contacts: vec![bob],
                offline_cached: false,
            },
        );

        engine
            .toggle_pin_message(
                e2ee_dm_id,
                "m_dm_secret",
                true,
                "Bob".into(),
                "секретный пароль от сейфа".into(),
                1000,
            )
            .await;
        engine
            .toggle_pin_message(
                "general",
                "m_pub_1",
                true,
                "Bob".into(),
                "Обычный открытый текст".into(),
                2000,
            )
            .await;

        let st = engine.snapshot_state();
        let dm_pin = &st.pinned_messages.get(e2ee_dm_id).unwrap()[0];
        assert_eq!(dm_pin.preview_text, "🔒 Зашифрованное сообщение");
        let pub_pin = &st.pinned_messages.get("general").unwrap()[0];
        assert_eq!(pub_pin.preview_text, "Обычный открытый текст");

        let bodies = captured_bodies.lock();
        let joined = bodies.join("\n");
        assert!(
            !joined.contains("секретный пароль от сейфа"),
            "outbound pin payload leaked E2EE plaintext: {joined}"
        );
        assert!(joined.contains("🔒 Зашифрованное сообщение"));
        assert!(joined.contains("Обычный открытый текст"));

        srv.abort();
    }

    #[tokio::test]
    async fn sync_delta_now_revokes_session_on_401_and_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (status_line, expect_ban) in [
            ("401 Unauthorized", false),
            ("403 Forbidden", false),
            ("403 Forbidden", true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status_owned = status_line.to_string();
            let srv = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let st_line = status_owned.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 2048];
                        let _ = sock.read(&mut buf).await;
                        let body = if expect_ban {
                            r#"{"error":"Ваш аккаунт заблокирован"}"#
                        } else {
                            r#"{"error":"session expired"}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 {st_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
            let store = LocalStore::open_in_memory().unwrap();
            let me = NexusUser {
                id: "usr_me".into(),
                username: "me".into(),
                display_name: "Me".into(),
                ..Default::default()
            };
            let engine = AstraSessionEngine::from_bootstrap(
                http,
                store,
                BootstrapBundle {
                    token: "tok_sync_err".into(),
                    user: me.clone(),
                    e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                    initial_data: crate::models::InitialDataResponse {
                        user: Some(me),
                        ..Default::default()
                    },
                    contacts: vec![],
                    offline_cached: false,
                },
            );
            let mut rx = engine.subscribe_ui();
            let err = engine.sync_delta_now().await.unwrap_err();
            if expect_ban {
                assert!(matches!(err, CoreError::Banned(_)));
                let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(ev, SessionUiEvent::AccountBanned(_)));
            } else {
                assert!(matches!(err, CoreError::Unauthorized));
                let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(ev, SessionUiEvent::SessionRevoked));
            }
            srv.abort();
        }
    }

    #[tokio::test]
    async fn sync_delta_now_does_not_revoke_or_ban_on_html_or_ban_substring_401_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (status_line, content_type, body, expect_http_status) in [
            (
                "401 Unauthorized",
                "text/html",
                "<html>Captive portal 401 Unauthorized</html>",
                false,
            ),
            (
                "403 Forbidden",
                "text/html",
                "<html>WAF 403 banner/bandwidth block</html>",
                false,
            ),
            (
                "403 Forbidden",
                "application/json",
                r#"{"error":"banner upload quota exceeded"}"#,
                true,
            ),
            (
                "403 Forbidden",
                "application/json",
                r#"{"error":"bandwidth limit reached"}"#,
                true,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let st_owned = status_line.to_string();
            let ct_owned = content_type.to_string();
            let body_owned = body.to_string();
            let srv = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let st_line = st_owned.clone();
                    let ct = ct_owned.clone();
                    let b = body_owned.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 2048];
                        let _ = sock.read(&mut buf).await;
                        let resp = format!(
                            "HTTP/1.1 {st_line}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
            let store = LocalStore::open_in_memory().unwrap();
            let me = NexusUser {
                id: "usr_me".into(),
                username: "me".into(),
                display_name: "Me".into(),
                ..Default::default()
            };
            let engine = AstraSessionEngine::from_bootstrap(
                http,
                store,
                BootstrapBundle {
                    token: "tok_captive_403".into(),
                    user: me.clone(),
                    e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                    initial_data: crate::models::InitialDataResponse {
                        user: Some(me),
                        ..Default::default()
                    },
                    contacts: vec![],
                    offline_cached: false,
                },
            );
            let mut rx = engine.subscribe_ui();
            let err = engine.sync_delta_now().await.unwrap_err();
            if expect_http_status {
                assert!(matches!(err, CoreError::HttpStatus { status: 403, .. }));
            } else {
                assert!(!matches!(
                    err,
                    CoreError::Unauthorized | CoreError::Banned(_)
                ));
            }
            let maybe_ev = tokio::time::timeout(Duration::from_millis(80), rx.recv()).await;
            assert!(
                !matches!(
                    maybe_ev,
                    Ok(Ok(
                        SessionUiEvent::SessionRevoked | SessionUiEvent::AccountBanned(_)
                    ))
                ),
                "unexpected session revocation or ban event for `{body}`"
            );
            srv.abort();
        }
    }

    #[tokio::test]
    async fn duplicate_incoming_and_parallel_calls_are_guarded_and_clear_voice_prevents_ghost() {
        let http = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_a".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_call_guard".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );
        let mut rx = engine.subscribe_ui();

        // 1. Incoming call sets ringing banner and emits IncomingCall once; duplicate is ignored
        engine
            .handle_server_event(ServerEvent::DmIncomingCall(json!({
                "callId": "c1",
                "channelId": "dm:usr_a_usr_b",
                "callerId": "usr_b",
                "callerName": "Bob",
                "withVideo": false
            })))
            .await;
        engine
            .handle_server_event(ServerEvent::DmIncomingCall(json!({
                "callId": "c1",
                "channelId": "dm:usr_a_usr_b",
                "callerId": "usr_b",
                "callerName": "Bob",
                "withVideo": false
            })))
            .await;

        let mut incoming_events = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, SessionUiEvent::IncomingCall(_)) {
                incoming_events += 1;
            }
        }
        assert_eq!(incoming_events, 1, "duplicate call event must not re-ring");

        // 2. Starting an outgoing call while incoming is active MUST be rejected
        let parallel_err = engine
            .start_dm_call("dm:usr_a_usr_c", "usr_c", false)
            .await
            .unwrap_err();
        assert!(matches!(parallel_err, CoreError::InvalidArgument(_)));

        // 3. Another caller calling while already ringing must NOT overwrite active incoming call
        engine
            .handle_server_event(ServerEvent::DmIncomingCall(json!({
                "callId": "c2",
                "channelId": "dm:usr_a_usr_c",
                "callerId": "usr_c",
                "callerName": "Charlie",
                "withVideo": false
            })))
            .await;
        assert_eq!(
            engine
                .snapshot_state()
                .incoming_call
                .as_ref()
                .map(|b| b.call_id.as_str()),
            Some("c1")
        );

        // 4. clear_active_voice_channel synchronously removes active voice room to stop reconnect ghost
        engine
            .join_voice_signaling("voice-lobby", true, true, false, false)
            .await;
        assert_eq!(
            engine.snapshot_state().active_voice_channel_id.as_deref(),
            Some("voice-lobby")
        );
        assert!(engine.active_voice_muted.load(Ordering::Acquire));
        engine.clear_active_voice_channel();
        assert!(engine.snapshot_state().active_voice_channel_id.is_none());
        assert!(!engine.active_voice_muted.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn upload_profile_avatar_and_update_profile_support_png_gif_and_surface_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reject_big = Arc::new(AtomicBool::new(false));
        let reject_srv = reject_big.clone();
        let seen_init = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_init_srv = seen_init.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let rej = reject_srv.clone();
                let init_log = seen_init_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32 * 1024];
                    let mut filled = 0usize;
                    let header_end = loop {
                        let n = sock.read(&mut buf[filled..]).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        filled += n;
                        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                        if filled == buf.len() {
                            break None;
                        }
                    };
                    let Some(hdr_end) = header_end else {
                        return;
                    };
                    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                    let content_len = hdr_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while filled < hdr_end + content_len {
                        let need = (hdr_end + content_len) - filled;
                        if buf.len() < hdr_end + content_len {
                            buf.resize(hdr_end + content_len, 0);
                        }
                        let n = sock
                            .read(&mut buf[filled..filled + need])
                            .await
                            .unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    let req_line = hdr_str.lines().next().unwrap_or("");
                    let path = req_line.split_whitespace().nth(1).unwrap_or("");
                    let body_bytes = &buf[hdr_end..(hdr_end + content_len).min(filled)];

                    let (status_line, resp_body) = if path == "/api/chat/upload/init" {
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body_bytes) {
                            init_log.lock().push(v);
                        }
                        if rej.load(Ordering::Acquire) {
                            (
                                "413 Payload Too Large",
                                r#"{"error":"Файл слишком большой (максимум 12 МБ)"}"#.to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"ok":true,"uploadId":"upl_gif_1","chunkSize":262144}"#
                                    .to_string(),
                            )
                        }
                    } else if path.starts_with("/api/chat/upload/chunk") {
                        ("200 OK", r#"{"ok":true}"#.to_string())
                    } else if path == "/api/chat/upload/complete" {
                        (
                            "200 OK",
                            r#"{"attachment":{"id":"att_gif_1","url":"/uploads/clip_1.gif","fileName":"anim.gif","fileType":"image/gif","fileSize":14}}"#
                                .to_string(),
                        )
                    } else if path == "/api/user/profile" {
                        let req_json: serde_json::Value =
                            serde_json::from_slice(body_bytes).unwrap_or_default();
                        assert_eq!(req_json["customAvatarUrl"], "/uploads/clip_1.gif");
                        (
                            "200 OK",
                            r#"{"success":true,"user":{"id":"usr_me","username":"me","displayName":"Me Animated","name":"Me Animated","avatar":"/uploads/avatars/av_anim_112.webp","customAvatarUrl":"/uploads/avatars/av_anim_112.webp","role":"user","isBanned":false,"createdAt":100}}"#
                                .to_string(),
                        )
                    } else {
                        ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
        http.set_bearer_token(Some("tok_av".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            avatar: "🦊".into(),
            ..Default::default()
        };
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_av".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![],
                    messages: vec![],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );

        let att = engine
            .upload_profile_avatar("anim.gif", "image/gif", b"GIF89a\x01\x00\x01\x00\x00\x00;")
            .await
            .expect("GIF chunked upload succeeds");
        assert_eq!(att.url, "/uploads/clip_1.gif");
        {
            let inits = seen_init.lock();
            assert_eq!(inits[0]["fileName"], "anim.gif");
            assert_eq!(inits[0]["fileType"], "image/gif");
        }

        let updated = engine
            .update_profile(crate::models::UpdateProfileRequest {
                display_name: Some("Me Animated".into()),
                avatar: Some(att.url.clone()),
                custom_avatar_url: Some(att.url.clone()),
                ..Default::default()
            })
            .await
            .expect("update_profile accepts uploaded GIF URL");
        assert_eq!(
            updated.custom_avatar_url.as_deref(),
            Some("/uploads/avatars/av_anim_112.webp")
        );
        assert_eq!(
            engine
                .snapshot_state()
                .current_user
                .as_ref()
                .and_then(|u| u.custom_avatar_url.as_deref()),
            Some("/uploads/avatars/av_anim_112.webp")
        );

        reject_big.store(true, Ordering::Release);
        let err = engine
            .upload_profile_avatar("big.gif", "image/gif", b"GIF89a_big")
            .await
            .unwrap_err();
        assert_eq!(
            err.api_error_message(),
            "Файл слишком большой (максимум 12 МБ)"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn send_remote_media_message_supports_plain_and_e2ee_channels() {
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = E2eeIdentity::generate().unwrap();
        let bob_pub = bob.public_key_base64().to_string();
        let sent_bodies: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let upload_hits = Arc::new(AtomicUsize::new(0));
        let encrypted_blob: Arc<tokio::sync::Mutex<Vec<u8>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let sticker_bytes = b"RIFF____WEBPsticker_bytes".to_vec();

        let sent_srv = sent_bodies.clone();
        let upload_srv = upload_hits.clone();
        let blob_srv = encrypted_blob.clone();
        let stk_srv = sticker_bytes.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let sent_c = sent_srv.clone();
            let up_c = upload_srv.clone();
            let blb = blob_srv.clone();
            let stk = stk_srv.clone();
            async move {
                if method == "POST" && path == "/api/chat/upload/init" {
                    up_c.fetch_add(1, Ordering::SeqCst);
                    blb.lock().await.clear();
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true,"uploadId":"upl_stk_1","chunkSize":65536}"#.to_vec(),
                    );
                }
                if method == "POST" && path.starts_with("/api/chat/upload/chunk") {
                    blb.lock().await.extend_from_slice(&body);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                if method == "POST" && path == "/api/chat/upload/complete" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true,"fileUrl":"/uploads/e2ee_stk.bin","fileName":"encrypted.bin","fileType":"application/AstraE2EE"}"#.to_vec(),
                    );
                }
                if method == "GET" && path.starts_with("/api/media/chunk") {
                    return (
                        200,
                        vec![
                            ("X-Total-Size".into(), stk.len().to_string()),
                            ("X-Mime-Type".into(), "image/webp".into()),
                        ],
                        stk,
                    );
                }
                if method == "POST" && path == "/api/messages/send" {
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let mut guard = sent_c.lock().await;
                    guard.push(req.clone());
                    let id = format!("srv_msg_{}", guard.len());
                    let msg = json!({
                        "id": id,
                        "channelId": req["channelId"],
                        "userId": "usr_alice",
                        "displayName": "Alice",
                        "text": req["text"],
                        "e2ee": req["e2ee"],
                        "attachment": req["attachment"],
                        "attachments": req["attachments"],
                        "clientTempId": req["clientTempId"],
                        "timestamp": 2000 + guard.len() as i64,
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({ "success": true, "message": msg })).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_test".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_test".into(),
            user: NexusUser {
                id: "usr_alice".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: alice,
            initial_data: crate::models::InitialDataResponse {
                channels: vec![NexusChannel {
                    id: "general".into(),
                    name: "Общий".into(),
                    kind: "text".into(),
                    ..Default::default()
                }],
                channel_settings: HashMap::from([(
                    "dm:usr_alice_usr_bob".into(),
                    crate::models::ChannelSettingsRecord {
                        e2ee_enabled: Some(true),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            contacts: vec![NexusUser {
                id: "usr_bob".into(),
                username: "bob".into(),
                display_name: "Bob".into(),
                e2ee_public_key: Some(bob_pub),
                ..Default::default()
            }],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);

        // 1. Plain channel sends sticker directly without re-uploading
        let plain_att = NexusAttachment {
            url: "/uploads/stickers/stk_voice.webp?v=2".into(),
            file_name: Some("sticker_stk_voice.webp".into()),
            file_type: Some("image/webp".into()),
            width: Some(512),
            height: Some(512),
            ..Default::default()
        };
        let plain_tid = engine
            .send_remote_media_message_with_reply("general", plain_att, None)
            .await
            .expect("plain sticker send");
        assert_eq!(upload_hits.load(Ordering::SeqCst), 0);
        let opt_general = engine
            .snapshot_state()
            .messages_by_channel
            .get("general")
            .and_then(|v| v.iter().find(|m| m.id == plain_tid).cloned())
            .expect("optimistic sticker message");
        assert_eq!(opt_general.text, "");
        assert_eq!(
            opt_general.attachment.as_ref().map(|a| a.url.as_str()),
            Some("/uploads/stickers/stk_voice.webp?v=2")
        );

        engine.flush_outbox_once().await;
        {
            let bodies = sent_bodies.lock().await;
            assert_eq!(bodies.len(), 1);
            assert_eq!(bodies[0]["channelId"], "general");
            assert_eq!(bodies[0]["text"], "");
            assert_eq!(
                bodies[0]["attachment"]["url"],
                "/uploads/stickers/stk_voice.webp?v=2"
            );
            assert_eq!(
                bodies[0]["attachments"][0]["fileName"],
                "sticker_stk_voice.webp"
            );
        }

        // 2. E2EE DM downloads, encrypts, uploads encrypted.bin, and wraps sticker metadata in E2EE envelope
        let gif_att = NexusAttachment {
            url: "/uploads/stickers/stk_fire.webp?v=2".into(),
            file_name: Some("sticker_stk_fire.webp".into()),
            file_type: Some("image/webp".into()),
            width: Some(512),
            height: Some(512),
            ..Default::default()
        };
        engine
            .send_remote_media_message_with_reply("dm:usr_alice_usr_bob", gif_att, None)
            .await
            .expect("e2ee sticker send");
        assert_eq!(upload_hits.load(Ordering::SeqCst), 1);

        engine.flush_outbox_once().await;
        let bodies = sent_bodies.lock().await;
        assert_eq!(bodies.len(), 2);
        let dm_req = &bodies[1];
        assert_eq!(dm_req["channelId"], "dm:usr_alice_usr_bob");
        assert_eq!(dm_req["text"], "🔒 Зашифрованное медиа");
        assert_eq!(dm_req["attachment"]["url"], "/uploads/e2ee_stk.bin");
        assert_eq!(dm_req["attachment"]["encrypted"], true);
        let env: crate::models::E2eeEnvelope =
            serde_json::from_value(dm_req["e2ee"].clone()).unwrap();
        let decrypted = bob
            .decrypt_envelope(&env, "dm:usr_alice_usr_bob", false, None)
            .expect("bob decrypts sticker envelope");
        assert!(decrypted.starts_with(crate::crypto::E2EE_META_PREFIX));
        let parsed = crate::crypto::parse_payload_with_meta(&decrypted);
        let atts = parsed.atts.expect("e2ee attachment meta");
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].name, "sticker_stk_fire.webp");
        assert_eq!(atts[0].mime, "image/webp");
        assert_eq!(atts[0].w, Some(512));
        assert_eq!(atts[0].h, Some(512));
    }

    #[tokio::test]
    async fn friends_actions_and_realtime_events_update_session_state() {
        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_srv = phase.clone();

        let origin = spawn_session_mock(move |method, path, _body| {
            let phase_c = phase_srv.clone();
            let ph = phase_c.load(Ordering::SeqCst);
            async move {
                if method == "GET" && path == "/api/friends" {
                    let payload = match ph {
                        0 => json!({
                            "friends": [],
                            "incomingRequests": [{
                                "id": "freq_eva",
                                "fromUser": { "id": "usr_eva", "username": "eva", "displayName": "Eva" },
                                "createdAt": 100
                            }],
                            "outgoingRequests": []
                        }),
                        1 => json!({
                            "friends": [],
                            "incomingRequests": [{
                                "id": "freq_eva",
                                "fromUser": { "id": "usr_eva", "username": "eva", "displayName": "Eva" },
                                "createdAt": 100
                            }],
                            "outgoingRequests": [{
                                "id": "freq_dan",
                                "toUser": { "id": "usr_dan", "username": "dan", "displayName": "Dan" },
                                "createdAt": 200
                            }]
                        }),
                        2 => json!({
                            "friends": [{ "id": "usr_eva", "username": "eva", "displayName": "Eva" }],
                            "incomingRequests": [],
                            "outgoingRequests": [{
                                "id": "freq_dan",
                                "toUser": { "id": "usr_dan", "username": "dan", "displayName": "Dan" },
                                "createdAt": 200
                            }]
                        }),
                        _ => json!({
                            "friends": [],
                            "incomingRequests": [],
                            "outgoingRequests": []
                        }),
                    };
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&payload).unwrap(),
                    );
                }
                if method == "POST" && path == "/api/friends/request" {
                    phase_c.store(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"success":true,"message":"Заявка отправлена"}"#
                            .as_bytes()
                            .to_vec(),
                    );
                }
                if method == "POST"
                    && (path == "/api/friends/accept" || path.ends_with("/accept"))
                {
                    phase_c.store(2, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true}"#.to_vec(),
                    );
                }
                if (method == "POST"
                    && (path == "/api/friends/decline"
                        || path.ends_with("/decline")
                        || path == "/api/friends/remove"))
                    || (method == "DELETE" && path.starts_with("/api/friends/"))
                {
                    phase_c.store(3, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true}"#.to_vec(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_test".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bundle = BootstrapBundle {
            token: "tok_test".into(),
            user: NexusUser {
                id: "usr_alice".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: alice,
            initial_data: crate::models::InitialDataResponse::default(),
            contacts: Vec::new(),
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);
        let mut ui_rx = engine.subscribe_ui();

        engine.refresh_friends().await.expect("initial refresh");
        assert_eq!(
            engine.snapshot_state().friendship_status("usr_eva"),
            crate::models::FriendshipStatus::IncomingRequest {
                request_id: "freq_eva".into()
            }
        );

        let sent_msg = engine.send_friend_request("dan").await.expect("send req");
        assert_eq!(sent_msg, "Заявка отправлена");
        assert_eq!(
            engine.snapshot_state().friendship_status("usr_dan"),
            crate::models::FriendshipStatus::OutgoingRequest {
                request_id: "freq_dan".into()
            }
        );

        engine
            .accept_friend_request("freq_eva")
            .await
            .expect("accept");
        assert_eq!(
            engine.snapshot_state().friendship_status("usr_eva"),
            crate::models::FriendshipStatus::Friend
        );

        engine.remove_friend("usr_eva").await.expect("remove");
        assert_eq!(
            engine.snapshot_state().friendship_status("usr_eva"),
            crate::models::FriendshipStatus::None
        );

        engine
            .handle_server_event(ServerEvent::FriendsRequestReceived(json!({
                "id": "freq_rt",
                "fromUser": { "id": "usr_zoe", "username": "zoe", "displayName": "Zoe" }
            })))
            .await;
        assert_eq!(
            engine.snapshot_state().friendship_status("usr_zoe"),
            crate::models::FriendshipStatus::IncomingRequest {
                request_id: "freq_rt".into()
            }
        );

        let mut saw_notice = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if let SessionUiEvent::Notice(text) = ev
                && text.contains("Zoe")
            {
                saw_notice = true;
            }
        }
        assert!(saw_notice);

        engine
            .handle_server_event(ServerEvent::FriendsUpdated(json!({})))
            .await;

        // Real-time feedback:updated (both wrapped and unwrapped payloads, plus attachments)
        engine
            .handle_server_event(ServerEvent::FeedbackUpdated(json!({
                "ticket": {
                    "id": "fb_rt_1",
                    "userId": "usr_alice",
                    "username": "alice",
                    "displayName": "Alice",
                    "category": "bug",
                    "status": "answered",
                    "text": "Скриншот проблемы",
                    "attachments": [{
                        "url": "/uploads/shot.png",
                        "fileName": "shot.png",
                        "fileType": "image/png",
                        "size": 1024
                    }],
                    "replies": [{
                        "id": "rep_1",
                        "authorId": "usr_dev",
                        "isDeveloper": true,
                        "text": "Проверьте патч",
                        "attachments": [],
                        "timestamp": 200
                    }],
                    "createdAt": 100,
                    "updatedAt": 200,
                    "unreadByUser": true
                }
            })))
            .await;

        match ui_rx.try_recv() {
            Ok(SessionUiEvent::FeedbackUpdated(t)) => {
                assert_eq!(t.id, "fb_rt_1");
                assert_eq!(t.status, crate::models::FeedbackStatus::Answered);
                assert_eq!(t.attachments.len(), 1);
                assert_eq!(t.replies.len(), 1);
            }
            other => panic!("expected FeedbackUpdated, got {other:?}"),
        }

        engine
            .handle_server_event(ServerEvent::FeedbackUpdated(json!({
                "id": "fb_rt_2",
                "userId": "usr_alice",
                "status": "resolved",
                "text": "Готово",
                "updatedAt": 300
            })))
            .await;
        match ui_rx.try_recv() {
            Ok(SessionUiEvent::FeedbackUpdated(t)) => {
                assert_eq!(t.id, "fb_rt_2");
                assert_eq!(t.status, crate::models::FeedbackStatus::Resolved);
            }
            other => panic!("expected direct FeedbackUpdated, got {other:?}"),
        }

        // Empty or stub payloads trigger full refresh instead of overwriting ticket state
        for stub in [json!({}), json!({"id": "fb_stub"})] {
            engine
                .handle_server_event(ServerEvent::FeedbackUpdated(stub))
                .await;
            assert!(matches!(
                ui_rx.try_recv(),
                Ok(SessionUiEvent::FeedbackRefreshRequested)
            ));
        }

        // Real-time feedback:deleted handles multiple payload shapes
        for (payload, expected_id) in [
            (json!({"ticketId": "fb_del_1"}), "fb_del_1"),
            (json!({"id": "fb_del_2"}), "fb_del_2"),
            (json!("fb_del_3"), "fb_del_3"),
        ] {
            engine
                .handle_server_event(ServerEvent::FeedbackDeleted(payload))
                .await;
            match ui_rx.try_recv() {
                Ok(SessionUiEvent::FeedbackDeleted(id)) => assert_eq!(id, expected_id),
                other => panic!("expected FeedbackDeleted, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn session_edit_message_plain_e2ee_and_rollback_preserve_meta_and_scrub_sqlite() {
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = Arc::new(E2eeIdentity::generate().unwrap());
        let bob_pub = bob.public_key_base64().to_string();

        let fail_edit = Arc::new(AtomicBool::new(false));
        let fail_c = fail_edit.clone();
        let captured = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let captured_c = captured.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let f = fail_c.clone();
            let cap = captured_c.clone();
            async move {
                if method == "POST" && path == "/api/socket-action" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    if f.load(Ordering::SeqCst) {
                        return (500, vec![], br#"{"error":"server fail"}"#.to_vec());
                    }
                    cap.lock().await.push(v);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_edit".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            e2ee_public_key: Some(alice.public_key_base64().to_string()),
            ..Default::default()
        };
        let bob_user = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some(bob_pub.clone()),
            ..Default::default()
        };
        let dm_ch = "dm:usr_alice_usr_bob".to_string();
        let att_meta = vec![E2eeAttachmentMetaItem {
            k: "key123".into(),
            iv: "iv123".into(),
            mime: "image/png".into(),
            name: "secret.png".into(),
            w: Some(120),
            h: Some(90),
            blur: None,
            spoiler: None,
        }];
        let initial_plain = format_payload_with_meta(&att_meta, "Старая подпись");
        let initial_env = alice
            .encrypt_dm_text(&initial_plain, &bob_pub, &dm_ch, &[])
            .unwrap();

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store.clone(),
            BootstrapBundle {
                token: "tok_edit".into(),
                user: me.clone(),
                e2ee_identity: alice.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![
                        NexusChannel {
                            id: "general".into(),
                            name: "Общий".into(),
                            kind: "text".into(),
                            ..Default::default()
                        },
                        NexusChannel {
                            id: dm_ch.clone(),
                            name: "Bob".into(),
                            kind: "dm".into(),
                            member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                            ..Default::default()
                        },
                    ],
                    messages: vec![
                        NexusMessage {
                            id: "m_pub".into(),
                            channel_id: "general".into(),
                            user_id: "usr_alice".into(),
                            text: "До правки".into(),
                            timestamp: 100,
                            ..Default::default()
                        },
                        NexusMessage {
                            id: "m_dm".into(),
                            channel_id: dm_ch.clone(),
                            user_id: "usr_alice".into(),
                            text: "🔒 Зашифрованное сообщение".into(),
                            decrypted_text: Some("Старая подпись".into()),
                            e2ee_att_meta: Some(att_meta.clone()),
                            e2ee: Some(initial_env),
                            timestamp: 200,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                contacts: vec![bob_user],
                offline_cached: false,
            },
        );

        // 1. Plain edit succeeds & updates RAM + SQLite
        engine
            .edit_message("general", "m_pub", "После правки".into())
            .await
            .expect("plain edit");
        {
            let st = engine.snapshot_state();
            assert_eq!(
                st.messages_by_channel["general"][0].display_text(),
                "После правки"
            );
            let db_msgs = store.list_messages("general", 10).unwrap();
            assert_eq!(db_msgs[0].edited_text.as_deref(), Some("После правки"));
        }

        // 2. Rollback on server error restores previous text in RAM & SQLite
        fail_edit.store(true, Ordering::SeqCst);
        let err = engine
            .edit_message("general", "m_pub", "Сломанная правка".into())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500") || err.to_string().contains("server fail"));
        assert_eq!(
            engine.snapshot_state().messages_by_channel["general"][0].display_text(),
            "После правки"
        );
        fail_edit.store(false, Ordering::SeqCst);

        // 3. E2EE DM edit re-encrypts with _e2eeAttMeta, sends E2EE payload, and scrubs SQLite!
        engine
            .edit_message(&dm_ch, "m_dm", "Новая секретная подпись".into())
            .await
            .expect("e2ee edit");
        {
            let st = engine.snapshot_state();
            let dm_msg = &st.messages_by_channel[&dm_ch][0];
            assert_eq!(dm_msg.display_text(), "Новая секретная подпись");
            assert_eq!(dm_msg.e2ee_att_meta.as_ref(), Some(&att_meta));
            let db_raw = store.list_messages_raw_json(&dm_ch, 10).unwrap();
            assert!(
                !db_raw.join("\n").contains("Новая секретная подпись"),
                "SQLite must never store edited E2EE plaintext"
            );
        }

        let reqs = captured.lock().await;
        let e2ee_req = &reqs[1];
        assert_eq!(e2ee_req["event"], "chat:edit_message");
        assert_eq!(
            e2ee_req["data"]["newText"],
            "🔒 Зашифрованное сообщение (E2EE)"
        );
        assert_eq!(
            e2ee_req["data"]["editedText"],
            "🔒 Зашифрованное сообщение (E2EE)"
        );
        let env: E2eeEnvelope = serde_json::from_value(e2ee_req["data"]["e2ee"].clone()).unwrap();
        let peer_decoded = bob
            .decrypt_envelope(&env, &dm_ch, false, Some(alice.public_key_base64()))
            .unwrap();
        let parsed = crate::crypto::attachments::parse_payload_with_meta(&peer_decoded);
        assert_eq!(parsed.text, "Новая секретная подпись");
        assert_eq!(parsed.atts.unwrap()[0].name, "secret.png");

        // 4. Incoming ServerEvent::ChatEditMessage with `newText`, `e2ee`, and omitted `channelId`
        let peer_edit_env = bob
            .encrypt_dm_text(
                "Ответил правкой с телефона",
                alice.public_key_base64(),
                &dm_ch,
                &[],
            )
            .unwrap();
        engine
            .handle_server_event(ServerEvent::ChatEditMessage(json!({
                "messageId": "m_dm",
                "newText": "🔒 Зашифрованное сообщение (E2EE)",
                "e2ee": peer_edit_env,
                "editedAt": 999
            })))
            .await;
        let dm_after = &engine.snapshot_state().messages_by_channel[&dm_ch][0];
        assert_eq!(dm_after.display_text(), "Ответил правкой с телефона");
    }

    #[tokio::test]
    async fn session_delete_and_retry_failed_messages_cover_http_fallback_local_and_terminal() {
        use crate::models::DeliveryState;
        let http_delete_calls = Arc::new(AtomicUsize::new(0));
        let fallback_delete_calls = Arc::new(AtomicUsize::new(0));
        let send_mode = Arc::new(AtomicUsize::new(0)); // 0 -> 422 terminal, 1 -> 503 transient, 2 -> 200 ok
        let delete_404_mode = Arc::new(AtomicBool::new(false));
        let delete_403_mode = Arc::new(AtomicBool::new(false));

        let del_c = http_delete_calls.clone();
        let fb_c = fallback_delete_calls.clone();
        let send_c = send_mode.clone();
        let d404_c = delete_404_mode.clone();
        let d403_c = delete_403_mode.clone();

        let origin = spawn_session_mock(move |method, path, body| {
            let dc = del_c.clone();
            let fbc = fb_c.clone();
            let sc = send_c.clone();
            let d404 = d404_c.clone();
            let d403 = d403_c.clone();
            async move {
                if method == "POST" && path == "/api/messages/delete" {
                    if d403.load(Ordering::SeqCst) {
                        return (403, vec![], br#"{"error":"forbidden"}"#.to_vec());
                    }
                    if d404.load(Ordering::SeqCst) {
                        return (404, vec![], b"Cannot POST /api/messages/delete".to_vec());
                    }
                    dc.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"success":true}"#.to_vec(),
                    );
                }
                if method == "POST" && path == "/api/socket-action" {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    if v["event"] == "admin:delete_message" {
                        fbc.fetch_add(1, Ordering::SeqCst);
                    }
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                if method == "POST" && path == "/api/messages/send" {
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let mode = sc.load(Ordering::SeqCst);
                    if mode == 0 {
                        return (422, vec![], br#"{"error":"bad payload"}"#.to_vec());
                    }
                    if mode == 1 {
                        sc.store(2, Ordering::SeqCst);
                        return (503, vec![], br#"{"error":"timeout"}"#.to_vec());
                    }
                    let msg = json!({
                        "id": format!("srv_{}", req["clientTempId"].as_str().unwrap_or("x")),
                        "channelId": req["channelId"],
                        "userId": "usr_alice",
                        "displayName": "Alice",
                        "text": req["text"],
                        "clientTempId": req["clientTempId"],
                        "timestamp": 5000
                    });
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({"success": true, "message": msg})).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_del".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store.clone(),
            BootstrapBundle {
                token: "tok_del".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![NexusChannel {
                        id: "general".into(),
                        name: "Общий".into(),
                        kind: "text".into(),
                        ..Default::default()
                    }],
                    messages: vec![
                        NexusMessage {
                            id: "srv_del_1".into(),
                            channel_id: "general".into(),
                            user_id: "usr_alice".into(),
                            text: "Удали меня HTTP".into(),
                            timestamp: 100,
                            ..Default::default()
                        },
                        NexusMessage {
                            id: "srv_del_2".into(),
                            channel_id: "general".into(),
                            user_id: "usr_alice".into(),
                            text: "Удали меня fallback".into(),
                            timestamp: 200,
                            ..Default::default()
                        },
                        NexusMessage {
                            id: "srv_del_rt".into(),
                            channel_id: "general".into(),
                            user_id: "usr_alice".into(),
                            text: "Удали через WS string".into(),
                            timestamp: 300,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );

        // 1. Delete via HTTP + bare-string ServerEvent delete + 404 Cannot POST fallback
        engine.delete_message("general", "srv_del_1").await.unwrap();
        assert_eq!(http_delete_calls.load(Ordering::SeqCst), 1);
        assert!(
            !engine.snapshot_state().messages_by_channel["general"]
                .iter()
                .any(|m| m.id == "srv_del_1")
        );

        delete_404_mode.store(true, Ordering::SeqCst);
        engine.delete_message("general", "srv_del_2").await.unwrap();
        assert_eq!(fallback_delete_calls.load(Ordering::SeqCst), 1);
        delete_404_mode.store(false, Ordering::SeqCst);

        delete_403_mode.store(true, Ordering::SeqCst);
        assert!(
            engine
                .delete_message("general", "srv_del_rt")
                .await
                .is_err()
        );
        assert!(
            engine.snapshot_state().messages_by_channel["general"]
                .iter()
                .any(|m| m.id == "srv_del_rt"),
            "failed server delete must restore message optimistically"
        );
        delete_403_mode.store(false, Ordering::SeqCst);

        engine
            .handle_server_event(ServerEvent::ChatMessageDeleted(Value::String(
                "srv_del_rt".into(),
            )))
            .await;
        assert!(engine.snapshot_state().messages_by_channel["general"].is_empty());

        // 2. Transient outbox failure -> retry_failed_message -> delivers on 2nd attempt
        send_mode.store(1, Ordering::SeqCst);
        let tmp_transient = engine
            .send_text_message("general", "Повтор трансиентный".into())
            .await
            .unwrap();
        engine.flush_outbox_once().await;
        {
            let st = engine.snapshot_state();
            let msg = &st.messages_by_channel["general"][0];
            assert_eq!(msg.delivery_state, Some(DeliveryState::Failed));
            assert!(msg.delivery_error.as_deref().unwrap_or("").contains("503"));
        }
        engine
            .retry_failed_message("general", &tmp_transient)
            .await
            .unwrap();
        engine.flush_outbox_once().await;
        {
            let st = engine.snapshot_state();
            let msg = &st.messages_by_channel["general"][0];
            assert_eq!(msg.delivery_state, None);
            assert_eq!(msg.id, format!("srv_{tmp_transient}"));
        }

        // 3. Terminal failure (HTTP 422) purges outbox row; retry re-queues and delivers when server recovers
        send_mode.store(0, Ordering::SeqCst);
        let tmp_terminal = engine
            .send_text_message("general", "Терминальная ошибка".into())
            .await
            .unwrap();
        engine.flush_outbox_once().await;
        assert!(!store.has_outbox_item(&tmp_terminal).unwrap());
        {
            let st = engine.snapshot_state();
            let failed = st.messages_by_channel["general"]
                .iter()
                .find(|m| m.id == tmp_terminal)
                .unwrap();
            assert_eq!(failed.delivery_state, Some(DeliveryState::Failed));
        }

        send_mode.store(2, Ordering::SeqCst);
        engine
            .retry_failed_message("general", &tmp_terminal)
            .await
            .unwrap();
        engine.flush_outbox_once().await;
        {
            let st = engine.snapshot_state();
            assert!(
                !st.messages_by_channel["general"]
                    .iter()
                    .any(|m| m.id == tmp_terminal)
            );
            assert!(
                st.messages_by_channel["general"]
                    .iter()
                    .any(|m| m.text == "Терминальная ошибка" && m.delivery_state.is_none())
            );
        }

        // 4. Local failed message deletion cleans SQLite & RAM without network
        send_mode.store(0, Ordering::SeqCst);
        let tmp_local_del = engine
            .send_text_message("general", "Удалить локально".into())
            .await
            .unwrap();
        engine.flush_outbox_once().await;
        engine
            .delete_message("general", &tmp_local_del)
            .await
            .unwrap();
        assert!(
            !engine.snapshot_state().messages_by_channel["general"]
                .iter()
                .any(|m| m.id == tmp_local_del)
        );
        assert!(!store.has_outbox_item(&tmp_local_del).unwrap());
    }

    #[tokio::test]
    async fn search_messages_in_memory_and_server_privacy_guard() {
        let server_calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = server_calls.clone();

        let origin = spawn_session_mock(move |method, path, _body| {
            let cs = calls_srv.clone();
            async move {
                if method == "GET" && path.starts_with("/api/messages/search") {
                    cs.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&json!({
                            "messages": [
                                {
                                    "id": "srv_old",
                                    "channelId": "general",
                                    "userId": "usr_bob",
                                    "displayName": "Bob",
                                    "text": "Старый секретный кодовый пароль на сервере",
                                    "timestamp": 50
                                }
                            ]
                        }))
                        .unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_srch".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some("BOB_PUB_KEY_1".into()),
            ..Default::default()
        };
        let dm_ch = "dm:usr_alice_usr_bob".to_string();

        let plain_msg = NexusMessage {
            id: "m_pub".into(),
            channel_id: "general".into(),
            user_id: "usr_bob".into(),
            display_name: "Bob".into(),
            text: "Обычный кодовый текст".into(),
            timestamp: 100,
            ..Default::default()
        };
        let e2ee_dec = NexusMessage {
            id: "m_e2ee_ok".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_bob".into(),
            display_name: "Bob".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            decrypted_text: Some("Кодовый шифр в E2EE памяти".into()),
            e2ee: Some(E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "iv1".into(),
                ct: "ct1".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            timestamp: 200,
            ..Default::default()
        };
        let e2ee_locked = NexusMessage {
            id: "m_e2ee_locked".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_bob".into(),
            display_name: "Bob".into(),
            text: "🔒 Зашифрованное сообщение Кодовый".into(),
            decrypted_text: None,
            e2ee: Some(E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "iv2".into(),
                ct: "ct2".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            timestamp: 250,
            ..Default::default()
        };
        let vo_msg = NexusMessage {
            id: "m_vo".into(),
            channel_id: "general".into(),
            user_id: "usr_bob".into(),
            display_name: "Bob".into(),
            text: "Кодовый одноразовый секрет".into(),
            view_once: Some(true),
            timestamp: 300,
            ..Default::default()
        };

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_srch".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![
                        NexusChannel {
                            id: "general".into(),
                            name: "Общий".into(),
                            kind: "text".into(),
                            ..Default::default()
                        },
                        NexusChannel {
                            id: dm_ch.clone(),
                            name: "Bob".into(),
                            kind: "dm".into(),
                            member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                            ..Default::default()
                        },
                    ],
                    messages: vec![plain_msg, e2ee_dec, e2ee_locked, vo_msg],
                    ..Default::default()
                },
                contacts: vec![bob],
                offline_cached: false,
            },
        );

        // Local merged search finds decrypted E2EE + plain FTS/RAM, excluding locked E2EE & View-Once
        let global_local = engine.search_messages_local_with_e2ee("кодовый", None, 20);
        let ids: Vec<&str> = global_local.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m_e2ee_ok", "m_pub"]);

        // Server search for E2EE DM channel MUST NOT hit the network
        let e2ee_srv = engine
            .search_messages_server("кодовый", Some(&dm_ch), 20)
            .await
            .unwrap();
        assert!(e2ee_srv.is_empty());
        assert_eq!(server_calls.load(Ordering::SeqCst), 0);

        // Server search for plain channel hits HTTP /api/messages/search
        let plain_srv = engine
            .search_messages_server("кодовый", Some("general"), 20)
            .await
            .unwrap();
        assert_eq!(plain_srv.len(), 1);
        assert_eq!(plain_srv[0].id, "srv_old");
        assert_eq!(server_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn close_poll_updates_state_from_response_and_ok_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let call_num = Arc::new(AtomicUsize::new(0));
        let call_c = call_num.clone();
        let origin = spawn_session_mock(move |method, path, _body| {
            let c = call_c.clone();
            async move {
                if method == "POST" && path == "/api/polls/close" {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    let body = if n == 0 {
                        json!({
                            "poll": {
                                "id": "poll_1",
                                "question": "Куда идём?",
                                "options": [{"id": "o1", "text": "Да", "count": 2, "voterIds": []}],
                                "multiple": false,
                                "anonymous": false,
                                "closed": true,
                                "totalVotes": 2,
                                "myOptionIds": []
                            }
                        })
                    } else {
                        json!({ "ok": true })
                    };
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&body).unwrap(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_poll".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            role: "user".into(),
            ..Default::default()
        };
        let poll1 = crate::models::NexusPoll {
            id: "poll_1".into(),
            question: "Куда идём?".into(),
            options: vec![crate::models::PollOption {
                id: "o1".into(),
                text: "Да".into(),
                count: 2,
                voter_ids: vec![],
            }],
            closed: false,
            total_votes: 2,
            ..Default::default()
        };
        let poll2 = crate::models::NexusPoll {
            id: "poll_2".into(),
            question: "Второй опрос?".into(),
            closed: false,
            ..poll1.clone()
        };
        let m1 = NexusMessage {
            id: "m_poll_1".into(),
            channel_id: "general".into(),
            user_id: "usr_me".into(),
            poll: Some(poll1),
            timestamp: 10,
            ..Default::default()
        };
        let m2 = NexusMessage {
            id: "m_poll_2".into(),
            channel_id: "general".into(),
            user_id: "usr_me".into(),
            poll: Some(poll2),
            timestamp: 20,
            ..Default::default()
        };

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_poll".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![NexusChannel {
                        id: "general".into(),
                        name: "Общий".into(),
                        kind: "text".into(),
                        ..Default::default()
                    }],
                    messages: vec![m1, m2],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );

        let closed1 = engine
            .close_poll("general", "m_poll_1", Some("poll_1"))
            .await
            .unwrap()
            .expect("poll_1 closed");
        assert!(closed1.closed);

        let closed2 = engine
            .close_poll("general", "m_poll_2", Some("poll_2"))
            .await
            .unwrap()
            .expect("poll_2 closed via ok fallback");
        assert!(closed2.closed);

        let st = engine.snapshot_state();
        let list = st.messages_by_channel.get("general").unwrap();
        assert!(
            list.iter()
                .find(|m| m.id == "m_poll_1")
                .unwrap()
                .poll
                .as_ref()
                .unwrap()
                .closed
        );
        assert!(
            list.iter()
                .find(|m| m.id == "m_poll_2")
                .unwrap()
                .poll
                .as_ref()
                .unwrap()
                .closed
        );
    }

    #[tokio::test]
    async fn incoming_message_notice_emits_for_unmuted_skips_muted_self_and_duplicates_and_redacts_e2ee()
     {
        let origin = spawn_session_mock(|_method, _path, _body| async move {
            (200, vec![], br#"{"ok":true}"#.to_vec())
        })
        .await;
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_toast".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            muted_channel_ids: vec!["muted_ch".into()],
            hide_notification_preview: Some(false),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Борис".into(),
            ..Default::default()
        };
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_toast".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![
                        NexusChannel {
                            id: "general".into(),
                            name: "общий".into(),
                            kind: "text".into(),
                            ..Default::default()
                        },
                        NexusChannel {
                            id: "muted_ch".into(),
                            name: "тихий".into(),
                            kind: "text".into(),
                            ..Default::default()
                        },
                    ],
                    users: vec![bob],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );
        let mut rx = engine.subscribe_ui();

        // 1. Own message must NOT emit a notification
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "m_self",
                "channelId": "general",
                "userId": "usr_me",
                "text": "сам себе",
                "timestamp": 1000
            })))
            .await;

        // 2. Muted channel message must NOT emit a notification
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "m_muted",
                "channelId": "muted_ch",
                "userId": "usr_bob",
                "text": "не беспокоить",
                "timestamp": 1100
            })))
            .await;

        // 3. Plain incoming message from Bob DOES emit a notification
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "m_bob_1",
                "channelId": "general",
                "userId": "usr_bob",
                "text": "Привет всем!",
                "timestamp": 1200
            })))
            .await;

        // 4. Duplicate of m_bob_1 must NOT emit twice
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "m_bob_1",
                "channelId": "general",
                "userId": "usr_bob",
                "text": "Привет всем!",
                "timestamp": 1200
            })))
            .await;

        // 5. Undecryptable E2EE DM must emit WITHOUT leaking ciphertext in preview_text
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "m_bob_e2ee",
                "channelId": "dm:usr_me_usr_bob",
                "userId": "usr_bob",
                "text": "RAW_CIPHER_DO_NOT_LEAK",
                "e2ee": { "alg": "P256-AES256GCM", "iv": "AAAA", "ct": "BBBB" },
                "timestamp": 1300
            })))
            .await;

        let mut notices = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SessionUiEvent::IncomingMessageNotification(n) = ev {
                notices.push(*n);
            }
        }
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].message_id, "m_bob_1");
        assert_eq!(notices[0].sender_name, "Борис");
        assert_eq!(notices[0].channel_name, "общий");
        assert_eq!(notices[0].preview_text.as_deref(), Some("Привет всем!"));
        assert_eq!(notices[1].message_id, "m_bob_e2ee");
        assert!(notices[1].is_e2ee);
        assert!(notices[1].is_dm);
        assert_eq!(notices[1].preview_text, None);
    }

    #[tokio::test]
    async fn auto_failover_updates_session_origin_persists_meta_and_restarts_realtime_client() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mirror_a = spawn_session_mock(|_method, _path, _body| async move {
            (
                503,
                vec![("Content-Type".into(), "application/json".into())],
                br#"{"error":"mirror A down"}"#.to_vec(),
            )
        })
        .await;

        let b_polling_hits = Arc::new(AtomicUsize::new(0));
        let b_hits_srv = b_polling_hits.clone();
        let pad = "p".repeat(18_500);
        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let mirror_b = format!("http://{addr_b}");
        let srv_b = tokio::spawn(async move {
            let sid = "sid_failover_b";
            while let Ok((mut sock, _)) = listener_b.accept().await {
                let hits = b_hits_srv.clone();
                let pad_c = pad.clone();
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
                    let first_line = hdr_str.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let (status, body) = if path.starts_with("/api/ping") {
                        let body = if path.contains("probe=18k") {
                            json!({ "ok": true, "serverName": "B", "pad": pad_c })
                        } else {
                            json!({ "ok": true, "serverName": "B" })
                        };
                        (200, serde_json::to_vec(&body).unwrap())
                    } else if path.starts_with("/api/background/sync") {
                        (
                            200,
                            serde_json::to_vec(&json!({ "serverTime": 5000, "messages": [] }))
                                .unwrap(),
                        )
                    } else if path.starts_with("/socket.io/") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if method == "GET" && !path.contains("sid=") {
                            let open = format!(
                                "0{{\"sid\":\"{sid}\",\"upgrades\":[],\"pingInterval\":25000,\"pingTimeout\":20000}}"
                            );
                            (200, open.into_bytes())
                        } else if method == "POST" {
                            (200, b"ok".to_vec())
                        } else {
                            (200, b"40{\"sid\":\"ns_b\"}".to_vec())
                        }
                    } else {
                        (200, br#"{"ok":true}"#.to_vec())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let http = AstraHttpClient::new(&mirror_a).unwrap();
        http.set_bearer_token(Some("tok_fo".into()));
        http.set_route_16k_capped(true);
        http.set_failover_threshold(3);
        http.set_failover_cooldown(Duration::ZERO);
        http.set_failover_candidates_override(Some(vec![
            crate::net::MirrorCandidate {
                origin: mirror_a.clone(),
                stagger_ms: 0,
            },
            crate::net::MirrorCandidate {
                origin: mirror_b.clone(),
                stagger_ms: 0,
            },
        ]));

        let store = LocalStore::open_in_memory().unwrap();
        let me = NexusUser {
            id: "usr_fo".into(),
            username: "fo".into(),
            display_name: "Failover".into(),
            ..Default::default()
        };
        let engine = AstraSessionEngine::from_bootstrap(
            http.clone(),
            store.clone(),
            BootstrapBundle {
                token: "tok_fo".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );
        let mut rx = engine.subscribe_ui();
        engine.start_on(&tokio::runtime::Handle::current());

        // Trigger 3 consecutive 503 failures against Mirror A via sync_delta_now
        for _ in 0..3 {
            assert!(engine.sync_delta_now().await.is_err());
        }

        let switched = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match rx.recv().await {
                    Ok(SessionUiEvent::MirrorSwitched(res)) => break res,
                    Ok(_) => continue,
                    Err(e) => panic!("ui channel error: {e}"),
                }
            }
        })
        .await
        .expect("MirrorSwitched event must fire");

        assert_eq!(switched.origin, mirror_b);
        assert_eq!(engine.snapshot_state().active_origin, mirror_b);
        assert_eq!(
            store.get_meta(META_KEY_ACTIVE_ORIGIN).unwrap().as_deref(),
            Some(mirror_b.as_str())
        );

        // Wait briefly for restarted RealtimeClient to hit Mirror B's /socket.io endpoint
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while b_polling_hits.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            b_polling_hits.load(Ordering::Acquire) > 0,
            "restarted RealtimeClient must connect to newly selected Mirror B"
        );

        engine.stop();
        srv_b.abort();
    }

    #[tokio::test]
    async fn session_e2ee_backup_export_import_redecrypts_messages_persists_secret_and_blocks_wrong_account()
     {
        use crate::auth::{MemorySecretStore, SECRET_KEY_AUTH_TOKEN, SecretReadResult};

        let uploaded_pubs = Arc::new(Mutex::new(Vec::<String>::new()));
        let up_srv = uploaded_pubs.clone();
        let origin = spawn_session_mock(move |method, path, body| {
            let up = up_srv.clone();
            async move {
                if method == "POST"
                    && path == "/api/user/e2ee-key"
                    && let Ok(val) = serde_json::from_slice::<Value>(&body)
                    && let Some(k) = val.get("publicKey").and_then(|v| v.as_str())
                {
                    up.lock().push(k.to_string());
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                (200, vec![], br#"{"ok":true}"#.to_vec())
            }
        })
        .await;

        let alice_orig = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = E2eeIdentity::generate().unwrap();
        let dm_ch = crate::models::make_dm_channel_id("usr_alice", "usr_bob");
        let secret_env = alice_orig
            .encrypt_dm_text(
                "Секрет из прошлого устройства",
                bob.public_key_base64(),
                &dm_ch,
                &[],
            )
            .unwrap();
        let encrypted_msg = NexusMessage {
            id: "msg_e2ee_old".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_bob".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            e2ee: Some(secret_env),
            timestamp: 1000,
            ..Default::default()
        };

        let me = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let bob_user = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some(bob.public_key_base64().to_string()),
            ..Default::default()
        };

        // Export on device 1
        let http1 = AstraHttpClient::new(&origin).unwrap();
        let store1 = LocalStore::open_in_memory().unwrap();
        let engine1 = AstraSessionEngine::from_bootstrap(
            http1,
            store1,
            BootstrapBundle {
                token: "tok_1".into(),
                user: me.clone(),
                e2ee_identity: alice_orig.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me.clone()),
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );
        let backup_bytes = engine1
            .export_e2ee_key_backup("backup-secret-123")
            .expect("export backup");

        // Another user's backup must be rejected
        let mallory_backup =
            encrypt_e2ee_key_backup(&bob, "usr_mallory", "mallory", "backup-secret-123", 2000)
                .unwrap();

        // Device 2 starts with a different identity key and cannot decrypt the historical message yet
        let wrong_new_key = Arc::new(E2eeIdentity::generate().unwrap());
        let http2 = AstraHttpClient::new(&origin).unwrap();
        http2.set_bearer_token(Some("tok_2".into()));
        let store2 = LocalStore::open_in_memory().unwrap();
        let secrets2 = Arc::new(MemorySecretStore::default());
        secrets2
            .set_secret(SECRET_KEY_AUTH_TOKEN, b"tok_2")
            .unwrap();
        secrets2
            .set_secret(
                &e2ee_private_key_secret_name("usr_alice"),
                &wrong_new_key.to_raw_private_bytes(),
            )
            .unwrap();

        let engine2 = AstraSessionEngine::from_bootstrap(
            http2,
            store2,
            BootstrapBundle {
                token: "tok_2".into(),
                user: me.clone(),
                e2ee_identity: wrong_new_key.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels: vec![NexusChannel {
                        id: dm_ch.clone(),
                        name: "Bob".into(),
                        kind: "dm".into(),
                        member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                        ..Default::default()
                    }],
                    users: vec![bob_user],
                    messages: vec![encrypted_msg],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );
        assert_eq!(
            engine2.snapshot_state().messages_by_channel[&dm_ch][0].decrypted_text,
            None
        );

        // Wrong passphrase -> error, key & secret store untouched
        let err_wrong_pass = engine2
            .import_e2ee_key_backup(&backup_bytes, "wrong-pass", Some(secrets2.clone()))
            .await
            .expect_err("wrong pass must fail");
        assert!(matches!(err_wrong_pass, CoreError::DecryptionFailed(_)));
        assert_eq!(
            engine2.e2ee_public_key_b64(),
            wrong_new_key.public_key_base64()
        );

        // Backup from different account -> rejected cleanly
        let err_wrong_acc = engine2
            .import_e2ee_key_backup(&mallory_backup, "backup-secret-123", Some(secrets2.clone()))
            .await
            .expect_err("different account must fail");
        assert!(matches!(err_wrong_acc, CoreError::InvalidArgument(_)));

        // Valid import -> persists scalar into SecretStore, updates active key & state, syncs public key, and re-decrypts!
        let summary = engine2
            .import_e2ee_key_backup(&backup_bytes, "backup-secret-123", Some(secrets2.clone()))
            .await
            .expect("valid backup restore");
        assert_eq!(summary.public_key_b64, alice_orig.public_key_base64());
        assert_eq!(summary.redecrypted_messages, 1);
        assert!(summary.server_synced);
        assert_eq!(
            engine2.e2ee_public_key_b64(),
            alice_orig.public_key_base64()
        );
        assert_eq!(
            uploaded_pubs.lock().as_slice(),
            &[alice_orig.public_key_base64().to_string()]
        );
        assert_eq!(
            secrets2.get_secret_status(&e2ee_private_key_secret_name("usr_alice")),
            SecretReadResult::Found(alice_orig.to_raw_private_bytes().to_vec())
        );
        assert_eq!(
            engine2.snapshot_state().messages_by_channel[&dm_ch][0]
                .decrypted_text
                .as_deref(),
            Some("Секрет из прошлого устройства")
        );
    }

    #[tokio::test]
    async fn send_view_once_attachment_sets_header_and_hides_plaintext_in_state() {
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = E2eeIdentity::generate().unwrap();
        let bob_pub = bob.public_key_base64().to_string();

        let saw_vo_header = Arc::new(AtomicBool::new(false));
        let uploaded_blob = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let sent_reqs = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let hdr_flag = saw_vo_header.clone();
        let blob_c = uploaded_blob.clone();
        let sent_c = sent_reqs.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hdr_flag = hdr_flag.clone();
                let blob_c = blob_c.clone();
                let sent_c = sent_c.clone();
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
                    let _method = first.next().unwrap_or("GET");
                    let path = first.next().unwrap_or("/").to_string();
                    let mut content_len = 0usize;
                    let mut has_vo_hdr = false;
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k
                                .trim()
                                .eq_ignore_ascii_case(crate::config::HEADER_ASTRA_VIEW_ONCE)
                                && v.trim() == "1"
                            {
                                has_vo_hdr = true;
                            }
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

                    let (status, resp_body) = if path == "/api/chat/upload/init" {
                        if has_vo_hdr {
                            hdr_flag.store(true, Ordering::SeqCst);
                        }
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let total = v["totalSize"].as_u64().unwrap() as usize;
                        *blob_c.lock().await = vec![0u8; total];
                        (
                            200u16,
                            br#"{"ok":true,"uploadId":"upl_vo","chunkSize":262144}"#.to_vec(),
                        )
                    } else if path.starts_with("/api/chat/upload/chunk") {
                        let u = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                        let off: usize = u
                            .query_pairs()
                            .find(|(k, _)| k == "offset")
                            .unwrap()
                            .1
                            .parse()
                            .unwrap();
                        let mut guard = blob_c.lock().await;
                        guard[off..off + body.len()].copy_from_slice(&body);
                        (200, br#"{"ok":true}"#.to_vec())
                    } else if path == "/api/chat/upload/complete" {
                        (
                            200,
                            br#"{"success":true,"fileUrl":"/uploads/vo_secret.bin","fileName":"secret.png","fileType":"image/png","blurDataUrl":"data:image/png;base64,AAA"}"#.to_vec(),
                        )
                    } else if path == "/api/messages/send" {
                        let req: Value = serde_json::from_slice(&body).unwrap();
                        sent_c.lock().await.push(req.clone());
                        let id_num = sent_c.lock().await.len();
                        let msg = json!({
                            "id": format!("srv_vo_{id_num}"),
                            "channelId": req["channelId"],
                            "userId": "usr_alice",
                            "displayName": "Alice",
                            "text": req["text"],
                            "e2ee": req["e2ee"],
                            "attachment": req["attachment"],
                            "attachments": req["attachments"],
                            "viewOnce": req["viewOnce"],
                            "clientTempId": req["clientTempId"],
                            "timestamp": 4000 + (id_num as i64),
                        });
                        (
                            200,
                            serde_json::to_vec(&json!({"success": true, "message": msg})).unwrap(),
                        )
                    } else {
                        (404, b"{}".to_vec())
                    };
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_vo".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let dm_ch = crate::models::make_dm_channel_id("usr_alice", "usr_bob");
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_vo".into(),
                user: NexusUser {
                    id: "usr_alice".into(),
                    username: "alice".into(),
                    display_name: "Alice".into(),
                    ..Default::default()
                },
                e2ee_identity: alice,
                initial_data: crate::models::InitialDataResponse {
                    channels: vec![
                        NexusChannel {
                            id: dm_ch.clone(),
                            name: "Bob".into(),
                            kind: "dm".into(),
                            member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                            ..Default::default()
                        },
                        NexusChannel {
                            id: "general".into(),
                            name: "General".into(),
                            kind: "text".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                contacts: vec![NexusUser {
                    id: "usr_bob".into(),
                    username: "bob".into(),
                    display_name: "Bob".into(),
                    e2ee_public_key: Some(bob_pub),
                    ..Default::default()
                }],
                offline_cached: false,
            },
        );

        let png_bytes = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        engine
            .send_attachment_message_with_options(
                &dm_ch,
                "Секрет для DM".into(),
                "secret.png".into(),
                "image/png".into(),
                png_bytes.clone(),
                None,
                true,
            )
            .await
            .unwrap();
        assert!(saw_vo_header.load(Ordering::SeqCst));

        // Optimistic View-Once message before flush must NOT expose decrypted plaintext or meta in state/SQLite
        let pre_snap = engine.snapshot_state();
        let opt_msg = &pre_snap.messages_by_channel[&dm_ch][0];
        assert!(opt_msg.is_view_once());
        assert_eq!(opt_msg.decrypted_text, None);
        assert_eq!(opt_msg.e2ee_att_meta, None);

        engine.flush_outbox_once().await;

        let post_snap = engine.snapshot_state();
        let ack_msg = &post_snap.messages_by_channel[&dm_ch][0];
        assert!(ack_msg.is_view_once());
        assert_eq!(ack_msg.decrypted_text, None);
        assert_eq!(ack_msg.e2ee_att_meta, None);

        // Also verify plain channel view-once upload & send contract
        engine
            .send_attachment_message_with_options(
                "general",
                "Одноразовый тост".into(),
                "plain.png".into(),
                "image/png".into(),
                png_bytes,
                None,
                true,
            )
            .await
            .unwrap();
        engine.flush_outbox_once().await;

        let sent = sent_reqs.lock().await;
        assert_eq!(sent.len(), 2);
        for req in sent.iter() {
            assert_eq!(req["viewOnce"].as_bool(), Some(true));
            assert_eq!(req["attachment"]["viewOnce"].as_bool(), Some(true));
            assert!(req["attachment"]["blurDataUrl"].is_null());
            assert_eq!(req["attachments"][0]["viewOnce"].as_bool(), Some(true));
        }
        assert_eq!(sent[1]["text"].as_str(), Some("Одноразовый тост"));
    }

    #[tokio::test]
    async fn incoming_e2ee_view_once_skips_auto_decrypt_and_open_consumes_and_scrubs() {
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let bob = E2eeIdentity::generate().unwrap();
        let dm_ch = crate::models::make_dm_channel_id("usr_alice", "usr_bob");
        let orig_bytes = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 8, 7, 6];

        let enc = encrypt_attachment_bytes(
            &orig_bytes,
            AttachmentEncryptInput {
                mime: Some("image/png".into()),
                name: Some("photo.png".into()),
                width: Some(64),
                height: Some(64),
                blur: None,
                spoiler: false,
            },
        )
        .unwrap();
        let raw_payload = format_payload_with_meta(&[enc.meta], "Секретный текст 1×");
        let env = bob
            .encrypt_dm_text(&raw_payload, alice.public_key_base64(), &dm_ch, &[])
            .unwrap();

        let att = NexusAttachment {
            url: "/uploads/vo_e2ee_1.bin".into(),
            file_name: Some("encrypted.bin".into()),
            file_type: Some("application/AstraE2EE".into()),
            encrypted: Some(true),
            view_once: Some(true),
            ..Default::default()
        };
        let incoming_vo = NexusMessage {
            id: "msg_vo_in".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_bob".into(),
            display_name: "Bob".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            e2ee: Some(env.clone()),
            attachment: Some(att.clone()),
            attachments: Some(vec![att.clone()]),
            view_once: Some(true),
            timestamp: 5000,
            ..Default::default()
        };

        let consume_calls = Arc::new(AtomicUsize::new(0));
        let consume_calls_c = consume_calls.clone();
        let env_c = env;
        let att_c = att;
        let ct_bytes = Arc::new(enc.ciphertext);
        let ct_c = ct_bytes.clone();

        let origin = spawn_session_mock(move |_method, path, _body| {
            let calls = consume_calls_c.clone();
            let env = env_c.clone();
            let att = att_c.clone();
            let ct = ct_c.clone();
            async move {
                if path == "/api/messages/msg_vo_in/consume-view-once" {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            serde_json::to_vec(&json!({
                                "ok": true,
                                "consumed": true,
                                "messageId": "msg_vo_in",
                                "e2ee": env,
                                "mediaUrl": "/uploads/vo_e2ee_1.bin",
                                "attachment": att,
                                "viewOnceConsumedBy": ["usr_alice"]
                            }))
                            .unwrap(),
                        );
                    }
                    return (
                        410,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"Одноразовое сообщение уже просмотрено"}"#
                            .as_bytes()
                            .to_vec(),
                    );
                }
                if path.starts_with("/api/media/chunk") {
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
                    let end = (off + len).min(ct.len());
                    return (
                        200,
                        vec![
                            ("X-Total-Size".into(), ct.len().to_string()),
                            ("X-Mime-Type".into(), "application/AstraE2EE".into()),
                        ],
                        ct[off..end].to_vec(),
                    );
                }
                (404, vec![], b"{}".to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_alice".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_alice".into(),
                user: NexusUser {
                    id: "usr_alice".into(),
                    username: "alice".into(),
                    display_name: "Alice".into(),
                    ..Default::default()
                },
                e2ee_identity: alice,
                initial_data: crate::models::InitialDataResponse {
                    channels: vec![NexusChannel {
                        id: dm_ch.clone(),
                        name: "Bob".into(),
                        kind: "dm".into(),
                        member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                        ..Default::default()
                    }],
                    users: vec![NexusUser {
                        id: "usr_bob".into(),
                        username: "bob".into(),
                        display_name: "Bob".into(),
                        e2ee_public_key: Some(bob.public_key_base64().to_string()),
                        ..Default::default()
                    }],
                    messages: vec![incoming_vo],
                    ..Default::default()
                },
                contacts: vec![],
                offline_cached: false,
            },
        );

        // View-Once E2EE message MUST remain un-decrypted in state before explicit open!
        let before = &engine.snapshot_state().messages_by_channel[&dm_ch][0];
        assert!(before.is_view_once());
        assert_eq!(before.decrypted_text, None);
        assert_eq!(before.e2ee_att_meta, None);

        // Open consumes on server, decrypts strictly in RAM, and scrubs state + SQLite
        let opened = engine
            .open_and_consume_view_once(&dm_ch, "msg_vo_in")
            .await
            .expect("first open succeeds");
        assert_eq!(opened.text, "Секретный текст 1×");
        assert_eq!(opened.media_bytes.as_deref(), Some(orig_bytes.as_slice()));
        assert_eq!(opened.file_name, "photo.png");
        assert_eq!(opened.mime_type, "image/png");
        assert!(opened.consumed);
        assert!(!opened.author_preview);

        let after = &engine.snapshot_state().messages_by_channel[&dm_ch][0];
        assert_eq!(after.view_once_consumed, Some(true));
        assert_eq!(after.text, VIEW_ONCE_CONSUMED_TEXT);
        assert_eq!(after.decrypted_text, None);
        assert_eq!(after.e2ee, None);
        assert_eq!(after.attachment.as_ref().map(|a| a.url.as_str()), Some(""));

        // Re-opening fails with 410 and preserves scrubbed state
        let err = engine
            .open_and_consume_view_once(&dm_ch, "msg_vo_in")
            .await
            .expect_err("second open must fail");
        assert!(matches!(err, CoreError::HttpStatus { status: 410, .. }));
    }

    #[tokio::test]
    async fn first_channel_keeps_unreads_after_bootstrap_and_empty_dm_never_promotes() {
        let store = LocalStore::open_in_memory().unwrap();
        let e2ee = Arc::new(E2eeIdentity::generate().unwrap());
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            ..Default::default()
        };
        let alice = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Алиса".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Боб".into(),
            ..Default::default()
        };
        let general = NexusChannel {
            id: "general".into(),
            name: "Основной".into(),
            kind: "text".into(),
            ..Default::default()
        };
        let dm_alice = crate::models::make_dm_channel_id("usr_me", "usr_alice");
        let dm_bob = crate::models::make_dm_channel_id("usr_me", "usr_bob");
        let channels = vec![
            general.clone(),
            NexusChannel {
                id: dm_alice.clone(),
                name: "Алиса".into(),
                kind: "dm".into(),
                member_ids: vec!["usr_me".into(), "usr_alice".into()],
                ..Default::default()
            },
            NexusChannel {
                id: dm_bob.clone(),
                name: "Боб".into(),
                kind: "dm".into(),
                member_ids: vec!["usr_me".into(), "usr_bob".into()],
                ..Default::default()
            },
        ];
        // Pre-populate read cursor for the FIRST channel (`general`) up to ts=1000
        store.upsert_channels(&channels).unwrap();
        store
            .upsert_account_read_cursor("usr_me", "general", 1_000, Some("g_1"))
            .unwrap();

        let bootstrap_msgs = vec![
            NexusMessage {
                id: "g_2".into(),
                channel_id: "general".into(),
                user_id: "usr_alice".into(),
                text: "New unread in first channel".into(),
                timestamp: 2_000,
                ..Default::default()
            },
            NexusMessage {
                id: "a_1".into(),
                channel_id: dm_alice.clone(),
                user_id: "usr_alice".into(),
                text: "Real DM message".into(),
                timestamp: 5_000,
                ..Default::default()
            },
        ];
        let http1 = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine1 = AstraSessionEngine::from_bootstrap(
            http1,
            store.clone(),
            BootstrapBundle {
                token: "tok_1".into(),
                user: me.clone(),
                e2ee_identity: e2ee.clone(),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me.clone()),
                    channels: channels.clone(),
                    messages: bootstrap_msgs.clone(),
                    ..Default::default()
                },
                contacts: vec![alice.clone(), bob.clone()],
                offline_cached: false,
            },
        );

        let st1 = engine1.snapshot_state();
        assert_eq!(st1.active_channel_id, None);
        assert_eq!(st1.unread_counts.get("general"), Some(&1));

        // Explicitly select the empty DM (`dm_bob`) -> must NOT persist activity or promote it above Alice
        engine1.select_channel(&dm_bob).await;
        let stored_after_empty = store.list_channels().unwrap();
        let bob_row = stored_after_empty
            .iter()
            .find(|r| r.channel.id == dm_bob)
            .expect("bob row");
        assert_eq!(bob_row.last_activity_ms, 0);

        let order1: Vec<String> = engine1
            .snapshot_state()
            .sorted_dm_channels()
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
        assert_eq!(order1, vec![dm_alice.clone(), dm_bob.clone()]);

        // Restart from the same SQLite store: Alice still sorts ahead of empty Bob DM
        let http2 = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine2 = AstraSessionEngine::from_bootstrap(
            http2,
            store,
            BootstrapBundle {
                token: "tok_2".into(),
                user: me.clone(),
                e2ee_identity: e2ee,
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    channels,
                    messages: bootstrap_msgs,
                    ..Default::default()
                },
                contacts: vec![alice, bob],
                offline_cached: false,
            },
        );
        let order2: Vec<String> = engine2
            .snapshot_state()
            .sorted_dm_channels()
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
        assert_eq!(order2, vec![dm_alice, dm_bob]);

        // Only explicit user selection clears `general`'s unread count
        engine2.select_channel("general").await;
        assert_eq!(
            engine2.snapshot_state().unread_counts.get("general"),
            Some(&0)
        );
    }

    #[tokio::test]
    async fn session_on_network_changed_flushes_dns_and_updates_transport_state() {
        use std::net::IpAddr;

        let store = LocalStore::open_in_memory().unwrap();
        let e2ee = Arc::new(E2eeIdentity::generate().unwrap());
        let http = AstraHttpClient::new("https://example.invalid:8443").unwrap();
        http.set_route_16k_capped(false);
        http.dns_resolver().insert_test_cache_entry(
            "example.invalid",
            "93.184.216.34".parse::<IpAddr>().unwrap(),
        );
        assert_eq!(http.dns_resolver().cache_len(), 1);

        let engine = AstraSessionEngine::from_bootstrap(
            http.clone(),
            store.clone(),
            BootstrapBundle {
                token: "tok_net".into(),
                user: NexusUser {
                    id: "usr_me".into(),
                    username: "me".into(),
                    ..Default::default()
                },
                e2ee_identity: e2ee,
                initial_data: Default::default(),
                contacts: vec![],
                offline_cached: false,
            },
        );
        assert!(!engine.snapshot_state().route_16k_capped);

        engine.on_network_changed(true).unwrap();

        assert_eq!(http.dns_resolver().cache_len(), 0);
        assert!(http.dns_resolver().is_vpn_active());
        assert!(engine.snapshot_state().route_16k_capped);
        assert_eq!(
            store
                .get_meta(META_KEY_ROUTE_16K_CAPPED)
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }

    #[tokio::test]
    async fn dm_with_invalid_peer_key_sends_and_edits_plaintext_while_blocking_e2ee_downgrade() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let sent_bodies: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_c = sent_bodies.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let recorded = sent_c.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let hdr_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let hdr = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                    let path = hdr
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let mut content_len = 0usize;
                    for l in hdr.lines() {
                        if let Some((k, v)) = l.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = buf[hdr_end + 4..].to_vec();
                    while body.len() < content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);
                    let body_str = String::from_utf8_lossy(&body).to_string();
                    recorded.lock().push((path.clone(), body_str.clone()));

                    let resp_body = if path == "/api/messages/send" {
                        let req_v: Value = serde_json::from_str(&body_str).unwrap_or_default();
                        let ch_id = req_v["channelId"].as_str().unwrap_or("").to_string();
                        let txt = req_v["text"].as_str().unwrap_or("").to_string();
                        let cid = req_v["clientTempId"].as_str().unwrap_or("").to_string();
                        serde_json::to_vec(&json!({
                            "message": {
                                "id": "msg_plain_srv_1",
                                "channelId": ch_id,
                                "userId": "usr_alice",
                                "displayName": "Alice",
                                "text": txt,
                                "clientTempId": cid,
                                "timestamp": 1700000000100i64
                            }
                        }))
                        .unwrap()
                    } else {
                        br#"{"success":true}"#.to_vec()
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let http = AstraHttpClient::new(format!("http://{addr}")).unwrap();
        http.set_bearer_token(Some("tok_inv_key".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let alice = NexusUser {
            id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            ..Default::default()
        };
        let bob = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            e2ee_public_key: Some("corrupted-not-a-p256-key".into()),
            e2ee_public_keys: vec!["corrupted-not-a-p256-key".into()],
            ..Default::default()
        };
        let dm_ch = "dm:usr_alice_usr_bob".to_string();
        let pre_e2ee_msg = NexusMessage {
            id: "msg_old_e2ee".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_alice".into(),
            display_name: "Alice".into(),
            text: "🔒 Зашифрованное сообщение (E2EE)".into(),
            e2ee: Some(E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "iv1".into(),
                ct: "ct1".into(),
                sender_pub: None,
                recipient_pub: Some("also-invalid".into()),
                envelopes: None,
            }),
            timestamp: 1700000000000,
            ..Default::default()
        };

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_inv_key".into(),
                user: alice.clone(),
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(alice),
                    channels: vec![NexusChannel {
                        id: dm_ch.clone(),
                        name: "Bob".into(),
                        kind: "dm".into(),
                        member_ids: vec!["usr_alice".into(), "usr_bob".into()],
                        ..Default::default()
                    }],
                    messages: vec![pre_e2ee_msg],
                    ..Default::default()
                },
                contacts: vec![bob],
                offline_cached: false,
            },
        );
        engine.start();

        // 1. Sending in DM with InvalidPeerKey must send plaintext cleanly (not E2EE-queued).
        let _tmp_id = engine
            .send_text_message(&dm_ch, "Привет без шифрования".into())
            .await
            .expect("plaintext send with invalid peer key");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if sent_bodies
                .lock()
                .iter()
                .any(|(p, _)| p == "/api/messages/send")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for HTTP message send"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let recorded = sent_bodies.lock();
            let (_, body_json) = recorded
                .iter()
                .find(|(p, _)| p == "/api/messages/send")
                .unwrap();
            let parsed: Value = serde_json::from_str(body_json).unwrap();
            assert_eq!(parsed["text"], "Привет без шифрования");
            assert!(parsed.get("e2ee").is_none() || parsed["e2ee"].is_null());
        }

        // 2. Editing that plaintext message in InvalidPeerKey DM must succeed in plaintext.
        engine
            .edit_message(&dm_ch, "msg_plain_srv_1", "Отредактировано".into())
            .await
            .expect("plaintext edit in DM with invalid peer key");
        let edit_sent = sent_bodies
            .lock()
            .iter()
            .any(|(p, b)| p == "/api/socket-action" && b.contains("Отредактировано"));
        assert!(
            edit_sent,
            "expected plaintext edit via socket-action fallback"
        );

        // 3. Editing an already-E2EE message with no valid P-256 key MUST refuse downgrade!
        let err = engine
            .edit_message(&dm_ch, "msg_old_e2ee", "Попытка даунгрейда".into())
            .await
            .expect_err("must refuse editing previously-E2EE message without valid key");
        assert!(matches!(err, CoreError::Crypto(_)));

        engine.stop();
        srv.abort();
    }

    #[tokio::test]
    async fn admin_delete_user_clears_keys_sessions_allows_reregister_and_does_not_ban() {
        use std::collections::{HashMap as StdHashMap, HashSet as StdHashSet};

        #[derive(Clone)]
        struct ServerUser {
            id: String,
            username: String,
            display_name: String,
            e2ee_public_key: Option<String>,
            totp_enabled: bool,
        }
        #[derive(Default)]
        struct MockDb {
            users_by_id: StdHashMap<String, ServerUser>,
            banned_usernames: StdHashSet<String>,
            banned_ips: StdHashSet<String>,
            sessions_by_token: StdHashMap<String, String>,
            friends: Vec<(String, String)>,
            delete_requests: Vec<String>,
            deleted_snapshots: Vec<ServerUser>,
            next_seq: u64,
        }

        let db = Arc::new(Mutex::new(MockDb::default()));
        {
            let mut g = db.lock();
            g.users_by_id.insert(
                "usr_admin".into(),
                ServerUser {
                    id: "usr_admin".into(),
                    username: "admin".into(),
                    display_name: "Admin".into(),
                    e2ee_public_key: Some("ADMIN_PUB".into()),
                    totp_enabled: true,
                },
            );
            g.users_by_id.insert(
                "usr_bob_1".into(),
                ServerUser {
                    id: "usr_bob_1".into(),
                    username: "bob".into(),
                    display_name: "Bob One".into(),
                    e2ee_public_key: Some("BOB_PUB_1".into()),
                    totp_enabled: true,
                },
            );
            g.sessions_by_token
                .insert("tok_admin".into(), "usr_admin".into());
            g.sessions_by_token
                .insert("tok_bob_web".into(), "usr_bob_1".into());
            g.sessions_by_token
                .insert("tok_bob_mob".into(), "usr_bob_1".into());
            g.friends.push(("usr_admin".into(), "usr_bob_1".into()));
            g.next_seq = 1;
        }

        let db_srv = db.clone();
        let origin = spawn_session_mock(move |method, path, body| {
            let db = db_srv.clone();
            async move {
                match (method.as_str(), path.as_str()) {
                    ("DELETE", p) if p.starts_with("/api/admin/users/") => {
                        let target_id = p.trim_start_matches("/api/admin/users/");
                        let mut g = db.lock();
                        g.delete_requests.push(target_id.to_string());
                        if let Some(removed) = g.users_by_id.remove(target_id) {
                            let before_sess = g.sessions_by_token.len();
                            g.sessions_by_token.retain(|_, uid| uid != target_id);
                            let inv = (before_sess - g.sessions_by_token.len()) as u32;
                            g.friends.retain(|(a, b)| a != target_id && b != target_id);
                            // Important: NEVER populate banned_usernames or banned_ips on delete!
                            let resp = serde_json::to_vec(&json!({
                                "success": true,
                                "deletedUserId": removed.id,
                                "username": removed.username,
                                "invalidatedSessions": inv,
                            }))
                            .unwrap();
                            g.deleted_snapshots.push(removed);
                            (200, vec![], resp)
                        } else {
                            (
                                404,
                                vec![],
                                r#"{"error":"Пользователь не найден"}"#.as_bytes().to_vec(),
                            )
                        }
                    }
                    ("POST", "/api/auth/verify-session") => {
                        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let tok = req["token"].as_str().unwrap_or("");
                        let g = db.lock();
                        if let Some(uid) = g.sessions_by_token.get(tok)
                            && let Some(u) = g.users_by_id.get(uid)
                        {
                            let resp = serde_json::to_vec(&json!({
                                "success": true,
                                "user": {
                                    "id": u.id,
                                    "username": u.username,
                                    "displayName": u.display_name,
                                    "e2eePublicKey": u.e2ee_public_key,
                                    "totpEnabled": u.totp_enabled,
                                    "role": "user",
                                }
                            }))
                            .unwrap();
                            return (200, vec![], resp);
                        }
                        (
                            401,
                            vec![],
                            r#"{"success":false,"error":"Сессия недействительна"}"#
                                .as_bytes()
                                .to_vec(),
                        )
                    }
                    ("POST", "/api/auth/register") => {
                        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let uname = req["username"]
                            .as_str()
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        let disp = req["displayName"].as_str().unwrap_or("").trim().to_string();
                        let mut g = db.lock();
                        if g.banned_usernames.contains(&uname) || g.banned_ips.contains("127.0.0.1")
                        {
                            return (
                                403,
                                vec![],
                                r#"{"banned":true,"error":"Аккаунт заблокирован"}"#
                                    .as_bytes()
                                    .to_vec(),
                            );
                        }
                        if g.users_by_id.values().any(|u| u.username == uname) {
                            return (
                                400,
                                vec![],
                                r#"{"error":"Пользователь с таким логином уже существует"}"#
                                    .as_bytes()
                                    .to_vec(),
                            );
                        }
                        g.next_seq += 1;
                        let seq = g.next_seq;
                        let new_id = format!("usr_{uname}_{seq}");
                        let new_tok = format!("tok_{uname}_{seq}");
                        let u = ServerUser {
                            id: new_id.clone(),
                            username: uname.clone(),
                            display_name: disp.clone(),
                            e2ee_public_key: None,
                            totp_enabled: false,
                        };
                        g.users_by_id.insert(new_id.clone(), u);
                        g.sessions_by_token.insert(new_tok.clone(), new_id.clone());
                        let resp = serde_json::to_vec(&json!({
                            "success": true,
                            "token": new_tok,
                            "user": {
                                "id": new_id,
                                "username": uname,
                                "displayName": disp,
                                "role": "user",
                            }
                        }))
                        .unwrap();
                        (200, vec![], resp)
                    }
                    _ => (404, vec![], br#"{"error":"not found"}"#.to_vec()),
                }
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_admin".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let admin_user = NexusUser {
            id: "usr_admin".into(),
            username: "admin".into(),
            display_name: "Admin".into(),
            role: "developer".into(),
            ..Default::default()
        };
        let bob_user = NexusUser {
            id: "usr_bob_1".into(),
            username: "bob".into(),
            display_name: "Bob One".into(),
            e2ee_public_key: Some("BOB_PUB_1".into()),
            ..Default::default()
        };
        let mut init = crate::models::InitialDataResponse {
            user: Some(admin_user.clone()),
            friends_state: Some(crate::models::FriendsState {
                friends: vec![bob_user.clone()],
                ..Default::default()
            }),
            ..Default::default()
        };
        init.users.push(admin_user.clone());
        init.users.push(bob_user.clone());
        store
            .upsert_users(&[admin_user.clone(), bob_user.clone()])
            .unwrap();
        store
            .trust_peer_key_pin("usr_admin", "usr_bob_1", "BOB_PUB_1", true, 1_000)
            .unwrap();

        let engine = AstraSessionEngine::from_bootstrap(
            http.clone(),
            store.clone(),
            BootstrapBundle {
                token: "tok_admin".into(),
                user: admin_user,
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: init,
                contacts: vec![bob_user],
                offline_cached: false,
            },
        );
        let mut ui_rx = engine.subscribe_ui();

        // 1. Self-deletion must be refused locally without hitting the backend.
        let self_err = engine.admin_delete_user("usr_admin").await.unwrap_err();
        assert!(matches!(self_err, CoreError::InvalidArgument(_)));
        assert!(db.lock().delete_requests.is_empty());

        // 2. Deleting Bob calls DELETE /api/admin/users/usr_bob_1 and cleans server + local state.
        let del_resp = engine.admin_delete_user("usr_bob_1").await.unwrap();
        assert!(del_resp.success);
        assert_eq!(del_resp.deleted_user_id, "usr_bob_1");
        assert_eq!(del_resp.username.as_deref(), Some("bob"));
        assert_eq!(del_resp.invalidated_sessions, 2);

        let snap = engine.snapshot_state();
        assert!(!snap.users.contains_key("usr_bob_1"));
        assert!(snap.friends_state.friends.is_empty());
        assert!(
            !store
                .list_users()
                .unwrap()
                .into_iter()
                .any(|u| u.id == "usr_bob_1")
        );
        // Old peer pin was also wiped from LocalStore.
        let pin_after = store
            .inspect_peer_key_pin("usr_admin", "usr_bob_1", "BOB_PUB_FRESH", 2_000)
            .unwrap();
        assert!(!pin_after.key_changed);
        assert!(!pin_after.verified);

        let mut saw_user_deleted_ev = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if matches!(ev, SessionUiEvent::UserDeleted(ref uid) if uid == "usr_bob_1") {
                saw_user_deleted_ev = true;
            }
        }
        assert!(saw_user_deleted_ev);

        // 3. Server sessions + 2FA + keys are gone, NOT banned: old token is InvalidToken (never Banned).
        {
            let g = db.lock();
            assert!(!g.users_by_id.contains_key("usr_bob_1"));
            assert_eq!(g.deleted_snapshots.len(), 1);
            assert_eq!(
                g.deleted_snapshots[0].e2ee_public_key.as_deref(),
                Some("BOB_PUB_1")
            );
            assert!(g.deleted_snapshots[0].totp_enabled);
            assert!(g.banned_usernames.is_empty());
            assert!(g.banned_ips.is_empty());
            assert!(!g.sessions_by_token.contains_key("tok_bob_web"));
            assert!(!g.sessions_by_token.contains_key("tok_bob_mob"));
            assert!(g.friends.is_empty());
        }
        let bob_verify_client = AstraHttpClient::new(&origin).unwrap();
        assert!(matches!(
            bob_verify_client.verify_session_strict("tok_bob_web").await,
            crate::net::VerifySessionStrictResult::InvalidToken
        ));

        // 4. User can re-register cleanly from scratch with the exact same username "bob".
        let reg = bob_verify_client
            .register("Bob Two", "bob", "new_pass_1234", "🦊")
            .await
            .expect("deleted user must be allowed to re-register with same username");
        let reg_user = reg.user.expect("new registered user");
        assert_eq!(reg_user.username, "bob");
        assert_ne!(reg_user.id, "usr_bob_1");
        assert!(!reg_user.is_banned);
        assert!(reg_user.e2ee_public_key.is_none());
        assert!(!db.lock().users_by_id[&reg_user.id].totp_enabled);
        assert!(reg.token.is_some());
    }

    #[tokio::test]
    async fn admin_user_deleted_realtime_removes_peer_or_logs_out_current_user() {
        let store = LocalStore::open_in_memory().unwrap();
        let secrets = Arc::new(crate::auth::MemorySecretStore::default());
        secrets
            .set_secret(crate::auth::SECRET_KEY_AUTH_TOKEN, b"tok_me")
            .unwrap();
        let me_e2ee = E2eeIdentity::generate().unwrap();
        secrets
            .set_secret(
                &crate::auth::e2ee_private_key_secret_name("usr_me"),
                &me_e2ee.to_pkcs8_der().unwrap(),
            )
            .unwrap();

        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Me".into(),
            ..Default::default()
        };
        let peer = NexusUser {
            id: "usr_peer".into(),
            username: "peer".into(),
            display_name: "Peer".into(),
            ..Default::default()
        };
        store.upsert_users(&[me.clone(), peer.clone()]).unwrap();
        store
            .trust_peer_key_pin("usr_me", "usr_peer", "PEER_PUB", true, 1_000)
            .unwrap();

        let http = AstraHttpClient::new("http://127.0.0.1:1").unwrap();
        let engine = AstraSessionEngine::from_bootstrap(
            http.clone(),
            store.clone(),
            BootstrapBundle {
                token: "tok_me".into(),
                user: me.clone(),
                e2ee_identity: Arc::new(me_e2ee),
                initial_data: crate::models::InitialDataResponse {
                    user: Some(me),
                    friends_state: Some(crate::models::FriendsState {
                        friends: vec![peer.clone()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                contacts: vec![peer],
                offline_cached: false,
            },
        );
        let mut ui_rx = engine.subscribe_ui();

        // 1. Peer deletion via realtime removes peer from AppState & LocalStore and notifies UI.
        engine
            .handle_server_event(ServerEvent::from_wire(
                "admin:user_deleted",
                vec![json!({ "userId": "usr_peer" })],
            ))
            .await;

        assert!(!engine.snapshot_state().users.contains_key("usr_peer"));
        assert!(engine.snapshot_state().friends_state.friends.is_empty());
        let mut saw_peer_deleted = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if matches!(ev, SessionUiEvent::UserDeleted(ref id) if id == "usr_peer") {
                saw_peer_deleted = true;
            }
        }
        assert!(saw_peer_deleted, "expected UserDeleted for usr_peer");

        // 2. Deleting the current user triggers AccountDeleted + clean local wipe of token & E2EE key.
        engine
            .handle_server_event(ServerEvent::from_wire(
                "admin:user_deleted",
                vec![json!({ "userId": "usr_me" })],
            ))
            .await;

        let ev = loop {
            match ui_rx.recv().await.unwrap() {
                SessionUiEvent::StateChanged => continue,
                other => break other,
            }
        };
        assert!(
            matches!(ev, SessionUiEvent::AccountDeleted(ref msg) if msg.contains("зарегистрироваться заново")),
            "expected AccountDeleted, got {ev:?}"
        );

        let auth = crate::auth::AuthManager::new(http, store, secrets.clone());
        auth.wipe_local_account_deleted(Some("usr_me"));
        assert!(matches!(
            secrets.get_secret_status(crate::auth::SECRET_KEY_AUTH_TOKEN),
            crate::auth::SecretReadResult::NotFound
        ));
        assert!(matches!(
            secrets.get_secret_status(&crate::auth::e2ee_private_key_secret_name("usr_me")),
            crate::auth::SecretReadResult::NotFound
        ));
    }

    #[tokio::test]
    async fn session_admin_reset_code_guards_and_recovery_request() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let reset_code_hits = Arc::new(AtomicUsize::new(0));
        let reset_code_hits_srv = reset_code_hits.clone();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits = reset_code_hits_srv.clone();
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
                    let first = lines.next().unwrap_or_default();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path = parts.next().unwrap_or("/").to_string();

                    let mut has_auth = false;
                    let mut content_len = 0usize;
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
                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);

                    let (status, resp_body) = match (method.as_str(), path.as_str()) {
                        ("POST", "/api/admin/users/usr_bob/reset-code") => {
                            hits.fetch_add(1, AtomicOrdering::SeqCst);
                            (
                                200,
                                br#"{"success":true,"userId":"usr_bob","resetCode":"RESET9988","expiresAt":1800000000000}"#.to_vec(),
                            )
                        }
                        ("POST", "/api/auth/reset-password") => {
                            assert!(!has_auth);
                            let parsed: Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(parsed["username"], "bob");
                            assert_eq!(parsed["resetCode"], "RESET9988");
                            assert_eq!(parsed["newPassword"], "FreshPass42!");
                            (200, br#"{"success":true,"invalidatedSessions":3}"#.to_vec())
                        }
                        _ => (404, br#"{"error":"not found"}"#.to_vec()),
                    };

                    let out = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_admin".into()));
        let store = LocalStore::open_in_memory().unwrap();

        let admin_user = NexusUser {
            id: "usr_admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            ..Default::default()
        };
        let dev_user = NexusUser {
            id: "usr_dev".into(),
            username: "dev".into(),
            role: "developer".into(),
            ..Default::default()
        };
        let bob_user = NexusUser {
            id: "usr_bob".into(),
            username: "bob".into(),
            role: "user".into(),
            ..Default::default()
        };

        let mut init = crate::models::InitialDataResponse {
            user: Some(admin_user.clone()),
            ..Default::default()
        };
        init.users.push(admin_user.clone());
        init.users.push(dev_user.clone());
        init.users.push(bob_user.clone());

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_admin".into(),
                user: admin_user,
                e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
                initial_data: init,
                contacts: vec![dev_user, bob_user],
                offline_cached: false,
            },
        );

        assert!(matches!(
            engine.admin_create_reset_code("   ").await.unwrap_err(),
            CoreError::InvalidArgument(_)
        ));
        assert!(matches!(
            engine
                .admin_create_reset_code("usr_admin")
                .await
                .unwrap_err(),
            CoreError::InvalidArgument(_)
        ));
        assert!(matches!(
            engine.admin_create_reset_code("usr_dev").await.unwrap_err(),
            CoreError::InvalidArgument(_)
        ));
        assert_eq!(reset_code_hits.load(AtomicOrdering::SeqCst), 0);

        let created = engine.admin_create_reset_code("usr_bob").await.unwrap();
        assert!(created.success);
        assert_eq!(created.user_id, "usr_bob");
        assert_eq!(created.reset_code, "RESET9988");
        assert_eq!(reset_code_hits.load(AtomicOrdering::SeqCst), 1);

        let reset_resp = engine
            .reset_password_with_code("Bob", "reset 9988", "FreshPass42!")
            .await
            .unwrap();
        assert!(reset_resp.success);
        assert_eq!(reset_resp.invalidated_sessions, 3);

        engine.stop();
        srv.abort();
    }

    async fn read_mock_http_request(sock: &mut tokio::net::TcpStream) -> Option<(String, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let hdr_end = loop {
            let n = match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
        };
        let hdr = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
        let path = hdr
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_string();
        Some((path, hdr))
    }

    async fn accept_mock_socketio_ws(
        mut sock: tokio::net::TcpStream,
        hdr: &str,
        sid: &str,
        ns_sid: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let sec_key = hdr
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .unwrap_or_default();
        let accept =
            tokio_tungstenite::tungstenite::handshake::derive_accept_key(sec_key.as_bytes());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            sock,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let _ = ws
            .send(WsMessage::Text(
                format!(
                    r#"0{{"sid":"{sid}","upgrades":[],"pingInterval":25000,"pingTimeout":20000}}"#
                )
                .into(),
            ))
            .await;
        let _ = ws.next().await;
        let _ = ws
            .send(WsMessage::Text(format!(r#"40{{"sid":"{ns_sid}"}}"#).into()))
            .await;
        ws
    }

    #[tokio::test]
    async fn users_online_event_hydrates_unknown_users_and_preserves_existing_e2ee_keys() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Some((_path, hdr)) = read_mock_http_request(&mut sock).await else {
                        return;
                    };
                    if hdr.to_ascii_lowercase().contains("upgrade: websocket") {
                        let mut ws = accept_mock_socketio_ws(sock, &hdr, "ws_ol", "ns_ol").await;
                        let _ = ws
                            .send(WsMessage::Text(
                                r#"42["users:online",[{"id":"usr_carol","displayName":"Carol Online"},{"id":"usr_dave","displayName":"Dave"}]]"#
                                    .into(),
                            ))
                            .await;
                        while let Some(Ok(_)) = ws.next().await {}
                        return;
                    }
                    let body = br#"{"ok":true,"serverTime":9000,"messages":[],"onlineUsers":[]}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_ol".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let alice = Arc::new(E2eeIdentity::generate().unwrap());
        let carol_pub = Arc::new(E2eeIdentity::generate().unwrap())
            .public_key_base64()
            .to_string();

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_ol".into(),
                user: NexusUser {
                    id: "usr_alice".into(),
                    username: "alice".into(),
                    display_name: "Alice".into(),
                    ..Default::default()
                },
                e2ee_identity: alice,
                initial_data: crate::models::InitialDataResponse::default(),
                contacts: vec![NexusUser {
                    id: "usr_carol".into(),
                    username: "carol".into(),
                    display_name: "Carol".into(),
                    avatar: "/av/carol.png".into(),
                    e2ee_public_key: Some(carol_pub.clone()),
                    ..Default::default()
                }],
                offline_cached: false,
            },
        );
        engine.start();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let snap = engine.snapshot_state();
            if snap.is_user_online("usr_dave") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let snap = engine.snapshot_state();
        assert!(snap.is_user_online("usr_dave"));
        assert!(snap.is_user_online("usr_carol"));
        let dave = snap
            .users
            .get("usr_dave")
            .expect("unknown online user must be hydrated into state.users");
        assert_eq!(dave.display_name, "Dave");
        let carol = snap.users.get("usr_carol").expect("carol exists");
        assert_eq!(carol.display_name, "Carol Online");
        assert_eq!(carol.avatar, "/av/carol.png");
        assert_eq!(carol.e2ee_public_key.as_deref(), Some(carol_pub.as_str()));

        engine.stop();
        srv.abort();
    }

    #[test]
    fn should_force_reconnect_on_stall_respects_connection_and_threshold() {
        assert!(!should_force_reconnect_on_stall(
            false,
            Some(REALTIME_INBOUND_STALL_TIMEOUT + Duration::from_secs(10)),
            REALTIME_INBOUND_STALL_TIMEOUT,
        ));
        assert!(!should_force_reconnect_on_stall(
            true,
            None,
            REALTIME_INBOUND_STALL_TIMEOUT,
        ));
        assert!(!should_force_reconnect_on_stall(
            true,
            Some(REALTIME_INBOUND_STALL_TIMEOUT - Duration::from_secs(1)),
            REALTIME_INBOUND_STALL_TIMEOUT,
        ));
        assert!(should_force_reconnect_on_stall(
            true,
            Some(REALTIME_INBOUND_STALL_TIMEOUT),
            REALTIME_INBOUND_STALL_TIMEOUT,
        ));
    }

    #[tokio::test]
    async fn presence_payload_includes_channel_id_and_reconnect_resyncs_online_users() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bg_sync_hits = Arc::new(AtomicUsize::new(0));
        let presence_payload = Arc::new(tokio::sync::Mutex::new(None::<Value>));
        let bg_c = bg_sync_hits.clone();
        let pres_c = presence_payload.clone();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bg = bg_c.clone();
                let pres = pres_c.clone();
                tokio::spawn(async move {
                    let Some((path, hdr)) = read_mock_http_request(&mut sock).await else {
                        return;
                    };
                    if hdr.to_ascii_lowercase().contains("upgrade: websocket") {
                        let mut ws =
                            accept_mock_socketio_ws(sock, &hdr, "ws_pres", "ns_pres").await;
                        while let Some(Ok(msg)) = ws.next().await {
                            if let WsMessage::Text(txt) = msg
                                && let Some(json_arr) = txt.strip_prefix("42")
                                && let Ok(Value::Array(items)) = serde_json::from_str(json_arr)
                                && items.first().and_then(Value::as_str)
                                    == Some("client:presence_state")
                                && let Some(obj) = items.get(1)
                            {
                                *pres.lock().await = Some(obj.clone());
                            }
                        }
                        return;
                    }
                    if path.starts_with("/api/background/sync") {
                        bg.fetch_add(1, Ordering::SeqCst);
                        let body = br#"{"ok":true,"serverTime":9000,"messages":[],"onlineUsers":[{"id":"usr_bob","displayName":"Bob"}]}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        return;
                    }
                    let body = br#"{"messages":[],"hasMore":false}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_pres".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let alice = Arc::new(E2eeIdentity::generate().unwrap());

        let engine = AstraSessionEngine::from_bootstrap(
            http,
            store,
            BootstrapBundle {
                token: "tok_pres".into(),
                user: NexusUser {
                    id: "usr_alice".into(),
                    username: "alice".into(),
                    display_name: "Alice".into(),
                    ..Default::default()
                },
                e2ee_identity: alice,
                initial_data: crate::models::InitialDataResponse {
                    channels: vec![NexusChannel {
                        id: "general".into(),
                        name: "Основной".into(),
                        kind: "text".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                contacts: Vec::new(),
                offline_cached: false,
            },
        );
        engine.start();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if engine.snapshot_state().realtime_connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            engine.snapshot_state().realtime_connected,
            "initial WS session must connect"
        );
        assert!(
            engine.realtime_client().last_inbound_age().is_some(),
            "connected WS session must track last inbound timestamp"
        );

        engine.select_channel("general").await;
        let pres_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < pres_deadline {
            if presence_payload
                .lock()
                .await
                .as_ref()
                .is_some_and(|v| v["channelId"].as_str() == Some("general"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let payload = presence_payload
            .lock()
            .await
            .clone()
            .expect("expected client:presence_state emission");
        assert_eq!(payload["visible"], Value::Bool(true));
        assert_eq!(payload["channelId"].as_str(), Some("general"));
        assert_eq!(payload["activeChannelId"].as_str(), Some("general"));

        // Force a reconnect and verify the reconnect path runs background delta sync
        // and hydrates online users from HTTP /api/background/sync.
        engine
            .realtime_client()
            .force_reconnect_on(&tokio::runtime::Handle::current());
        let resync_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < resync_deadline {
            let snap = engine.snapshot_state();
            if bg_sync_hits.load(Ordering::SeqCst) >= 1 && snap.is_user_online("usr_bob") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            bg_sync_hits.load(Ordering::SeqCst) >= 1,
            "reconnect must trigger background delta sync"
        );
        assert!(
            engine.snapshot_state().is_user_online("usr_bob"),
            "reconnect background sync must populate online users"
        );

        engine.stop();
        srv.abort();
    }

    #[tokio::test]
    async fn call_attempt_connection_failure_then_immediate_retry_succeeds() {
        let sync_signal_call_id = Arc::new(Mutex::new(String::new()));
        let sync_sig_srv = sync_signal_call_id.clone();

        let origin = spawn_session_mock(move |method, path, _body| {
            let sync_sig_c = sync_sig_srv.clone();
            async move {
                if method == "POST" && path == "/api/dm/call" {
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        br#"{"ok":true}"#.to_vec(),
                    );
                }
                if method == "GET" && path.starts_with("/api/background/sync") {
                    let cid = sync_sig_c.lock().clone();
                    let payload = if cid.is_empty() {
                        json!({ "serverTime": 999_999 })
                    } else {
                        json!({
                            "serverTime": 999_999,
                            "callSignals": [{
                                "channelId": "dm:usr_a_usr_b",
                                "callId": cid,
                                "status": "ended",
                                "reason": "Не удалось установить соединение",
                                "at": 999_998
                            }]
                        })
                    };
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&payload).unwrap(),
                    );
                }
                (200, vec![], br#"{"ok":true}"#.to_vec())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_call_retry".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_call_retry".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);
        let mut ui_rx = engine.subscribe_ui();

        // 1. First call attempt starts cleanly
        let first = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", false)
            .await
            .unwrap();
        assert_eq!(first.channel_id, "dm:usr_a_usr_b");

        // Simulating peer accept + voice join while LiveKit subsequently fails
        engine
            .handle_server_event(ServerEvent::DmCallAccepted(json!({
                "channelId": "dm:usr_a_usr_b",
                "callId": first.call_id,
                "withVideo": false
            })))
            .await;
        engine
            .join_voice_signaling("dm:usr_a_usr_b", false, true, false, false)
            .await;
        assert_eq!(
            engine.snapshot_state().active_voice_channel_id.as_deref(),
            Some("dm:usr_a_usr_b")
        );

        // Connection drops / server emits dm:call_ended after failed connect
        engine
            .handle_server_event(ServerEvent::DmCallEnded(json!({
                "channelId": "dm:usr_a_usr_b",
                "callId": first.call_id,
                "reason": "Не удалось установить соединение"
            })))
            .await;
        assert!(engine.snapshot_state().active_voice_channel_id.is_none());
        assert!(engine.snapshot_state().outgoing_call.is_none());
        assert!(engine.snapshot_state().incoming_call.is_none());

        // Immediate retry call MUST succeed without InvalidArgument("Уже идёт активный звонок или вызов")
        let retry = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", false)
            .await
            .expect("retry call after connection failure must succeed");
        assert_ne!(retry.call_id, first.call_id);

        // Incoming failedConnect history card also reconciles stale call banners if signal was dropped
        let ts_now = unix_now_ms();
        engine
            .handle_server_event(ServerEvent::ChatMessage(json!({
                "id": "msg_failed_call_1",
                "channelId": "dm:usr_a_usr_b",
                "userId": "usr_a",
                "text": "🔴 Не удалось соединиться",
                "timestamp": ts_now,
                "callInfo": {
                    "status": "missed",
                    "failedConnect": true,
                    "withVideo": false,
                    "durationSec": 0
                }
            })))
            .await;
        assert!(engine.snapshot_state().outgoing_call.is_none());

        // 2. Delta sync (`callSignals`) clears stuck outgoing + voice state even if WS missed `dm:call_ended`
        let synced_call = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", false)
            .await
            .unwrap();
        engine
            .join_voice_signaling("dm:usr_a_usr_b", false, true, false, false)
            .await;
        *sync_signal_call_id.lock() = synced_call.call_id.clone();
        engine.sync_delta_now().await.unwrap();
        assert!(engine.snapshot_state().active_voice_channel_id.is_none());
        assert!(engine.snapshot_state().outgoing_call.is_none());

        // Drain UI events and confirm CallEnded notifications arrived
        let mut saw_ended = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if matches!(ev, SessionUiEvent::CallEnded { .. }) {
                saw_ended = true;
            }
        }
        assert!(saw_ended);

        // 3. Call after reset_local_call_state also succeeds immediately
        let third = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", true)
            .await
            .unwrap();
        engine.reset_local_call_state(Some(&third.channel_id));
        assert!(engine.snapshot_state().outgoing_call.is_none());
        let fourth = engine
            .start_dm_call("dm:usr_b_usr_a", "usr_b", false)
            .await
            .expect("immediate retry after reset_local_call_state must succeed");
        assert!(!fourth.with_video);

        engine.stop();
    }

    #[tokio::test]
    async fn accept_dm_call_error_still_clears_incoming_call_and_allows_redial() {
        let origin = spawn_session_mock(|method, path, body| async move {
            if method == "POST" && path == "/api/dm/call" {
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if parsed.get("action").and_then(|v| v.as_str()) == Some("accept") {
                    return (
                        409,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"Нет активного входящего звонка для принятия"}"#
                            .as_bytes()
                            .to_vec(),
                    );
                }
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true}"#.to_vec(),
                );
            }
            (200, vec![], br#"{"ok":true}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_accept_err".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_accept_err".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);
        let mut ui_rx = engine.subscribe_ui();

        engine
            .handle_server_event(ServerEvent::DmIncomingCall(json!({
                "callId": "call_stale_409",
                "channelId": "dm:usr_a_usr_b",
                "callerId": "usr_b",
                "callerName": "Bob",
                "withVideo": false
            })))
            .await;
        assert!(engine.snapshot_state().incoming_call.is_some());

        engine
            .join_voice_signaling("dm:usr_a_usr_b", false, true, false, false)
            .await;
        let accept_err = engine
            .accept_dm_call("dm:usr_a_usr_b", "usr_b", false)
            .await
            .unwrap_err();
        assert!(matches!(
            accept_err,
            CoreError::HttpStatus { status: 409, .. }
        ));
        assert!(
            engine.snapshot_state().incoming_call.is_none(),
            "failed accept_dm_call must not leave incoming_call stuck"
        );
        assert!(
            engine.snapshot_state().active_voice_channel_id.is_none(),
            "409 accept_dm_call must clear optimistic voice signaling"
        );

        let mut saw_ended = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if matches!(ev, SessionUiEvent::CallEnded { .. }) {
                saw_ended = true;
            }
        }
        assert!(saw_ended, "409 accept_dm_call must notify UI via CallEnded");

        // Starting an immediate redial must now succeed
        let redial = engine
            .start_dm_call("dm:usr_a_usr_b", "usr_b", false)
            .await
            .expect("redial after failed accept must succeed");
        assert_eq!(redial.target_user_id, "usr_b");

        engine.stop();
    }

    #[tokio::test]
    async fn expired_ringing_call_ttl_self_heals_on_start_dm_call() {
        let origin = spawn_session_mock(|method, path, _body| async move {
            if method == "POST" && path == "/api/dm/call" {
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"ok":true}"#.to_vec(),
                );
            }
            (200, vec![], br#"{"ok":true}"#.to_vec())
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_ttl".into()));
        let store = LocalStore::open_in_memory().unwrap();
        let bundle = BootstrapBundle {
            token: "tok_ttl".into(),
            user: NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            e2ee_identity: Arc::new(E2eeIdentity::generate().unwrap()),
            initial_data: Default::default(),
            contacts: vec![],
            offline_cached: false,
        };
        let engine = AstraSessionEngine::from_bootstrap(http, store, bundle);

        // Seed an old ringing call exceeding CALL_RINGING_MAX_TTL_MS
        engine
            .handle_server_event(ServerEvent::DmIncomingCall(json!({
                "callId": "call_ancient",
                "channelId": "dm:usr_a_usr_c",
                "callerId": "usr_c",
                "callerName": "Charlie",
                "withVideo": false,
                "startedAt": 1000
            })))
            .await;
        assert!(engine.snapshot_state().incoming_call.is_some());

        // Calling start_dm_call purges the expired ringing banner automatically and succeeds
        let call = engine
            .start_dm_call("dm:usr_a_usr_b", "usr_b", false)
            .await
            .expect("expired incoming call must auto-purge on start_dm_call");
        assert!(engine.snapshot_state().incoming_call.is_none());
        assert_eq!(call.target_user_id, "usr_b");

        engine.stop();
    }
}
