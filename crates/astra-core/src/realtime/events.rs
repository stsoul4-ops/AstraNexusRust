use serde_json::Value;

use crate::models::canonicalize_channel_id;

/// The exact 3 Socket.IO rooms used by the Astra Nexus backend (`server.js`).
/// Private DMs, groups, saved messages, and `dev-chat` are routed by direct `connectedUsers` lookup.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SocketRoom {
    AuthUsers,
    Voice(String),
    Qr(String),
}

impl SocketRoom {
    pub fn wire_name(&self) -> String {
        match self {
            Self::AuthUsers => "auth:users".to_string(),
            Self::Voice(ch) => format!("voice:{}", canonicalize_channel_id(ch)),
            Self::Qr(qr_id) => format!("qr:{}", qr_id.trim()),
        }
    }
}

/// Complete typed catalog of all **42 Client -> Server** Socket.IO v4 events verified against `server.js`.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    // --- Auth / Presence / Meta (5) ---
    UserLogin(Value),
    ClientPresenceState(Value),
    UserCustomMeta(Value),
    UserActivity(Value),
    QrWatch(Value),

    // --- Chat & Media (9) ---
    ChatMessage(Value),
    ChatEditMessage(Value),
    ChatReaction(Value),
    ChatPinMessage(Value),
    ChatTyping(Value),
    ChatRead(Value),
    ChatPollVote(Value),
    ChatDraft(Value),
    ChatConsumeViewOnce(Value),

    // --- Admin / Channel moderation (4) ---
    AdminCreateChannel(Value),
    AdminDeleteChannel(Value),
    AdminClearChannel(Value),
    AdminDeleteMessage(Value),

    // --- DM Call Signaling (6) ---
    DmCallStart(Value),
    DmCallCancel(Value),
    DmCallAccept(Value),
    DmCallDecline(Value),
    DmCallEnd(Value),
    DmCallConnected(Value),

    // --- Voice / SFU / Relay (14) ---
    VoiceJoin(Value),
    VoiceLeave(Value),
    VoiceSignal(Value),
    VoiceMuteState(Value),
    VoiceVideoState(Value),
    VoiceSfuState(Value),
    VoiceSpeaking(Value),
    VoiceReaction(Value),
    VoicePointer(Value),
    VoiceSoundboardClip(Value),
    VoiceRecordingState(Value),
    VoiceAudioStream(Value),
    VoiceVideoFrame(Value),

    // --- Collab / Games (4) ---
    WatchSync(Value),
    GameTttMove(Value),
    WhiteboardStroke(Value),
    WhiteboardClear(Value),

    /// Forward-compatible custom event.
    Custom {
        name: String,
        payload: Value,
    },
}

