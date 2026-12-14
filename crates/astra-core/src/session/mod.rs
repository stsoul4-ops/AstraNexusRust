use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};
use uuid::Uuid;

use crate::auth::{BootstrapBundle, META_KEY_LAST_SYNC_MS};
use crate::crypto::{
    AttachmentEncryptInput, E2EE_ATTACHMENT_FILENAME, E2EE_ATTACHMENT_MIME, E2eeIdentity,
    decrypt_attachment_bytes, encrypt_attachment_bytes, format_payload_with_meta,
};
use crate::error::{CoreError, CoreResult};
use crate::models::{
    E2eeAttachmentMetaItem, NexusAttachment, NexusChannel, NexusMessage, NexusUser,
    SendMessageRequest, UserCustomMeta, canonicalize_channel_id,
};
use crate::net::{AstraHttpClient, ChunkedUploadRequest};
use crate::realtime::{
    ClientEvent, RealtimeClient, RealtimeNotification, RealtimeStatus, RealtimeTransportMode,
    ServerEvent,
};
use crate::reducer::{AppState, CoreAction, CoreEffect, reduce};
use crate::store::LocalStore;

#[derive(Debug, Clone)]
pub enum SessionUiEvent {
    StateChanged,
    SessionRevoked,
    AccountBanned(String),
    Notice(String),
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

/// Live session orchestrator tying `RealtimeClient` (WS / `polling-only` anti-TSPU),
/// `AstraHttpClient`, `LocalStore` (SQLite WAL), `E2eeIdentity` (RAM decryption/encryption),
/// `AppState` reducer, delta sync (`/api/background/sync`), and background `outbox` delivery worker.
#[derive(Clone)]
pub struct AstraSessionEngine {
    http: AstraHttpClient,
    realtime: RealtimeClient,
    store: LocalStore,
    e2ee: Arc<E2eeIdentity>,
    current_user: NexusUser,
    token: String,
    state: Arc<RwLock<AppState>>,
    ram_e2ee_outbox: Arc<Mutex<HashMap<String, PendingE2eePayload>>>,
    outbox_notify: Arc<Notify>,
    ui_tx: broadcast::Sender<SessionUiEvent>,
    running: Arc<AtomicBool>,
    stop_txs: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
    last_typing_sent_ms: Arc<Mutex<HashMap<String, i64>>>,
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

        let mut init_data = bundle.initial_data;
        if init_data.user.is_none() {
            init_data.user = Some(bundle.user.clone());
        }
        let _ = reduce(&mut app_state, CoreAction::Bootstrap(Box::new(init_data)));
        let _ = reduce(&mut app_state, CoreAction::ApplyContacts(bundle.contacts));

        // Hydrate any additional persisted SQLite messages & outbox items
        if let Ok(stored_channels) = store.list_channels() {
            for row in stored_channels {
                app_state
                    .last_activity_by_channel
                    .entry(row.channel.id.clone())
                    .and_modify(|cur| *cur = (*cur).max(row.last_activity_ms))
                    .or_insert(row.last_activity_ms);
                if let Ok(msgs) = store.list_messages(&row.channel.id, 60) {
                    for m in msgs {
                        let dec = decrypt_with_state_keys(&bundle.e2ee_identity, &app_state, &m);
                        let _ = reduce(&mut app_state, CoreAction::ReceiveMessage(dec));
                    }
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

        Self {
            http,
            realtime,
            store,
            e2ee: bundle.e2ee_identity,
            current_user: bundle.user,
            token: bundle.token,
            state: Arc::new(RwLock::new(app_state)),
            ram_e2ee_outbox: Arc::new(Mutex::new(HashMap::new())),
            outbox_notify: Arc::new(Notify::new()),
            ui_tx,
            running: Arc::new(AtomicBool::new(false)),
            stop_txs: Arc::new(Mutex::new(Vec::new())),
            last_typing_sent_ms: Arc::new(Mutex::new(HashMap::new())),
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

    pub fn e2ee_public_key_b64(&self) -> &str {
        self.e2ee.public_key_base64()
    }

    /// Starts the live Realtime connection, heartbeat/delta-sync watchdog, and Outbox worker.
    pub fn start(&self) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.realtime.start();

        let (rt_stop_tx, rt_stop_rx) = oneshot::channel();
        let (hb_stop_tx, hb_stop_rx) = oneshot::channel();
        let (ob_stop_tx, ob_stop_rx) = oneshot::channel();
        {
            let mut guard = self.stop_txs.lock();
            guard.push(rt_stop_tx);
            guard.push(hb_stop_tx);
            guard.push(ob_stop_tx);
        }

        let me_rt = self.clone();
        tokio::spawn(async move { me_rt.run_realtime_consumer(rt_stop_rx).await });

        let me_hb = self.clone();
        tokio::spawn(async move { me_hb.run_heartbeat_and_sync_loop(hb_stop_rx).await });

        let me_ob = self.clone();
        tokio::spawn(async move { me_ob.run_outbox_worker(ob_stop_rx).await });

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
                "activeChannelId": canon,
            })))
            .await;
        self.notify_ui();

