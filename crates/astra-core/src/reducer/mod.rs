use std::collections::{HashMap, HashSet};

use crate::models::{
    BackgroundSyncPayload, DeliveryState, DmCallBanner, InitialDataResponse, NexusChannel,
    NexusMessage, NexusPoll, NexusUser, OutboxItem, OutboxState, PinnedMessageRecord, ReplyToInfo,
    TicTacToeGame, UserCustomMeta, VoicePeerState, canonicalize_channel_id, make_dm_channel_id,
    make_saved_channel_id, split_dm_pair,
};

pub const TYPING_TTL_MS: i64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypingIndicator {
    pub user_id: String,
    pub display_name: String,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub server_name: String,
    pub current_user_id: Option<String>,
    pub current_user: Option<NexusUser>,
    pub active_channel_id: Option<String>,
    pub active_origin: String,
    pub route_16k_capped: bool,
    pub transport_label: String,
    pub realtime_connected: bool,
    pub realtime_transport: String,
    pub channels: Vec<NexusChannel>,
    pub users: HashMap<String, NexusUser>,
    pub online_user_ids: HashSet<String>,
    pub messages_by_channel: HashMap<String, Vec<NexusMessage>>,
    pub has_more_by_channel: HashMap<String, bool>,
    pub loading_older_by_channel: HashSet<String>,
    pub last_activity_by_channel: HashMap<String, i64>,
    pub unread_counts: HashMap<String, u32>,
    pub unread_mentions: HashMap<String, Vec<String>>,
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    pub pinned_messages: HashMap<String, Vec<PinnedMessageRecord>>,
    pub typing_by_channel: HashMap<String, HashMap<String, TypingIndicator>>,
    pub voice_states: HashMap<String, Vec<VoicePeerState>>,
    pub active_voice_channel_id: Option<String>,
    pub incoming_call: Option<DmCallBanner>,
    pub outgoing_call: Option<DmCallBanner>,
    pub outbox: Vec<OutboxItem>,
    pub last_sync_ms: i64,
}

impl AppState {
    /// Returns DM channels sorted strictly by latest activity (`last_activity_ms DESC`).
    pub fn sorted_dm_channels(&self) -> Vec<&NexusChannel> {
        let mut dms: Vec<&NexusChannel> = self.channels.iter().filter(|c| c.is_dm()).collect();
        dms.sort_by(|a, b| {
            let ta = self
                .last_activity_by_channel
                .get(&a.id)
                .copied()
                .unwrap_or(0);
            let tb = self
                .last_activity_by_channel
                .get(&b.id)
                .copied()
                .unwrap_or(0);
            tb.cmp(&ta).then_with(|| a.name.cmp(&b.name))
        });
        dms
    }

