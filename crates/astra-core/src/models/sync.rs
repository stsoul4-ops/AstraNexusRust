use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::channel::{ChannelSettingsRecord, CloudDraftRecord, NexusChannel, PinnedMessageRecord};
use super::message::{E2eeEnvelope, NexusAttachment, NexusMessage, ReplyToInfo};
use super::user::{FriendsState, NexusUser, UserCustomMeta};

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
#[serde(rename_all = "camelCase")]
pub struct AuthResponse {
    #[serde(default)]
    pub success: Option<bool>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub user: Option<NexusUser>,
    #[serde(default, rename = "requires2FA", alias = "requires2fa")]
    pub requires_2fa: Option<bool>,
    #[serde(default)]
    pub temp_token: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySessionResponse {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub user: Option<NexusUser>,
    #[serde(default)]
    pub banned: Option<bool>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrInitResponse {
    #[serde(default, alias = "id", alias = "token", alias = "qrToken")]
    pub qr_id: String,
    #[serde(default, alias = "code")]
    pub secret: String,
    #[serde(default, alias = "qrPayload")]
    pub payload: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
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
    #[serde(default)]
    pub messages: Vec<NexusMessage>,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialDataResponse {
    #[serde(default)]
    pub server_name: Option<String>,
    #[serde(default)]
    pub user: Option<NexusUser>,
    #[serde(default)]
    pub channels: Vec<NexusChannel>,
    #[serde(default)]
    pub messages: Vec<NexusMessage>,
    #[serde(default)]
    pub last_message_at_by_channel: HashMap<String, i64>,
    #[serde(default)]
    pub users: Vec<NexusUser>,
    #[serde(default)]
    pub online_users: Vec<NexusUser>,
    #[serde(default)]
    pub voice_states: HashMap<String, Vec<NexusUser>>,
    #[serde(default)]
    pub user_meta: HashMap<String, UserCustomMeta>,
    #[serde(default)]
    pub channel_settings: HashMap<String, ChannelSettingsRecord>,
    #[serde(default, alias = "pins")]
    pub pinned_messages: HashMap<String, Vec<PinnedMessageRecord>>,
    #[serde(default)]
    pub drafts: HashMap<String, CloudDraftRecord>,
    #[serde(default)]
    pub pinned_channel_ids: Vec<String>,
    #[serde(default)]
    pub muted_channel_ids: Vec<String>,
    #[serde(default)]
    pub archived_channel_ids: Vec<String>,
    #[serde(default)]
    pub friends_state: Option<FriendsState>,
    #[serde(default)]
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    #[serde(default)]
    pub server_time: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundSyncPayload {
    #[serde(default, alias = "ts")]
    pub server_time: i64,
    #[serde(default)]
    pub messages: Vec<NexusMessage>,
    #[serde(default)]
    pub channels: Option<Vec<NexusChannel>>,
    #[serde(default)]
    pub online_users: Option<Vec<NexusUser>>,
    #[serde(default)]
    pub unread_counts: HashMap<String, u32>,
    #[serde(default)]
    pub deleted_message_ids: Vec<String>,
    #[serde(default)]
    pub cleared_channel_ids: Vec<String>,
    #[serde(default)]
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    #[serde(default)]
    pub channel_settings: HashMap<String, ChannelSettingsRecord>,
    #[serde(default)]
    pub drafts: HashMap<String, CloudDraftRecord>,
    #[serde(default)]
    pub incoming_call: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewOnceConsumeResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub already_consumed: Option<bool>,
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
#[serde(rename_all = "camelCase")]
pub struct LivekitTokenResponse {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub ws_url: Option<String>,
    #[serde(default, alias = "fallbackUrls")]
    pub urls: Vec<String>,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default, alias = "expiresInSec")]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub ice_servers: Vec<Value>,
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
#[serde(rename_all = "camelCase")]
pub struct VoicePeerState {
    #[serde(default, alias = "id")]
    pub user_id: String,
    #[serde(default)]
    pub socket_id: Option<String>,
    #[serde(default, alias = "name")]
    pub display_name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub is_muted: bool,
    #[serde(default)]
    pub has_video: bool,
    #[serde(default)]
    pub has_camera: bool,
    #[serde(default)]
    pub has_screen: bool,
    #[serde(default)]
    pub sfu: bool,
    #[serde(default)]
    pub is_speaking: bool,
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
    #[serde(default)]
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
    pub created_at: i64,
    pub updated_at: i64,
}