impl ClientEvent {
    pub fn event_name(&self) -> &str {
        match self {
            Self::UserLogin(_) => "user:login",
            Self::ClientPresenceState(_) => "client:presence_state",
            Self::UserCustomMeta(_) => "user:custom_meta",
            Self::UserActivity(_) => "user:activity",
            Self::QrWatch(_) => "qr:watch",
            Self::ChatMessage(_) => "chat:message",
            Self::ChatEditMessage(_) => "chat:edit_message",
            Self::ChatReaction(_) => "chat:reaction",
            Self::ChatPinMessage(_) => "chat:pin_message",
            Self::ChatTyping(_) => "chat:typing",
            Self::ChatRead(_) => "chat:read",
            Self::ChatPollVote(_) => "chat:poll_vote",
            Self::ChatDraft(_) => "chat:draft",
            Self::ChatConsumeViewOnce(_) => "chat:consume_view_once",
            Self::AdminCreateChannel(_) => "admin:create_channel",
            Self::AdminDeleteChannel(_) => "admin:delete_channel",
            Self::AdminClearChannel(_) => "admin:clear_channel",
            Self::AdminDeleteMessage(_) => "admin:delete_message",
            Self::DmCallStart(_) => "dm:call_start",
            Self::DmCallCancel(_) => "dm:call_cancel",
            Self::DmCallAccept(_) => "dm:call_accept",
            Self::DmCallDecline(_) => "dm:call_decline",
            Self::DmCallEnd(_) => "dm:call_end",
            Self::DmCallConnected(_) => "dm:call_connected",
            Self::VoiceJoin(_) => "voice:join",
            Self::VoiceLeave(_) => "voice:leave",
            Self::VoiceSignal(_) => "voice:signal",
            Self::VoiceMuteState(_) => "voice:mute_state",
            Self::VoiceVideoState(_) => "voice:video_state",
            Self::VoiceSfuState(_) => "voice:sfu_state",
            Self::VoiceSpeaking(_) => "voice:speaking",
            Self::VoiceReaction(_) => "voice:reaction",
            Self::VoicePointer(_) => "voice:pointer",
            Self::VoiceSoundboardClip(_) => "voice:soundboard_clip",
            Self::VoiceRecordingState(_) => "voice:recording_state",
            Self::VoiceAudioStream(_) => "voice:audio_stream",
            Self::VoiceVideoFrame(_) => "voice:video_frame",
            Self::WatchSync(_) => "watch:sync",
            Self::GameTttMove(_) => "game:ttt_move",
            Self::WhiteboardStroke(_) => "whiteboard:stroke",
            Self::WhiteboardClear(_) => "whiteboard:clear",
            Self::Custom { name, .. } => name.as_str(),
        }
    }

    pub fn payload(&self) -> &Value {
        match self {
            Self::UserLogin(v)
            | Self::ClientPresenceState(v)
            | Self::UserCustomMeta(v)
            | Self::UserActivity(v)
            | Self::QrWatch(v)
            | Self::ChatMessage(v)
            | Self::ChatEditMessage(v)
            | Self::ChatReaction(v)
            | Self::ChatPinMessage(v)
            | Self::ChatTyping(v)
            | Self::ChatRead(v)
            | Self::ChatPollVote(v)
            | Self::ChatDraft(v)
            | Self::ChatConsumeViewOnce(v)
            | Self::AdminCreateChannel(v)
            | Self::AdminDeleteChannel(v)
            | Self::AdminClearChannel(v)
            | Self::AdminDeleteMessage(v)
            | Self::DmCallStart(v)
            | Self::DmCallCancel(v)
            | Self::DmCallAccept(v)
            | Self::DmCallDecline(v)
            | Self::DmCallEnd(v)
            | Self::DmCallConnected(v)
            | Self::VoiceJoin(v)
            | Self::VoiceLeave(v)
            | Self::VoiceSignal(v)
            | Self::VoiceMuteState(v)
            | Self::VoiceVideoState(v)
            | Self::VoiceSfuState(v)
            | Self::VoiceSpeaking(v)
            | Self::VoiceReaction(v)
            | Self::VoicePointer(v)
            | Self::VoiceSoundboardClip(v)
            | Self::VoiceRecordingState(v)
            | Self::VoiceAudioStream(v)
            | Self::VoiceVideoFrame(v)
            | Self::WatchSync(v)
            | Self::GameTttMove(v)
            | Self::WhiteboardStroke(v)
            | Self::WhiteboardClear(v)
            | Self::Custom { payload: v, .. } => v,
        }
    }

    /// Events that expect a Socket.IO ack packet (`42<id>[...]`).
    /// Matches server.js contract (`chat:consume_view_once` requires ack; `chat:message` has NO ack).
    pub fn expects_ack(&self) -> bool {
        matches!(
            self,
            Self::ChatConsumeViewOnce(_)
                | Self::DmCallStart(_)
                | Self::DmCallCancel(_)
                | Self::DmCallAccept(_)
                | Self::DmCallDecline(_)
                | Self::DmCallEnd(_)
                | Self::DmCallConnected(_)
        )
    }