    pub fn active_messages(&self) -> &[NexusMessage] {
        let Some(ref ch) = self.active_channel_id else {
            return &[];
        };
        self.messages_by_channel
            .get(ch)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn is_user_online(&self, user_id: &str) -> bool {
        self.online_user_ids.contains(user_id)
    }

    /// Resolves the peer `NexusUser` for a `dm:<uidA>_<uidB>` channel relative to `current_user_id`.
    pub fn dm_peer_id_for_channel(&self, channel_id: &str) -> Option<String> {
        let me = self.current_user_id.as_deref()?;
        let canon = canonicalize_channel_id(channel_id);
        let rest = canon.strip_prefix("dm:")?;
        let (a, b) = split_dm_pair(rest)?;
        if a == me {
            Some(b.to_string())
        } else if b == me {
            Some(a.to_string())
        } else {
            None
        }
    }

    pub fn dm_peer_for_channel(&self, channel_id: &str) -> Option<&NexusUser> {
        let peer_id = self.dm_peer_id_for_channel(channel_id)?;
        self.users.get(&peer_id)
    }

    pub fn oldest_timestamp_for_channel(&self, channel_id: &str) -> Option<i64> {
        let canon = canonicalize_channel_id(channel_id);
        self.messages_by_channel
            .get(&canon)
            .and_then(|list| list.first())
            .map(|m| m.timestamp)
    }

    pub fn has_more_messages(&self, channel_id: &str) -> bool {
        let canon = canonicalize_channel_id(channel_id);
        self.has_more_by_channel
            .get(&canon)
            .copied()
            .unwrap_or(true)
    }

    pub fn typing_names_for_channel(&self, channel_id: &str, now_ms: i64) -> Vec<String> {
        let canon = canonicalize_channel_id(channel_id);
        let me = self.current_user_id.as_deref().unwrap_or("");
        let Some(map) = self.typing_by_channel.get(&canon) else {
            return Vec::new();
        };
        let mut names: Vec<String> = map
            .values()
            .filter(|t| t.user_id != me && t.expires_at_ms > now_ms)
            .map(|t| {
                if !t.display_name.trim().is_empty() {
                    t.display_name.clone()
                } else {
                    self.users
                        .get(&t.user_id)
                        .map(|u| u.effective_display_name().to_string())
                        .unwrap_or_else(|| t.user_id.clone())
                }
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

#[derive(Debug, Clone)]
pub enum CoreAction {
    Bootstrap(Box<InitialDataResponse>),
    ApplyContacts(Vec<NexusUser>),
    SetActiveChannel {
        channel_id: String,
        now_ms: i64,
    },
    ReceiveMessage(NexusMessage),
    PrependOlderMessages {
        channel_id: String,
        messages: Vec<NexusMessage>,
        has_more: bool,
    },
    SetLoadingOlder {
        channel_id: String,
        loading: bool,
    },
    ApplyMessageEdited {
        channel_id: String,
        message_id: String,
        edited_text: String,
        edited_at: i64,
    },
    ApplyReactionUpdated {
        channel_id: String,
        message_id: String,
        reactions: HashMap<String, Vec<String>>,
    },
    ApplyReactionDelta {
        channel_id: Option<String>,
        message_id: String,
        emoji: String,
        user_id: String,
        added: bool,
    },
    ApplyPinMessage {
        channel_id: String,
        message_id: String,
        pinned: bool,
        pin: Option<PinnedMessageRecord>,
    },
    ApplyPollUpdated {
        channel_id: Option<String>,
        message_id: String,
        poll: NexusPoll,
    },
    ApplyGameUpdated {
        channel_id: Option<String>,
        message_id: String,
        game: TicTacToeGame,
    },
    QueueOutgoingMessage {
        client_temp_id: String,
        channel_id: String,
        text: String,
        payload_json: String,
        timestamp_ms: i64,
        is_e2ee: bool,
        reply_to: Option<ReplyToInfo>,
    },
    OutgoingMessageAcked {
        client_temp_id: String,
        server_message: NexusMessage,
    },
    OutgoingMessageFailed {
        client_temp_id: String,
        channel_id: String,
        error: String,
        now_ms: i64,
    },
    DeleteMessage {
        channel_id: String,
        message_id: String,
    },
    BulkDeleteMessages {
        channel_id: String,
        message_ids: Vec<String>,
    },
    ClearChannel {
        channel_id: String,
    },
    MarkViewOnceConsumed {
        channel_id: String,
        message_id: String,
        consumed_by: Option<Vec<String>>,
    },
    SetOnlineUsers(Vec<String>),
    ApplyUserPresence {
        user_id: String,
        online: bool,
        last_seen: Option<i64>,
    },
    ApplyUserCustomMeta {
        user_id: String,
        meta: UserCustomMeta,
    },
    ApplyTypingEvent {
        channel_id: String,
        user_id: String,
        display_name: String,
        now_ms: i64,
    },
    PruneExpiredTyping {
        now_ms: i64,
    },
    ApplyChannelCreated(NexusChannel),
    ApplyChannelDeleted {
        channel_id: String,
    },
    UpdateReadReceipt {
        channel_id: String,
        user_id: String,
        timestamp_ms: i64,
    },
    ApplyBackgroundSync(BackgroundSyncPayload),
    UpdateTransportStatus {
        origin: String,
        route_16k_capped: bool,
        label: String,
    },
    SetRealtimeConnection {
        connected: bool,
        transport: String,
    },
    ApplyVoiceStateUpdate(HashMap<String, Vec<VoicePeerState>>),
    ApplyVoicePeerJoined {
        channel_id: String,
        peer: VoicePeerState,
    },
    ApplyVoicePeerLeft {
        channel_id: String,
        user_id: String,
        socket_id: Option<String>,
    },
    ApplyVoicePeerMute {
        user_id: String,
        is_muted: bool,
    },
    ApplyVoicePeerVideo {
        user_id: String,
        has_video: bool,
        has_camera: bool,
        has_screen: bool,
    },
    ApplyVoicePeerSpeaking {
        user_id: String,
        is_speaking: bool,
    },
    SetActiveVoiceChannel(Option<String>),
    SetIncomingCall(Option<DmCallBanner>),
    SetOutgoingCall(Option<DmCallBanner>),
    UpsertUser(NexusUser),
    /// Merges partial user telemetry (e.g. from `/api/admin/users`) without clearing omitted
    /// status/banner/E2EE fields already present on the cached record.
    MergePartialUser(NexusUser),
    SetUserBanned {
        user_id: String,
        is_banned: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    PersistMessage(Box<NexusMessage>),
    DeleteMessageFromStore {
        message_id: String,
    },
    ClearChannelInStore {
        channel_id: String,
    },
    MarkViewOnceConsumedInStore {
        message_id: String,
        consumed_by: Option<Vec<String>>,
    },
    EvictE2eePlaintext {
        message_id: String,
    },
    EnqueueOutbox(OutboxItem),
    MarkOutboxFailedInStore {
        client_temp_id: String,
        error: String,
        now_ms: i64,
    },
    RemoveOutbox {
        client_temp_id: String,
    },
    SendReadReceipt {
        channel_id: String,
        timestamp_ms: i64,
    },
    PersistReadReceipt {
        channel_id: String,
        user_id: String,
        timestamp_ms: i64,
    },
}

/// Pure, deterministic headless state reducer shared across Desktop (GPUI) and Mobile (UniFFI).
pub fn reduce(state: &mut AppState, action: CoreAction) -> Vec<CoreEffect> {
    let mut effects = Vec::new();
    match action {
        CoreAction::Bootstrap(init) => {
            if let Some(srv) = init.server_name
                && !srv.trim().is_empty()
            {
                state.server_name = srv;
            }
            if let Some(u) = init.user {
                state.current_user_id = Some(u.id.clone());
                state.current_user = Some(u.clone());
                state.users.insert(u.id.clone(), u);
            }
            for u in init.users {
                state.users.insert(u.id.clone(), u);
            }
            state.online_user_ids.clear();
            for u in init.online_users {
                state.online_user_ids.insert(u.id.clone());
                state.users.entry(u.id.clone()).or_insert(u);
            }
            for (uid, meta) in init.user_meta {
                apply_user_meta_to_map(&mut state.users, &uid, &meta);
            }
            if let Some(ref me_id) = state.current_user_id
                && let Some(merged_me) = state.users.get(me_id).cloned()
            {
                state.current_user = Some(merged_me);
            }

            state.channels = init
                .channels
                .into_iter()
                .map(|mut ch| {
                    ch.id = canonicalize_channel_id(&ch.id);
                    ch
                })
                .collect();

            if let Some(ref me_id) = state.current_user_id {
                let saved_id = make_saved_channel_id(me_id);
                if !state.channels.iter().any(|c| c.id == saved_id) {
                    state.channels.push(NexusChannel {
                        id: saved_id,
                        name: "Избранное".into(),
                        kind: "saved".into(),
                        icon: Some("🔖".into()),
                        ..Default::default()
                    });
                }
            }

            for (ch_id, ts) in init.last_message_at_by_channel {
                let canon = canonicalize_channel_id(&ch_id);
                bump_channel_activity(state, &canon, ts);
                ensure_dm_channel_exists(state, &canon);
            }

            for (ch_id, receipts) in init.read_receipts {
                let canon = canonicalize_channel_id(&ch_id);
                let entry = state.read_receipts.entry(canon).or_default();
                for (uid, ts) in receipts {
                    entry
                        .entry(uid)
                        .and_modify(|cur| *cur = (*cur).max(ts))
                        .or_insert(ts);
                }
            }

            state.pinned_messages.clear();
            for (ch_id, pins) in init.pinned_messages {
                let canon = canonicalize_channel_id(&ch_id);
                if !pins.is_empty() {
                    state.pinned_messages.insert(canon, pins);
                }
            }

            state.voice_states.clear();
            for (ch_id, peers) in init.voice_states {
                let canon = canonicalize_channel_id(&ch_id);
                let mapped: Vec<VoicePeerState> = peers
                    .into_iter()
                    .map(|u| VoicePeerState {
                        user_id: u.id,
                        socket_id: u.socket_id,
                        display_name: u.display_name,
                        avatar: u.avatar,
                        is_muted: u.is_muted.unwrap_or(false),
                        has_video: u.has_video.unwrap_or(false),
                        has_camera: u.has_camera.unwrap_or(false),
                        has_screen: u.has_screen.unwrap_or(false),
                        sfu: true,
                        is_speaking: false,
                    })
                    .collect();
                if !mapped.is_empty() {
                    state.voice_states.insert(canon, mapped);
                }
            }

            for msg in init.messages {
                let canon = canonicalize_channel_id(&msg.channel_id);
                ensure_dm_channel_exists(state, &canon);
                merge_message_into_state(state, msg, &mut effects, false);
            }

            if let Some(ts) = init.server_time {
                state.last_sync_ms = state.last_sync_ms.max(ts);
            }
            if state.active_channel_id.is_none()
                && let Some(first) = state.channels.first()
            {
                state.active_channel_id = Some(first.id.clone());
            }
        }

        CoreAction::ApplyContacts(contacts) => {
            let me_id = state.current_user_id.clone();
            for peer in contacts {
                if peer.id.is_empty() {
                    continue;
                }
                let peer_id = peer.id.clone();
                let peer_name = peer.effective_display_name().to_string();
                let peer_avatar = peer.avatar.clone();
                let last_msg = peer.last_message_at;

                state
                    .users
                    .entry(peer_id.clone())
                    .and_modify(|existing| {
                        if !peer.display_name.is_empty() {
                            existing.display_name = peer.display_name.clone();
                        }
                        if !peer.username.is_empty() {
                            existing.username = peer.username.clone();
                        }
                        if !peer.avatar.is_empty() {
                            existing.avatar = peer.avatar.clone();
                        }
                        if peer.e2ee_public_key.is_some() {
                            existing.e2ee_public_key = peer.e2ee_public_key.clone();
                        }
                        if !peer.e2ee_public_keys.is_empty() {
                            existing.e2ee_public_keys = peer.e2ee_public_keys.clone();
                        }
                        if peer.last_message_at.is_some() {
                            existing.last_message_at = peer.last_message_at;
                        }
                    })
                    .or_insert(peer);

                if let Some(ref me) = me_id
                    && peer_id != *me
                {
                    let dm_id = make_dm_channel_id(me, &peer_id);
                    if let Some(existing_ch) = state.channels.iter_mut().find(|c| c.id == dm_id) {
                        existing_ch.name = peer_name;
                        if !peer_avatar.is_empty() {
                            existing_ch.icon = Some(peer_avatar);
                        }
                    } else {
                        state.channels.push(NexusChannel {
                            id: dm_id.clone(),
                            name: peer_name,
                            kind: "dm".into(),
                            icon: Some(if peer_avatar.is_empty() {
                                "💬".into()
                            } else {
                                peer_avatar
                            }),
                            member_ids: vec![me.clone(), peer_id],
                            ..Default::default()
                        });
                    }
                    if let Some(ts) = last_msg
                        && ts > 0
                    {
                        bump_channel_activity(state, &dm_id, ts);
                    }
                }
            }
        }

        CoreAction::SetActiveChannel { channel_id, now_ms } => {
            let canon = canonicalize_channel_id(&channel_id);
            state.active_channel_id = Some(canon.clone());
            state.unread_counts.insert(canon.clone(), 0);
            state.unread_mentions.remove(&canon);

            let latest_ts = state
                .messages_by_channel
                .get(&canon)
                .and_then(|list| list.last())
                .map(|m| m.timestamp)
                .unwrap_or(now_ms);
            if let Some(ref me) = state.current_user_id {
                state
                    .read_receipts
                    .entry(canon.clone())
                    .or_default()
                    .entry(me.clone())
                    .and_modify(|cur| *cur = (*cur).max(latest_ts))
                    .or_insert(latest_ts);
                effects.push(CoreEffect::PersistReadReceipt {
                    channel_id: canon.clone(),
                    user_id: me.clone(),
                    timestamp_ms: latest_ts,
                });
            }
            effects.push(CoreEffect::SendReadReceipt {
                channel_id: canon,
                timestamp_ms: latest_ts,
            });
        }

        CoreAction::ReceiveMessage(incoming) => {
            let canon = canonicalize_channel_id(&incoming.channel_id);
            ensure_dm_channel_exists(state, &canon);
            // Clear typing indicator for the message author
            if let Some(map) = state.typing_by_channel.get_mut(&canon) {
                map.remove(&incoming.user_id);
            }
            merge_message_into_state(state, incoming, &mut effects, true);
        }

        CoreAction::PrependOlderMessages {
            channel_id,
            messages,
            has_more,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            state.loading_older_by_channel.remove(&canon);
            state.has_more_by_channel.insert(canon.clone(), has_more);
            for msg in messages {
                merge_message_into_state(state, msg, &mut effects, false);
            }
        }

        CoreAction::SetLoadingOlder {
            channel_id,
            loading,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if loading {
                state.loading_older_by_channel.insert(canon);
            } else {
                state.loading_older_by_channel.remove(&canon);
            }
        }

        CoreAction::ApplyMessageEdited {
            channel_id,
            message_id,
            edited_text,
            edited_at,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
            {
                msg.edited_text = Some(edited_text);
                msg.edited_at = Some(edited_at);
                effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
            }
        }

        CoreAction::ApplyReactionUpdated {
            channel_id,
            message_id,
            reactions,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
            {
                msg.reactions = Some(reactions);
                effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
            }
        }

        CoreAction::ApplyReactionDelta {
            channel_id,
            message_id,
            emoji,
            user_id,
            added,
        } => {
            let mut apply_to_msg = |msg: &mut NexusMessage| {
                let map = msg.reactions.get_or_insert_with(HashMap::new);
                let users = map.entry(emoji.clone()).or_default();
                if added {
                    if !users.iter().any(|u| u == &user_id) {
                        users.push(user_id.clone());
                    }
                } else {
                    users.retain(|u| u != &user_id);
                    if users.is_empty() {
                        map.remove(&emoji);
                    }
                }
                effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
            };

            if let Some(ch) = channel_id.filter(|c| !c.trim().is_empty()) {
                let canon = canonicalize_channel_id(&ch);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
                {
                    apply_to_msg(msg);
                }
            } else {
                for list in state.messages_by_channel.values_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| m.id == message_id) {
                        apply_to_msg(msg);
                        break;
                    }
                }
            }
        }

        CoreAction::ApplyPinMessage {
            channel_id,
            message_id,
            pinned,
            pin,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            let entry = state.pinned_messages.entry(canon.clone()).or_default();
            entry.retain(|p| p.id != message_id);
            if pinned && let Some(mut rec) = pin {
                rec.channel_id = canon.clone();
                entry.insert(0, rec);
            }
            if entry.is_empty() {
                state.pinned_messages.remove(&canon);
            }
        }

        CoreAction::ApplyPollUpdated {
            channel_id,
            message_id,
            poll,
        } => {
            if let Some(ch) = channel_id.filter(|c| !c.trim().is_empty()) {
                let canon = canonicalize_channel_id(&ch);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
                {
                    msg.poll = Some(poll);
                    effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
                }
            } else {
                for list in state.messages_by_channel.values_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| m.id == message_id) {
                        msg.poll = Some(poll);
                        effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
                        break;
                    }
                }
            }
        }

        CoreAction::ApplyGameUpdated {
            channel_id,
            message_id,
            game,
        } => {
            if let Some(ch) = channel_id.filter(|c| !c.trim().is_empty()) {
                let canon = canonicalize_channel_id(&ch);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
                {
                    msg.game = Some(game);
                    effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
                }
            } else {
                for list in state.messages_by_channel.values_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| m.id == message_id) {
                        msg.game = Some(game);
                        effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
                        break;
                    }
                }
            }
        }

        CoreAction::QueueOutgoingMessage {
            client_temp_id,
            channel_id,
            text,
            payload_json,
            timestamp_ms,
            is_e2ee,
            reply_to,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            let me_id = state
                .current_user_id
                .clone()
                .unwrap_or_else(|| "local_user".to_string());
            let (display_name, avatar, role) = state
                .users
                .get(&me_id)
                .map(|u| {
                    (
                        u.effective_display_name().to_string(),
                        u.avatar.clone(),
                        u.role.clone(),
                    )
                })
                .unwrap_or_else(|| ("Вы".to_string(), "🚀".to_string(), "user".to_string()));

            let optimistic = NexusMessage {
                id: client_temp_id.clone(),
                channel_id: canon.clone(),
                user_id: me_id,
                display_name,
                avatar,
                role,
                text: if is_e2ee {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    text.clone()
                },
                decrypted_text: if is_e2ee { Some(text.clone()) } else { None },
                timestamp: timestamp_ms,
                client_temp_id: Some(client_temp_id.clone()),
                reply_to,
                delivery_state: Some(DeliveryState::Sending),
                ..Default::default()
            };

            let list = state.messages_by_channel.entry(canon.clone()).or_default();
            list.push(optimistic.clone());
            bump_channel_activity(state, &canon, timestamp_ms);

            // E2EE plaintext is NEVER written to outbox text on disk — store masked placeholder!
            let outbox_item = OutboxItem {
                client_temp_id: client_temp_id.clone(),
                channel_id: canon,
                text: if is_e2ee {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    text
                },
                payload_json,
                state: OutboxState::Sending,
                retry_count: 0,
                last_error: None,
                created_at: timestamp_ms,
                updated_at: timestamp_ms,
            };
            state.outbox.push(outbox_item.clone());
            effects.push(CoreEffect::EnqueueOutbox(outbox_item));
            effects.push(CoreEffect::PersistMessage(Box::new(optimistic)));
        }

        CoreAction::OutgoingMessageAcked {
            client_temp_id,
            mut server_message,
        } => {
            if server_message.client_temp_id.is_none() {
                server_message.client_temp_id = Some(client_temp_id.clone());
            }
            server_message.delivery_state = None;
            server_message.delivery_error = None;
            state.outbox.retain(|o| o.client_temp_id != client_temp_id);
            effects.push(CoreEffect::RemoveOutbox { client_temp_id });
            merge_message_into_state(state, server_message, &mut effects, false);
        }

        CoreAction::OutgoingMessageFailed {
            client_temp_id,
            channel_id,
            error,
            now_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| {
                    m.id == client_temp_id
                        || (m.client_temp_id.as_deref() == Some(&client_temp_id)
                            && m.delivery_state.is_some())
                })
            {
                msg.delivery_state = Some(DeliveryState::Failed);
                msg.delivery_error = Some(error.clone());
            }
            if let Some(item) = state
                .outbox
                .iter_mut()
                .find(|o| o.client_temp_id == client_temp_id)
            {
                item.state = OutboxState::Failed;
                item.retry_count = item.retry_count.saturating_add(1);
                item.last_error = Some(error.clone());
                item.updated_at = now_ms;
            }
            // Always update via UPDATE-only `MarkOutboxFailedInStore` (never INSERT `EnqueueOutbox`),
            // so a concurrent `RemoveOutbox` reconciliation can never be resurrected in SQLite.
            effects.push(CoreEffect::MarkOutboxFailedInStore {
                client_temp_id,
                error,
                now_ms,
            });
        }

