use std::collections::{HashMap, HashSet};

use crate::models::{
    BackgroundSyncPayload, ChannelCategory, DEFAULT_SERVER_ID, DeliveryState, DmCallBanner,
    DmPrivacy, E2eeAttachmentMetaItem, E2eeEnvelope, FriendRequestItem, FriendsState,
    FriendshipStatus, GifItem, InitialDataResponse, NexusAttachment, NexusChannel, NexusMessage,
    NexusPoll, NexusServer, NexusUser, OutboxItem, OutboxState, PinnedMessageRecord, ReplyToInfo,
    SendMessageRequest, ServerMember, ServerPermissions, ServerRole, TicTacToeGame, UserActivity,
    UserCustomMeta, VoicePeerState, canonicalize_channel_id, evaluate_dm_privacy_and_blocks,
    looks_like_raw_user_id, make_dm_channel_id, make_saved_channel_id,
    normalize_and_dedup_favorite_gifs, normalize_gif_favorite_key, split_dm_pair,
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
    pub servers: Vec<NexusServer>,
    pub active_server_id: Option<String>,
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
    pub last_read_message_ids: HashMap<String, String>,
    pub pinned_messages: HashMap<String, Vec<PinnedMessageRecord>>,
    pub typing_by_channel: HashMap<String, HashMap<String, TypingIndicator>>,
    pub voice_states: HashMap<String, Vec<VoicePeerState>>,
    pub active_voice_channel_id: Option<String>,
    pub active_call_id: Option<String>,
    pub incoming_call: Option<DmCallBanner>,
    pub outgoing_call: Option<DmCallBanner>,
    pub friends_state: FriendsState,
    pub favorite_gifs: Vec<GifItem>,
    pub outbox: Vec<OutboxItem>,
    pub last_sync_ms: i64,
    pub muted_channel_ids: HashSet<String>,
    pub hide_notification_preview: bool,
}

impl AppState {
    pub fn active_server(&self) -> Option<&NexusServer> {
        if let Some(ref sid) = self.active_server_id
            && let Some(srv) = self.servers.iter().find(|s| &s.id == sid)
        {
            return Some(srv);
        }
        self.servers.first()
    }

    pub fn server_by_id(&self, server_id: &str) -> Option<&NexusServer> {
        self.servers.iter().find(|s| s.id == server_id)
    }

