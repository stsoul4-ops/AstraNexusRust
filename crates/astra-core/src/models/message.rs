use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const VIEW_ONCE_CONSUMED_TEXT: &str = "🔥 Одноразовое сообщение просмотрено";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusAttachment {
    #[serde(default, alias = "fileUrl")]
    pub url: String,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub mp4_url: Option<String>,
    #[serde(default)]
    pub blur_data_url: Option<String>,
    #[serde(default)]
    pub spoiler: Option<bool>,
    #[serde(default)]
    pub encrypted: Option<bool>,
    #[serde(default)]
    pub view_once: Option<bool>,
    #[serde(default)]
    pub uncompressed: Option<bool>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub file_type: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct E2eeAttachmentMetaItem {
    pub k: String,
    pub iv: String,
    #[serde(default = "default_octet_stream")]
    pub mime: String,
    #[serde(default = "default_file_name")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blur: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoiler: Option<bool>,
}

fn default_octet_stream() -> String {
    "application/octet-stream".to_string()
}

fn default_file_name() -> String {
    "file".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct E2eeDeviceEnvelope {
    pub iv: String,
    pub ct: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct E2eeEnvelope {
    #[serde(default = "default_e2ee_alg")]
    pub alg: String,
    pub iv: String,
    pub ct: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_pub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_pub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelopes: Option<HashMap<String, E2eeDeviceEnvelope>>,
}

fn default_e2ee_alg() -> String {
    "P256-AES256GCM".to_string()
}

/// Defensive poll option supporting both `count` and legacy `votes` / `voterIds` aliases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollOption {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, alias = "voters")]
    pub voter_ids: Vec<String>,
    #[serde(default, alias = "votes")]
    pub count: u32,
}

/// Defensive poll DTO supporting legacy/cross-client aliases (`multiple`/`multipleChoice`/`allowMultiple`,
/// `anonymous`/`isAnonymous`, `closed`/`isClosed`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusPoll {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub options: Vec<PollOption>,
    #[serde(default, alias = "multipleChoice", alias = "allowMultiple")]
    pub multiple: bool,
    #[serde(default, alias = "isAnonymous")]
    pub anonymous: bool,
    #[serde(default, alias = "isClosed")]
    pub closed: bool,
    #[serde(default)]
    pub closed_at: Option<i64>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub total_votes: u32,
    #[serde(default)]
    pub my_option_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallInfoData {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub failed_connect: Option<bool>,
    #[serde(default)]
    pub with_video: bool,
    #[serde(default)]
    pub duration_sec: u32,
    #[serde(default)]
    pub caller_id: String,
    #[serde(default)]
    pub caller_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedFromInfo {
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub channel_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyToInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub snippet: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfo {
    #[serde(default)]
    pub reply_count: u32,
    #[serde(default)]
    pub last_reply_at: i64,
    #[serde(default)]
    pub participant_ids: Vec<String>,
    #[serde(default)]
    pub last_snippet: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicTacToeGame {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub board: Vec<Option<String>>,
    #[serde(default)]
    pub x_user_id: String,
    #[serde(default)]
    pub x_name: Option<String>,
    #[serde(default)]
    pub o_user_id: Option<String>,
    #[serde(default)]
    pub o_name: Option<String>,
    #[serde(default)]
    pub turn: String,
    #[serde(default)]
    pub winner: Option<String>,
    #[serde(default)]
    pub winning_line: Vec<u8>,
}

/// Optional nested `user` block sent by certain older backend / webhook payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedMessageAuthor {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default, alias = "name")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryState {
    Sending,
    Queued,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default, alias = "name")]
    pub display_name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub custom_title_color: Option<String>,
    #[serde(default)]
    pub hide_role_badge: Option<bool>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub attachment: Option<NexusAttachment>,
    #[serde(default)]
    pub attachments: Option<Vec<NexusAttachment>>,
    #[serde(default)]
    pub client_temp_id: Option<String>,
    #[serde(default)]
    pub edited_text: Option<String>,
    #[serde(default)]
    pub edited_at: Option<i64>,
    #[serde(default)]
    pub reactions: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    pub call_info: Option<CallInfoData>,
    #[serde(default)]
    pub forwarded_from: Option<ForwardedFromInfo>,
    #[serde(default)]
    pub reply_to: Option<ReplyToInfo>,
    #[serde(default)]
    pub e2ee: Option<E2eeEnvelope>,
    #[serde(default)]
    pub ttl_seconds: Option<u32>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub transcript: Option<String>,
    #[serde(default)]
    pub mentions: Option<Vec<String>>,
    #[serde(default)]
    pub silent: Option<bool>,
    #[serde(default)]
    pub poll: Option<NexusPoll>,
    #[serde(default)]
    pub thread_info: Option<ThreadInfo>,
    #[serde(default)]
    pub thread_root_id: Option<String>,
    #[serde(default)]
    pub view_once: Option<bool>,
    #[serde(default)]
    pub view_once_consumed: Option<bool>,
    #[serde(default)]
    pub view_once_consumed_by: Option<Vec<String>>,
    #[serde(default)]
    pub game: Option<TicTacToeGame>,

    /// Nested legacy author object (normalized into top-level fields via `normalize()`).
    #[serde(default, skip_serializing)]
    pub user: Option<EmbeddedMessageAuthor>,

    /// RAM-only decrypted plaintext & E2EE attachment metadata — NEVER persisted to disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decrypted_text: Option<String>,
    #[serde(
        default,
        rename = "_deliveryState",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_state: Option<DeliveryState>,
    #[serde(
        default,
        rename = "_deliveryError",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_error: Option<String>,
    #[serde(
        default,
        rename = "_e2eeAttMeta",
        skip_serializing_if = "Option::is_none"
    )]
    pub e2ee_att_meta: Option<Vec<E2eeAttachmentMetaItem>>,
}