        CoreAction::DeleteMessage {
            channel_id,
            message_id,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon) {
                list.retain(|m| m.id != message_id);
            }
            effects.push(CoreEffect::DeleteMessageFromStore {
                message_id: message_id.clone(),
            });
            effects.push(CoreEffect::EvictE2eePlaintext { message_id });
        }

        CoreAction::BulkDeleteMessages {
            channel_id,
            message_ids,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            let id_set: HashSet<&str> = message_ids.iter().map(String::as_str).collect();
            if let Some(list) = state.messages_by_channel.get_mut(&canon) {
                list.retain(|m| !id_set.contains(m.id.as_str()));
            }
            for message_id in message_ids {
                effects.push(CoreEffect::DeleteMessageFromStore {
                    message_id: message_id.clone(),
                });
                effects.push(CoreEffect::EvictE2eePlaintext { message_id });
            }
        }

        CoreAction::ClearChannel { channel_id } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(removed) = state.messages_by_channel.remove(&canon) {
                for m in removed {
                    if m.is_e2ee() {
                        effects.push(CoreEffect::EvictE2eePlaintext { message_id: m.id });
                    }
                }
            }
            effects.push(CoreEffect::ClearChannelInStore { channel_id: canon });
        }

        CoreAction::MarkViewOnceConsumed {
            channel_id,
            message_id,
            consumed_by,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
            {
                *msg = msg.scrub_consumed_view_once(consumed_by.clone());
            }
            effects.push(CoreEffect::MarkViewOnceConsumedInStore {
                message_id: message_id.clone(),
                consumed_by,
            });
            effects.push(CoreEffect::EvictE2eePlaintext { message_id });
        }

        CoreAction::SetOnlineUsers(ids) => {
            state.online_user_ids = ids.into_iter().collect();
        }

        CoreAction::ApplyUserPresence {
            user_id,
            online,
            last_seen,
        } => {
            if online {
                state.online_user_ids.insert(user_id.clone());
            } else {
                state.online_user_ids.remove(&user_id);
            }
            if let Some(ts) = last_seen
                && let Some(u) = state.users.get_mut(&user_id)
            {
                u.last_seen = Some(ts);
            }
        }

        CoreAction::ApplyUserCustomMeta { user_id, meta } => {
            apply_user_meta_to_map(&mut state.users, &user_id, &meta);
            if state.current_user_id.as_deref() == Some(user_id.as_str())
                && let Some(updated_me) = state.users.get(&user_id).cloned()
            {
                state.current_user = Some(updated_me);
            }
        }
        CoreAction::UpsertUser(user) => {
            let is_me = state.current_user_id.as_deref() == Some(user.id.as_str());
            if is_me {
                state.current_user = Some(user.clone());
            }
            if user.is_banned {
                state.online_user_ids.remove(&user.id);
            }
            state.users.insert(user.id.clone(), user);
        }
        CoreAction::MergePartialUser(incoming) => {
            let merged = if let Some(existing) = state.users.get(&incoming.id).or_else(|| {
                (state.current_user_id.as_deref() == Some(incoming.id.as_str()))
                    .then_some(state.current_user.as_ref())
                    .flatten()
            }) {
                merge_partial_user(existing, incoming)
            } else {
                incoming
            };
            if state.current_user_id.as_deref() == Some(merged.id.as_str()) {
                state.current_user = Some(merged.clone());
            }
            if merged.is_banned {
                state.online_user_ids.remove(&merged.id);
            }
            state.users.insert(merged.id.clone(), merged);
        }
        CoreAction::SetUserBanned { user_id, is_banned } => {
            if let Some(u) = state.users.get_mut(&user_id) {
                u.is_banned = is_banned;
            }
            if let Some(me) = state.current_user.as_mut().filter(|u| u.id == user_id) {
                me.is_banned = is_banned;
            }
            if is_banned {
                state.online_user_ids.remove(&user_id);
            }
        }

        CoreAction::ApplyTypingEvent {
            channel_id,
            user_id,
            display_name,
            now_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if state.current_user_id.as_deref() == Some(user_id.as_str()) {
                return effects;
            }
            state.typing_by_channel.entry(canon).or_default().insert(
                user_id.clone(),
                TypingIndicator {
                    user_id,
                    display_name,
                    expires_at_ms: now_ms + TYPING_TTL_MS,
                },
            );
        }

        CoreAction::PruneExpiredTyping { now_ms } => {
            for map in state.typing_by_channel.values_mut() {
                map.retain(|_, ind| ind.expires_at_ms > now_ms);
            }
            state.typing_by_channel.retain(|_, m| !m.is_empty());
        }

        CoreAction::ApplyChannelCreated(mut ch) => {
            ch.id = canonicalize_channel_id(&ch.id);
            if let Some(existing) = state.channels.iter_mut().find(|c| c.id == ch.id) {
                *existing = ch;
            } else {
                state.channels.push(ch);
            }
        }

        CoreAction::ApplyChannelDeleted { channel_id } => {
            let canon = canonicalize_channel_id(&channel_id);
            state.channels.retain(|c| c.id != canon);
            state.messages_by_channel.remove(&canon);
            if state.active_channel_id.as_deref() == Some(canon.as_str()) {
                state.active_channel_id = state.channels.first().map(|c| c.id.clone());
            }
            effects.push(CoreEffect::ClearChannelInStore { channel_id: canon });
        }

        CoreAction::UpdateReadReceipt {
            channel_id,
            user_id,
            timestamp_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            state
                .read_receipts
                .entry(canon.clone())
                .or_default()
                .entry(user_id.clone())
                .and_modify(|cur| *cur = (*cur).max(timestamp_ms))
                .or_insert(timestamp_ms);
            effects.push(CoreEffect::PersistReadReceipt {
                channel_id: canon,
                user_id,
                timestamp_ms,
            });
        }

        CoreAction::ApplyBackgroundSync(sync) => {
            state.last_sync_ms = state.last_sync_ms.max(sync.server_time);
            if let Some(channels) = sync.channels {
                // Preserve synthesized DMs and Saved while updating server/group channels
                let existing_dms_and_saved: Vec<NexusChannel> = state
                    .channels
                    .iter()
                    .filter(|c| c.is_dm() || c.is_saved())
                    .cloned()
                    .collect();
                let mut merged: Vec<NexusChannel> = channels
                    .into_iter()
                    .map(|mut c| {
                        c.id = canonicalize_channel_id(&c.id);
                        c
                    })
                    .collect();
                for dm in existing_dms_and_saved {
                    if !merged.iter().any(|c| c.id == dm.id) {
                        merged.push(dm);
                    }
                }
                state.channels = merged;
            }
            if let Some(online_users) = sync.online_users {
                state.online_user_ids = online_users.iter().map(|u| u.id.clone()).collect();
                for u in online_users {
                    state.users.entry(u.id.clone()).or_insert(u);
                }
            }
            for cleared_ch in sync.cleared_channel_ids {
                let canon = canonicalize_channel_id(&cleared_ch);
                state.messages_by_channel.remove(&canon);
                effects.push(CoreEffect::ClearChannelInStore { channel_id: canon });
            }
            for del_id in sync.deleted_message_ids {
                for list in state.messages_by_channel.values_mut() {
                    list.retain(|m| m.id != del_id);
                }
                effects.push(CoreEffect::DeleteMessageFromStore {
                    message_id: del_id.clone(),
                });
                effects.push(CoreEffect::EvictE2eePlaintext { message_id: del_id });
            }
            for msg in sync.messages {
                let canon = canonicalize_channel_id(&msg.channel_id);
                ensure_dm_channel_exists(state, &canon);
                merge_message_into_state(state, msg, &mut effects, true);
            }
            for (ch_id, receipts) in sync.read_receipts {
                let canon = canonicalize_channel_id(&ch_id);
                let entry = state.read_receipts.entry(canon.clone()).or_default();
                for (uid, ts) in receipts {
                    entry
                        .entry(uid.clone())
                        .and_modify(|cur| *cur = (*cur).max(ts))
                        .or_insert(ts);
                    effects.push(CoreEffect::PersistReadReceipt {
                        channel_id: canon.clone(),
                        user_id: uid,
                        timestamp_ms: ts,
                    });
                }
            }
        }

        CoreAction::UpdateTransportStatus {
            origin,
            route_16k_capped,
            label,
        } => {
            state.active_origin = origin;
            state.route_16k_capped = route_16k_capped;
            state.transport_label = label;
        }

        CoreAction::SetRealtimeConnection {
            connected,
            transport,
        } => {
            state.realtime_connected = connected;
            state.realtime_transport = transport;
        }

        CoreAction::ApplyVoiceStateUpdate(map) => {
            state.voice_states.clear();
            for (ch_id, peers) in map {
                let canon = canonicalize_channel_id(&ch_id);
                if !peers.is_empty() {
                    state.voice_states.insert(canon, peers);
                }
            }
        }

        CoreAction::ApplyVoicePeerJoined { channel_id, peer } => {
            let canon = canonicalize_channel_id(&channel_id);
            let list = state.voice_states.entry(canon).or_default();
            if let Some(existing) = list.iter_mut().find(|p| p.user_id == peer.user_id) {
                *existing = peer;
            } else {
                list.push(peer);
            }
        }

        CoreAction::ApplyVoicePeerLeft {
            channel_id,
            user_id,
            socket_id,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.voice_states.get_mut(&canon) {
                list.retain(|p| {
                    let same_uid = !user_id.is_empty() && p.user_id == user_id;
                    let same_sock = socket_id
                        .as_deref()
                        .is_some_and(|s| p.socket_id.as_deref() == Some(s));
                    !(same_uid || same_sock)
                });
                if list.is_empty() {
                    state.voice_states.remove(&canon);
                }
            }
        }

        CoreAction::ApplyVoicePeerMute { user_id, is_muted } => {
            for peers in state.voice_states.values_mut() {
                for p in peers.iter_mut().filter(|p| p.user_id == user_id) {
                    p.is_muted = is_muted;
                }
            }
        }

        CoreAction::ApplyVoicePeerVideo {
            user_id,
            has_video,
            has_camera,
            has_screen,
        } => {
            for peers in state.voice_states.values_mut() {
                for p in peers.iter_mut().filter(|p| p.user_id == user_id) {
                    p.has_video = has_video;
                    p.has_camera = has_camera;
                    p.has_screen = has_screen;
                }
            }
        }

        CoreAction::ApplyVoicePeerSpeaking {
            user_id,
            is_speaking,
        } => {
            for peers in state.voice_states.values_mut() {
                for p in peers.iter_mut().filter(|p| p.user_id == user_id) {
                    p.is_speaking = is_speaking;
                }
            }
        }

        CoreAction::SetActiveVoiceChannel(ch) => {
            state.active_voice_channel_id = ch.map(|c| canonicalize_channel_id(&c));
        }

        CoreAction::SetIncomingCall(call) => {
            state.incoming_call = call;
        }

        CoreAction::SetOutgoingCall(call) => {
            state.outgoing_call = call;
        }
    }
    effects
}

