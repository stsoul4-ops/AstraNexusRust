use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{NexusAttachment, NexusUser, de_null_default};
use crate::models::ActiveSessionRecord;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProfileRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banner_preset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banner_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_emoji: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_role_badge: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserSessionRecord {
    #[serde(default, deserialize_with = "de_null_default")]
    pub device_info: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub ip: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub last_seen: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminUserRecord {
    pub user: NexusUser,
    pub sessions: Vec<AdminUserSessionRecord>,
}

impl Serialize for AdminUserRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut val = serde_json::to_value(&self.user).map_err(serde::ser::Error::custom)?;
        let sessions_val =
            serde_json::to_value(&self.sessions).map_err(serde::ser::Error::custom)?;
        if let Value::Object(ref mut map) = val {
            map.insert("sessions".to_string(), sessions_val);
            val.serialize(serializer)
        } else {
            let mut map = Map::new();
            map.insert("sessions".to_string(), sessions_val);
            Value::Object(map).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for AdminUserRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut val = Value::deserialize(deserializer)?;
        let sessions: Vec<AdminUserSessionRecord> = if let Value::Object(ref mut map) = val {
            match map.remove("sessions") {
                Some(Value::Null) | None => Vec::new(),
                Some(sv) => serde_json::from_value(sv).map_err(serde::de::Error::custom)?,
            }
        } else {
            Vec::new()
        };
        let user: NexusUser = serde_json::from_value(val).map_err(serde::de::Error::custom)?;
        Ok(Self { user, sessions })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminToggleBanResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub success: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub is_banned: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ServerDiskHealthWire")]
pub struct ServerDiskHealth {
    pub total_gb: f64,
    pub used_gb: f64,
    pub avail_gb: f64,
    pub use_percent: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerDiskHealthWire {
    #[serde(default)]
    total_gb: Option<f64>,
    #[serde(default)]
    used_gb: Option<f64>,
    #[serde(default)]
    avail_gb: Option<f64>,
    #[serde(default)]
    use_percent: Option<f64>,
    #[serde(default)]
    percent: Option<f64>,
}

impl From<ServerDiskHealthWire> for ServerDiskHealth {
    fn from(w: ServerDiskHealthWire) -> Self {
        Self {
            total_gb: w.total_gb.unwrap_or(0.0),
            used_gb: w.used_gb.unwrap_or(0.0),
            avail_gb: w.avail_gb.unwrap_or(0.0),
            use_percent: w.use_percent.or(w.percent).unwrap_or(0.0),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ServerCountsHealthWire")]
pub struct ServerCountsHealth {
    pub users: u64,
    pub online_users: u64,
    pub sockets: u64,
    pub messages: u64,
    pub channels: u64,
    pub groups: u64,
    pub uploads: u64,
    pub active_voice_rooms: u64,
    pub active_calls: u64,
    pub db_size_bytes: u64,
    pub uploads_size_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerCountsHealthWire {
    #[serde(default)]
    users: Option<u64>,
    #[serde(default)]
    users_count: Option<u64>,
    #[serde(default)]
    online_users: Option<u64>,
    #[serde(default)]
    online_count: Option<u64>,
    #[serde(default)]
    online: Option<u64>,
    #[serde(default)]
    sockets: Option<u64>,
    #[serde(default)]
    messages: Option<u64>,
    #[serde(default)]
    messages_count: Option<u64>,
    #[serde(default)]
    channels: Option<u64>,
    #[serde(default)]
    channels_count: Option<u64>,
    #[serde(default)]
    groups: Option<u64>,
    #[serde(default)]
    groups_count: Option<u64>,
    #[serde(default)]
    uploads: Option<u64>,
    #[serde(default)]
    active_voice_rooms: Option<u64>,
    #[serde(default)]
    active_calls: Option<u64>,
    #[serde(default)]
    db_size_bytes: Option<u64>,
    #[serde(default)]
    uploads_size_bytes: Option<u64>,
}

impl From<ServerCountsHealthWire> for ServerCountsHealth {
    fn from(w: ServerCountsHealthWire) -> Self {
        Self {
            users: w.users.or(w.users_count).unwrap_or(0),
            online_users: w.online_users.or(w.online_count).or(w.online).unwrap_or(0),
            sockets: w.sockets.unwrap_or(0),
            messages: w.messages.or(w.messages_count).unwrap_or(0),
            channels: w.channels.or(w.channels_count).unwrap_or(0),
            groups: w.groups.or(w.groups_count).unwrap_or(0),
            uploads: w.uploads.unwrap_or(0),
            active_voice_rooms: w.active_voice_rooms.unwrap_or(0),
            active_calls: w.active_calls.unwrap_or(0),
            db_size_bytes: w.db_size_bytes.unwrap_or(0),
            uploads_size_bytes: w.uploads_size_bytes.unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerBackupItem {
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub size_bytes: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ServerHealthReportWire")]
pub struct ServerHealthReport {
    pub ok: bool,
    pub web_build: Option<String>,
    pub uptime_sec: u64,
    pub os_uptime_sec: u64,
    pub cpu_count: u32,
    pub cpu_percent: f64,
    pub load_avg: Vec<f64>,
    pub mem_total_mb: u64,
    pub mem_used_mb: u64,
    pub mem_percent: u64,
    pub disk: ServerDiskHealth,
    pub sqlite_size_bytes: u64,
    pub db_size_bytes: u64,
    pub uploads_count: u64,
    pub uploads_size_bytes: u64,
    pub uploads_size_mb: f64,
    pub counts: ServerCountsHealth,
    pub services: HashMap<String, String>,
    pub backups: Vec<ServerBackupItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerHealthReportWire {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    web_build: Option<String>,
    #[serde(default)]
    uptime_sec: Option<u64>,
    #[serde(default)]
    os_uptime_sec: Option<u64>,
    #[serde(default)]
    cpu_count: Option<u32>,
    #[serde(default)]
    cpu_cores: Option<u32>,
    #[serde(default)]
    cpu_percent: Option<f64>,
    #[serde(default)]
    load_avg: Option<Vec<f64>>,
    #[serde(default)]
    mem_total_mb: Option<u64>,
    #[serde(default)]
    ram_total_mb: Option<u64>,
    #[serde(default)]
    mem_used_mb: Option<u64>,
    #[serde(default)]
    ram_used_mb: Option<u64>,
    #[serde(default)]
    mem_percent: Option<u64>,
    #[serde(default)]
    ram_percent: Option<u64>,
    #[serde(default)]
    disk: Option<ServerDiskHealth>,
    #[serde(default)]
    sqlite_size_bytes: Option<u64>,
    #[serde(default)]
    db_size_bytes: Option<u64>,
    #[serde(default)]
    uploads_count: Option<u64>,
    #[serde(default)]
    uploads_size_bytes: Option<u64>,
    #[serde(default)]
    uploads_size_mb: Option<f64>,
    #[serde(default)]
    counts: Option<ServerCountsHealth>,
    #[serde(default)]
    stats: Option<ServerCountsHealth>,
    #[serde(default)]
    services: Option<HashMap<String, String>>,
    #[serde(default)]
    backups: Option<Vec<ServerBackupItem>>,
}

impl From<ServerHealthReportWire> for ServerHealthReport {
    fn from(w: ServerHealthReportWire) -> Self {
        Self {
            ok: w.ok.unwrap_or(false),
            web_build: w.web_build,
            uptime_sec: w.uptime_sec.unwrap_or(0),
            os_uptime_sec: w.os_uptime_sec.unwrap_or(0),
            cpu_count: w.cpu_count.or(w.cpu_cores).unwrap_or(0),
            cpu_percent: w.cpu_percent.unwrap_or(0.0),
            load_avg: w.load_avg.unwrap_or_default(),
            mem_total_mb: w.mem_total_mb.or(w.ram_total_mb).unwrap_or(0),
            mem_used_mb: w.mem_used_mb.or(w.ram_used_mb).unwrap_or(0),
            mem_percent: w.mem_percent.or(w.ram_percent).unwrap_or(0),
            disk: w.disk.unwrap_or_default(),
            sqlite_size_bytes: w.sqlite_size_bytes.unwrap_or(0),
            db_size_bytes: w.db_size_bytes.unwrap_or(0),
            uploads_count: w.uploads_count.unwrap_or(0),
            uploads_size_bytes: w.uploads_size_bytes.unwrap_or(0),
            uploads_size_mb: w.uploads_size_mb.unwrap_or(0.0),
            counts: w.counts.or(w.stats).unwrap_or_default(),
            services: w.services.unwrap_or_default(),
            backups: w.backups.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerBackupResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub success: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub backups: Vec<ServerBackupItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum FeedbackCategory {
    #[default]
    Idea,
    Bug,
    #[serde(other)]
    Other,
}

impl FeedbackCategory {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            FeedbackCategory::Idea => "idea",
            FeedbackCategory::Bug => "bug",
            FeedbackCategory::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum FeedbackStatus {
    #[default]
    Open,
    Answered,
    Resolved,
}

impl FeedbackStatus {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            FeedbackStatus::Open => "open",
            FeedbackStatus::Answered => "answered",
            FeedbackStatus::Resolved => "resolved",
        }
    }
}

fn de_feedback_status_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<FeedbackStatus, D::Error> {
    let raw = Option::<String>::deserialize(deserializer)?.unwrap_or_default();
    Ok(match raw.trim().to_ascii_lowercase().as_str() {
        "answered" => FeedbackStatus::Answered,
        "resolved" => FeedbackStatus::Resolved,
        _ => FeedbackStatus::Open,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackReply {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub author_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub display_name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub avatar: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub is_developer: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub text: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub attachments: Vec<NexusAttachment>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub timestamp: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackTicket {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub user_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub display_name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub avatar: String,
    #[serde(default)]
    pub category: FeedbackCategory,
    #[serde(default, deserialize_with = "de_feedback_status_lenient")]
    pub status: FeedbackStatus,
    #[serde(default, deserialize_with = "de_null_default")]
    pub text: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub attachments: Vec<NexusAttachment>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub replies: Vec<FeedbackReply>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub created_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub updated_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub unread_by_user: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub unread_by_dev: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackListResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub tickets: Vec<FeedbackTicket>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub unread_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFeedbackRequest {
    pub text: String,
    pub category: FeedbackCategory,
    #[serde(default)]
    pub attachments: Vec<NexusAttachment>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyFeedbackRequest {
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<NexusAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<FeedbackStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeSessionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoke_all_others: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeSessionsResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub success: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub revoked_count: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub sessions: Vec<ActiveSessionRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "TwoFactorStatusWire")]
pub struct TwoFactorStatus {
    pub ok: bool,
    pub enabled: bool,
    pub backup_codes_left: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TwoFactorStatusWire {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    backup_codes_left: Option<u32>,
    #[serde(default)]
    backup_codes_remaining: Option<u32>,
}

impl From<TwoFactorStatusWire> for TwoFactorStatus {
    fn from(w: TwoFactorStatusWire) -> Self {
        Self {
            ok: w.ok.unwrap_or(false),
            enabled: w.enabled.unwrap_or(false),
            backup_codes_left: w
                .backup_codes_left
                .or(w.backup_codes_remaining)
                .unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorSetupPayload {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub secret_base32: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub otpauth_url: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub backup_codes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;
    use serde_json::json;

    #[test]
    fn admin_user_record_deserializes_live_server_shape_and_roundtrips() {
        let payload = json!({
            "id": "usr_42",
            "username": "alice",
            "displayName": "Alice",
            "avatar": "/uploads/avatars/a.png",
            "customAvatarUrl": "",
            "role": "moderator",
            "customTitle": "Guardian",
            "customTitleColor": "#38BDF8",
            "hideRoleBadge": false,
            "lastSeen": 1797325010929i64,
            "isBanned": false,
            "createdAt": 1794136457519i64,
            "unknownFutureField": "ignored",
            "sessions": [
                {
                    "deviceInfo": "Windows Desktop 2.0.1",
                    "ip": "203.0.113.10",
                    "lastSeen": 1797325010929i64
                }
            ]
        });

        let rec: AdminUserRecord = serde_json::from_value(payload).expect("deserialize admin user");
        assert_eq!(rec.user.id, "usr_42");
        assert_eq!(rec.user.role, "moderator");
        assert_eq!(rec.user.custom_title.as_deref(), Some("Guardian"));
        assert_eq!(rec.sessions.len(), 1);
        assert_eq!(rec.sessions[0].ip, "203.0.113.10");

        let serialized = serde_json::to_value(&rec).expect("serialize admin user");
        let rt: AdminUserRecord = serde_json::from_value(serialized).expect("roundtrip admin user");
        assert_eq!(rt.user.id, rec.user.id);
        assert_eq!(rt.sessions, rec.sessions);
    }

    #[test]
    fn server_health_feedback_and_security_models_tolerate_nulls_and_extra_fields() {
        let health_json = json!({
            "ok": true,
            "webBuild": "build-46",
            "uptimeSec": 3600,
            "osUptimeSec": 86400,
            "cpuCount": 4,
            "cpuPercent": 12.5,
            "loadAvg": [0.25, 0.30, 0.28],
            "memTotalMb": 8192,
            "memUsedMb": 2048,
            "memPercent": 25,
            "disk": { "totalGb": 80.5, "usedGb": 22.1, "availGb": 58.4, "usePercent": 27 },
            "sqliteSizeBytes": 4096000,
            "dbSizeBytes": 4096000,
            "uploadsCount": 18,
            "uploadsSizeBytes": 12345678,
            "uploadsSizeMb": 11.77,
            "counts": {
                "users": 15,
                "onlineUsers": 4,
                "sockets": 6,
                "messages": 512,
                "channels": 5,
                "groups": 2,
                "activeVoiceRooms": 1,
                "activeCalls": 0
            },
            "services": {
                "astra-nexus": "active",
                "nginx": "active",
                "livekit-server": "active"
            },
            "backups": [
                { "name": "astra-2026-12-19.sqlite.gz", "sizeBytes": 102400, "createdAt": 1797325000000i64 }
            ]
        });
        let health: ServerHealthReport = serde_json::from_value(health_json).expect("health");
        assert!(health.ok);
        assert_eq!(health.counts.users, 15);
        assert_eq!(
            health.services.get("astra-nexus").map(String::as_str),
            Some("active")
        );
        assert_eq!(health.backups.len(), 1);

        // Live server emits both canonical and legacy alias keys simultaneously
        let dual_alias_health = json!({
            "ok": true,
            "cpuCount": 4,
            "cpuCores": 4,
            "cpuPercent": 15.2,
            "memTotalMb": 8192,
            "ramTotalMb": 8192,
            "memUsedMb": 3072,
            "ramUsedMb": 3072,
            "memPercent": 38,
            "ramPercent": 38,
            "disk": { "totalGb": 80.0, "usedGb": 25.0, "availGb": 55.0, "usePercent": 31, "percent": 31 },
            "counts": {
                "users": 15,
                "usersCount": 15,
                "onlineUsers": 2,
                "online": 2,
                "onlineCount": 2,
                "messages": 600,
                "messagesCount": 600
            },
            "stats": {
                "users": 15,
                "usersCount": 15,
                "onlineUsers": 2,
                "messages": 600
            }
        });
        let dual: ServerHealthReport =
            serde_json::from_value(dual_alias_health).expect("dual-alias health must succeed");
        assert_eq!(dual.cpu_count, 4);
        assert_eq!(dual.mem_total_mb, 8192);
        assert_eq!(dual.disk.use_percent, 31.0);
        assert_eq!(dual.counts.users, 15);
        assert_eq!(dual.counts.online_users, 2);
        assert_eq!(dual.counts.messages, 600);

        let fb_json = json!({
            "ok": true,
            "unreadCount": 2,
            "tickets": [{
                "id": "fb_1",
                "userId": "usr_1",
                "username": "alice",
                "displayName": "Alice",
                "avatar": "🦊",
                "category": "bug",
                "status": "answered",
                "text": "Пример тикета",
                "attachments": null,
                "replies": [{
                    "id": "fbr_1",
                    "authorId": "usr_dev",
                    "username": "arlekin",
                    "displayName": "Arlekin",
                    "avatar": "⚡",
                    "isDeveloper": true,
                    "text": "Исправлено",
                    "attachments": [],
                    "timestamp": 1797325010000i64
                }],
                "createdAt": 1797325000000i64,
                "updatedAt": 1797325010000i64,
                "unreadByUser": true,
                "unreadByDev": false
            }]
        });
        let fb: FeedbackListResponse = serde_json::from_value(fb_json).expect("feedback list");
        assert_eq!(fb.unread_count, 2);
        assert_eq!(fb.tickets[0].category, FeedbackCategory::Bug);
        assert_eq!(fb.tickets[0].status, FeedbackStatus::Answered);
        assert_eq!(fb.tickets[0].replies.len(), 1);

        let tfa_status: TwoFactorStatus =
            serde_json::from_value(json!({ "ok": true, "enabled": true, "backupCodesLeft": 8 }))
                .expect("2fa status");
        assert!(tfa_status.enabled);
        assert_eq!(tfa_status.backup_codes_left, 8);

        let tfa_setup: TwoFactorSetupPayload = serde_json::from_value(json!({
            "ok": true,
            "secretBase32": "JBSWY3DPEHPK3PXP",
            "otpauthUrl": "otpauth://totp/AstraNexus:alice?secret=JBSWY3DPEHPK3PXP",
            "backupCodes": ["A1B2C3D4", "E5F6A7B8"]
        }))
        .expect("2fa setup");
        assert_eq!(tfa_setup.backup_codes.len(), 2);

        let revoke_resp: RevokeSessionsResponse = serde_json::from_value(json!({
            "success": true,
            "revokedCount": 2,
            "sessions": [{
                "id": "sess_cur",
                "deviceInfo": "Windows Desktop",
                "ip": "127.0.0.1",
                "lastSeen": 1797325010000i64,
                "createdAt": 1797320000000i64,
                "isCurrent": true
            }]
        }))
        .expect("revoke sessions");
        assert_eq!(revoke_resp.revoked_count, 2);
        assert!(revoke_resp.sessions[0].is_current);
    }

    #[test]
    fn core_error_api_message_extracts_server_json_error() {
        let err = CoreError::HttpStatus {
            status: 400,
            body: r#"{"error":"Текущий пароль указан неверно"}"#.into(),
        };
        assert_eq!(err.api_error_message(), "Текущий пароль указан неверно");

        let html_err = CoreError::HttpStatus {
            status: 502,
            body: "<html>Bad Gateway</html>".into(),
        };
        assert_eq!(html_err.api_error_message(), "Ошибка сервера (HTTP 502)");
    }
}