impl NexusMessage {
    /// Normalizes legacy nested `user` fields into flat top-level fields and computes `poll.total_votes`
    /// if omitted by an older payload.
    pub fn normalize(mut self) -> Self {
        if let Some(u) = self.user.take() {
            if self.user_id.is_empty()
                && let Some(id) = u.id
            {
                self.user_id = id;
            }
            if self.username.is_none() {
                self.username = u.username;
            }
            if self.display_name.is_empty()
                && let Some(name) = u.display_name
            {
                self.display_name = name;
            }
            if self.avatar.is_empty()
                && let Some(av) = u.avatar
            {
                self.avatar = av;
            }
            if self.role.is_empty()
                && let Some(role) = u.role
            {
                self.role = role;
            }
        }
        if self.role.is_empty() {
            self.role = "user".to_string();
        }
        if let Some(poll) = self.poll.as_mut() {
            for opt in &mut poll.options {
                if opt.count == 0 && !opt.voter_ids.is_empty() {
                    opt.count = opt.voter_ids.len() as u32;
                }
            }
            if poll.total_votes == 0 {
                poll.total_votes = poll.options.iter().map(|o| o.count).sum();
            }
        }
        self
    }

    pub fn is_e2ee(&self) -> bool {
        self.e2ee
            .as_ref()
            .is_some_and(|e| !e.iv.is_empty() && !e.ct.is_empty())
    }

    /// Matches `isViewOnceMessage()` in `AstraNexusWindows/src/utils/viewOnceResolve.ts` (WIN-2 v1.4.19).
    pub fn is_view_once(&self) -> bool {
        if self.view_once.unwrap_or(false) {
            return true;
        }
        if self
            .attachment
            .as_ref()
            .is_some_and(|a| a.view_once.unwrap_or(false))
        {
            return true;
        }
        self.attachments
            .as_ref()
            .is_some_and(|list| list.iter().any(|a| a.view_once.unwrap_or(false)))
    }

    /// Returns the effective display text for UI rendering (RAM-decrypted E2EE text > edited text > raw text).
    pub fn display_text(&self) -> &str {
        if let Some(dec) = self.decrypted_text.as_deref() {
            return dec;
        }
        if let Some(edited) = self.edited_text.as_deref() {
            return edited;
        }
        &self.text
    }

    /// Matches `scrubConsumedViewOnceMessage()` (WIN-2 v1.4.19): wipes plaintext, E2EE keys/envelopes,
    /// and media URLs once a View-Once message has been consumed.
    pub fn scrub_consumed_view_once(&self, next_consumed_by: Option<Vec<String>>) -> Self {
        let mut scrubbed = self.clone();
        scrubbed.view_once = Some(true);
        scrubbed.view_once_consumed = Some(true);
        if let Some(by) = next_consumed_by {
            scrubbed.view_once_consumed_by = Some(by);
        }
        scrubbed.text = VIEW_ONCE_CONSUMED_TEXT.to_string();
        scrubbed.edited_text = None;
        scrubbed.decrypted_text = None;
        scrubbed.e2ee_att_meta = None;
        scrubbed.e2ee = None;
        if let Some(att) = scrubbed.attachment.as_mut() {
            scrub_view_once_attachment(att);
        }
        if let Some(atts) = scrubbed.attachments.as_mut() {
            for att in atts {
                scrub_view_once_attachment(att);
            }
        }
        scrubbed
    }