fn ensure_dm_channel_exists(state: &mut AppState, canon_channel_id: &str) {
    if !canon_channel_id.starts_with("dm:") {
        return;
    }
    if state.channels.iter().any(|c| c.id == canon_channel_id) {
        return;
    }
    let Some(peer_id) = state.dm_peer_id_for_channel(canon_channel_id) else {
        return;
    };
    let (name, icon) = state
        .users
        .get(&peer_id)
        .map(|u| {
            (
                u.effective_display_name().to_string(),
                if u.avatar.is_empty() {
                    "💬".to_string()
                } else {
                    u.avatar.clone()
                },
            )
        })
        .unwrap_or_else(|| (peer_id.clone(), "💬".to_string()));
    let me = state.current_user_id.clone().unwrap_or_default();
    state.channels.push(NexusChannel {
        id: canon_channel_id.to_string(),
        name,
        kind: "dm".to_string(),
        icon: Some(icon),
        member_ids: vec![me, peer_id],
        ..Default::default()
    });
}

fn apply_user_meta_to_map(
    users: &mut HashMap<String, NexusUser>,
    uid: &str,
    meta: &UserCustomMeta,
) {
    users
        .entry(uid.to_string())
        .and_modify(|u| {
            if !meta.banner_preset_id.is_empty() {
                u.banner_preset_id = Some(meta.banner_preset_id.clone());
            }
            if !meta.banner_url.trim().is_empty() {
                u.banner_url = Some(meta.banner_url.trim().to_string());
            }
            if !meta.status_emoji.is_empty() {
                u.status_emoji = Some(meta.status_emoji.clone());
            }
            if !meta.status_text.is_empty() {
                u.status_text = Some(meta.status_text.clone());
            }
            if !meta.custom_avatar_url.is_empty() {
                u.custom_avatar_url = Some(meta.custom_avatar_url.clone());
            }
            if meta.custom_title.is_some() {
                u.custom_title = meta.custom_title.clone();
            }
            if meta.custom_title_color.is_some() {
                u.custom_title_color = meta.custom_title_color.clone();
            }
            if meta.hide_role_badge.is_some() {
                u.hide_role_badge = meta.hide_role_badge;
            }
            if meta.last_seen.is_some() {
                u.last_seen = meta.last_seen;
            }
            if meta.e2ee_public_key.is_some() {
                u.e2ee_public_key = meta.e2ee_public_key.clone();
            }
            if !meta.e2ee_public_keys.is_empty() {
                u.e2ee_public_keys = meta.e2ee_public_keys.clone();
            }
            if meta.activity.is_some() {
                u.activity = meta.activity.clone();
            }
        })
        .or_insert_with(|| NexusUser {
            id: uid.to_string(),
            display_name: uid.to_string(),
            banner_preset_id: (!meta.banner_preset_id.is_empty())
                .then(|| meta.banner_preset_id.clone()),
            banner_url: (!meta.banner_url.trim().is_empty())
                .then(|| meta.banner_url.trim().to_string()),
            status_emoji: (!meta.status_emoji.is_empty()).then(|| meta.status_emoji.clone()),
            status_text: (!meta.status_text.is_empty()).then(|| meta.status_text.clone()),
            custom_avatar_url: (!meta.custom_avatar_url.is_empty())
                .then(|| meta.custom_avatar_url.clone()),
            custom_title: meta.custom_title.clone(),
            custom_title_color: meta.custom_title_color.clone(),
            hide_role_badge: meta.hide_role_badge,
            last_seen: meta.last_seen,
            e2ee_public_key: meta.e2ee_public_key.clone(),
            e2ee_public_keys: meta.e2ee_public_keys.clone(),
            activity: meta.activity.clone(),
            ..Default::default()
        });
}

