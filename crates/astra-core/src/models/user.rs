use serde::{Deserialize, Serialize};

use crate::time::{de_opt_utc_ts_ms, de_utc_ts_ms};

use super::{de_null_default, first_non_empty, pick_non_empty_vec};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserActivity {
    #[serde(default, deserialize_with = "de_null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DmPrivacy {
    #[serde(rename = "friends_only")]
    FriendsOnly,
    #[serde(rename = "everyone")]
    Everyone,
    #[default]
    #[serde(rename = "friends_and_servers", other)]
    FriendsAndServers,
}

impl DmPrivacy {
    pub const ALL_OPTIONS: [Self; 3] = [Self::FriendsOnly, Self::FriendsAndServers, Self::Everyone];

    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::FriendsOnly => "friends_only",
            Self::FriendsAndServers => "friends_and_servers",
            Self::Everyone => "everyone",
        }
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "friends_only" => Self::FriendsOnly,
            "everyone" => Self::Everyone,
            _ => Self::FriendsAndServers,
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::FriendsOnly => "Только друзья",
            Self::FriendsAndServers => "Друзья и общие серверы",
            Self::Everyone => "Все",
        }
    }

    pub fn description_ru(self) -> &'static str {
        match self {
            Self::FriendsOnly => "Новые ЛС и звонки 1-на-1 разрешены только подтверждённым друзьям",
            Self::FriendsAndServers => {
                "Могут писать и звонить друзья и участники ваших общих серверов"
            }
            Self::Everyone => {
                "Любой пользователь Astra Nexus (кроме заблокированных вами) может написать"
            }
        }
    }
}

