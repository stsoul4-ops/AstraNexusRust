use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{NexusAttachment, NexusUser, de_null_default, first_non_empty};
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
    pub totp_enabled: bool,
}

impl Serialize for AdminUserRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut val = serde_json::to_value(&self.user).map_err(serde::ser::Error::custom)?;
        let sessions_val =
            serde_json::to_value(&self.sessions).map_err(serde::ser::Error::custom)?;
        if let Value::Object(ref mut map) = val {
            map.insert("sessions".to_string(), sessions_val);
            map.insert("totpEnabled".to_string(), Value::Bool(self.totp_enabled));
            val.serialize(serializer)
        } else {
            let mut map = Map::new();
            map.insert("sessions".to_string(), sessions_val);
            map.insert("totpEnabled".to_string(), Value::Bool(self.totp_enabled));
            Value::Object(map).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for AdminUserRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut val = Value::deserialize(deserializer)?;
        let (sessions, totp_enabled): (Vec<AdminUserSessionRecord>, bool) =
            if let Value::Object(ref mut map) = val {
                let s = match map.remove("sessions") {
                    Some(Value::Null) | None => Vec::new(),
                    Some(sv) => serde_json::from_value(sv).map_err(serde::de::Error::custom)?,
                };
                let tfa = map
                    .remove("totpEnabled")
                    .or_else(|| map.remove("totp_enabled"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                (s, tfa)
            } else {
                (Vec::new(), false)
            };
        let user: NexusUser = serde_json::from_value(val).map_err(serde::de::Error::custom)?;
        Ok(Self {
            user,
            sessions,
            totp_enabled,
        })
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "AdminDeleteUserResponseWire")]
pub struct AdminDeleteUserResponse {
    pub success: bool,
    pub deleted_user_id: String,
    pub username: Option<String>,
    pub invalidated_sessions: u32,
    pub username_quarantined_until: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdminDeleteUserResponseWire {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    deleted_user_id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    invalidated_sessions: Option<u32>,
    #[serde(
        default,
        alias = "username_quarantined_until",
        deserialize_with = "de_flexible_expires_at"
    )]
    username_quarantined_until: Option<i64>,
}

impl From<AdminDeleteUserResponseWire> for AdminDeleteUserResponse {
    fn from(w: AdminDeleteUserResponseWire) -> Self {
        Self {
            success: w.success.or(w.ok).unwrap_or(false),
            deleted_user_id: first_non_empty([w.deleted_user_id, w.user_id, w.id]),
            username: w
                .username
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            invalidated_sessions: w.invalidated_sessions.unwrap_or(0),
            username_quarantined_until: w.username_quarantined_until,
        }
    }
}

pub const MIN_USERNAME_LEN: usize = 3;
pub const MAX_USERNAME_LEN: usize = 32;
pub const MIN_PASSWORD_LEN: usize = 8;
pub const MAX_PASSWORD_LEN: usize = 128;
pub const MIN_RESET_CODE_LEN: usize = 6;
pub const MAX_RESET_CODE_LEN: usize = 64;
pub const MIN_RESET_PASSWORD_LEN: usize = MIN_PASSWORD_LEN;
pub const MAX_RESET_PASSWORD_LEN: usize = MAX_PASSWORD_LEN;
pub const USERNAME_RULES_HINT: &str =
    "3–32 символа: a-z, 0-9, _ . - (без . и - по краям, без .. и --)";
pub const PASSWORD_RULES_HINT: &str = "От 8 до 128 символов, не только пробелы";
pub const RESERVED_USERNAMES: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "system",
    "support",
    "astra",
    "deleted",
    "moderator",
    "security",
    "official",
];

fn is_valid_username_syntax(clean_user: &str) -> bool {
    let bytes = clean_user.as_bytes();
    if bytes.len() < MIN_USERNAME_LEN || bytes.len() > MAX_USERNAME_LEN {
        return false;
    }
    let is_alnum_lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let is_middle_allowed = |b: u8| is_alnum_lower(b) || matches!(b, b'_' | b'.' | b'-');
    if !is_alnum_lower(bytes[0]) || !is_alnum_lower(bytes[bytes.len() - 1]) {
        return false;
    }
    if !bytes.iter().copied().all(is_middle_allowed) {
        return false;
    }
    !clean_user.contains("..") && !clean_user.contains("--")
}