fn merge_partial_user(existing: &NexusUser, mut incoming: NexusUser) -> NexusUser {
    if incoming.banner_preset_id.is_none() {
        incoming.banner_preset_id = existing.banner_preset_id.clone();
    }
    if incoming.banner_url.is_none() {
        incoming.banner_url = existing.banner_url.clone();
    }
    if incoming.status_emoji.is_none() {
        incoming.status_emoji = existing.status_emoji.clone();
    }
    if incoming.status_text.is_none() {
        incoming.status_text = existing.status_text.clone();
    }
    if incoming.custom_avatar_url.is_none() {
        incoming.custom_avatar_url = existing.custom_avatar_url.clone();
    }
    if incoming.custom_title.is_none() {
        incoming.custom_title = existing.custom_title.clone();
    }
    if incoming.custom_title_color.is_none() {
        incoming.custom_title_color = existing.custom_title_color.clone();
    }
    if incoming.hide_role_badge.is_none() {
        incoming.hide_role_badge = existing.hide_role_badge;
    }
    if incoming.last_seen.is_none() {
        incoming.last_seen = existing.last_seen;
    }
    if incoming.created_at.is_none() {
        incoming.created_at = existing.created_at;
    }
    if incoming.activity.is_none() {
        incoming.activity = existing.activity.clone();
    }
    if incoming.e2ee_public_key.is_none() {
        incoming.e2ee_public_key = existing.e2ee_public_key.clone();
    }
    if incoming.e2ee_public_keys.is_empty() && !existing.e2ee_public_keys.is_empty() {
        incoming.e2ee_public_keys = existing.e2ee_public_keys.clone();
    }
    if incoming.last_message_at.is_none() {
        incoming.last_message_at = existing.last_message_at;
    }
    incoming
}