    pub fn channels_for_server(&self, server_id: &str) -> Vec<&NexusChannel> {
        let is_default_fallback = self.servers.len() <= 1 && server_id == DEFAULT_SERVER_ID;
        let mut list: Vec<&NexusChannel> = self
            .channels
            .iter()
            .filter(|c| {
                if c.is_dm() || c.is_saved() || c.is_group() {
                    return false;
                }
                match c.server_id.as_deref() {
                    Some(sid) => sid == server_id,
                    None => is_default_fallback,
                }
            })
            .collect();
        list.sort_by(|a, b| {
            a.position
                .cmp(&b.position)
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub fn unread_count_for_server(&self, server_id: &str) -> u32 {
        let active_ch = self.active_channel_id.as_deref().unwrap_or("");
        self.channels_for_server(server_id)
            .into_iter()
            .filter(|c| !c.is_voice() && c.id != active_ch)
            .fold(0u32, |acc, c| {
                acc.saturating_add(self.unread_counts.get(&c.id).copied().unwrap_or(0))
            })
    }

    pub fn is_channel_muted(&self, channel_id: &str) -> bool {
        let canon = canonicalize_channel_id(channel_id);
        !canon.is_empty() && self.muted_channel_ids.contains(&canon)
    }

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

    pub fn friendship_status(&self, user_id: &str) -> FriendshipStatus {
        self.friends_state.relation_for(user_id)
    }

    pub fn is_gif_favorited(&self, raw_url: &str) -> bool {
        let key = normalize_gif_favorite_key(raw_url);
        !key.is_empty() && self.favorite_gifs.iter().any(|g| g.favorite_key() == key)
    }

    pub fn find_favorite_gif(&self, raw_url: &str) -> Option<&GifItem> {
        let key = normalize_gif_favorite_key(raw_url);
        if key.is_empty() {
            return None;
        }
        self.favorite_gifs.iter().find(|g| g.favorite_key() == key)
    }

    /// Returns online contacts strictly for the Direct Messages «В сети» right panel:
    /// ONLY accepted, non-blocked friends who are currently online (never non-friend server peers or self).
    pub fn online_friends_for_dm_panel(&self) -> Vec<NexusUser> {
        let me_id = self.current_user_id.as_deref().unwrap_or("");
        let mut out: Vec<NexusUser> = Vec::new();
        let mut seen = HashSet::new();
        for friend in &self.friends_state.friends {
            if friend.id.is_empty()
                || friend.id == me_id
                || friend.is_banned
                || self.friends_state.is_blocked(&friend.id)
                || !seen.insert(friend.id.clone())
            {
                continue;
            }
            let is_online =
                self.online_user_ids.contains(&friend.id) || friend.is_online.unwrap_or(false);
            if !is_online {
                continue;
            }
            let resolved = self
                .users
                .get(&friend.id)
                .cloned()
                .unwrap_or_else(|| friend.clone());
            if !resolved.is_banned {
                out.push(resolved);
            }
        }
        out.sort_by(|a, b| {
            a.effective_display_name()
                .to_lowercase()
                .cmp(&b.effective_display_name().to_lowercase())
        });
        out
    }

    /// Resolves a clean human-readable display title for a `dm:...` channel, never exposing raw `usr_...` IDs.
    pub fn resolve_dm_channel_title(&self, channel: &NexusChannel) -> String {
        if !channel.is_dm() {
            return channel.name.clone();
        }
        if let Some(peer) = self.dm_peer_for_channel(&channel.id) {
            let disp = peer.effective_display_name().trim();
            if !disp.is_empty() && !looks_like_raw_user_id(disp) {
                return disp.to_string();
            }
            if !peer.username.trim().is_empty() && !looks_like_raw_user_id(&peer.username) {
                return format!("@{}", peer.username.trim());
            }
        }
        if let Some(peer_id) = self.dm_peer_id_for_channel(&channel.id) {
            if let Some(f) = self.friends_state.friends.iter().find(|u| u.id == peer_id) {
                let disp = f.effective_display_name().trim();
                if !disp.is_empty() && !looks_like_raw_user_id(disp) {
                    return disp.to_string();
                }
            }
            if let Some(req) = self.friends_state.incoming_request_from(&peer_id)
                && let Some(ref u) = req.from_user
            {
                let disp = u.effective_display_name().trim();
                if !disp.is_empty() && !looks_like_raw_user_id(disp) {
                    return disp.to_string();
                }
            }
            if let Some(req) = self.friends_state.outgoing_request_to(&peer_id)
                && let Some(ref u) = req.to_user
            {
                let disp = u.effective_display_name().trim();
                if !disp.is_empty() && !looks_like_raw_user_id(disp) {
                    return disp.to_string();
                }
            }
        }
        let ch_name = channel.name.trim();
        if !ch_name.is_empty() && !looks_like_raw_user_id(ch_name) && !ch_name.starts_with("dm:") {
            return ch_name.to_string();
        }
        "Собеседник".to_string()
    }

    /// Returns peer IDs of `dm:...` channels whose `NexusUser` profile is not yet hydrated with a real name.
    pub fn missing_dm_peer_ids(&self) -> Vec<String> {
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for ch in self.channels.iter().filter(|c| c.is_dm()) {
            let Some(peer_id) = self.dm_peer_id_for_channel(&ch.id) else {
                continue;
            };
            if !seen.insert(peer_id.clone()) {
                continue;
            }
            let needs_fetch = match self.users.get(&peer_id) {
                None => true,
                Some(u) => {
                    (u.display_name.trim().is_empty() || looks_like_raw_user_id(&u.display_name))
                        && (u.username.trim().is_empty() || looks_like_raw_user_id(&u.username))
                }
            };
            if needs_fetch {
                missing.push(peer_id);
            }
        }
        missing
    }

    pub fn shares_any_server_with(&self, peer_id: &str) -> bool {
        let Some(me) = self.current_user_id.as_deref() else {
            return false;
        };
        if peer_id.trim().is_empty() {
            return false;
        }
        self.servers
            .iter()
            .any(|srv| srv.is_member(me) && srv.is_member(peer_id))
    }

    /// Client-side evaluation of `dm_privacy` and `user_blocks` before opening/sending a DM or starting a 1-on-1 call.
    pub fn evaluate_dm_with_peer(&self, peer_id: &str, is_call: bool) -> Result<(), String> {
        let clean = peer_id.trim();
        if clean.is_empty() || self.current_user_id.as_deref() == Some(clean) {
            return Ok(());
        }
        let me_blocked = self.friends_state.is_blocked(clean);
        let are_friends = self.friends_state.is_friend(clean);
        let shares_server = self.shares_any_server_with(clean);
        let has_existing_dm = self
            .current_user_id
            .as_deref()
            .map(|me| {
                let dm_id = make_dm_channel_id(me, clean);
                self.messages_by_channel
                    .get(&dm_id)
                    .is_some_and(|msgs| !msgs.is_empty())
            })
            .unwrap_or(false);
        let peer_privacy = self
            .users
            .get(clean)
            .map(|u| u.dm_privacy)
            .unwrap_or(DmPrivacy::FriendsAndServers);
        evaluate_dm_privacy_and_blocks(
            me_blocked,
            false,
            peer_privacy,
            are_friends,
            shares_server,
            has_existing_dm,
            is_call,
        )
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
    HydrateCachedMessages {
        channel_id: String,
        messages: Vec<NexusMessage>,
    },
    FinalizeBootstrapReadState,
    SetLoadingOlder {
        channel_id: String,
        loading: bool,
    },
    ApplyMessageEdited {
        channel_id: String,
        message_id: String,
        edited_text: String,
        edited_at: i64,
        e2ee: Option<E2eeEnvelope>,
        decrypted_text: Option<String>,
        e2ee_att_meta: Option<Vec<E2eeAttachmentMetaItem>>,
        attachments: Option<Vec<NexusAttachment>>,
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
    RetryOutboxMessage {
        client_temp_id: String,
        channel_id: String,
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
    ApplyChannelUpdated(NexusChannel),
    ApplyChannelDeleted {
        channel_id: String,
    },
    SetActiveServer {
        server_id: String,
        now_ms: i64,
    },
    ReplaceServers(Vec<NexusServer>),
    UpsertServer(Box<NexusServer>),
    RemoveServer {
        server_id: String,
        channel_ids: Vec<String>,
    },
    ApplyServerMemberJoined {
        server_id: String,
        member: Box<ServerMember>,
    },
    ApplyServerMemberLeft {
        server_id: String,
        user_id: String,
    },
    ApplyServerRolesUpdated {
        server_id: String,
        roles: Vec<ServerRole>,
        member_roles: Option<(String, Vec<String>)>,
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
    SetActiveCallId(Option<String>),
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
    RemoveUser {
        user_id: String,
    },
    ApplyFriendsState(FriendsState),
    ApplyIncomingFriendRequest(FriendRequestItem),
    ApplyFriendAccepted {
        user_id: String,
        friend: Option<NexusUser>,
    },
    ApplyFriendRemoved {
        user_id: String,
    },
    ApplyFriendPresence {
        user_id: String,
        online: bool,
        last_seen: Option<i64>,
        status_emoji: Option<String>,
        status_text: Option<String>,
        activity: Option<UserActivity>,
    },
    SetFavoriteGifs(Vec<GifItem>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    PersistMessage(Box<NexusMessage>),
    DeleteMessageFromStore {
        message_id: String,
    },
    DeleteUserFromStore {
        user_id: String,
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
    ResetOutboxForRetry {
        client_temp_id: String,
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
            state.muted_channel_ids.clear();
            for ch in &init.muted_channel_ids {
                let canon = canonicalize_channel_id(ch);
                if !canon.is_empty() {
                    state.muted_channel_ids.insert(canon);
                }
            }
            if let Some(ref me) = state.current_user {
                for ch in &me.muted_channel_ids {
                    let canon = canonicalize_channel_id(ch);
                    if !canon.is_empty() {
                        state.muted_channel_ids.insert(canon);
                    }
                }
                state.hide_notification_preview = me.hide_notification_preview.unwrap_or(false);
            } else {
                state.hide_notification_preview = false;
            }

            state.channels = init
                .channels
                .into_iter()
                .map(|mut ch| {
                    ch.id = canonicalize_channel_id(&ch.id);
                    ch
                })
                .collect();

            if !init.servers.is_empty() {
                state.servers = init.servers;
                reconcile_servers_into_state(state);
            } else {
                synthesize_fallback_default_server_if_needed(state);
            }
            ensure_valid_active_server(state);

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
            if let Some(friends_state) = init.friends_state {
                apply_friends_state_to_app(state, friends_state);
            }
            state.favorite_gifs = normalize_and_dedup_favorite_gifs(init.favorite_gifs);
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

        CoreAction::SetActiveChannel {
            channel_id,
            now_ms: _,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            ensure_dm_channel_exists(state, &canon);
            state.active_channel_id = Some(canon.clone());
            state.unread_counts.insert(canon.clone(), 0);
            state.unread_mentions.remove(&canon);

            let prev_ts = own_read_timestamp(state, &canon);
            let latest_msg = state
                .messages_by_channel
                .get(&canon)
                .and_then(|list| list.last())
                .map(|m| (m.timestamp, m.id.clone()));
            let activity_ts = state
                .last_activity_by_channel
                .get(&canon)
                .copied()
                .unwrap_or(0);
            let latest_ts = latest_msg
                .as_ref()
                .map(|(ts, _)| *ts)
                .unwrap_or(activity_ts);
            let effective_ts = prev_ts.max(latest_ts);
            if effective_ts > 0
                && let Some(ref me) = state.current_user_id
            {
                state
                    .read_receipts
                    .entry(canon.clone())
                    .or_default()
                    .entry(me.clone())
                    .and_modify(|cur| *cur = (*cur).max(effective_ts))
                    .or_insert(effective_ts);
                if let Some((msg_ts, msg_id)) = latest_msg
                    && msg_ts >= prev_ts
                    && !msg_id.starts_with("tmp_")
                {
                    state.last_read_message_ids.insert(canon.clone(), msg_id);
                }
                effects.push(CoreEffect::PersistReadReceipt {
                    channel_id: canon.clone(),
                    user_id: me.clone(),
                    timestamp_ms: effective_ts,
                });
            }
            if effective_ts > 0 {
                effects.push(CoreEffect::SendReadReceipt {
                    channel_id: canon,
                    timestamp_ms: effective_ts,
                });
            }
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
            if state.active_channel_id.as_deref() == Some(canon.as_str()) {
                state.unread_counts.insert(canon.clone(), 0);
                state.unread_mentions.remove(&canon);
                if let Some((latest_ts, latest_id)) = state
                    .messages_by_channel
                    .get(&canon)
                    .and_then(|list| list.last())
                    .map(|m| (m.timestamp, m.id.clone()))
                    && let Some(effective_ts) =
                        advance_own_read_cursor(state, &canon, latest_ts, Some(&latest_id))
                    && let Some(ref me) = state.current_user_id
                {
                    effects.push(CoreEffect::PersistReadReceipt {
                        channel_id: canon.clone(),
                        user_id: me.clone(),
                        timestamp_ms: effective_ts,
                    });
                    effects.push(CoreEffect::SendReadReceipt {
                        channel_id: canon,
                        timestamp_ms: effective_ts,
                    });
                }
            }
        }

        CoreAction::HydrateCachedMessages {
            channel_id,
            messages,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            ensure_dm_channel_exists(state, &canon);
            for msg in messages {
                merge_message_into_state_opts(state, msg, &mut effects, false, false);
            }
        }

        CoreAction::FinalizeBootstrapReadState => {
            let Some(me_id) = state.current_user_id.clone() else {
                return effects;
            };
            let mut channel_ids: HashSet<String> =
                state.channels.iter().map(|c| c.id.clone()).collect();
            channel_ids.extend(state.messages_by_channel.keys().cloned());
            channel_ids.extend(state.read_receipts.keys().cloned());
            channel_ids.extend(state.last_activity_by_channel.keys().cloned());

            for canon in channel_ids {
                let is_active = state.active_channel_id.as_deref() == Some(canon.as_str());
                let my_read_ts = state
                    .read_receipts
                    .get(&canon)
                    .and_then(|m| m.get(&me_id).copied())
                    .filter(|&ts| ts > 0);
                let latest_msg = state
                    .messages_by_channel
                    .get(&canon)
                    .and_then(|list| list.last())
                    .map(|m| (m.timestamp, m.id.clone()));
                let activity_ts = state
                    .last_activity_by_channel
                    .get(&canon)
                    .copied()
                    .unwrap_or(0);

                if is_active {
                    state.unread_counts.insert(canon.clone(), 0);
                    state.unread_mentions.remove(&canon);
                    if let Some((latest_ts, latest_id)) = latest_msg
                        && let Some(effective_ts) =
                            advance_own_read_cursor(state, &canon, latest_ts, Some(&latest_id))
                    {
                        effects.push(CoreEffect::PersistReadReceipt {
                            channel_id: canon,
                            user_id: me_id.clone(),
                            timestamp_ms: effective_ts,
                        });
                    }
                } else if let Some(read_ts) = my_read_ts {
                    let list = state
                        .messages_by_channel
                        .get(&canon)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let unread_msgs: Vec<&NexusMessage> = list
                        .iter()
                        .filter(|m| {
                            m.user_id != me_id && !m.id.starts_with("tmp_") && m.timestamp > read_ts
                        })
                        .collect();
                    let unread_count = unread_msgs.len() as u32;
                    state.unread_counts.insert(canon.clone(), unread_count);
                    let mention_ids: Vec<String> = unread_msgs
                        .into_iter()
                        .filter(|m| message_mentions_user(m, &me_id))
                        .map(|m| m.id.clone())
                        .collect();
                    if mention_ids.is_empty() {
                        state.unread_mentions.remove(&canon);
                    } else {
                        state.unread_mentions.insert(canon.clone(), mention_ids);
                    }
                    if !state.last_read_message_ids.contains_key(&canon)
                        && let Some(last_read) = list
                            .iter()
                            .rev()
                            .find(|m| !m.id.starts_with("tmp_") && m.timestamp <= read_ts)
                    {
                        state
                            .last_read_message_ids
                            .insert(canon.clone(), last_read.id.clone());
                    }
                } else {
                    // First bootstrap/sync for an older channel without any saved read cursor:
                    // establish local baseline from loaded history instead of marking everything unread.
                    state.unread_counts.insert(canon.clone(), 0);
                    state.unread_mentions.remove(&canon);
                    let baseline_ts = latest_msg
                        .as_ref()
                        .map(|(ts, _)| *ts)
                        .unwrap_or(0)
                        .max(activity_ts);
                    let baseline_msg_id = latest_msg.and_then(|(ts, id)| {
                        (ts == baseline_ts && !id.starts_with("tmp_")).then_some(id)
                    });
                    if let Some(effective_ts) = advance_own_read_cursor(
                        state,
                        &canon,
                        baseline_ts,
                        baseline_msg_id.as_deref(),
                    ) {
                        effects.push(CoreEffect::PersistReadReceipt {
                            channel_id: canon,
                            user_id: me_id.clone(),
                            timestamp_ms: effective_ts,
                        });
                    }
                }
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
            e2ee,
            decrypted_text,
            e2ee_att_meta,
            attachments,
        } => {
            let mut found_info: Option<(String, bool)> = None;
            let mut apply_edit = |msg: &mut NexusMessage| -> bool {
                msg.edited_text = Some(edited_text.clone());
                msg.edited_at = Some(edited_at);
                if let Some(env) = e2ee.clone() {
                    msg.text = edited_text.clone();
                    msg.e2ee = Some(env);
                    msg.decrypted_text = decrypted_text.clone();
                    if e2ee_att_meta.is_some() {
                        msg.e2ee_att_meta = e2ee_att_meta.clone();
                    }
                    if let Some(atts) = attachments.clone() {
                        if msg.attachment.is_some() {
                            msg.attachment = atts.first().cloned();
                        }
                        msg.attachments = Some(atts);
                    }
                }
                effects.push(CoreEffect::PersistMessage(Box::new(msg.clone())));
                msg.is_e2ee()
            };

            if !channel_id.trim().is_empty() {
                let canon = canonicalize_channel_id(&channel_id);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
                {
                    found_info = Some((canon, apply_edit(msg)));
                }
            }
            if found_info.is_none() {
                for (ch_id, list) in state.messages_by_channel.iter_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| m.id == message_id) {
                        found_info = Some((ch_id.clone(), apply_edit(msg)));
                        break;
                    }
                }
            }
            if let Some((found_ch, msg_is_e2ee)) = found_info
                && let Some(pins) = state.pinned_messages.get_mut(&found_ch)
                && let Some(pin) = pins.iter_mut().find(|p| p.id == message_id)
            {
                pin.preview_text = if msg_is_e2ee {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    edited_text
                };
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

            let wire_req = serde_json::from_str::<SendMessageRequest>(&payload_json).ok();
            let is_view_once = wire_req.as_ref().is_some_and(|r| {
                r.view_once.unwrap_or(false)
                    || r.attachment
                        .as_ref()
                        .is_some_and(|a| a.view_once.unwrap_or(false))
                    || r.attachments
                        .as_ref()
                        .is_some_and(|list| list.iter().any(|a| a.view_once.unwrap_or(false)))
            });

            let (optimistic_attachment, optimistic_attachments) =
                if !is_e2ee && let Some(mut req) = wire_req {
                    if is_view_once {
                        if let Some(ref mut a) = req.attachment {
                            a.view_once = Some(true);
                            a.blur_data_url = None;
                            a.thumb_url = None;
                        }
                        if let Some(ref mut atts) = req.attachments {
                            for a in atts.iter_mut() {
                                a.view_once = Some(true);
                                a.blur_data_url = None;
                                a.thumb_url = None;
                            }
                        }
                    }
                    (req.attachment, req.attachments)
                } else {
                    (None, None)
                };

            let stored_text = if is_e2ee {
                "🔒 Зашифрованное сообщение".to_string()
            } else if is_view_once {
                "🔥 Одноразовое сообщение".to_string()
            } else {
                text.clone()
            };

            let optimistic = NexusMessage {
                id: client_temp_id.clone(),
                channel_id: canon.clone(),
                user_id: me_id,
                display_name,
                avatar,
                role,
                text: stored_text.clone(),
                decrypted_text: if is_e2ee && !is_view_once {
                    Some(text)
                } else {
                    None
                },
                attachment: optimistic_attachment,
                attachments: optimistic_attachments,
                view_once: if is_view_once { Some(true) } else { None },
                timestamp: timestamp_ms,
                client_temp_id: Some(client_temp_id.clone()),
                reply_to: if is_view_once {
                    reply_to.map(|mut r| {
                        r.snippet = "🔥 Одноразовое сообщение".to_string();
                        r
                    })
                } else {
                    reply_to
                },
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
                text: stored_text,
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

        CoreAction::RetryOutboxMessage {
            client_temp_id,
            channel_id,
            now_ms,
        } => {
            let mut updated_msg = false;
            if !channel_id.trim().is_empty() {
                let canon = canonicalize_channel_id(&channel_id);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| {
                        m.id == client_temp_id
                            || (m.client_temp_id.as_deref() == Some(&client_temp_id)
                                && m.delivery_state.is_some())
                    })
                {
                    msg.delivery_state = Some(DeliveryState::Sending);
                    msg.delivery_error = None;
                    updated_msg = true;
                }
            }
            if !updated_msg {
                for list in state.messages_by_channel.values_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| {
                        m.id == client_temp_id
                            || (m.client_temp_id.as_deref() == Some(&client_temp_id)
                                && m.delivery_state.is_some())
                    }) {
                        msg.delivery_state = Some(DeliveryState::Sending);
                        msg.delivery_error = None;
                        break;
                    }
                }
            }
            if let Some(item) = state
                .outbox
                .iter_mut()
                .find(|o| o.client_temp_id == client_temp_id)
            {
                item.state = OutboxState::Sending;
                item.retry_count = 0;
                item.last_error = None;
                item.updated_at = now_ms;
            }
            effects.push(CoreEffect::ResetOutboxForRetry {
                client_temp_id,
                now_ms,
            });
        }

        CoreAction::DeleteMessage {
            channel_id,
            message_id,
        } => {
            let mut removed_any = false;
            if !channel_id.trim().is_empty() {
                let canon = canonicalize_channel_id(&channel_id);
                if let Some(list) = state.messages_by_channel.get_mut(&canon) {
                    let before = list.len();
                    list.retain(|m| {
                        m.id != message_id && m.client_temp_id.as_deref() != Some(&message_id)
                    });
                    removed_any = list.len() != before;
                }
            }
            if !removed_any || channel_id.trim().is_empty() {
                for list in state.messages_by_channel.values_mut() {
                    list.retain(|m| {
                        m.id != message_id && m.client_temp_id.as_deref() != Some(&message_id)
                    });
                }
            }
            state.pinned_messages.retain(|_, pins| {
                pins.retain(|p| p.id != message_id);
                !pins.is_empty()
            });
            state.unread_mentions.retain(|_, ids| {
                ids.retain(|id| id != &message_id);
                !ids.is_empty()
            });
            let had_outbox = state.outbox.iter().any(|o| o.client_temp_id == message_id);
            if had_outbox {
                state.outbox.retain(|o| o.client_temp_id != message_id);
                effects.push(CoreEffect::RemoveOutbox {
                    client_temp_id: message_id.clone(),
                });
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
            let id_set: HashSet<&str> = message_ids.iter().map(String::as_str).collect();
            if !channel_id.trim().is_empty() {
                let canon = canonicalize_channel_id(&channel_id);
                if let Some(list) = state.messages_by_channel.get_mut(&canon) {
                    list.retain(|m| !id_set.contains(m.id.as_str()));
                }
            } else {
                for list in state.messages_by_channel.values_mut() {
                    list.retain(|m| !id_set.contains(m.id.as_str()));
                }
            }
            state.pinned_messages.retain(|_, pins| {
                pins.retain(|p| !id_set.contains(p.id.as_str()));
                !pins.is_empty()
            });
            state.unread_mentions.retain(|_, ids| {
                ids.retain(|id| !id_set.contains(id.as_str()));
                !ids.is_empty()
            });
            for message_id in message_ids {
                if state.outbox.iter().any(|o| o.client_temp_id == message_id) {
                    state.outbox.retain(|o| o.client_temp_id != message_id);
                    effects.push(CoreEffect::RemoveOutbox {
                        client_temp_id: message_id.clone(),
                    });
                }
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
            let mut updated_any = false;
            if !channel_id.trim().is_empty() {
                let canon = canonicalize_channel_id(&channel_id);
                if let Some(list) = state.messages_by_channel.get_mut(&canon)
                    && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
                {
                    *msg = msg.scrub_consumed_view_once(consumed_by.clone());
                    updated_any = true;
                }
            }
            if !updated_any {
                for list in state.messages_by_channel.values_mut() {
                    if let Some(msg) = list.iter_mut().find(|m| m.id == message_id) {
                        *msg = msg.scrub_consumed_view_once(consumed_by.clone());
                        break;
                    }
                }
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
                if let Some(hide) = user.hide_notification_preview {
                    state.hide_notification_preview = hide;
                }
                if !user.muted_channel_ids.is_empty() {
                    state.muted_channel_ids.clear();
                    for ch in &user.muted_channel_ids {
                        let canon = canonicalize_channel_id(ch);
                        if !canon.is_empty() {
                            state.muted_channel_ids.insert(canon);
                        }
                    }
                }
                state.current_user = Some(user.clone());
            }
            if user.is_banned {
                state.online_user_ids.remove(&user.id);
            }
            state.users.insert(user.id.clone(), user);
        }
        CoreAction::MergePartialUser(incoming) => {
            merge_user_into_state(state, incoming);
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
        CoreAction::RemoveUser { user_id } => {
            let clean_id = user_id.trim().to_string();
            if clean_id.is_empty() {
                return effects;
            }
            state.users.remove(&clean_id);
            state.online_user_ids.remove(&clean_id);
            for map in state.typing_by_channel.values_mut() {
                map.remove(&clean_id);
            }
            state.typing_by_channel.retain(|_, m| !m.is_empty());
            for peers in state.voice_states.values_mut() {
                peers.retain(|p| p.user_id != clean_id);
            }
            state.voice_states.retain(|_, peers| !peers.is_empty());
            state.friends_state.friends.retain(|u| u.id != clean_id);
            state.friends_state.incoming_requests.retain(|req| {
                req.from_user.as_ref().is_none_or(|u| u.id != clean_id)
                    && req.to_user.as_ref().is_none_or(|u| u.id != clean_id)
            });
            state.friends_state.outgoing_requests.retain(|req| {
                req.from_user.as_ref().is_none_or(|u| u.id != clean_id)
                    && req.to_user.as_ref().is_none_or(|u| u.id != clean_id)
            });
            if state
                .incoming_call
                .as_ref()
                .is_some_and(|c| c.caller_id == clean_id || c.target_user_id == clean_id)
            {
                state.incoming_call = None;
            }
            if state
                .outgoing_call
                .as_ref()
                .is_some_and(|c| c.caller_id == clean_id || c.target_user_id == clean_id)
            {
                state.outgoing_call = None;
            }
            effects.push(CoreEffect::DeleteUserFromStore { user_id: clean_id });
        }
        CoreAction::ApplyFriendsState(friends_state) => {
            apply_friends_state_to_app(state, friends_state);
        }
        CoreAction::ApplyIncomingFriendRequest(req) => {
            apply_incoming_friend_request_to_app(state, req);
        }
        CoreAction::ApplyFriendAccepted { user_id, friend } => {
            let clean = user_id.trim().to_string();
            if !clean.is_empty() {
                state
                    .friends_state
                    .incoming_requests
                    .retain(|r| r.user_id != clean && r.id != clean);
                state
                    .friends_state
                    .outgoing_requests
                    .retain(|r| r.user_id != clean && r.id != clean);
                if let Some(u) = friend {
                    if u.is_online == Some(true) {
                        state.online_user_ids.insert(u.id.clone());
                    }
                    merge_user_into_state(state, u.clone());
                    state.friends_state.friends.retain(|x| x.id != u.id);
                    state.friends_state.friends.push(u);
                } else if let Some(u) = state.users.get(&clean).cloned() {
                    state.friends_state.friends.retain(|x| x.id != clean);
                    state.friends_state.friends.push(u);
                }
                refresh_dm_channel_titles(state);
            }
        }
        CoreAction::ApplyFriendRemoved { user_id } => {
            let clean = user_id.trim();
            if !clean.is_empty() {
                state.friends_state.friends.retain(|u| u.id != clean);
                state.friends_state.incoming_requests.retain(|r| {
                    r.user_id != clean
                        && r.id != clean
                        && r.from_user.as_ref().map(|u| u.id.as_str()) != Some(clean)
                });
                state.friends_state.outgoing_requests.retain(|r| {
                    r.user_id != clean
                        && r.id != clean
                        && r.to_user.as_ref().map(|u| u.id.as_str()) != Some(clean)
                });
            }
        }
        CoreAction::ApplyFriendPresence {
            user_id,
            online,
            last_seen,
            status_emoji,
            status_text,
            activity,
        } => {
            let clean = user_id.trim().to_string();
            if !clean.is_empty() && !state.friends_state.is_blocked(&clean) {
                if online {
                    state.online_user_ids.insert(clean.clone());
                } else {
                    state.online_user_ids.remove(&clean);
                }
                if let Some(f) = state
                    .friends_state
                    .friends
                    .iter_mut()
                    .find(|u| u.id == clean)
                {
                    f.is_online = Some(online);
                    if let Some(ts) = last_seen {
                        f.last_seen = Some(ts);
                    }
                    if let Some(ref em) = status_emoji {
                        f.status_emoji = Some(em.clone());
                    }
                    if let Some(ref st) = status_text {
                        f.status_text = Some(st.clone());
                    }
                    if activity.is_some() {
                        f.activity = activity.clone();
                    }
                }
                if let Some(u) = state.users.get_mut(&clean) {
                    u.is_online = Some(online);
                    if let Some(ts) = last_seen {
                        u.last_seen = Some(ts);
                    }
                    if let Some(em) = status_emoji {
                        u.status_emoji = Some(em);
                    }
                    if let Some(st) = status_text {
                        u.status_text = Some(st);
                    }
                    if activity.is_some() {
                        u.activity = activity;
                    }
                }
            }
        }

        CoreAction::SetFavoriteGifs(gifs) => {
            state.favorite_gifs = normalize_and_dedup_favorite_gifs(gifs);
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

        CoreAction::ApplyChannelCreated(ch) | CoreAction::ApplyChannelUpdated(ch) => {
            upsert_channel_into_state_and_servers(state, ch);
        }

        CoreAction::ApplyChannelDeleted { channel_id } => {
            let canon = canonicalize_channel_id(&channel_id);
            state.channels.retain(|c| c.id != canon);
            for srv in &mut state.servers {
                srv.channels
                    .retain(|c| canonicalize_channel_id(&c.id) != canon);
            }
            state.messages_by_channel.remove(&canon);
            if state.active_channel_id.as_deref() == Some(canon.as_str()) {
                let target_srv = state.active_server_id.clone().unwrap_or_default();
                state.active_channel_id = state
                    .channels_for_server(&target_srv)
                    .into_iter()
                    .find(|c| !c.is_voice())
                    .map(|c| c.id.clone())
                    .or_else(|| {
                        state
                            .channels
                            .iter()
                            .find(|c| !c.is_voice())
                            .map(|c| c.id.clone())
                    });
            }
            effects.push(CoreEffect::ClearChannelInStore { channel_id: canon });
        }

        CoreAction::SetActiveServer { server_id, now_ms } => {
            let clean = server_id.trim().to_string();
            if state.servers.iter().any(|s| s.id == clean) {
                state.active_server_id = Some(clean.clone());
                let cur_belongs = state
                    .active_channel_id
                    .as_deref()
                    .and_then(|cid| state.channels.iter().find(|c| c.id == cid))
                    .is_some_and(|c| {
                        !c.is_voice()
                            && !c.is_dm()
                            && !c.is_saved()
                            && !c.is_group()
                            && (c.server_id.as_deref() == Some(clean.as_str())
                                || (c.server_id.is_none() && clean == DEFAULT_SERVER_ID))
                    });
                if !cur_belongs {
                    let first_text = first_ordered_text_channel_for_server(state, &clean);
                    if let Some(next_ch) = first_text {
                        let sub = reduce(
                            state,
                            CoreAction::SetActiveChannel {
                                channel_id: next_ch,
                                now_ms,
                            },
                        );
                        effects.extend(sub);
                    }
                }
            }
        }

        CoreAction::ReplaceServers(servers) => {
            state.servers = servers;
            reconcile_servers_into_state(state);
            ensure_valid_active_server(state);
        }

        CoreAction::UpsertServer(srv_box) => {
            let mut srv = *srv_box;
            for ch in &mut srv.channels {
                ch.id = canonicalize_channel_id(&ch.id);
                if ch.server_id.is_none() {
                    ch.server_id = Some(srv.id.clone());
                }
            }
            let srv_id = srv.id.clone();
            let visible_set: HashSet<String> = srv.channels.iter().map(|c| c.id.clone()).collect();
            for m in &srv.members {
                if let Some(ref u) = m.user {
                    merge_user_into_state(state, u.clone());
                }
            }
            // Remove server channels no longer visible to viewer (e.g. made private or deleted)
            state.channels.retain(|c| {
                c.server_id.as_deref() != Some(srv_id.as_str()) || visible_set.contains(&c.id)
            });
            for ch in &srv.channels {
                upsert_channel_only(&mut state.channels, ch.clone());
            }
            if let Some(existing) = state.servers.iter_mut().find(|s| s.id == srv_id) {
                *existing = srv;
            } else {
                state.servers.push(srv);
            }
            ensure_valid_active_server(state);
            if let Some(ref cur_ch) = state.active_channel_id.clone()
                && !state.channels.iter().any(|c| &c.id == cur_ch)
            {
                let fallback_srv = state.active_server_id.clone().unwrap_or_default();
                state.active_channel_id =
                    first_ordered_text_channel_for_server(state, &fallback_srv).or_else(|| {
                        state
                            .channels
                            .iter()
                            .find(|c| !c.is_voice())
                            .map(|c| c.id.clone())
                    });
            }
        }

        CoreAction::RemoveServer {
            server_id,
            channel_ids,
        } => {
            let clean = server_id.trim().to_string();
            let explicit_ch_set: HashSet<String> = channel_ids
                .into_iter()
                .map(|id| canonicalize_channel_id(&id))
                .collect();
            let removed_ch_ids: Vec<String> = state
                .channels
                .iter()
                .filter(|c| {
                    c.server_id.as_deref() == Some(clean.as_str())
                        || explicit_ch_set.contains(&c.id)
                })
                .map(|c| c.id.clone())
                .collect();
            state.servers.retain(|s| s.id != clean);
            for ch_id in &removed_ch_ids {
                state.channels.retain(|c| &c.id != ch_id);
                state.messages_by_channel.remove(ch_id);
                state.unread_counts.remove(ch_id);
                state.unread_mentions.remove(ch_id);
                effects.push(CoreEffect::ClearChannelInStore {
                    channel_id: ch_id.clone(),
                });
            }
            ensure_valid_active_server(state);
            if let Some(ref cur_ch) = state.active_channel_id.clone()
                && !state.channels.iter().any(|c| &c.id == cur_ch)
            {
                let fallback_srv = state.active_server_id.clone().unwrap_or_default();
                state.active_channel_id =
                    first_ordered_text_channel_for_server(state, &fallback_srv).or_else(|| {
                        state
                            .channels
                            .iter()
                            .find(|c| !c.is_voice())
                            .map(|c| c.id.clone())
                    });
            }
        }

        CoreAction::ApplyServerMemberJoined { server_id, member } => {
            let m = *member;
            if let Some(ref u) = m.user {
                merge_user_into_state(state, u.clone());
            }
            if let Some(srv) = state.servers.iter_mut().find(|s| s.id == server_id) {
                if let Some(existing) = srv.members.iter_mut().find(|x| x.user_id == m.user_id) {
                    *existing = m;
                } else {
                    srv.members.push(m);
                }
            }
        }

        CoreAction::ApplyServerMemberLeft { server_id, user_id } => {
            if let Some(srv) = state.servers.iter_mut().find(|s| s.id == server_id) {
                srv.members.retain(|m| m.user_id != user_id);
            }
        }

        CoreAction::ApplyServerRolesUpdated {
            server_id,
            roles,
            member_roles,
        } => {
            if let Some(srv) = state.servers.iter_mut().find(|s| s.id == server_id) {
                if !roles.is_empty() {
                    srv.roles = roles;
                }
                if let Some((uid, role_ids)) = member_roles
                    && let Some(m) = srv.members.iter_mut().find(|m| m.user_id == uid)
                {
                    m.role_ids = role_ids;
                }
                if let Some(ref me_id) = state.current_user_id {
                    srv.my_permissions = Some(srv.effective_permissions_for(me_id));
                }
            }
        }

        CoreAction::UpdateReadReceipt {
            channel_id,
            user_id,
            timestamp_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            let effective_ts = {
                let entry = state.read_receipts.entry(canon.clone()).or_default();
                let next = entry.get(&user_id).copied().unwrap_or(0).max(timestamp_ms);
                entry.insert(user_id.clone(), next);
                next
            };
            effects.push(CoreEffect::PersistReadReceipt {
                channel_id: canon.clone(),
                user_id: user_id.clone(),
                timestamp_ms: effective_ts,
            });
            if state.current_user_id.as_deref() == Some(user_id.as_str()) {
                reconcile_unread_for_own_read_cursor(state, &canon, effective_ts);
            }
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
                state.unread_counts.insert(canon.clone(), 0);
                state.unread_mentions.remove(&canon);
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
            // Merge read receipts BEFORE messages so any message already read by current user on
            // another device (or earlier session) never inflates unread_counts during delta sync.
            for (ch_id, receipts) in sync.read_receipts {
                let canon = canonicalize_channel_id(&ch_id);
                let mut own_advanced = None;
                {
                    let entry = state.read_receipts.entry(canon.clone()).or_default();
                    for (uid, ts) in receipts {
                        let effective_ts = entry.get(&uid).copied().unwrap_or(0).max(ts);
                        entry.insert(uid.clone(), effective_ts);
                        if state.current_user_id.as_deref() == Some(uid.as_str()) {
                            own_advanced = Some(own_advanced.unwrap_or(0).max(effective_ts));
                        }
                        effects.push(CoreEffect::PersistReadReceipt {
                            channel_id: canon.clone(),
                            user_id: uid,
                            timestamp_ms: effective_ts,
                        });
                    }
                }
                if let Some(read_ts) = own_advanced {
                    reconcile_unread_for_own_read_cursor(state, &canon, read_ts);
                }
            }
            for msg in sync.messages {
                let canon = canonicalize_channel_id(&msg.channel_id);
                ensure_dm_channel_exists(state, &canon);
                merge_message_into_state(state, msg, &mut effects, true);
            }
            if let Some(incoming_reqs) = sync.incoming_requests {
                for req in &incoming_reqs {
                    if let Some(ref u) = req.from_user
                        && !u.id.is_empty()
                    {
                        merge_user_into_state(state, u.clone());
                    }
                }
                state.friends_state.incoming_requests = incoming_reqs;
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
            let next_ch = ch.map(|c| canonicalize_channel_id(&c));
            let clear_call_id = match next_ch.as_deref() {
                None => true,
                Some(new_ch) => {
                    !new_ch.starts_with("dm:")
                        || state
                            .active_voice_channel_id
                            .as_deref()
                            .is_some_and(|old_ch| old_ch != new_ch)
                }
            };
            if clear_call_id {
                state.active_call_id = None;
            }
            state.active_voice_channel_id = next_ch;
        }

        CoreAction::SetActiveCallId(call_id) => {
            state.active_call_id = call_id.filter(|s| !s.trim().is_empty());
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
    let Some(peer_id) = state.dm_peer_id_for_channel(canon_channel_id) else {
        return;
    };
    let peer_opt = state.users.get(&peer_id);
    let resolved_name = peer_opt
        .map(|u| u.effective_display_name().trim().to_string())
        .filter(|n| !n.is_empty() && !looks_like_raw_user_id(n));
    let resolved_icon = peer_opt
        .map(|u| u.avatar.trim().to_string())
        .filter(|a| !a.is_empty());

    if let Some(existing) = state.channels.iter_mut().find(|c| c.id == canon_channel_id) {
        if let Some(clean_name) = resolved_name
            && (existing.name.trim().is_empty()
                || looks_like_raw_user_id(&existing.name)
                || existing.name == "Собеседник")
        {
            existing.name = clean_name;
        }
        if let Some(clean_icon) = resolved_icon
            && existing
                .icon
                .as_deref()
                .map(|i| i.is_empty() || i == "💬")
                .unwrap_or(true)
        {
            existing.icon = Some(clean_icon);
        }
        return;
    }

    let name = resolved_name.unwrap_or_else(|| "Собеседник".to_string());
    let icon = resolved_icon.unwrap_or_else(|| "💬".to_string());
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

fn refresh_dm_channel_titles(state: &mut AppState) {
    let me = match state.current_user_id.as_deref() {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => return,
    };
    for ch in state.channels.iter_mut().filter(|c| c.is_dm()) {
        let Some(rest) = ch.id.strip_prefix("dm:") else {
            continue;
        };
        let Some((a, b)) = split_dm_pair(rest) else {
            continue;
        };
        let peer_id = if a == me {
            b
        } else if b == me {
            a
        } else {
            continue;
        };
        if let Some(u) = state.users.get(peer_id) {
            let disp = u.effective_display_name().trim();
            if !disp.is_empty() && !looks_like_raw_user_id(disp) {
                ch.name = disp.to_string();
            }
            if !u.avatar.trim().is_empty()
                && ch
                    .icon
                    .as_deref()
                    .map(|i| i.is_empty() || i == "💬")
                    .unwrap_or(true)
            {
                ch.icon = Some(u.avatar.clone());
            }
        } else if looks_like_raw_user_id(&ch.name) {
            ch.name = "Собеседник".to_string();
        }
    }
}

fn upsert_channel_only(channels: &mut Vec<NexusChannel>, mut ch: NexusChannel) {
    ch.id = canonicalize_channel_id(&ch.id);
    if let Some(existing) = channels.iter_mut().find(|c| c.id == ch.id) {
        *existing = ch;
    } else {
        channels.push(ch);
    }
}

fn upsert_channel_into_state_and_servers(state: &mut AppState, mut ch: NexusChannel) {
    ch.id = canonicalize_channel_id(&ch.id);
    if let Some(ref sid) = ch.server_id
        && let Some(srv) = state.servers.iter_mut().find(|s| &s.id == sid)
    {
        upsert_channel_only(&mut srv.channels, ch.clone());
    }
    upsert_channel_only(&mut state.channels, ch);
}

fn reconcile_servers_into_state(state: &mut AppState) {
    let mut users_to_merge: Vec<NexusUser> = Vec::new();
    let mut server_channels: Vec<NexusChannel> = Vec::new();
    for srv in &mut state.servers {
        for ch in &mut srv.channels {
            ch.id = canonicalize_channel_id(&ch.id);
            if ch.server_id.is_none() {
                ch.server_id = Some(srv.id.clone());
            }
            server_channels.push(ch.clone());
        }
        for m in &srv.members {
            if let Some(ref u) = m.user {
                users_to_merge.push(u.clone());
            }
        }
    }
    for u in users_to_merge {
        merge_user_into_state(state, u);
    }
    for ch in server_channels {
        upsert_channel_only(&mut state.channels, ch);
    }
}

fn synthesize_fallback_default_server_if_needed(state: &mut AppState) {
    if !state.servers.is_empty() {
        return;
    }
    let community: Vec<NexusChannel> = state
        .channels
        .iter()
        .filter(|c| !c.is_dm() && !c.is_saved() && !c.is_group())
        .cloned()
        .collect();
    if community.is_empty() {
        return;
    }
    let srv_name = if state.server_name.trim().is_empty() {
        "Astra Nexus".to_string()
    } else {
        state.server_name.clone()
    };
    let is_dev = state
        .current_user
        .as_ref()
        .is_some_and(|u| u.role.eq_ignore_ascii_case("developer"));
    let my_perms = if is_dev {
        ServerPermissions::ALL
    } else {
        ServerPermissions::DEFAULT_EVERYONE
    };
    state.servers.push(NexusServer {
        id: DEFAULT_SERVER_ID.to_string(),
        name: srv_name,
        icon_url: String::new(),
        owner_id: if is_dev {
            state.current_user_id.clone().unwrap_or_default()
        } else {
            String::new()
        },
        created_at: 0,
        my_permissions: Some(my_perms),
        categories: vec![
            ChannelCategory {
                id: "cat_default_text".into(),
                server_id: DEFAULT_SERVER_ID.into(),
                name: "Текстовые каналы".into(),
                position: 0,
                collapsed_default: false,
            },
            ChannelCategory {
                id: "cat_default_voice".into(),
                server_id: DEFAULT_SERVER_ID.into(),
                name: "Голосовые каналы".into(),
                position: 1,
                collapsed_default: false,
            },
        ],
        roles: vec![ServerRole {
            id: format!("role_everyone_{DEFAULT_SERVER_ID}"),
            server_id: DEFAULT_SERVER_ID.into(),
            name: "@everyone".into(),
            color: "#94a3b8".into(),
            position: 0,
            permissions_bitmask: ServerPermissions::DEFAULT_EVERYONE,
            is_everyone: true,
        }],
        members: Vec::new(),
        channels: community,
    });
}

fn ensure_valid_active_server(state: &mut AppState) {
    let valid = state
        .active_server_id
        .as_deref()
        .is_some_and(|sid| state.servers.iter().any(|s| s.id == sid));
    if !valid {
        state.active_server_id = state.servers.first().map(|s| s.id.clone());
    }
}

fn first_ordered_text_channel_for_server(state: &AppState, server_id: &str) -> Option<String> {
    let cat_positions: HashMap<&str, i32> = state
        .server_by_id(server_id)
        .map(|srv| {
            srv.categories
                .iter()
                .map(|cat| (cat.id.as_str(), cat.position))
                .collect()
        })
        .unwrap_or_default();
    let mut text_chs: Vec<&NexusChannel> = state
        .channels_for_server(server_id)
        .into_iter()
        .filter(|c| !c.is_voice())
        .collect();
    text_chs.sort_by(|a, b| {
        let ca = a
            .category_id
            .as_deref()
            .and_then(|cid| cat_positions.get(cid).copied())
            .unwrap_or(-1);
        let cb = b
            .category_id
            .as_deref()
            .and_then(|cid| cat_positions.get(cid).copied())
            .unwrap_or(-1);
        ca.cmp(&cb)
            .then_with(|| a.position.cmp(&b.position))
            .then_with(|| a.name.cmp(&b.name))
    });
    text_chs.first().map(|c| c.id.clone())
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

fn merge_user_into_state(state: &mut AppState, incoming: NexusUser) {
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
        state.hide_notification_preview = merged
            .hide_notification_preview
            .unwrap_or(state.hide_notification_preview);
        if !merged.muted_channel_ids.is_empty() {
            state.muted_channel_ids.clear();
            for ch in &merged.muted_channel_ids {
                let canon = canonicalize_channel_id(ch);
                if !canon.is_empty() {
                    state.muted_channel_ids.insert(canon);
                }
            }
        }
        state.current_user = Some(merged.clone());
    }
    if merged.is_banned {
        state.online_user_ids.remove(&merged.id);
    }
    state.users.insert(merged.id.clone(), merged);
    refresh_dm_channel_titles(state);
}

fn apply_friends_state_to_app(state: &mut AppState, friends_state: FriendsState) {
    for b in &friends_state.blocked_users {
        if !b.user_id.is_empty() {
            state.online_user_ids.remove(&b.user_id);
        }
        if let Some(ref u) = b.user
            && !u.id.is_empty()
        {
            state.online_user_ids.remove(&u.id);
            merge_user_into_state(state, u.clone());
        }
    }
    for u in &friends_state.friends {
        if !u.id.is_empty() {
            match u.is_online {
                Some(true) => {
                    state.online_user_ids.insert(u.id.clone());
                }
                Some(false) => {
                    state.online_user_ids.remove(&u.id);
                }
                None => {}
            }
            merge_user_into_state(state, u.clone());
        }
    }
    for req in &friends_state.incoming_requests {
        if let Some(ref u) = req.from_user
            && !u.id.is_empty()
        {
            merge_user_into_state(state, u.clone());
        }
    }
    for req in &friends_state.outgoing_requests {
        if let Some(ref u) = req.to_user
            && !u.id.is_empty()
        {
            merge_user_into_state(state, u.clone());
        }
    }
    state.friends_state = friends_state;
    refresh_dm_channel_titles(state);
}

fn apply_incoming_friend_request_to_app(state: &mut AppState, req: FriendRequestItem) {
    let from_id = req
        .from_user
        .as_ref()
        .map(|u| u.id.clone())
        .unwrap_or_default();
    if !from_id.is_empty() && state.friends_state.is_friend(&from_id) {
        return;
    }
    if let Some(ref u) = req.from_user
        && !u.id.is_empty()
    {
        merge_user_into_state(state, u.clone());
    }
    state.friends_state.incoming_requests.retain(|existing| {
        existing.id != req.id
            && (from_id.is_empty()
                || existing.from_user.as_ref().map(|u| u.id.as_str()) != Some(from_id.as_str()))
    });
    state.friends_state.incoming_requests.push(req);
}

fn merge_partial_user(existing: &NexusUser, mut incoming: NexusUser) -> NexusUser {
    if incoming.username.trim().is_empty() && !existing.username.trim().is_empty() {
        incoming.username = existing.username.clone();
    }
    if incoming.display_name.trim().is_empty() && !existing.display_name.trim().is_empty() {
        incoming.display_name = existing.display_name.clone();
    }
    if incoming.avatar.trim().is_empty() && !existing.avatar.trim().is_empty() {
        incoming.avatar = existing.avatar.clone();
    }
    if incoming.role.trim().is_empty() && !existing.role.trim().is_empty() {
        incoming.role = existing.role.clone();
    }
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
    if incoming.muted_channel_ids.is_empty() && !existing.muted_channel_ids.is_empty() {
        incoming.muted_channel_ids = existing.muted_channel_ids.clone();
    }
    if incoming.hide_notification_preview.is_none() {
        incoming.hide_notification_preview = existing.hide_notification_preview;
    }
    incoming
}

fn own_read_timestamp(state: &AppState, canon: &str) -> i64 {
    let Some(ref me) = state.current_user_id else {
        return 0;
    };
    state
        .read_receipts
        .get(canon)
        .and_then(|m| m.get(me).copied())
        .unwrap_or(0)
}

fn message_mentions_user(msg: &NexusMessage, me_id: &str) -> bool {
    msg.mentions.as_ref().is_some_and(|ms| {
        ms.iter()
            .any(|m| m == me_id || m == "all" || m == "everyone")
    })
}

fn advance_own_read_cursor(
    state: &mut AppState,
    canon: &str,
    timestamp_ms: i64,
    message_id: Option<&str>,
) -> Option<i64> {
    if timestamp_ms <= 0 {
        return None;
    }
    let me = state.current_user_id.clone()?;
    let clean_msg_id = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("tmp_"));
    let entry = state.read_receipts.entry(canon.to_string()).or_default();
    let prev_ts = entry.get(&me).copied().unwrap_or(0);
    let effective_ts = prev_ts.max(timestamp_ms);
    entry.insert(me, effective_ts);
    if timestamp_ms > prev_ts {
        if let Some(mid) = clean_msg_id {
            state
                .last_read_message_ids
                .insert(canon.to_string(), mid.to_string());
        }
        Some(effective_ts)
    } else if timestamp_ms == prev_ts {
        if let Some(mid) = clean_msg_id {
            state
                .last_read_message_ids
                .entry(canon.to_string())
                .or_insert_with(|| mid.to_string());
        }
        None
    } else {
        None
    }
}

fn reconcile_unread_for_own_read_cursor(state: &mut AppState, canon: &str, read_ts: i64) {
    let is_active = state.active_channel_id.as_deref() == Some(canon);
    if is_active {
        state.unread_counts.insert(canon.to_string(), 0);
        state.unread_mentions.remove(canon);
    } else if let Some(ref me_id) = state.current_user_id {
        let list = state
            .messages_by_channel
            .get(canon)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let unread_msgs: Vec<&NexusMessage> = list
            .iter()
            .filter(|m| m.user_id != *me_id && !m.id.starts_with("tmp_") && m.timestamp > read_ts)
            .collect();
        let remaining = unread_msgs.len() as u32;
        let cur_unread = state.unread_counts.get(canon).copied().unwrap_or(0);
        if remaining == 0 {
            state.unread_counts.insert(canon.to_string(), 0);
            state.unread_mentions.remove(canon);
        } else if cur_unread > 0 {
            state
                .unread_counts
                .insert(canon.to_string(), cur_unread.min(remaining));
            let unread_ids: HashSet<&str> = unread_msgs.iter().map(|m| m.id.as_str()).collect();
            if let Some(cur_mentions) = state.unread_mentions.get_mut(canon) {
                cur_mentions.retain(|id| unread_ids.contains(id.as_str()));
                if cur_mentions.is_empty() {
                    state.unread_mentions.remove(canon);
                }
            }
        }
        if !state.last_read_message_ids.contains_key(canon)
            && let Some(last_read_msg) = list
                .iter()
                .rev()
                .find(|m| !m.id.starts_with("tmp_") && m.timestamp <= read_ts)
        {
            state
                .last_read_message_ids
                .insert(canon.to_string(), last_read_msg.id.clone());
        }
    }
}

fn merge_message_into_state(
    state: &mut AppState,
    incoming: NexusMessage,
    effects: &mut Vec<CoreEffect>,
    count_unread: bool,
) {
    merge_message_into_state_opts(state, incoming, effects, count_unread, true);
}

fn merge_message_into_state_opts(
    state: &mut AppState,
    mut incoming: NexusMessage,
    effects: &mut Vec<CoreEffect>,
    count_unread: bool,
    persist_to_store: bool,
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
        // Monotonic view_once & view_once_consumed preservation!
        let prev = &list[idx];
        let is_vo = prev.is_view_once() || incoming.is_view_once();
        if is_vo {
            incoming.view_once = Some(true);
        }
        if prev.view_once_consumed.unwrap_or(false) {
            incoming = incoming.scrub_consumed_view_once(prev.view_once_consumed_by.clone());
        } else if is_vo {
            incoming.decrypted_text = None;
            incoming.e2ee_att_meta = None;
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
        if incoming.is_view_once() {
            incoming.view_once = Some(true);
            incoming.decrypted_text = None;
            incoming.e2ee_att_meta = None;
        }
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

    // Update unread/mention counters and advance read cursor accurately
    let is_from_me = state.current_user_id.as_deref() == Some(incoming.user_id.as_str());
    let is_temp = incoming.id.starts_with("tmp_");
    let my_read_ts = own_read_timestamp(state, &canon);
    let already_read = my_read_ts > 0 && incoming.timestamp <= my_read_ts;

    if count_unread && is_brand_new && !is_from_me && !is_active && !already_read && !is_temp {
        *state.unread_counts.entry(canon.clone()).or_insert(0) += 1;
        if let Some(ref me_id) = state.current_user_id
            && message_mentions_user(&incoming, me_id)
        {
            let entry = state.unread_mentions.entry(canon.clone()).or_default();
            if !entry.contains(&incoming.id) {
                entry.push(incoming.id.clone());
            }
        }
    } else if count_unread && is_active && !is_temp {
        state.unread_counts.insert(canon.clone(), 0);
        state.unread_mentions.remove(&canon);
        if let Some(effective_ts) =
            advance_own_read_cursor(state, &canon, incoming.timestamp, Some(&incoming.id))
            && let Some(ref me_id) = state.current_user_id
        {
            effects.push(CoreEffect::PersistReadReceipt {
                channel_id: canon.clone(),
                user_id: me_id.clone(),
                timestamp_ms: effective_ts,
            });
            if !is_from_me {
                effects.push(CoreEffect::SendReadReceipt {
                    channel_id: canon.clone(),
                    timestamp_ms: effective_ts,
                });
            }
        }
    } else if is_from_me
        && !is_temp
        && let Some(effective_ts) =
            advance_own_read_cursor(state, &canon, incoming.timestamp, Some(&incoming.id))
        && let Some(ref me_id) = state.current_user_id
    {
        effects.push(CoreEffect::PersistReadReceipt {
            channel_id: canon,
            user_id: me_id.clone(),
            timestamp_ms: effective_ts,
        });
    }

    if persist_to_store {
        effects.push(CoreEffect::PersistMessage(Box::new(incoming)));
    }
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

    #[test]
    fn bootstrap_and_delta_sync_preserve_monotonic_read_cursor_and_ignore_stale_server_receipt() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            ..Default::default()
        };
        // Pre-hydrated account cursor from SQLite (`read up to 5000` in Bob DM)
        state
            .read_receipts
            .entry("dm:usr_bob_usr_me".into())
            .or_default()
            .insert("usr_me".into(), 5000);
        state
            .last_read_message_ids
            .insert("dm:usr_bob_usr_me".into(), "m_5".into());

        // Stale server receipt (2000) arrives in Bootstrap alongside old (<=5000) & new (6000) msgs
        let mut server_reads = HashMap::new();
        let mut ch_reads = HashMap::new();
        ch_reads.insert("usr_me".into(), 2000);
        server_reads.insert("dm:usr_me_usr_bob".into(), ch_reads);

        reduce(
            &mut state,
            CoreAction::Bootstrap(Box::new(InitialDataResponse {
                channels: vec![NexusChannel {
                    id: "general".into(),
                    name: "Основной".into(),
                    kind: "text".into(),
                    ..Default::default()
                }],
                read_receipts: server_reads,
                messages: vec![
                    NexusMessage {
                        id: "m_4".into(),
                        channel_id: "dm:usr_bob_usr_me".into(),
                        user_id: "usr_bob".into(),
                        text: "Old already read".into(),
                        timestamp: 4000,
                        ..Default::default()
                    },
                    NexusMessage {
                        id: "m_6".into(),
                        channel_id: "dm:usr_bob_usr_me".into(),
                        user_id: "usr_bob".into(),
                        text: "New after close @usr_me".into(),
                        mentions: Some(vec!["usr_me".into()]),
                        timestamp: 6000,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })),
        );
        reduce(&mut state, CoreAction::FinalizeBootstrapReadState);

        assert_eq!(state.read_receipts["dm:usr_bob_usr_me"]["usr_me"], 5000);
        assert_eq!(
            state
                .last_read_message_ids
                .get("dm:usr_bob_usr_me")
                .map(String::as_str),
            Some("m_5")
        );
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&1));
        assert_eq!(
            state.unread_mentions.get("dm:usr_bob_usr_me"),
            Some(&vec!["m_6".to_string()])
        );

        // Background sync delivers BOTH another-device read receipt up to 6000 AND old replayed msg 3500
        let mut sync_reads = HashMap::new();
        let mut sync_bob_reads = HashMap::new();
        sync_bob_reads.insert("usr_me".into(), 6000);
        sync_reads.insert("dm:usr_bob_usr_me".into(), sync_bob_reads);

        reduce(
            &mut state,
            CoreAction::ApplyBackgroundSync(BackgroundSyncPayload {
                server_time: 7000,
                read_receipts: sync_reads,
                messages: vec![NexusMessage {
                    id: "m_3".into(),
                    channel_id: "dm:usr_bob_usr_me".into(),
                    user_id: "usr_bob".into(),
                    text: "Replayed older message".into(),
                    timestamp: 3500,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        );
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&0));
        assert!(!state.unread_mentions.contains_key("dm:usr_bob_usr_me"));
    }

    #[test]
    fn first_bootstrap_without_cursor_does_not_mark_old_history_or_own_messages_unread() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            ..Default::default()
        };
        reduce(
            &mut state,
            CoreAction::Bootstrap(Box::new(InitialDataResponse {
                channels: vec![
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
                ],
                messages: vec![
                    NexusMessage {
                        id: "old_1".into(),
                        channel_id: "dev".into(),
                        user_id: "usr_peer".into(),
                        text: "Old peer history".into(),
                        mentions: Some(vec!["all".into()]),
                        timestamp: 1000,
                        ..Default::default()
                    },
                    NexusMessage {
                        id: "own_2".into(),
                        channel_id: "dev".into(),
                        user_id: "usr_me".into(),
                        text: "My old reply".into(),
                        timestamp: 2000,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })),
        );
        let effs = reduce(&mut state, CoreAction::FinalizeBootstrapReadState);
        assert_eq!(state.unread_counts.get("dev"), Some(&0));
        assert!(!state.unread_mentions.contains_key("dev"));
        assert_eq!(state.read_receipts["dev"]["usr_me"], 2000);
        // Never send unsolicited server read receipts during baseline hydration
        assert!(
            !effs
                .iter()
                .any(|e| matches!(e, CoreEffect::SendReadReceipt { .. }))
        );

        // Own live/sync message never counts unread; subsequent peer message > 2000 DOES count unread
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "own_3".into(),
                channel_id: "dev".into(),
                user_id: "usr_me".into(),
                text: "Another own msg".into(),
                timestamp: 2500,
                ..Default::default()
            }),
        );
        assert_eq!(state.unread_counts.get("dev"), Some(&0));

        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "new_4".into(),
                channel_id: "dev".into(),
                user_id: "usr_peer".into(),
                text: "Fresh unread msg".into(),
                timestamp: 3000,
                ..Default::default()
            }),
        );
        assert_eq!(state.unread_counts.get("dev"), Some(&1));
    }

    #[test]
    fn active_channel_incoming_message_and_own_read_receipt_update_cursors_and_unreads() {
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
                    name: "Алиса".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Incoming message while viewing active channel advances cursor and sends read receipt
        let active_effs = reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "gen_1".into(),
                channel_id: "general".into(),
                user_id: "usr_alice".into(),
                text: "Live in active channel".into(),
                timestamp: 1500,
                ..Default::default()
            }),
        );
        assert_eq!(state.read_receipts["general"]["usr_me"], 1500);
        assert_eq!(
            state
                .last_read_message_ids
                .get("general")
                .map(String::as_str),
            Some("gen_1")
        );
        assert!(active_effs.iter().any(|e| matches!(
            e,
            CoreEffect::SendReadReceipt {
                channel_id,
                timestamp_ms: 1500
            } if channel_id == "general"
        )));

        // Message in inactive DM increments unread; UpdateReadReceipt from other device clears it
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "dm_1".into(),
                channel_id: "dm:usr_alice_usr_me".into(),
                user_id: "usr_alice".into(),
                text: "Ping @usr_me".into(),
                mentions: Some(vec!["usr_me".into()]),
                timestamp: 2000,
                ..Default::default()
            }),
        );
        assert_eq!(state.unread_counts.get("dm:usr_alice_usr_me"), Some(&1));

        reduce(
            &mut state,
            CoreAction::UpdateReadReceipt {
                channel_id: "dm:usr_me_usr_alice".into(),
                user_id: "usr_me".into(),
                timestamp_ms: 2000,
            },
        );
        assert_eq!(state.unread_counts.get("dm:usr_alice_usr_me"), Some(&0));
        assert!(!state.unread_mentions.contains_key("dm:usr_alice_usr_me"));
    }

    #[test]
    fn friends_state_dedup_sync_and_status_transitions() {
        let mut state = AppState::default();
        reduce(
            &mut state,
            CoreAction::Bootstrap(Box::new(InitialDataResponse {
                user: Some(NexusUser {
                    id: "usr_me".into(),
                    username: "me".into(),
                    display_name: "Me".into(),
                    ..Default::default()
                }),
                friends_state: Some(FriendsState {
                    friends: vec![NexusUser {
                        id: "usr_bob".into(),
                        username: "bob".into(),
                        display_name: "Bob".into(),
                        ..Default::default()
                    }],
                    incoming_requests: Vec::new(),
                    outgoing_requests: vec![FriendRequestItem {
                        id: "req_out_1".into(),
                        to_user: Some(NexusUser {
                            id: "usr_dan".into(),
                            username: "dan".into(),
                            display_name: "Dan".into(),
                            ..Default::default()
                        }),
                        created_at: 100,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            })),
        );
        assert_eq!(state.friendship_status("usr_bob"), FriendshipStatus::Friend);
        assert_eq!(
            state.friendship_status("usr_dan"),
            FriendshipStatus::OutgoingRequest {
                request_id: "req_out_1".into()
            }
        );

        // Incoming friend request deduplicates by request ID and sender ID
        reduce(
            &mut state,
            CoreAction::ApplyIncomingFriendRequest(FriendRequestItem {
                id: "req_in_1".into(),
                from_user: Some(NexusUser {
                    id: "usr_eva".into(),
                    username: "eva".into(),
                    display_name: "Eva".into(),
                    ..Default::default()
                }),
                created_at: 200,
                ..Default::default()
            }),
        );
        reduce(
            &mut state,
            CoreAction::ApplyIncomingFriendRequest(FriendRequestItem {
                id: "req_in_2".into(),
                from_user: Some(NexusUser {
                    id: "usr_eva".into(),
                    username: "eva".into(),
                    display_name: "Eva Updated".into(),
                    ..Default::default()
                }),
                created_at: 300,
                ..Default::default()
            }),
        );
        assert_eq!(state.friends_state.incoming_requests.len(), 1);
        assert_eq!(
            state.friendship_status("usr_eva"),
            FriendshipStatus::IncomingRequest {
                request_id: "req_in_2".into()
            }
        );
        // Existing friend incoming request is ignored
        reduce(
            &mut state,
            CoreAction::ApplyIncomingFriendRequest(FriendRequestItem {
                id: "req_dup_friend".into(),
                from_user: Some(NexusUser {
                    id: "usr_bob".into(),
                    username: "bob".into(),
                    ..Default::default()
                }),
                created_at: 400,
                ..Default::default()
            }),
        );
        assert_eq!(state.friends_state.incoming_requests.len(), 1);

        // Background sync updates incoming_requests while preserving existing friends
        reduce(
            &mut state,
            CoreAction::ApplyBackgroundSync(BackgroundSyncPayload {
                server_time: 500,
                incoming_requests: Some(Vec::new()),
                ..Default::default()
            }),
        );
        assert_eq!(state.friendship_status("usr_eva"), FriendshipStatus::None);
        assert_eq!(state.friendship_status("usr_bob"), FriendshipStatus::Friend);
    }

    #[test]
    fn apply_message_edited_scans_channels_updates_pins_and_redacts_e2ee_pin() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            ..Default::default()
        };
        let dm_ch = "dm:usr_bob_usr_me".to_string();
        let plain_msg = NexusMessage {
            id: "msg_plain".into(),
            channel_id: "general".into(),
            user_id: "usr_me".into(),
            text: "Старый текст".into(),
            timestamp: 100,
            ..Default::default()
        };
        let e2ee_msg = NexusMessage {
            id: "msg_e2ee".into(),
            channel_id: dm_ch.clone(),
            user_id: "usr_me".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            decrypted_text: Some("Секрет 1".into()),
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
        state
            .messages_by_channel
            .insert("general".into(), vec![plain_msg]);
        state
            .messages_by_channel
            .insert(dm_ch.clone(), vec![e2ee_msg]);
        state.pinned_messages.insert(
            "general".into(),
            vec![PinnedMessageRecord {
                id: "msg_plain".into(),
                channel_id: "general".into(),
                author_name: "Me".into(),
                preview_text: "Старый текст".into(),
                timestamp: 100,
                pinned_at: None,
            }],
        );
        state.pinned_messages.insert(
            dm_ch.clone(),
            vec![PinnedMessageRecord {
                id: "msg_e2ee".into(),
                channel_id: dm_ch.clone(),
                author_name: "Me".into(),
                preview_text: "🔒 Зашифрованное сообщение".into(),
                timestamp: 200,
                pinned_at: None,
            }],
        );

        // Plain edit with empty channelId falls back to scanning channels and updates pin preview.
        reduce(
            &mut state,
            CoreAction::ApplyMessageEdited {
                channel_id: String::new(),
                message_id: "msg_plain".into(),
                edited_text: "Новый открытый текст".into(),
                edited_at: 150,
                e2ee: None,
                decrypted_text: None,
                e2ee_att_meta: None,
                attachments: None,
            },
        );
        assert_eq!(
            state.messages_by_channel["general"][0].display_text(),
            "Новый открытый текст"
        );
        assert_eq!(
            state.pinned_messages["general"][0].preview_text,
            "Новый открытый текст"
        );

        // E2EE edit updates ciphertext + RAM plaintext while keeping pin preview redacted!
        let new_env = E2eeEnvelope {
            alg: "P256-AES256GCM".into(),
            iv: "iv2".into(),
            ct: "ct2".into(),
            sender_pub: None,
            recipient_pub: None,
            envelopes: None,
        };
        reduce(
            &mut state,
            CoreAction::ApplyMessageEdited {
                channel_id: String::new(),
                message_id: "msg_e2ee".into(),
                edited_text: "🔒 Зашифрованное сообщение (E2EE)".into(),
                edited_at: 250,
                e2ee: Some(new_env.clone()),
                decrypted_text: Some("Секрет 2".into()),
                e2ee_att_meta: None,
                attachments: None,
            },
        );
        let dm_updated = &state.messages_by_channel[&dm_ch][0];
        assert_eq!(dm_updated.display_text(), "Секрет 2");
        assert_eq!(dm_updated.e2ee.as_ref(), Some(&new_env));
        assert_eq!(
            state.pinned_messages[&dm_ch][0].preview_text,
            "🔒 Зашифрованное сообщение"
        );
    }

    #[test]
    fn delete_message_and_retry_outbox_clean_pins_mentions_and_reset_status() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            ..Default::default()
        };
        state.messages_by_channel.insert(
            "general".into(),
            vec![
                NexusMessage {
                    id: "srv_1".into(),
                    channel_id: "general".into(),
                    user_id: "usr_me".into(),
                    text: "Удаляемое".into(),
                    timestamp: 10,
                    ..Default::default()
                },
                NexusMessage {
                    id: "tmp_fail".into(),
                    channel_id: "general".into(),
                    user_id: "usr_me".into(),
                    text: "Повторяемое".into(),
                    client_temp_id: Some("tmp_fail".into()),
                    delivery_state: Some(DeliveryState::Failed),
                    delivery_error: Some("503".into()),
                    timestamp: 20,
                    ..Default::default()
                },
            ],
        );
        state.pinned_messages.insert(
            "general".into(),
            vec![PinnedMessageRecord {
                id: "srv_1".into(),
                channel_id: "general".into(),
                author_name: "Me".into(),
                preview_text: "Удаляемое".into(),
                timestamp: 10,
                pinned_at: None,
            }],
        );
        state
            .unread_mentions
            .insert("general".into(), vec!["srv_1".into()]);
        state.outbox.push(OutboxItem {
            client_temp_id: "tmp_fail".into(),
            channel_id: "general".into(),
            text: "Повторяемое".into(),
            payload_json: "{}".into(),
            state: OutboxState::Failed,
            retry_count: 3,
            last_error: Some("503".into()),
            created_at: 20,
            updated_at: 25,
        });

        let retry_effs = reduce(
            &mut state,
            CoreAction::RetryOutboxMessage {
                client_temp_id: "tmp_fail".into(),
                channel_id: "general".into(),
                now_ms: 99,
            },
        );
        assert!(retry_effs.iter().any(|e| matches!(
            e,
            CoreEffect::ResetOutboxForRetry {
                client_temp_id,
                now_ms: 99
            } if client_temp_id == "tmp_fail"
        )));
        let retrying = state.messages_by_channel["general"]
            .iter()
            .find(|m| m.id == "tmp_fail")
            .unwrap();
        assert_eq!(retrying.delivery_state, Some(DeliveryState::Sending));
        assert_eq!(retrying.delivery_error, None);
        assert_eq!(state.outbox[0].state, OutboxState::Sending);
        assert_eq!(state.outbox[0].retry_count, 0);

        let del_effs = reduce(
            &mut state,
            CoreAction::DeleteMessage {
                channel_id: String::new(),
                message_id: "srv_1".into(),
            },
        );
        assert!(del_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::DeleteMessageFromStore { message_id } if message_id == "srv_1")));
        assert!(state.pinned_messages.is_empty());
        assert!(state.unread_mentions.is_empty());
        assert_eq!(state.messages_by_channel["general"].len(), 1);

        let del_tmp_effs = reduce(
            &mut state,
            CoreAction::DeleteMessage {
                channel_id: "general".into(),
                message_id: "tmp_fail".into(),
            },
        );
        assert!(del_tmp_effs
            .iter()
            .any(|e| matches!(e, CoreEffect::RemoveOutbox { client_temp_id } if client_temp_id == "tmp_fail")));
        assert!(state.outbox.is_empty());
        assert!(state.messages_by_channel["general"].is_empty());
    }

    #[test]
    fn bootstrap_and_partial_user_preserve_muted_channels_and_notification_privacy() {
        let mut state = AppState::default();
        let init = InitialDataResponse {
            user: Some(NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                muted_channel_ids: vec!["dm:usr_z_usr_a".into()],
                hide_notification_preview: Some(true),
                ..Default::default()
            }),
            muted_channel_ids: vec!["general".into(), "   ".into()],
            channels: vec![NexusChannel {
                id: "general".into(),
                name: "general".into(),
                kind: "text".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        reduce(&mut state, CoreAction::Bootstrap(Box::new(init)));

        assert!(state.hide_notification_preview);
        assert!(state.is_channel_muted("general"));
        assert!(state.is_channel_muted("dm:usr_a_usr_z"));
        assert!(state.is_channel_muted("dm:usr_z_usr_a"));
        assert!(!state.is_channel_muted("random"));

        // Partial user merge omitting muted_channel_ids and hide_notification_preview must keep them
        reduce(
            &mut state,
            CoreAction::MergePartialUser(NexusUser {
                id: "usr_a".into(),
                username: "alice".into(),
                display_name: "Alice New".into(),
                ..Default::default()
            }),
        );
        assert!(state.hide_notification_preview);
        let me = state.current_user.as_ref().expect("current_user");
        assert_eq!(me.display_name, "Alice New");
        assert_eq!(me.hide_notification_preview, Some(true));
        assert_eq!(me.muted_channel_ids, vec!["dm:usr_z_usr_a".to_string()]);
    }

    #[test]
    fn bootstrap_does_not_auto_select_first_channel_or_clear_its_unreads() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            ..Default::default()
        };
        state
            .read_receipts
            .entry("general".into())
            .or_default()
            .insert("usr_me".into(), 1_000);

        let bootstrap_effs = reduce(
            &mut state,
            CoreAction::Bootstrap(Box::new(InitialDataResponse {
                user: Some(NexusUser {
                    id: "usr_me".into(),
                    username: "me".into(),
                    ..Default::default()
                }),
                channels: vec![
                    NexusChannel {
                        id: "general".into(),
                        name: "Основной".into(),
                        kind: "text".into(),
                        ..Default::default()
                    },
                    NexusChannel {
                        id: "random".into(),
                        name: "Флуд".into(),
                        kind: "text".into(),
                        ..Default::default()
                    },
                ],
                messages: vec![NexusMessage {
                    id: "m_new".into(),
                    channel_id: "general".into(),
                    user_id: "usr_alice".into(),
                    text: "Unread in first channel".into(),
                    timestamp: 2_000,
                    ..Default::default()
                }],
                ..Default::default()
            })),
        );
        let finalize_effs = reduce(&mut state, CoreAction::FinalizeBootstrapReadState);

        assert_eq!(state.active_channel_id, None);
        assert_eq!(state.unread_counts.get("general"), Some(&1));
        assert_eq!(state.read_receipts["general"]["usr_me"], 1_000);
        assert!(
            !bootstrap_effs
                .iter()
                .chain(finalize_effs.iter())
                .any(|e| matches!(e, CoreEffect::SendReadReceipt { .. }))
        );
        assert!(!finalize_effs.iter().any(|e| matches!(
            e,
            CoreEffect::PersistReadReceipt {
                channel_id,
                timestamp_ms,
                ..
            } if channel_id == "general" && *timestamp_ms > 1_000
        )));

        let select_effs = reduce(
            &mut state,
            CoreAction::SetActiveChannel {
                channel_id: "general".into(),
                now_ms: 3_000,
            },
        );
        assert_eq!(state.active_channel_id.as_deref(), Some("general"));
        assert_eq!(state.unread_counts.get("general"), Some(&0));
        assert_eq!(state.read_receipts["general"]["usr_me"], 2_000);
        assert!(select_effs.iter().any(|e| matches!(
            e,
            CoreEffect::SendReadReceipt {
                channel_id,
                timestamp_ms: 2_000
            } if channel_id == "general"
        )));
    }

    #[test]
    fn selecting_empty_dm_does_not_bump_activity_or_raise_it_above_active_dms() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("dm:usr_alice_usr_me".into()),
            channels: vec![
                NexusChannel {
                    id: "dm:usr_alice_usr_me".into(),
                    name: "Алиса".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_bob_usr_me".into(),
                    name: "Боб".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_charlie_usr_me".into(),
                    name: "Чарли".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        state
            .last_activity_by_channel
            .insert("dm:usr_alice_usr_me".into(), 2_000);
        state
            .last_activity_by_channel
            .insert("dm:usr_bob_usr_me".into(), 1_000);

        let effs = reduce(
            &mut state,
            CoreAction::SetActiveChannel {
                channel_id: "dm:usr_charlie_usr_me".into(),
                now_ms: 999_999,
            },
        );

        assert!(effs.is_empty());
        assert!(
            !state
                .last_activity_by_channel
                .contains_key("dm:usr_charlie_usr_me")
        );
        let order: Vec<&str> = state
            .sorted_dm_channels()
            .into_iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "dm:usr_alice_usr_me",
                "dm:usr_bob_usr_me",
                "dm:usr_charlie_usr_me",
            ]
        );
    }

    #[test]
    fn dm_right_panel_online_filter_shows_only_accepted_unblocked_friends() {
        use crate::models::BlockedUserItem;
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            ..Default::default()
        };
        let me = NexusUser {
            id: "usr_me".into(),
            username: "me".into(),
            display_name: "Я".into(),
            ..Default::default()
        };
        let friend_online = NexusUser {
            id: "usr_friend_on".into(),
            username: "max".into(),
            display_name: "Максим".into(),
            is_online: Some(true),
            ..Default::default()
        };
        let friend_offline = NexusUser {
            id: "usr_friend_off".into(),
            username: "oleg".into(),
            display_name: "Олег".into(),
            is_online: Some(false),
            ..Default::default()
        };
        let server_stranger = NexusUser {
            id: "usr_srv_peer".into(),
            username: "peer".into(),
            display_name: "Участник Сервера".into(),
            is_online: Some(true),
            ..Default::default()
        };
        let blocked_user = NexusUser {
            id: "usr_blocked".into(),
            username: "troll".into(),
            display_name: "Тролль".into(),
            is_online: Some(true),
            ..Default::default()
        };

        for u in [
            &me,
            &friend_online,
            &friend_offline,
            &server_stranger,
            &blocked_user,
        ] {
            state.users.insert(u.id.clone(), u.clone());
        }
        // Even if online_user_ids contains self + server_stranger + blocked_user + friend_online:
        state.online_user_ids = [
            "usr_me".to_string(),
            "usr_friend_on".to_string(),
            "usr_srv_peer".to_string(),
            "usr_blocked".to_string(),
        ]
        .into_iter()
        .collect();

        reduce(
            &mut state,
            CoreAction::ApplyFriendsState(FriendsState {
                friends: vec![
                    friend_online.clone(),
                    friend_offline.clone(),
                    blocked_user.clone(),
                ],
                incoming_requests: vec![],
                outgoing_requests: vec![],
                blocked_users: vec![BlockedUserItem {
                    user_id: "usr_blocked".into(),
                    user: Some(blocked_user),
                    created_at: 1_000,
                }],
            }),
        );

        let dm_online = state.online_friends_for_dm_panel();
        let dm_online_ids: Vec<&str> = dm_online.iter().map(|u| u.id.as_str()).collect();
        assert_eq!(
            dm_online_ids,
            vec!["usr_friend_on"],
            "DM right panel must show strictly accepted, non-blocked online friends"
        );
    }

    #[test]
    fn dm_privacy_and_user_blocks_enforce_friends_only_shared_servers_and_blocks() {
        use crate::models::BlockedUserItem;
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            servers: vec![NexusServer {
                id: "srv_1".into(),
                name: "Astra".into(),
                owner_id: "usr_me".into(),
                members: vec![
                    ServerMember {
                        server_id: "srv_1".into(),
                        user_id: "usr_me".into(),
                        ..Default::default()
                    },
                    ServerMember {
                        server_id: "srv_1".into(),
                        user_id: "usr_srv_mate".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        // 1. FriendsOnly user: non-friend (even on same server) rejected; friend allowed
        state.users.insert(
            "usr_strict".into(),
            NexusUser {
                id: "usr_strict".into(),
                username: "strict".into(),
                dm_privacy: DmPrivacy::FriendsOnly,
                ..Default::default()
            },
        );
        assert!(state.evaluate_dm_with_peer("usr_strict", false).is_err());
        assert!(state.evaluate_dm_with_peer("usr_strict", true).is_err());

        // 2. FriendsAndServers user: shared-server member allowed; total stranger rejected
        state.users.insert(
            "usr_srv_mate".into(),
            NexusUser {
                id: "usr_srv_mate".into(),
                username: "mate".into(),
                dm_privacy: DmPrivacy::FriendsAndServers,
                ..Default::default()
            },
        );
        state.users.insert(
            "usr_outsider".into(),
            NexusUser {
                id: "usr_outsider".into(),
                username: "outsider".into(),
                dm_privacy: DmPrivacy::FriendsAndServers,
                ..Default::default()
            },
        );
        assert!(state.evaluate_dm_with_peer("usr_srv_mate", false).is_ok());
        assert!(state.evaluate_dm_with_peer("usr_srv_mate", true).is_ok());
        assert!(state.evaluate_dm_with_peer("usr_outsider", false).is_err());

        // 3. Everyone user: allowed unless blocked
        state.users.insert(
            "usr_open".into(),
            NexusUser {
                id: "usr_open".into(),
                username: "open".into(),
                dm_privacy: DmPrivacy::Everyone,
                ..Default::default()
            },
        );
        assert!(state.evaluate_dm_with_peer("usr_open", false).is_ok());

        // 4. Blocking usr_open immediately blocks DMs and calls
        state.friends_state.blocked_users.push(BlockedUserItem {
            user_id: "usr_open".into(),
            user: None,
            created_at: 2_000,
        });
        assert!(state.evaluate_dm_with_peer("usr_open", false).is_err());
        assert!(state.evaluate_dm_with_peer("usr_open", true).is_err());
        assert!(
            evaluate_dm_privacy_and_blocks(
                false,
                true,
                DmPrivacy::Everyone,
                true,
                true,
                true,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn dm_channel_titles_never_expose_raw_usr_ids_and_heal_on_profile_load() {
        let mut state = AppState {
            current_user_id: Some("usr_100_aa".into()),
            channels: vec![NexusChannel {
                id: "dm:usr_100_aa_usr_200_bb".into(),
                name: "usr_200_bb".into(),
                kind: "dm".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            state.resolve_dm_channel_title(&state.channels[0]),
            "Собеседник"
        );
        assert_eq!(state.missing_dm_peer_ids(), vec!["usr_200_bb".to_string()]);

        reduce(
            &mut state,
            CoreAction::MergePartialUser(NexusUser {
                id: "usr_200_bb".into(),
                username: "artem".into(),
                display_name: "Артём".into(),
                ..Default::default()
            }),
        );
        assert_eq!(state.channels[0].name, "Артём");
        assert_eq!(state.resolve_dm_channel_title(&state.channels[0]), "Артём");
        assert!(state.missing_dm_peer_ids().is_empty());
    }

    #[test]
    fn favorite_gifs_wire_deserialization_url_canonicalization_and_reducer_dedup() {
        use crate::models::{
            canonicalize_gif_full_url, derive_favorite_gif_id, ensure_gif_preview_url,
        };

        let wire_json = serde_json::json!({
            "id": "AbCdEf123456",
            "gifId": "AbCdEf123456",
            "title": "cat dance",
            "url": "https://arlekin.com.ru:8443/uploads/gifcache/AbCdEf123456__cat-dance.gif?preview=1",
            "fullUrl": "/uploads/gifcache/AbCdEf123456__cat-dance.gif",
            "previewUrl": "/uploads/gifcache/AbCdEf123456__cat-dance.gif",
            "width": 498,
            "height": 280,
            "createdAt": 1_735_000_000_000_i64,
            "addedAt": 1_735_000_000_000_i64
        });
        let item: GifItem = serde_json::from_value(wire_json).expect("deserialize GifItemWire");
        assert_eq!(item.id, "AbCdEf123456");
        assert_eq!(item.url, "/uploads/gifcache/AbCdEf123456__cat-dance.gif");
        assert_eq!(
            item.lightweight_preview_url(),
            "/uploads/gifcache/AbCdEf123456__cat-dance.gif?preview=1"
        );
        assert_eq!(item.width, Some(498));
        assert_eq!(item.height, Some(280));

        assert_eq!(
            canonicalize_gif_full_url(
                "https://pampuganaramon.twilightparadox.com:8443/api/media/chunk?path=%2Fuploads%2Fgifcache%2FAbCdEf123456__cat-dance.gif&offset=0"
            ),
            "/uploads/gifcache/AbCdEf123456__cat-dance.gif"
        );
        assert_eq!(
            canonicalize_gif_full_url("https://media1.tenor.com/mAbCdEf12345/funny-cat.gif?item=1"),
            "/uploads/gifcache/mAbCdEf12345__funny-cat.gif"
        );
        assert_eq!(
            ensure_gif_preview_url("/uploads/custom_123.gif", None),
            "/uploads/custom_123.gif?preview=1"
        );
        assert_eq!(
            derive_favorite_gif_id("", "/uploads/gifcache/XyZ987654321__hello.gif"),
            "XyZ987654321"
        );

        let att = NexusAttachment {
            url: "https://31.57.13.130:8443/uploads/gifcache/AbCdEf123456__cat-dance.gif".into(),
            file_name: Some("cat-dance.gif".into()),
            file_type: Some("image/gif".into()),
            width: Some(498),
            height: Some(280),
            ..Default::default()
        };
        let from_chat = GifItem::from_chat_attachment(&att).expect("from chat attachment");
        assert_eq!(from_chat.id, "AbCdEf123456");
        assert_eq!(
            from_chat.url,
            "/uploads/gifcache/AbCdEf123456__cat-dance.gif"
        );
        assert_eq!(
            from_chat.lightweight_preview_url(),
            "/uploads/gifcache/AbCdEf123456__cat-dance.gif?preview=1"
        );

        let mut state = AppState::default();
        reduce(
            &mut state,
            CoreAction::SetFavoriteGifs(vec![item.clone(), from_chat]),
        );
        assert_eq!(state.favorite_gifs.len(), 1);
        assert!(state.is_gif_favorited(
            "https://arlekin.com.ru:8443/uploads/gifcache/AbCdEf123456__cat-dance.gif?preview=1"
        ));
        assert!(state.is_gif_favorited("/uploads/gifcache/abcdef123456__cat-dance.gif"));
        assert!(!state.is_gif_favorited("/uploads/gifcache/other__dog.gif"));
    }
}
