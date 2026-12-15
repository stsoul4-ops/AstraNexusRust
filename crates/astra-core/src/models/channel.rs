use serde::{Deserialize, Serialize};

use super::{de_null_default, first_non_empty};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "NexusChannelWire")]
pub struct NexusChannel {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub icon: Option<String>,
    pub owner_id: Option<String>,
    pub admin_ids: Vec<String>,
    pub member_ids: Vec<String>,
    pub created_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexusChannelWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    name: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    owner_id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    admin_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    member_ids: Vec<String>,
    #[serde(default)]
    created_at: Option<i64>,
}

impl From<NexusChannelWire> for NexusChannel {
    fn from(w: NexusChannelWire) -> Self {
        Self {
            id: w.id,
            name: w.name,
            kind: w
                .kind
                .filter(|k| !k.is_empty())
                .unwrap_or_else(default_channel_type),
            icon: w.icon,
            owner_id: w.owner_id,
            admin_ids: w.admin_ids,
            member_ids: w.member_ids,
            created_at: w.created_at,
        }
    }
}

fn default_channel_type() -> String {
    "text".to_string()
}

impl NexusChannel {
    pub fn is_dm(&self) -> bool {
        self.kind == "dm" || self.id.starts_with("dm:")
    }

    pub fn is_saved(&self) -> bool {
        self.kind == "saved" || self.id.starts_with("saved:")
    }

    pub fn is_group(&self) -> bool {
        self.kind == "group" || self.id.starts_with("grp_")
    }

    pub fn is_voice(&self) -> bool {
        self.kind == "voice"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "ChannelSettingsRecordWire")]
pub struct ChannelSettingsRecord {
    pub disappearing_seconds: Option<u32>,
    pub e2ee_enabled: Option<bool>,
    pub read_only: Option<bool>,
    pub slowmode_seconds: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelSettingsRecordWire {
    #[serde(default)]
    disappearing_seconds: Option<u32>,
    #[serde(default)]
    ttl_seconds: Option<u32>,
    #[serde(default)]
    e2ee_enabled: Option<bool>,
    #[serde(default)]
    read_only: Option<bool>,
    #[serde(default)]
    slowmode_seconds: Option<u32>,
    #[serde(default)]
    slowmode: Option<u32>,
}

impl From<ChannelSettingsRecordWire> for ChannelSettingsRecord {
    fn from(w: ChannelSettingsRecordWire) -> Self {
        Self {
            disappearing_seconds: w.disappearing_seconds.or(w.ttl_seconds),
            e2ee_enabled: w.e2ee_enabled,
            read_only: w.read_only,
            slowmode_seconds: w.slowmode_seconds.or(w.slowmode),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "PinnedMessageRecordWire")]
pub struct PinnedMessageRecord {
    pub id: String,
    pub channel_id: String,
    pub author_name: String,
    pub preview_text: String,
    pub timestamp: i64,
    pub pinned_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PinnedMessageRecordWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    channel_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    author_name: String,
    #[serde(default)]
    preview_text: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    timestamp: i64,
    #[serde(default)]
    pinned_at: Option<i64>,
}

impl From<PinnedMessageRecordWire> for PinnedMessageRecord {
    fn from(w: PinnedMessageRecordWire) -> Self {
        Self {
            id: first_non_empty([w.id, w.message_id]),
            channel_id: w.channel_id,
            author_name: w.author_name,
            preview_text: first_non_empty([w.preview_text, w.text]),
            timestamp: w.timestamp,
            pinned_at: w.pinned_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudDraftRecord {
    #[serde(default, deserialize_with = "de_null_default")]
    pub text: String,
    #[serde(default)]
    pub reply_to_id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub updated_at: i64,
}

/// Builds the exact canonical DM channel ID `dm:<minUid>_<maxUid>` used across server & all clients
/// (including as the HKDF `info` parameter in E2EE key derivation!).
pub fn make_dm_channel_id(uid_a: &str, uid_b: &str) -> String {
    let a = uid_a.trim();
    let b = uid_b.trim();
    if a <= b {
        format!("dm:{a}_{b}")
    } else {
        format!("dm:{b}_{a}")
    }
}

pub fn make_saved_channel_id(uid: &str) -> String {
    format!("saved:{}", uid.trim())
}

/// Canonicalizes `dm:<id1>_<id2>` by sorting the two user IDs lexicographically.
/// Handles Astra user IDs that themselves contain underscores (`usr_<ts>_<hex>`).
pub fn canonicalize_channel_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("dm:")
        && let Some((a, b)) = split_dm_pair(rest)
    {
        return make_dm_channel_id(a, b);
    }
    trimmed.to_string()
}

/// Splits `<uidA>_<uidB>` where each Astra user ID typically looks like `usr_<digits>_<hex>`
/// or a simpler identifier.
pub fn split_dm_pair(rest: &str) -> Option<(&str, &str)> {
    // Prefer splitting right before a second `usr_` prefix when present (matches server.js).
    if let Some(idx) = rest.find("_usr_") {
        let a = &rest[..idx];
        let b = &rest[idx + 1..];
        if !a.is_empty() && !b.is_empty() {
            return Some((a, b));
        }
    }
    // Fallback: split on single underscore if there is exactly one.
    let mut parts = rest.split('_');
    let first = parts.next()?;
    let second = parts.next()?;
    if parts.next().is_none() && !first.is_empty() && !second.is_empty() {
        return Some((first, second));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_dm_channel_with_underscored_user_ids() {
        let ch = canonicalize_channel_id("dm:usr_200_bbbb_usr_100_aaaa");
        assert_eq!(ch, "dm:usr_100_aaaa_usr_200_bbbb");
        assert_eq!(canonicalize_channel_id("general"), "general");
        assert_eq!(canonicalize_channel_id("dm:bob_alice"), "dm:alice_bob");
    }
}
