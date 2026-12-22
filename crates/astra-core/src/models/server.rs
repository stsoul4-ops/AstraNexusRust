use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::time::{de_opt_utc_ts_ms, de_utc_ts_ms};

use super::channel::NexusChannel;
use super::de_null_default;
use super::user::NexusUser;

pub const DEFAULT_SERVER_ID: &str = "srv_default";

/// Discord-style 12-bit server permission bitmask shared 1:1 with `/opt/astra-nexus/multi-servers.js`.
pub struct ServerPermissions;

impl ServerPermissions {
    pub const ADMINISTRATOR: u64 = 1 << 0; // 1
    pub const MANAGE_SERVER: u64 = 1 << 1; // 2
    pub const MANAGE_ROLES: u64 = 1 << 2; // 4
    pub const MANAGE_CHANNELS: u64 = 1 << 3; // 8
    pub const CREATE_INVITE: u64 = 1 << 4; // 16
    pub const KICK_MEMBERS: u64 = 1 << 5; // 32
    pub const BAN_MEMBERS: u64 = 1 << 6; // 64
    pub const SEND_MESSAGES: u64 = 1 << 7; // 128
    pub const CONNECT_VOICE: u64 = 1 << 8; // 256
    pub const SPEAK_VOICE: u64 = 1 << 9; // 512
    pub const MOVE_MEMBERS: u64 = 1 << 10; // 1024
    pub const MUTE_MEMBERS: u64 = 1 << 11; // 2048

    pub const ALL: u64 = (1 << 12) - 1; // 4095
    pub const DEFAULT_EVERYONE: u64 =
        Self::CREATE_INVITE | Self::SEND_MESSAGES | Self::CONNECT_VOICE | Self::SPEAK_VOICE;

