use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusChannel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default = "default_channel_type")]
    pub kind: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub admin_ids: Vec<String>,
    #[serde(default)]
    pub member_ids: Vec<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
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
#[serde(rename_all = "camelCase")]
pub struct ChannelSettingsRecord {
    #[serde(default, alias = "ttlSeconds")]
    pub disappearing_seconds: Option<u32>,
    #[serde(default)]
    pub e2ee_enabled: Option<bool>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default, alias = "slowmode")]
    pub slowmode_seconds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedMessageRecord {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub preview_text: String,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub pinned_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudDraftRecord {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reply_to_id: Option<String>,
    #[serde(default)]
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
