use serde::{Deserialize, Serialize};

use super::{de_null_default, first_non_empty, pick_non_empty_vec};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserActivity {
    #[serde(default, deserialize_with = "de_null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default)]
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DndConfig {
    #[serde(default, deserialize_with = "de_null_default")]
    pub enabled: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub schedule_enabled: bool,
    #[serde(default = "default_start_hour")]
    pub start_hour: u8,
    #[serde(default, deserialize_with = "de_null_default")]
    pub start_minute: u8,
    #[serde(default = "default_end_hour")]
    pub end_hour: u8,
    #[serde(default, deserialize_with = "de_null_default")]
    pub end_minute: u8,
    #[serde(default, deserialize_with = "de_null_default")]
    pub tz_offset_min: i32,
    #[serde(default = "default_true")]
    pub allow_calls_from_friends: bool,
}

fn default_start_hour() -> u8 {
    23
}

fn default_end_hour() -> u8 {
    8
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "NexusUserWire")]
pub struct NexusUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub avatar: String,
    pub role: String,
    pub is_banned: bool,
    pub created_at: Option<i64>,
    pub banner_preset_id: Option<String>,
    pub banner_url: Option<String>,
    pub status_emoji: Option<String>,
    pub status_text: Option<String>,
    pub custom_avatar_url: Option<String>,
    pub custom_title: Option<String>,
    pub custom_title_color: Option<String>,
    pub hide_role_badge: Option<bool>,
    pub last_seen: Option<i64>,
    pub last_message_at: Option<i64>,
    pub e2ee_public_key: Option<String>,
    pub e2ee_public_keys: Vec<String>,
    pub pinned_channel_ids: Vec<String>,
    pub muted_channel_ids: Vec<String>,
    pub archived_channel_ids: Vec<String>,
    pub hide_notification_preview: Option<bool>,
    pub dnd_config: Option<DndConfig>,
    pub activity: Option<UserActivity>,
    pub is_muted: Option<bool>,
    pub has_video: Option<bool>,
    pub has_camera: Option<bool>,
    pub has_screen: Option<bool>,
    pub channel_id: Option<String>,
    pub socket_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexusUserWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    avatar: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    is_banned: bool,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    banner_preset_id: Option<String>,
    #[serde(
        default,
        alias = "customBannerUrl",
        alias = "banner_url",
        alias = "custom_banner_url"
    )]
    banner_url: Option<String>,
    #[serde(default)]
    status_emoji: Option<String>,
    #[serde(default)]
    status_text: Option<String>,
    #[serde(default)]
    custom_avatar_url: Option<String>,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    custom_title_color: Option<String>,
    #[serde(default)]
    hide_role_badge: Option<bool>,
    #[serde(default)]
    last_seen: Option<i64>,
    #[serde(default)]
    last_message_at: Option<i64>,
    #[serde(default)]
    e2ee_public_key: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    e2ee_public_keys: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pinned_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pinned_channels: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    muted_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    muted_channels: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    archived_channel_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    archived_channels: Vec<String>,
    #[serde(default)]
    hide_notification_preview: Option<bool>,
    #[serde(default)]
    hide_notification_text: Option<bool>,
    #[serde(default)]
    dnd_config: Option<DndConfig>,
    #[serde(default)]
    activity: Option<UserActivity>,
    #[serde(default)]
    is_muted: Option<bool>,
    #[serde(default)]
    has_video: Option<bool>,
    #[serde(default)]
    has_camera: Option<bool>,
    #[serde(default)]
    has_screen: Option<bool>,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    socket_id: Option<String>,
}

impl From<NexusUserWire> for NexusUser {
    fn from(w: NexusUserWire) -> Self {
        let role = w
            .role
            .filter(|r| !r.is_empty())
            .unwrap_or_else(default_role);
        Self {
            id: w.id,
            username: w.username,
            display_name: first_non_empty([w.display_name, w.name]),
            avatar: w.avatar,
            role,
            is_banned: w.is_banned,
            created_at: w.created_at,
            banner_preset_id: w.banner_preset_id,
            banner_url: w
                .banner_url
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            status_emoji: w.status_emoji,
            status_text: w.status_text,
            custom_avatar_url: w.custom_avatar_url,
            custom_title: w.custom_title,
            custom_title_color: w.custom_title_color,
            hide_role_badge: w.hide_role_badge,
            last_seen: w.last_seen,
            last_message_at: w.last_message_at,
            e2ee_public_key: w.e2ee_public_key,
            e2ee_public_keys: w.e2ee_public_keys,
            pinned_channel_ids: pick_non_empty_vec(w.pinned_channel_ids, w.pinned_channels),
            muted_channel_ids: pick_non_empty_vec(w.muted_channel_ids, w.muted_channels),
            archived_channel_ids: pick_non_empty_vec(w.archived_channel_ids, w.archived_channels),
            hide_notification_preview: w.hide_notification_preview.or(w.hide_notification_text),
            dnd_config: w.dnd_config,
            activity: w.activity,
            is_muted: w.is_muted,
            has_video: w.has_video,
            has_camera: w.has_camera,
            has_screen: w.has_screen,
            channel_id: w.channel_id,
            socket_id: w.socket_id,
        }
    }
}