        // Fetch fresh page from server (non-fatal if offline)
        if let Ok(page) = self.http.fetch_channel_messages(&canon, 50, None).await {
            let decrypted: Vec<NexusMessage> = {
                let st = self.state.read();
                page.messages
                    .iter()
                    .map(|m| decrypt_with_state_keys(&self.e2ee, &st, m))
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
                let decrypted: Vec<NexusMessage> = {
                    let st = self.state.read();
                    page.messages
                        .iter()
                        .map(|m| decrypt_with_state_keys(&self.e2ee, &st, m))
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

        let wire_preview = if is_e2ee {
            "🔒 Зашифрованное сообщение".to_string()
        } else {
            trimmed.clone()
        };
        let payload_json = serde_json::to_string(&SendMessageRequest {
            channel_id: canon.clone(),
            text: wire_preview,
            client_temp_id: Some(temp_id.clone()),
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
        let canon = canonicalize_channel_id(channel_id);
        let temp_id = format!("tmp_{}", Uuid::new_v4().simple());
        let now = unix_now_ms();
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
                    view_once: false,
                })
                .await?;
            att.encrypted = Some(true);
            att.size = Some(data.len() as u64);
            let meta_payload = format_payload_with_meta(&[enc.meta], caption.trim());
            (att, meta_payload)
        } else {
            let mut att = self
                .http
                .upload_attachment(ChunkedUploadRequest {
                    file_name: &file_name,
                    mime_type: &mime_type,
                    data: &data,
                    view_once: false,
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
            (att, caption.trim().to_string())
        };

        if is_e2ee {
            self.ram_e2ee_outbox.lock().insert(
                temp_id.clone(),
                PendingE2eePayload {
                    plaintext: effective_plaintext.clone(),
                    attachment: Some(uploaded_att.clone()),
                },
            );
        }

        let display_text = if is_e2ee {
            if caption.trim().is_empty() {
                format!("🔒 Файл: {file_name}")
            } else {
                caption.trim().to_string()
            }
        } else if caption.trim().is_empty() {
            file_name
        } else {
            caption.trim().to_string()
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
                },
            )
        };
        self.apply_effects(effects).await;
        self.notify_ui();
        self.outbox_notify.notify_one();
        Ok(temp_id)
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
        let mut payload = self.realtime.poll_background_sync(since).await?;
        let count = payload.messages.len();
        {
            let st = self.state.read();
            payload.messages = payload
                .messages
                .iter()
                .map(|m| decrypt_with_state_keys(&self.e2ee, &st, m))
                .collect();
        }
        let server_ts = payload.server_time;
        let effs = {
            let mut st = self.state.write();
            reduce(&mut st, CoreAction::ApplyBackgroundSync(payload))
        };
        if server_ts > 0 {
            let _ = self
                .store
                .set_meta(META_KEY_LAST_SYNC_MS, &server_ts.to_string());
        }
        self.apply_effects(effs).await;
        self.notify_ui();
        Ok(count)
    }

    fn should_encrypt_channel(&self, canon_channel_id: &str) -> bool {
        if !canon_channel_id.starts_with("dm:") {
            return false;
        }
        let st = self.state.read();
        st.dm_peer_for_channel(canon_channel_id)
            .and_then(|u| u.e2ee_public_key.as_deref())
            .is_some_and(|k| !k.trim().is_empty())
    }

    async fn run_realtime_consumer(self, mut stop_rx: oneshot::Receiver<()>) {
        let mut rx = self.realtime.subscribe();
        let mut has_connected_once = false;

        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                notif = rx.recv() => {
                    match notif {
                        Ok(RealtimeNotification::StatusChanged(status)) => {
                            match status {
                                RealtimeStatus::Connected { transport, .. } => {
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
                                        let _ = self.sync_delta_now().await;
                                        self.outbox_notify.notify_one();
                                    }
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
                                    let mut st = self.state.write();
                                    reduce(&mut st, CoreAction::SetRealtimeConnection {
                                        connected: false,
                                        transport: format!("reconnecting ({reason})"),
                                    });
                                    drop(st);
                                    self.notify_ui();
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
                            let _ = self.sync_delta_now().await;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    async fn emit_user_login_and_presence(&self) {
        let u = &self.current_user;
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
                "activeChannelId": active_ch,
            })))
            .await;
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
            ServerEvent::ChatMessage(val) => {
                if let Ok(raw_msg) = serde_json::from_value::<NexusMessage>(val) {
                    let norm = raw_msg.normalize();
                    let dec = {
                        let st = self.state.read();
                        decrypt_with_state_keys(&self.e2ee, &st, &norm)
                    };
                    let effs = {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::ReceiveMessage(dec))
                    };
                    self.apply_effects(effs).await;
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
                    .get("editedText")
                    .or_else(|| val.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let edited_at = val.get("editedAt").and_then(|v| v.as_i64()).unwrap_or(now);
                if !ch.is_empty() && !mid.is_empty() {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyMessageEdited {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                                edited_text: edited.to_string(),
                                edited_at,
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
                    .get("messageId")
                    .or_else(|| val.get("id"))
                    .and_then(|v| v.as_str())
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
                let ch = val.get("channelId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = val.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                if !ch.is_empty()
                    && !mid.is_empty()
                    && let Some(r_val) = val.get("reactions").cloned()
                    && let Ok(reactions) =
                        serde_json::from_value::<HashMap<String, Vec<String>>>(r_val)
                {
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyReactionUpdated {
                                channel_id: ch.to_string(),
                                message_id: mid.to_string(),
                                reactions,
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
                let ts = val.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(now);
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
                let ids: Vec<String> = match val {
                    Value::Array(arr) => arr
                        .into_iter()
                        .filter_map(|item| {
                            item.as_str().map(ToOwned::to_owned).or_else(|| {
                                item.get("id")
                                    .and_then(|i| i.as_str())
                                    .map(ToOwned::to_owned)
                            })
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                {
                    let mut st = self.state.write();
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
                    let last_seen = val.get("lastSeen").and_then(|v| v.as_i64());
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
            ServerEvent::ChannelCreated(val) | ServerEvent::GroupUpdated(val) => {
                let ch_val = val
                    .get("channel")
                    .or_else(|| val.get("group"))
                    .cloned()
                    .unwrap_or(val);
                if let Ok(ch) = serde_json::from_value::<NexusChannel>(ch_val) {
                    let _ = self.store.upsert_channels(std::slice::from_ref(&ch));
                    {
                        let mut st = self.state.write();
                        reduce(&mut st, CoreAction::ApplyChannelCreated(ch));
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
                    let effs = {
                        let mut st = self.state.write();
                        reduce(
                            &mut st,
                            CoreAction::ApplyChannelDeleted {
                                channel_id: ch.to_string(),
                            },
                        )
                    };
                    self.apply_effects(effs).await;
                    self.notify_ui();
                }
            }
            ServerEvent::VoiceAuthRequired(_) => {
                self.emit_user_login_and_presence().await;
            }
            _ => {}
        }
    }

    async fn run_heartbeat_and_sync_loop(self, mut stop_rx: oneshot::Receiver<()>) {
        let mut typing_prune = tokio::time::interval(Duration::from_secs(2));
        let mut sync_tick = tokio::time::interval(Duration::from_secs(15));
        sync_tick.tick().await;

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
                        let active_ch = self.state.read().active_channel_id.clone();
                        let _ = self.realtime.emit(ClientEvent::ClientPresenceState(json!({
                            "visible": true,
                            "activeChannelId": active_ch,
                        }))).await;
                    } else {
                        let _ = self.sync_delta_now().await;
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
    pub async fn flush_outbox_once(&self) {
        let items = match self.store.list_outbox_fifo() {
            Ok(v) => v,
            Err(_) => return,
        };
        let now = unix_now_ms();

        for item in items {
            if item.retry_count >= 8 {
                continue;
            }
            // Exponential backoff for previously failed items: 1s, 2s, 4s, 8s, 15s
            if item.retry_count > 0 {
                let wait_ms = (1_000i64 << (item.retry_count - 1).min(4)).min(15_000);
                if now - item.updated_at < wait_ms {
                    continue;
                }
            }

            let Ok(mut req) = serde_json::from_str::<SendMessageRequest>(&item.payload_json) else {
                let _ = self.store.remove_outbox(&item.client_temp_id);
                continue;
            };
            req.client_temp_id = Some(item.client_temp_id.clone());

            // If RAM E2EE plaintext exists for this temp ID, encrypt freshly against peer's current keys!
            let ram_pending = self
                .ram_e2ee_outbox
                .lock()
                .get(&item.client_temp_id)
                .cloned();
            if let Some(ref pending) = ram_pending {
                let (peer_pub, extra_pubs) = self.collect_e2ee_target_keys(&item.channel_id);
                if let Some(peer_key) = peer_pub {
                    match self.e2ee.encrypt_dm_text(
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
                            if let Some(ref att) = pending.attachment {
                                req.attachment = Some(att.clone());
                            }
                        }
                        Err(err) => {
                            self.mark_outbox_failed(&item, &err.to_string()).await;
                            continue;
                        }
                    }
                }
            }

            match self.http.send_message_http(&req).await {
                Ok(mut server_msg) => {
                    if let Some(pending) = self.ram_e2ee_outbox.lock().remove(&item.client_temp_id)
                    {
                        server_msg = crate::crypto::apply_decoded_plaintext_to_message(
                            &server_msg,
                            &pending.plaintext,
                        );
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
                Err(CoreError::Unauthorized) => {
                    let _ = self.ui_tx.send(SessionUiEvent::SessionRevoked);
                    return;
                }
                Err(CoreError::Banned(reason)) => {
                    let _ = self.ui_tx.send(SessionUiEvent::AccountBanned(reason));
                    return;
                }
                Err(err) => {
                    self.mark_outbox_failed(&item, &err.to_string()).await;
                }
            }
        }
    }

    async fn mark_outbox_failed(&self, item: &crate::models::OutboxItem, err: &str) {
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

    fn collect_e2ee_target_keys(&self, channel_id: &str) -> (Option<String>, Vec<String>) {
        let st = self.state.read();
        let mut extras = Vec::new();
        if let Some(me) = st.users.get(&self.current_user.id) {
            extras.extend(me.e2ee_public_keys.iter().cloned());
        }
        let Some(peer) = st.dm_peer_for_channel(channel_id) else {
            return (None, extras);
        };
        let primary = peer
            .e2ee_public_key
            .clone()
            .filter(|k| !k.trim().is_empty());
        extras.extend(peer.e2ee_public_keys.iter().cloned());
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
                CoreEffect::RemoveOutbox { client_temp_id } => {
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

    fn notify_ui(&self) {
        let _ = self.ui_tx.send(SessionUiEvent::StateChanged);
    }
}

fn decrypt_with_state_keys(
    e2ee: &E2eeIdentity,
    state: &AppState,
    msg: &NexusMessage,
) -> NexusMessage {
    if !msg.is_e2ee() {
        return msg.clone();
    }
    let me_id = state.current_user_id.as_deref().unwrap_or("");
    let peer_pub = state
        .dm_peer_for_channel(&msg.channel_id)
        .and_then(|u| u.e2ee_public_key.as_deref());
    e2ee.decrypt_message_if_needed(msg, me_id, peer_pub)
        .unwrap_or_else(|_| msg.clone())
}

fn extract_upload_rel_path(raw_url: &str) -> CoreResult<String> {
    let clean = raw_url.trim();
    if clean.starts_with("/uploads/") || clean.starts_with("/downloads/") {
        return Ok(clean.split('?').next().unwrap_or(clean).to_string());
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
}