    pub const ALL_SPECS: &'static [(u64, &'static str, &'static str)] = &[
        (
            Self::ADMINISTRATOR,
            "Администратор",
            "Полный доступ ко всем настройкам, ролям и приватным каналам сервера",
        ),
        (
            Self::MANAGE_SERVER,
            "Управление сервером",
            "Изменение названия, иконки сервера и управление приглашениями",
        ),
        (
            Self::MANAGE_ROLES,
            "Управление ролями",
            "Создание, изменение и выдача ролей ниже своей позиции",
        ),
        (
            Self::MANAGE_CHANNELS,
            "Управление каналами",
            "Создание, редактирование и удаление категорий и каналов",
        ),
        (
            Self::CREATE_INVITE,
            "Создание приглашений",
            "Генерация кодов приглашения для новых участников",
        ),
        (
            Self::KICK_MEMBERS,
            "Исключение участников",
            "Кик участников с сервера (с возможностью вернуться по приглашению)",
        ),
        (
            Self::BAN_MEMBERS,
            "Блокировка участников",
            "Бан участников на сервере и управление списком ограничений",
        ),
        (
            Self::SEND_MESSAGES,
            "Отправка сообщений",
            "Публикация сообщений и медиа в текстовых каналах сервера",
        ),
        (
            Self::CONNECT_VOICE,
            "Подключение к голосу",
            "Вход в голосовые каналы сервера",
        ),
        (
            Self::SPEAK_VOICE,
            "Голос и видео в эфире",
            "Разговор, включение камеры и демонстрации экрана в голосовых каналах",
        ),
        (
            Self::MOVE_MEMBERS,
            "Перемещение участников",
            "Отключение и перемещение участников между голосовыми каналами",
        ),
        (
            Self::MUTE_MEMBERS,
            "Отключение микрофона",
            "Серверное приглушение микрофона участников в голосовых каналах",
        ),
    ];

    pub const fn sanitize(raw: u64) -> u64 {
        raw & Self::ALL
    }

    pub const fn has(mask: u64, flag: u64) -> bool {
        let clean = Self::sanitize(mask);
        (clean & Self::ADMINISTRATOR) != 0 || (clean & flag) == flag
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceJoinRejectReason {
    NotMember,
    PrivateChannel,
    NoConnectPermission,
    ChannelFull { current: usize, limit: u32 },
}

impl VoiceJoinRejectReason {
    pub fn user_message(self) -> String {
        match self {
            Self::NotMember => "Вы не состоите на этом сервере".to_string(),
            Self::PrivateChannel => "Нет доступа к приватному голосовому каналу".to_string(),
            Self::NoConnectPermission => {
                "У вас нет права подключаться к голосовым каналам на этом сервере".to_string()
            }
            Self::ChannelFull { current, limit } => {
                format!("Голосовой канал заполнен ({current:02} / {limit:02})")
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelCategory {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default)]
    pub position: i32,
    #[serde(default)]
    pub collapsed_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerRole {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default = "default_role_color")]
    pub color: String,
    #[serde(default)]
    pub position: i32,
    #[serde(default)]
    pub permissions_bitmask: u64,
    #[serde(default)]
    pub is_everyone: bool,
}

fn default_role_color() -> String {
    "#94a3b8".to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerMember {
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub user_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub nickname: String,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub joined_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub role_ids: Vec<String>,
    #[serde(default)]
    pub user: Option<NexusUser>,
}

impl ServerMember {
    pub fn effective_name<'a>(&'a self, fallback_user: Option<&'a NexusUser>) -> &'a str {
        if !self.nickname.trim().is_empty() {
            return self.nickname.trim();
        }
        if let Some(u) = self.user.as_ref().or(fallback_user) {
            return u.effective_display_name();
        }
        self.user_id.as_str()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInvite {
    #[serde(default, deserialize_with = "de_null_default")]
    pub code: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub created_by: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub creator_name: String,
    #[serde(default)]
    pub max_uses: u32,
    #[serde(default)]
    pub uses: u32,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    pub expires_at: Option<i64>,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitePreview {
    #[serde(default, deserialize_with = "de_null_default")]
    pub code: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_icon_url: String,
    #[serde(default)]
    pub member_count: u32,
    #[serde(default)]
    pub online_count: u32,
    #[serde(default)]
    pub max_uses: u32,
    #[serde(default)]
    pub uses: u32,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub already_member: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerBanRecord {
    #[serde(default, deserialize_with = "de_null_default")]
    pub server_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub user_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub banned_by: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub reason: String,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub created_at: i64,
    #[serde(default)]
    pub user: Option<NexusUser>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusServer {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub icon_url: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub owner_id: String,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub created_at: i64,
    #[serde(default)]
    pub my_permissions: Option<u64>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub categories: Vec<ChannelCategory>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub roles: Vec<ServerRole>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub members: Vec<ServerMember>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub channels: Vec<NexusChannel>,
}

impl NexusServer {
    /// Generates a clean 1–2 character server icon monogram (e.g. `"Astra Nexus"` -> `"AN"`).
    pub fn abbreviation(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            return "S".to_string();
        }
        let words: Vec<&str> = trimmed
            .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
            .filter(|w| !w.is_empty())
            .collect();
        if words.len() >= 2 {
            let mut out = String::new();
            for w in words.iter().take(2) {
                if let Some(ch) = w.chars().find(|c| c.is_alphanumeric()) {
                    for up in ch.to_uppercase() {
                        out.push(up);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        trimmed
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(2)
            .flat_map(|c| c.to_uppercase())
            .collect()
    }

    pub fn is_member(&self, user_id: &str) -> bool {
        if user_id.is_empty() {
            return false;
        }
        if self.owner_id == user_id {
            return true;
        }
        if self.members.is_empty() {
            return self.my_permissions.unwrap_or(0) > 0;
        }
        self.members.iter().any(|m| m.user_id == user_id)
    }

    pub fn member(&self, user_id: &str) -> Option<&ServerMember> {
        self.members.iter().find(|m| m.user_id == user_id)
    }

    /// Computes effective permissions bitmask for `user_id` on this server.
    pub fn effective_permissions_for(&self, user_id: &str) -> u64 {
        if user_id.is_empty() {
            return 0;
        }
        if self.owner_id == user_id {
            return ServerPermissions::ALL;
        }
        if self.members.is_empty() && self.roles.is_empty() {
            return ServerPermissions::sanitize(
                self.my_permissions
                    .unwrap_or(ServerPermissions::DEFAULT_EVERYONE),
            );
        }
        let Some(member) = self.member(user_id) else {
            return 0;
        };
        let assigned: HashSet<&str> = member.role_ids.iter().map(String::as_str).collect();
        let mut mask = 0u64;
        for role in &self.roles {
            if role.is_everyone || assigned.contains(role.id.as_str()) {
                mask |= ServerPermissions::sanitize(role.permissions_bitmask);
            }
        }
        if (mask & ServerPermissions::ADMINISTRATOR) != 0 {
            ServerPermissions::ALL
        } else {
            ServerPermissions::sanitize(mask)
        }
    }

    pub fn highest_role_position_for(&self, user_id: &str) -> i32 {
        if user_id.is_empty() {
            return -1;
        }
        if self.owner_id == user_id {
            return 1_000_000;
        }
        let Some(member) = self.member(user_id) else {
            return -1;
        };
        let assigned: HashSet<&str> = member.role_ids.iter().map(String::as_str).collect();
        let mut highest = 0i32;
        for role in &self.roles {
            if (role.is_everyone || assigned.contains(role.id.as_str())) && role.position > highest
            {
                highest = role.position;
            }
        }
        highest
    }

    /// Returns the top custom role color (`#rrggbb`) for a member, if they hold a colored non-everyone role.
    pub fn top_role_color_for(&self, user_id: &str) -> Option<&str> {
        let member = self.member(user_id)?;
        let assigned: HashSet<&str> = member.role_ids.iter().map(String::as_str).collect();
        self.roles
            .iter()
            .filter(|r| !r.is_everyone && assigned.contains(r.id.as_str()))
            .max_by_key(|r| r.position)
            .map(|r| r.color.as_str())
            .filter(|c| !c.trim().is_empty())
    }

    /// Enforces private channel isolation (`is_private` + `allowed_role_ids` / `MANAGE_CHANNELS` / `ADMINISTRATOR` / owner).
    pub fn can_view_channel(&self, channel: &NexusChannel, user_id: &str) -> bool {
        if user_id.is_empty() {
            return false;
        }
        if self.owner_id == user_id {
            return true;
        }
        if !self.is_member(user_id) {
            return false;
        }
        if !channel.is_private {
            return true;
        }
        let perms = self.effective_permissions_for(user_id);
        if ServerPermissions::has(perms, ServerPermissions::MANAGE_CHANNELS) {
            return true;
        }
        if channel.allowed_role_ids.is_empty() {
            return false;
        }
        let mut held: HashSet<&str> = self
            .member(user_id)
            .map(|m| m.role_ids.iter().map(String::as_str).collect())
            .unwrap_or_default();
        for r in &self.roles {
            if r.is_everyone {
                held.insert(r.id.as_str());
            }
        }
        channel
            .allowed_role_ids
            .iter()
            .any(|rid| held.contains(rid.as_str()))
    }

    /// Evaluates whether `user_id` can join `channel` as a voice room, enforcing private channel access,
    /// `CONNECT_VOICE`, and `user_limit` (allowing same-user reconnects), returning `Ok(can_speak)`.
    pub fn evaluate_voice_join(
        &self,
        channel: &NexusChannel,
        user_id: &str,
        active_voice_user_ids: &[String],
    ) -> Result<bool, VoiceJoinRejectReason> {
        if !self.is_member(user_id) {
            return Err(VoiceJoinRejectReason::NotMember);
        }
        if !self.can_view_channel(channel, user_id) {
            return Err(VoiceJoinRejectReason::PrivateChannel);
        }
        let perms = self.effective_permissions_for(user_id);
        if !ServerPermissions::has(perms, ServerPermissions::CONNECT_VOICE) {
            return Err(VoiceJoinRejectReason::NoConnectPermission);
        }
        if channel.user_limit > 0 {
            let unique_active: HashSet<&str> = active_voice_user_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if !unique_active.contains(user_id)
                && unique_active.len() >= channel.user_limit as usize
            {
                return Err(VoiceJoinRejectReason::ChannelFull {
                    current: unique_active.len(),
                    limit: channel.user_limit,
                });
            }
        }
        Ok(ServerPermissions::has(
            perms,
            ServerPermissions::SPEAK_VOICE,
        ))
    }
}

pub fn normalize_invite_code(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((_, tail)) = s.rsplit_once('/')
        && !tail.is_empty()
    {
        s = tail;
    }
    s = s.split('?').next().unwrap_or(s);
    s = s.split('#').next().unwrap_or(s);
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .map(|c| c.to_ascii_uppercase())
        .take(24)
        .collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateServerChannelRequest {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    pub user_limit: u32,
    pub is_private: bool,
    pub allowed_role_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServerChannelRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_private: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_role_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoleRequest {
    pub name: String,
    pub color: String,
    pub permissions_bitmask: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRoleRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions_bitmask: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_server() -> NexusServer {
        NexusServer {
            id: "srv_1".into(),
            name: "Astra Gaming".into(),
            icon_url: String::new(),
            owner_id: "usr_owner".into(),
            created_at: 1_700_000_000_000,
            my_permissions: None,
            categories: Vec::new(),
            roles: vec![
                ServerRole {
                    id: "role_everyone".into(),
                    server_id: "srv_1".into(),
                    name: "@everyone".into(),
                    color: "#94a3b8".into(),
                    position: 0,
                    permissions_bitmask: ServerPermissions::DEFAULT_EVERYONE,
                    is_everyone: true,
                },
                ServerRole {
                    id: "role_vip".into(),
                    server_id: "srv_1".into(),
                    name: "VIP".into(),
                    color: "#f59e0b".into(),
                    position: 5,
                    permissions_bitmask: 0,
                    is_everyone: false,
                },
                ServerRole {
                    id: "role_mod".into(),
                    server_id: "srv_1".into(),
                    name: "Модератор".into(),
                    color: "#a855f7".into(),
                    position: 10,
                    permissions_bitmask: ServerPermissions::MANAGE_CHANNELS
                        | ServerPermissions::KICK_MEMBERS,
                    is_everyone: false,
                },
                ServerRole {
                    id: "role_admin".into(),
                    server_id: "srv_1".into(),
                    name: "Админ".into(),
                    color: "#ef4444".into(),
                    position: 20,
                    permissions_bitmask: ServerPermissions::ADMINISTRATOR,
                    is_everyone: false,
                },
                ServerRole {
                    id: "role_muted_voice".into(),
                    server_id: "srv_1".into(),
                    name: "Слушатель".into(),
                    color: "#38bdf8".into(),
                    position: 2,
                    permissions_bitmask: ServerPermissions::CONNECT_VOICE,
                    is_everyone: false,
                },
            ],
            members: vec![
                ServerMember {
                    server_id: "srv_1".into(),
                    user_id: "usr_owner".into(),
                    nickname: String::new(),
                    joined_at: 1,
                    role_ids: Vec::new(),
                    user: None,
                },
                ServerMember {
                    server_id: "srv_1".into(),
                    user_id: "usr_regular".into(),
                    nickname: String::new(),
                    joined_at: 2,
                    role_ids: Vec::new(),
                    user: None,
                },
                ServerMember {
                    server_id: "srv_1".into(),
                    user_id: "usr_vip".into(),
                    nickname: "VIP Игрок".into(),
                    joined_at: 3,
                    role_ids: vec!["role_vip".into()],
                    user: None,
                },
                ServerMember {
                    server_id: "srv_1".into(),
                    user_id: "usr_mod".into(),
                    nickname: String::new(),
                    joined_at: 4,
                    role_ids: vec!["role_mod".into()],
                    user: None,
                },
                ServerMember {
                    server_id: "srv_1".into(),
                    user_id: "usr_admin".into(),
                    nickname: String::new(),
                    joined_at: 5,
                    role_ids: vec!["role_admin".into()],
                    user: None,
                },
            ],
            channels: Vec::new(),
        }
    }

    #[test]
    fn permission_bitmask_combines_roles_and_enforces_owner_and_admin_grants() {
        let srv = sample_server();
        assert_eq!(srv.abbreviation(), "AG");
        assert_eq!(srv.effective_permissions_for("usr_outsider"), 0);
        assert_eq!(
            srv.effective_permissions_for("usr_owner"),
            ServerPermissions::ALL
        );
        assert_eq!(
            srv.effective_permissions_for("usr_admin"),
            ServerPermissions::ALL
        );

        let mod_perms = srv.effective_permissions_for("usr_mod");
        assert!(ServerPermissions::has(
            mod_perms,
            ServerPermissions::SEND_MESSAGES
        ));
        assert!(ServerPermissions::has(
            mod_perms,
            ServerPermissions::MANAGE_CHANNELS
        ));
        assert!(ServerPermissions::has(
            mod_perms,
            ServerPermissions::KICK_MEMBERS
        ));
        assert!(!ServerPermissions::has(
            mod_perms,
            ServerPermissions::BAN_MEMBERS
        ));
        assert!(!ServerPermissions::has(
            mod_perms,
            ServerPermissions::MANAGE_SERVER
        ));
    }

    #[test]
    fn private_channel_isolation_blocks_unauthorized_users_and_allows_granted_roles() {
        let srv = sample_server();
        let private_vip_ch = NexusChannel {
            id: "ch_vip".into(),
            server_id: Some("srv_1".into()),
            name: "vip-комната".into(),
            kind: "text".into(),
            is_private: true,
            allowed_role_ids: vec!["role_vip".into()],
            ..Default::default()
        };

        assert!(!srv.can_view_channel(&private_vip_ch, "usr_outsider"));
        assert!(!srv.can_view_channel(&private_vip_ch, "usr_regular"));
        assert!(srv.can_view_channel(&private_vip_ch, "usr_vip"));
        assert!(srv.can_view_channel(&private_vip_ch, "usr_mod")); // MANAGE_CHANNELS
        assert!(srv.can_view_channel(&private_vip_ch, "usr_admin")); // ADMINISTRATOR
        assert!(srv.can_view_channel(&private_vip_ch, "usr_owner")); // Owner
    }

    #[test]
    fn voice_channel_user_limit_and_speak_permission_are_strictly_enforced() {
        let mut srv = sample_server();
        // Override @everyone to listener-only (CONNECT_VOICE without SPEAK_VOICE)
        srv.roles[0].permissions_bitmask = ServerPermissions::CONNECT_VOICE;

        let duo_voice = NexusChannel {
            id: "vc_duo".into(),
            server_id: Some("srv_1".into()),
            name: "Дуо 2/2".into(),
            kind: "voice".into(),
            user_limit: 2,
            is_private: false,
            ..Default::default()
        };

        // 1 user inside -> 2nd user can join, but can_speak is false because @everyone lacks SPEAK_VOICE
        let active_one = vec!["usr_vip".to_string()];
        assert_eq!(
            srv.evaluate_voice_join(&duo_voice, "usr_regular", &active_one),
            Ok(false)
        );

        // 2 users inside -> 3rd user rejected with ChannelFull { current: 2, limit: 2 }
        let active_two = vec!["usr_vip".to_string(), "usr_mod".to_string()];
        assert_eq!(
            srv.evaluate_voice_join(&duo_voice, "usr_regular", &active_two),
            Err(VoiceJoinRejectReason::ChannelFull {
                current: 2,
                limit: 2
            })
        );

        // Already-connected user (`usr_vip`) reconnecting when 2/2 is allowed
        assert_eq!(
            srv.evaluate_voice_join(&duo_voice, "usr_vip", &active_two),
            Ok(false)
        );

        // Owner has ALL permissions (including SPEAK_VOICE), allowed when room has space
        assert_eq!(
            srv.evaluate_voice_join(&duo_voice, "usr_owner", &active_one),
            Ok(true)
        );

        // Non-member rejected immediately
        assert_eq!(
            srv.evaluate_voice_join(&duo_voice, "usr_outsider", &[]),
            Err(VoiceJoinRejectReason::NotMember)
        );

        // Unlimited voice channel (`user_limit == 0`) accepts arbitrarily many users
        let unlimited = NexusChannel {
            user_limit: 0,
            ..duo_voice
        };
        let ten_users: Vec<String> = (0..10).map(|i| format!("u_{i}")).collect();
        assert_eq!(
            srv.evaluate_voice_join(&unlimited, "usr_regular", &ten_users),
            Ok(false)
        );
    }

    #[test]
    fn invite_code_normalizer_extracts_code_from_urls_and_raw_tokens() {
        assert_eq!(normalize_invite_code("  a7k9m2qx "), "A7K9M2QX");
        assert_eq!(
            normalize_invite_code("https://arlekin.com.ru/invite/a7k9m2qx?ref=1"),
            "A7K9M2QX"
        );
        assert_eq!(normalize_invite_code("astra://invite/x9p2_z4"), "X9P2_Z4");
    }
}