fn merge_message_into_state(
    state: &mut AppState,
    mut incoming: NexusMessage,
    effects: &mut Vec<CoreEffect>,
    count_unread: bool,
) {
    incoming.channel_id = canonicalize_channel_id(&incoming.channel_id);
    let canon = incoming.channel_id.clone();

    let list = state.messages_by_channel.entry(canon.clone()).or_default();

    // Check existing row by real `id` OR optimistic `client_temp_id`
    let existing_idx = list.iter().position(|m| {
        m.id == incoming.id
            || incoming
                .client_temp_id
                .as_deref()
                .is_some_and(|tid| m.id == tid || m.client_temp_id.as_deref() == Some(tid))
    });

    let is_brand_new = existing_idx.is_none();
    if let Some(idx) = existing_idx {
        // Monotonic view_once_consumed preservation!
        let prev = &list[idx];
        if prev.view_once_consumed.unwrap_or(false) {
            incoming = incoming.scrub_consumed_view_once(prev.view_once_consumed_by.clone());
        } else if incoming.decrypted_text.is_none()
            && prev.decrypted_text.is_some()
            && prev.e2ee == incoming.e2ee
        {
            // Keep RAM-decrypted text when server ack echoes identical ciphertext
            incoming.decrypted_text = prev.decrypted_text.clone();
            incoming.e2ee_att_meta = prev.e2ee_att_meta.clone();
        }
        list[idx] = incoming.clone();
    } else {
        list.push(incoming.clone());
    }

    list.sort_by_key(|m| m.timestamp);
    // Bound RAM growth on inactive channels while keeping active channel pagination intact.
    let is_active = state.active_channel_id.as_deref() == Some(canon.as_str());
    if !is_active && list.len() > 250 {
        let drop_n = list.len() - 200;
        list.drain(0..drop_n);
    }
    bump_channel_activity(state, &canon, incoming.timestamp);

    if let Some(ref tid) = incoming.client_temp_id {
        state.outbox.retain(|o| o.client_temp_id != *tid);
        if !incoming.id.starts_with("tmp_") {
            effects.push(CoreEffect::RemoveOutbox {
                client_temp_id: tid.clone(),
            });
        }
    }

    // Update unread & mention counters if message is new, from another user, and not in active channel
    let is_from_me = state.current_user_id.as_deref() == Some(incoming.user_id.as_str());
    if count_unread && is_brand_new && !is_from_me && !is_active {
        *state.unread_counts.entry(canon.clone()).or_insert(0) += 1;
        if let Some(ref me_id) = state.current_user_id
            && incoming.mentions.as_ref().is_some_and(|ms| {
                ms.iter()
                    .any(|m| m == me_id || m == "all" || m == "everyone")
            })
        {
            state
                .unread_mentions
                .entry(canon.clone())
                .or_default()
                .push(incoming.id.clone());
        }
    }

    effects.push(CoreEffect::PersistMessage(Box::new(incoming)));
}