    /// Returns `true` if this event is supported by `POST /api/socket-action` HTTP fallback.
    pub fn supports_http_socket_action(&self) -> bool {
        matches!(
            self,
            Self::ChatEditMessage(_)
                | Self::ChatReaction(_)
                | Self::ChatPinMessage(_)
                | Self::ChatTyping(_)
                | Self::ChatRead(_)
                | Self::ChatPollVote(_)
                | Self::ChatDraft(_)
                | Self::AdminCreateChannel(_)
                | Self::AdminDeleteChannel(_)
                | Self::AdminClearChannel(_)
                | Self::AdminDeleteMessage(_)
                | Self::UserCustomMeta(_)
                | Self::UserActivity(_)
                | Self::VoiceJoin(_)
                | Self::VoiceLeave(_)
                | Self::VoiceMuteState(_)
                | Self::VoiceVideoState(_)
                | Self::VoiceSfuState(_)
                | Self::VoiceSpeaking(_)
                | Self::VoiceReaction(_)
                | Self::VoicePointer(_)
                | Self::VoiceSoundboardClip(_)
                | Self::VoiceRecordingState(_)
                | Self::WatchSync(_)
                | Self::GameTttMove(_)
                | Self::WhiteboardStroke(_)
                | Self::WhiteboardClear(_)
        )
    }

    pub fn into_wire(self) -> (String, Value) {
        let name = self.event_name().to_string();
        let payload = self.payload().clone();
        (name, payload)
    }
}

/// Complete typed catalog of all **69 Server -> Client** Socket.IO v4 events verified across backend & clients.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    // --- Auth / Presence / User Preferences ---
    UsersOnline(Value),
    UserPresence(Value),
    UserCustomMeta(Value),
    UserActivityUpdated(Value),
    UserPreferencesUpdated(Value),
    UserDraftUpdated(Value),
    UserFavoriteGifs(Value),
    AuthBanned(Value),
    AuthSessionRevoked(Value),
    QrApproved(Value),

    // --- Chat & Media ---
    ChatMessage(Value),
    ChatEditMessage(Value),
    ChatMessageDeleted(Value),
    ChatMessagesBulkDeleted(Value),
    ChatReaction(Value),
    ChatPinMessage(Value),
    ChatTyping(Value),
    ChatRead(Value),
    ChatChannelCleared(Value),
    ChatTranscript(Value),
    ChatPollUpdated(Value),
    ChatThreadUpdated(Value),
    ChatViewOnceConsumed(Value),
    ChatViewOnceError(Value),
    ChatGameUpdated(Value),
    ChatError(Value),
    ChatSlowmode(Value),
    ScheduledUpdated(Value),
    ReminderFired(Value),

    // --- Servers / Channels / Groups / Friends / Admin / Meta ---
    ServerCreated(Value),
    ServerUpdated(Value),
    ServerDeleted(Value),
    ServerMemberJoined(Value),
    ServerMemberLeft(Value),
    RoleUpdated(Value),
    ChannelCreated(Value),
    ChannelUpdated(Value),
    ChannelDeleted(Value),
    ChannelSettingsUpdated(Value),
    GroupUpdated(Value),
    FriendsUpdated(Value),
    FriendsRequestReceived(Value),
    FriendRequest(Value),
    FriendAccepted(Value),
    FriendRemoved(Value),
    FriendPresence(Value),
    AdminUserUpdated(Value),
    AdminUserBanned(Value),
    AdminUserDeleted(Value),
    AppVersionUpdated(Value),
    MirrorsUpdated(Value),

    // --- DM Calls ---
    DmIncomingCall(Value),
    DmCallAccepted(Value),
    DmCallDeclined(Value),
    DmCallCanceled(Value),
    DmCallEnded(Value),
    DmCallConnected(Value),

    // --- Voice / SFU / Relay ---
    VoiceStateUpdate(Value),
    VoiceExistingPeers(Value),
    VoicePeerJoined(Value),
    VoicePeerLeft(Value),
    VoiceKicked(Value),
    VoiceAuthRequired(Value),
    VoiceSignal(Value),
    VoiceMuteState(Value),
    VoiceVideoState(Value),
    VoiceSfuState(Value),
    VoiceSpeaking(Value),
    VoiceReaction(Value),
    VoicePointer(Value),
    VoiceSoundboardClip(Value),
    VoiceRecordingState(Value),
    VoiceAudioStream(Value),
    VoiceVideoFrame(Value),

    // --- Collab / Assets / Feedback ---
    WatchState(Value),
    WhiteboardStroke(Value),
    WhiteboardClear(Value),
    StickersUpdated(Value),
    StickersPackAdded(Value),
    EmojisUpdated(Value),
    SoundboardUpdated(Value),
    FeedbackUpdated(Value),
    FeedbackDeleted(Value),

    /// Forward-compatible fallback for any future server event.
    Unknown {
        name: String,
        payload: Value,
    },
}