    /// Security invariant before writing ANY message into SQLite:
    /// - Always strips RAM-only `decrypted_text` and `_e2eeAttMeta`.
    /// - For E2EE messages, scrubs decrypted filenames/mimes/previews back to encrypted placeholders.
    /// - For View-Once messages (consumed OR unconsumed), strips caption text and direct media URLs.
    pub fn scrub_for_offline_storage(&self) -> Self {
        let mut clean = self.clone();
        clean.decrypted_text = None;
        clean.e2ee_att_meta = None;

        if clean.is_e2ee() {
            clean.edited_text = None;
            if let Some(att) = clean.attachment.as_mut() {
                scrub_e2ee_attachment_meta(att);
            }
            if let Some(atts) = clean.attachments.as_mut() {
                for att in atts {
                    scrub_e2ee_attachment_meta(att);
                }
            }
        }

        if clean.is_view_once() {
            if clean.view_once_consumed.unwrap_or(false) {
                return clean.scrub_consumed_view_once(None);
            }
            clean.text = "🔥 Одноразовое сообщение".to_string();
            clean.edited_text = None;
            if let Some(att) = clean.attachment.as_mut() {
                scrub_view_once_attachment(att);
            }
            if let Some(atts) = clean.attachments.as_mut() {
                for att in atts {
                    scrub_view_once_attachment(att);
                }
            }
        }

        clean
    }
}

fn scrub_view_once_attachment(att: &mut NexusAttachment) {
    att.url.clear();
    att.thumb_url = None;
    att.mp4_url = None;
    att.blur_data_url = None;
    att.view_once = Some(true);
}

fn scrub_e2ee_attachment_meta(att: &mut NexusAttachment) {
    if att.encrypted.unwrap_or(false) {
        att.file_name = Some("encrypted.bin".to_string());
        att.file_type = Some("application/AstraE2EE".to_string());
        att.blur_data_url = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_poll_aliases_and_nested_user() {
        let raw = r#"{
            "id": "msg_1",
            "channelId": "general",
            "text": "Vote!",
            "timestamp": 1730000000000,
            "user": { "id": "usr_1", "name": "Alice", "avatar": "🦊", "role": "developer" },
            "poll": {
                "id": "poll_1",
                "question": "Rust or Electron?",
                "multipleChoice": true,
                "isAnonymous": false,
                "isClosed": false,
                "options": [
                    { "id": "o1", "text": "Rust GPUI", "votes": 5, "voters": ["usr_1"] },
                    { "id": "o2", "text": "Electron", "count": 1 }
                ]
            }
        }"#;

        let msg: NexusMessage = serde_json::from_str::<NexusMessage>(raw)
            .expect("parse message")
            .normalize();
        assert_eq!(msg.user_id, "usr_1");
        assert_eq!(msg.display_name, "Alice");
        assert_eq!(msg.role, "developer");
        let poll = msg.poll.expect("poll");
        assert!(poll.multiple);
        assert!(!poll.anonymous);
        assert_eq!(poll.options[0].count, 5);
        assert_eq!(poll.options[0].voter_ids, vec!["usr_1"]);
        assert_eq!(poll.total_votes, 6);
    }

    #[test]
    fn offline_scrubbing_wipes_e2ee_and_view_once() {
        let msg = NexusMessage {
            id: "m_vo".into(),
            channel_id: "dm:usr_1_usr_2".into(),
            user_id: "usr_1".into(),
            text: "Secret".into(),
            decrypted_text: Some("Top secret caption".into()),
            view_once: Some(true),
            e2ee: Some(E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "AAAA".into(),
                ct: "BBBB".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            attachment: Some(NexusAttachment {
                url: "/uploads/secret.bin".into(),
                encrypted: Some(true),
                view_once: Some(true),
                file_name: Some("passport.jpg".into()),
                file_type: Some("image/jpeg".into()),
                blur_data_url: Some("data:image/jpeg;base64,abc".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(msg.is_view_once());
        assert!(msg.is_e2ee());

        let clean = msg.scrub_for_offline_storage();
        assert!(clean.decrypted_text.is_none());
        assert!(clean.e2ee_att_meta.is_none());
        assert_eq!(clean.text, "🔥 Одноразовое сообщение");
        let att = clean.attachment.as_ref().expect("attachment");
        assert!(att.url.is_empty());
        assert!(att.blur_data_url.is_none());
        assert_eq!(att.file_name.as_deref(), Some("encrypted.bin"));

        let consumed = msg.scrub_consumed_view_once(Some(vec!["usr_2".into()]));
        assert_eq!(consumed.view_once_consumed, Some(true));
        assert!(consumed.e2ee.is_none());
        assert_eq!(consumed.text, VIEW_ONCE_CONSUMED_TEXT);
    }
}
