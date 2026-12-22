use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::time::{de_opt_utc_ts_ms, de_utc_ts_ms, de_utc_ts_ms_map, de_utc_ts_ms_nested_map};

use super::channel::{ChannelSettingsRecord, CloudDraftRecord, NexusChannel, PinnedMessageRecord};
use super::message::{E2eeEnvelope, NexusAttachment, NexusMessage, ReplyToInfo};
use super::server::NexusServer;
use super::user::{FriendRequestItem, FriendsState, NexusUser, UserCustomMeta};
use super::{de_null_default, first_non_empty, pick_non_empty_vec};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthLoginRequest {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_info: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "AuthResponseWire")]
pub struct AuthResponse {
    pub success: Option<bool>,
    pub token: Option<String>,
    pub user: Option<NexusUser>,
    #[serde(rename = "requires2FA")]
    pub requires_2fa: Option<bool>,
    pub temp_token: Option<String>,
    pub message: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthResponseWire {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<NexusUser>,
    #[serde(default, rename = "requires2FA")]
    requires_2fa: Option<bool>,
    #[serde(default, rename = "requires2fa")]
    requires_2fa_lower: Option<bool>,
    #[serde(default)]
    temp_token: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl From<AuthResponseWire> for AuthResponse {
    fn from(w: AuthResponseWire) -> Self {
        Self {
            success: w.success,
            token: w.token,
            user: w.user,
            requires_2fa: w.requires_2fa.or(w.requires_2fa_lower),
            temp_token: w.temp_token,
            message: w.message,
            error: w.error,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySessionResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub success: bool,
    #[serde(default)]
    pub user: Option<NexusUser>,
    #[serde(default)]
    pub banned: Option<bool>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "QrInitResponseWire")]
pub struct QrInitResponse {
    pub qr_id: String,
    pub secret: String,
    pub payload: String,
    pub expires_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QrInitResponseWire {
    #[serde(default)]
    qr_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    qr_token: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    payload: Option<String>,
    #[serde(default)]
    qr_payload: Option<String>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    expires_at: Option<i64>,
}

impl From<QrInitResponseWire> for QrInitResponse {
    fn from(w: QrInitResponseWire) -> Self {
        let qr_token_payload = w.qr_token.clone();
        Self {
            qr_id: first_non_empty([w.qr_id, w.id, w.token, w.qr_token]),
            secret: first_non_empty([w.secret, w.code]),
            payload: first_non_empty([w.payload, w.qr_payload, qr_token_payload]),
            expires_at: w.expires_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QrPollStatus {
    Pending,
    Approved,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrPollResponse {
    pub status: QrPollStatus,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub user: Option<NexusUser>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagesPage {
    #[serde(default, deserialize_with = "de_null_default")]
    pub messages: Vec<NexusMessage>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "InitialDataResponseWire")]
pub struct InitialDataResponse {
    pub server_name: Option<String>,
    pub servers: Vec<NexusServer>,
    pub user: Option<NexusUser>,
    pub channels: Vec<NexusChannel>,
    pub messages: Vec<NexusMessage>,
    pub last_message_at_by_channel: HashMap<String, i64>,
    pub users: Vec<NexusUser>,
    pub online_users: Vec<NexusUser>,
    pub voice_states: HashMap<String, Vec<NexusUser>>,
    pub user_meta: HashMap<String, UserCustomMeta>,
    pub channel_settings: HashMap<String, ChannelSettingsRecord>,
    pub pinned_messages: HashMap<String, Vec<PinnedMessageRecord>>,
    pub drafts: HashMap<String, CloudDraftRecord>,
    pub pinned_channel_ids: Vec<String>,
    pub muted_channel_ids: Vec<String>,
    pub archived_channel_ids: Vec<String>,
    pub friends_state: Option<FriendsState>,
    pub favorite_gifs: Vec<GifItem>,
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    pub server_time: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitialDataResponseWire {
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    servers: Vec<NexusServer>,
    #[serde(default)]
    user: Option<NexusUser>,
    #[serde(default, deserialize_with = "de_null_default")]
    channels: Vec<NexusChannel>,
    #[serde(default, deserialize_with = "de_null_default")]
    messages: Vec<NexusMessage>,
    #[serde(default, deserialize_with = "de_utc_ts_ms_map")]
    last_message_at_by_channel: HashMap<String, i64>,
    #[serde(default, deserialize_with = "de_null_default")]
    users: Vec<NexusUser>,
    #[serde(default, deserialize_with = "de_null_default")]
    online_users: Vec<NexusUser>,
    #[serde(default, deserialize_with = "de_null_default")]
    voice_states: HashMap<String, Vec<NexusUser>>,
    #[serde(default, deserialize_with = "de_null_default")]
    user_meta: HashMap<String, UserCustomMeta>,
    #[serde(default, deserialize_with = "de_null_default")]
    channel_settings: HashMap<String, ChannelSettingsRecord>,
    #[serde(default, deserialize_with = "de_null_default")]
    pinned_messages: HashMap<String, Vec<PinnedMessageRecord>>,
    #[serde(default, deserialize_with = "de_null_default")]
    pins: HashMap<String, Vec<PinnedMessageRecord>>,
    #[serde(default, deserialize_with = "de_null_default")]
    drafts: HashMap<String, CloudDraftRecord>,
    #[serde(default, deserialize_with = "de_null_default")]
    pinned_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    muted_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    archived_channel_ids: Vec<String>,
    #[serde(default)]
    friends_state: Option<FriendsState>,
    #[serde(default, deserialize_with = "de_null_default")]
    favorite_gifs: Vec<GifItem>,
    #[serde(default, deserialize_with = "de_utc_ts_ms_nested_map")]
    read_receipts: HashMap<String, HashMap<String, i64>>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    server_time: Option<i64>,
}

impl From<InitialDataResponseWire> for InitialDataResponse {
    fn from(w: InitialDataResponseWire) -> Self {
        let pinned_messages = if !w.pinned_messages.is_empty() {
            w.pinned_messages
        } else {
            w.pins
        };
        Self {
            server_name: w.server_name,
            servers: w.servers,
            user: w.user,
            channels: w.channels,
            messages: w.messages,
            last_message_at_by_channel: w.last_message_at_by_channel,
            users: w.users,
            online_users: w.online_users,
            voice_states: w.voice_states,
            user_meta: w.user_meta,
            channel_settings: w.channel_settings,
            pinned_messages,
            drafts: w.drafts,
            pinned_channel_ids: w.pinned_channel_ids,
            muted_channel_ids: w.muted_channel_ids,
            archived_channel_ids: w.archived_channel_ids,
            friends_state: w.friends_state,
            favorite_gifs: normalize_and_dedup_favorite_gifs(w.favorite_gifs),
            read_receipts: w.read_receipts,
            server_time: w.server_time,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCallSignal {
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub channel_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default)]
    pub accepted_by_user_id: Option<String>,
    #[serde(default)]
    pub glare_resolved: Option<bool>,
    #[serde(default)]
    pub with_video: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "BackgroundSyncPayloadWire")]
pub struct BackgroundSyncPayload {
    pub server_time: i64,
    pub messages: Vec<NexusMessage>,
    pub channels: Option<Vec<NexusChannel>>,
    pub online_users: Option<Vec<NexusUser>>,
    pub unread_counts: HashMap<String, u32>,
    pub deleted_message_ids: Vec<String>,
    pub cleared_channel_ids: Vec<String>,
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    pub channel_settings: HashMap<String, ChannelSettingsRecord>,
    pub drafts: HashMap<String, CloudDraftRecord>,
    pub incoming_requests: Option<Vec<FriendRequestItem>>,
    pub incoming_call: Option<Value>,
    pub call_signals: Vec<SyncCallSignal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundSyncPayloadWire {
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    server_time: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    ts: Option<i64>,
    #[serde(default, deserialize_with = "de_null_default")]
    messages: Vec<NexusMessage>,
    #[serde(default)]
    channels: Option<Vec<NexusChannel>>,
    #[serde(default)]
    online_users: Option<Vec<NexusUser>>,
    #[serde(default, deserialize_with = "de_null_default")]
    unread_counts: HashMap<String, u32>,
    #[serde(default, deserialize_with = "de_null_default")]
    deleted_message_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    cleared_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_utc_ts_ms_nested_map")]
    read_receipts: HashMap<String, HashMap<String, i64>>,
    #[serde(default, deserialize_with = "de_null_default")]
    channel_settings: HashMap<String, ChannelSettingsRecord>,
    #[serde(default, deserialize_with = "de_null_default")]
    drafts: HashMap<String, CloudDraftRecord>,
    #[serde(default)]
    incoming_requests: Option<Vec<FriendRequestItem>>,
    #[serde(default)]
    incoming_call: Option<Value>,
    #[serde(default, deserialize_with = "de_null_default")]
    call_signals: Vec<SyncCallSignal>,
}

impl From<BackgroundSyncPayloadWire> for BackgroundSyncPayload {
    fn from(w: BackgroundSyncPayloadWire) -> Self {
        Self {
            server_time: w.server_time.or(w.ts).unwrap_or(0),
            messages: w.messages,
            channels: w.channels,
            online_users: w.online_users,
            unread_counts: w.unread_counts,
            deleted_message_ids: w.deleted_message_ids,
            cleared_channel_ids: w.cleared_channel_ids,
            read_receipts: w.read_receipts,
            channel_settings: w.channel_settings,
            drafts: w.drafts,
            incoming_requests: w.incoming_requests,
            incoming_call: w.incoming_call,
            call_signals: w.call_signals,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewOnceConsumeResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default)]
    pub consumed: Option<bool>,
    #[serde(default)]
    pub already_consumed: Option<bool>,
    #[serde(default)]
    pub author_preview: Option<bool>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub media_url: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub e2ee: Option<E2eeEnvelope>,
    #[serde(default)]
    pub attachment: Option<NexusAttachment>,
    #[serde(default)]
    pub attachments: Option<Vec<NexusAttachment>>,
    #[serde(default)]
    pub view_once_consumed_by: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    pub channel_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_temp_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<NexusAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<NexusAttachment>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee: Option<E2eeEnvelope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyToInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_once: Option<bool>,
    /// Internal outbox-only marker ensuring E2EE messages are never sent unencrypted after restart.
    /// Always cleared to `None` before HTTP serialization.
    #[serde(
        default,
        rename = "_astraRequiresE2ee",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal_requires_e2ee: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "LivekitTokenResponseWire")]
pub struct LivekitTokenResponse {
    pub enabled: Option<bool>,
    pub token: String,
    pub url: Option<String>,
    pub ws_url: Option<String>,
    pub urls: Vec<String>,
    pub room: Option<String>,
    pub identity: Option<String>,
    pub ttl_seconds: Option<u64>,
    pub ice_servers: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LivekitTokenResponseWire {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "de_null_default")]
    token: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    ws_url: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    urls: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    fallback_urls: Vec<String>,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<u64>,
    #[serde(default)]
    expires_in_sec: Option<u64>,
    #[serde(default, deserialize_with = "de_null_default")]
    ice_servers: Vec<Value>,
}

impl From<LivekitTokenResponseWire> for LivekitTokenResponse {
    fn from(w: LivekitTokenResponseWire) -> Self {
        Self {
            enabled: w.enabled,
            token: w.token,
            url: w.url,
            ws_url: w.ws_url,
            urls: pick_non_empty_vec(w.urls, w.fallback_urls),
            room: w.room,
            identity: w.identity,
            ttl_seconds: w.ttl_seconds.or(w.expires_in_sec),
            ice_servers: w.ice_servers,
        }
    }
}

impl LivekitTokenResponse {
    /// Returns ordered unique LiveKit WebSocket URLs: primary `ws_url`/`url` first, then `fallbackUrls`.
    pub fn all_ws_urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        for cand in [self.ws_url.as_deref(), self.url.as_deref()]
            .into_iter()
            .flatten()
            .chain(self.urls.iter().map(String::as_str))
        {
            let clean = cand.trim();
            if !clean.is_empty() && !out.iter().any(|existing: &String| existing == clean) {
                out.push(clean.to_string());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "VoicePeerStateWire")]
pub struct VoicePeerState {
    pub user_id: String,
    pub socket_id: Option<String>,
    pub display_name: String,
    pub avatar: String,
    pub is_muted: bool,
    pub has_video: bool,
    pub has_camera: bool,
    pub has_screen: bool,
    pub sfu: bool,
    pub is_speaking: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VoicePeerStateWire {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    socket_id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    avatar: String,
    #[serde(default, deserialize_with = "de_null_default")]
    is_muted: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    has_video: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    has_camera: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    has_screen: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    sfu: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    is_speaking: bool,
}

impl From<VoicePeerStateWire> for VoicePeerState {
    fn from(w: VoicePeerStateWire) -> Self {
        Self {
            user_id: first_non_empty([w.user_id, w.id]),
            socket_id: w.socket_id,
            display_name: first_non_empty([w.display_name, w.name]),
            avatar: w.avatar,
            is_muted: w.is_muted,
            has_video: w.has_video,
            has_camera: w.has_camera,
            has_screen: w.has_screen,
            sfu: w.sfu,
            is_speaking: w.is_speaking,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DmCallBanner {
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub caller_id: String,
    #[serde(default)]
    pub caller_name: String,
    #[serde(default)]
    pub target_user_id: String,
    #[serde(default)]
    pub with_video: bool,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub started_at: i64,
    #[serde(default)]
    pub incoming: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformVersionEntry {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub version_code: Option<u32>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub sha512: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVersionsManifest {
    #[serde(default)]
    pub windows: Option<PlatformVersionEntry>,
    #[serde(default)]
    pub macos: Option<PlatformVersionEntry>,
    #[serde(default)]
    pub android: Option<PlatformVersionEntry>,
    #[serde(default)]
    pub ios: Option<PlatformVersionEntry>,
    #[serde(default)]
    pub web: Option<String>,
    #[serde(default)]
    pub tunnel_host: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutboxState {
    Queued,
    Sending,
    Failed,
}

impl OutboxState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Failed => "failed",
        }
    }

    pub fn parse_str(raw: &str) -> Self {
        match raw {
            "sending" => Self::Sending,
            "failed" => Self::Failed,
            _ => Self::Queued,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxItem {
    pub client_temp_id: String,
    pub channel_id: String,
    pub text: String,
    pub payload_json: String,
    pub state: OutboxState,
    pub retry_count: u32,
    pub last_error: Option<String>,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub created_at: i64,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StickerItem {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub emoji: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub url: String,
    #[serde(default)]
    pub author_id: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StickerPack {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub icon: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub stickers: Vec<StickerItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "GifItemWire")]
pub struct GifItem {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mp4_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GifItemWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default)]
    gif_id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    title: String,
    #[serde(default, deserialize_with = "de_null_default")]
    url: String,
    #[serde(default)]
    full_url: Option<String>,
    #[serde(default)]
    preview_url: Option<String>,
    #[serde(default)]
    mp4_url: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    created_at: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    added_at: Option<i64>,
}

impl From<GifItemWire> for GifItem {
    fn from(w: GifItemWire) -> Self {
        let raw_url = first_non_empty([Some(w.url), w.full_url]);
        let url = canonicalize_gif_full_url(&raw_url);
        let raw_id = first_non_empty([Some(w.id), w.gif_id]);
        let id = if url.is_empty() {
            raw_id.trim().to_string()
        } else {
            derive_favorite_gif_id(&raw_id, &url)
        };
        let preview_url = if url.is_empty() {
            w.preview_url
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            Some(ensure_gif_preview_url(&url, w.preview_url.as_deref())).filter(|s| !s.is_empty())
        };
        let mp4_url = w
            .mp4_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let title_trimmed = w.title.trim();
        let title = if title_trimmed.is_empty() {
            "GIF".to_string()
        } else {
            title_trimmed.to_string()
        };
        Self {
            id,
            title,
            url,
            preview_url,
            mp4_url,
            width: w.width.filter(|&v| v > 0),
            height: w.height.filter(|&v| v > 0),
            created_at: w.created_at.or(w.added_at),
        }
    }
}

impl GifItem {
    /// Returns the full canonical GIF URL (never containing `?preview=1`).
    pub fn canonical_full_url(&self) -> String {
        canonicalize_gif_full_url(&self.url)
    }

    /// Returns the lightweight preview URL (`/uploads/...?preview=1` for cached/uploaded GIFs).
    pub fn lightweight_preview_url(&self) -> String {
        ensure_gif_preview_url(&self.url, self.preview_url.as_deref())
    }

    /// Case-normalized comparison key across mirrors, query strings, and chat attachments.
    pub fn favorite_key(&self) -> String {
        normalize_gif_favorite_key(&self.url)
    }

    /// Stable identifier suitable for `DELETE /api/user/favorite-gifs/:id`.
    pub fn effective_id(&self) -> String {
        derive_favorite_gif_id(&self.id, &self.url)
    }

    /// Builds a normalized `GifItem` from a chat GIF `NexusAttachment`.
    pub fn from_chat_attachment(att: &NexusAttachment) -> Option<Self> {
        let url = canonicalize_gif_full_url(&att.url);
        if url.is_empty() {
            return None;
        }
        let id = derive_favorite_gif_id("", &url);
        let preview_url =
            Some(ensure_gif_preview_url(&url, att.thumb_url.as_deref())).filter(|s| !s.is_empty());
        let raw_name = att.file_name.as_deref().unwrap_or("").trim();
        let clean_title = raw_name
            .strip_suffix(".gif")
            .or_else(|| raw_name.strip_suffix(".GIF"))
            .unwrap_or(raw_name)
            .trim();
        let title = if clean_title.is_empty() || clean_title.eq_ignore_ascii_case("gif") {
            "GIF".to_string()
        } else {
            clean_title.chars().take(80).collect()
        };
        Some(Self {
            id,
            title,
            url,
            preview_url,
            mp4_url: att
                .mp4_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            width: att.width.filter(|&v| v > 0),
            height: att.height.filter(|&v| v > 0),
            created_at: None,
        })
    }
}

fn sanitize_gif_id_chars(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(64)
        .collect()
}

/// Normalizes a GIF URL to its full canonical path without `?preview=1` or mirror origin prefix.
pub fn canonicalize_gif_full_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return String::new();
    }
    let no_frag = trimmed.split('#').next().unwrap_or("").trim();
    if no_frag.is_empty() {
        return String::new();
    }

    let parsed = if no_frag.starts_with("http://") || no_frag.starts_with("https://") {
        Url::parse(no_frag).ok()
    } else {
        let rel = if no_frag.starts_with('/') {
            no_frag.to_string()
        } else {
            format!("/{no_frag}")
        };
        Url::parse(&format!("https://arlekin.com.ru{rel}")).ok()
    };

    if let Some(u) = parsed {
        let is_absolute = no_frag.starts_with("http://") || no_frag.starts_with("https://");
        if is_absolute
            && let Some(host) = u.host_str()
            && host.to_ascii_lowercase().starts_with("media")
            && host.to_ascii_lowercase().ends_with(".tenor.com")
        {
            let segs: Vec<&str> = u.path().trim_matches('/').split('/').collect();
            if segs.len() == 2 && segs[1].to_ascii_lowercase().ends_with(".gif") {
                let tenor_id = sanitize_gif_id_chars(segs[0]);
                let clean_slug = sanitize_gif_id_chars(segs[1]);
                if tenor_id.len() >= 8
                    && tenor_id.len() <= 48
                    && clean_slug.to_ascii_lowercase().ends_with(".gif")
                {
                    return format!("/uploads/gifcache/{tenor_id}__{clean_slug}");
                }
            }
        }

        if u.path() == "/api/media/chunk" {
            if let Some((_, inner)) = u.query_pairs().find(|(k, _)| k == "path") {
                let inner_trimmed = inner.trim();
                if !inner_trimmed.is_empty() && inner_trimmed != no_frag {
                    return canonicalize_gif_full_url(inner_trimmed);
                }
            }
            return String::new();
        }

        if u.path().starts_with("/uploads/") {
            if u.path().contains("..") {
                return String::new();
            }
            return u.path().to_string();
        }

        if is_absolute {
            let mut cleaned = u;
            let kept_pairs: Vec<(String, String)> = cleaned
                .query_pairs()
                .filter(|(k, _)| k != "preview")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if kept_pairs.is_empty() {
                cleaned.set_query(None);
            } else {
                let mut pairs = cleaned.query_pairs_mut();
                pairs.clear();
                for (k, v) in kept_pairs {
                    pairs.append_pair(&k, &v);
                }
            }
            cleaned.set_fragment(None);
            return cleaned.into();
        }
    }

    let base = no_frag.split('?').next().unwrap_or("").trim();
    if base.contains("..") {
        return String::new();
    }
    if base.starts_with("uploads/") {
        format!("/{base}")
    } else {
        base.to_string()
    }
}

/// Ensures cached/uploaded `/uploads/...` GIFs always resolve to their lightweight `?preview=1` stream.
pub fn ensure_gif_preview_url(full_url: &str, preview_url: Option<&str>) -> String {
    let candidate = preview_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| full_url.trim());
    if candidate.is_empty() {
        return String::new();
    }
    let canon = canonicalize_gif_full_url(candidate);
    if canon.starts_with("/uploads/") {
        format!("{canon}?preview=1")
    } else {
        candidate.to_string()
    }
}

/// Produces a stable case-normalized comparison key for matching favorite GIFs in picker and chat.
pub fn normalize_gif_favorite_key(raw_url: &str) -> String {
    let canon = canonicalize_gif_full_url(raw_url);
    if canon.starts_with("/uploads/") {
        canon.to_ascii_lowercase()
    } else {
        canon
    }
}

/// Derives a canonical GIF ID matching `/opt/astra-nexus/v120-features.js`.
pub fn derive_favorite_gif_id(raw_id: &str, full_url: &str) -> String {
    let canon = canonicalize_gif_full_url(full_url);
    if let Some(rest) = canon.strip_prefix("/uploads/gifcache/") {
        let file_name = rest.rsplit('/').next().unwrap_or(rest);
        let stem = file_name
            .strip_suffix(".gif")
            .or_else(|| file_name.strip_suffix(".GIF"))
            .unwrap_or(file_name);
        if let Some((tenor_id, _)) = stem.split_once("__") {
            let clean = sanitize_gif_id_chars(tenor_id);
            if !clean.is_empty() {
                return clean;
            }
        }
    }

    let trimmed_id = raw_id.trim();
    let without_ext = trimmed_id
        .strip_suffix(".gif")
        .or_else(|| trimmed_id.strip_suffix(".GIF"))
        .unwrap_or(trimmed_id);
    let cleaned_raw = sanitize_gif_id_chars(without_ext);
    if !cleaned_raw.is_empty() && !cleaned_raw.eq_ignore_ascii_case("gif") {
        return cleaned_raw;
    }

    let key = normalize_gif_favorite_key(&canon);
    let digest = Sha256::digest(key.as_bytes());
    let mut hex_prefix = String::with_capacity(20);
    hex_prefix.push_str("gif_");
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_prefix, "{b:02x}");
    }
    hex_prefix
}

/// Normalizes and deduplicates a favorite GIF list while preserving server ordering.
pub fn normalize_and_dedup_favorite_gifs(items: Vec<GifItem>) -> Vec<GifItem> {
    let mut out = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for mut item in items {
        let full = canonicalize_gif_full_url(&item.url);
        if full.is_empty() {
            continue;
        }
        let key = normalize_gif_favorite_key(&full);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        item.id = derive_favorite_gif_id(&item.id, &full);
        item.preview_url = Some(ensure_gif_preview_url(&full, item.preview_url.as_deref()))
            .filter(|s| !s.is_empty());
        item.url = full;
        if item.title.trim().is_empty() {
            item.title = "GIF".to_string();
        }
        out.push(item);
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEmojiItem {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub url: String,
    #[serde(default)]
    pub animated: Option<bool>,
}