pub fn looks_like_raw_user_id(raw: &str) -> bool {
    let s = raw.trim();
    s.starts_with("usr_")
        && s.len() >= 8
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn evaluate_dm_privacy_and_blocks(
    me_blocked_peer: bool,
    peer_blocked_me: bool,
    peer_privacy: DmPrivacy,
    are_friends: bool,
    shares_server: bool,
    has_existing_dm: bool,
    is_call: bool,
) -> Result<(), String> {
    if me_blocked_peer {
        return Err(
            "Вы заблокировали этого пользователя. Сначала разблокируйте его в разделе «Друзья → Заблокированные»."
                .to_string(),
        );
    }
    if peer_blocked_me {
        return Err(if is_call {
            "Не удалось позвонить: пользователь ограничил входящие вызовы и сообщения.".to_string()
        } else {
            "Не удалось отправить сообщение: пользователь ограничил входящие сообщения.".to_string()
        });
    }
    if are_friends || peer_privacy == DmPrivacy::Everyone {
        return Ok(());
    }
    match peer_privacy {
        DmPrivacy::FriendsOnly => Err(if is_call {
            "Этот пользователь принимает звонки только от друзей. Отправьте запрос дружбы."
                .to_string()
        } else {
            "Этот пользователь принимает личные сообщения только от друзей. Отправьте запрос дружбы."
                .to_string()
        }),
        DmPrivacy::FriendsAndServers => {
            if shares_server || (!is_call && has_existing_dm) {
                Ok(())
            } else {
                Err(if is_call {
                    "Этот пользователь принимает звонки только от друзей и участников общих серверов."
                        .to_string()
                } else {
                    "Этот пользователь принимает личные сообщения только от друзей и участников общих серверов."
                        .to_string()
                })
            }
        }
        DmPrivacy::Everyone => Ok(()),
    }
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
    pub dm_privacy: DmPrivacy,
    pub is_online: Option<bool>,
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
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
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
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    last_seen: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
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
    #[serde(default, alias = "dm_privacy")]
    dm_privacy: Option<String>,
    #[serde(default, alias = "is_online")]
    is_online: Option<bool>,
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
            dm_privacy: w
                .dm_privacy
                .as_deref()
                .map(DmPrivacy::from_wire_str)
                .unwrap_or_default(),
            is_online: w.is_online,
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
        if !self.display_name.trim().is_empty() && !looks_like_raw_user_id(&self.display_name) {
            &self.display_name
        } else if !self.username.trim().is_empty() && !looks_like_raw_user_id(&self.username) {
            &self.username
        } else if !self.display_name.trim().is_empty() {
            &self.display_name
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
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    pub last_seen: Option<i64>,
    #[serde(default)]
    pub e2ee_public_key: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub e2ee_public_keys: Vec<String>,
    #[serde(default, alias = "dm_privacy")]
    pub dm_privacy: Option<String>,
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
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    last_seen: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    last_seen_at: Option<i64>,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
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
    pub user_id: String,
    pub from_user: Option<NexusUser>,
    pub to_user: Option<NexusUser>,
    pub note: String,
    pub created_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FriendRequestItemWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    request_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    user_id: String,
    #[serde(default)]
    from_user: Option<NexusUser>,
    #[serde(default)]
    to_user: Option<NexusUser>,
    #[serde(default, deserialize_with = "de_null_default")]
    note: String,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    created_at: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    timestamp: Option<i64>,
}

impl From<FriendRequestItemWire> for FriendRequestItem {
    fn from(w: FriendRequestItemWire) -> Self {
        let inferred_uid = if !w.user_id.trim().is_empty() {
            w.user_id.trim().to_string()
        } else if let Some(ref u) = w.from_user
            && !u.id.trim().is_empty()
        {
            u.id.trim().to_string()
        } else if let Some(ref u) = w.to_user
            && !u.id.trim().is_empty()
        {
            u.id.trim().to_string()
        } else {
            w.id.trim().to_string()
        };
        let clean_id = if !w.id.trim().is_empty() {
            w.id.trim().to_string()
        } else if !w.request_id.trim().is_empty() {
            w.request_id.trim().to_string()
        } else {
            inferred_uid.clone()
        };
        Self {
            id: clean_id,
            user_id: inferred_uid,
            from_user: w.from_user,
            to_user: w.to_user,
            note: w.note.trim().chars().take(120).collect(),
            created_at: w.created_at.or(w.timestamp).unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FriendshipStatus {
    #[default]
    None,
    Friend,
    Blocked,
    IncomingRequest {
        request_id: String,
    },
    OutgoingRequest {
        request_id: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedUserItem {
    #[serde(default, deserialize_with = "de_null_default")]
    pub user_id: String,
    #[serde(default)]
    pub user: Option<NexusUser>,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub created_at: i64,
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
    #[serde(default, deserialize_with = "de_null_default")]
    pub blocked_users: Vec<BlockedUserItem>,
}

impl FriendsState {
    pub fn is_friend(&self, user_id: &str) -> bool {
        let clean = user_id.trim();
        !clean.is_empty() && !self.is_blocked(clean) && self.friends.iter().any(|u| u.id == clean)
    }

    pub fn is_blocked(&self, user_id: &str) -> bool {
        let clean = user_id.trim();
        !clean.is_empty()
            && self
                .blocked_users
                .iter()
                .any(|b| b.user_id == clean || b.user.as_ref().is_some_and(|u| u.id == clean))
    }

    pub fn incoming_count(&self) -> usize {
        self.incoming_requests.len()
    }

    pub fn incoming_request_from(&self, user_id: &str) -> Option<&FriendRequestItem> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return None;
        }
        self.incoming_requests
            .iter()
            .find(|r| r.user_id == clean || r.from_user.as_ref().is_some_and(|u| u.id == clean))
    }

    pub fn outgoing_request_to(&self, user_id: &str) -> Option<&FriendRequestItem> {
        let clean = user_id.trim();
        if clean.is_empty() {
            return None;
        }
        self.outgoing_requests
            .iter()
            .find(|r| r.user_id == clean || r.to_user.as_ref().is_some_and(|u| u.id == clean))
    }

    pub fn relation_for(&self, user_id: &str) -> FriendshipStatus {
        if self.is_blocked(user_id) {
            return FriendshipStatus::Blocked;
        }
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