fn default_role() -> String {
    "user".to_string()
}

impl NexusUser {
    pub fn effective_display_name(&self) -> &str {
        if !self.display_name.trim().is_empty() {
            &self.display_name
        } else if !self.username.trim().is_empty() {
            &self.username
        } else {
            &self.id
        }
    }

    pub fn is_developer(&self) -> bool {
        matches!(self.role.as_str(), "developer" | "creator" | "admin")
    }

    pub fn is_staff(&self) -> bool {
        self.is_developer() || self.role == "moderator"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserCustomMeta {
    #[serde(default, deserialize_with = "de_null_default")]
    pub banner_preset_id: String,
    #[serde(
        default,
        alias = "customBannerUrl",
        deserialize_with = "de_null_default"
    )]
    pub banner_url: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status_emoji: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status_text: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub custom_avatar_url: String,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub custom_title_color: Option<String>,
    #[serde(default)]
    pub hide_role_badge: Option<bool>,
    #[serde(default)]
    pub last_seen: Option<i64>,
    #[serde(default)]
    pub e2ee_public_key: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub e2ee_public_keys: Vec<String>,
    #[serde(default)]
    pub activity: Option<UserActivity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ActiveSessionRecordWire")]
pub struct ActiveSessionRecord {
    pub id: String,
    pub device_info: String,
    pub ip: String,
    pub last_seen: i64,
    pub created_at: i64,
    pub is_current: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveSessionRecordWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default)]
    device_info: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    ip: String,
    #[serde(default)]
    last_seen: Option<i64>,
    #[serde(default)]
    last_seen_at: Option<i64>,
    #[serde(default, deserialize_with = "de_null_default")]
    created_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    is_current: bool,
}

impl From<ActiveSessionRecordWire> for ActiveSessionRecord {
    fn from(w: ActiveSessionRecordWire) -> Self {
        Self {
            id: w.id,
            device_info: first_non_empty([w.device_info, w.device]),
            ip: w.ip,
            last_seen: w.last_seen.or(w.last_seen_at).unwrap_or(0),
            created_at: w.created_at,
            is_current: w.is_current,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "FriendRequestItemWire")]
pub struct FriendRequestItem {
    pub id: String,
    pub from_user: Option<NexusUser>,
    pub to_user: Option<NexusUser>,
    pub created_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FriendRequestItemWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default)]
    from_user: Option<NexusUser>,
    #[serde(default)]
    to_user: Option<NexusUser>,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    timestamp: Option<i64>,
}

impl From<FriendRequestItemWire> for FriendRequestItem {
    fn from(w: FriendRequestItemWire) -> Self {
        Self {
            id: w.id,
            from_user: w.from_user,
            to_user: w.to_user,
            created_at: w.created_at.or(w.timestamp).unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FriendshipStatus {
    #[default]
    None,
    Friend,
    IncomingRequest {
        request_id: String,
    },
    OutgoingRequest {
        request_id: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendActionResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub success: bool,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendsState {
    #[serde(default, deserialize_with = "de_null_default")]
    pub friends: Vec<NexusUser>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub incoming_requests: Vec<FriendRequestItem>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub outgoing_requests: Vec<FriendRequestItem>,
}

impl FriendsState {
    pub fn is_friend(&self, user_id: &str) -> bool {
        let clean = user_id.trim();
        !clean.is_empty() && self.friends.iter().any(|u| u.id == clean)
    }

    pub fn incoming_request_from(&self, user_id: &str) -> Option<&FriendRequestItem> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return None;
        }
        self.incoming_requests
            .iter()
            .find(|r| r.from_user.as_ref().is_some_and(|u| u.id == clean))
    }

    pub fn outgoing_request_to(&self, user_id: &str) -> Option<&FriendRequestItem> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return None;
        }
        self.outgoing_requests
            .iter()
            .find(|r| r.to_user.as_ref().is_some_and(|u| u.id == clean))
    }

    pub fn relation_for(&self, user_id: &str) -> FriendshipStatus {
        if self.is_friend(user_id) {
            return FriendshipStatus::Friend;
        }
        if let Some(req) = self.incoming_request_from(user_id) {
            return FriendshipStatus::IncomingRequest {
                request_id: req.id.clone(),
            };
        }
        if let Some(req) = self.outgoing_request_to(user_id) {
            return FriendshipStatus::OutgoingRequest {
                request_id: req.id.clone(),
            };
        }
        FriendshipStatus::None
    }
}
