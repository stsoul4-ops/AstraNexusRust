use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserActivity {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DndConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule_enabled: bool,
    #[serde(default = "default_start_hour")]
    pub start_hour: u8,
    #[serde(default)]
    pub start_minute: u8,
    #[serde(default = "default_end_hour")]
    pub end_hour: u8,
    #[serde(default)]
    pub end_minute: u8,
    #[serde(default)]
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
#[serde(rename_all = "camelCase")]
pub struct NexusUser {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default, alias = "name")]
    pub display_name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub is_banned: bool,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub banner_preset_id: Option<String>,
    #[serde(default)]
    pub status_emoji: Option<String>,
    #[serde(default)]
    pub status_text: Option<String>,
    #[serde(default)]
    pub custom_avatar_url: Option<String>,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub custom_title_color: Option<String>,
    #[serde(default)]
    pub hide_role_badge: Option<bool>,
    #[serde(default)]
    pub last_seen: Option<i64>,
    #[serde(default)]
    pub last_message_at: Option<i64>,
    #[serde(default)]
    pub e2ee_public_key: Option<String>,
    #[serde(default)]
    pub e2ee_public_keys: Vec<String>,
    #[serde(default, alias = "pinnedChannels")]
    pub pinned_channel_ids: Vec<String>,
    #[serde(default, alias = "mutedChannels")]
    pub muted_channel_ids: Vec<String>,
    #[serde(default, alias = "archivedChannels")]
    pub archived_channel_ids: Vec<String>,
    #[serde(default, alias = "hideNotificationText")]
    pub hide_notification_preview: Option<bool>,
    #[serde(default)]
    pub dnd_config: Option<DndConfig>,
    #[serde(default)]
    pub activity: Option<UserActivity>,
    #[serde(default)]
    pub is_muted: Option<bool>,
    #[serde(default)]
    pub has_video: Option<bool>,
    #[serde(default)]
    pub has_camera: Option<bool>,
    #[serde(default)]
    pub has_screen: Option<bool>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub socket_id: Option<String>,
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
    #[serde(default)]
    pub banner_preset_id: String,
    #[serde(default)]
    pub status_emoji: String,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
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
    #[serde(default)]
    pub e2ee_public_keys: Vec<String>,
    #[serde(default)]
    pub activity: Option<UserActivity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSessionRecord {
    pub id: String,
    #[serde(default, alias = "device")]
    pub device_info: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default, alias = "lastSeenAt")]
    pub last_seen: i64,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendRequestItem {
    pub id: String,
    pub from_user: NexusUser,
    #[serde(default)]
    pub to_user: Option<NexusUser>,
    #[serde(default, alias = "timestamp")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendsState {
    #[serde(default)]
    pub friends: Vec<NexusUser>,
    #[serde(default)]
    pub incoming_requests: Vec<FriendRequestItem>,
    #[serde(default)]
    pub outgoing_requests: Vec<FriendRequestItem>,
}