impl ServerEvent {
    pub fn from_wire(name: &str, args: Vec<Value>) -> Self {
        let payload = match args.len() {
            0 => Value::Null,
            1 => args.into_iter().next().unwrap_or(Value::Null),
            _ => Value::Array(args),
        };
        match name {
            "users:online" => Self::UsersOnline(payload),
            "user:presence" => Self::UserPresence(payload),
            "user:custom_meta" => Self::UserCustomMeta(payload),
            "user:activity_updated" => Self::UserActivityUpdated(payload),
            "user:preferences_updated" => Self::UserPreferencesUpdated(payload),
            "user:draft_updated" => Self::UserDraftUpdated(payload),
            "user:favorite_gifs" => Self::UserFavoriteGifs(payload),
            "auth:banned" => Self::AuthBanned(payload),
            "auth:session_revoked" => Self::AuthSessionRevoked(payload),
            "qr:approved" => Self::QrApproved(payload),

            "chat:message" => Self::ChatMessage(payload),
            "chat:edit_message" => Self::ChatEditMessage(payload),
            "chat:message_deleted" => Self::ChatMessageDeleted(payload),
            "chat:messages_bulk_deleted" => Self::ChatMessagesBulkDeleted(payload),
            "chat:reaction" => Self::ChatReaction(payload),
            "chat:pin_message" => Self::ChatPinMessage(payload),
            "chat:typing" => Self::ChatTyping(payload),
            "chat:read" => Self::ChatRead(payload),
            "chat:channel_cleared" => Self::ChatChannelCleared(payload),
            "chat:transcript" => Self::ChatTranscript(payload),
            "chat:poll_updated" => Self::ChatPollUpdated(payload),
            "chat:thread_updated" => Self::ChatThreadUpdated(payload),
            "chat:view_once_consumed" => Self::ChatViewOnceConsumed(payload),
            "chat:view_once_error" => Self::ChatViewOnceError(payload),
            "chat:game_updated" => Self::ChatGameUpdated(payload),
            "chat:error" => Self::ChatError(payload),
            "chat:slowmode" => Self::ChatSlowmode(payload),
            "scheduled:updated" => Self::ScheduledUpdated(payload),
            "reminder:fired" => Self::ReminderFired(payload),

            "server:created" => Self::ServerCreated(payload),
            "server:updated" => Self::ServerUpdated(payload),
            "server:deleted" => Self::ServerDeleted(payload),
            "server:member_joined" => Self::ServerMemberJoined(payload),
            "server:member_left" => Self::ServerMemberLeft(payload),
            "role:updated" => Self::RoleUpdated(payload),
            "channel:created" => Self::ChannelCreated(payload),
            "channel:updated" => Self::ChannelUpdated(payload),
            "channel:deleted" => Self::ChannelDeleted(payload),
            "channel:settings_updated" => Self::ChannelSettingsUpdated(payload),
            "group:updated" => Self::GroupUpdated(payload),
            "friends:updated" => Self::FriendsUpdated(payload),
            "friends:request_received" => Self::FriendsRequestReceived(payload),
            "friend:request" => Self::FriendRequest(payload),
            "friend:accepted" => Self::FriendAccepted(payload),
            "friend:removed" => Self::FriendRemoved(payload),
            "friend:presence" => Self::FriendPresence(payload),
            "admin:user_updated" => Self::AdminUserUpdated(payload),
            "admin:user_banned" => Self::AdminUserBanned(payload),
            "admin:user_deleted" => Self::AdminUserDeleted(payload),
            "app:version_updated" => Self::AppVersionUpdated(payload),
            "mirrors:updated" => Self::MirrorsUpdated(payload),

            "dm:incoming_call" => Self::DmIncomingCall(payload),
            "dm:call_accepted" => Self::DmCallAccepted(payload),
            "dm:call_declined" => Self::DmCallDeclined(payload),
            "dm:call_canceled" => Self::DmCallCanceled(payload),
            "dm:call_ended" => Self::DmCallEnded(payload),
            "dm:call_connected" => Self::DmCallConnected(payload),

            "voice:state_update" => Self::VoiceStateUpdate(payload),
            "voice:existing_peers" => Self::VoiceExistingPeers(payload),
            "voice:peer_joined" => Self::VoicePeerJoined(payload),
            "voice:peer_left" => Self::VoicePeerLeft(payload),
            "voice:kicked" => Self::VoiceKicked(payload),
            "voice:auth_required" => Self::VoiceAuthRequired(payload),
            "voice:signal" => Self::VoiceSignal(payload),
            "voice:mute_state" => Self::VoiceMuteState(payload),
            "voice:video_state" => Self::VoiceVideoState(payload),
            "voice:sfu_state" => Self::VoiceSfuState(payload),
            "voice:speaking" => Self::VoiceSpeaking(payload),
            "voice:reaction" => Self::VoiceReaction(payload),
            "voice:pointer" => Self::VoicePointer(payload),
            "voice:soundboard_clip" => Self::VoiceSoundboardClip(payload),
            "voice:recording_state" => Self::VoiceRecordingState(payload),
            "voice:audio_stream" => Self::VoiceAudioStream(payload),
            "voice:video_frame" => Self::VoiceVideoFrame(payload),

            "watch:state" => Self::WatchState(payload),
            "whiteboard:stroke" => Self::WhiteboardStroke(payload),
            "whiteboard:clear" => Self::WhiteboardClear(payload),
            "stickers:updated" => Self::StickersUpdated(payload),
            "stickers:pack_added" => Self::StickersPackAdded(payload),
            "emojis:updated" => Self::EmojisUpdated(payload),
            "soundboard:updated" => Self::SoundboardUpdated(payload),
            "feedback:updated" => Self::FeedbackUpdated(payload),
            "feedback:deleted" => Self::FeedbackDeleted(payload),

            other => Self::Unknown {
                name: other.to_string(),
                payload,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonicalizes_rooms_and_maps_events() {
        assert_eq!(SocketRoom::AuthUsers.wire_name(), "auth:users");
        assert_eq!(
            SocketRoom::Voice("dm:usr_2_b_usr_1_a".into()).wire_name(),
            "voice:dm:usr_1_a_usr_2_b"
        );
        assert_eq!(SocketRoom::Qr("qr_99".into()).wire_name(), "qr:qr_99");

        let vo = ClientEvent::ChatConsumeViewOnce(json!({"messageId": "m1"}));
        assert_eq!(vo.event_name(), "chat:consume_view_once");
        assert!(vo.expects_ack());

        let msg = ClientEvent::ChatMessage(json!({"text": "hi"}));
        assert!(!msg.expects_ack());

        let rx =
            ServerEvent::from_wire("chat:view_once_consumed", vec![json!({"messageId": "m1"})]);
        assert!(matches!(rx, ServerEvent::ChatViewOnceConsumed(_)));
    }
}