/// Validates and normalizes an account username for registration.
pub fn validate_username(raw_username: &str) -> Result<String, String> {
    let clean_user = raw_username.trim().to_ascii_lowercase();
    if clean_user.is_empty() {
        return Err("Введите имя пользователя (логин)".to_string());
    }
    let char_len = clean_user.chars().count();
    if !(MIN_USERNAME_LEN..=MAX_USERNAME_LEN).contains(&char_len) {
        return Err("Логин должен быть от 3 до 32 символов".to_string());
    }
    if !is_valid_username_syntax(&clean_user) {
        return Err(
            "Логин: 3–32 символа (a-z, 0-9, _ . -), без . и - по краям и без .. / --".to_string(),
        );
    }
    if RESERVED_USERNAMES.contains(&clean_user.as_str()) {
        return Err("Этот логин зарезервирован системой".to_string());
    }
    Ok(clean_user)
}

/// Validates a password against the shared 8–128 character, non-whitespace policy.
pub fn validate_password_with_label(password: &str, label: &str) -> Result<(), String> {
    let pass_len = password.chars().count();
    if pass_len < MIN_PASSWORD_LEN {
        return Err(format!(
            "{label} должен содержать минимум {MIN_PASSWORD_LEN} символов"
        ));
    }
    if pass_len > MAX_PASSWORD_LEN {
        return Err(format!(
            "{label} слишком длинный (максимум {MAX_PASSWORD_LEN} символов)"
        ));
    }
    if password.trim().is_empty() {
        return Err(format!("{label} не может состоять только из пробелов"));
    }
    Ok(())
}

/// Validates a registration/account password against the shared password policy.
pub fn validate_password(password: &str) -> Result<(), String> {
    validate_password_with_label(password, "Пароль")
}

/// Validates registration inputs and returns `(clean_display_name, clean_username)`.
pub fn validate_register_inputs(
    display_name: &str,
    username: &str,
    password: &str,
) -> Result<(String, String), String> {
    let clean_user = validate_username(username)?;
    validate_password_with_label(password, "Пароль")?;
    let trimmed_display = display_name.trim();
    let clean_display: String = if trimmed_display.is_empty() {
        clean_user.clone()
    } else {
        trimmed_display.chars().take(48).collect()
    };
    Ok((clean_display, clean_user))
}

pub fn normalize_reset_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

pub fn validate_reset_password_inputs(
    username: &str,
    reset_code: &str,
    new_password: &str,
) -> Result<(String, String), String> {
    let clean_user = username.trim().to_ascii_lowercase();
    if clean_user.is_empty() {
        return Err("Введите имя пользователя (логин)".to_string());
    }
    let clean_code = normalize_reset_code(reset_code);
    if clean_code.is_empty() {
        return Err("Введите одноразовый код сброса".to_string());
    }
    let alnum_count = clean_code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    if alnum_count < MIN_RESET_CODE_LEN || clean_code.len() > MAX_RESET_CODE_LEN {
        return Err("Одноразовый код сброса должен содержать от 6 до 64 символов".to_string());
    }
    validate_password_with_label(new_password, "Новый пароль")?;
    Ok((clean_user, clean_code))
}

fn de_flexible_expires_at<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    let Some(val) = opt else {
        return Ok(None);
    };
    let parsed = match val {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    Ok(parsed.map(|ts| {
        if ts > 0 && ts < 10_000_000_000 {
            ts.saturating_mul(1_000)
        } else {
            ts
        }
    }))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "AdminResetCodeResponseWire")]
pub struct AdminResetCodeResponse {
    pub success: bool,
    pub user_id: String,
    pub reset_code: String,
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub reset_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdminResetCodeResponseWire {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default, rename = "user_id")]
    user_id_snake: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    reset_code: Option<String>,
    #[serde(default, rename = "reset_code")]
    reset_code_snake: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default, deserialize_with = "de_flexible_expires_at")]
    expires_at: Option<i64>,
    #[serde(
        default,
        rename = "expires_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    expires_at_snake: Option<i64>,
    #[serde(default)]
    reset_url: Option<String>,
    #[serde(default, rename = "reset_url")]
    reset_url_snake: Option<String>,
}

