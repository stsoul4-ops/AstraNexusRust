use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::time::{de_opt_utc_ts_ms, de_utc_ts_ms};

use super::{de_null_default, first_non_empty, first_non_empty_opt, pick_non_empty_vec};

pub const VIEW_ONCE_CONSUMED_TEXT: &str = "🔥 Одноразовое сообщение просмотрено";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "NexusAttachmentWire")]
pub struct NexusAttachment {
    pub url: String,
    pub thumb_url: Option<String>,
    pub mp4_url: Option<String>,
    pub blur_data_url: Option<String>,
    pub spoiler: Option<bool>,
    pub encrypted: Option<bool>,
    pub view_once: Option<bool>,
    pub uncompressed: Option<bool>,
    pub file_name: Option<String>,
    pub file_type: Option<String>,
    pub size: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexusAttachmentWire {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    file_url: Option<String>,
    #[serde(default)]
    thumb_url: Option<String>,
    #[serde(default)]
    mp4_url: Option<String>,
    #[serde(default)]
    blur_data_url: Option<String>,
    #[serde(default)]
    spoiler: Option<bool>,
    #[serde(default)]
    encrypted: Option<bool>,
    #[serde(default)]
    view_once: Option<bool>,
    #[serde(default)]
    uncompressed: Option<bool>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    file_type: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

impl From<NexusAttachmentWire> for NexusAttachment {
    fn from(w: NexusAttachmentWire) -> Self {
        Self {
            url: first_non_empty([w.url, w.file_url]),
            thumb_url: w.thumb_url,
            mp4_url: w.mp4_url,
            blur_data_url: w.blur_data_url,
            spoiler: w.spoiler,
            encrypted: w.encrypted,
            view_once: w.view_once,
            uncompressed: w.uncompressed,
            file_name: w.file_name,
            file_type: w.file_type,
            size: w.size,
            width: w.width,
            height: w.height,
        }
    }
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
#[serde(rename_all = "camelCase", from = "PollOptionWire")]
pub struct PollOption {
    pub id: String,
    pub text: String,
    pub voter_ids: Vec<String>,
    pub count: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollOptionWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    text: String,
    #[serde(default, deserialize_with = "de_null_default")]
    voter_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    voters: Vec<String>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    votes: Option<u32>,
}

impl From<PollOptionWire> for PollOption {
    fn from(w: PollOptionWire) -> Self {
        Self {
            id: w.id,
            text: w.text,
            voter_ids: pick_non_empty_vec(w.voter_ids, w.voters),
            count: w.count.or(w.votes).unwrap_or(0),
        }
    }
}

/// Defensive poll DTO supporting legacy/cross-client aliases (`multiple`/`multipleChoice`/`allowMultiple`,
/// `anonymous`/`isAnonymous`, `closed`/`isClosed`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "NexusPollWire")]
pub struct NexusPoll {
    pub id: String,
    pub question: String,
    pub options: Vec<PollOption>,
    pub multiple: bool,
    pub anonymous: bool,
    pub closed: bool,
    pub closed_at: Option<i64>,
    pub created_by: Option<String>,
    pub total_votes: u32,
    pub my_option_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexusPollWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    question: String,
    #[serde(default, deserialize_with = "de_null_default")]
    options: Vec<PollOption>,
    #[serde(default)]
    multiple: Option<bool>,
    #[serde(default)]
    multiple_choice: Option<bool>,
    #[serde(default)]
    allow_multiple: Option<bool>,
    #[serde(default)]
    anonymous: Option<bool>,
    #[serde(default)]
    is_anonymous: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,
    #[serde(default)]
    is_closed: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    closed_at: Option<i64>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    total_votes: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    my_option_ids: Vec<String>,
}

impl From<NexusPollWire> for NexusPoll {
    fn from(w: NexusPollWire) -> Self {
        Self {
            id: w.id,
            question: w.question,
            options: w.options,
            multiple: w
                .multiple
                .or(w.multiple_choice)
                .or(w.allow_multiple)
                .unwrap_or(false),
            anonymous: w.anonymous.or(w.is_anonymous).unwrap_or(false),
            closed: w.closed.or(w.is_closed).unwrap_or(false),
            closed_at: w.closed_at,
            created_by: w.created_by,
            total_votes: w.total_votes,
            my_option_ids: w.my_option_ids,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallInfoData {
    #[serde(default, deserialize_with = "de_null_default")]
    pub status: String,
    #[serde(default)]
    pub failed_connect: Option<bool>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub with_video: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub duration_sec: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub caller_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub caller_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedFromInfo {
    #[serde(default, deserialize_with = "de_null_default")]
    pub author_name: String,
    #[serde(default)]
    pub channel_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyToInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub author_name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub snippet: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfo {
    #[serde(default, deserialize_with = "de_null_default")]
    pub reply_count: u32,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    pub last_reply_at: i64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub participant_ids: Vec<String>,
    #[serde(default)]
    pub last_snippet: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicTacToeGame {
    #[serde(default, deserialize_with = "de_null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub board: Vec<Option<String>>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub x_user_id: String,
    #[serde(default)]
    pub x_name: Option<String>,
    #[serde(default)]
    pub o_user_id: Option<String>,
    #[serde(default)]
    pub o_name: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub turn: String,
    #[serde(default)]
    pub winner: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub winning_line: Vec<u8>,
}

/// Optional nested `user` block sent by certain older backend / webhook payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "EmbeddedMessageAuthorWire")]
pub struct EmbeddedMessageAuthor {
    pub id: Option<String>,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar: Option<String>,
    pub role: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmbeddedMessageAuthorWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

impl From<EmbeddedMessageAuthorWire> for EmbeddedMessageAuthor {
    fn from(w: EmbeddedMessageAuthorWire) -> Self {
        Self {
            id: w.id,
            username: w.username,
            display_name: first_non_empty_opt([w.display_name, w.name]),
            avatar: w.avatar,
            role: w.role,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryState {
    Sending,
    Queued,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "NexusMessageWire")]
pub struct NexusMessage {
    pub id: String,
    pub channel_id: String,
    pub user_id: String,
    pub username: Option<String>,
    pub display_name: String,
    pub avatar: String,
    pub role: String,
    pub custom_title: Option<String>,
    pub custom_title_color: Option<String>,
    pub hide_role_badge: Option<bool>,
    pub text: String,
    pub timestamp: i64,
    pub attachment: Option<NexusAttachment>,
    pub attachments: Option<Vec<NexusAttachment>>,
    pub client_temp_id: Option<String>,
    pub edited_text: Option<String>,
    pub edited_at: Option<i64>,
    pub reactions: Option<HashMap<String, Vec<String>>>,
    pub call_info: Option<CallInfoData>,
    pub forwarded_from: Option<ForwardedFromInfo>,
    pub reply_to: Option<ReplyToInfo>,
    pub e2ee: Option<E2eeEnvelope>,
    pub ttl_seconds: Option<u32>,
    pub expires_at: Option<i64>,
    pub transcript: Option<String>,
    pub mentions: Option<Vec<String>>,
    pub silent: Option<bool>,
    pub poll: Option<NexusPoll>,
    pub thread_info: Option<ThreadInfo>,
    pub thread_root_id: Option<String>,
    pub view_once: Option<bool>,
    pub view_once_consumed: Option<bool>,
    pub view_once_consumed_by: Option<Vec<String>>,
    pub game: Option<TicTacToeGame>,

    /// Nested legacy author object (normalized into top-level fields via `normalize()`).
    #[serde(skip_serializing)]
    pub user: Option<EmbeddedMessageAuthor>,

    /// RAM-only decrypted plaintext & E2EE attachment metadata — NEVER persisted to disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decrypted_text: Option<String>,
    #[serde(rename = "_deliveryState", skip_serializing_if = "Option::is_none")]
    pub delivery_state: Option<DeliveryState>,
    #[serde(rename = "_deliveryError", skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    #[serde(rename = "_e2eeAttMeta", skip_serializing_if = "Option::is_none")]
    pub e2ee_att_meta: Option<Vec<E2eeAttachmentMetaItem>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexusMessageWire {
    #[serde(default, deserialize_with = "de_null_default")]
    id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    channel_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    user_id: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    avatar: String,
    #[serde(default, deserialize_with = "de_null_default")]
    role: String,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    custom_title_color: Option<String>,
    #[serde(default)]
    hide_role_badge: Option<bool>,
    #[serde(default, deserialize_with = "de_null_default")]
    text: String,
    #[serde(default, deserialize_with = "de_utc_ts_ms")]
    timestamp: i64,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    created_at: Option<i64>,
    #[serde(default)]
    attachment: Option<NexusAttachment>,
    #[serde(default)]
    attachments: Option<Vec<NexusAttachment>>,
    #[serde(default)]
    client_temp_id: Option<String>,
    #[serde(default)]
    edited_text: Option<String>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    edited_at: Option<i64>,
    #[serde(default)]
    reactions: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    call_info: Option<CallInfoData>,
    #[serde(default)]
    forwarded_from: Option<ForwardedFromInfo>,
    #[serde(default)]
    reply_to: Option<ReplyToInfo>,
    #[serde(default)]
    e2ee: Option<E2eeEnvelope>,
    #[serde(default)]
    ttl_seconds: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_utc_ts_ms")]
    expires_at: Option<i64>,
    #[serde(default)]
    transcript: Option<String>,
    #[serde(default)]
    mentions: Option<Vec<String>>,
    #[serde(default)]
    silent: Option<bool>,
    #[serde(default)]
    poll: Option<NexusPoll>,
    #[serde(default)]
    thread_info: Option<ThreadInfo>,
    #[serde(default)]
    thread_root_id: Option<String>,
    #[serde(default)]
    view_once: Option<bool>,
    #[serde(default)]
    view_once_consumed: Option<bool>,
    #[serde(default)]
    view_once_consumed_by: Option<Vec<String>>,
    #[serde(default)]
    game: Option<TicTacToeGame>,
    #[serde(default)]
    user: Option<EmbeddedMessageAuthor>,
    #[serde(default)]
    decrypted_text: Option<String>,
    #[serde(default, rename = "_deliveryState")]
    delivery_state: Option<DeliveryState>,
    #[serde(default, rename = "_deliveryError")]
    delivery_error: Option<String>,
    #[serde(default, rename = "_e2eeAttMeta")]
    e2ee_att_meta: Option<Vec<E2eeAttachmentMetaItem>>,
}

impl From<NexusMessageWire> for NexusMessage {
    fn from(w: NexusMessageWire) -> Self {
        Self {
            id: w.id,
            channel_id: w.channel_id,
            user_id: w.user_id,
            username: w.username,
            display_name: first_non_empty([w.display_name, w.name]),
            avatar: w.avatar,
            role: w.role,
            custom_title: w.custom_title,
            custom_title_color: w.custom_title_color,
            hide_role_badge: w.hide_role_badge,
            text: w.text,
            timestamp: if w.timestamp != 0 {
                w.timestamp
            } else {
                w.created_at.unwrap_or(0)
            },
            attachment: w.attachment,
            attachments: w.attachments,
            client_temp_id: w.client_temp_id,
            edited_text: w.edited_text,
            edited_at: w.edited_at,
            reactions: w.reactions,
            call_info: w.call_info,
            forwarded_from: w.forwarded_from,
            reply_to: w.reply_to,
            e2ee: w.e2ee,
            ttl_seconds: w.ttl_seconds,
            expires_at: w.expires_at,
            transcript: w.transcript,
            mentions: w.mentions,
            silent: w.silent,
            poll: w.poll,
            thread_info: w.thread_info,
            thread_root_id: w.thread_root_id,
            view_once: w.view_once,
            view_once_consumed: w.view_once_consumed,
            view_once_consumed_by: w.view_once_consumed_by,
            game: w.game,
            user: w.user,
            decrypted_text: w.decrypted_text,
            delivery_state: w.delivery_state,
            delivery_error: w.delivery_error,
            e2ee_att_meta: w.e2ee_att_meta,
        }
    }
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
        if let Some(reply) = scrubbed.reply_to.as_mut() {
            reply.snippet = VIEW_ONCE_CONSUMED_TEXT.to_string();
        }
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
    /// - For E2EE messages, scrubs decrypted filenames/mimes/previews & `reply_to.snippet` back to encrypted placeholders.
    /// - For View-Once messages (consumed OR unconsumed), strips caption text, `reply_to.snippet`, and direct media URLs.
    pub fn scrub_for_offline_storage(&self) -> Self {
        let mut clean = self.clone();
        clean.decrypted_text = None;
        clean.e2ee_att_meta = None;

        if clean.is_e2ee() {
            clean.edited_text = None;
            if let Some(reply) = clean.reply_to.as_mut() {
                reply.snippet = "🔒 Зашифрованное сообщение".to_string();
            }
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
            if let Some(reply) = clean.reply_to.as_mut() {
                reply.snippet = "🔥 Одноразовое сообщение".to_string();
            }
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

    #[test]
    fn message_deserializes_iso_utc_and_naive_sqlite_timestamps_preserving_sort_order() {
        let m1: NexusMessage = serde_json::from_str(
            r#"{"id":"m1","channelId":"general","userId":"u1","text":"naive sqlite","timestamp":"2026-12-21 21:29:00"}"#,
        )
        .expect("naive sqlite timestamp");
        let m2: NexusMessage = serde_json::from_str(
            r#"{"id":"m2","channelId":"general","userId":"u1","text":"iso z","timestamp":"2026-12-21T21:30:00Z","callInfo":{"status":"missed","withVideo":false,"durationSec":0,"callerId":"u1","callerName":"Arlekin"}}"#,
        )
        .expect("iso z timestamp");
        let m3: NexusMessage = serde_json::from_str(
            r#"{"id":"m3","channelId":"general","userId":"u1","text":"unix ms","timestamp":1797888660000}"#,
        )
        .expect("unix ms timestamp");

        assert_eq!(m2.timestamp - m1.timestamp, 60_000);
        assert_eq!(m3.timestamp - m2.timestamp, 60_000);

        let mut list = [m3, m1, m2];
        list.sort_by_key(|m| m.timestamp);
        let ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
    }
}