fn bump_channel_activity(state: &mut AppState, canon_channel_id: &str, timestamp_ms: i64) {
    state
        .last_activity_by_channel
        .entry(canon_channel_id.to_string())
        .and_modify(|cur| *cur = (*cur).max(timestamp_ms))
        .or_insert(timestamp_ms);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_optimistic_message_and_sorts_dms_by_latest_activity() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            channels: vec![
                NexusChannel {
                    id: "general".into(),
                    name: "Основной".into(),
                    kind: "text".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_alice_usr_me".into(),
                    name: "Alice".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_bob_usr_me".into(),
                    name: "Bob".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let eff1 = reduce(
            &mut state,
            CoreAction::QueueOutgoingMessage {
                client_temp_id: "tmp_1".into(),
                channel_id: "general".into(),
                text: "Hello GPUI".into(),
                payload_json: "{}".into(),
                timestamp_ms: 1000,
                is_e2ee: false,
                reply_to: None,
            },
        );
        assert!(
            eff1.iter()
                .any(|e| matches!(e, CoreEffect::EnqueueOutbox(_)))
        );
        assert_eq!(state.messages_by_channel["general"].len(), 1);
        assert_eq!(
            state.messages_by_channel["general"][0].delivery_state,
            Some(DeliveryState::Sending)
        );

        reduce(
            &mut state,
            CoreAction::OutgoingMessageAcked {
                client_temp_id: "tmp_1".into(),
                server_message: NexusMessage {
                    id: "srv_msg_1".into(),
                    channel_id: "general".into(),
                    user_id: "usr_me".into(),
                    text: "Hello GPUI".into(),
                    timestamp: 1005,
                    client_temp_id: Some("tmp_1".into()),
                    ..Default::default()
                },
            },
        );
        assert_eq!(state.messages_by_channel["general"].len(), 1);
        assert_eq!(state.messages_by_channel["general"][0].id, "srv_msg_1");
        assert!(
            state.messages_by_channel["general"][0]
                .delivery_state
                .is_none()
        );
        assert!(state.outbox.is_empty());

        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "m_a".into(),
                channel_id: "dm:usr_me_usr_alice".into(),
                user_id: "usr_alice".into(),
                text: "Old msg".into(),
                timestamp: 2000,
                ..Default::default()
            }),
        );
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "m_b".into(),
                channel_id: "dm:usr_me_usr_bob".into(),
                user_id: "usr_bob".into(),
                text: "Newest msg @usr_me".into(),
                mentions: Some(vec!["usr_me".into()]),
                timestamp: 5000,
                ..Default::default()
            }),
        );

        let dms = state.sorted_dm_channels();
        assert_eq!(dms[0].id, "dm:usr_bob_usr_me");
        assert_eq!(dms[1].id, "dm:usr_alice_usr_me");
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&1));
        assert_eq!(
            state.unread_mentions.get("dm:usr_bob_usr_me").map(Vec::len),
            Some(1)
        );

        let eff_open = reduce(
            &mut state,
            CoreAction::SetActiveChannel {
                channel_id: "dm:usr_bob_usr_me".into(),
                now_ms: 6000,
            },
        );
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&0));
        assert!(!state.unread_mentions.contains_key("dm:usr_bob_usr_me"));
        assert!(eff_open.iter().any(|e| matches!(
            e,
            CoreEffect::SendReadReceipt {
                timestamp_ms: 5000,
                ..
            }
        )));
    }

    #[test]
    fn monotonic_view_once_cannot_be_reverted_by_stale_event() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            ..Default::default()
        };

        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "vo_1".into(),
                channel_id: "general".into(),
                user_id: "usr_peer".into(),
                text: "Secret".into(),
                view_once: Some(true),
                timestamp: 1000,
                ..Default::default()
            }),
        );
        reduce(
            &mut state,
            CoreAction::MarkViewOnceConsumed {
                channel_id: "general".into(),
                message_id: "vo_1".into(),
                consumed_by: Some(vec!["usr_me".into()]),
            },
        );
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "vo_1".into(),
                channel_id: "general".into(),
                user_id: "usr_peer".into(),
                text: "Secret leaked again?".into(),
                view_once: Some(true),
                view_once_consumed: Some(false),
                timestamp: 1000,
                ..Default::default()
            }),
        );

        let m = &state.messages_by_channel["general"][0];
        assert_eq!(m.view_once_consumed, Some(true));
        assert_eq!(m.text, crate::models::VIEW_ONCE_CONSUMED_TEXT);
    }

    #[test]
    fn typing_ttl_and_contacts_dm_synthesis() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            ..Default::default()
        };
        reduce(
            &mut state,
            CoreAction::ApplyContacts(vec![NexusUser {
                id: "usr_kate".into(),
                display_name: "Катя".into(),
                avatar: "🌸".into(),
                last_message_at: Some(9000),
                ..Default::default()
            }]),
        );
        assert_eq!(state.sorted_dm_channels().len(), 1);
        assert_eq!(state.sorted_dm_channels()[0].id, "dm:usr_kate_usr_me");

        reduce(
            &mut state,
            CoreAction::ApplyTypingEvent {
                channel_id: "dm:usr_me_usr_kate".into(),
                user_id: "usr_kate".into(),
                display_name: "Катя".into(),
                now_ms: 10_000,
            },
        );
        assert_eq!(
            state.typing_names_for_channel("dm:usr_kate_usr_me", 12_000),
            vec!["Катя"]
        );
        reduce(
            &mut state,
            CoreAction::PruneExpiredTyping { now_ms: 16_000 },
        );
        assert!(
            state
                .typing_names_for_channel("dm:usr_kate_usr_me", 16_000)
                .is_empty()
        );
    }

    #[test]
    fn merge_partial_user_preserves_status_banner_and_e2ee_keys() {
        let full_me = NexusUser {
            id: "usr_me".into(),
            username: "arlekin".into(),
            display_name: "Arlekin".into(),
            role: "developer".into(),
            banner_preset_id: Some("aurora".into()),
            banner_url: Some("/uploads/banners/me.webp".into()),
            status_emoji: Some("💻".into()),
            status_text: Some("Работаю".into()),
            custom_title: Some("Основатель 🍷".into()),
            hide_role_badge: Some(true),
            e2ee_public_key: Some("pk_1".into()),
            e2ee_public_keys: vec!["pk_1".into(), "pk_2".into()],
            ..Default::default()
        };
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            current_user: Some(full_me.clone()),
            ..Default::default()
        };
        state.users.insert(full_me.id.clone(), full_me);

        // Simulated stripped record from `/api/admin/users` (omits banner/status/e2ee keys)
        reduce(
            &mut state,
            CoreAction::MergePartialUser(NexusUser {
                id: "usr_me".into(),
                username: "arlekin".into(),
                display_name: "Arlekin".into(),
                role: "developer".into(),
                custom_title: Some("Основатель 🍷".into()),
                hide_role_badge: Some(true),
                last_seen: Some(1_797_000_000_000),
                ..Default::default()
            }),
        );

        let cur = state.current_user.as_ref().expect("current_user");
        assert_eq!(cur.banner_preset_id.as_deref(), Some("aurora"));
        assert_eq!(cur.banner_url.as_deref(), Some("/uploads/banners/me.webp"));
        assert_eq!(cur.status_emoji.as_deref(), Some("💻"));
        assert_eq!(cur.status_text.as_deref(), Some("Работаю"));
        assert_eq!(cur.e2ee_public_key.as_deref(), Some("pk_1"));
        assert_eq!(cur.e2ee_public_keys, vec!["pk_1", "pk_2"]);
        assert_eq!(cur.last_seen, Some(1_797_000_000_000));
        assert_eq!(
            state.users["usr_me"].status_text.as_deref(),
            Some("Работаю")
        );
    }

    #[test]
    fn user_banner_url_serde_and_profile_request_skip_none() {
        use crate::models::UpdateProfileRequest;

        let u1: NexusUser =
            serde_json::from_str(r#"{"id":"u1","username":"a","bannerUrl":"/uploads/b1.png"}"#)
                .expect("bannerUrl");
        assert_eq!(u1.banner_url.as_deref(), Some("/uploads/b1.png"));

        let u2: NexusUser = serde_json::from_str(
            r#"{"id":"u2","username":"b","customBannerUrl":"/uploads/b2.webp"}"#,
        )
        .expect("customBannerUrl");
        assert_eq!(u2.banner_url.as_deref(), Some("/uploads/b2.webp"));

        let u3: NexusUser =
            serde_json::from_str(r#"{"id":"u3","username":"c","bannerUrl":null}"#).expect("null");
        assert_eq!(u3.banner_url, None);

        let u4: NexusUser = serde_json::from_str(r#"{"id":"u4","username":"d"}"#).expect("omitted");
        assert_eq!(u4.banner_url, None);

        let req = UpdateProfileRequest {
            display_name: Some("Arlekin".into()),
            ..Default::default()
        };
        let req_json = serde_json::to_value(&req).expect("serialize UpdateProfileRequest");
        assert!(req_json.get("bannerUrl").is_none());
    }
}