impl From<AdminResetCodeResponseWire> for AdminResetCodeResponse {
    fn from(w: AdminResetCodeResponseWire) -> Self {
        Self {
            success: w.success.or(w.ok).unwrap_or(false),
            user_id: first_non_empty([w.user_id, w.user_id_snake, w.id])
                .trim()
                .to_string(),
            reset_code: first_non_empty([w.reset_code, w.reset_code_snake, w.code])
                .trim()
                .to_string(),
            expires_at: w.expires_at.or(w.expires_at_snake),
            reset_url: w
                .reset_url
                .or(w.reset_url_snake)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetPasswordRequest {
    pub username: String,
    pub reset_code: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ResetPasswordResponseWire")]
pub struct ResetPasswordResponse {
    pub success: bool,
    pub message: Option<String>,
    pub invalidated_sessions: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetPasswordResponseWire {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    invalidated_sessions: Option<u32>,
    #[serde(default, rename = "invalidated_sessions")]
    invalidated_sessions_snake: Option<u32>,
    #[serde(default)]
    revoked_sessions: Option<u32>,
}

impl From<ResetPasswordResponseWire> for ResetPasswordResponse {
    fn from(w: ResetPasswordResponseWire) -> Self {
        Self {
            success: w.success.or(w.ok).unwrap_or(false),
            message: w
                .message
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            invalidated_sessions: w
                .invalidated_sessions
                .or(w.invalidated_sessions_snake)
                .or(w.revoked_sessions)
                .unwrap_or(0),
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryCodesStatus {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub remaining: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub total: u32,
    #[serde(
        default,
        alias = "created_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryCodesGenerateResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub codes: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub remaining: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub total: u32,
    #[serde(
        default,
        alias = "created_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "TwoFactorBackupCodesRegenWire")]
pub struct TwoFactorBackupCodesRegenResponse {
    pub ok: bool,
    pub enabled: bool,
    pub backup_codes: Vec<String>,
    pub backup_codes_left: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TwoFactorBackupCodesRegenWire {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    backup_codes: Option<Vec<String>>,
    #[serde(default)]
    backup_codes_left: Option<u32>,
    #[serde(default)]
    backup_codes_remaining: Option<u32>,
}

impl From<TwoFactorBackupCodesRegenWire> for TwoFactorBackupCodesRegenResponse {
    fn from(w: TwoFactorBackupCodesRegenWire) -> Self {
        let codes = w.backup_codes.unwrap_or_default();
        let left = w
            .backup_codes_left
            .or(w.backup_codes_remaining)
            .unwrap_or(codes.len() as u32);
        Self {
            ok: w.ok.unwrap_or(false),
            enabled: w.enabled.unwrap_or(true),
            backup_codes: codes,
            backup_codes_left: left,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "AdminReset2faResponseWire")]
pub struct AdminReset2faResponse {
    pub success: bool,
    pub user_id: String,
    pub username: Option<String>,
    pub invalidated_sessions: u32,
    pub totp_enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdminReset2faResponseWire {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    invalidated_sessions: Option<u32>,
    #[serde(default)]
    totp_enabled: Option<bool>,
}

impl From<AdminReset2faResponseWire> for AdminReset2faResponse {
    fn from(w: AdminReset2faResponseWire) -> Self {
        Self {
            success: w.success.or(w.ok).unwrap_or(false),
            user_id: first_non_empty([w.user_id, w.id]),
            username: w
                .username
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            invalidated_sessions: w.invalidated_sessions.unwrap_or(0),
            totp_enabled: w.totp_enabled.unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsernameAvailabilityResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub available: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub username: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(
        default,
        alias = "released_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    pub released_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrPreviewResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub qr_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub device_info: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub ip: String,
    #[serde(
        default,
        alias = "created_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    pub created_at: Option<i64>,
    #[serde(
        default,
        alias = "expires_at",
        deserialize_with = "de_flexible_expires_at"
    )]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TgAuthConfigResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub bot_username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub bot_url: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub require_tg_verification: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub proxy_enabled: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub proxy_host: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub proxy_port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TgProxyInfo {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub server: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub port: u16,
    #[serde(default, deserialize_with = "de_null_default")]
    pub secret: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub proxy_url: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub domain: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub expires_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub ttl_sec: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub reused: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TgVerifyStartResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub token: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub bot_username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub deep_link: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub expires_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub ttl_sec: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default)]
    pub proxy: Option<TgProxyInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TgVerifyStatusResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub verified: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub expires_at: i64,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TgResetRequestResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub sent: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTelegramStatus {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub linked: bool,
    #[serde(default, deserialize_with = "de_flexible_expires_at")]
    pub linked_at: Option<i64>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub bot_username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub require_tg_verification: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub proxy_enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTelegramLinkStatusResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub linked: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub verified: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub expires_at: i64,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlinkTelegramResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    pub ok: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub linked: bool,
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
            "totpEnabled": true,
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
        assert!(rec.totp_enabled);
        assert_eq!(rec.user.custom_title.as_deref(), Some("Guardian"));
        assert_eq!(rec.sessions.len(), 1);
        assert_eq!(rec.sessions[0].ip, "203.0.113.10");

        let serialized = serde_json::to_value(&rec).expect("serialize admin user");
        let rt: AdminUserRecord = serde_json::from_value(serialized).expect("roundtrip admin user");
        assert_eq!(rt.user.id, rec.user.id);
        assert_eq!(rt.totp_enabled, rec.totp_enabled);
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

        let rec_status: RecoveryCodesStatus = serde_json::from_value(json!({
            "ok": true,
            "remaining": 7,
            "total": 8,
            "createdAt": 1797325010000i64
        }))
        .unwrap();
        assert_eq!(rec_status.remaining, 7);
        assert_eq!(rec_status.total, 8);
        assert_eq!(rec_status.created_at, Some(1797325010000));

        let regen_resp: TwoFactorBackupCodesRegenResponse = serde_json::from_value(json!({
            "ok": true,
            "enabled": true,
            "backupCodes": ["AAAA1111", "BBBB2222"],
            "backupCodesLeft": 2
        }))
        .unwrap();
        assert_eq!(regen_resp.backup_codes.len(), 2);
        assert_eq!(regen_resp.backup_codes_left, 2);

        let reset_2fa_resp: AdminReset2faResponse = serde_json::from_value(json!({
            "success": true,
            "userId": "usr_7",
            "username": "bob",
            "invalidatedSessions": 4,
            "totpEnabled": false
        }))
        .unwrap();
        assert!(reset_2fa_resp.success);
        assert_eq!(reset_2fa_resp.user_id, "usr_7");
        assert_eq!(reset_2fa_resp.invalidated_sessions, 4);
        assert!(!reset_2fa_resp.totp_enabled);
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

    #[test]
    fn reset_code_normalization_validation_and_wire_aliases() {
        assert_eq!(normalize_reset_code("  ab-12 cD\t34\n"), "AB-12CD34");

        assert!(
            validate_reset_password_inputs("   ", "ABCD1234", "secret123")
                .unwrap_err()
                .contains("логин")
        );
        assert!(
            validate_reset_password_inputs("alice", "   ", "secret123")
                .unwrap_err()
                .contains("код сброса")
        );
        assert!(
            validate_reset_password_inputs("alice", "ABC12", "secret123")
                .unwrap_err()
                .contains("от 6 до 64")
        );
        let too_long_code = "A".repeat(MAX_RESET_CODE_LEN + 1);
        assert!(
            validate_reset_password_inputs("alice", &too_long_code, "secret123")
                .unwrap_err()
                .contains("от 6 до 64")
        );
        assert!(
            validate_reset_password_inputs("alice", "ABCD1234", "1234567")
                .unwrap_err()
                .contains("минимум 8")
        );
        assert!(
            validate_reset_password_inputs("alice", "ABCD1234", "        ")
                .unwrap_err()
                .contains("пробелов")
        );
        let too_long_pass = "x".repeat(MAX_RESET_PASSWORD_LEN + 1);
        assert!(
            validate_reset_password_inputs("alice", "ABCD1234", &too_long_pass)
                .unwrap_err()
                .contains("128")
        );

        let (user, code) =
            validate_reset_password_inputs("  Alice  ", "  ab 12 cd 34 ", "NewPass1!")
                .expect("valid inputs");
        assert_eq!(user, "alice");
        assert_eq!(code, "AB12CD34");

        // Shared username & password policy tests
        assert!(validate_username("   ").is_err());
        assert!(validate_username("ab").is_err());
        assert!(validate_username(&"a".repeat(33)).is_err());
        assert!(validate_username(".alice").is_err());
        assert!(validate_username("alice.").is_err());
        assert!(validate_username("-alice").is_err());
        assert!(validate_username("alice-").is_err());
        assert!(validate_username("_alice").is_err());
        assert!(validate_username("alice_").is_err());
        assert!(validate_username("al..ice").is_err());
        assert!(validate_username("al--ice").is_err());
        assert!(validate_username("alice$").is_err());
        for reserved in RESERVED_USERNAMES {
            assert!(
                validate_username(reserved)
                    .unwrap_err()
                    .contains("зарезервирован"),
                "reserved username {reserved} must fail"
            );
        }
        assert!(
            validate_username("  ADMIN  ")
                .unwrap_err()
                .contains("зарезервирован")
        );
        assert_eq!(
            validate_username("  Alice_77-a.b  ").unwrap(),
            "alice_77-a.b"
        );

        assert!(
            validate_password("1234567")
                .unwrap_err()
                .contains("минимум 8")
        );
        assert!(
            validate_password("        ")
                .unwrap_err()
                .contains("пробелов")
        );
        assert!(
            validate_password(&"p".repeat(129))
                .unwrap_err()
                .contains("128")
        );
        validate_password("Pass1234").expect("8-char password should pass");

        let (disp, uname) = validate_register_inputs("  ", " Bob_1 ", "Secret123").unwrap();
        assert_eq!(disp, "bob_1");
        assert_eq!(uname, "bob_1");

        let del_quar: AdminDeleteUserResponse = serde_json::from_str(
            r#"{"success":true,"deletedUserId":"usr_9","username":"bob","invalidatedSessions":2,"usernameQuarantinedUntil":1700000500}"#,
        )
        .unwrap();
        assert_eq!(del_quar.username_quarantined_until, Some(1_700_000_500_000));

        let admin_camel: AdminResetCodeResponse = serde_json::from_str(
            r#"{"success":true,"userId":"usr_42","resetCode":"ZXCV9876","expiresAt":1700000000,"resetUrl":"https://arlekin.com.ru/reset?u=bob&code=ZXCV9876"}"#,
        )
        .unwrap();
        assert!(admin_camel.success);
        assert_eq!(admin_camel.user_id, "usr_42");
        assert_eq!(admin_camel.reset_code, "ZXCV9876");
        assert_eq!(admin_camel.expires_at, Some(1_700_000_000_000));
        assert_eq!(
            admin_camel.reset_url.as_deref(),
            Some("https://arlekin.com.ru/reset?u=bob&code=ZXCV9876")
        );

        let admin_alias: AdminResetCodeResponse = serde_json::from_str(
            r#"{"ok":true,"id":"usr_99","code":"QWER1234","expires_at":"1700000100123","reset_url":"  https://arlekin.com.ru/reset?u=alice&code=QWER1234  "}"#,
        )
        .unwrap();
        assert!(admin_alias.success);
        assert_eq!(admin_alias.user_id, "usr_99");
        assert_eq!(admin_alias.reset_code, "QWER1234");
        assert_eq!(admin_alias.expires_at, Some(1_700_000_100_123));
        assert_eq!(
            admin_alias.reset_url.as_deref(),
            Some("https://arlekin.com.ru/reset?u=alice&code=QWER1234")
        );

        let reset_ok: ResetPasswordResponse = serde_json::from_str(
            r#"{"ok":true,"message":"  Пароль обновлён  ","revokedSessions":4}"#,
        )
        .unwrap();
        assert!(reset_ok.success);
        assert_eq!(reset_ok.message.as_deref(), Some("Пароль обновлён"));
        assert_eq!(reset_ok.invalidated_sessions, 4);

        let tg_cfg: TgAuthConfigResponse = serde_json::from_str(
            r#"{"ok":true,"botUsername":"astra_bot","botUrl":"https://t.me/astra_bot","requireTgVerification":true,"proxyEnabled":true,"proxyHost":"31.57.13.130","proxyPort":4443}"#,
        )
        .unwrap();
        assert!(tg_cfg.require_tg_verification);
        assert!(tg_cfg.proxy_enabled);
        assert_eq!(tg_cfg.proxy_port, 4443);

        let tg_st: UserTelegramStatus = serde_json::from_str(
            r#"{"ok":true,"linked":true,"linkedAt":1797836000000,"botUsername":"astra_bot","requireTgVerification":false,"proxyEnabled":true}"#,
        )
        .unwrap();
        assert!(tg_st.linked);
        assert_eq!(tg_st.linked_at, Some(1_797_836_000_000));
        let re_json = serde_json::to_string(&tg_st).unwrap();
        assert!(!re_json.contains("phone"));
    }
}
