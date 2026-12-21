use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    App, Bounds, Context, FocusHandle, Focusable, FontWeight, Image, ImageFormat, ImageSource,
    KeyDownEvent, ModifiersChangedEvent, MouseButton, ObjectFit, Pixels, RenderImage, ScrollHandle,
    SharedString, Window, div, img, prelude::*, px, rgba,
};
use parking_lot::Mutex;

use astra_core::auth::{
    AuthManager, BootstrapBundle, PasswordLoginOutcome, QrApprovalOutcome, SessionRestoreOutcome,
};
use astra_core::config::{ALT_TLS_ORIGINS, MAX_UPLOAD_BYTES};
use astra_core::crypto::{E2EE_BACKUP_MAX_FILE_BYTES, parse_p256_public_key};
use astra_core::models::{
    CreateFeedbackRequest, DeliveryState, DmCallBanner, E2eeAttachmentMetaItem, GifItem,
    NexusAttachment, NexusChannel, NexusMessage, NexusPoll, NexusUser, PinnedMessageRecord,
    ReplyFeedbackRequest, ReplyToInfo, RevokeSessionRequest, ServerHealthReport, StickerItem,
    TwoFactorStatus, UpdateProfileRequest, VoicePeerState, canonicalize_channel_id,
    make_dm_channel_id,
};
use astra_core::net::AstraHttpClient;
use astra_core::reducer::AppState;
use astra_core::session::{
    AstraSessionEngine, DmSafetyInfo, IncomingMessageNotice, SessionUiEvent,
};
use astra_core::store::LocalStore;
use astra_core::updater::{
    AntiTspuUpdater, UpdateArtifactInfo, UpdateCheckOutcome, UpdateDownloadProgress,
    UpdateSourceKind, VerifiedUpdateFile,
};

use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, PlatformSecretStoreAdapter, create_platform_hooks,
};
use crate::rtc::audio::{CallToneKind, CallTonePlayer};
use crate::rtc::voice_notes::{
    VIDEO_NOTE_MAX_SECS, VOICE_WAVEFORM_BAR_COUNT, VideoNoteRecorder, VoiceNoteRecorder,
    compute_rms_waveform_bars, decode_audio_attachment_bytes, decode_video_note_attachment_bytes,
    is_sticker_attachment, is_video_note_attachment, is_voice_note_attachment, list_camera_devices,
    probe_video_duration_secs,
};
use crate::rtc::{
    AudioDeviceDirection, LOCAL_CAMERA_PREVIEW_IDENTITY, ScreenShareTarget, VideoTrackKind,
    VoiceConnectionState, VoiceEngine, VoiceEngineEvent, VoiceJoinConfig, bgra_to_render_image,
    create_voice_engine,
};
use crate::runtime::{
    DesktopCoreEvent, FeedbackAttachmentTarget, FeedbackMutationResult, PickedAttachmentFile,
    PickedProfileAvatar, PickedProfileBanner, TokioBridge,
};
use crate::ui::admin_modal::{
    AdminModalState, AdminResetCodeModalState, AdminTab, render_admin_modal,
};
use crate::ui::avatar::{
    RoleBadgeVariant, extract_trusted_upload_path, is_moderator_role, is_staff_role,
    render_custom_title_badge, render_nexus_avatar, render_role_badge, resolve_avatar_url,
    resolve_cached_avatar_key,
};
use crate::ui::composer::{
    ComposerBuffer, ComposerKeyOutcome, PollCreateModalState, PollModalKeyOutcome,
    UnencryptedDmConfirmView, render_composer_plus_menu, render_composer_text_canvas,
    render_poll_create_modal, render_unencrypted_dm_banner, render_unencrypted_dm_confirm_modal,
};
use crate::ui::feedback_view::{
    FeedbackMode, FeedbackUiState, MAX_FEEDBACK_ATTACHMENTS_PER_POST, render_feedback_hub,
};
use crate::ui::game_card::{render_markdown_bold_text, render_tic_tac_toe_card};
use crate::ui::login::{
    LoginField, LoginKeyOutcome, LoginScreenState, LoginTab, QrMatrixRender,
    REGISTER_AVATAR_CHOICES, RESET_PASSWORD_E2EE_WARNING, copy_text_to_clipboard,
    field_border_color, masked_password_display, masked_password_display_with_placeholder,
    render_qr_matrix_element,
};
use crate::ui::media_cache::DiskMediaCache;
use crate::ui::media_notes::{
    CachedVideoNote, MediaNotesUiState, SilentVideoPlayback, render_video_note_modal,
    render_video_note_player, render_voice_note_player, render_voice_recording_bar,
};
use crate::ui::media_picker::{
    EmojiCategoryId, MediaPickerState, MediaPickerTab, PICKER_GIF_MAX_BYTES, PICKER_GIF_MAX_DIM,
    PICKER_GIF_MAX_FRAMES, PICKER_STICKER_MAX_BYTES, PICKER_STICKER_MAX_DIM,
    PICKER_STICKER_MAX_FRAMES, canonicalize_gif_url, decode_picker_render_image,
    make_safe_gif_filename, picker_custom_emoji_cache_key, picker_gif_cache_key,
    picker_sticker_cache_key, render_media_picker_popover, render_media_picker_trigger_icon,
};
use crate::ui::prefs::{
    AppearancePrefs, CUSTOM_BANNER_HINT, ChatCanvasMode, DesktopPrefsStore, FeedbackStatus,
    KEY_APPEARANCE, KEY_FEEDBACK_LOCAL, KEY_PROFILE_DRAFT, KEY_RECENT_EMOJIS, KEY_VOICE_DSP,
    LocalFeedbackTicket, LocalProfileOverrides, MAX_CUSTOM_BANNER_BYTES, RenderImageDecodeLimits,
    VoiceDspPrefs, clear_all_local_banners, decode_banner_render_image,
    decode_bounded_render_image, edit_text_on_key_down, is_ctrl_shortcut, load_local_banner_bytes,
    load_local_banner_map, normalize_ptt_hotkey_label, remove_local_banner_file,
    save_local_banner_file, save_local_banner_map, unix_ms_to_utc_ymdhms,
    validate_custom_banner_bytes,
};
use crate::ui::profile_modal::{ProfileModalState, render_profile_modal};
use crate::ui::settings_modal::{
    E2eeBackupUiMode, SettingsInputField, SettingsModalState, SettingsTab,
    finish_active_slider_drag, render_settings_modal, slider_is_appearance,
    update_active_slider_from_x, validate_e2ee_export_passphrases, validate_e2ee_import_inputs,
};
use crate::ui::theme::AstraTheme;
use crate::ui::view_once::{
    VIEW_ONCE_PLAYBACK_KEY_PREFIX, ViewOnceMediaKind, ViewOnceRevealedContent,
    ViewOnceRevealedMedia, ViewOnceViewerState, ViewOnceViewerStatus, classify_view_once_card,
    classify_view_once_media_kind, render_view_once_timeline_card, render_view_once_viewer_modal,
    should_use_disk_cache_for_attachment,
};
use crate::ui::voice::{
    ActiveCallDockProps, CallUiPreviewMode, DmCallOverlayProps, PeerVolumeContextMenuState,
    VoiceStageProps, VoiceUiState, render_active_call_dock, render_dm_call_overlay,
    render_peer_volume_context_menu, render_voice_stage_view,
};
use crate::ui::wallpaper::render_wallpaper_layer;

fn resolve_picked_video_note_format(
    file_name: &str,
    bytes: &[u8],
) -> Result<(&'static str, &'static str), String> {
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && &bytes[8..12] == b"qt  " {
        return Ok(("mov", "video/quicktime"));
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mov" => Ok(("mov", "video/quicktime")),
        "mp4" => Ok(("mp4", "video/mp4")),
        _ => Err("Неподдерживаемый формат видеокружка. Выберите файл .mp4 или .mov.".to_string()),
    }
}

fn build_picked_video_note_upload_meta(
    picked_name: &str,
    picked_mime: &str,
    duration_secs: u32,
    timestamp_ms: i64,
) -> (String, String) {
    let dur = duration_secs.clamp(1, VIDEO_NOTE_MAX_SECS);
    let picked_ext = Path::new(picked_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (ext, mime) = if picked_mime.eq_ignore_ascii_case("video/quicktime") || picked_ext == "mov"
    {
        ("mov", "video/quicktime")
    } else {
        ("mp4", "video/mp4")
    };
    (
        format!("videonote_{dur}s_{timestamp_ms}.{ext}"),
        mime.to_string(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SettingsTabRefreshPlan {
    pub effective_tab: SettingsTab,
    pub refresh_audio_devices: bool,
    pub refresh_camera_devices: bool,
    pub load_security_state: bool,
    pub load_server_health: bool,
}

pub(crate) fn feedback_attachment_cache_key(owner_id: &str, url: &str) -> String {
    format!("fb:{owner_id}:{url}")
}

pub(crate) fn feedback_reply_owner_id(ticket_id: &str, reply_idx: usize, reply_id: &str) -> String {
    let trimmed = reply_id.trim();
    if trimmed.is_empty() {
        format!("{ticket_id}-r{reply_idx}")
    } else {
        trimmed.to_string()
    }
}

fn should_apply_realtime_feedback_ticket(
    ticket: &LocalFeedbackTicket,
    me_id: &str,
    me_is_staff: bool,
) -> bool {
    !ticket.id.trim().is_empty() && (me_is_staff || (!me_id.is_empty() && ticket.user_id == me_id))
}

pub(crate) fn settings_tab_refresh_plan(
    tab: SettingsTab,
    is_admin: bool,
) -> SettingsTabRefreshPlan {
    let effective_tab = if tab == SettingsTab::ServerAudit && !is_admin {
        SettingsTab::VoiceVideo
    } else {
        tab
    };
    SettingsTabRefreshPlan {
        effective_tab,
        refresh_audio_devices: effective_tab == SettingsTab::VoiceVideo,
        refresh_camera_devices: effective_tab == SettingsTab::VoiceVideo,
        load_security_state: effective_tab == SettingsTab::SecurityUpdates,
        load_server_health: effective_tab == SettingsTab::ServerAudit,
    }
}

const TOAST_HOLD_MS: u64 = 3_650;
const TOAST_FADE_MS: u64 = 350;
const MAX_CACHED_BANNER_IMAGES: usize = 12;
const MAX_CHAT_MEDIA_RENDER_IMAGES: usize = 48;
const TOAST_TOTAL_MS: u64 = TOAST_HOLD_MS + TOAST_FADE_MS;
const E2EE_PIN_PREVIEW_PLACEHOLDER: &str = "🔒 Зашифрованное сообщение";

fn should_show_message_toast(window_focused: bool, channel_muted: bool) -> bool {
    !window_focused && !channel_muted
}

fn truncate_toast_preview(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_message_toast_content(
    notice: &IncomingMessageNotice,
    hide_preview_local: bool,
) -> (String, String) {
    let sender = if notice.sender_name.trim().is_empty() {
        if notice.is_dm {
            "Личное сообщение"
        } else {
            "Пользователь"
        }
    } else {
        notice.sender_name.trim()
    };
    let title = if notice.is_dm {
        sender.to_string()
    } else {
        let ch = notice.channel_name.trim();
        if ch.is_empty() {
            sender.to_string()
        } else {
            format!("{sender} • #{ch}")
        }
    };

    let hide_preview = hide_preview_local || notice.hide_preview_from_account;
    let body = if notice.is_view_once {
        "🔥 Одноразовое сообщение".to_string()
    } else if hide_preview || (notice.is_e2ee && notice.preview_text.is_none()) {
        if notice.is_e2ee {
            "🔒 Зашифрованное сообщение".to_string()
        } else {
            "Новое сообщение".to_string()
        }
    } else if let Some(ref preview) = notice.preview_text
        && !preview.trim().is_empty()
    {
        truncate_toast_preview(preview, 140)
    } else if let Some(ref att_hint) = notice.attachment_hint
        && !att_hint.trim().is_empty()
    {
        att_hint.clone()
    } else {
        "Новое сообщение".to_string()
    };

    (title, body)
}
const TIMELINE_HEADER_CLEARANCE_PX: f32 = 114.0;
const MSG_HIGHLIGHT_HOLD_MS: u64 = 1_350;
const MSG_HIGHLIGHT_FADE_MS: u64 = 450;
const MSG_HIGHLIGHT_TOTAL_MS: u64 = MSG_HIGHLIGHT_HOLD_MS + MSG_HIGHLIGHT_FADE_MS;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PaginationAnchor {
    channel_id: String,
    anchor_message_id: String,
    relative_top_px: f32,
    wait_for_new_head: bool,
    saw_loading: bool,
    created_at_ms: i64,
    prev_head_id: Option<String>,
    prev_msg_count: usize,
    stage: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingScrollTarget {
    channel_id: String,
    message_id: String,
    pages_loaded: u8,
    waiting_for_page: bool,
    saw_loading: bool,
    last_page_req_ms: i64,
    prev_head_id: Option<String>,
    prev_msg_count: usize,
    stage: u8,
    highlight_on_arrive: bool,
}

struct AutoloadGuardParams {
    max_scroll_y: f32,
    scroll_off_y: f32,
    now_ms: i64,
    last_autoload_ms: i64,
    autoload_rearm_required: bool,
    has_more: bool,
    loading_older: bool,
    has_messages: bool,
    has_active_anchor_or_jump: bool,
}

struct SearchPanelProps<'a> {
    query: &'a str,
    all_channels: bool,
    server_loading: bool,
    is_scoped_e2ee: bool,
    results: &'a [NexusMessage],
    channels: &'a [NexusChannel],
    users: &'a HashMap<String, NexusUser>,
    me_user_id: &'a str,
}

/// Computes the exact GPUI `ScrollHandle::offset().y` that keeps an element at `desired_visible_top_rel`
/// relative to `viewport_top` using its unscrolled `child_bounds` layout coordinate `item_unscrolled_top`.
fn compute_anchored_scroll_y(
    viewport_top: f32,
    item_unscrolled_top: f32,
    desired_visible_top_rel: f32,
    max_scroll_y: f32,
) -> f32 {
    (viewport_top - item_unscrolled_top + desired_visible_top_rel)
        .clamp(-max_scroll_y.max(0.0), 0.0)
}

/// Computes `ScrollHandle::offset().y` that centers a target item below the floating top header bar.
fn compute_centered_scroll_y(
    viewport_top: f32,
    viewport_h: f32,
    item_unscrolled_top: f32,
    item_h: f32,
    max_scroll_y: f32,
    header_clearance_px: f32,
) -> f32 {
    let eff_clearance = header_clearance_px.min((viewport_h - 40.0).max(0.0));
    let visible_h = (viewport_h - eff_clearance).max(0.0);
    let desired_rel_top = (eff_clearance + 0.5 * (visible_h - item_h)).max(eff_clearance + 12.0);
    compute_anchored_scroll_y(
        viewport_top,
        item_unscrolled_top,
        desired_rel_top,
        max_scroll_y,
    )
}

fn should_trigger_autoload_older(p: &AutoloadGuardParams) -> bool {
    !p.autoload_rearm_required
        && !p.has_active_anchor_or_jump
        && !p.loading_older
        && p.has_more
        && p.has_messages
        && p.max_scroll_y > 80.0
        && p.scroll_off_y >= -8.0
        && p.now_ms - p.last_autoload_ms > 2_000
}

fn highlight_intensity_at(elapsed_ms: u64) -> f32 {
    if elapsed_ms <= MSG_HIGHLIGHT_HOLD_MS {
        1.0
    } else if elapsed_ms >= MSG_HIGHLIGHT_TOTAL_MS {
        0.0
    } else {
        1.0 - ((elapsed_ms - MSG_HIGHLIGHT_HOLD_MS) as f32 / MSG_HIGHLIGHT_FADE_MS as f32)
    }
}

fn message_needs_day_divider(prev_msg: Option<&NexusMessage>, msg: &NexusMessage) -> bool {
    let (y, m, d, _, _, _) = unix_ms_to_utc_ymdhms(msg.timestamp);
    match prev_msg {
        None => true,
        Some(prev) => {
            let (py, pm, pd, _, _, _) = unix_ms_to_utc_ymdhms(prev.timestamp);
            (py, pm, pd) != (y, m, d)
        }
    }
}

fn resolve_reply_target_id(
    reply: &ReplyToInfo,
    messages: &[NexusMessage],
    current_msg_id: &str,
) -> Option<String> {
    if let Some(id) = reply.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    let snippet = reply.snippet.trim();
    if snippet.is_empty() {
        return None;
    }
    let author = reply.author_name.trim();
    let candidates: Vec<&NexusMessage> = messages
        .iter()
        .take_while(|m| m.id != current_msg_id)
        .collect();
    let search_pool: &[&NexusMessage] = if candidates.is_empty() {
        // Fallback if current_msg_id isn't in slice order
        return messages
            .iter()
            .rev()
            .find(|m| {
                m.id != current_msg_id
                    && m.display_text().contains(snippet)
                    && (author.is_empty()
                        || m.display_name.eq_ignore_ascii_case(author)
                        || m.user_id.eq_ignore_ascii_case(author))
            })
            .or_else(|| {
                messages
                    .iter()
                    .rev()
                    .find(|m| m.id != current_msg_id && m.display_text().contains(snippet))
            })
            .map(|m| m.id.clone());
    } else {
        &candidates
    };
    if !author.is_empty()
        && let Some(hit) = search_pool.iter().rev().copied().find(|m| {
            m.display_text().contains(snippet)
                && (m.display_name.eq_ignore_ascii_case(author)
                    || m.user_id.eq_ignore_ascii_case(author))
        })
    {
        return Some(hit.id.clone());
    }
    search_pool
        .iter()
        .rev()
        .copied()
        .find(|m| m.display_text().contains(snippet))
        .map(|m| m.id.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DmE2eeStatus {
    NotDm,
    Encrypted,
    MissingPeerKey,
    InvalidPeerKey,
}

impl DmE2eeStatus {
    pub(crate) fn is_encrypted(self) -> bool {
        matches!(self, Self::Encrypted)
    }

    pub(crate) fn is_unencrypted_dm(self) -> bool {
        matches!(self, Self::MissingPeerKey | Self::InvalidPeerKey)
    }

    pub(crate) fn banner_message(self) -> Option<&'static str> {
        match self {
            Self::MissingPeerKey => {
                Some("Сообщения в этом чате отправляются без E2EE (нет ключа собеседника)")
            }
            Self::InvalidPeerKey => Some(
                "Сообщения в этом чате отправляются без E2EE (недействительный ключ собеседника)",
            ),
            Self::NotDm | Self::Encrypted => None,
        }
    }

    pub(crate) fn header_badge_label(self) -> Option<&'static str> {
        match self {
            Self::MissingPeerKey => Some("⚠️ Без E2EE"),
            Self::InvalidPeerKey => Some("⚠️ Ключ E2EE недействителен"),
            Self::NotDm | Self::Encrypted => None,
        }
    }
}

pub(crate) fn dm_e2ee_peer_key_status(state: &AppState, channel_id: &str) -> DmE2eeStatus {
    let canon = canonicalize_channel_id(channel_id);
    if !canon.starts_with("dm:") {
        return DmE2eeStatus::NotDm;
    }
    let Some(raw_key) = state
        .dm_peer_for_channel(&canon)
        .and_then(|u| u.e2ee_public_key.as_deref())
        .map(str::trim)
        .filter(|k| !k.is_empty())
    else {
        return DmE2eeStatus::MissingPeerKey;
    };
    if parse_p256_public_key(raw_key).is_ok() {
        DmE2eeStatus::Encrypted
    } else {
        DmE2eeStatus::InvalidPeerKey
    }
}

fn needs_unencrypted_dm_confirmation(
    state: &AppState,
    channel_id: &str,
    confirmed_channels: &HashSet<String>,
) -> Option<DmE2eeStatus> {
    let canon = canonicalize_channel_id(channel_id);
    let status = dm_e2ee_peer_key_status(state, &canon);
    if status.is_unencrypted_dm() && !confirmed_channels.contains(&canon) {
        Some(status)
    } else {
        None
    }
}

fn is_channel_e2ee(state: &AppState, channel_id: &str) -> bool {
    let canon = canonicalize_channel_id(channel_id);
    if canon.is_empty() {
        return false;
    }
    let dm_has_e2ee = dm_e2ee_peer_key_status(state, &canon).is_encrypted();
    let msgs_have_e2ee = state
        .messages_by_channel
        .get(&canon)
        .is_some_and(|list| list.iter().any(NexusMessage::is_e2ee));
    dm_has_e2ee || msgs_have_e2ee
}

fn search_result_quality(msg: &NexusMessage) -> (u8, i64) {
    let has_plain = if msg.decrypted_text.is_some() {
        2
    } else if !msg.is_e2ee() {
        1
    } else {
        0
    };
    (has_plain, msg.edited_at.unwrap_or(msg.timestamp))
}

fn merge_search_results(
    local: &[NexusMessage],
    server: &[NexusMessage],
    limit: usize,
) -> Vec<NexusMessage> {
    if limit == 0 {
        return Vec::new();
    }
    let mut by_id: HashMap<String, NexusMessage> = HashMap::new();
    for msg in local.iter().chain(server.iter()) {
        if msg.is_view_once() || (msg.is_e2ee() && msg.decrypted_text.is_none()) {
            continue;
        }
        match by_id.get(&msg.id) {
            Some(existing) if search_result_quality(existing) >= search_result_quality(msg) => {}
            _ => {
                by_id.insert(msg.id.clone(), msg.clone());
            }
        }
    }
    let mut out: Vec<NexusMessage> = by_id.into_values().collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.timestamp));
    out.truncate(limit);
    out
}

fn resolve_search_channel_label(
    channel_id: &str,
    channels: &[NexusChannel],
    users: &HashMap<String, NexusUser>,
    me_user_id: &str,
) -> String {
    let canon = canonicalize_channel_id(channel_id);
    if let Some(ch) = channels
        .iter()
        .find(|c| canonicalize_channel_id(&c.id) == canon)
    {
        if ch.is_dm() || canon.starts_with("dm:") {
            let peer_id = ch
                .member_ids
                .iter()
                .find(|id| id.as_str() != me_user_id)
                .map(String::as_str)
                .or_else(|| {
                    canon.strip_prefix("dm:").and_then(|rest| {
                        rest.split(':')
                            .find(|part| !part.is_empty() && *part != me_user_id)
                            .or_else(|| rest.split(':').find(|part| !part.is_empty()))
                    })
                });
            if let Some(pid) = peer_id
                && let Some(u) = users.get(pid)
            {
                return format!("@{}", u.effective_display_name());
            }
            if !ch.name.trim().is_empty() {
                return format!("@{}", ch.name.trim());
            }
            return "@ЛС".to_string();
        }
        if !ch.name.trim().is_empty() {
            return format!("#{}", ch.name.trim());
        }
    }
    if let Some(rest) = canon.strip_prefix("dm:") {
        let peer_id = rest
            .split(':')
            .find(|part| !part.is_empty() && *part != me_user_id)
            .or_else(|| rest.split(':').find(|part| !part.is_empty()));
        if let Some(pid) = peer_id
            && let Some(u) = users.get(pid)
        {
            return format!("@{}", u.effective_display_name());
        }
        return "@ЛС".to_string();
    }
    format!("#{channel_id}")
}

struct MessageTooltipView {
    text: SharedString,
}

impl gpui::Render for MessageTooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(360.0))
            .px_3()
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(rgba(0x0c0a18f5))
            .border_1()
            .border_color(AstraTheme::card_border())
            .shadow(AstraTheme::island_shadows())
            .text_size(px(11.0))
            .text_color(AstraTheme::text_primary())
            .child(self.text.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditingMessageState {
    pub channel_id: String,
    pub message_id: String,
    pub original_text: String,
    pub saved_draft_before_edit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeleteMessageConfirmState {
    pub channel_id: String,
    pub message_id: String,
    pub preview_snippet: String,
    pub is_e2ee: bool,
}

pub(crate) fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

pub(crate) fn can_edit_workspace_message(
    msg: &NexusMessage,
    me_user_id: &str,
    body_text: &str,
    is_non_text_media_only: bool,
) -> bool {
    msg.user_id == me_user_id
        && !msg.id.starts_with("tmp_")
        && msg.delivery_state.is_none()
        && !msg.is_view_once()
        && msg.call_info.is_none()
        && msg.poll.is_none()
        && msg.game.is_none()
        && !(msg.is_e2ee() && msg.decrypted_text.is_none())
        && !is_non_text_media_only
        && !body_text.trim().is_empty()
}

pub(crate) fn can_delete_workspace_message(msg: &NexusMessage, me_user_id: &str) -> bool {
    !me_user_id.is_empty() && msg.user_id == me_user_id
}

pub(crate) fn format_failed_delivery_tooltip(delivery_error: Option<&str>) -> String {
    let clean = delivery_error.map(str::trim).unwrap_or("");
    if clean.is_empty() {
        "Не удалось доставить сообщение.\nНажмите «Повторить» или «Удалить».".to_string()
    } else {
        format!("Ошибка отправки: {clean}\nНажмите «Повторить» или «Удалить».")
    }
}

pub(crate) fn format_failed_delivery_short(delivery_error: Option<&str>) -> String {
    let clean = delivery_error.map(str::trim).unwrap_or("");
    if clean.is_empty() {
        "Не удалось отправить".to_string()
    } else {
        truncate_snippet(clean, 48)
    }
}

fn pin_preview_text_for_message(
    is_e2ee_channel: bool,
    msg_is_e2ee: bool,
    body_text: &str,
) -> String {
    if is_e2ee_channel || msg_is_e2ee {
        E2EE_PIN_PREVIEW_PLACEHOLDER.to_string()
    } else {
        body_text.chars().take(90).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToastLevel {
    Error,
    Warning,
    Success,
    Info,
}

pub(crate) fn classify_toast_level(msg: &str) -> ToastLevel {
    let lower = msg.to_lowercase();
    if lower.contains('❌')
        || lower.contains("ошибка")
        || lower.contains("не удалось")
        || lower.contains("отключены от голосового")
        || lower.contains("отклон")
        || lower.contains("заблокирован")
        || lower.contains("запрещ")
        || lower.starts_with("проба зеркал:")
        || lower.starts_with("обновления:")
        || lower.starts_with("камера:")
    {
        ToastLevel::Error
    } else if lower.contains('⚠')
        || lower.contains("офлайн")
        || lower.contains("недоступн")
        || lower.contains("сначала выберите")
        || lower.contains("выберите канал")
        || lower.contains("отменен")
        || lower.contains("предупреж")
        || lower.contains("дождитесь")
        || lower.contains("нет ответа")
    {
        ToastLevel::Warning
    } else if lower.contains("выключ") || lower.contains("подключение") {
        ToastLevel::Info
    } else if lower.contains('✅')
        || lower.contains('✓')
        || lower.contains("сохранено")
        || lower.contains("отправлен")
        || lower.contains("опубликован")
        || lower.contains("создана")
        || lower.contains("подключён")
        || lower.contains("подключено")
        || lower.contains("активен")
        || lower.contains("загружено")
        || lower.contains("синхронизация завершена")
        || lower.contains("актуальная версия")
        || lower.contains("доступно обновление")
        || lower.contains("проверено")
        || lower.contains("успешно")
        || lower.contains("подтвержд")
        || lower.contains("включён")
        || lower.contains("включено")
        || lower.contains("обновлена")
        || lower.contains("запущено обновление")
        || lower.contains("прикреплён")
        || lower.starts_with("зеркало:")
        || lower.starts_with("клавиша push-to-talk:")
    {
        ToastLevel::Success
    } else {
        ToastLevel::Info
    }
}

pub(crate) fn toast_opacity_at(elapsed_ms: u64) -> f32 {
    if elapsed_ms < TOAST_HOLD_MS {
        1.0
    } else if elapsed_ms >= TOAST_TOTAL_MS {
        0.0
    } else {
        let t = (elapsed_ms - TOAST_HOLD_MS) as f32 / TOAST_FADE_MS as f32;
        let smooth = t * t * (3.0 - 2.0 * t);
        (1.0 - smooth).clamp(0.0, 1.0)
    }
}

const CALL_RING_TIMEOUT_SECS: u64 = 40;

fn handle_peer_user_deleted(ws: &mut LiveWorkspaceState, user_id: &str) {
    ws.admin_modal.remove_user(user_id);
    if ws
        .profile_modal
        .as_ref()
        .is_some_and(|pm| pm.user.id == user_id)
    {
        ws.profile_modal = None;
    }
    ws.dm_safety_cache.invalidate();
    ws.snapshot = ws.engine.snapshot_state();
}

struct ShutdownCallCleanup {
    engine: AstraSessionEngine,
    active_room: Option<String>,
    dm_peer: Option<String>,
    outgoing: Option<DmCallBanner>,
    incoming: Option<DmCallBanner>,
}

fn extract_shutdown_call_state(screen: &mut AppScreen) -> Option<ShutdownCallCleanup> {
    let AppScreen::Workspace(ref mut ws) = *screen else {
        return None;
    };
    if let Some(stop_tx) = ws.voice_refresh_stop.take() {
        let _ = stop_tx.send(());
    }
    let active_room = ws
        .voice_ui
        .active_or_failed_room_id()
        .map(ToOwned::to_owned);
    let dm_peer = active_room
        .as_deref()
        .filter(|id| id.starts_with("dm:"))
        .and_then(|id| ws.snapshot.dm_peer_id_for_channel(id));
    let (active_room, dm_peer) = if active_room.is_some() {
        (active_room, dm_peer)
    } else if let Some((pending_room, pending_peer)) = ws.pending_voice_cleanup.lock().take() {
        (Some(pending_room), pending_peer)
    } else {
        (None, None)
    };
    let outgoing = ws.snapshot.outgoing_call.clone();
    let incoming = ws.snapshot.incoming_call.clone();

    ws.voice_ui.connection = VoiceConnectionState::Disconnected;
    ws.voice_ui.last_room_id = None;
    ws.voice_ui.last_enable_camera = false;
    ws.voice_ui.participants.clear();
    ws.voice_ui.local_speaking = false;
    ws.voice_ui.ping_ms = 0;
    ws.voice_ui.ptt_active = false;
    ws.voice_ui.outgoing_call_in_flight = false;
    ws.voice_ui.ringing_started_at = None;
    ws.voice_ui.ringing_call_key = None;
    ws.voice_ui.connected_at = None;
    ws.voice_ui.show_voice_stage = false;
    ws.voice_ui.show_audio_picker = false;
    ws.voice_ui.show_screen_picker = false;
    ws.voice_ui.mic_unavailable_reason = None;
    ws.voice_ui.capture_sources.clear();

    Some(ShutdownCallCleanup {
        engine: ws.engine.clone(),
        active_room,
        dm_peer,
        outgoing,
        incoming,
    })
}

async fn shutdown_calls_engine_and_store(
    voice: Arc<dyn VoiceEngine>,
    cleanup: Option<ShutdownCallCleanup>,
    store: LocalStore,
    timeout_ms: u64,
) {
    let engine_stop = cleanup.as_ref().map(|c| c.engine.clone());
    let _ = tokio::time::timeout(Duration::from_millis(timeout_ms), async move {
        let ((), ()) = tokio::join!(
            async move {
                let _ = voice.leave_room().await;
            },
            async move {
                if let Some(c) = cleanup {
                    c.engine
                        .shutdown_voice_and_calls(c.active_room, c.dm_peer, c.outgoing, c.incoming)
                        .await;
                }
            }
        );
    })
    .await;
    if let Some(engine) = engine_stop {
        engine.stop();
    }
    let _ = tokio::task::spawn_blocking(move || store.checkpoint_and_close()).await;
}

fn should_apply_voice_state_event(
    current: &VoiceConnectionState,
    last_room_id: Option<&str>,
    incoming: &VoiceConnectionState,
) -> bool {
    match incoming {
        VoiceConnectionState::Disconnected => {
            !matches!(current, VoiceConnectionState::Connecting { .. })
        }
        VoiceConnectionState::Connecting { room_id }
        | VoiceConnectionState::Connected { room_id, .. }
        | VoiceConnectionState::Reconnecting { room_id, .. } => {
            last_room_id == Some(room_id.as_str())
        }
        VoiceConnectionState::Failed(_) => last_room_id.is_some(),
    }
}

fn voice_state_transition_toast(
    prev: &VoiceConnectionState,
    next: &VoiceConnectionState,
) -> Option<(String, ToastLevel)> {
    match next {
        VoiceConnectionState::Connecting { room_id } => match prev {
            VoiceConnectionState::Connecting { room_id: prev_id } if prev_id == room_id => None,
            _ => Some((
                format!("Подключение к голосовому каналу {room_id}..."),
                ToastLevel::Info,
            )),
        },
        VoiceConnectionState::Connected { room_id, .. } => match prev {
            VoiceConnectionState::Connected {
                room_id: prev_id, ..
            } if prev_id == room_id => None,
            VoiceConnectionState::Reconnecting {
                room_id: prev_id, ..
            } if prev_id == room_id => Some((
                "Соединение с голосом восстановлено".to_string(),
                ToastLevel::Success,
            )),
            _ => Some((format!("Голос подключён • {room_id}"), ToastLevel::Success)),
        },
        VoiceConnectionState::Reconnecting { .. } => {
            if matches!(prev, VoiceConnectionState::Reconnecting { .. }) {
                None
            } else {
                Some((
                    "Соединение с голосом прервано — переподключение…".to_string(),
                    ToastLevel::Warning,
                ))
            }
        }
        VoiceConnectionState::Failed(err) => {
            Some((format!("Ошибка голоса: {err}"), ToastLevel::Error))
        }
        VoiceConnectionState::Disconnected => None,
    }
}

fn compute_livekit_refresh_delay_secs(ttl_seconds: Option<u64>, last_failed: bool) -> u64 {
    let normal = ttl_seconds
        .map(|t| (t * 3 / 4).clamp(60, 1_350))
        .unwrap_or(1_350);
    if last_failed { normal.min(60) } else { normal }
}

fn format_audio_device_fallback_toast(
    direction: AudioDeviceDirection,
    new_device: Option<&str>,
) -> (String, ToastLevel) {
    if let Some(name) = new_device.map(str::trim).filter(|s| !s.is_empty()) {
        (
            format!("Устройство отключено — переключено на {name}"),
            ToastLevel::Warning,
        )
    } else {
        let msg = match direction {
            AudioDeviceDirection::Input => {
                "Устройство ввода отключено — доступный микрофон не найден"
            }
            AudioDeviceDirection::Output => {
                "Устройство вывода отключено — доступные динамики не найдены"
            }
        };
        (msg.to_string(), ToastLevel::Error)
    }
}

fn should_timeout_ringing_call(
    elapsed_secs: Option<u64>,
    has_ringing_call: bool,
    is_preview: bool,
) -> bool {
    !is_preview && has_ringing_call && elapsed_secs.is_some_and(|s| s >= CALL_RING_TIMEOUT_SECS)
}

pub(crate) fn desired_call_tone(
    incoming_call: bool,
    outgoing_call: bool,
    ringing_active: bool,
    voice_state: &VoiceConnectionState,
    preview_mode_active: bool,
) -> Option<CallToneKind> {
    if preview_mode_active || !matches!(voice_state, VoiceConnectionState::Disconnected) {
        return None;
    }
    if incoming_call && ringing_active {
        Some(CallToneKind::IncomingRing)
    } else if outgoing_call && ringing_active {
        Some(CallToneKind::OutgoingRingback)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DmSafetyCacheKey {
    channel_id: String,
    peer_user_id: String,
    peer_display_name: String,
    peer_public_key: String,
}

#[derive(Default)]
pub(crate) struct DmSafetyInfoCache {
    cached: Option<(DmSafetyCacheKey, Option<DmSafetyInfo>)>,
}

impl DmSafetyInfoCache {
    pub(crate) fn get_or_compute<F>(
        &mut self,
        key: DmSafetyCacheKey,
        compute: F,
    ) -> Option<DmSafetyInfo>
    where
        F: FnOnce() -> Option<DmSafetyInfo>,
    {
        if let Some((ref cached_key, ref cached_val)) = self.cached
            && cached_key == &key
        {
            return cached_val.clone();
        }
        let val = compute();
        self.cached = Some((key, val.clone()));
        val
    }

    pub(crate) fn invalidate(&mut self) {
        self.cached = None;
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PendingUnencryptedDmAction {
    ComposerSubmit,
    RemoteMedia {
        att: NexusAttachment,
        reply_to: Option<ReplyToInfo>,
    },
    SlashCommand {
        command: &'static str,
        reply_to: Option<ReplyToInfo>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct UnencryptedDmConfirmState {
    pub(crate) channel_id: String,
    pub(crate) peer_name: String,
    pub(crate) status: DmE2eeStatus,
    pub(crate) preview_label: String,
    pub(crate) action: PendingUnencryptedDmAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavSection {
    Server,
    DirectMessages,
    Suggestions,
    Fixes,
}

struct SidebarChannelRow {
    channel: NexusChannel,
    is_selected: bool,
    unread: u32,
    peer_online: Option<bool>,
    peer_avatar: Option<(String, String, Option<Arc<Image>>)>,
    voice_peers: Vec<VoicePeerState>,
}

pub(crate) enum AppScreen {
    RestoringSession,
    Login(Box<LoginScreenState>),
    Workspace(Box<LiveWorkspaceState>),
}

#[derive(Debug, Clone)]
pub(crate) enum UpdaterUiState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateArtifactInfo),
    Downloading {
        info: UpdateArtifactInfo,
        progress: UpdateDownloadProgress,
    },
    Ready(VerifiedUpdateFile),
    Error,
}

pub(crate) type PendingVoiceCleanup = Arc<Mutex<Option<(String, Option<String>)>>>;

pub(crate) struct LiveWorkspaceState {
    pub(crate) engine: AstraSessionEngine,
    pub(crate) snapshot: AppState,
    pub(crate) nav_section: NavSection,
    pub(crate) composer: ComposerBuffer,
    pub(crate) timeline_scroll: ScrollHandle,
    pub(crate) timeline_msg_child_indices: HashMap<String, usize>,
    pub(crate) last_timeline_channel_id: String,
    pub(crate) last_timeline_tail_msg_id: Option<String>,
    pub(crate) stick_to_bottom: bool,
    pub(crate) pagination_anchor: Option<PaginationAnchor>,
    pub(crate) pending_scroll_target: Option<PendingScrollTarget>,
    pub(crate) autoload_rearm_required: bool,
    pub(crate) pending_attachment: Option<PickedAttachmentFile>,
    pub(crate) pending_view_once: bool,
    pub(crate) uploading_attachment: bool,
    pub(crate) view_once_viewer: Option<ViewOnceViewerState>,
    pub(crate) view_once_viewer_gen: u64,
    /// RAM-only cache of decoded/decrypted `RenderImage` previews (NEVER written to disk for E2EE!).
    pub(crate) image_cache: HashMap<String, Arc<RenderImage>>,
    /// FIFO/LRU eviction order paired with `image_cache` (bounded to 48 render images with `cx.drop_image`).
    pub(crate) image_lru: VecDeque<String>,
    pub(crate) images_loading: HashSet<String>,
    pub(crate) images_failed: HashMap<String, String>,
    /// Persistent LRU disk cache for non-E2EE media previews/attachments ONLY.
    pub(crate) disk_cache: Arc<DiskMediaCache>,
    /// RAM-only cache of user/peer avatars (`url -> Image`), bounded LRU 80.
    pub(crate) avatar_cache: HashMap<String, Arc<Image>>,
    pub(crate) avatar_lru: VecDeque<String>,
    pub(crate) avatars_loading: HashSet<String>,
    pub(crate) avatars_failed: HashSet<String>,
    /// Bounded semaphores so opening a channel never floods the origin with 200+ sockets.
    pub(crate) preview_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) avatar_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) last_scroll_autoload_ms: i64,
    pub(crate) voice_ui: VoiceUiState,
    pub(crate) voice_refresh_stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) voice_op_seq: Arc<AtomicU64>,
    pub(crate) voice_op_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) pending_voice_cleanup: PendingVoiceCleanup,
    // --- Persisted Desktop Prefs & Modals ---
    pub(crate) appearance: AppearancePrefs,
    pub(crate) voice_dsp: VoiceDspPrefs,
    pub(crate) profile_overrides: LocalProfileOverrides,
    pub(crate) settings_modal: SettingsModalState,
    pub(crate) profile_modal: Option<ProfileModalState>,
    pub(crate) local_banner_files: HashMap<String, String>,
    pub(crate) banner_cache: HashMap<String, Arc<RenderImage>>,
    pub(crate) banner_cache_order: VecDeque<String>,
    pub(crate) banner_surface_was_visible: bool,
    pub(crate) banners_loading: HashSet<String>,
    pub(crate) banners_failed: HashSet<String>,
    pub(crate) feedback: FeedbackUiState,
    pub(crate) admin_modal: AdminModalState,
    pub(crate) server_health: Option<ServerHealthReport>,
    pub(crate) server_health_loading: bool,
    pub(crate) server_health_error: Option<String>,
    pub(crate) backup_busy: bool,
    pub(crate) backup_notice: Option<(bool, String)>,
    pub(crate) last_realtime_connected_ms: Option<i64>,
    pub(crate) last_realtime_transport: String,
    pub(crate) realtime_grace_timer_gen: u64,
    // --- Stage 4 Chat Parity & E2EE Safety Number ---
    pub(crate) replying_to: Option<ReplyToInfo>,
    pub(crate) editing_message: Option<EditingMessageState>,
    pub(crate) confirm_delete_message: Option<DeleteMessageConfirmState>,
    pub(crate) confirmed_unencrypted_dm_channels: HashSet<String>,
    pub(crate) confirm_unencrypted_dm: Option<UnencryptedDmConfirmState>,
    pub(crate) show_pins_panel: bool,
    pub(crate) search_open: bool,
    pub(crate) search_query: String,
    pub(crate) search_all_channels: bool,
    pub(crate) search_results: Vec<NexusMessage>,
    pub(crate) search_seq: u64,
    pub(crate) search_seq_atomic: Arc<AtomicU64>,
    pub(crate) search_server_loading: bool,
    pub(crate) highlighted_message_id: Option<String>,
    pub(crate) highlighted_message_started_at: Option<Instant>,
    pub(crate) safety_modal: Option<DmSafetyInfo>,
    pub(crate) dm_safety_cache: DmSafetyInfoCache,
    // --- Stage 5 Voice Messages & Video Notes ---
    pub(crate) media_notes: MediaNotesUiState,
    // --- Stage 6 Liquid Glass cursor parallax throttling ---
    pub(crate) last_parallax_mouse: Option<gpui::Point<gpui::Pixels>>,
    // --- Stage 7 Upgraded Composer Caret, "+" Menu & Poll Modal ---
    pub(crate) composer_blink_active: bool,
    pub(crate) composer_plus_menu_open: bool,
    pub(crate) composer_games_submenu_open: bool,
    pub(crate) plus_btn_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pub(crate) poll_modal: Option<PollCreateModalState>,
    // --- Stage 8 Native VSync Procedural D3D11 Wallpapers ---
    pub(crate) wallpaper_anim_phase_secs: f64,
    pub(crate) wallpaper_anim_last_tick: Instant,
    // --- Stage 9 Liquid Glass Emoji / Stickers / GIF Picker ---
    pub(crate) media_picker: MediaPickerState,
    pub(crate) picker_preview_semaphore: Arc<tokio::sync::Semaphore>,
}

impl Drop for LiveWorkspaceState {
    fn drop(&mut self) {
        if let Some(rec) = self.media_notes.voice_recorder.take() {
            rec.cancel();
        }
        if let Some(stop_tx) = self.media_notes.voice_record_tick_stop.take() {
            let _ = stop_tx.send(());
        }
        if let Some(stop_tx) = self.media_notes.playback_tick_stop.take() {
            let _ = stop_tx.send(());
        }
        self.media_notes.playback.stop();
        if let Some(stop_tx) = self.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        self.engine.stop();
    }
}

impl LiveWorkspaceState {
    fn new(engine: AstraSessionEngine, disk_cache: Arc<DiskMediaCache>) -> Self {
        let snapshot = engine.snapshot_state();
        let preview_mode = CallUiPreviewMode::from_env();
        let mut voice_ui = VoiceUiState {
            preview_mode,
            ..Default::default()
        };
        match preview_mode {
            Some(CallUiPreviewMode::Outgoing | CallUiPreviewMode::Incoming) => {
                voice_ui.ringing_started_at = Some(
                    Instant::now()
                        .checked_sub(Duration::from_secs(7))
                        .unwrap_or_else(Instant::now),
                );
            }
            Some(CallUiPreviewMode::Active) => {
                voice_ui.connected_at = Some(
                    Instant::now()
                        .checked_sub(Duration::from_secs(84))
                        .unwrap_or_else(Instant::now),
                );
                voice_ui.show_voice_stage = false;
            }
            Some(CallUiPreviewMode::Stage) => {
                voice_ui.connected_at = Some(
                    Instant::now()
                        .checked_sub(Duration::from_secs(84))
                        .unwrap_or_else(Instant::now),
                );
                voice_ui.show_voice_stage = true;
            }
            None => {}
        }
        Self {
            engine,
            snapshot,
            nav_section: NavSection::Server,
            composer: ComposerBuffer::default(),
            timeline_scroll: ScrollHandle::new(),
            timeline_msg_child_indices: HashMap::new(),
            last_timeline_channel_id: String::new(),
            last_timeline_tail_msg_id: None,
            stick_to_bottom: true,
            pagination_anchor: None,
            pending_scroll_target: None,
            autoload_rearm_required: false,
            pending_attachment: None,
            pending_view_once: false,
            uploading_attachment: false,
            view_once_viewer: None,
            view_once_viewer_gen: 0,
            image_cache: HashMap::new(),
            image_lru: VecDeque::new(),
            images_loading: HashSet::new(),
            images_failed: HashMap::new(),
            disk_cache,
            avatar_cache: HashMap::new(),
            avatar_lru: VecDeque::new(),
            avatars_loading: HashSet::new(),
            avatars_failed: HashSet::new(),
            preview_semaphore: Arc::new(tokio::sync::Semaphore::new(8)),
            avatar_semaphore: Arc::new(tokio::sync::Semaphore::new(6)),
            last_scroll_autoload_ms: 0,
            voice_ui,
            voice_refresh_stop: None,
            voice_op_seq: Arc::new(AtomicU64::new(0)),
            voice_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            pending_voice_cleanup: Arc::new(Mutex::new(None)),
            appearance: AppearancePrefs::default(),
            voice_dsp: VoiceDspPrefs::default(),
            profile_overrides: LocalProfileOverrides::default(),
            settings_modal: SettingsModalState::default(),
            profile_modal: None,
            local_banner_files: HashMap::new(),
            banner_cache: HashMap::new(),
            banner_cache_order: VecDeque::new(),
            banner_surface_was_visible: false,
            banners_loading: HashSet::new(),
            banners_failed: HashSet::new(),
            feedback: FeedbackUiState::default(),
            admin_modal: AdminModalState::default(),
            server_health: None,
            server_health_loading: false,
            server_health_error: None,
            backup_busy: false,
            backup_notice: None,
            last_realtime_connected_ms: None,
            last_realtime_transport: String::new(),
            realtime_grace_timer_gen: 0,
            replying_to: None,
            editing_message: None,
            confirm_delete_message: None,
            confirmed_unencrypted_dm_channels: HashSet::new(),
            confirm_unencrypted_dm: None,
            show_pins_panel: false,
            search_open: false,
            search_query: String::new(),
            search_all_channels: false,
            search_results: Vec::new(),
            search_seq: 0,
            search_seq_atomic: Arc::new(AtomicU64::new(0)),
            search_server_loading: false,
            highlighted_message_id: None,
            highlighted_message_started_at: None,
            safety_modal: None,
            dm_safety_cache: DmSafetyInfoCache::default(),
            media_notes: MediaNotesUiState::default(),
            last_parallax_mouse: None,
            composer_blink_active: false,
            composer_plus_menu_open: false,
            composer_games_submenu_open: false,
            plus_btn_bounds: Rc::new(RefCell::new(None)),
            poll_modal: None,
            wallpaper_anim_phase_secs: 0.0,
            wallpaper_anim_last_tick: Instant::now(),
            media_picker: MediaPickerState::default(),
            picker_preview_semaphore: Arc::new(tokio::sync::Semaphore::new(6)),
        }
    }

    pub(crate) fn should_animate_wallpaper(&self) -> bool {
        self.appearance.wallpaper_animated
            && self.appearance.wallpaper_speed_pct > 0
            && self.appearance.chat_wallpaper.is_animated_capable()
    }

    pub(crate) fn reset_and_close_search(&mut self) {
        self.search_open = false;
        self.search_query.clear();
        self.search_results.clear();
        self.search_server_loading = false;
        self.search_seq = self.search_seq_atomic.fetch_add(1, Ordering::AcqRel) + 1;
    }

    pub(crate) fn trim_chat_image_cache(&mut self, max_keep: usize, cx: &mut App) {
        while self.image_cache.len() > max_keep {
            let Some(oldest_key) = self.image_lru.pop_front() else {
                break;
            };
            if let Some(evicted) = self.image_cache.remove(&oldest_key) {
                cx.drop_image(evicted, None);
            }
        }
    }

    pub(crate) fn set_banner_render_image(
        &mut self,
        key: String,
        image: Option<Arc<RenderImage>>,
        cx: &mut App,
    ) {
        self.banner_cache_order.retain(|existing| existing != &key);
        let prev = match image {
            Some(img) => {
                self.banner_cache_order.push_back(key.clone());
                self.banner_cache.insert(key, img)
            }
            None => self.banner_cache.remove(&key),
        };
        if let Some(old) = prev {
            cx.drop_image(old, None);
        }
        while self.banner_cache.len() > MAX_CACHED_BANNER_IMAGES {
            let evict_idx = self
                .banner_cache_order
                .iter()
                .position(|k| !k.starts_with("local:"))
                .unwrap_or(0);
            let Some(evict_key) = self.banner_cache_order.remove(evict_idx) else {
                break;
            };
            if let Some(evicted) = self.banner_cache.remove(&evict_key) {
                cx.drop_image(evicted, None);
            }
        }
    }

    pub(crate) fn clear_all_banner_images(&mut self, cx: &mut App) {
        for (_, img) in self.banner_cache.drain() {
            cx.drop_image(img, None);
        }
        self.banner_cache_order.clear();
        self.banner_surface_was_visible = false;
        self.banners_loading.clear();
        self.banners_failed.clear();
    }

    pub(crate) fn drop_animated_banner_gpu_tiles(&self, window: &mut Window, cx: &mut App) {
        for img in self.banner_cache.values() {
            if img.frame_count() > 1 {
                cx.drop_image(img.clone(), Some(&mut *window));
            }
        }
    }

    pub(crate) fn resolve_user_banner_image(&self, user: &NexusUser) -> Option<Arc<RenderImage>> {
        if let Some(ref raw) = user.banner_url
            && let Some(rel_path) = extract_trusted_upload_path(raw)
            && let Some(img) = self.banner_cache.get(&format!("remote:{rel_path}"))
        {
            return Some(img.clone());
        }
        if self.local_banner_files.contains_key(&user.id)
            && let Some(img) = self.banner_cache.get(&format!("local:{}", user.id))
        {
            return Some(img.clone());
        }
        None
    }

    fn visible_channels(&self) -> Vec<NexusChannel> {
        match self.nav_section {
            NavSection::Server | NavSection::Suggestions | NavSection::Fixes => self
                .snapshot
                .channels
                .iter()
                .filter(|c| !c.is_dm())
                .cloned()
                .collect(),
            NavSection::DirectMessages => self
                .snapshot
                .sorted_dm_channels()
                .into_iter()
                .cloned()
                .collect(),
        }
    }

    fn active_channel(&self) -> Option<&NexusChannel> {
        let id = self.snapshot.active_channel_id.as_deref()?;
        self.snapshot.channels.iter().find(|c| c.id == id)
    }
}

/// Top-level GPUI application view orchestrating Session Restore -> Login (Password/2FA/QR) -> Live Workspace.
pub struct AstraWorkspaceView {
    focus_handle: FocusHandle,
    pub(crate) screen: AppScreen,
    auth: AuthManager,
    http: AstraHttpClient,
    pub(crate) store: LocalStore,
    platform: Arc<dyn DesktopPlatformHooks>,
    pub(crate) voice: Arc<dyn VoiceEngine>,
    call_tone: CallTonePlayer,
    rt_handle: tokio::runtime::Handle,
    shutdown_signaled: bool,
    logout_in_flight: bool,
    incoming_call_toast_active: AtomicBool,
    pub(crate) probe_in_flight: bool,
    pub(crate) active_origin: String,
    pub(crate) route_16k_capped: bool,
    transport_badge: SharedString,
    pub(crate) status_banner: SharedString,
    status_toast_level: ToastLevel,
    status_toast_visible: bool,
    status_toast_gen: u64,
    status_toast_shown_at: Option<Instant>,
    pub(crate) updater_state: UpdaterUiState,
    update_install_in_flight: bool,
}

impl Focusable for AstraWorkspaceView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for AstraWorkspaceView {
    fn drop(&mut self) {
        if self.shutdown_signaled {
            self.store.checkpoint_and_close();
            return;
        }
        self.shutdown_signaled = true;
        self.call_tone.stop();
        self.platform.set_tray_unread_count(0);
        let _ = self.platform.set_push_to_talk_hotkey(None);
        let cleanup = extract_shutdown_call_state(&mut self.screen);
        let voice = self.voice.clone();
        if cleanup.is_some() || !matches!(voice.state(), VoiceConnectionState::Disconnected) {
            let store = self.store.clone();
            self.rt_handle.spawn(shutdown_calls_engine_and_store(
                voice, cleanup, store, 1_500,
            ));
        } else {
            self.store.checkpoint_and_close();
        }
    }
}

impl AstraWorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let platform = create_platform_hooks();
        let install_mode = platform.detect_install_mode();
        tracing::info!(?install_mode, "Detected Astra installation mode");
        let voice = create_voice_engine();
        let db_path = platform.app_data_dir().join("astra_desktop.sqlite3");
        let store = LocalStore::open(&db_path).unwrap_or_else(|err| {
            tracing::warn!(%err, "Falling back to in-memory SQLite LocalStore");
            LocalStore::open_in_memory().expect("in-memory SQLite store")
        });

        let default_origin = ALT_TLS_ORIGINS[0];
        let http = AstraHttpClient::new(default_origin).expect("AstraHttpClient init");
        let secret_adapter = Arc::new(PlatformSecretStoreAdapter::new(platform.clone()));
        let auth = AuthManager::new(http.clone(), store.clone(), secret_adapter);

        // Register clean app-quit hook so LiveKit, WGC, WASAPI, session tasks, and SQLite stop before exit.
        let voice_on_quit = voice.clone();
        let store_on_quit = store.clone();
        let tokio_handle_on_quit = cx.global::<TokioBridge>().handle();
        let rt_handle = tokio_handle_on_quit.clone();
        cx.on_app_quit(move |view, cx| {
            let already_signaled = view.shutdown_signaled;
            view.shutdown_signaled = true;
            if !already_signaled {
                view.call_tone.stop();
                view.platform.set_tray_unread_count(0);
                let _ = view.platform.set_push_to_talk_hotkey(None);
                view.clear_workspace_gpu_assets(cx);
            }
            let cleanup = if already_signaled {
                None
            } else {
                extract_shutdown_call_state(&mut view.screen)
            };
            let voice_q = voice_on_quit.clone();
            let store_q = store_on_quit.clone();
            let rt_q = tokio_handle_on_quit.clone();
            async move {
                if already_signaled {
                    return;
                }
                let _ = rt_q
                    .spawn(shutdown_calls_engine_and_store(
                        voice_q, cleanup, store_q, 2_000,
                    ))
                    .await;
            }
        })
        .detach();

        // Listen for background tokio events without ever blocking GPUI's UI thread
        if let Some(rx) = cx.global::<TokioBridge>().take_receiver() {
            cx.spawn(async move |this, cx| {
                while let Ok(ev) = rx.recv().await {
                    let updated = this.update(cx, |view, cx| {
                        view.handle_core_event(ev, cx);
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        // Forward `VoiceEngine` events (connection state, participants, VAD, ping, coalesced video frames) to GPUI
        let mut voice_rx = voice.subscribe_events();
        let voice_for_events = voice.clone();
        let voice_tx = cx.global::<TokioBridge>().sender();
        let (video_slot, video_wake) = cx.global::<TokioBridge>().latest_video_slot();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match voice_rx.recv().await {
                    Ok(VoiceEngineEvent::StateChanged(st)) => {
                        let _ = voice_tx.send(DesktopCoreEvent::VoiceStateChanged(st)).await;
                    }
                    Ok(VoiceEngineEvent::UnexpectedDisconnect { room_id, reason }) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceUnexpectedlyDisconnected {
                                room_id,
                                reason,
                            })
                            .await;
                    }
                    Ok(VoiceEngineEvent::ParticipantsChanged(list)) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceParticipantsChanged(list))
                            .await;
                    }
                    Ok(VoiceEngineEvent::ActiveSpeakersChanged(_)) => {}
                    Ok(VoiceEngineEvent::LocalSpeakingChanged(speaking)) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceLocalSpeakingChanged(speaking))
                            .await;
                    }
                    Ok(VoiceEngineEvent::PingUpdated(ms)) => {
                        let _ = voice_tx.send(DesktopCoreEvent::VoicePingUpdated(ms)).await;
                    }
                    Ok(VoiceEngineEvent::VideoFrameReady {
                        identity,
                        kind,
                        frame,
                    }) => {
                        // Coalesce into latest-frame slot so paused/minimized UI never queues >1 frame/track!
                        video_slot.lock().insert((identity, kind), frame);
                        if !video_wake.swap(true, Ordering::AcqRel) {
                            let _ = voice_tx
                                .send(DesktopCoreEvent::VoiceVideoFramesPending)
                                .await;
                        }
                    }
                    Ok(VoiceEngineEvent::VideoTrackClosed { identity, kind }) => {
                        video_slot.lock().remove(&(identity.clone(), kind));
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceVideoTrackClosed { identity, kind })
                            .await;
                    }
                    Ok(VoiceEngineEvent::ScreenShareEnded { reason }) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceScreenShareEnded(reason))
                            .await;
                    }
                    Ok(VoiceEngineEvent::MicrophoneStatusChanged { unavailable_reason }) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceMicrophoneStatusChanged(
                                unavailable_reason,
                            ))
                            .await;
                    }
                    Ok(VoiceEngineEvent::AudioDeviceFallback {
                        direction,
                        previous_device,
                        new_device,
                        reason,
                    }) => {
                        let v = voice_for_events.clone();
                        let snap = tokio::task::spawn_blocking(move || v.list_audio_devices())
                            .await
                            .unwrap_or_default();
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceAudioDeviceFallback {
                                direction,
                                previous_device,
                                new_device,
                                reason,
                                snap,
                            })
                            .await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Forward OS tray commands & global WH_KEYBOARD_LL hotkeys (PTT / Mute / Deafen) into GPUI
        let mut platform_rx = platform.subscribe_platform_events();
        let platform_tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match platform_rx.recv().await {
                    Ok(ev) => {
                        let _ = platform_tx.send(DesktopCoreEvent::PlatformAction(ev)).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Kick off initial 2-stage mirror discovery + saved session restore on tokio
        let bridge = cx.global::<TokioBridge>();
        let tx = bridge.sender();
        let auth_clone = auth.clone();
        let http_clone = http.clone();
        bridge.spawn(async move {
            let _ = tx.send(DesktopCoreEvent::MirrorProbeStarted).await;
            let probe_res = http_clone.discover_and_select_mirror_fast(None).await;
            let probe_failed = probe_res.is_err();
            match probe_res {
                Ok(win) => {
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Ok(win)))
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Err(err.to_string())))
                        .await;
                }
            }
            let restore_res = auth_clone
                .restore_session_startup(probe_failed)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::SessionRestoreFinished(restore_res))
                .await;
        });

        let status_banner: SharedString = format!(
            "{} • SQLite WAL v{} • Проверка сохранённой сессии...",
            platform.platform_name(),
            store.schema_version().unwrap_or(1),
        )
        .into();

        Self {
            focus_handle,
            screen: AppScreen::RestoringSession,
            auth,
            http,
            store,
            platform,
            voice,
            call_tone: CallTonePlayer::new(),
            rt_handle,
            shutdown_signaled: false,
            logout_in_flight: false,
            incoming_call_toast_active: AtomicBool::new(false),
            probe_in_flight: true,
            active_origin: default_origin.to_string(),
            route_16k_capped: false,
            transport_badge: "Поиск зеркала (?probe=18k)...".into(),
            status_banner,
            status_toast_level: ToastLevel::Info,
            status_toast_visible: false,
            status_toast_gen: 0,
            status_toast_shown_at: None,
            updater_state: UpdaterUiState::Idle,
            update_install_in_flight: false,
        }
    }

    pub(crate) fn set_status_banner(
        &mut self,
        msg: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let text = msg.into();
        let level = classify_toast_level(&text);
        self.set_status_banner_with_level(text, level, cx);
    }

    pub(crate) fn set_status_banner_with_level(
        &mut self,
        msg: impl Into<SharedString>,
        level: ToastLevel,
        cx: &mut Context<Self>,
    ) {
        let text = msg.into();
        self.status_banner = text;
        self.status_toast_level = level;
        self.status_toast_gen = self.status_toast_gen.wrapping_add(1);

        if self.status_banner.trim().is_empty() || !matches!(self.screen, AppScreen::Workspace(_)) {
            self.status_toast_visible = false;
            self.status_toast_shown_at = None;
            return;
        }

        self.status_toast_visible = true;
        self.status_toast_shown_at = Some(Instant::now());
        let expected_gen = self.status_toast_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(TOAST_HOLD_MS))
                .await;
            loop {
                let keep_fading = this
                    .update(cx, |view, cx| {
                        if !view.status_toast_visible || view.status_toast_gen != expected_gen {
                            return false;
                        }
                        let elapsed_ms = view
                            .status_toast_shown_at
                            .map_or(TOAST_TOTAL_MS, |t| t.elapsed().as_millis() as u64);
                        if elapsed_ms >= TOAST_TOTAL_MS {
                            view.status_toast_visible = false;
                            view.status_toast_shown_at = None;
                            cx.notify();
                            false
                        } else {
                            cx.notify();
                            true
                        }
                    })
                    .unwrap_or(false);
                if !keep_fading {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(24))
                    .await;
            }
        })
        .detach();
    }

    pub(crate) fn dismiss_status_toast(&mut self, cx: &mut Context<Self>) {
        self.status_toast_gen = self.status_toast_gen.wrapping_add(1);
        self.status_toast_visible = false;
        self.status_toast_shown_at = None;
        cx.notify();
    }

    fn dismiss_incoming_call_toast(&self) {
        if self
            .incoming_call_toast_active
            .swap(false, Ordering::AcqRel)
        {
            self.platform.dismiss_incoming_call_notification();
        }
    }

    fn sync_call_tone(&self) {
        if let AppScreen::Workspace(ref ws) = self.screen {
            if ws.snapshot.incoming_call.is_none() {
                self.dismiss_incoming_call_toast();
            }
            let desired = desired_call_tone(
                ws.snapshot.incoming_call.is_some(),
                ws.snapshot.outgoing_call.is_some(),
                ws.voice_ui.ringing_call_key.is_some(),
                &ws.voice_ui.connection,
                ws.voice_ui.preview_mode.is_some(),
            );
            self.call_tone
                .sync(desired, ws.voice_dsp.selected_output_id.as_deref());
        } else {
            self.dismiss_incoming_call_toast();
            self.call_tone.stop();
        }
    }

    fn enter_workspace(&mut self, bundle: BootstrapBundle, cx: &mut Context<Self>) {
        if let AppScreen::Login(ref mut login) = self.screen {
            login.cancel_qr();
        }
        let offline_cached = bundle.offline_cached;
        let engine =
            AstraSessionEngine::from_bootstrap(self.http.clone(), self.store.clone(), bundle);
        let rt_handle = cx.global::<TokioBridge>().handle();
        engine.start_on(&rt_handle);

        // Forward `AstraSessionEngine` UI events into `TokioBridge` -> GPUI
        let mut engine_rx = engine.subscribe_ui();
        let eng_ev = engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match engine_rx.recv().await {
                    Ok(SessionUiEvent::StateChanged) => {
                        let _ = tx.send(DesktopCoreEvent::EngineStateChanged).await;
                    }
                    Ok(SessionUiEvent::SessionRevoked) => {
                        let _ = tx
                            .send(DesktopCoreEvent::SessionRevoked(
                                "Сессия завершена на другом устройстве. Войдите снова.".into(),
                            ))
                            .await;
                        break;
                    }
                    Ok(SessionUiEvent::AccountBanned(reason)) => {
                        let _ = tx.send(DesktopCoreEvent::SessionRevoked(reason)).await;
                        break;
                    }
                    Ok(SessionUiEvent::AccountDeleted(reason)) => {
                        let _ = tx.send(DesktopCoreEvent::AccountDeleted(reason)).await;
                        break;
                    }
                    Ok(SessionUiEvent::UserDeleted(user_id)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::AdminUserDeletedRealtime(user_id))
                            .await;
                    }
                    Ok(SessionUiEvent::IncomingMessageNotification(notice)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::IncomingMessageToast(notice))
                            .await;
                    }
                    Ok(SessionUiEvent::MirrorSwitched(res)) => {
                        let _ = tx.send(DesktopCoreEvent::MirrorSwitched(res)).await;
                    }
                    Ok(SessionUiEvent::IncomingCall(banner)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::IncomingCallReceived(banner))
                            .await;
                    }
                    Ok(SessionUiEvent::CallAccepted {
                        channel_id,
                        with_video,
                    }) => {
                        let _ = tx
                            .send(DesktopCoreEvent::CallAccepted {
                                channel_id,
                                with_video,
                            })
                            .await;
                    }
                    Ok(SessionUiEvent::CallEnded { channel_id, reason }) => {
                        let _ = tx
                            .send(DesktopCoreEvent::CallEnded { channel_id, reason })
                            .await;
                    }
                    Ok(SessionUiEvent::VoiceKicked { channel_id }) => {
                        let _ = tx.send(DesktopCoreEvent::VoiceKicked(channel_id)).await;
                    }
                    Ok(SessionUiEvent::StickersInvalidated) => {
                        if let Ok(packs) = eng_ev.fetch_stickers().await {
                            let _ = tx.send(DesktopCoreEvent::StickersLoaded(Ok(packs))).await;
                        }
                    }
                    Ok(SessionUiEvent::FeedbackUpdated(ticket)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::FeedbackRealtimeUpdated(Box::new(
                                LocalFeedbackTicket::from(*ticket),
                            )))
                            .await;
                    }
                    Ok(SessionUiEvent::FeedbackDeleted(ticket_id)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::FeedbackRealtimeDeleted(ticket_id))
                            .await;
                    }
                    Ok(SessionUiEvent::FeedbackRefreshRequested) => {
                        let _ = tx
                            .send(DesktopCoreEvent::FeedbackRealtimeRefreshRequested)
                            .await;
                    }
                    Ok(SessionUiEvent::Notice(msg)) => {
                        let _ = tx.send(DesktopCoreEvent::StatusNotice(msg)).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let _ = tx.send(DesktopCoreEvent::EngineStateChanged).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Trigger initial page load for active channel & sync friends list
        let initial_ch = engine.snapshot_state().active_channel_id.clone();
        let eng_friends = engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = eng_friends.refresh_friends().await;
            if let Some(ch_id) = initial_ch {
                eng_friends.select_channel(&ch_id).await;
            }
        });

        let appearance =
            DesktopPrefsStore::load_json::<AppearancePrefs>(&self.store, KEY_APPEARANCE)
                .unwrap_or_default();
        let voice_dsp = DesktopPrefsStore::load_json::<VoiceDspPrefs>(&self.store, KEY_VOICE_DSP)
            .unwrap_or_default();
        let profile_overrides = LocalProfileOverrides::default();
        let feedback_tickets = DesktopPrefsStore::load_json::<Vec<LocalFeedbackTicket>>(
            &self.store,
            KEY_FEEDBACK_LOCAL,
        )
        .unwrap_or_default();

        AstraTheme::apply_appearance(&appearance);
        self.voice.set_dsp_config(voice_dsp.to_rtc_dsp_config());
        self.voice
            .seed_participant_volumes(&voice_dsp.peer_volumes_pct);
        if voice_dsp.selected_input_id.is_some()
            || voice_dsp.selected_output_id.is_some()
            || voice_dsp.selected_camera_id.is_some()
        {
            let voice = self.voice.clone();
            let mic_id = voice_dsp.selected_input_id.clone();
            let spk_id = voice_dsp.selected_output_id.clone();
            let cam_id = voice_dsp.selected_camera_id.clone();
            cx.global::<TokioBridge>().spawn(async move {
                if let Some(m) = mic_id {
                    let _ = voice.select_input_device(Some(m)).await;
                }
                if let Some(s) = spk_id {
                    let _ = voice.select_output_device(Some(s)).await;
                }
                if let Some(c) = cam_id {
                    let _ = voice.select_camera_device(Some(c)).await;
                }
            });
        }

        let disk_cache = Arc::new(DiskMediaCache::new(
            self.platform.app_data_dir().join("media_cache"),
        ));
        let mut ws = LiveWorkspaceState::new(engine, disk_cache);
        ws.appearance = appearance;
        ws.voice_dsp = voice_dsp;
        ws.voice_ui.ptt_mode = ws.voice_dsp.ptt_mode;
        if ws.voice_ui.ptt_mode {
            let hotkey = ws.voice_dsp.normalized_ptt_hotkey();
            if self
                .platform
                .set_push_to_talk_hotkey(Some(&hotkey))
                .is_err()
            {
                ws.voice_ui.ptt_mode = false;
                ws.voice_dsp.ptt_mode = false;
                let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
            }
        } else {
            let _ = self.platform.set_push_to_talk_hotkey(None);
        }
        ws.profile_overrides = profile_overrides;
        ws.local_banner_files = load_local_banner_map(&self.store);
        ws.feedback = FeedbackUiState::from_tickets(feedback_tickets);
        ws.media_picker.recent_emojis =
            DesktopPrefsStore::load_json::<Vec<String>>(&self.store, KEY_RECENT_EMOJIS)
                .unwrap_or_default();
        if ws.snapshot.realtime_connected {
            ws.last_realtime_connected_ms = Some(unix_now_ms());
            ws.last_realtime_transport = ws.snapshot.realtime_transport.clone();
        }
        let current_user_banner_seed = ws.snapshot.current_user.clone();
        self.logout_in_flight = false;
        self.screen = AppScreen::Workspace(Box::new(ws));
        self.sync_call_tone();
        if offline_cached {
            self.set_status_banner_with_level(
                "Офлайн-режим (кэш SQLite WAL) • ожидание связи...",
                ToastLevel::Warning,
                cx,
            );
        } else {
            self.set_status_banner_with_level(
                format!(
                    "В сети • E2EE P-256 активен • {}",
                    self.platform.platform_name()
                ),
                ToastLevel::Success,
                cx,
            );
        }
        let start_preview_timer = preview_mode_is_connected(&self.screen);
        self.trigger_load_feedback(cx);
        self.schedule_feedback_attachment_previews(cx);
        self.schedule_image_previews(cx);
        self.schedule_avatar_loads(cx);
        if let Some(ref cur) = current_user_banner_seed {
            self.schedule_user_banner_load(cur, cx);
        }
        if start_preview_timer {
            self.ensure_call_timer_loop(cx);
        }
        cx.notify();
    }

    fn handle_core_event(&mut self, ev: DesktopCoreEvent, cx: &mut Context<Self>) {
        match ev {
            DesktopCoreEvent::MirrorProbeStarted => {
                self.probe_in_flight = true;
                self.transport_badge = "Проба зеркал ?probe=18k...".into();
            }
            DesktopCoreEvent::MirrorProbeFinished(Ok(res)) => {
                self.probe_in_flight = false;
                self.active_origin = res.origin.clone();
                self.route_16k_capped = res.route_16k_capped;
                let mode = if res.route_16k_capped {
                    "16 KB Anti-TSPU (Slice + Polling)"
                } else {
                    "Direct Alt-TLS"
                };
                self.transport_badge = format!("{mode} • {} ms", res.latency_ms).into();
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.engine.apply_mirror_switch(&res, false);
                    ws.snapshot = ws.engine.snapshot_state();
                }
                self.set_status_banner_with_level(
                    format!("Зеркало: {} ({} ms)", res.origin, res.latency_ms),
                    ToastLevel::Success,
                    cx,
                );
            }
            DesktopCoreEvent::MirrorProbeFinished(Err(err)) => {
                self.probe_in_flight = false;
                self.transport_badge = "Нет ответа от зеркал".into();
                self.set_status_banner_with_level(
                    format!("Проба зеркал: {err}"),
                    ToastLevel::Error,
                    cx,
                );
            }
            DesktopCoreEvent::SessionRestoreFinished(res) => match res {
                Ok(SessionRestoreOutcome::Restored(bundle)) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Ok(SessionRestoreOutcome::NeedsLogin) => {
                    self.screen = AppScreen::Login(Box::default());
                    self.set_status_banner_with_level(
                        "Войдите в аккаунт Astra Nexus",
                        ToastLevel::Info,
                        cx,
                    );
                }
                Ok(SessionRestoreOutcome::Banned(reason)) => {
                    let login = LoginScreenState {
                        error_message: Some(reason),
                        ..Default::default()
                    };
                    self.screen = AppScreen::Login(Box::new(login));
                }
                Ok(SessionRestoreOutcome::TransientSecretStoreError(msg)) => {
                    let login = LoginScreenState {
                        error_message: Some(format!(
                            "Хранилище ключей временно недоступно ({msg}). Разблокируйте связку ключей и повторите попытку."
                        )),
                        ..Default::default()
                    };
                    self.screen = AppScreen::Login(Box::new(login));
                }
                Err(err) => {
                    let login = LoginScreenState {
                        error_message: Some(format!("Ошибка восстановления сессии: {err}")),
                        ..Default::default()
                    };
                    self.screen = AppScreen::Login(Box::new(login));
                }
            },
            DesktopCoreEvent::PasswordLoginFinished(res) => match res {
                Ok(PasswordLoginOutcome::Authenticated(bundle)) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Ok(PasswordLoginOutcome::Requires2FA {
                    message,
                    temp_token,
                }) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.requires_2fa = true;
                        if temp_token.is_some() {
                            login.temp_token = temp_token;
                        }
                        login.active_field = LoginField::Totp;
                        login.error_message = None;
                        login.info_message = Some(message);
                    }
                }
                Ok(PasswordLoginOutcome::Invalid2FA {
                    message,
                    temp_token,
                }) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.requires_2fa = true;
                        if temp_token.is_some() {
                            login.temp_token = temp_token;
                        }
                        login.active_field = LoginField::Totp;
                        login.totp_code.clear();
                        login.error_message = Some(message);
                    }
                }
                Err(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.error_message = Some(err);
                    }
                }
            },
            DesktopCoreEvent::RegisterFinished(res) => match res {
                Ok(bundle) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Err(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.error_message = Some(err);
                    }
                }
            },
            DesktopCoreEvent::PasswordResetFinished(res) => {
                if let AppScreen::Login(ref mut login) = self.screen {
                    login.submitting = false;
                    match res {
                        Ok(msg) => {
                            login.switch_to_password_login();
                            login.reset_code.clear();
                            login.new_password.clear();
                            login.password.clear();
                            login.reset_2fa();
                            login.active_field = LoginField::Password;
                            login.info_message = Some(msg);
                        }
                        Err(err) => {
                            login.error_message = Some(err);
                        }
                    }
                }
            }
            DesktopCoreEvent::QrSessionStarted { session_gen, res } => {
                if let AppScreen::Login(ref mut login) = self.screen
                    && login.is_active_qr_generation(session_gen)
                {
                    login.qr_init_cancel_guard = None;
                    login.qr_loading = false;
                    match res {
                        Ok((info, guard)) => {
                            login.qr_matrix = QrMatrixRender::from_payload(&info.payload);
                            login.qr_payload = Some(info.payload);
                            login.qr_cancel_guard = Some(guard);
                            login.qr_status_text =
                                "Отсканируйте QR в мобильном приложении Astra Nexus (подписка qr:<id> активна)".into();
                            login.error_message = None;
                        }
                        Err(err) => {
                            login.qr_status_text = format!("Ошибка создания QR: {err}");
                            login.error_message = Some(err);
                        }
                    }
                } else if let Ok((_, guard_arc)) = res
                    && let Some(mut g) = guard_arc.lock().take()
                {
                    g.cancel();
                }
            }
            DesktopCoreEvent::QrApprovalUpdate {
                session_gen,
                outcome,
            } => {
                if matches!(
                    self.screen,
                    AppScreen::Login(ref login) if login.is_active_qr_generation(session_gen)
                ) {
                    match outcome {
                        QrApprovalOutcome::Approved { token, user } => {
                            if let AppScreen::Login(ref mut login) = self.screen {
                                login.qr_status_text = format!(
                                    "Подтверждено ({})! Загрузка чатов...",
                                    user.effective_display_name()
                                );
                            }
                            let auth = self.auth.clone();
                            let tx = cx.global::<TokioBridge>().sender();
                            cx.global::<TokioBridge>().spawn(async move {
                                let res = auth
                                    .complete_login_bootstrap(token, *user)
                                    .await
                                    .map(Box::new)
                                    .map_err(|e| e.api_error_message());
                                let _ = tx.send(DesktopCoreEvent::QrBootstrapFinished(res)).await;
                            });
                        }
                        QrApprovalOutcome::Expired => {
                            if let AppScreen::Login(ref mut login) = self.screen {
                                login.cancel_qr();
                                login.qr_status_text =
                                    "Срок действия QR-кода истёк (150 с). Нажмите «Обновить QR»."
                                        .into();
                            }
                        }
                        QrApprovalOutcome::Cancelled => {}
                        QrApprovalOutcome::Error(err) => {
                            if let AppScreen::Login(ref mut login) = self.screen {
                                login.error_message = Some(err);
                            }
                        }
                    }
                }
            }
            DesktopCoreEvent::QrBootstrapFinished(res) => match res {
                Ok(bundle) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Err(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.error_message =
                            Some(format!("Ошибка загрузки данных после QR: {err}"));
                    }
                }
            },
            DesktopCoreEvent::EngineStateChanged => {
                let mut start_call_timer = false;
                let mut grace_timer_to_schedule: Option<u64> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    let prev_active_ch = ws.snapshot.active_channel_id.clone();
                    let prev_rt_connected = ws.snapshot.realtime_connected;
                    ws.snapshot = ws.engine.snapshot_state();
                    if ws.snapshot.active_channel_id != prev_active_ch {
                        ws.trim_chat_image_cache(24, cx);
                        ws.pending_view_once = false;
                        ws.media_notes.voice_view_once = false;
                        ws.media_notes.video_note_view_once = false;
                        ws.view_once_viewer_gen = ws.view_once_viewer_gen.wrapping_add(1);
                        if let Some(viewer) = ws.view_once_viewer.take() {
                            viewer.drop_gpu_images(cx);
                        }
                        if ws
                            .media_notes
                            .playback
                            .active_key()
                            .is_some_and(|k| k.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
                        {
                            ws.media_notes.playback.stop();
                        }
                        if ws
                            .media_notes
                            .active_video_silent
                            .as_ref()
                            .is_some_and(|v| v.key.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
                        {
                            ws.media_notes.active_video_silent = None;
                        }
                        ws.confirm_delete_message = None;
                        ws.confirm_unencrypted_dm = None;
                        if let Some(ref next_ch) = ws.snapshot.active_channel_id
                            && ws
                                .editing_message
                                .as_ref()
                                .is_some_and(|e| &e.channel_id != next_ch)
                        {
                            let ed = ws.editing_message.take().unwrap();
                            ws.composer.set_text(ed.saved_draft_before_edit);
                        }
                    }
                    if let Some(ref active_ch) = ws.snapshot.active_channel_id {
                        let active_canon = canonicalize_channel_id(active_ch);
                        if dm_e2ee_peer_key_status(&ws.snapshot, &active_canon).is_encrypted() {
                            ws.confirmed_unencrypted_dm_channels.remove(&active_canon);
                            if ws
                                .confirm_unencrypted_dm
                                .as_ref()
                                .is_some_and(|req| req.channel_id == active_canon)
                            {
                                ws.confirm_unencrypted_dm = None;
                            }
                        }
                    }
                    if let Some(ref ed) = ws.editing_message {
                        let still_exists = ws
                            .snapshot
                            .messages_by_channel
                            .get(&ed.channel_id)
                            .is_some_and(|list| list.iter().any(|m| m.id == ed.message_id));
                        if !still_exists {
                            let ed = ws.editing_message.take().unwrap();
                            ws.composer.set_text(ed.saved_draft_before_edit);
                        }
                    }
                    if let Some(ref del) = ws.confirm_delete_message {
                        let still_exists = ws
                            .snapshot
                            .messages_by_channel
                            .get(&del.channel_id)
                            .is_some_and(|list| list.iter().any(|m| m.id == del.message_id));
                        if !still_exists {
                            ws.confirm_delete_message = None;
                        }
                    }
                    let now_ms = unix_now_ms();
                    let now_rt_connected = ws.snapshot.realtime_connected;
                    ws.last_realtime_connected_ms = next_realtime_connected_anchor(
                        prev_rt_connected,
                        now_rt_connected,
                        ws.last_realtime_connected_ms,
                        now_ms,
                    );
                    if now_rt_connected && !ws.snapshot.realtime_transport.trim().is_empty() {
                        ws.last_realtime_transport = ws.snapshot.realtime_transport.clone();
                    }
                    if prev_rt_connected && !now_rt_connected {
                        ws.realtime_grace_timer_gen = ws.realtime_grace_timer_gen.wrapping_add(1);
                        grace_timer_to_schedule = Some(ws.realtime_grace_timer_gen);
                    } else if !prev_rt_connected && now_rt_connected {
                        ws.realtime_grace_timer_gen = ws.realtime_grace_timer_gen.wrapping_add(1);
                    }
                    if ws.voice_ui.preview_mode.is_none() {
                        let ringing_key = ws
                            .snapshot
                            .incoming_call
                            .as_ref()
                            .map(|b| format!("in:{}:{}", b.channel_id, b.call_id))
                            .or_else(|| {
                                ws.snapshot
                                    .outgoing_call
                                    .as_ref()
                                    .map(|b| format!("out:{}:{}", b.channel_id, b.call_id))
                            });
                        if ringing_key != ws.voice_ui.ringing_call_key {
                            if ringing_key.is_some() {
                                ws.voice_ui.ringing_started_at = Some(Instant::now());
                                ws.voice_ui.call_card_minimized = false;
                                start_call_timer = true;
                            } else {
                                ws.voice_ui.ringing_started_at = None;
                                ws.voice_ui.call_card_minimized = false;
                            }
                            ws.voice_ui.ringing_call_key = ringing_key;
                        }
                    }
                    let total_unread: u32 = ws.snapshot.unread_counts.values().sum();
                    let cur_for_banner = ws.snapshot.current_user.clone();
                    self.platform.set_tray_unread_count(total_unread);
                    self.schedule_image_previews(cx);
                    self.schedule_avatar_loads(cx);
                    if let Some(ref cur) = cur_for_banner {
                        self.schedule_user_banner_load(cur, cx);
                    }
                }
                if start_call_timer {
                    self.ensure_call_timer_loop(cx);
                }
                if let Some(grace_gen) = grace_timer_to_schedule {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(
                                REALTIME_RECONNECT_GRACE_MS as u64 + 150,
                            ))
                            .await;
                        let _ = this.update(cx, |view, cx| {
                            if let AppScreen::Workspace(ref ws) = view.screen
                                && ws.realtime_grace_timer_gen == grace_gen
                                && !ws.snapshot.realtime_connected
                            {
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            DesktopCoreEvent::SessionRevoked(reason) => {
                self.finish_forced_logout(reason, false, cx);
            }
            DesktopCoreEvent::AccountDeleted(reason) => {
                self.finish_forced_logout(reason, true, cx);
            }
            DesktopCoreEvent::AttachmentPicked(maybe_res) => match maybe_res {
                Some(Ok(file)) => {
                    let attached_msg = format!(
                        "Прикреплён файл: {} ({})",
                        file.file_name,
                        format_bytes(file.bytes.len() as u64)
                    );
                    if let AppScreen::Workspace(ref mut ws) = self.screen {
                        ws.pending_attachment = Some(file);
                        ws.pending_view_once = false;
                    }
                    self.set_status_banner_with_level(attached_msg, ToastLevel::Success, cx);
                }
                Some(Err(err)) => {
                    self.set_status_banner_with_level(err, ToastLevel::Error, cx);
                }
                None => {}
            },
            DesktopCoreEvent::AttachmentUploadFinished(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.uploading_attachment = false;
                    ws.media_notes.voice_sending = false;
                    ws.media_notes.video_note_sending = false;
                }
                match res {
                    Ok(()) => {
                        self.set_status_banner_with_level(
                            "Вложение загружено через anti-TSPU чанки и отправлено",
                            ToastLevel::Success,
                            cx,
                        );
                    }
                    Err(err) => {
                        self.set_status_banner_with_level(
                            format!("Ошибка отправки файла: {err}"),
                            ToastLevel::Error,
                            cx,
                        );
                    }
                }
            }
            DesktopCoreEvent::ImagePreviewReady { cache_key, image } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.images_loading.remove(&cache_key);
                    ws.images_failed.remove(&cache_key);
                    ws.trim_chat_image_cache(MAX_CHAT_MEDIA_RENDER_IMAGES.saturating_sub(1), cx);
                    ws.image_lru.retain(|k| k != &cache_key);
                    ws.image_lru.push_back(cache_key.clone());
                    if let Some(prev) = ws.image_cache.insert(cache_key, image) {
                        cx.drop_image(prev, None);
                    }
                }
            }
            DesktopCoreEvent::ImagePreviewFailed { cache_key, error } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.images_loading.remove(&cache_key);
                    if ws.images_failed.len() >= 200 {
                        ws.images_failed.clear();
                    }
                    ws.images_failed.insert(cache_key, error);
                }
            }
            DesktopCoreEvent::AvatarImageReady { url, image } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.avatars_loading.remove(&url);
                    ws.avatars_failed.remove(&url);
                    while ws.avatar_cache.len() >= 80 {
                        if let Some(oldest_url) = ws.avatar_lru.pop_front() {
                            if let Some(evicted) = ws.avatar_cache.remove(&oldest_url) {
                                evicted.remove_asset(cx);
                            }
                        } else {
                            break;
                        }
                    }
                    ws.avatar_lru.retain(|k| k != &url);
                    ws.avatar_lru.push_back(url.clone());
                    if let Some(prev) = ws.avatar_cache.insert(url, image) {
                        prev.remove_asset(cx);
                    }
                }
            }
            DesktopCoreEvent::AvatarImageFailed { url } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.avatars_loading.remove(&url);
                    if ws.avatars_failed.len() >= 300 {
                        ws.avatars_failed.clear();
                    }
                    ws.avatars_failed.insert(url);
                }
            }
            DesktopCoreEvent::AttachmentDownloadFinished(res) => match res {
                Ok(saved_path) => {
                    self.set_status_banner_with_level(
                        format!("Сохранено: {saved_path}"),
                        ToastLevel::Success,
                        cx,
                    );
                }
                Err(err) => {
                    self.set_status_banner_with_level(
                        format!("Ошибка скачивания: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::VoiceStateChanged(state) => {
                let mut voice_notice: Option<(String, ToastLevel)> = None;
                let mut start_timer = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if !should_apply_voice_state_event(
                        &ws.voice_ui.connection,
                        ws.voice_ui.last_room_id.as_deref(),
                        &state,
                    ) {
                        tracing::debug!(
                            incoming = ?state,
                            current = ?ws.voice_ui.connection,
                            expected_room = ?ws.voice_ui.last_room_id,
                            "Ignoring stale voice connection state transition"
                        );
                        return;
                    }
                    voice_notice = voice_state_transition_toast(&ws.voice_ui.connection, &state);
                    match &state {
                        VoiceConnectionState::Connected { .. } => {
                            if ws.voice_ui.connected_at.is_none() {
                                ws.voice_ui.connected_at = Some(Instant::now());
                            }
                            ws.voice_ui.ringing_started_at = None;
                            ws.voice_ui.ringing_call_key = None;
                            ws.voice_ui.outgoing_call_in_flight = false;
                            ws.voice_ui.call_card_minimized = false;
                            start_timer = true;
                        }
                        VoiceConnectionState::Reconnecting { .. } => {
                            start_timer = true;
                        }
                        VoiceConnectionState::Failed(_) => {
                            ws.voice_ui.connected_at = None;
                            ws.voice_ui.ptt_active = false;
                        }
                        VoiceConnectionState::Disconnected => {
                            ws.voice_ui.clear_all_video_frames(cx);
                            ws.voice_ui.last_room_id = None;
                            ws.voice_ui.last_enable_camera = false;
                            ws.voice_ui.participants.clear();
                            ws.voice_ui.local_speaking = false;
                            ws.voice_ui.ping_ms = 0;
                            ws.voice_ui.ptt_active = false;
                            ws.voice_ui.outgoing_call_in_flight = false;
                            ws.voice_ui.show_voice_stage = false;
                            ws.voice_ui.show_audio_picker = false;
                            ws.voice_ui.show_screen_picker = false;
                            ws.voice_ui.mic_unavailable_reason = None;
                            ws.voice_ui.connected_at = None;
                            ws.voice_ui.capture_sources.clear();
                            if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                                let _ = stop_tx.send(());
                            }
                        }
                        VoiceConnectionState::Connecting { .. } => {
                            ws.voice_ui.mic_unavailable_reason = None;
                            ws.voice_ui.connected_at = None;
                        }
                    }
                    ws.voice_ui.connection = state;
                }
                if start_timer {
                    self.ensure_call_timer_loop(cx);
                }
                if let Some((msg, lvl)) = voice_notice {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::VoiceUnexpectedlyDisconnected { room_id, reason } => {
                struct UnexpectedVoiceCleanup {
                    engine: AstraSessionEngine,
                    dm_peer: Option<String>,
                    my_seq: u64,
                    op_seq: Arc<AtomicU64>,
                    op_lock: Arc<tokio::sync::Mutex<()>>,
                }
                let mut cleanup_target: Option<UnexpectedVoiceCleanup> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if ws.voice_ui.active_or_failed_room_id() != Some(room_id.as_str()) {
                        return;
                    }
                    let my_seq = ws.voice_op_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let op_seq = ws.voice_op_seq.clone();
                    let op_lock = ws.voice_op_lock.clone();
                    let _ = ws.pending_voice_cleanup.lock().take();
                    if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                        let _ = stop_tx.send(());
                    }
                    ws.engine.clear_active_voice_channel();
                    ws.snapshot = ws.engine.snapshot_state();
                    let dm_peer = if room_id.starts_with("dm:") {
                        ws.snapshot.dm_peer_id_for_channel(&room_id)
                    } else {
                        None
                    };
                    ws.voice_ui.clear_all_video_frames(cx);
                    ws.voice_ui.connection = VoiceConnectionState::Disconnected;
                    ws.voice_ui.last_room_id = None;
                    ws.voice_ui.last_enable_camera = false;
                    ws.voice_ui.participants.clear();
                    ws.voice_ui.local_speaking = false;
                    ws.voice_ui.ping_ms = 0;
                    ws.voice_ui.ptt_active = false;
                    ws.voice_ui.outgoing_call_in_flight = false;
                    ws.voice_ui.show_voice_stage = false;
                    ws.voice_ui.show_audio_picker = false;
                    ws.voice_ui.show_screen_picker = false;
                    ws.voice_ui.mic_unavailable_reason = None;
                    ws.voice_ui.connected_at = None;
                    ws.voice_ui.capture_sources.clear();
                    cleanup_target = Some(UnexpectedVoiceCleanup {
                        engine: ws.engine.clone(),
                        dm_peer,
                        my_seq,
                        op_seq,
                        op_lock,
                    });
                }
                if let Some(cleanup) = cleanup_target {
                    cx.global::<TokioBridge>().spawn(async move {
                        if cleanup.op_seq.load(Ordering::Acquire) != cleanup.my_seq {
                            return;
                        }
                        let _op_guard = cleanup.op_lock.lock().await;
                        if cleanup.op_seq.load(Ordering::Acquire) != cleanup.my_seq {
                            return;
                        }
                        cleanup.engine.leave_voice_signaling().await;
                        if room_id.starts_with("dm:")
                            && let Some(peer) = cleanup.dm_peer
                        {
                            cleanup
                                .engine
                                .cancel_or_end_dm_call(&room_id, &peer, false)
                                .await;
                        }
                    });
                }
                self.set_status_banner_with_level(
                    format!("Отключено от голоса: {reason}"),
                    ToastLevel::Warning,
                    cx,
                );
            }
            DesktopCoreEvent::DmCallStartFinished(res) => {
                let mut start_timer = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.outgoing_call_in_flight = false;
                    ws.snapshot = ws.engine.snapshot_state();
                    if let Some(ref out) = ws.snapshot.outgoing_call {
                        let key = format!("out:{}:{}", out.channel_id, out.call_id);
                        if ws.voice_ui.ringing_call_key.as_deref() != Some(key.as_str()) {
                            ws.voice_ui.ringing_started_at = Some(Instant::now());
                            ws.voice_ui.ringing_call_key = Some(key);
                            ws.voice_ui.call_card_minimized = false;
                        }
                        start_timer = true;
                    }
                }
                if start_timer {
                    self.ensure_call_timer_loop(cx);
                }
                if let Err(err) = res {
                    self.set_status_banner_with_level(
                        format!("Не удалось начать звонок: {err}"),
                        ToastLevel::Warning,
                        cx,
                    );
                }
            }
            DesktopCoreEvent::VoiceParticipantsChanged(participants) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.participants = participants;
                }
            }
            DesktopCoreEvent::VoiceLocalSpeakingChanged(speaking) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.local_speaking = speaking;
                    let eng = ws.engine.clone();
                    cx.global::<TokioBridge>().spawn(async move {
                        eng.emit_voice_speaking(speaking).await;
                    });
                }
            }
            DesktopCoreEvent::VoicePingUpdated(ping_ms) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.ping_ms = ping_ms;
                }
            }
            DesktopCoreEvent::VoiceVideoFramesPending => {
                let pending = cx.global::<TokioBridge>().take_pending_video_frames();
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    for (identity, kind, frame) in pending {
                        ws.voice_ui.push_video_frame(identity, kind, frame, cx);
                    }
                } else {
                    for (_, _, frame) in pending {
                        cx.drop_image(frame, None);
                    }
                }
            }
            DesktopCoreEvent::VoiceVideoTrackClosed { identity, kind } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.remove_video_frame(&identity, kind, cx);
                }
            }
            DesktopCoreEvent::VoiceScreenShareEnded(reason) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    let camera_on = matches!(
                        ws.voice_ui.connection,
                        VoiceConnectionState::Connected {
                            camera_on: true,
                            ..
                        } | VoiceConnectionState::Reconnecting {
                            camera_on: true,
                            ..
                        }
                    );
                    let engine = ws.engine.clone();
                    cx.global::<TokioBridge>().spawn(async move {
                        engine
                            .emit_voice_video_state("screen", camera_on, false)
                            .await;
                    });
                }
                self.set_status_banner_with_level(reason, ToastLevel::Warning, cx);
            }
            DesktopCoreEvent::VoiceAudioDevicesLoaded(snap) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.audio_devices = snap;
                }
            }
            DesktopCoreEvent::VoiceInputApplied { device_id, snap } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.audio_devices = snap;
                    ws.voice_dsp.selected_input_id = device_id;
                    let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
                }
            }
            DesktopCoreEvent::VoiceOutputApplied { device_id, snap } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.audio_devices = snap;
                    ws.voice_dsp.selected_output_id = device_id;
                    let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
                }
            }
            DesktopCoreEvent::VoiceCameraApplied { device_id } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_dsp.selected_camera_id = device_id;
                    let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
                }
            }
            DesktopCoreEvent::VoiceCameraNotice { message, is_error } => {
                self.set_status_banner_with_level(
                    message,
                    if is_error {
                        ToastLevel::Warning
                    } else {
                        ToastLevel::Success
                    },
                    cx,
                );
            }
            DesktopCoreEvent::VoiceMicrophoneStatusChanged(reason) => {
                let toast_reason = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.mic_unavailable_reason = reason.clone();
                    reason
                } else {
                    None
                };
                if let Some(err) = toast_reason {
                    self.set_status_banner_with_level(
                        format!("Микрофон не подключён: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            }
            DesktopCoreEvent::VoiceAudioDeviceFallback {
                direction,
                previous_device: _,
                new_device,
                reason,
                snap,
            } => {
                tracing::warn!(
                    ?direction,
                    ?new_device,
                    %reason,
                    "cpal stream disconnected — fallback applied"
                );
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.audio_devices = snap;
                    match direction {
                        AudioDeviceDirection::Input => ws.voice_dsp.selected_input_id = None,
                        AudioDeviceDirection::Output => ws.voice_dsp.selected_output_id = None,
                    }
                    let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
                }
                let (msg, lvl) =
                    format_audio_device_fallback_toast(direction, new_device.as_deref());
                self.set_status_banner_with_level(msg, lvl, cx);
            }
            DesktopCoreEvent::IncomingCallReceived(banner) => {
                let kind_label = if banner.with_video {
                    "Входящий видеозвонок"
                } else {
                    "Входящий аудиозвонок"
                };
                self.incoming_call_toast_active
                    .store(true, Ordering::Release);
                self.platform
                    .show_incoming_call_notification(&banner.caller_name, banner.with_video);
                self.set_status_banner_with_level(
                    format!("📞 {kind_label} от {}", banner.caller_name),
                    ToastLevel::Info,
                    cx,
                );
                let mut start_timer = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                    if let Some(ref inc) = ws.snapshot.incoming_call {
                        let key = format!("in:{}:{}", inc.channel_id, inc.call_id);
                        if ws.voice_ui.ringing_call_key.as_deref() != Some(key.as_str()) {
                            ws.voice_ui.ringing_started_at = Some(Instant::now());
                            ws.voice_ui.ringing_call_key = Some(key);
                            ws.voice_ui.call_card_minimized = false;
                        }
                        start_timer = true;
                    }
                }
                if start_timer {
                    self.ensure_call_timer_loop(cx);
                }
            }
            DesktopCoreEvent::CallAccepted {
                channel_id,
                with_video,
            } => {
                self.dismiss_incoming_call_toast();
                let outgoing_wanted_video = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    let wanted = ws
                        .snapshot
                        .outgoing_call
                        .as_ref()
                        .is_some_and(|c| c.with_video);
                    ws.snapshot = ws.engine.snapshot_state();
                    ws.voice_ui.outgoing_call_in_flight = false;
                    ws.voice_ui.ringing_started_at = None;
                    ws.voice_ui.ringing_call_key = None;
                    wanted
                } else {
                    false
                };
                self.join_voice_channel(channel_id, with_video || outgoing_wanted_video, cx);
                return;
            }
            DesktopCoreEvent::CallEnded { channel_id, reason } => {
                let mut clear_incoming_toast = true;
                let should_leave = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                    ws.voice_ui.outgoing_call_in_flight = false;
                    clear_incoming_toast = ws.snapshot.incoming_call.is_none();
                    if ws.snapshot.incoming_call.is_none() && ws.snapshot.outgoing_call.is_none() {
                        ws.voice_ui.ringing_started_at = None;
                        ws.voice_ui.ringing_call_key = None;
                    }
                    ws.voice_ui.connected_room_id() == Some(channel_id.as_str())
                } else {
                    false
                };
                if clear_incoming_toast {
                    self.dismiss_incoming_call_toast();
                }
                self.set_status_banner_with_level(
                    format!("📞 Звонок завершён: {reason}"),
                    ToastLevel::Info,
                    cx,
                );
                if should_leave {
                    self.leave_voice_channel(cx);
                    return;
                }
            }
            DesktopCoreEvent::VoiceKicked(channel_id) => {
                self.set_status_banner_with_level(
                    format!("Вы были отключены от голосового канала {channel_id}"),
                    ToastLevel::Warning,
                    cx,
                );
                self.leave_voice_channel(cx);
                return;
            }
            DesktopCoreEvent::PlatformAction(act) => match act {
                PlatformEvent::TrayShowWindow => {
                    cx.activate(true);
                }
                PlatformEvent::TrayToggleMute | PlatformEvent::HotkeyToggleMute => {
                    self.toggle_voice_mute(cx);
                }
                PlatformEvent::TrayToggleDeafen | PlatformEvent::HotkeyToggleDeafen => {
                    self.toggle_voice_deafen(cx);
                }
                PlatformEvent::PushToTalkPressed(down) => {
                    self.handle_push_to_talk(down, cx);
                }
                PlatformEvent::TrayQuit => {
                    self.call_tone.stop();
                    let _ = self.platform.set_push_to_talk_hotkey(None);
                    self.clear_workspace_gpu_assets(cx);
                    cx.quit();
                }
                PlatformEvent::NetworkChanged => {
                    tracing::info!(
                        "OS network change detected; flushing DNS/sockets and re-probing mirrors"
                    );
                    if let AppScreen::Workspace(ref mut ws) = self.screen {
                        if let Err(err) = ws.engine.on_network_changed(false) {
                            tracing::warn!(%err, "Session engine network-change reset failed");
                        }
                        ws.snapshot = ws.engine.snapshot_state();
                    } else if let Err(err) = self.http.on_network_changed(false) {
                        tracing::warn!(%err, "HTTP client network-change reset failed");
                    }
                    self.trigger_mirror_probe(cx);
                }
            },
            DesktopCoreEvent::LocalSearchCompleted {
                seq,
                query,
                results,
                from_server,
            } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && ws.search_seq == seq
                    && ws.search_query == query
                {
                    if from_server {
                        ws.search_server_loading = false;
                        ws.search_results = merge_search_results(&ws.search_results, &results, 40);
                    } else {
                        ws.search_results = results;
                    }
                    cx.notify();
                }
            }
            DesktopCoreEvent::UpdateCheckFinished(res) => match res {
                Ok(UpdateCheckOutcome::UpToDate { current_version }) => {
                    self.updater_state = UpdaterUiState::UpToDate;
                    self.set_status_banner_with_level(
                        format!("Актуальная версия v{current_version} (обновлений нет)"),
                        ToastLevel::Success,
                        cx,
                    );
                }
                Ok(UpdateCheckOutcome::Available(info)) => {
                    let src_label = update_source_label(info.source);
                    let sig_tag = if info.signature_verified {
                        " + Ed25519"
                    } else {
                        ""
                    };
                    let msg = format!(
                        "⬆️ Доступно обновление v{} ({src_label} • SHA-256{sig_tag})",
                        info.version
                    );
                    self.updater_state = UpdaterUiState::Available(info);
                    self.set_status_banner_with_level(msg, ToastLevel::Success, cx);
                }
                Err(err) => {
                    self.updater_state = UpdaterUiState::Error;
                    self.set_status_banner_with_level(
                        format!("Обновления: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::UpdateDownloadProgress(progress) => {
                if let UpdaterUiState::Downloading { ref info, .. } = self.updater_state {
                    let info_clone = info.clone();
                    let msg = format!("{} ({}%)", progress.stage_label, progress.percent);
                    self.updater_state = UpdaterUiState::Downloading {
                        info: info_clone,
                        progress,
                    };
                    self.set_status_banner_with_level(msg, ToastLevel::Info, cx);
                }
            }
            DesktopCoreEvent::UpdateDownloadFinished(res) => match res {
                Ok(verified) => {
                    let src_label = update_source_label(verified.source);
                    let sig_tag = if verified.signature_verified {
                        " + Ed25519"
                    } else {
                        ""
                    };
                    let msg = format!(
                        "✅ Обновление v{} проверено ({src_label} • SHA-256 OK{sig_tag})",
                        verified.version
                    );
                    self.updater_state = UpdaterUiState::Ready(verified);
                    self.set_status_banner_with_level(msg, ToastLevel::Success, cx);
                }
                Err(err) => {
                    self.updater_state = UpdaterUiState::Error;
                    self.set_status_banner_with_level(
                        format!("Ошибка загрузки обновления: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::UpdateInstallPrepared { version, res } => match res {
                Ok(()) => {
                    tracing::info!(
                        version = %version,
                        "Verified update launched after clean shutdown; quitting Astra Desktop"
                    );
                    cx.quit();
                }
                Err(err) => {
                    self.update_install_in_flight = false;
                    self.shutdown_signaled = false;
                    self.set_status_banner_with_level(
                        format!("Ошибка запуска обновления v{version}: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                    cx.notify();
                }
            },
            DesktopCoreEvent::QrApproveFinished(res) => {
                let mut ok_toast: Option<String> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.qr_approving = false;
                    match res {
                        Ok(msg) => {
                            ws.settings_modal.qr_code_input.clear();
                            ws.settings_modal.qr_notice = Some((true, msg.clone()));
                            ok_toast = Some(msg);
                        }
                        Err(err) => {
                            ws.settings_modal.qr_notice = Some((false, err));
                        }
                    }
                }
                if let Some(msg) = ok_toast {
                    self.set_status_banner_with_level(msg, ToastLevel::Success, cx);
                }
            }
            DesktopCoreEvent::ProfileAvatarPicked(maybe_res) => {
                let mut toast_msg: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.avatar_picking = false;
                }
                match maybe_res {
                    Some(Ok(picked)) => {
                        self.clear_draft_avatar_cache(cx);
                        let key = format!("local-avatar://draft-{}", unix_now_ms());
                        let file_name = picked.upload_file.file_name.clone();
                        let is_animated = picked.is_animated;
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.settings_modal.pending_avatar_file = Some(picked.upload_file);
                            ws.avatar_lru.retain(|k| k != &key);
                            ws.avatar_lru.push_back(key.clone());
                            if let Some(prev) =
                                ws.avatar_cache.insert(key.clone(), picked.preview_image)
                            {
                                prev.remove_asset(cx);
                            }
                            ws.settings_modal.custom_avatar_url = key;
                            let notice = if is_animated {
                                format!(
                                    "Анимированный аватар {file_name} выбран — нажмите «Сохранить» для загрузки"
                                )
                            } else {
                                format!(
                                    "Аватар {file_name} выбран — нажмите «Сохранить» для загрузки"
                                )
                            };
                            ws.settings_modal.avatar_notice = Some((true, notice.clone()));
                            ws.settings_modal.profile_notice = Some((true, notice.clone()));
                            toast_msg = Some((notice, ToastLevel::Info));
                        }
                    }
                    Some(Err(err)) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.settings_modal.pending_avatar_file = None;
                            ws.settings_modal.avatar_notice = Some((false, err.clone()));
                            ws.settings_modal.profile_notice = Some((false, err.clone()));
                        }
                        toast_msg = Some((err, ToastLevel::Error));
                    }
                    None => {}
                }
                if let Some((msg, lvl)) = toast_msg {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::ProfileBannerPicked(maybe_res) => {
                let banners_dir = self.platform.app_data_dir().join("banners");
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.banner_picking = false;
                    match maybe_res {
                        Some(Ok(picked)) => {
                            if let Some(prev_file) =
                                ws.local_banner_files.get(&picked.user_id).cloned()
                                && prev_file != picked.file_name
                            {
                                remove_local_banner_file(&banners_dir, &prev_file);
                            }
                            ws.local_banner_files
                                .insert(picked.user_id.clone(), picked.file_name);
                            let cache_key = format!("local:{}", picked.user_id);
                            ws.banners_loading.remove(&cache_key);
                            ws.banners_failed.remove(&cache_key);
                            let is_animated = picked.image.frame_count() > 1;
                            ws.set_banner_render_image(cache_key, Some(picked.image), cx);
                            match save_local_banner_map(&self.store, &ws.local_banner_files) {
                                Ok(()) => {
                                    ws.settings_modal.banner_notice = Some((
                                        true,
                                        if is_animated {
                                            "Анимированный баннер профиля сохранён локально."
                                                .to_string()
                                        } else {
                                            "Баннер профиля сохранён локально.".to_string()
                                        },
                                    ));
                                }
                                Err(err) => {
                                    ws.settings_modal.banner_notice = Some((
                                        false,
                                        format!("Баннер выбран, но не сохранён в кэш: {err}"),
                                    ));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            ws.settings_modal.banner_notice = Some((false, err));
                        }
                        None => {}
                    }
                }
            }
            DesktopCoreEvent::ProfileBannerLoaded { cache_key, res } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.banners_loading.remove(&cache_key);
                    match res {
                        Ok(img) => {
                            if cache_key
                                .strip_prefix("local:")
                                .is_some_and(|uid| !ws.local_banner_files.contains_key(uid))
                            {
                                // Ignore a stale local load that completed after reset.
                            } else {
                                ws.banners_failed.remove(&cache_key);
                                ws.set_banner_render_image(cache_key, Some(img), cx);
                            }
                        }
                        Err(_) => {
                            if ws.banners_failed.len() >= 120 {
                                ws.banners_failed.clear();
                            }
                            ws.banners_failed.insert(cache_key);
                        }
                    }
                }
            }
            DesktopCoreEvent::UserProfileFetched(res) => {
                let updated = match res {
                    Ok(user) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.snapshot = ws.engine.snapshot_state();
                            if let Some(ref mut pm) = ws.profile_modal
                                && pm.user.id == user.id
                            {
                                pm.user = user.clone();
                                pm.loading = false;
                            }
                        }
                        Some(user)
                    }
                    Err(_) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen
                            && let Some(ref mut pm) = ws.profile_modal
                        {
                            pm.loading = false;
                        }
                        None
                    }
                };
                if let Some(ref u) = updated {
                    self.schedule_avatar_loads(cx);
                    self.schedule_user_banner_load(u, cx);
                }
            }
            DesktopCoreEvent::FriendActionFinished(res) => {
                let toast = match res {
                    Ok(msg) => (msg, ToastLevel::Success),
                    Err(err) => (err, ToastLevel::Error),
                };
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                    if let Some(ref mut pm) = ws.profile_modal {
                        pm.friend_busy = false;
                    }
                }
                self.set_status_banner_with_level(toast.0, toast.1, cx);
            }
            DesktopCoreEvent::ProfileSaved {
                uploaded_avatar,
                res,
            } => {
                let mut toast_msg: Option<(String, ToastLevel)> = None;
                let updated = match res {
                    Ok(user) => {
                        self.clear_draft_avatar_cache(cx);
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.settings_modal.profile_saving = false;
                            ws.settings_modal.pending_avatar_file = None;
                            ws.settings_modal.avatar_notice = None;
                            ws.settings_modal.sync_from_user(&user);
                            ws.profile_overrides = LocalProfileOverrides::default();
                            let _ = DesktopPrefsStore::save_json(
                                &self.store,
                                KEY_PROFILE_DRAFT,
                                &ws.profile_overrides,
                            );
                            ws.snapshot = ws.engine.snapshot_state();
                            if let Some(new_av_url) = resolve_avatar_url(Some(&user), &user.avatar)
                            {
                                ws.avatars_failed.remove(&new_av_url);
                                ws.avatars_loading.remove(&new_av_url);
                            }
                            if let Some(ref mut pm) = ws.profile_modal
                                && pm.user.id == user.id
                            {
                                pm.user = user.clone();
                                pm.loading = false;
                            }
                            let msg = if uploaded_avatar {
                                "Аватар и профиль сохранены на сервере.".to_string()
                            } else {
                                "Профиль обновлён на сервере.".to_string()
                            };
                            ws.settings_modal.profile_notice = Some((true, msg.clone()));
                            toast_msg = Some((msg, ToastLevel::Success));
                        }
                        Some(user)
                    }
                    Err(err) => {
                        let full_err = format!("Ошибка сохранения профиля: {err}");
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.settings_modal.profile_saving = false;
                            ws.settings_modal.profile_notice = Some((false, full_err.clone()));
                            if uploaded_avatar {
                                ws.settings_modal.avatar_notice = Some((false, full_err.clone()));
                            }
                        }
                        toast_msg = Some((full_err, ToastLevel::Error));
                        None
                    }
                };
                if let Some(ref u) = updated {
                    self.schedule_avatar_loads(cx);
                    self.schedule_user_banner_load(u, cx);
                }
                if let Some((msg, lvl)) = toast_msg {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::AdminRefreshFinished(res) => {
                let mut notice: Option<String> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.admin_modal.refreshing = false;
                    match res {
                        Ok(events) => {
                            ws.admin_modal.action_notice = Some((
                                false,
                                format!(
                                    "🔄 Снапшот участников обновлён (delta событий: {events})."
                                ),
                            ));
                            notice = Some(format!("🔄 Админ-обновление: delta событий {events}"));
                        }
                        Err(err) => {
                            ws.admin_modal.action_notice =
                                Some((true, format!("Ошибка обновления: {err}")));
                        }
                    }
                }
                if let Some(msg) = notice {
                    self.set_status_banner_with_level(msg, ToastLevel::Success, cx);
                }
            }
            DesktopCoreEvent::AdminUsersLoaded(res) => {
                let loaded = match res {
                    Ok(users) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.admin_modal.admin_users_loading = false;
                            ws.admin_modal.admin_users_error = None;
                            ws.admin_modal.admin_users = users;
                            ws.snapshot = ws.engine.snapshot_state();
                        }
                        true
                    }
                    Err(err) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.admin_modal.admin_users_loading = false;
                            ws.admin_modal.admin_users_error = Some(err);
                        }
                        false
                    }
                };
                if loaded {
                    self.schedule_avatar_loads(cx);
                }
            }
            DesktopCoreEvent::AdminActionFinished { user_id, res } => {
                let ok_user = match res {
                    Ok((notice, maybe_user)) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.admin_modal.busy_user_id = None;
                            ws.admin_modal.action_notice = Some((false, notice));
                            if let Some(updated) = maybe_user {
                                if let Some(rec) = ws
                                    .admin_modal
                                    .admin_users
                                    .iter_mut()
                                    .find(|r| r.user.id == user_id)
                                {
                                    rec.user = updated.clone();
                                }
                                if let Some(ref cur) = ws.snapshot.current_user
                                    && cur.id == updated.id
                                {
                                    ws.settings_modal.sync_from_user(&updated);
                                }
                            }
                            ws.snapshot = ws.engine.snapshot_state();
                        }
                        true
                    }
                    Err(err) => {
                        if let AppScreen::Workspace(ref mut ws) = self.screen {
                            ws.admin_modal.busy_user_id = None;
                            ws.admin_modal.action_notice = Some((true, err));
                        }
                        false
                    }
                };
                if ok_user {
                    self.schedule_avatar_loads(cx);
                }
            }
            DesktopCoreEvent::AdminUserDeleted { user_id, res } => {
                let maybe_toast = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.admin_modal.busy_user_id = None;
                    ws.admin_modal.confirm_delete_user = None;
                    match res {
                        Ok(notice) => {
                            handle_peer_user_deleted(ws, &user_id);
                            ws.admin_modal.action_notice = Some((false, notice.clone()));
                            Some((notice, ToastLevel::Success))
                        }
                        Err(err) => {
                            ws.admin_modal.action_notice = Some((true, err.clone()));
                            Some((err, ToastLevel::Error))
                        }
                    }
                } else {
                    None
                };
                if let Some((msg, level)) = maybe_toast {
                    self.set_status_banner_with_level(msg, level, cx);
                }
            }
            DesktopCoreEvent::AdminResetCodeCreated {
                user_id,
                display_name,
                username,
                res,
            } => {
                let maybe_toast = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.admin_modal.busy_user_id = None;
                    match res {
                        Ok(resp) => {
                            let target_uid = if resp.user_id.trim().is_empty() {
                                user_id
                            } else {
                                resp.user_id
                            };
                            ws.admin_modal
                                .show_reset_code_modal(AdminResetCodeModalState {
                                    user_id: target_uid,
                                    display_name: display_name.clone(),
                                    username: username.clone(),
                                    reset_code: resp.reset_code,
                                    expires_at: resp.expires_at,
                                    copied: false,
                                });
                            let who = if username.trim().is_empty() {
                                display_name
                            } else {
                                format!("@{}", username.trim())
                            };
                            let msg = format!("Одноразовый код сброса создан для {who}.");
                            ws.admin_modal.action_notice = Some((false, msg.clone()));
                            Some((msg, ToastLevel::Success))
                        }
                        Err(err) => {
                            ws.admin_modal.action_notice = Some((true, err.clone()));
                            Some((err, ToastLevel::Error))
                        }
                    }
                } else {
                    None
                };
                if let Some((msg, level)) = maybe_toast {
                    self.set_status_banner_with_level(msg, level, cx);
                }
            }
            DesktopCoreEvent::AdminUserDeletedRealtime(user_id) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    handle_peer_user_deleted(ws, &user_id);
                }
            }
            DesktopCoreEvent::ServerHealthLoaded(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.server_health_loading = false;
                    match res {
                        Ok(report) => {
                            ws.server_health_error = None;
                            ws.server_health = Some(report);
                        }
                        Err(err) => {
                            ws.server_health_error = Some(err);
                        }
                    }
                }
            }
            DesktopCoreEvent::ServerBackupFinished(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.backup_busy = false;
                    match res {
                        Ok(backups) => {
                            let count = backups.len();
                            if let Some(ref mut report) = ws.server_health {
                                report.backups = backups;
                            }
                            ws.backup_notice =
                                Some((true, format!("Бэкап создан (доступно архивов: {count}).")));
                        }
                        Err(err) => {
                            ws.backup_notice =
                                Some((false, format!("Ошибка создания бэкапа: {err}")));
                        }
                    }
                }
            }
            DesktopCoreEvent::FeedbackListLoaded(res) => {
                let mut should_prefetch_fb = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.feedback.loading = false;
                    match res {
                        Ok(tickets) => {
                            ws.feedback.replace_from_server(tickets);
                            let _ = DesktopPrefsStore::save_json(
                                &self.store,
                                KEY_FEEDBACK_LOCAL,
                                &ws.feedback.tickets,
                            );
                            should_prefetch_fb = true;
                        }
                        Err(err) => {
                            ws.feedback.sync_error = Some(err);
                        }
                    }
                }
                if should_prefetch_fb {
                    self.schedule_feedback_attachment_previews(cx);
                }
            }
            DesktopCoreEvent::FeedbackMutationFinished(res) => {
                let mut should_prefetch_fb = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.feedback.submitting = false;
                    ws.feedback.busy_ticket_id = None;
                    match res {
                        Ok(mut_res) => {
                            ws.feedback.sync_error = None;
                            ws.feedback.error = None;
                            let is_create = mut_res.notice.contains("отправлено")
                                || !mut_res.clear_new_draft_ids.is_empty();
                            if is_create {
                                ws.feedback.new_text.clear();
                                ws.feedback
                                    .remove_submitted_drafts(false, &mut_res.clear_new_draft_ids);
                                ws.feedback.active_input = None;
                            }
                            if mut_res.close_reply_box {
                                ws.feedback.reply_text.clear();
                                ws.feedback
                                    .remove_submitted_drafts(true, &mut_res.clear_reply_draft_ids);
                                ws.feedback.reply_target_id = None;
                                ws.feedback.active_input = None;
                            }
                            if !mut_res.notice.is_empty() {
                                ws.feedback.sync_notice = Some(mut_res.notice.to_string());
                            }
                            ws.feedback.upsert_ticket(mut_res.ticket);
                            let _ = DesktopPrefsStore::save_json(
                                &self.store,
                                KEY_FEEDBACK_LOCAL,
                                &ws.feedback.tickets,
                            );
                            should_prefetch_fb = true;
                        }
                        Err(err) => {
                            ws.feedback.error = Some(err.clone());
                            ws.feedback.sync_error = Some(err);
                        }
                    }
                }
                if should_prefetch_fb {
                    self.schedule_feedback_attachment_previews(cx);
                }
            }
            DesktopCoreEvent::FeedbackDeleteFinished(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.feedback.busy_ticket_id = None;
                    match res {
                        Ok((ticket_id, notice)) => {
                            ws.feedback.sync_error = None;
                            ws.feedback.sync_notice = Some(notice);
                            ws.feedback.remove_ticket(&ticket_id);
                            let _ = DesktopPrefsStore::save_json(
                                &self.store,
                                KEY_FEEDBACK_LOCAL,
                                &ws.feedback.tickets,
                            );
                        }
                        Err(err) => {
                            ws.feedback.sync_error = Some(err);
                        }
                    }
                }
            }
            DesktopCoreEvent::FeedbackRealtimeUpdated(ticket) => {
                let mut applied = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    let me_opt = ws.snapshot.current_user.as_ref();
                    let me_id = ws
                        .snapshot
                        .current_user_id
                        .as_deref()
                        .or_else(|| me_opt.map(|u| u.id.as_str()))
                        .unwrap_or("");
                    let me_is_staff = me_opt.is_some_and(|u| is_staff_role(u.role.as_str()));
                    if should_apply_realtime_feedback_ticket(&ticket, me_id, me_is_staff) {
                        ws.feedback.upsert_ticket(*ticket);
                        let _ = DesktopPrefsStore::save_json(
                            &self.store,
                            KEY_FEEDBACK_LOCAL,
                            &ws.feedback.tickets,
                        );
                        applied = true;
                    }
                }
                if applied {
                    self.schedule_feedback_attachment_previews(cx);
                }
            }
            DesktopCoreEvent::FeedbackRealtimeDeleted(ticket_id) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.feedback.remove_ticket(&ticket_id);
                    let _ = DesktopPrefsStore::save_json(
                        &self.store,
                        KEY_FEEDBACK_LOCAL,
                        &ws.feedback.tickets,
                    );
                }
            }
            DesktopCoreEvent::FeedbackRealtimeRefreshRequested => {
                self.trigger_load_feedback(cx);
                return;
            }
            DesktopCoreEvent::FeedbackAttachmentsPicked { target, res } => {
                let mut err_toast: Option<String> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.feedback.picking_attachment = false;
                    if let Some(outcome) = res {
                        match outcome {
                            Ok(files) => {
                                match ws.feedback.add_draft_attachments(
                                    &target,
                                    files,
                                    unix_now_ms(),
                                ) {
                                    Ok(_) => {
                                        ws.feedback.error = None;
                                        ws.feedback.sync_error = None;
                                    }
                                    Err(err) => {
                                        match target {
                                            FeedbackAttachmentTarget::NewTicket => {
                                                ws.feedback.error = Some(err.clone());
                                            }
                                            FeedbackAttachmentTarget::Reply(_) => {
                                                ws.feedback.sync_error = Some(err.clone());
                                            }
                                        }
                                        err_toast = Some(err);
                                    }
                                }
                            }
                            Err(err) => {
                                match target {
                                    FeedbackAttachmentTarget::NewTicket => {
                                        ws.feedback.error = Some(err.clone());
                                    }
                                    FeedbackAttachmentTarget::Reply(_) => {
                                        ws.feedback.sync_error = Some(err.clone());
                                    }
                                }
                                err_toast = Some(err);
                            }
                        }
                    }
                }
                if let Some(err) = err_toast {
                    self.set_status_banner_with_level(err, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::PasswordChanged(res) => {
                let changed = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.pass_saving = false;
                    match res {
                        Ok(msg) => {
                            ws.settings_modal.cur_pass.clear();
                            ws.settings_modal.new_pass.clear();
                            ws.settings_modal.confirm_pass.clear();
                            ws.settings_modal.pass_notice = Some((true, msg));
                            true
                        }
                        Err(err) => {
                            ws.settings_modal.pass_notice = Some((false, err));
                            false
                        }
                    }
                } else {
                    false
                };
                if changed {
                    self.trigger_load_user_sessions(cx);
                }
            }
            DesktopCoreEvent::UserSessionsLoaded(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.sessions_loading = false;
                    match res {
                        Ok(sessions) => {
                            ws.settings_modal.sessions = sessions;
                        }
                        Err(err) => {
                            ws.settings_modal.sessions_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::UserSessionRevoked(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.revoking_session_id = None;
                    match res {
                        Ok(sessions) => {
                            ws.settings_modal.sessions = sessions;
                            ws.settings_modal.sessions_notice =
                                Some((true, "Список активных сессий обновлён.".into()));
                        }
                        Err(err) => {
                            ws.settings_modal.sessions_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::TwoFaStatusLoaded(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.two_fa_loading = false;
                    match res {
                        Ok(st) => {
                            ws.settings_modal.two_fa_status = Some(st);
                        }
                        Err(err) => {
                            ws.settings_modal.two_fa_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::TwoFaSetupReady(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.two_fa_busy = false;
                    match res {
                        Ok(payload) => {
                            let qr = QrMatrixRender::from_payload(&payload.otpauth_url);
                            ws.settings_modal.two_fa_setup_password.clear();
                            ws.settings_modal.two_fa_enable_code.clear();
                            ws.settings_modal.two_fa_setup = Some(payload);
                            ws.settings_modal.two_fa_qr = qr;
                            ws.settings_modal.two_fa_notice = Some((
                                true,
                                "Отсканируйте QR или скопируйте ключ и введите 6-значный код."
                                    .into(),
                            ));
                        }
                        Err(err) => {
                            ws.settings_modal.two_fa_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::TwoFaEnabled(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.two_fa_busy = false;
                    match res {
                        Ok(st) => {
                            ws.settings_modal.two_fa_setup = None;
                            ws.settings_modal.two_fa_qr = None;
                            ws.settings_modal.two_fa_enable_code.clear();
                            ws.settings_modal.two_fa_status = Some(st);
                            ws.settings_modal.two_fa_notice =
                                Some((true, "2FA успешно включена!".into()));
                        }
                        Err(err) => {
                            ws.settings_modal.two_fa_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::TwoFaDisabled(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.two_fa_busy = false;
                    match res {
                        Ok(msg) => {
                            ws.settings_modal.two_fa_disable_password.clear();
                            ws.settings_modal.two_fa_disable_code.clear();
                            ws.settings_modal.two_fa_status = Some(TwoFactorStatus {
                                ok: true,
                                enabled: false,
                                backup_codes_left: 0,
                            });
                            ws.settings_modal.two_fa_notice = Some((true, msg));
                        }
                        Err(err) => {
                            ws.settings_modal.two_fa_notice = Some((false, err));
                        }
                    }
                }
            }
            DesktopCoreEvent::E2eeBackupExportFinished(maybe_res) => {
                let mut toast: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.e2ee_backup_busy = false;
                    match maybe_res {
                        Some(Ok(path)) => {
                            ws.settings_modal.clear_e2ee_backup_secrets();
                            ws.settings_modal.active_input = None;
                            let msg = format!("Бэкап ключей E2EE сохранён: {path}");
                            ws.settings_modal.e2ee_backup_notice = Some((true, msg.clone()));
                            toast = Some((msg, ToastLevel::Success));
                        }
                        Some(Err(err)) => {
                            ws.settings_modal.e2ee_backup_notice = Some((false, err.clone()));
                            toast = Some((err, ToastLevel::Error));
                        }
                        None => {}
                    }
                }
                if let Some((msg, lvl)) = toast {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::E2eeBackupFilePicked(maybe_res) => {
                let mut toast: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.e2ee_backup_busy = false;
                    match maybe_res {
                        Some(Ok((file_name, bytes))) => {
                            ws.settings_modal.clear_e2ee_backup_secrets();
                            ws.settings_modal.e2ee_backup_mode = E2eeBackupUiMode::ImportForm;
                            ws.settings_modal.e2ee_import_file_name = Some(file_name);
                            ws.settings_modal.e2ee_import_file_bytes = Some(bytes);
                            ws.settings_modal.e2ee_import_confirmed = false;
                            ws.settings_modal.e2ee_backup_notice = None;
                            ws.settings_modal.active_input =
                                Some(SettingsInputField::E2eeImportPass);
                        }
                        Some(Err(err)) => {
                            ws.settings_modal.e2ee_backup_notice = Some((false, err.clone()));
                            toast = Some((err, ToastLevel::Error));
                        }
                        None => {}
                    }
                }
                if let Some((msg, lvl)) = toast {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::E2eeBackupImportFinished(res) => {
                let mut toast: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.settings_modal.e2ee_backup_busy = false;
                    match res {
                        Ok(summary) => {
                            ws.settings_modal.clear_e2ee_backup_secrets();
                            ws.settings_modal.active_input = None;
                            ws.dm_safety_cache.invalidate();
                            ws.snapshot = ws.engine.snapshot_state();
                            let sync_note = if summary.server_synced {
                                "ключ синхронизирован с сервером"
                            } else {
                                "локально (сервер недоступен — синхронизация позже)"
                            };
                            let msg = if summary.redecrypted_messages > 0 {
                                format!(
                                    "Ключи E2EE восстановлены ({sync_note}) • расшифровано сообщений: {}",
                                    summary.redecrypted_messages
                                )
                            } else {
                                format!("Ключи E2EE успешно восстановлены ({sync_note})")
                            };
                            ws.settings_modal.e2ee_backup_notice = Some((true, msg.clone()));
                            toast = Some((msg, ToastLevel::Success));
                        }
                        Err(err) => {
                            ws.settings_modal.e2ee_backup_notice = Some((false, err.clone()));
                            toast = Some((err, ToastLevel::Error));
                        }
                    }
                }
                if let Some((msg, lvl)) = toast {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::VoiceRecordTick => {
                let reached_limit = if let AppScreen::Workspace(ref ws) = self.screen {
                    ws.media_notes
                        .voice_recorder
                        .as_ref()
                        .is_some_and(VoiceNoteRecorder::reached_limit)
                } else {
                    false
                };
                if reached_limit {
                    self.finish_and_send_voice_note(cx);
                    return;
                }
            }
            DesktopCoreEvent::CameraDevicesLoaded(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.camera_devices_loaded = true;
                    ws.voice_ui.camera_devices_refreshing = false;
                    match res {
                        Ok(list) => {
                            ws.voice_ui.camera_devices = list;
                            ws.voice_ui.camera_devices_error = None;
                        }
                        Err(err) => {
                            ws.voice_ui.camera_devices_error = Some(err);
                        }
                    }
                }
            }
            DesktopCoreEvent::VideoNoteCameraReady { generation, res } => {
                let mut cancel_stale = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && ws.media_notes.video_note_modal_open
                    && ws.media_notes.video_note_session_gen == generation
                {
                    ws.media_notes.video_note_initializing = false;
                    match res {
                        Ok(rec) => {
                            cancel_stale = ws.media_notes.video_recorder.replace(rec);
                            ws.media_notes.video_note_error = None;
                            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
                            if let Some(old_tx) =
                                ws.media_notes.video_record_tick_stop.replace(stop_tx)
                            {
                                let _ = old_tx.send(());
                            }
                            let tx = cx.global::<TokioBridge>().sender();
                            cx.global::<TokioBridge>().spawn(async move {
                                let mut ticker = tokio::time::interval(Duration::from_millis(33));
                                loop {
                                    tokio::select! {
                                        _ = &mut stop_rx => break,
                                        _ = ticker.tick() => {
                                            if tx.send(DesktopCoreEvent::VideoNoteRecordTick).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        Err(err) => {
                            ws.media_notes.video_note_error = Some(err.clone());
                            self.set_status_banner_with_level(
                                format!("Камера: {err}"),
                                ToastLevel::Error,
                                cx,
                            );
                        }
                    }
                } else if let Ok(rec) = res {
                    cancel_stale = Some(rec);
                }
                if let Some(stale) = cancel_stale {
                    cx.global::<TokioBridge>().spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || stale.cancel()).await;
                    });
                }
            }
            DesktopCoreEvent::VideoNoteRecordTick => {
                let mut should_auto_stop = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if !ws.media_notes.video_note_modal_open {
                        if let Some(stop_tx) = ws.media_notes.video_record_tick_stop.take() {
                            let _ = stop_tx.send(());
                        }
                        return;
                    }
                    let next_frame = ws
                        .media_notes
                        .video_recorder
                        .as_ref()
                        .and_then(VideoNoteRecorder::take_latest_preview_frame);
                    if let Some(frame) = next_frame
                        && let Some(img) =
                            bgra_to_render_image(frame.width, frame.height, frame.bgra)
                    {
                        ws.media_notes.set_video_note_preview_frame(Some(img), cx);
                    }
                    if let Some(ref rec) = ws.media_notes.video_recorder {
                        should_auto_stop = rec.is_recording()
                            && (rec.reached_limit()
                                || rec.elapsed_secs() >= VIDEO_NOTE_MAX_SECS as f32);
                    }
                }
                if should_auto_stop {
                    self.finish_and_send_video_note(cx);
                    return;
                }
            }
            DesktopCoreEvent::VideoNoteSendFinished(res) => {
                let mut notice: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.video_note_sending = false;
                    match res {
                        Ok(()) => {
                            ws.media_notes.video_note_modal_open = false;
                            ws.media_notes.video_note_error = None;
                            notice = Some(("Видеокружок отправлен".into(), ToastLevel::Success));
                        }
                        Err(err) => {
                            ws.media_notes.video_note_error = Some(err.clone());
                            notice = Some((
                                format!("Ошибка отправки видеокружка: {err}"),
                                ToastLevel::Error,
                            ));
                        }
                    }
                }
                if let Some((msg, lvl)) = notice {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::MediaNotePlaybackTick => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if let Some(ref mut sv) = ws.media_notes.active_video_silent
                        && sv.is_finished()
                    {
                        sv.paused = true;
                        sv.offset_sec = 0.0;
                    }
                    if !ws.media_notes.is_any_playing()
                        && let Some(stop_tx) = ws.media_notes.playback_tick_stop.take()
                    {
                        let _ = stop_tx.send(());
                    }
                }
            }
            DesktopCoreEvent::VoiceNoteLoaded {
                cache_key,
                audio,
                waveform,
            } => {
                let mut should_start_tick = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.insert_voice_audio_with_waveform(
                        cache_key.clone(),
                        audio.clone(),
                        Some(waveform),
                    );
                    if ws.media_notes.pending_autoplay_key.as_deref() == Some(cache_key.as_str()) {
                        ws.media_notes.pending_autoplay_key = None;
                        ws.media_notes.active_video_silent = None;
                        let rate = ws.media_notes.rate_for(&cache_key);
                        let out_id = ws.voice_dsp.selected_output_id.clone();
                        match ws.media_notes.playback.start(
                            cache_key,
                            audio,
                            rate,
                            out_id.as_deref(),
                        ) {
                            Ok(()) => should_start_tick = true,
                            Err(err) => {
                                self.set_status_banner_with_level(
                                    format!("Ошибка воспроизведения ГС: {err}"),
                                    ToastLevel::Error,
                                    cx,
                                );
                            }
                        }
                    }
                }
                if should_start_tick {
                    self.ensure_media_note_playback_tick(cx);
                }
            }
            DesktopCoreEvent::VoiceNoteFailed { cache_key, error } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.voice_loading.remove(&cache_key);
                    if ws.media_notes.pending_autoplay_key.as_deref() == Some(cache_key.as_str()) {
                        ws.media_notes.pending_autoplay_key = None;
                        ws.media_notes.voice_failed.insert(cache_key, error);
                    } else {
                        tracing::debug!(
                            cache_key = %cache_key,
                            error = %error,
                            "voice note waveform background prefetch failed"
                        );
                    }
                }
            }
            DesktopCoreEvent::VideoNoteLoaded {
                cache_key,
                duration_sec,
                frames,
                audio,
                autoplay,
            } => {
                let mut should_start_tick = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.insert_video_note(
                        cache_key.clone(),
                        CachedVideoNote {
                            duration_sec,
                            frames,
                            audio: audio.clone(),
                        },
                        cx,
                    );
                    if autoplay
                        && ws.media_notes.pending_autoplay_key.as_deref()
                            == Some(cache_key.as_str())
                    {
                        ws.media_notes.pending_autoplay_key = None;
                        let rate = ws.media_notes.rate_for(&cache_key);
                        if let Some(pcm) = audio {
                            ws.media_notes.active_video_silent = None;
                            let out_id = ws.voice_dsp.selected_output_id.clone();
                            match ws.media_notes.playback.start(
                                cache_key,
                                pcm,
                                rate,
                                out_id.as_deref(),
                            ) {
                                Ok(()) => should_start_tick = true,
                                Err(err) => {
                                    self.set_status_banner_with_level(
                                        format!("Ошибка звука кружка: {err}"),
                                        ToastLevel::Error,
                                        cx,
                                    );
                                }
                            }
                        } else {
                            ws.media_notes.playback.stop();
                            ws.media_notes.active_video_silent = Some(SilentVideoPlayback {
                                key: cache_key,
                                started_at: Instant::now(),
                                offset_sec: 0.0,
                                duration_sec,
                                rate,
                                paused: false,
                            });
                            should_start_tick = true;
                        }
                    }
                } else {
                    for (_, frame) in frames {
                        cx.drop_image(frame, None);
                    }
                }
                if should_start_tick {
                    self.ensure_media_note_playback_tick(cx);
                }
            }
            DesktopCoreEvent::VideoNoteFailed { cache_key, error } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.video_loading.remove(&cache_key);
                    if ws.media_notes.pending_autoplay_key.as_deref() == Some(cache_key.as_str()) {
                        ws.media_notes.pending_autoplay_key = None;
                    }
                    ws.media_notes.video_failed.insert(cache_key, error);
                }
            }
            DesktopCoreEvent::VideoNoteFilePicked(maybe_picked) => {
                let mut picked_err: Option<String> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_notes.video_note_picking = false;
                    match maybe_picked {
                        Some(Ok((file, dur_opt))) => {
                            if let Some(channel_id) = ws.snapshot.active_channel_id.clone() {
                                ws.media_notes.video_note_session_gen =
                                    ws.media_notes.video_note_session_gen.wrapping_add(1);
                                if let Some(stop_tx) = ws.media_notes.video_record_tick_stop.take()
                                {
                                    let _ = stop_tx.send(());
                                }
                                ws.media_notes.video_note_initializing = false;
                                ws.media_notes.video_note_error = None;
                                ws.media_notes.set_video_note_preview_frame(None, cx);
                                if let Some(rec) = ws.media_notes.video_recorder.take() {
                                    cx.global::<TokioBridge>().spawn(async move {
                                        let _ =
                                            tokio::task::spawn_blocking(move || rec.cancel()).await;
                                    });
                                }
                                let dur = dur_opt.unwrap_or(5).clamp(1, 60);
                                let (file_name, mime_type) = build_picked_video_note_upload_meta(
                                    &file.file_name,
                                    &file.mime_type,
                                    dur,
                                    unix_now_ms(),
                                );
                                ws.media_notes.video_note_sending = true;
                                ws.media_notes.video_note_modal_open = false;
                                ws.stick_to_bottom = true;
                                ws.timeline_scroll.scroll_to_bottom();
                                let video_vo =
                                    std::mem::take(&mut ws.media_notes.video_note_view_once);
                                let reply_to = ws.replying_to.take();
                                let engine = ws.engine.clone();
                                let tx = cx.global::<TokioBridge>().sender();
                                self.set_status_banner_with_level(
                                    format!("Отправка видеокружка {file_name}..."),
                                    ToastLevel::Info,
                                    cx,
                                );
                                cx.global::<TokioBridge>().spawn(async move {
                                    let res = engine
                                        .send_attachment_message_with_options(
                                            &channel_id,
                                            String::new(),
                                            file_name,
                                            mime_type,
                                            file.bytes,
                                            reply_to,
                                            video_vo,
                                        )
                                        .await
                                        .map(|_| ())
                                        .map_err(|e| e.to_string());
                                    let _ = tx
                                        .send(DesktopCoreEvent::AttachmentUploadFinished(res))
                                        .await;
                                });
                            }
                        }
                        Some(Err(err)) => {
                            picked_err = Some(err);
                        }
                        None => {}
                    }
                }
                if let Some(err) = picked_err {
                    self.set_status_banner_with_level(err, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::ViewOnceOpened {
                generation,
                message_id,
                res,
            } => {
                self.handle_view_once_opened_event(generation, message_id, res, cx);
            }
            DesktopCoreEvent::PollCreateFinished(res) => {
                let mut notice: Option<(String, ToastLevel)> = None;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    match res {
                        Ok(()) => {
                            ws.poll_modal = None;
                            ws.stick_to_bottom = true;
                            ws.timeline_scroll.scroll_to_bottom();
                            notice = Some(("Опрос опубликован".into(), ToastLevel::Success));
                        }
                        Err(err) => {
                            if let Some(ref mut modal) = ws.poll_modal {
                                modal.submitting = false;
                                modal.error = Some(err.clone());
                            }
                            notice =
                                Some((format!("Ошибка создания опроса: {err}"), ToastLevel::Error));
                        }
                    }
                }
                if let Some((msg, lvl)) = notice {
                    self.set_status_banner_with_level(msg, lvl, cx);
                }
            }
            DesktopCoreEvent::TicTacToeCreateFinished(res) => match res {
                Ok(()) => {
                    if let AppScreen::Workspace(ref mut ws) = self.screen {
                        ws.stick_to_bottom = true;
                        ws.timeline_scroll.scroll_to_bottom();
                    }
                    self.set_status_banner_with_level(
                        "Игра «Крестики-нолики» создана",
                        ToastLevel::Success,
                        cx,
                    );
                }
                Err(err) => {
                    self.set_status_banner_with_level(
                        format!("Ошибка запуска игры: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::StickersLoaded(res) => {
                let mut err_toast: Option<String> = None;
                let mut schedule = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_picker.stickers_loading = false;
                    match res {
                        Ok(packs) => {
                            ws.media_picker.stickers_loaded_once = true;
                            ws.media_picker.stickers_error = None;
                            let prev_valid = !ws.media_picker.active_pack_id.is_empty()
                                && packs.iter().any(|p| p.id == ws.media_picker.active_pack_id);
                            if !prev_valid {
                                ws.media_picker.active_pack_id = packs
                                    .iter()
                                    .find(|p| p.id == "astra_neon")
                                    .or_else(|| packs.first())
                                    .map(|p| p.id.clone())
                                    .unwrap_or_default();
                            }
                            ws.media_picker.sticker_packs = packs;
                            schedule = ws.media_picker.open
                                && ws.media_picker.tab == MediaPickerTab::Stickers;
                        }
                        Err(err) => {
                            ws.media_picker.stickers_error = Some(err.clone());
                            err_toast = Some(format!("Не удалось загрузить стикеры: {err}"));
                        }
                    }
                }
                if schedule {
                    self.schedule_media_picker_previews(cx);
                }
                if let Some(msg) = err_toast {
                    self.set_status_banner_with_level(msg, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::CustomEmojisLoaded(res) => {
                let mut err_toast: Option<String> = None;
                let mut schedule = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    match res {
                        Ok(list) => {
                            ws.media_picker.custom_emojis = list;
                            schedule = ws.media_picker.open
                                && ws.media_picker.tab == MediaPickerTab::Emoji
                                && ws.media_picker.active_emoji_category == EmojiCategoryId::Server;
                        }
                        Err(err) => {
                            if ws.media_picker.open {
                                err_toast =
                                    Some(format!("Не удалось загрузить серверные эмодзи: {err}"));
                            }
                        }
                    }
                }
                if schedule {
                    self.schedule_media_picker_previews(cx);
                }
                if let Some(msg) = err_toast {
                    self.set_status_banner_with_level(msg, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::GifsLoaded {
                seq,
                is_trending,
                res,
            } => {
                let mut err_toast: Option<String> = None;
                let mut schedule = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if seq != ws.media_picker.gif_search_seq {
                        return;
                    }
                    ws.media_picker.gifs_loading = false;
                    match res {
                        Ok(gifs) => {
                            ws.media_picker.gifs_error = None;
                            if is_trending {
                                ws.media_picker.trending_gifs = gifs;
                            } else {
                                ws.media_picker.gif_results = gifs;
                            }
                            schedule =
                                ws.media_picker.open && ws.media_picker.tab == MediaPickerTab::Gif;
                        }
                        Err(err) => {
                            ws.media_picker.gifs_error = Some(err.clone());
                            err_toast = Some(format!("Ошибка загрузки GIF: {err}"));
                        }
                    }
                }
                if schedule {
                    self.schedule_media_picker_previews(cx);
                }
                if let Some(msg) = err_toast {
                    self.set_status_banner_with_level(msg, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::PickerPreviewReady { cache_key, image } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if ws.media_picker.open {
                        ws.media_picker.insert_preview(cache_key, image, cx);
                    } else {
                        cx.drop_image(image, None);
                    }
                } else {
                    cx.drop_image(image, None);
                }
            }
            DesktopCoreEvent::PickerPreviewFailed { cache_key } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_picker.preview_loading.remove(&cache_key);
                    if ws.media_picker.preview_failed.len() >= 240 {
                        ws.media_picker.preview_failed.clear();
                    }
                    ws.media_picker.preview_failed.insert(cache_key);
                }
            }
            DesktopCoreEvent::PickerMediaSendFinished(res) => {
                let mut err_toast: Option<String> = None;
                let mut should_load_previews = false;
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.media_picker.sending_media = false;
                    match res {
                        Ok(()) => {
                            ws.stick_to_bottom = true;
                            ws.timeline_scroll.scroll_to_bottom();
                            should_load_previews = true;
                        }
                        Err(err) => {
                            err_toast = Some(format!("Не удалось отправить стикер или GIF: {err}"));
                        }
                    }
                }
                if should_load_previews {
                    self.schedule_image_previews(cx);
                }
                if let Some(msg) = err_toast {
                    self.set_status_banner_with_level(msg, ToastLevel::Error, cx);
                }
            }
            DesktopCoreEvent::MessageEditFinished(res) => {
                if let Err(err) = res {
                    self.set_status_banner_with_level(
                        format!("Не удалось изменить сообщение: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            }
            DesktopCoreEvent::MessageDeleteFinished { is_local, res } => match res {
                Ok(()) => {
                    if !is_local {
                        self.set_status_banner_with_level(
                            "Сообщение удалено",
                            ToastLevel::Info,
                            cx,
                        );
                    }
                }
                Err(err) => {
                    self.set_status_banner_with_level(
                        format!("Не удалось удалить сообщение: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::FailedMessageRetryFinished(res) => match res {
                Ok(()) => {
                    self.set_status_banner_with_level(
                        "Повторная отправка сообщения...",
                        ToastLevel::Info,
                        cx,
                    );
                }
                Err(err) => {
                    self.set_status_banner_with_level(
                        format!("Не удалось повторить отправку: {err}"),
                        ToastLevel::Error,
                        cx,
                    );
                }
            },
            DesktopCoreEvent::LoggedOut => {
                self.logout_in_flight = false;
                self.dismiss_incoming_call_toast();
                self.call_tone.stop();
                self.platform.set_tray_unread_count(0);
                let _ = self.platform.set_push_to_talk_hotkey(None);
                self.clear_workspace_gpu_assets(cx);
                self.screen = AppScreen::Login(Box::new(LoginScreenState {
                    info_message: Some("Вы вышли из аккаунта".into()),
                    ..Default::default()
                }));
                self.set_status_banner_with_level("Сессия завершена", ToastLevel::Info, cx);
            }
            DesktopCoreEvent::IncomingMessageToast(notice) => {
                if let AppScreen::Workspace(ref ws) = self.screen {
                    let window_focused = self.is_window_focused_for_notifications(cx);
                    let channel_muted = ws.snapshot.is_channel_muted(&notice.channel_id);
                    if should_show_message_toast(window_focused, channel_muted) {
                        let (title, body) = format_message_toast_content(
                            &notice,
                            ws.appearance.hide_notification_preview,
                        );
                        self.platform.show_desktop_notification(&title, &body);
                    }
                }
            }
            DesktopCoreEvent::MirrorSwitched(res) => {
                self.active_origin = res.origin.clone();
                self.route_16k_capped = res.route_16k_capped;
                let mode = if res.route_16k_capped {
                    "16 KB Anti-TSPU (Slice + Polling)"
                } else {
                    "Direct Alt-TLS"
                };
                self.transport_badge = format!("{mode} • {} ms", res.latency_ms).into();
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                }
                self.set_status_banner_with_level(
                    format!(
                        "Автопереключение на зеркало: {} ({} ms)",
                        res.origin, res.latency_ms
                    ),
                    ToastLevel::Info,
                    cx,
                );
            }
            DesktopCoreEvent::StatusNotice(msg) => {
                self.set_status_banner(msg, cx);
            }
        }
        self.sync_call_tone();
        cx.notify();
    }

    fn is_window_focused_for_notifications(&self, cx: &Context<Self>) -> bool {
        self.platform
            .is_app_window_focused()
            .unwrap_or_else(|| cx.active_window().is_some())
    }

    pub(crate) fn trigger_mirror_probe(&mut self, cx: &mut Context<Self>) {
        if self.probe_in_flight {
            return;
        }
        self.probe_in_flight = true;
        let bridge = cx.global::<TokioBridge>();
        let tx = bridge.sender();
        let http = self.http.clone();
        bridge.spawn(async move {
            let _ = tx.send(DesktopCoreEvent::MirrorProbeStarted).await;
            http.dns_resolver().clear_cache();
            let res = http
                .discover_and_select_mirror(None)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::MirrorProbeFinished(res)).await;
        });
        cx.notify();
    }

    fn submit_password_login(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        if login.submitting {
            return;
        }
        let username = login.username.trim().to_string();
        let password = login.password.clone();
        let requires_2fa = login.requires_2fa;
        let totp = if requires_2fa {
            Some(login.totp_code.trim().to_string())
        } else {
            None
        };
        let temp_token = if requires_2fa {
            login.temp_token.clone()
        } else {
            None
        };
        if username.is_empty() || password.is_empty() {
            login.error_message = Some("Введите логин и пароль".into());
            cx.notify();
            return;
        }
        if requires_2fa && totp.as_deref().is_none_or(str::is_empty) {
            login.error_message = Some("Введите 6-значный код или резервный код 2FA".into());
            login.active_field = LoginField::Totp;
            cx.notify();
            return;
        }
        login.submitting = true;
        login.error_message = None;

        let auth = self.auth.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = auth
                .login_password(
                    &username,
                    &password,
                    totp.as_deref(),
                    None,
                    temp_token.as_deref(),
                )
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::PasswordLoginFinished(res)).await;
        });
        cx.notify();
    }

    fn submit_register_account(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        if login.submitting {
            return;
        }
        let display_name = login.display_name.trim().to_string();
        let username = login.username.trim().to_string();
        let password = login.password.clone();
        let avatar = login.register_avatar.clone();
        if username.is_empty() {
            login.error_message = Some("Введите имя пользователя (логин)".into());
            login.active_field = LoginField::Username;
            cx.notify();
            return;
        }
        if password.chars().count() < 4 {
            login.error_message = Some("Пароль должен содержать минимум 4 символа".into());
            login.active_field = LoginField::Password;
            cx.notify();
            return;
        }
        login.submitting = true;
        login.error_message = None;
        login.info_message = None;

        let auth = self.auth.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = auth
                .register_account(&display_name, &username, &password, &avatar)
                .await
                .map(Box::new)
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::RegisterFinished(res)).await;
        });
        cx.notify();
    }

    fn submit_reset_password(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        if login.submitting {
            return;
        }
        if let Err(err) = astra_core::models::validate_reset_password_inputs(
            &login.username,
            &login.reset_code,
            &login.new_password,
        ) {
            if login.username.trim().is_empty() {
                login.active_field = LoginField::Username;
            } else if login.reset_code.trim().is_empty()
                || err.contains("код")
                || err.contains("Код")
            {
                login.active_field = LoginField::ResetCode;
            } else {
                login.active_field = LoginField::NewPassword;
            }
            login.error_message = Some(err);
            cx.notify();
            return;
        }

        let username = login.username.trim().to_string();
        let reset_code = login.reset_code.clone();
        let new_password = login.new_password.clone();
        login.submitting = true;
        login.error_message = None;
        login.info_message = None;

        let auth = self.auth.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = match auth
                .reset_password_with_code(&username, &reset_code, &new_password)
                .await
            {
                Ok(resp) => {
                    let msg = resp.message.unwrap_or_else(|| {
                        "Пароль успешно изменён. Войдите с новым паролем.".to_string()
                    });
                    Ok(msg)
                }
                Err(err) => Err(astra_core::net::format_reset_endpoint_http_error(
                    &err,
                    "POST /api/auth/reset-password",
                )),
            };
            let _ = tx.send(DesktopCoreEvent::PasswordResetFinished(res)).await;
        });
        cx.notify();
    }

    fn start_qr_login(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        let (session_gen, mut init_cancel_rx) = login.begin_qr_init();

        let auth = self.auth.clone();
        let device_info = format!("Astra Nexus Desktop ({})", self.platform.platform_name());
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let init_res = tokio::select! {
                biased;
                _ = &mut init_cancel_rx => return,
                res = auth.start_qr_login(&device_info) => res,
            };
            if !matches!(
                init_cancel_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ) {
                if let Ok(mut handle) = init_res {
                    handle.cancel_guard.cancel();
                }
                return;
            }
            match init_res {
                Ok(handle) => {
                    let (info, result_rx, cancel_guard) = handle.split();
                    let guard_arc = Arc::new(Mutex::new(Some(cancel_guard)));
                    let _ = tx
                        .send(DesktopCoreEvent::QrSessionStarted {
                            session_gen,
                            res: Ok((info, guard_arc)),
                        })
                        .await;
                    if let Ok(outcome) = result_rx.await {
                        let _ = tx
                            .send(DesktopCoreEvent::QrApprovalUpdate {
                                session_gen,
                                outcome,
                            })
                            .await;
                    }
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::QrSessionStarted {
                            session_gen,
                            res: Err(err.api_error_message()),
                        })
                        .await;
                }
            }
        });
        cx.notify();
    }

    /// Releases all decoded E2EE/attachment `gpui::Image` assets from `App.loading_assets`
    /// and all LiveKit video `RenderImage` GPU textures on logout, revocation, or app quit.
    fn clear_workspace_gpu_assets(&mut self, cx: &mut Context<Self>) {
        let pending = cx.global::<TokioBridge>().take_pending_video_frames();
        for (_, _, frame) in pending {
            cx.drop_image(frame, None);
        }
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            for (_, img) in ws.image_cache.drain() {
                cx.drop_image(img, None);
            }
            ws.image_lru.clear();
            ws.images_loading.clear();
            ws.images_failed.clear();
            for (_, img) in ws.avatar_cache.drain() {
                img.remove_asset(cx);
            }
            ws.avatar_lru.clear();
            ws.avatars_loading.clear();
            ws.avatars_failed.clear();
            ws.clear_all_banner_images(cx);
            ws.local_banner_files.clear();
            ws.dm_safety_cache.invalidate();
            ws.media_picker.drop_all_previews(cx);
            ws.voice_ui.clear_all_video_frames(cx);
            ws.media_notes.clear_gpu_and_streams(cx);
            ws.view_once_viewer_gen = ws.view_once_viewer_gen.wrapping_add(1);
            if let Some(viewer) = ws.view_once_viewer.take() {
                viewer.drop_gpu_images(cx);
            }
        }
    }

    pub(crate) fn trigger_logout(&mut self, cx: &mut Context<Self>) {
        if self.logout_in_flight {
            return;
        }
        self.logout_in_flight = true;
        self.dismiss_incoming_call_toast();
        self.call_tone.stop();
        self.platform.set_tray_unread_count(0);
        let _ = self.platform.set_push_to_talk_hotkey(None);
        let (disk_cache, voice_op_lock) = if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_op_seq.fetch_add(1, Ordering::SeqCst);
            ws.settings_modal.open = false;
            (ws.disk_cache.clone(), Some(ws.voice_op_lock.clone()))
        } else {
            (
                Arc::new(DiskMediaCache::new(
                    self.platform.app_data_dir().join("media_cache"),
                )),
                None,
            )
        };
        let banners_dir = self.platform.app_data_dir().join("banners");
        self.clear_workspace_gpu_assets(cx);
        let cleanup = extract_shutdown_call_state(&mut self.screen);
        let auth = self.auth.clone();
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(1_500), async move {
                let _op_guard = match voice_op_lock {
                    Some(ref lock) => Some(lock.lock().await),
                    None => None,
                };
                let ((), ()) = tokio::join!(
                    async move {
                        let _ = voice.leave_room().await;
                    },
                    async move {
                        if let Some(c) = cleanup {
                            c.engine
                                .shutdown_voice_and_calls(
                                    c.active_room,
                                    c.dm_peer,
                                    c.outgoing,
                                    c.incoming,
                                )
                                .await;
                        }
                    }
                );
            })
            .await;
            let _ = auth.logout().await;
            let _ = tokio::task::spawn_blocking(move || {
                disk_cache.clear_all();
                clear_all_local_banners(&banners_dir);
            })
            .await;
            let _ = tx.send(DesktopCoreEvent::LoggedOut).await;
        });
        cx.notify();
    }

    fn join_voice_channel(
        &mut self,
        channel_id: String,
        enable_camera: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.connected_room_id() == Some(channel_id.as_str()) {
            ws.voice_ui.show_voice_stage = true;
            cx.notify();
            return;
        }
        if let Some(stop_tx) = ws.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        let my_seq = ws.voice_op_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let op_seq = ws.voice_op_seq.clone();
        let op_lock = ws.voice_op_lock.clone();
        let pending_cleanup = ws.pending_voice_cleanup.lock().take();
        let prev_room = ws
            .voice_ui
            .active_or_failed_room_id()
            .map(ToOwned::to_owned)
            .filter(|prev| prev != &channel_id);
        let had_live_voice = ws.voice_ui.is_active();
        let prev_dm_peer = prev_room
            .as_deref()
            .filter(|id| id.starts_with("dm:"))
            .and_then(|id| ws.snapshot.dm_peer_id_for_channel(id));
        let start_muted = ws.voice_ui.ptt_mode;

        ws.engine.clear_active_voice_channel();
        ws.voice_ui.clear_all_video_frames(cx);
        ws.voice_ui.last_room_id = Some(channel_id.clone());
        ws.voice_ui.last_enable_camera = enable_camera;
        ws.voice_ui.participants.clear();
        ws.voice_ui.local_speaking = false;
        ws.voice_ui.ping_ms = 0;
        ws.voice_ui.ptt_active = false;
        ws.voice_ui.outgoing_call_in_flight = false;
        ws.voice_ui.connection = VoiceConnectionState::Connecting {
            room_id: channel_id.clone(),
        };
        ws.voice_ui.mic_unavailable_reason = None;
        ws.voice_ui.connected_at = None;
        ws.voice_ui.call_card_minimized = false;
        ws.voice_ui.show_voice_stage = true;
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        ws.voice_refresh_stop = Some(stop_tx);

        let engine = ws.engine.clone();
        self.sync_call_tone();
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        let ch = channel_id.clone();

        cx.global::<TokioBridge>().spawn(async move {
            {
                let _op_guard = tokio::select! {
                    biased;
                    _ = &mut stop_rx => return,
                    g = op_lock.lock() => g,
                };
                if op_seq.load(Ordering::Acquire) != my_seq {
                    return;
                }
                let need_teardown = had_live_voice
                    || prev_room.is_some()
                    || pending_cleanup.is_some()
                    || !matches!(voice.state(), VoiceConnectionState::Disconnected);
                if need_teardown {
                    let cleanup_room_peer = prev_room
                        .map(|r| (r, prev_dm_peer))
                        .or(pending_cleanup);
                    let prep_fut = async {
                        let _ = voice.prepare_room_switch(&ch).await;
                        engine.leave_voice_signaling().await;
                        if let Some((prev_ch, Some(peer))) = cleanup_room_peer
                            && prev_ch != ch
                        {
                            engine.cancel_or_end_dm_call(&prev_ch, &peer, false).await;
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = &mut stop_rx => return,
                        _ = prep_fut => {}
                    }
                }
                if op_seq.load(Ordering::Acquire) != my_seq
                    || !matches!(
                        stop_rx.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    )
                {
                    return;
                }
            }

            let snap = voice.list_audio_devices();
            let _ = tx
                .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                .await;

            let token_res = tokio::select! {
                biased;
                _ = &mut stop_rx => return,
                res = tokio::time::timeout(
                    Duration::from_secs(12),
                    engine.fetch_livekit_token(&ch),
                ) => res,
            };

            match token_res {
                Ok(Ok(resp)) => {
                    if op_seq.load(Ordering::Acquire) != my_seq
                        || !matches!(
                            stop_rx.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        )
                    {
                        return;
                    }
                    if resp.enabled == Some(false) {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(
                                    "Голосовой сервер отключён на сервере".into(),
                                ),
                            ))
                            .await;
                        return;
                    }
                    let Some(mut cfg) = VoiceJoinConfig::from_token_response(ch.clone(), &resp) else {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(
                                    "Сервер не вернул корректный адрес или токен для голосового канала"
                                        .into(),
                                ),
                            ))
                            .await;
                        return;
                    };
                    cfg.start_muted = start_muted;
                    let mut current_ttl = resp.ttl_seconds;
                    let mut next_sleep_sec =
                        compute_livekit_refresh_delay_secs(current_ttl, false);
                    let initial_force_relay = cfg.force_relay_ice;
                    let initial_opus_bitrate_bps = cfg.opus_bitrate_bps;

                    let join_res = tokio::select! {
                        biased;
                        _ = &mut stop_rx => return,
                        res = tokio::time::timeout(
                            Duration::from_secs(30),
                            voice.join_room(cfg),
                        ) => res,
                    };

                    match join_res {
                        Ok(Ok(())) => {
                            if op_seq.load(Ordering::Acquire) != my_seq
                                || !matches!(
                                    stop_rx.try_recv(),
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                )
                            {
                                return;
                            }
                            let mut camera_started = false;
                            if enable_camera {
                                let cam_res = tokio::select! {
                                    biased;
                                    _ = &mut stop_rx => return,
                                    res = voice.set_camera_enabled(true) => res,
                                };
                                match cam_res {
                                    Ok(()) => {
                                        camera_started = true;
                                    }
                                    Err(err) => {
                                        let _ = tx
                                            .send(DesktopCoreEvent::VoiceCameraNotice {
                                                message: format!(
                                                    "Не удалось включить камеру ({err}). Звонок продолжен в аудиорежиме."
                                                ),
                                                is_error: true,
                                            })
                                            .await;
                                    }
                                }
                            }
                            {
                                let _sig_guard = tokio::select! {
                                    biased;
                                    _ = &mut stop_rx => return,
                                    g = op_lock.lock() => g,
                                };
                                if op_seq.load(Ordering::Acquire) != my_seq
                                    || !matches!(
                                        stop_rx.try_recv(),
                                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                    )
                                {
                                    return;
                                }
                                engine
                                    .join_voice_signaling(
                                        &ch,
                                        start_muted,
                                        true,
                                        camera_started,
                                        false,
                                    )
                                    .await;
                            }

                            // Background 22.5-min LiveKit JWT refresh keep-alive loop
                            loop {
                                tokio::select! {
                                    _ = &mut stop_rx => break,
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(next_sleep_sec)) => {
                                        match engine.refresh_livekit_token(&ch).await {
                                            Ok(refreshed_resp) => {
                                                if refreshed_resp.enabled == Some(false) {
                                                    tracing::warn!("LiveKit JWT refresh returned enabled=false");
                                                    next_sleep_sec =
                                                        compute_livekit_refresh_delay_secs(current_ttl, false);
                                                    continue;
                                                }
                                                if refreshed_resp.ttl_seconds.is_some() {
                                                    current_ttl = refreshed_resp.ttl_seconds;
                                                }
                                                next_sleep_sec =
                                                    compute_livekit_refresh_delay_secs(current_ttl, false);
                                                if let Some(mut next_cfg) =
                                                    VoiceJoinConfig::from_token_response(
                                                        ch.clone(),
                                                        &refreshed_resp,
                                                    )
                                                {
                                                    next_cfg.force_relay_ice = initial_force_relay;
                                                    next_cfg.opus_bitrate_bps = initial_opus_bitrate_bps;
                                                    if let Err(err) =
                                                        voice.update_refresh_config(next_cfg).await
                                                    {
                                                        tracing::warn!(%err, "Failed to apply refreshed LiveKit JWT");
                                                    }
                                                } else {
                                                    tracing::warn!("LiveKit JWT refresh returned invalid token payload");
                                                }
                                            }
                                            Err(err) => {
                                                tracing::warn!(%err, "LiveKit JWT refresh failed");
                                                next_sleep_sec =
                                                    compute_livekit_refresh_delay_secs(current_ttl, true);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(Err(err)) => {
                            if op_seq.load(Ordering::Acquire) == my_seq
                                && matches!(
                                    stop_rx.try_recv(),
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                )
                                && !matches!(voice.state(), VoiceConnectionState::Failed(_))
                            {
                                let _ = tx
                                    .send(DesktopCoreEvent::VoiceStateChanged(
                                        VoiceConnectionState::Failed(err),
                                    ))
                                    .await;
                            }
                        }
                        Err(_elapsed) => {
                            if op_seq.load(Ordering::Acquire) == my_seq
                                && matches!(
                                    stop_rx.try_recv(),
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                )
                            {
                                let _op_guard = op_lock.lock().await;
                                if op_seq.load(Ordering::Acquire) == my_seq {
                                    let _ = voice.leave_room().await;
                                    let _ = tx
                                        .send(DesktopCoreEvent::VoiceStateChanged(
                                            VoiceConnectionState::Failed(
                                                "Превышено время подключения к голосовому серверу (30 с)"
                                                    .into(),
                                            ),
                                        ))
                                        .await;
                                }
                            }
                        }
                    }
                }
                Ok(Err(err)) => {
                    if op_seq.load(Ordering::Acquire) == my_seq
                        && matches!(
                            stop_rx.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        )
                    {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(format!(
                                    "Ошибка получения токена голосового канала: {err}"
                                )),
                            ))
                            .await;
                    }
                }
                Err(_elapsed) => {
                    if op_seq.load(Ordering::Acquire) == my_seq
                        && matches!(
                            stop_rx.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        )
                    {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(
                                    "Таймаут получения токена голосового канала (12 с). Проверьте подключение к серверу."
                                        .into(),
                                ),
                            ))
                            .await;
                    }
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn retry_voice_channel(&mut self, cx: &mut Context<Self>) {
        let (room_id, enable_camera) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            let Some(room_id) = ws
                .voice_ui
                .active_or_failed_room_id()
                .map(ToOwned::to_owned)
            else {
                return;
            };
            ws.voice_ui.connection = VoiceConnectionState::Disconnected;
            (room_id, ws.voice_ui.last_enable_camera)
        };
        self.join_voice_channel(room_id, enable_camera, cx);
    }

    pub(crate) fn clear_call_ui_preview(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_ui.preview_mode = None;
            ws.voice_ui.connected_at = None;
            ws.voice_ui.ringing_started_at = None;
            ws.voice_ui.ringing_call_key = None;
            ws.voice_ui.call_card_minimized = false;
            ws.voice_ui.show_voice_stage = false;
            ws.voice_ui.show_audio_picker = false;
            ws.voice_ui.show_screen_picker = false;
        }
        self.sync_call_tone();
        cx.notify();
    }

    pub(crate) fn leave_voice_channel(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            self.clear_call_ui_preview(cx);
            return;
        }
        if let Some(stop_tx) = ws.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        let my_seq = ws.voice_op_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let op_seq = ws.voice_op_seq.clone();
        let op_lock = ws.voice_op_lock.clone();
        let pending_cleanup = ws.pending_voice_cleanup.clone();
        let active_room = ws
            .voice_ui
            .active_or_failed_room_id()
            .map(ToOwned::to_owned);
        let dm_peer = active_room
            .as_deref()
            .filter(|id| id.starts_with("dm:"))
            .and_then(|id| ws.snapshot.dm_peer_id_for_channel(id));
        if let Some(ref room) = active_room {
            *pending_cleanup.lock() = Some((room.clone(), dm_peer.clone()));
        } else {
            *pending_cleanup.lock() = None;
        }

        ws.engine.clear_active_voice_channel();
        ws.voice_ui.clear_all_video_frames(cx);
        ws.voice_ui.connection = VoiceConnectionState::Disconnected;
        ws.voice_ui.last_room_id = None;
        ws.voice_ui.last_enable_camera = false;
        ws.voice_ui.participants.clear();
        ws.voice_ui.local_speaking = false;
        ws.voice_ui.ping_ms = 0;
        ws.voice_ui.ptt_active = false;
        ws.voice_ui.outgoing_call_in_flight = false;
        ws.voice_ui.show_voice_stage = false;
        ws.voice_ui.show_audio_picker = false;
        ws.voice_ui.show_screen_picker = false;
        ws.voice_ui.mic_unavailable_reason = None;
        ws.voice_ui.connected_at = None;
        ws.voice_ui.capture_sources.clear();

        let engine = ws.engine.clone();
        self.sync_call_tone();
        let voice = self.voice.clone();
        cx.global::<TokioBridge>().spawn(async move {
            if op_seq.load(Ordering::Acquire) != my_seq {
                return;
            }
            let _op_guard = op_lock.lock().await;
            if op_seq.load(Ordering::Acquire) != my_seq {
                return;
            }
            let _ = pending_cleanup.lock().take();
            let _ = voice.leave_room().await;
            engine.leave_voice_signaling().await;
            if let (Some(ch), Some(peer)) = (active_room, dm_peer) {
                engine.cancel_or_end_dm_call(&ch, &peer, false).await;
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_voice_mute(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            return;
        }
        let muted = match ws.voice_ui.connection {
            VoiceConnectionState::Connected { muted, .. }
            | VoiceConnectionState::Reconnecting { muted, .. } => muted,
            _ => return,
        };
        let next = !muted;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_microphone_muted(next).await.is_ok() {
                engine.emit_voice_mute_state(next).await;
            }
        });
    }

    pub(crate) fn toggle_voice_deafen(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            return;
        }
        let deafened = match ws.voice_ui.connection {
            VoiceConnectionState::Connected { deafened, .. }
            | VoiceConnectionState::Reconnecting { deafened, .. } => deafened,
            _ => return,
        };
        let next = !deafened;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_deafened(next).await.is_ok() && next {
                engine.emit_voice_mute_state(true).await;
            }
        });
    }

    pub(crate) fn select_camera_device(
        &mut self,
        device_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.select_camera_device(normalized.clone()).await {
                Ok(()) => {
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceCameraApplied {
                            device_id: normalized.clone(),
                        })
                        .await;
                    let (cam_on_now, screen_on_now) = match voice.state() {
                        VoiceConnectionState::Connected {
                            camera_on,
                            screen_share_on,
                            ..
                        }
                        | VoiceConnectionState::Reconnecting {
                            camera_on,
                            screen_share_on,
                            ..
                        } => (camera_on, screen_share_on),
                        _ => (false, false),
                    };
                    if normalized
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("none"))
                        && !cam_on_now
                    {
                        engine
                            .emit_voice_video_state("camera", false, screen_on_now)
                            .await;
                    }
                    let msg = if normalized
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("none"))
                    {
                        "📹 Веб-камера отключена в настройках".to_string()
                    } else {
                        "📹 Настройка камеры сохранена".to_string()
                    };
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceCameraNotice {
                            message: msg,
                            is_error: false,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceCameraNotice {
                            message: format!("Ошибка переключения камеры: {err}"),
                            is_error: true,
                        })
                        .await;
                }
            }
        });
    }

    pub(crate) fn toggle_voice_camera(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            return;
        }
        let (camera_on, screen_share_on) = match ws.voice_ui.connection {
            VoiceConnectionState::Connected {
                camera_on,
                screen_share_on,
                ..
            }
            | VoiceConnectionState::Reconnecting {
                camera_on,
                screen_share_on,
                ..
            } => (camera_on, screen_share_on),
            _ => {
                self.set_status_banner_with_level(
                    "Подключитесь к голосовому каналу или звонку, чтобы включить камеру",
                    ToastLevel::Info,
                    cx,
                );
                cx.notify();
                return;
            }
        };
        let next = !camera_on;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.set_camera_enabled(next).await {
                Ok(()) => {
                    engine
                        .emit_voice_video_state("camera", next, screen_share_on)
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceCameraNotice {
                            message: if next {
                                "📹 Камера включена".into()
                            } else {
                                "📹 Камера выключена".into()
                            },
                            is_error: false,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceCameraNotice {
                            message: format!("Не удалось переключить камеру: {err}"),
                            is_error: true,
                        })
                        .await;
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_noise_suppression(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.voice.dsp_config();
        let next = !cfg.noise_suppression;
        cfg.noise_suppression = next;
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_dsp.noise_suppression = next;
            cfg = ws.voice_dsp.to_rtc_dsp_config();
            let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
        }
        self.voice.set_dsp_config(cfg);
        if next {
            self.set_status_banner_with_level(
                "✨ Шумоподавление RNNoise включено",
                ToastLevel::Success,
                cx,
            );
        } else {
            self.set_status_banner_with_level(
                "Шумоподавление RNNoise выключено",
                ToastLevel::Info,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn open_peer_volume_context_menu(
        &mut self,
        user_id: String,
        display_name: String,
        handle: String,
        anchor_pos: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let uid = user_id.trim().to_string();
        if uid.is_empty() {
            return;
        }
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.snapshot.current_user_id.as_deref() == Some(uid.as_str()) {
                return;
            }
            let resolved_name = if display_name.trim().is_empty() {
                ws.snapshot
                    .users
                    .get(&uid)
                    .map(|u| u.effective_display_name().to_string())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| uid.clone())
            } else {
                display_name
            };
            let resolved_handle = if handle.trim().is_empty() {
                ws.snapshot
                    .users
                    .get(&uid)
                    .map(|u| u.username.trim())
                    .filter(|u| !u.is_empty())
                    .map(|u| format!("@{u}"))
                    .unwrap_or_default()
            } else {
                handle
            };
            ws.composer_plus_menu_open = false;
            ws.composer_games_submenu_open = false;
            ws.media_picker.open = false;
            ws.voice_ui.peer_volume_menu = Some(PeerVolumeContextMenuState::new(
                uid,
                resolved_name,
                resolved_handle,
                anchor_pos,
            ));
            cx.notify();
        }
    }

    pub(crate) fn set_remote_peer_volume_pct(
        &mut self,
        user_id: &str,
        pct: u8,
        persist: bool,
        cx: &mut Context<Self>,
    ) {
        let uid = user_id.trim();
        if uid.is_empty() {
            return;
        }
        let clamped_pct = pct.min(crate::rtc::audio::MAX_VOLUME_PCT);
        let gain = crate::rtc::audio::volume_pct_to_gain(clamped_pct);
        self.voice.set_participant_volume(uid, gain);
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_dsp.set_peer_volume_pct(uid, clamped_pct);
            for item in &mut ws.voice_ui.participants {
                if item.identity == uid {
                    item.volume = gain;
                }
            }
            if persist {
                let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
            }
            cx.notify();
        }
    }

    pub(crate) fn finish_peer_volume_slider_drag(
        &mut self,
        from_backdrop: bool,
        cx: &mut Context<Self>,
    ) {
        if let AppScreen::Workspace(ref mut ws) = self.screen
            && let Some(ref mut menu) = ws.voice_ui.peer_volume_menu
            && menu.dragging_slider
        {
            menu.dragging_slider = false;
            if from_backdrop {
                menu.suppress_next_backdrop_close = true;
            }
            let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
            cx.notify();
        }
    }

    pub(crate) fn toggle_screen_share(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected {
            camera_on,
            screen_share_on,
            ..
        } = ws.voice_ui.connection
        else {
            return;
        };

        if screen_share_on {
            // Stop active screen share & WASAPI loopback immediately
            ws.voice_ui.show_screen_picker = false;
            let voice = self.voice.clone();
            let engine = ws.engine.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                match voice.set_screen_share_enabled(false, None).await {
                    Ok(()) => {
                        engine
                            .emit_voice_video_state("screen", camera_on, false)
                            .await;
                        let _ = tx
                            .send(DesktopCoreEvent::StatusNotice(
                                "Демонстрация экрана остановлена".into(),
                            ))
                            .await;
                    }
                    Err(err) => {
                        let _ = tx
                            .send(DesktopCoreEvent::StatusNotice(format!(
                                "Ошибка остановки экрана: {err}"
                            )))
                            .await;
                    }
                }
            });
            cx.notify();
            return;
        }

        // Open WGC window/monitor + WASAPI Process Loopback source picker
        ws.voice_ui.show_screen_picker = !ws.voice_ui.show_screen_picker;
        if ws.voice_ui.show_screen_picker {
            ws.voice_ui.show_audio_picker = false;
            let sources = self.platform.list_capture_sources();
            if ws.voice_ui.selected_capture_source_id.is_none()
                && let Some(first) = sources.first()
            {
                ws.voice_ui.selected_capture_source_id = Some(first.id.clone());
            }
            ws.voice_ui.capture_sources = sources;
        }
        cx.notify();
    }

    pub(crate) fn start_selected_screen_share(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected { camera_on, .. } = ws.voice_ui.connection else {
            return;
        };
        let chosen = ws
            .voice_ui
            .selected_capture_source_id
            .as_deref()
            .and_then(|id| ws.voice_ui.capture_sources.iter().find(|s| s.id == id))
            .or_else(|| ws.voice_ui.capture_sources.first())
            .cloned();
        let cap_audio = ws.voice_ui.capture_process_audio;
        ws.voice_ui.show_screen_picker = false;

        let (target, label) = match chosen {
            Some(src) => {
                let with_audio = cap_audio && (src.is_monitor || src.process_id > 0);
                let desc = if with_audio && src.is_monitor {
                    format!("🖥️ Экран: {} + 🔊 системный звук (WASAPI)", src.title)
                } else if with_audio {
                    format!("🖥️ Экран: {} + 🔊 звук процесса (WASAPI)", src.title)
                } else {
                    format!("🖥️ Экран: {}", src.title)
                };
                (
                    Some(ScreenShareTarget {
                        is_monitor: src.is_monitor,
                        handle_raw: src.handle_raw,
                        process_id: src.process_id,
                        capture_process_audio: with_audio,
                    }),
                    desc,
                )
            }
            None => (None, "🖥️ Демонстрация экрана (LiveKit H.264)".to_string()),
        };

        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.set_screen_share_enabled(true, target).await {
                Ok(()) => {
                    engine
                        .emit_voice_video_state("screen", camera_on, true)
                        .await;
                    let _ = tx.send(DesktopCoreEvent::StatusNotice(label)).await;
                }
                Err(err) => {
                    engine
                        .emit_voice_video_state("screen", camera_on, false)
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка демонстрации экрана: {err}"
                        )))
                        .await;
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn apply_ptt_hotkey(&mut self, key_label: String, cx: &mut Context<Self>) {
        let Some(normalized) = normalize_ptt_hotkey_label(&key_label) else {
            if let AppScreen::Workspace(ref mut ws) = self.screen {
                ws.settings_modal.ptt_capture_notice = Some((
                    false,
                    format!("Клавиша «{key_label}» не поддерживается для Push-to-Talk"),
                ));
            }
            self.set_status_banner_with_level(
                format!("Неподдерживаемая клавиша Push-to-Talk: {key_label}"),
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        };

        let mut ptt_mode_active = false;
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_dsp.ptt_hotkey = normalized.clone();
            let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
            ws.settings_modal.capturing_ptt_hotkey = false;
            ws.settings_modal.ptt_capture_initial_capslock = None;
            ws.settings_modal.ptt_capture_notice = Some((
                true,
                format!("Клавиша Push-to-Talk сохранена: {normalized}"),
            ));
            ptt_mode_active = ws.voice_ui.ptt_mode;
        }

        if ptt_mode_active
            && let Err(err) = self.platform.set_push_to_talk_hotkey(Some(&normalized))
        {
            self.set_status_banner_with_level(err, ToastLevel::Error, cx);
            cx.notify();
            return;
        }
        self.set_status_banner_with_level(
            format!("⌨️ Клавиша Push-to-Talk: {normalized}"),
            ToastLevel::Success,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn set_ptt_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.ptt_mode == enabled && ws.voice_dsp.ptt_mode == enabled {
            return;
        }
        let ptt_key = ws.voice_dsp.normalized_ptt_hotkey();
        if let Err(err) = self.platform.set_push_to_talk_hotkey(if enabled {
            Some(ptt_key.as_str())
        } else {
            None
        }) {
            ws.voice_ui.ptt_mode = false;
            ws.voice_ui.ptt_active = false;
            ws.voice_dsp.ptt_mode = false;
            let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
            self.set_status_banner_with_level(err, ToastLevel::Error, cx);
            cx.notify();
            return;
        }
        ws.voice_ui.ptt_mode = enabled;
        ws.voice_ui.ptt_active = false;
        ws.voice_dsp.ptt_mode = enabled;
        let _ = DesktopPrefsStore::save_json(&self.store, KEY_VOICE_DSP, &ws.voice_dsp);
        if enabled {
            let voice = self.voice.clone();
            let engine = ws.engine.clone();
            cx.global::<TokioBridge>().spawn(async move {
                if voice.set_microphone_muted(true).await.is_ok() {
                    engine.emit_voice_mute_state(true).await;
                }
            });
            self.set_status_banner_with_level(
                format!("⌨️ Режим Push-to-Talk включён (удерживайте {ptt_key} поверх игр)"),
                ToastLevel::Success,
                cx,
            );
        } else {
            if ws.voice_ui.is_active() {
                let voice = self.voice.clone();
                let engine = ws.engine.clone();
                cx.global::<TokioBridge>().spawn(async move {
                    if voice.set_microphone_muted(false).await.is_ok() {
                        engine.emit_voice_mute_state(false).await;
                    }
                });
            }
            self.set_status_banner_with_level(
                "🎙️ Режим активации голосом (VAD)",
                ToastLevel::Info,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn toggle_ptt_mode(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let next_enabled = !ws.voice_ui.ptt_mode;
        self.set_ptt_mode(next_enabled, cx);
    }

    fn handle_push_to_talk(&mut self, pressed: bool, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if !ws.voice_ui.ptt_mode || ws.voice_ui.connected_room_id().is_none() {
            return;
        }
        ws.voice_ui.ptt_active = pressed;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let should_mute = !pressed;
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_microphone_muted(should_mute).await.is_ok() {
                engine.emit_voice_mute_state(should_mute).await;
            }
        });
    }

    pub(crate) fn trigger_check_updates(&mut self, cx: &mut Context<Self>) {
        if self.update_install_in_flight
            || matches!(
                self.updater_state,
                UpdaterUiState::Checking | UpdaterUiState::Downloading { .. }
            )
        {
            return;
        }
        let install_mode = self.platform.detect_install_mode();
        tracing::info!(
            ?install_mode,
            "Detected installation mode before update check"
        );
        self.updater_state = UpdaterUiState::Checking;
        self.set_status_banner_with_level(
            "Этап 1/3: Проверка обновлений (GitHub Releases → резервное зеркало)...",
            ToastLevel::Info,
            cx,
        );
        let updater = AntiTspuUpdater::new(self.http.clone(), install_mode.is_portable());
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = updater.check_for_update().await.map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::UpdateCheckFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_download_update(
        &mut self,
        info: UpdateArtifactInfo,
        cx: &mut Context<Self>,
    ) {
        self.updater_state = UpdaterUiState::Downloading {
            info: info.clone(),
            progress: UpdateDownloadProgress {
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: info.expected_size.unwrap_or(0),
                stage_label: "Этап 2/3: Подготовка Anti-TSPU загрузки...".into(),
            },
        };
        let updater = AntiTspuUpdater::new(self.http.clone(), info.is_portable);
        let dest_dir = self.platform.app_data_dir().join("updates");
        let tx = cx.global::<TokioBridge>().sender();
        let tx_prog = tx.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let res = updater
                .download_and_verify(&info, &dest_dir, cfg!(target_os = "windows"), move |p| {
                    let _ = tx_prog.try_send(DesktopCoreEvent::UpdateDownloadProgress(p));
                })
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::UpdateDownloadFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_install_verified_update(
        &mut self,
        verified: VerifiedUpdateFile,
        cx: &mut Context<Self>,
    ) {
        if self.update_install_in_flight {
            return;
        }
        if let Err(err) = self.platform.validate_verified_update(&verified.path) {
            self.set_status_banner_with_level(
                format!("Ошибка запуска обновления: {err}"),
                ToastLevel::Error,
                cx,
            );
            cx.notify();
            return;
        }

        self.update_install_in_flight = true;
        self.shutdown_signaled = true;
        self.call_tone.stop();
        self.platform.set_tray_unread_count(0);
        let _ = self.platform.set_push_to_talk_hotkey(None);
        self.clear_workspace_gpu_assets(cx);
        let cleanup = extract_shutdown_call_state(&mut self.screen);
        let voice = self.voice.clone();
        let store = self.store.clone();
        let platform = Arc::clone(&self.platform);
        let version = verified.version.clone();
        let installer_path = verified.path.clone();

        self.set_status_banner_with_level(
            format!(
                "🚀 Завершение звонков, закрытие базы и запуск обновления v{}...",
                verified.version
            ),
            ToastLevel::Info,
            cx,
        );

        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            shutdown_calls_engine_and_store(voice, cleanup, store, 2_000).await;
            let res = tokio::task::spawn_blocking(move || {
                platform.launch_verified_update(&installer_path)
            })
            .await
            .map_err(|err| format!("Ошибка потока запуска обновления: {err}"))
            .and_then(|inner| inner);
            let _ = tx
                .send(DesktopCoreEvent::UpdateInstallPrepared { version, res })
                .await;
        });
        cx.notify();
    }

    fn capture_pagination_anchor(
        ws: &LiveWorkspaceState,
        channel_id: &str,
        now_ms: i64,
    ) -> Option<PaginationAnchor> {
        let msgs = ws.snapshot.active_messages();
        let first_msg = msgs.first()?;
        let viewport = ws.timeline_scroll.bounds();
        let viewport_top = f32::from(viewport.top());
        let scroll_y = f32::from(ws.timeline_scroll.offset().y);

        for msg in msgs {
            if let Some(&child_ix) = ws.timeline_msg_child_indices.get(&msg.id)
                && let Some(bounds) = ws.timeline_scroll.bounds_for_item(child_ix)
            {
                let vis_bottom = f32::from(bounds.bottom()) + scroll_y - viewport_top;
                if vis_bottom > TIMELINE_HEADER_CLEARANCE_PX * 0.5 {
                    let vis_top = f32::from(bounds.top()) + scroll_y - viewport_top;
                    return Some(PaginationAnchor {
                        channel_id: channel_id.to_string(),
                        anchor_message_id: msg.id.clone(),
                        relative_top_px: vis_top,
                        wait_for_new_head: true,
                        saw_loading: false,
                        created_at_ms: now_ms,
                        prev_head_id: Some(first_msg.id.clone()),
                        prev_msg_count: msgs.len(),
                        stage: 0,
                    });
                }
            }
        }

        Some(PaginationAnchor {
            channel_id: channel_id.to_string(),
            anchor_message_id: first_msg.id.clone(),
            relative_top_px: TIMELINE_HEADER_CLEARANCE_PX + 12.0,
            wait_for_new_head: true,
            saw_loading: false,
            created_at_ms: now_ms,
            prev_head_id: Some(first_msg.id.clone()),
            prev_msg_count: msgs.len(),
            stage: 0,
        })
    }

    fn trigger_load_older_messages(&mut self, channel_id: String, cx: &mut Context<Self>) {
        let now_ms = unix_now_ms();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if channel_id.trim().is_empty()
            || ws.snapshot.loading_older_by_channel.contains(&channel_id)
            || !ws.snapshot.has_more_messages(&channel_id)
            || ws.snapshot.active_messages().is_empty()
        {
            return;
        }
        ws.pagination_anchor = Self::capture_pagination_anchor(ws, &channel_id, now_ms);
        ws.last_scroll_autoload_ms = now_ms;
        ws.autoload_rearm_required = true;
        ws.stick_to_bottom = false;
        let eng = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = eng.load_older_messages(&channel_id).await;
        });
        cx.notify();
    }

    fn jump_to_message(&mut self, channel_id: String, message_id: String, cx: &mut Context<Self>) {
        let target_canon = canonicalize_channel_id(&channel_id);
        let msg_id_trim = message_id.trim().to_string();
        if target_canon.is_empty() || msg_id_trim.is_empty() {
            return;
        }
        let now_ms = unix_now_ms();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };

        ws.voice_ui.show_voice_stage = false;
        ws.stick_to_bottom = false;
        ws.pagination_anchor = None;

        let target_is_dm = target_canon.starts_with("dm:");
        let active_canon = ws
            .snapshot
            .active_channel_id
            .as_deref()
            .map(canonicalize_channel_id)
            .unwrap_or_default();

        if target_canon != active_canon {
            ws.nav_section = if target_is_dm {
                NavSection::DirectMessages
            } else {
                NavSection::Server
            };
            let eng = ws.engine.clone();
            let ch = target_canon.clone();
            cx.global::<TokioBridge>().spawn(async move {
                eng.select_channel(&ch).await;
            });
        } else if matches!(ws.nav_section, NavSection::Suggestions | NavSection::Fixes) {
            ws.nav_section = if target_is_dm {
                NavSection::DirectMessages
            } else {
                NavSection::Server
            };
        }

        let curr_msgs = ws.snapshot.active_messages();
        ws.pending_scroll_target = Some(PendingScrollTarget {
            channel_id: target_canon,
            message_id: msg_id_trim,
            pages_loaded: 0,
            waiting_for_page: false,
            saw_loading: false,
            last_page_req_ms: now_ms,
            prev_head_id: curr_msgs.first().map(|m| m.id.clone()),
            prev_msg_count: curr_msgs.len(),
            stage: 0,
            highlight_on_arrive: true,
        });
        cx.notify();
    }

    fn run_search(&mut self, immediate_server: bool, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let seq = ws.search_seq_atomic.fetch_add(1, Ordering::AcqRel) + 1;
        ws.search_seq = seq;
        let query = ws.search_query.clone();
        if query.trim().is_empty() {
            ws.search_results.clear();
            ws.search_server_loading = false;
            return;
        }
        let scope_ch = if ws.search_all_channels {
            None
        } else {
            ws.snapshot.active_channel_id.clone()
        };
        let is_scoped_e2ee = scope_ch
            .as_deref()
            .is_some_and(|ch| is_channel_e2ee(&ws.snapshot, ch));
        ws.search_server_loading = !is_scoped_e2ee;
        let engine = ws.engine.clone();
        let seq_atomic = ws.search_seq_atomic.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let local_results =
                engine.search_messages_local_with_e2ee(&query, scope_ch.as_deref(), 25);
            let _ = tx
                .send(DesktopCoreEvent::LocalSearchCompleted {
                    seq,
                    query: query.clone(),
                    results: local_results,
                    from_server: false,
                })
                .await;

            if is_scoped_e2ee {
                return;
            }
            if !immediate_server {
                tokio::time::sleep(Duration::from_millis(220)).await;
                if seq_atomic.load(Ordering::Acquire) != seq {
                    return;
                }
            }
            let server_results = engine
                .search_messages_server(&query, scope_ch.as_deref(), 25)
                .await
                .unwrap_or_default();
            if seq_atomic.load(Ordering::Acquire) != seq {
                return;
            }
            let _ = tx
                .send(DesktopCoreEvent::LocalSearchCompleted {
                    seq,
                    query,
                    results: server_results,
                    from_server: true,
                })
                .await;
        });
    }

    fn open_safety_number_modal(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ch_id) = ws.snapshot.active_channel_id.clone() else {
            return;
        };
        ws.dm_safety_cache.invalidate();
        ws.safety_modal = ws.engine.inspect_dm_safety_info(&ch_id);
        cx.notify();
    }

    fn confirm_verify_peer_key(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ch_id) = ws.safety_modal.as_ref().map(|m| m.channel_id.clone()) else {
            return;
        };
        match ws.engine.verify_dm_peer_key(&ch_id) {
            Ok(updated) => {
                let peer_name = updated.peer_display_name.clone();
                ws.dm_safety_cache.invalidate();
                ws.safety_modal = Some(updated);
                self.set_status_banner_with_level(
                    format!("✓ E2EE-ключ {peer_name} подтверждён в локальном хранилище"),
                    ToastLevel::Success,
                    cx,
                );
            }
            Err(err) => {
                self.set_status_banner_with_level(
                    format!("Ошибка верификации ключа: {err}"),
                    ToastLevel::Error,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_audio_picker(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.voice_ui.show_audio_picker = !ws.voice_ui.show_audio_picker;
        if ws.voice_ui.show_audio_picker {
            let voice = self.voice.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let snap = voice.list_audio_devices();
                let _ = tx
                    .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                    .await;
            });
        }
        cx.notify();
    }

    pub(crate) fn select_audio_input(&mut self, device_id: String, cx: &mut Context<Self>) {
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.select_input_device(Some(device_id.clone())).await {
                Ok(()) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceInputApplied {
                            device_id: Some(device_id.clone()),
                            snap,
                        })
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "🎙️ Микрофон: {device_id}"
                        )))
                        .await;
                }
                Err(err) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка выбора микрофона: {err}"
                        )))
                        .await;
                }
            }
        });
    }

    pub(crate) fn select_audio_output(&mut self, device_id: String, cx: &mut Context<Self>) {
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.select_output_device(Some(device_id.clone())).await {
                Ok(()) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceOutputApplied {
                            device_id: Some(device_id.clone()),
                            snap,
                        })
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "🔊 Динамики: {device_id}"
                        )))
                        .await;
                }
                Err(err) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка выбора динамиков: {err}"
                        )))
                        .await;
                }
            }
        });
    }

    pub(crate) fn start_dm_call(
        &mut self,
        channel_id: String,
        peer_id: String,
        with_video: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.outgoing_call_in_flight
            || ws.voice_ui.is_active()
            || ws.snapshot.outgoing_call.is_some()
            || ws.snapshot.incoming_call.is_some()
        {
            self.set_status_banner_with_level(
                "📞 Уже есть активный или входящий звонок",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        if with_video
            && ws
                .voice_dsp
                .selected_camera_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            self.set_status_banner_with_level(
                "📹 Веб-камера отключена в настройках — выберите камеру в Настройках → Голос и видео",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        ws.voice_ui.outgoing_call_in_flight = true;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.set_status_banner_with_level(
            if with_video {
                "📹 Исходящий видеозвонок..."
            } else {
                "📞 Исходящий аудиозвонок..."
            },
            ToastLevel::Info,
            cx,
        );
        cx.global::<TokioBridge>().spawn(async move {
            if with_video {
                let cam_check =
                    tokio::task::spawn_blocking(crate::rtc::voice_notes::list_camera_devices).await;
                match cam_check {
                    Ok(Ok(devs)) if !devs.is_empty() => {}
                    Ok(Ok(_)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::DmCallStartFinished(Err(
                                "Веб-камера не найдена. Подключите камеру и повторите попытку."
                                    .into(),
                            )))
                            .await;
                        return;
                    }
                    Ok(Err(err)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::DmCallStartFinished(Err(err)))
                            .await;
                        return;
                    }
                    Err(err) => {
                        let _ = tx
                            .send(DesktopCoreEvent::DmCallStartFinished(Err(format!(
                                "Ошибка проверки веб-камеры: {err}"
                            ))))
                            .await;
                        return;
                    }
                }
            }
            let res = engine
                .start_dm_call(&channel_id, &peer_id, with_video)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string());
            let _ = tx.send(DesktopCoreEvent::DmCallStartFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn accept_incoming_call(
        &mut self,
        banner: DmCallBanner,
        with_video: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            ws.voice_ui.preview_mode = Some(CallUiPreviewMode::Stage);
            ws.voice_ui.ringing_started_at = None;
            ws.voice_ui.ringing_call_key = None;
            ws.voice_ui.call_card_minimized = false;
            ws.voice_ui.connected_at = Some(Instant::now());
            ws.voice_ui.show_voice_stage = true;
            self.ensure_call_timer_loop(cx);
            cx.notify();
            return;
        }
        if with_video
            && ws
                .voice_dsp
                .selected_camera_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            self.set_status_banner_with_level(
                "📹 Веб-камера отключена в настройках — выберите камеру в Настройках → Голос и видео",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        ws.voice_ui.ringing_started_at = None;
        ws.voice_ui.ringing_call_key = None;
        ws.voice_ui.outgoing_call_in_flight = false;
        let engine = ws.engine.clone();
        let ch = banner.channel_id.clone();
        let caller = banner.caller_id.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = engine.accept_dm_call(&ch, &caller, with_video).await;
        });
        self.dismiss_incoming_call_toast();
        self.join_voice_channel(banner.channel_id, with_video, cx);
    }

    pub(crate) fn decline_incoming_call(&mut self, banner: DmCallBanner, cx: &mut Context<Self>) {
        self.dismiss_incoming_call_toast();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            self.clear_call_ui_preview(cx);
            return;
        }
        ws.snapshot.incoming_call = None;
        ws.voice_ui.ringing_started_at = None;
        ws.voice_ui.ringing_call_key = None;
        ws.voice_ui.outgoing_call_in_flight = false;
        let engine = ws.engine.clone();
        self.sync_call_tone();
        cx.global::<TokioBridge>().spawn(async move {
            engine
                .decline_dm_call(&banner.channel_id, &banner.caller_id)
                .await;
        });
        cx.notify();
    }

    pub(crate) fn cancel_outgoing_call(&mut self, banner: DmCallBanner, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.preview_mode.is_some() && !ws.voice_ui.is_active() {
            self.clear_call_ui_preview(cx);
            return;
        }
        ws.snapshot.outgoing_call = None;
        ws.voice_ui.ringing_started_at = None;
        ws.voice_ui.ringing_call_key = None;
        ws.voice_ui.outgoing_call_in_flight = false;
        let engine = ws.engine.clone();
        self.sync_call_tone();
        cx.global::<TokioBridge>().spawn(async move {
            engine
                .cancel_or_end_dm_call(&banner.channel_id, &banner.target_user_id, true)
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_pick_attachment(&mut self, cx: &mut Context<Self>) {
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Выберите файл или изображение для отправки")
                .pick_file()
                .await;
            let payload = if let Some(handle) = picked {
                let path = handle.path().to_path_buf();
                let fallback_name = handle.file_name();
                let file_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or(fallback_name);
                let res = tokio::task::spawn_blocking(move || {
                    let bytes = read_file_within_limit(&path, MAX_UPLOAD_BYTES, "файл")?;
                    let mime_type = guess_mime_from_filename(&file_name).to_string();
                    Ok(PickedAttachmentFile {
                        file_name,
                        mime_type,
                        bytes,
                    })
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка чтения файла: {e}")));
                Some(res)
            } else {
                None
            };
            let _ = tx.send(DesktopCoreEvent::AttachmentPicked(payload)).await;
        });
    }

    pub(crate) fn clear_draft_avatar_cache(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            let draft_keys: Vec<String> = ws
                .avatar_cache
                .keys()
                .filter(|k| k.starts_with("local-avatar://"))
                .cloned()
                .collect();
            for key in draft_keys {
                ws.avatar_lru.retain(|k| k != &key);
                if let Some(img) = ws.avatar_cache.remove(&key) {
                    img.remove_asset(cx);
                }
            }
        }
    }

    pub(crate) fn trigger_pick_profile_avatar(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.avatar_picking {
            return;
        }
        ws.settings_modal.avatar_picking = true;
        ws.settings_modal.avatar_notice = None;
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let file_handle = rfd::AsyncFileDialog::new()
                .set_title("Выберите аватар (PNG, JPG, WebP, GIF)")
                .add_filter("Изображения", &["png", "jpg", "jpeg", "webp", "gif"])
                .pick_file()
                .await;
            let payload = match file_handle {
                Some(h) => {
                    let path = h.path().to_path_buf();
                    let file_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("avatar.png")
                        .to_string();
                    let prepared = tokio::task::spawn_blocking(move || {
                        let bytes = read_file_within_limit(
                            &path,
                            MAX_PROFILE_AVATAR_BYTES,
                            "файл аватара",
                        )?;
                        prepare_picked_profile_avatar(file_name, bytes)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Ошибка обработки изображения: {e}")));
                    Some(prepared)
                }
                None => None,
            };
            let _ = tx
                .send(DesktopCoreEvent::ProfileAvatarPicked(payload))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_pick_profile_banner(&mut self, cx: &mut Context<Self>) {
        let banners_dir = self.platform.app_data_dir().join("banners");
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.banner_picking {
            return;
        }
        let me_id = ws
            .snapshot
            .current_user
            .as_ref()
            .map(|u| u.id.clone())
            .or_else(|| ws.snapshot.current_user_id.clone())
            .unwrap_or_default();
        if me_id.is_empty() {
            ws.settings_modal.banner_notice =
                Some((false, "Не удалось определить текущий аккаунт.".to_string()));
            cx.notify();
            return;
        }
        ws.settings_modal.banner_picking = true;
        ws.settings_modal.banner_notice = None;
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let file_handle = rfd::AsyncFileDialog::new()
                .set_title("Выберите баннер профиля (PNG, JPG, WebP, GIF)")
                .add_filter(
                    "Изображения и анимации (PNG, JPG, WebP, GIF)",
                    &["png", "jpg", "jpeg", "webp", "gif"],
                )
                .pick_file()
                .await;
            let payload = match file_handle {
                Some(handle) => {
                    let path = handle.path().to_path_buf();
                    let file_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("banner")
                        .to_string();
                    let res = tokio::task::spawn_blocking(move || {
                        let meta = std::fs::metadata(&path)
                            .map_err(|e| format!("Не удалось открыть файл баннера: {e}"))?;
                        if meta.len() == 0 {
                            return Err("Выбранный файл пустой.".to_string());
                        }
                        if meta.len() > MAX_CUSTOM_BANNER_BYTES as u64 {
                            return Err(format!(
                                "Файл слишком большой (максимум 5 МБ). {CUSTOM_BANNER_HINT}."
                            ));
                        }
                        let bytes = std::fs::read(&path)
                            .map_err(|e| format!("Не удалось прочитать файл баннера: {e}"))?;
                        let fmt = validate_custom_banner_bytes(&file_name, &bytes)?;
                        let image = decode_banner_render_image(&bytes, fmt)?;
                        let saved_name = save_local_banner_file(&banners_dir, &me_id, fmt, &bytes)?;
                        Ok(PickedProfileBanner {
                            user_id: me_id,
                            file_name: saved_name,
                            image,
                        })
                    })
                    .await
                    .map_err(|e| format!("Ошибка обработки баннера: {e}"))
                    .and_then(|inner| inner);
                    Some(res)
                }
                None => None,
            };
            let _ = tx
                .send(DesktopCoreEvent::ProfileBannerPicked(payload))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn reset_profile_banner(&mut self, cx: &mut Context<Self>) {
        let banners_dir = self.platform.app_data_dir().join("banners");
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let me_id = ws
            .snapshot
            .current_user
            .as_ref()
            .map(|u| u.id.clone())
            .or_else(|| ws.snapshot.current_user_id.clone())
            .unwrap_or_default();
        if me_id.is_empty() {
            ws.settings_modal.banner_notice =
                Some((false, "Не удалось определить текущий аккаунт.".to_string()));
            cx.notify();
            return;
        }
        if let Some(old_file) = ws.local_banner_files.remove(&me_id) {
            remove_local_banner_file(&banners_dir, &old_file);
        }
        let local_key = format!("local:{me_id}");
        ws.banners_loading.remove(&local_key);
        ws.banners_failed.remove(&local_key);
        ws.set_banner_render_image(local_key, None, cx);
        match save_local_banner_map(&self.store, &ws.local_banner_files) {
            Ok(()) => {
                ws.settings_modal.banner_notice =
                    Some((true, "Баннер сброшен на градиент.".to_string()));
            }
            Err(err) => {
                ws.settings_modal.banner_notice = Some((
                    false,
                    format!("Не удалось сохранить настройки баннера: {err}"),
                ));
            }
        }
        cx.notify();
    }

    pub(crate) fn schedule_user_banner_load(&mut self, user: &NexusUser, cx: &mut Context<Self>) {
        let banners_dir = self.platform.app_data_dir().join("banners");
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let tx = cx.global::<TokioBridge>().sender();

        if let Some(ref raw_url) = user.banner_url
            && let Some(rel_path) = extract_trusted_upload_path(raw_url)
        {
            let cache_key = format!("remote:{rel_path}");
            if !ws.banner_cache.contains_key(&cache_key)
                && !ws.banners_loading.contains(&cache_key)
                && !ws.banners_failed.contains(&cache_key)
            {
                ws.banners_loading.insert(cache_key.clone());
                let http = ws.engine.http().clone();
                let tx_remote = tx.clone();
                cx.global::<TokioBridge>().spawn(async move {
                    let res = match http.download_media(&rel_path, false).await {
                        Ok(dl) => {
                            let bytes = dl.bytes;
                            tokio::task::spawn_blocking(move || {
                                let fmt = validate_custom_banner_bytes(&rel_path, &bytes)?;
                                decode_banner_render_image(&bytes, fmt)
                            })
                            .await
                            .map_err(|e| format!("Ошибка декодирования баннера: {e}"))
                            .and_then(|inner| inner)
                        }
                        Err(err) => Err(err.api_error_message()),
                    };
                    let _ = tx_remote
                        .send(DesktopCoreEvent::ProfileBannerLoaded { cache_key, res })
                        .await;
                });
            }
        }

        if let Some(local_file) = ws.local_banner_files.get(&user.id).cloned() {
            let cache_key = format!("local:{}", user.id);
            if !ws.banner_cache.contains_key(&cache_key)
                && !ws.banners_loading.contains(&cache_key)
                && !ws.banners_failed.contains(&cache_key)
            {
                ws.banners_loading.insert(cache_key.clone());
                cx.global::<TokioBridge>().spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let Some((fmt, bytes)) = load_local_banner_bytes(&banners_dir, &local_file)
                        else {
                            return Err("Локальный файл баннера недоступен.".to_string());
                        };
                        decode_banner_render_image(&bytes, fmt)
                    })
                    .await
                    .map_err(|e| format!("Ошибка чтения локального баннера: {e}"))
                    .and_then(|inner| inner);
                    let _ = tx
                        .send(DesktopCoreEvent::ProfileBannerLoaded { cache_key, res })
                        .await;
                });
            }
        }
    }

    pub(crate) fn open_user_profile(&mut self, user: NexusUser, cx: &mut Context<Self>) {
        let banner_seed = user.clone();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let uid = user.id.clone();
        ws.profile_modal = Some(ProfileModalState {
            loading: true,
            ..ProfileModalState::open(user)
        });
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.schedule_user_banner_load(&banner_seed, cx);
        cx.global::<TokioBridge>().spawn(async move {
            let (res, _) = tokio::join!(engine.fetch_user_info(&uid), engine.refresh_friends());
            let mapped = res.map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::UserProfileFetched(mapped)).await;
        });
        cx.notify();
    }

    fn run_profile_friend_action<F, Fut>(&mut self, cx: &mut Context<Self>, op: F)
    where
        F: FnOnce(AstraSessionEngine) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = astra_core::error::CoreResult<String>> + Send + 'static,
    {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if let Some(ref mut pm) = ws.profile_modal {
            if pm.friend_busy {
                return;
            }
            pm.friend_busy = true;
        }
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = op(engine).await.map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::FriendActionFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_send_friend_request(
        &mut self,
        username_or_id: String,
        cx: &mut Context<Self>,
    ) {
        self.run_profile_friend_action(cx, move |eng| async move {
            eng.send_friend_request(&username_or_id).await
        });
    }

    pub(crate) fn trigger_accept_friend_request(
        &mut self,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        self.run_profile_friend_action(cx, move |eng| async move {
            eng.accept_friend_request(&request_id).await
        });
    }

    pub(crate) fn trigger_decline_friend_request(
        &mut self,
        request_id: String,
        is_cancel: bool,
        cx: &mut Context<Self>,
    ) {
        self.run_profile_friend_action(cx, move |eng| async move {
            let msg = eng.decline_friend_request(&request_id).await?;
            if is_cancel && msg == "Заявка в друзья отклонена" {
                Ok("Запрос в друзья отменён".to_string())
            } else {
                Ok(msg)
            }
        });
    }

    pub(crate) fn trigger_remove_friend(&mut self, friend_id: String, cx: &mut Context<Self>) {
        self.run_profile_friend_action(cx, move |eng| async move {
            eng.remove_friend(&friend_id).await
        });
    }

    pub(crate) fn save_profile_from_settings(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.profile_saving {
            return;
        }
        let Some(cur_user) = ws.snapshot.current_user.as_ref().cloned() else {
            return;
        };
        let st = &mut ws.settings_modal;
        st.profile_saving = true;
        st.profile_notice = None;

        let clean_name = st.display_name.trim().to_string();
        let avatar_emoji = st.avatar_emoji.trim().to_string();
        let custom_avatar_url = st.custom_avatar_url.trim().to_string();
        let banner_preset_id = st.banner_preset_id.trim().to_string();
        let status_emoji = st.status_emoji.trim().to_string();
        let status_text = st.status_text.trim().to_string();
        let custom_title = st.custom_title.trim().to_string();
        let custom_title_color = st.custom_title_color.trim().to_string();
        let hide_role_badge = st.hide_role_badge;
        let pending_file = st.pending_avatar_file.clone();
        let uploaded_avatar = pending_file.is_some();

        let me_id = cur_user.id.clone();
        let me_is_staff = is_staff_role(&cur_user.role);
        let prev_title = cur_user.custom_title.as_deref().unwrap_or("").trim();
        let prev_color = cur_user.custom_title_color.as_deref().unwrap_or("").trim();
        let prev_hide = cur_user.hide_role_badge.unwrap_or(false);
        let title_dirty = me_is_staff
            && (custom_title != prev_title
                || (!custom_title_color.is_empty() && custom_title_color != prev_color)
                || hide_role_badge != prev_hide);

        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res: Result<NexusUser, String> = async {
                let (avatar, custom_av) = if let Some(file) = pending_file {
                    let uploaded = engine
                        .upload_profile_avatar(&file.file_name, &file.mime_type, &file.bytes)
                        .await
                        .map_err(|e| e.api_error_message())?;
                    let url = uploaded.url.trim().to_string();
                    (Some(url.clone()), Some(url))
                } else if custom_avatar_url.starts_with("local-avatar://") {
                    return Err(
                        "Локальный файл аватара не найден — выберите изображение повторно."
                            .to_string(),
                    );
                } else if !custom_avatar_url.is_empty() {
                    (Some(custom_avatar_url.clone()), Some(custom_avatar_url))
                } else {
                    (
                        (!avatar_emoji.is_empty()).then_some(avatar_emoji),
                        Some(String::new()),
                    )
                };

                let req = UpdateProfileRequest {
                    display_name: (!clean_name.is_empty()).then_some(clean_name),
                    avatar,
                    banner_preset_id: (!banner_preset_id.is_empty()).then_some(banner_preset_id),
                    banner_url: None,
                    status_emoji: Some(status_emoji),
                    status_text: Some(status_text),
                    custom_avatar_url: custom_av,
                    hide_role_badge: me_is_staff.then_some(hide_role_badge),
                };

                let mut updated = engine
                    .update_profile(req)
                    .await
                    .map_err(|e| e.api_error_message())?;

                if title_dirty {
                    let color_opt =
                        (!custom_title_color.is_empty()).then_some(custom_title_color.as_str());
                    updated = engine
                        .admin_set_title(&me_id, &custom_title, color_opt, Some(hide_role_badge))
                        .await
                        .map_err(|e| e.api_error_message())?;
                }

                Ok(updated)
            }
            .await;

            let _ = tx
                .send(DesktopCoreEvent::ProfileSaved {
                    uploaded_avatar,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn open_admin_modal(&mut self, tab: AdminTab, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.admin_modal.open_tab(tab);
        }
        self.trigger_load_admin_users(cx);
        match tab {
            AdminTab::Server => self.trigger_load_server_health(cx),
            AdminTab::Fixes => self.trigger_load_feedback(cx),
            AdminTab::Members => {}
        }
        cx.notify();
    }

    pub(crate) fn trigger_load_feedback(&mut self, cx: &mut Context<Self>) {
        self.schedule_feedback_attachment_previews(cx);
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.feedback.loading {
            return;
        }
        ws.feedback.loading = true;
        ws.feedback.sync_error = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .fetch_feedback()
                .await
                .map(|r| {
                    r.tickets
                        .into_iter()
                        .map(LocalFeedbackTicket::from)
                        .collect::<Vec<_>>()
                })
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::FeedbackListLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_pick_feedback_attachments(
        &mut self,
        target: FeedbackAttachmentTarget,
        cx: &mut Context<Self>,
    ) {
        let mut limit_err: Option<String> = None;
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.feedback.picking_attachment {
                return;
            }
            let current_count = match &target {
                FeedbackAttachmentTarget::NewTicket => {
                    if ws.feedback.submitting {
                        return;
                    }
                    ws.feedback.draft_attachments.len()
                }
                FeedbackAttachmentTarget::Reply(_) => {
                    if ws.feedback.busy_ticket_id.is_some() {
                        return;
                    }
                    ws.feedback.reply_attachments.len()
                }
            };
            if current_count >= MAX_FEEDBACK_ATTACHMENTS_PER_POST {
                limit_err = Some(format!(
                    "Можно прикрепить не более {MAX_FEEDBACK_ATTACHMENTS_PER_POST} файлов к одному сообщению."
                ));
            } else {
                ws.feedback.picking_attachment = true;
            }
        } else {
            return;
        }
        if let Some(err) = limit_err {
            self.set_status_banner_with_level(err, ToastLevel::Warning, cx);
            cx.notify();
            return;
        }
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Прикрепить скриншот, видео или файл (до 100 МБ)")
                .add_filter(
                    "Изображения и видео",
                    &["png", "jpg", "jpeg", "webp", "gif", "mp4", "webm", "mov"],
                )
                .add_filter("Логи и документы", &["txt", "log", "json", "zip", "pdf"])
                .add_filter("Все файлы", &["*"])
                .pick_files()
                .await;
            let res = if let Some(handles) = picked {
                let specs: Vec<(std::path::PathBuf, String)> = handles
                    .into_iter()
                    .map(|h| {
                        let path = h.path().to_path_buf();
                        let fallback = h.file_name();
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.trim().is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or(fallback);
                        (path, name)
                    })
                    .collect();
                let outcome = tokio::task::spawn_blocking(move || {
                    let mut out = Vec::with_capacity(specs.len());
                    for (path, file_name) in specs {
                        let bytes =
                            read_file_within_limit(&path, MAX_UPLOAD_BYTES, "файл вложения")?;
                        let mime_type = guess_mime_from_filename(&file_name).to_string();
                        out.push(PickedAttachmentFile {
                            file_name,
                            mime_type,
                            bytes,
                        });
                    }
                    Ok(out)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка чтения файла: {e}")));
                Some(outcome)
            } else {
                None
            };
            let _ = tx
                .send(DesktopCoreEvent::FeedbackAttachmentsPicked { target, res })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_create_feedback(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.feedback.submitting {
            return;
        }
        let raw_text = ws.feedback.new_text.trim().to_string();
        let drafts = ws.feedback.draft_attachments.clone();
        if raw_text.is_empty() && drafts.is_empty() {
            ws.feedback.error =
                Some("Введите текст пожелания/бага или прикрепите скриншот или файл.".to_string());
            cx.notify();
            return;
        }
        let text = if raw_text.is_empty() {
            "📎 Медиа-вложение".to_string()
        } else {
            raw_text
        };
        let submitted_draft_ids: Vec<String> = drafts.iter().map(|d| d.id.clone()).collect();
        ws.feedback.submitting = true;
        ws.feedback.error = None;
        ws.feedback.sync_error = None;
        ws.feedback.sync_notice = None;
        let category = ws.feedback.category.to_core();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let mut uploaded = Vec::with_capacity(drafts.len());
            for draft in drafts {
                match engine
                    .upload_media_attachment(
                        &draft.file.file_name,
                        &draft.file.mime_type,
                        &draft.file.bytes,
                    )
                    .await
                {
                    Ok(att) => uploaded.push(att),
                    Err(e) => {
                        let _ = tx
                            .send(DesktopCoreEvent::FeedbackMutationFinished(Err(
                                e.api_error_message()
                            )))
                            .await;
                        return;
                    }
                }
            }
            let req = CreateFeedbackRequest {
                text,
                category,
                attachments: uploaded,
            };
            let res = engine
                .create_feedback(req)
                .await
                .map(|t| FeedbackMutationResult {
                    ticket: LocalFeedbackTicket::from(t),
                    notice: "Обращение отправлено на сервер.",
                    clear_new_draft_ids: submitted_draft_ids,
                    clear_reply_draft_ids: Vec::new(),
                    close_reply_box: false,
                })
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::FeedbackMutationFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_reply_feedback(&mut self, ticket_id: String, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.feedback.busy_ticket_id.is_some() {
            return;
        }
        let raw_text = ws.feedback.reply_text.trim().to_string();
        let drafts = if ws.feedback.reply_target_id.as_deref() == Some(ticket_id.as_str()) {
            ws.feedback.reply_attachments.clone()
        } else {
            Vec::new()
        };
        if raw_text.is_empty() && drafts.is_empty() {
            ws.feedback.sync_error = Some("Введите текст ответа или прикрепите файл.".to_string());
            cx.notify();
            return;
        }
        let text = if raw_text.is_empty() {
            "📎 Вложение".to_string()
        } else {
            raw_text
        };
        let submitted_draft_ids: Vec<String> = drafts.iter().map(|d| d.id.clone()).collect();
        ws.feedback.busy_ticket_id = Some(ticket_id.clone());
        ws.feedback.sync_error = None;
        ws.feedback.sync_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let mut uploaded = Vec::with_capacity(drafts.len());
            for draft in drafts {
                match engine
                    .upload_media_attachment(
                        &draft.file.file_name,
                        &draft.file.mime_type,
                        &draft.file.bytes,
                    )
                    .await
                {
                    Ok(att) => uploaded.push(att),
                    Err(e) => {
                        let _ = tx
                            .send(DesktopCoreEvent::FeedbackMutationFinished(Err(
                                e.api_error_message()
                            )))
                            .await;
                        return;
                    }
                }
            }
            let req = ReplyFeedbackRequest {
                text,
                attachments: uploaded,
                status: None,
            };
            let res = engine
                .reply_feedback(&ticket_id, req)
                .await
                .map(|t| FeedbackMutationResult {
                    ticket: LocalFeedbackTicket::from(t),
                    notice: "Ответ отправлен.",
                    clear_new_draft_ids: Vec::new(),
                    clear_reply_draft_ids: submitted_draft_ids,
                    close_reply_box: true,
                })
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::FeedbackMutationFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_set_feedback_status(
        &mut self,
        ticket_id: String,
        status: FeedbackStatus,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.feedback.busy_ticket_id.is_some() {
            return;
        }
        ws.feedback.busy_ticket_id = Some(ticket_id.clone());
        ws.feedback.sync_error = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .set_feedback_status(&ticket_id, status.to_core())
                .await
                .map(|t| FeedbackMutationResult {
                    ticket: LocalFeedbackTicket::from(t),
                    notice: "Статус обновлён.",
                    clear_new_draft_ids: Vec::new(),
                    clear_reply_draft_ids: Vec::new(),
                    close_reply_box: false,
                })
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::FeedbackMutationFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_mark_feedback_read_all(
        &mut self,
        mode: FeedbackMode,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let me_uid = ws
            .snapshot
            .current_user_id
            .clone()
            .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.clone()))
            .unwrap_or_default();
        let ids: Vec<String> = ws
            .feedback
            .tickets
            .iter()
            .filter(|t| match mode {
                FeedbackMode::User => !me_uid.is_empty() && t.user_id == me_uid && t.unread_by_user,
                FeedbackMode::Developer => t.unread_by_dev,
            })
            .map(|t| t.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        if ws.feedback.mark_visible_read(mode, &me_uid) {
            let _ =
                DesktopPrefsStore::save_json(&self.store, KEY_FEEDBACK_LOCAL, &ws.feedback.tickets);
        }
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            for tid in ids {
                if let Ok(updated) = engine.mark_feedback_read(&tid).await {
                    let _ = tx
                        .send(DesktopCoreEvent::FeedbackMutationFinished(Ok(
                            FeedbackMutationResult {
                                ticket: LocalFeedbackTicket::from(updated),
                                notice: "",
                                clear_new_draft_ids: Vec::new(),
                                clear_reply_draft_ids: Vec::new(),
                                close_reply_box: false,
                            },
                        )))
                        .await;
                }
            }
        });
        cx.notify();
    }

    pub(crate) fn trigger_delete_feedback(&mut self, ticket_id: String, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.feedback.busy_ticket_id.is_some() {
            return;
        }
        ws.feedback.busy_ticket_id = Some(ticket_id.clone());
        ws.feedback.sync_error = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .delete_feedback(&ticket_id)
                .await
                .map(|()| (ticket_id, "Обращение удалено.".to_string()))
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::FeedbackDeleteFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_load_admin_users(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.admin_users_loading {
            return;
        }
        ws.admin_modal.admin_users_loading = true;
        ws.admin_modal.admin_users_error = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .fetch_admin_users()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::AdminUsersLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_toggle_ban(
        &mut self,
        user_id: String,
        is_banned: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.busy_user_id.is_some() {
            return;
        }
        ws.admin_modal.busy_user_id = Some(user_id.clone());
        ws.admin_modal.action_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let uid = user_id.clone();
            let res = match engine.admin_toggle_ban(&uid, is_banned).await {
                Ok(resp) => {
                    let msg = if resp.is_banned {
                        "Пользователь заблокирован.".to_string()
                    } else {
                        "Блокировка пользователя снята.".to_string()
                    };
                    let updated = engine.snapshot_state().users.get(&uid).cloned();
                    Ok((msg, updated))
                }
                Err(err) => Err(err.api_error_message()),
            };
            let _ = tx
                .send(DesktopCoreEvent::AdminActionFinished { user_id, res })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_set_role(
        &mut self,
        user_id: String,
        role: String,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.busy_user_id.is_some() {
            return;
        }
        ws.admin_modal.busy_user_id = Some(user_id.clone());
        ws.admin_modal.action_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = match engine.admin_set_role(&user_id, &role).await {
                Ok(user) => {
                    let msg = format!("Роль @{} изменена на {}.", user.username, user.role);
                    Ok((msg, Some(user)))
                }
                Err(err) => Err(err.api_error_message()),
            };
            let _ = tx
                .send(DesktopCoreEvent::AdminActionFinished { user_id, res })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_set_title(
        &mut self,
        user_id: String,
        title: String,
        color: Option<String>,
        hide_role_badge: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.busy_user_id.is_some() {
            return;
        }
        ws.admin_modal.busy_user_id = Some(user_id.clone());
        ws.admin_modal.action_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = match engine
                .admin_set_title(&user_id, &title, color.as_deref(), hide_role_badge)
                .await
            {
                Ok(user) => {
                    let msg = format!("Титул для @{} обновлён.", user.username);
                    Ok((msg, Some(user)))
                }
                Err(err) => Err(err.api_error_message()),
            };
            let _ = tx
                .send(DesktopCoreEvent::AdminActionFinished { user_id, res })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_delete_user(&mut self, user_id: String, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.busy_user_id.is_some() {
            return;
        }
        let me_id = ws
            .snapshot
            .current_user_id
            .as_deref()
            .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.as_str()))
            .unwrap_or("");
        if !me_id.is_empty() && me_id == user_id {
            ws.admin_modal.cancel_delete_user();
            ws.admin_modal.action_notice =
                Some((true, "Нельзя удалить собственный аккаунт.".to_string()));
            cx.notify();
            return;
        }
        ws.admin_modal.busy_user_id = Some(user_id.clone());
        ws.admin_modal.action_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = match engine.admin_delete_user(&user_id).await {
                Ok(resp) => {
                    let who = resp
                        .username
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|u| format!("@{u}"))
                        .unwrap_or_else(|| user_id.clone());
                    let msg = if resp.invalidated_sessions > 0 {
                        format!(
                            "Аккаунт {who} удалён (сессий завершено: {}). Пользователь сможет зарегистрироваться заново.",
                            resp.invalidated_sessions
                        )
                    } else {
                        format!(
                            "Аккаунт {who} удалён. Пользователь сможет зарегистрироваться заново."
                        )
                    };
                    Ok(msg)
                }
                Err(astra_core::error::CoreError::HttpStatus { status: 404, .. }) => Err(
                    "Эндпоинт удаления аккаунта (DELETE /api/admin/users/:id) ещё не развёрнут на сервере (HTTP 404)."
                        .to_string(),
                ),
                Err(err) => Err(err.api_error_message()),
            };
            let _ = tx
                .send(DesktopCoreEvent::AdminUserDeleted { user_id, res })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_create_reset_code(
        &mut self,
        user_id: String,
        display_name: String,
        username: String,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.busy_user_id.is_some() {
            return;
        }
        let me_id = ws
            .snapshot
            .current_user_id
            .as_deref()
            .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.as_str()))
            .unwrap_or("");
        if !me_id.is_empty() && me_id == user_id {
            ws.admin_modal.action_notice = Some((
                true,
                "Для смены собственного пароля используйте раздел «Безопасность» в настройках."
                    .to_string(),
            ));
            cx.notify();
            return;
        }
        ws.admin_modal.busy_user_id = Some(user_id.clone());
        ws.admin_modal.action_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .admin_create_reset_code(&user_id)
                .await
                .map_err(|err| {
                    astra_core::net::format_reset_endpoint_http_error(
                        &err,
                        "POST /api/admin/users/:id/reset-code",
                    )
                });
            let _ = tx
                .send(DesktopCoreEvent::AdminResetCodeCreated {
                    user_id,
                    display_name,
                    username,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    fn finish_forced_logout(
        &mut self,
        reason: String,
        wipe_deleted_account_key: bool,
        cx: &mut Context<Self>,
    ) {
        self.logout_in_flight = false;
        self.dismiss_incoming_call_toast();
        self.call_tone.stop();
        self.platform.set_tray_unread_count(0);
        let _ = self.platform.set_push_to_talk_hotkey(None);
        let (deleted_uid, disk_cache) = if let AppScreen::Workspace(ref ws) = self.screen {
            let uid = ws
                .snapshot
                .current_user_id
                .clone()
                .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.clone()));
            (uid, ws.disk_cache.clone())
        } else {
            (
                None,
                Arc::new(DiskMediaCache::new(
                    self.platform.app_data_dir().join("media_cache"),
                )),
            )
        };
        let banners_dir = self.platform.app_data_dir().join("banners");
        self.clear_workspace_gpu_assets(cx);
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.voice_op_seq.fetch_add(1, Ordering::SeqCst);
        }
        let cleanup = extract_shutdown_call_state(&mut self.screen);
        let voice = self.voice.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(1_500), async move {
                let ((), ()) = tokio::join!(
                    async move {
                        let _ = voice.leave_room().await;
                    },
                    async move {
                        if let Some(c) = cleanup {
                            c.engine
                                .shutdown_voice_and_calls(
                                    c.active_room,
                                    c.dm_peer,
                                    c.outgoing,
                                    c.incoming,
                                )
                                .await;
                        }
                    }
                );
            })
            .await;
            let _ = tokio::task::spawn_blocking(move || {
                disk_cache.clear_all();
                clear_all_local_banners(&banners_dir);
            })
            .await;
        });
        if wipe_deleted_account_key {
            self.auth.wipe_local_account_deleted(deleted_uid.as_deref());
        } else {
            self.auth.wipe_local_session_keep_e2ee_key();
        }
        self.screen = AppScreen::Login(Box::new(LoginScreenState {
            error_message: Some(reason),
            ..Default::default()
        }));
    }

    pub(crate) fn trigger_load_server_health(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.server_health_loading {
            return;
        }
        ws.server_health_loading = true;
        ws.server_health_error = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .fetch_server_health()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::ServerHealthLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_server_backup_now(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.backup_busy {
            return;
        }
        ws.backup_busy = true;
        ws.backup_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .trigger_server_backup_now()
                .await
                .map(|r| r.backups)
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::ServerBackupFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_admin_refresh(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.admin_modal.refreshing {
            return;
        }
        ws.admin_modal.refreshing = true;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .sync_delta_now()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::AdminRefreshFinished(res)).await;
        });
        self.trigger_load_admin_users(cx);
        self.trigger_load_server_health(cx);
        cx.notify();
    }

    pub(crate) fn trigger_load_security_state(&mut self, cx: &mut Context<Self>) {
        self.trigger_load_user_sessions(cx);
        self.trigger_load_2fa_status(cx);
    }

    pub(crate) fn trigger_change_password(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.pass_saving {
            return;
        }
        let m = &mut ws.settings_modal;
        if m.cur_pass.is_empty() || m.new_pass.chars().count() < 4 {
            m.pass_notice = Some((
                false,
                "Введите текущий пароль и новый (минимум 4 символа).".into(),
            ));
            cx.notify();
            return;
        }
        if m.new_pass != m.confirm_pass {
            m.pass_notice = Some((false, "Новые пароли не совпадают.".into()));
            cx.notify();
            return;
        }
        m.pass_saving = true;
        m.pass_notice = None;
        let cur = m.cur_pass.clone();
        let new_p = m.new_pass.clone();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .change_password(&cur, &new_p)
                .await
                .map(|()| "Пароль успешно изменён (остальные сессии отозваны).".to_string())
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::PasswordChanged(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_load_user_sessions(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.sessions_loading {
            return;
        }
        ws.settings_modal.sessions_loading = true;
        ws.settings_modal.sessions_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .fetch_user_sessions()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::UserSessionsLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_revoke_user_session(
        &mut self,
        session_id: Option<String>,
        revoke_all_others: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.revoking_session_id.is_some() {
            return;
        }
        ws.settings_modal.revoking_session_id = Some(
            session_id
                .clone()
                .unwrap_or_else(|| "__all_others__".to_string()),
        );
        ws.settings_modal.sessions_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let req = RevokeSessionRequest {
                session_id,
                revoke_all_others: revoke_all_others.then_some(true),
            };
            let res = match engine.revoke_user_session(req).await {
                Ok(resp) => {
                    if resp.sessions.is_empty() {
                        engine
                            .fetch_user_sessions()
                            .await
                            .map_err(|e| e.api_error_message())
                    } else {
                        Ok(resp.sessions)
                    }
                }
                Err(err) => Err(err.api_error_message()),
            };
            let _ = tx.send(DesktopCoreEvent::UserSessionRevoked(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_load_2fa_status(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.two_fa_loading {
            return;
        }
        ws.settings_modal.two_fa_loading = true;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .fetch_2fa_status()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::TwoFaStatusLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_setup_2fa(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.two_fa_busy {
            return;
        }
        let pw = ws.settings_modal.two_fa_setup_password.clone();
        if pw.is_empty() {
            ws.settings_modal.two_fa_notice =
                Some((false, "Введите текущий пароль для настройки 2FA.".into()));
            cx.notify();
            return;
        }
        ws.settings_modal.two_fa_busy = true;
        ws.settings_modal.two_fa_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .setup_2fa(&pw)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::TwoFaSetupReady(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_enable_2fa(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.two_fa_busy {
            return;
        }
        let code = ws.settings_modal.two_fa_enable_code.trim().to_string();
        if code.is_empty() {
            ws.settings_modal.two_fa_notice =
                Some((false, "Введите 6-значный код из приложения.".into()));
            cx.notify();
            return;
        }
        ws.settings_modal.two_fa_busy = true;
        ws.settings_modal.two_fa_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .enable_2fa(&code)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::TwoFaEnabled(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_disable_2fa(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.two_fa_busy {
            return;
        }
        let pw = ws.settings_modal.two_fa_disable_password.clone();
        let code = ws.settings_modal.two_fa_disable_code.trim().to_string();
        if pw.is_empty() || code.is_empty() {
            ws.settings_modal.two_fa_notice = Some((
                false,
                "Введите пароль и код 2FA (или резервный код).".into(),
            ));
            cx.notify();
            return;
        }
        ws.settings_modal.two_fa_busy = true;
        ws.settings_modal.two_fa_notice = None;
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .disable_2fa(&pw, &code)
                .await
                .map(|_| "2FA отключена для вашего аккаунта.".to_string())
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::TwoFaDisabled(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_approve_qr_from_settings(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.qr_approving {
            return;
        }
        let raw_code = ws.settings_modal.qr_code_input.trim().to_string();
        if raw_code.is_empty() {
            ws.settings_modal.qr_notice = Some((false, "Вставьте строку astra-qr:...".into()));
            cx.notify();
            return;
        }
        ws.settings_modal.qr_approving = true;
        ws.settings_modal.qr_notice = None;
        let http = self.auth.http().clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = http
                .approve_qr_login(&raw_code)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::QrApproveFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_export_e2ee_backup(&mut self, cx: &mut Context<Self>) {
        let (engine, pass, default_file_name) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.settings_modal.e2ee_backup_busy {
                return;
            }
            if let Err(err_msg) = validate_e2ee_export_passphrases(
                &ws.settings_modal.e2ee_export_pass,
                &ws.settings_modal.e2ee_export_confirm,
            ) {
                ws.settings_modal.e2ee_backup_notice = Some((false, err_msg.to_string()));
                self.set_status_banner_with_level(err_msg, ToastLevel::Warning, cx);
                cx.notify();
                return;
            }
            ws.settings_modal.e2ee_backup_busy = true;
            ws.settings_modal.e2ee_backup_notice = None;
            let raw_uname = ws
                .snapshot
                .current_user
                .as_ref()
                .map(|u| u.username.as_str())
                .unwrap_or("account");
            let safe_uname: String = raw_uname
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let file_name = format!(
                "astra-e2ee-{}.astra-e2ee",
                if safe_uname.is_empty() {
                    "account"
                } else {
                    safe_uname.as_str()
                }
            );
            (
                ws.engine.clone(),
                ws.settings_modal.e2ee_export_pass.clone(),
                file_name,
            )
        };

        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let enc_res = tokio::task::spawn_blocking(move || engine.export_e2ee_key_backup(&pass))
                .await
                .unwrap_or_else(|e| {
                    Err(astra_core::error::CoreError::Crypto(format!(
                        "Ошибка шифрования бэкапа: {e}"
                    )))
                });
            let event = match enc_res {
                Ok(encrypted_bytes) => {
                    let save_handle = rfd::AsyncFileDialog::new()
                        .set_title("Сохранить бэкап ключей E2EE")
                        .set_file_name(&default_file_name)
                        .add_filter("Astra E2EE Backup", &["astra-e2ee", "json"])
                        .save_file()
                        .await;
                    if let Some(handle) = save_handle {
                        let path = handle.path().to_path_buf();
                        let write_res = tokio::task::spawn_blocking(move || {
                            std::fs::write(&path, &encrypted_bytes)
                                .map(|()| path.display().to_string())
                                .map_err(|e| format!("Не удалось записать файл бэкапа: {e}"))
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("Ошибка сохранения файла: {e}")));
                        Some(write_res)
                    } else {
                        None
                    }
                }
                Err(err) => Some(Err(err.api_error_message())),
            };
            let _ = tx
                .send(DesktopCoreEvent::E2eeBackupExportFinished(event))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_pick_e2ee_backup_file(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.settings_modal.e2ee_backup_busy {
            return;
        }
        ws.settings_modal.e2ee_backup_busy = true;
        ws.settings_modal.e2ee_backup_notice = None;
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Выберите файл бэкапа ключей E2EE")
                .add_filter("Astra E2EE Backup", &["astra-e2ee", "json"])
                .pick_file()
                .await;
            let payload = if let Some(handle) = picked {
                let path = handle.path().to_path_buf();
                let fallback_name = handle.file_name();
                let file_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or(fallback_name);
                let res = tokio::task::spawn_blocking(move || {
                    let bytes = read_file_within_limit(
                        &path,
                        E2EE_BACKUP_MAX_FILE_BYTES,
                        "файл бэкапа E2EE",
                    )?;
                    Ok((file_name, bytes))
                })
                .await
                .unwrap_or_else(|e| Err(format!("Ошибка чтения файла бэкапа: {e}")));
                Some(res)
            } else {
                None
            };
            let _ = tx
                .send(DesktopCoreEvent::E2eeBackupFilePicked(payload))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_import_e2ee_backup(&mut self, cx: &mut Context<Self>) {
        let (engine, bytes, pass) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.settings_modal.e2ee_backup_busy {
                return;
            }
            if let Err(err_msg) = validate_e2ee_import_inputs(
                ws.settings_modal.e2ee_import_file_bytes.is_some(),
                &ws.settings_modal.e2ee_import_pass,
                ws.settings_modal.e2ee_import_confirmed,
            ) {
                ws.settings_modal.e2ee_backup_notice = Some((false, err_msg.to_string()));
                self.set_status_banner_with_level(err_msg, ToastLevel::Warning, cx);
                cx.notify();
                return;
            }
            let Some(bytes) = ws.settings_modal.e2ee_import_file_bytes.clone() else {
                return;
            };
            ws.settings_modal.e2ee_backup_busy = true;
            ws.settings_modal.e2ee_backup_notice = None;
            (
                ws.engine.clone(),
                bytes,
                ws.settings_modal.e2ee_import_pass.clone(),
            )
        };

        let secrets = self.auth.secrets();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .import_e2ee_key_backup(&bytes, &pass, Some(secrets))
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::E2eeBackupImportFinished(res))
                .await;
        });
        cx.notify();
    }

    fn submit_workspace_composer(&mut self, cx: &mut Context<Self>) {
        let edit_target = if let AppScreen::Workspace(ref ws) = self.screen {
            if ws.media_notes.voice_recorder.is_some() || ws.media_notes.voice_sending {
                return;
            }
            ws.editing_message.clone()
        } else {
            return;
        };

        if let Some(ed) = edit_target {
            let trimmed = if let AppScreen::Workspace(ref ws) = self.screen {
                ws.composer.text.trim().to_string()
            } else {
                return;
            };
            if trimmed.is_empty() {
                self.set_status_banner_with_level(
                    "Текст сообщения не может быть пустым (для удаления нажмите 🗑️)",
                    ToastLevel::Warning,
                    cx,
                );
                return;
            }
            if trimmed == ed.original_text.trim() {
                self.cancel_edit_message(cx);
                return;
            }
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.editing_message = None;
            ws.composer.set_text(ed.saved_draft_before_edit);
            ws.composer.focus();
            let engine = ws.engine.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let res = engine
                    .edit_message(&ed.channel_id, &ed.message_id, trimmed)
                    .await
                    .map_err(|e| e.api_error_message());
                let _ = tx.send(DesktopCoreEvent::MessageEditFinished(res)).await;
            });
            self.ensure_composer_blink_loop(cx);
            cx.notify();
            return;
        }

        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            return;
        };
        let has_pending_file = ws.pending_attachment.is_some();
        let draft_trimmed = ws.composer.text.trim().to_string();
        if !has_pending_file && draft_trimmed.is_empty() {
            return;
        }
        if let Some(status) = needs_unencrypted_dm_confirmation(
            &ws.snapshot,
            &channel_id,
            &ws.confirmed_unencrypted_dm_channels,
        ) {
            let canon = canonicalize_channel_id(&channel_id);
            let peer_name = ws
                .snapshot
                .dm_peer_for_channel(&canon)
                .map(|u| u.effective_display_name().to_string())
                .unwrap_or_else(|| "Собеседник".to_string());
            let preview_label = if let Some(ref file) = ws.pending_attachment {
                let prefix = if ws.pending_view_once {
                    "🔥 Одноразовый файл"
                } else {
                    "📎 Файл"
                };
                if draft_trimmed.is_empty() {
                    format!("{prefix}: {}", file.file_name)
                } else {
                    format!(
                        "{prefix} {}: {}",
                        file.file_name,
                        truncate_snippet(&draft_trimmed, 100)
                    )
                }
            } else {
                truncate_snippet(&draft_trimmed, 120)
            };
            ws.composer_plus_menu_open = false;
            ws.composer_games_submenu_open = false;
            ws.confirm_unencrypted_dm = Some(UnencryptedDmConfirmState {
                channel_id: canon,
                peer_name,
                status,
                preview_label,
                action: PendingUnencryptedDmAction::ComposerSubmit,
            });
            cx.notify();
            return;
        }
        ws.stick_to_bottom = true;
        ws.timeline_scroll.scroll_to_bottom();
        let caption = ws.composer.take_trimmed().unwrap_or_default();
        let pending_file = ws.pending_attachment.take();
        let pending_view_once = if pending_file.is_some() {
            std::mem::take(&mut ws.pending_view_once)
        } else {
            ws.pending_view_once = false;
            false
        };
        let reply_to = ws.replying_to.take();

        if pending_file.is_none() && caption.eq_ignore_ascii_case("/ttt") {
            ws.composer_plus_menu_open = false;
            ws.composer_games_submenu_open = false;
            self.trigger_create_tic_tac_toe(cx);
            return;
        }

        if let Some(file) = pending_file {
            ws.uploading_attachment = true;
            let engine = ws.engine.clone();
            let file_name = file.file_name.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let res = engine
                    .send_attachment_message_with_options(
                        &channel_id,
                        caption,
                        file.file_name,
                        file.mime_type,
                        file.bytes,
                        reply_to,
                        pending_view_once,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = tx
                    .send(DesktopCoreEvent::AttachmentUploadFinished(res))
                    .await;
            });
            let toast_msg = if pending_view_once {
                format!("Загрузка одноразового вложения {file_name} через /api/chat/upload/*...")
            } else {
                format!("Загрузка {file_name} через /api/chat/upload/* (anti-TSPU)...")
            };
            self.set_status_banner_with_level(toast_msg, ToastLevel::Info, cx);
            cx.notify();
            return;
        }

        if caption.is_empty() {
            return;
        }
        let outgoing_text = if is_channel_e2ee(&ws.snapshot, &channel_id) {
            evaluate_e2ee_slash_command(&caption, random_entropy_u64()).unwrap_or(caption)
        } else {
            caption
        };
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = engine
                .send_text_message_with_reply(&channel_id, outgoing_text, reply_to)
                .await;
        });
        cx.notify();
    }

    pub(crate) fn begin_edit_message(
        &mut self,
        channel_id: String,
        message_id: String,
        original_text: String,
        cx: &mut Context<Self>,
    ) {
        self.close_media_picker(cx);
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.composer_plus_menu_open = false;
        ws.composer_games_submenu_open = false;
        ws.replying_to = None;
        ws.pending_attachment = None;
        ws.pending_view_once = false;
        ws.confirm_delete_message = None;
        ws.confirm_unencrypted_dm = None;
        let saved_draft_before_edit = match ws.editing_message.as_ref() {
            Some(prev) => prev.saved_draft_before_edit.clone(),
            None => ws.composer.text.clone(),
        };
        ws.editing_message = Some(EditingMessageState {
            channel_id,
            message_id,
            original_text: original_text.clone(),
            saved_draft_before_edit,
        });
        ws.composer.set_text(original_text);
        ws.composer.focus();
        self.ensure_composer_blink_loop(cx);
        cx.notify();
    }

    pub(crate) fn cancel_edit_message(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ed) = ws.editing_message.take() else {
            return;
        };
        ws.composer.set_text(ed.saved_draft_before_edit);
        ws.composer.focus();
        self.ensure_composer_blink_loop(cx);
        cx.notify();
    }

    pub(crate) fn confirm_delete_message_now(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(req) = ws.confirm_delete_message.take() else {
            return;
        };
        if ws
            .editing_message
            .as_ref()
            .is_some_and(|e| e.message_id == req.message_id)
            && let Some(ed) = ws.editing_message.take()
        {
            ws.composer.set_text(ed.saved_draft_before_edit);
        }
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .delete_message(&req.channel_id, &req.message_id)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::MessageDeleteFinished {
                    is_local: false,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn confirm_unencrypted_dm_send_now(&mut self, cx: &mut Context<Self>) {
        let req = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            let Some(req) = ws.confirm_unencrypted_dm.take() else {
                return;
            };
            let canon = canonicalize_channel_id(&req.channel_id);
            ws.confirmed_unencrypted_dm_channels.insert(canon);
            req
        };
        self.set_status_banner_with_level(
            "Отправка без E2EE подтверждена для этого чата",
            ToastLevel::Warning,
            cx,
        );
        match req.action {
            PendingUnencryptedDmAction::ComposerSubmit => {
                self.submit_workspace_composer(cx);
            }
            PendingUnencryptedDmAction::RemoteMedia { att, reply_to } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && ws.replying_to.is_none()
                {
                    ws.replying_to = reply_to;
                }
                self.send_picker_remote_attachment(att, cx);
            }
            PendingUnencryptedDmAction::SlashCommand { command, reply_to } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && ws.replying_to.is_none()
                {
                    ws.replying_to = reply_to;
                }
                self.trigger_quick_chat_command(command, cx);
            }
        }
    }

    pub(crate) fn retry_failed_message(
        &mut self,
        channel_id: String,
        message_id: String,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .retry_failed_message(&channel_id, &message_id)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::FailedMessageRetryFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn delete_failed_message(
        &mut self,
        channel_id: String,
        message_id: String,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = engine
                .delete_failed_message(&channel_id, &message_id)
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::MessageDeleteFinished {
                    is_local: true,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn ensure_composer_blink_loop(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if !ws.composer.focused || ws.composer_blink_active {
            return;
        }
        ws.composer_blink_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                let wait_ms = this
                    .update(cx, |view, _cx| {
                        if let AppScreen::Workspace(ref ws) = view.screen
                            && ws.composer.focused
                        {
                            Some(ws.composer.ms_until_next_blink())
                        } else {
                            None
                        }
                    })
                    .ok()
                    .flatten();
                let Some(wait_ms) = wait_ms else {
                    let _ = this.update(cx, |view, _cx| {
                        if let AppScreen::Workspace(ref mut ws) = view.screen {
                            ws.composer_blink_active = false;
                        }
                    });
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_millis(wait_ms.max(20)))
                    .await;
                let keep_going = this
                    .update(cx, |view, cx| {
                        if let AppScreen::Workspace(ref mut ws) = view.screen
                            && ws.composer.focused
                        {
                            cx.notify();
                            true
                        } else {
                            if let AppScreen::Workspace(ref mut ws) = view.screen {
                                ws.composer_blink_active = false;
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn toggle_media_picker(&mut self, cx: &mut Context<Self>) {
        enum OpenAction {
            Close,
            Opened {
                fetch_stickers: bool,
                fetch_emojis: bool,
                fetch_trending_gifs: bool,
            },
        }
        let action = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.media_picker.open {
                OpenAction::Close
            } else {
                ws.composer_plus_menu_open = false;
                ws.composer_games_submenu_open = false;
                ws.media_picker.open = true;
                ws.media_picker.search_focused = false;
                let fetch_stickers =
                    !ws.media_picker.stickers_loaded_once && !ws.media_picker.stickers_loading;
                let fetch_emojis = ws.media_picker.custom_emojis.is_empty();
                let fetch_trending_gifs = ws.media_picker.tab == MediaPickerTab::Gif
                    && ws.media_picker.gif_query.trim().is_empty()
                    && ws.media_picker.trending_gifs.is_empty()
                    && !ws.media_picker.gifs_loading;
                OpenAction::Opened {
                    fetch_stickers,
                    fetch_emojis,
                    fetch_trending_gifs,
                }
            }
        };

        match action {
            OpenAction::Close => self.close_media_picker(cx),
            OpenAction::Opened {
                fetch_stickers,
                fetch_emojis,
                fetch_trending_gifs,
            } => {
                if fetch_stickers {
                    self.refresh_picker_stickers(cx);
                }
                if fetch_emojis {
                    self.refresh_custom_emojis_for_picker(cx);
                }
                if fetch_trending_gifs {
                    self.trigger_gif_search(String::new(), true, cx);
                }
                self.schedule_media_picker_previews(cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn close_media_picker(&mut self, cx: &mut Context<Self>) {
        let closed = if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.media_picker.open {
                ws.media_picker.open = false;
                ws.media_picker.search_focused = false;
                ws.media_picker.drop_all_previews(cx);
                true
            } else {
                false
            }
        } else {
            false
        };
        if closed {
            cx.notify();
        }
    }

    pub(crate) fn switch_media_picker_tab(&mut self, tab: MediaPickerTab, cx: &mut Context<Self>) {
        let (fetch_stickers, fetch_trending_gifs, gif_query) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.media_picker.tab = tab;
            ws.media_picker.search_focused = false;
            let fetch_stickers = tab == MediaPickerTab::Stickers
                && !ws.media_picker.stickers_loaded_once
                && !ws.media_picker.stickers_loading;
            let fetch_trending_gifs = tab == MediaPickerTab::Gif
                && ws.media_picker.gif_query.trim().is_empty()
                && ws.media_picker.trending_gifs.is_empty()
                && !ws.media_picker.gifs_loading;
            (
                fetch_stickers,
                fetch_trending_gifs,
                ws.media_picker.gif_query.clone(),
            )
        };
        if fetch_stickers {
            self.refresh_picker_stickers(cx);
        }
        if fetch_trending_gifs {
            self.trigger_gif_search(gif_query, true, cx);
        }
        self.schedule_media_picker_previews(cx);
        cx.notify();
    }

    pub(crate) fn refresh_picker_stickers(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.media_picker.stickers_loading {
            return;
        }
        ws.media_picker.stickers_loading = true;
        ws.media_picker.stickers_error = None;
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = eng
                .fetch_stickers()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::StickersLoaded(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn refresh_custom_emojis_for_picker(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = eng
                .fetch_custom_emojis()
                .await
                .map_err(|e| e.api_error_message());
            let _ = tx.send(DesktopCoreEvent::CustomEmojisLoaded(res)).await;
        });
    }

    pub(crate) fn select_sticker_pack(&mut self, pack_id: String, cx: &mut Context<Self>) {
        let changed = if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.media_picker.active_pack_id != pack_id {
                ws.media_picker.active_pack_id = pack_id;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.schedule_media_picker_previews(cx);
            cx.notify();
        }
    }

    pub(crate) fn clear_media_picker_search(&mut self, cx: &mut Context<Self>) {
        let trigger_gif = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            match ws.media_picker.tab {
                MediaPickerTab::Emoji => {
                    ws.media_picker.emoji_query.clear();
                    false
                }
                MediaPickerTab::Gif => {
                    ws.media_picker.gif_query.clear();
                    true
                }
                MediaPickerTab::Stickers => false,
            }
        };
        if trigger_gif {
            self.trigger_gif_search(String::new(), true, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn trigger_gif_search(
        &mut self,
        query: String,
        immediate: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.media_picker.gif_search_seq = ws.media_picker.gif_search_seq.wrapping_add(1);
        let seq = ws.media_picker.gif_search_seq;
        let trimmed = query.trim().to_string();
        let is_trending = trimmed.is_empty();
        ws.media_picker.gifs_loading = true;
        ws.media_picker.gifs_error = None;
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            if !immediate {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let res = if is_trending {
                eng.fetch_trending_gifs()
                    .await
                    .map_err(|e| e.api_error_message())
            } else {
                eng.search_gifs(&trimmed)
                    .await
                    .map_err(|e| e.api_error_message())
            };
            let _ = tx
                .send(DesktopCoreEvent::GifsLoaded {
                    seq,
                    is_trending,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn insert_emoji_into_composer(&mut self, glyph: &str, cx: &mut Context<Self>) {
        let recents_opt = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.composer.insert_str(glyph);
            ws.composer.focus();
            ws.media_picker.search_focused = false;
            ws.media_picker.record_recent(glyph);
            Some(ws.media_picker.recent_emojis.clone())
        };
        if let Some(recents) = recents_opt {
            let _ = DesktopPrefsStore::save_json(&self.store, KEY_RECENT_EMOJIS, &recents);
        }
        self.ensure_composer_blink_loop(cx);
        cx.notify();
    }

    pub(crate) fn insert_custom_emoji_shortcode(&mut self, name: &str, cx: &mut Context<Self>) {
        let clean = name.trim().trim_matches(':');
        if clean.is_empty() {
            return;
        }
        {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.composer.insert_str(&format!(":{clean}: "));
            ws.composer.focus();
            ws.media_picker.search_focused = false;
        }
        self.ensure_composer_blink_loop(cx);
        cx.notify();
    }

    pub(crate) fn send_picker_sticker(&mut self, stk: StickerItem, cx: &mut Context<Self>) {
        let url = stk.url.trim().to_string();
        if url.is_empty() {
            self.set_status_banner_with_level(
                "Стикер не содержит URL вложения",
                ToastLevel::Error,
                cx,
            );
            return;
        }
        let clean_id: String = stk
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let file_name = if clean_id.is_empty() {
            "sticker_item.webp".to_string()
        } else {
            format!("sticker_{clean_id}.webp")
        };
        let att = NexusAttachment {
            url,
            file_name: Some(file_name),
            file_type: Some("image/webp".to_string()),
            width: Some(stk.width.unwrap_or(512)),
            height: Some(stk.height.unwrap_or(512)),
            ..Default::default()
        };
        self.send_picker_remote_attachment(att, cx);
    }

    pub(crate) fn send_picker_gif(&mut self, gif: GifItem, cx: &mut Context<Self>) {
        let canonical = canonicalize_gif_url(&gif.url);
        if canonical.is_empty() {
            self.set_status_banner_with_level(
                "GIF не содержит URL вложения",
                ToastLevel::Error,
                cx,
            );
            return;
        }
        let thumb_url = gif
            .preview_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                canonical
                    .starts_with("/uploads/")
                    .then(|| format!("{canonical}?preview=1"))
            });
        let mp4_url = gif
            .mp4_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let att = NexusAttachment {
            url: canonical,
            thumb_url,
            mp4_url,
            file_name: Some(make_safe_gif_filename(&gif.id)),
            file_type: Some("image/gif".to_string()),
            width: gif.width,
            height: gif.height,
            ..Default::default()
        };
        self.send_picker_remote_attachment(att, cx);
    }

    fn send_picker_remote_attachment(&mut self, att: NexusAttachment, cx: &mut Context<Self>) {
        let (eng, channel_id, reply_to) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.media_picker.sending_media {
                return;
            }
            let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
                self.set_status_banner_with_level(
                    "Сначала выберите канал",
                    ToastLevel::Warning,
                    cx,
                );
                return;
            };
            if let Some(status) = needs_unencrypted_dm_confirmation(
                &ws.snapshot,
                &channel_id,
                &ws.confirmed_unencrypted_dm_channels,
            ) {
                let canon = canonicalize_channel_id(&channel_id);
                let peer_name = ws
                    .snapshot
                    .dm_peer_for_channel(&canon)
                    .map(|u| u.effective_display_name().to_string())
                    .unwrap_or_else(|| "Собеседник".to_string());
                let media_name = att
                    .file_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("GIF / Стикер");
                let preview_label = format!("🖼️ Медиавложение: {media_name}");
                let reply_to = ws.replying_to.clone();
                ws.confirm_unencrypted_dm = Some(UnencryptedDmConfirmState {
                    channel_id: canon,
                    peer_name,
                    status,
                    preview_label,
                    action: PendingUnencryptedDmAction::RemoteMedia { att, reply_to },
                });
                self.close_media_picker(cx);
                cx.notify();
                return;
            }
            ws.media_picker.sending_media = true;
            ws.stick_to_bottom = true;
            ws.timeline_scroll.scroll_to_bottom();
            let reply_to = ws.replying_to.take();
            (ws.engine.clone(), channel_id, reply_to)
        };
        self.close_media_picker(cx);
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = eng
                .send_remote_media_message_with_reply(&channel_id, att, reply_to)
                .await
                .map(|_| ())
                .map_err(|e| e.api_error_message());
            let _ = tx
                .send(DesktopCoreEvent::PickerMediaSendFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn schedule_media_picker_previews(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if !ws.media_picker.open {
            return;
        }
        let mut candidates: Vec<(String, String, u32, usize, usize)> = Vec::new();
        match ws.media_picker.tab {
            MediaPickerTab::Emoji => {
                if ws.media_picker.active_emoji_category == EmojiCategoryId::Server {
                    for ce in &ws.media_picker.custom_emojis {
                        candidates.push((
                            picker_custom_emoji_cache_key(ce),
                            ce.url.clone(),
                            64,
                            PICKER_STICKER_MAX_FRAMES,
                            1024 * 1024,
                        ));
                    }
                }
            }
            MediaPickerTab::Stickers => {
                if let Some(pack) = ws.media_picker.active_sticker_pack() {
                    for stk in &pack.stickers {
                        candidates.push((
                            picker_sticker_cache_key(stk),
                            stk.url.clone(),
                            PICKER_STICKER_MAX_DIM,
                            PICKER_STICKER_MAX_FRAMES,
                            PICKER_STICKER_MAX_BYTES,
                        ));
                    }
                }
            }
            MediaPickerTab::Gif => {
                for gif in ws.media_picker.visible_gifs().iter().take(36) {
                    let target = gif
                        .preview_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(gif.url.trim())
                        .to_string();
                    candidates.push((
                        picker_gif_cache_key(gif),
                        target,
                        PICKER_GIF_MAX_DIM,
                        PICKER_GIF_MAX_FRAMES,
                        PICKER_GIF_MAX_BYTES,
                    ));
                }
            }
        }

        let mut jobs: Vec<(String, String, u32, usize, usize)> = Vec::new();
        for (key, raw_url, max_dim, max_frames, max_bytes) in candidates {
            let raw_trim = raw_url.trim();
            if raw_trim.is_empty()
                || ws.media_picker.preview_cache.contains_key(&key)
                || ws.media_picker.preview_loading.contains(&key)
                || ws.media_picker.preview_failed.contains(&key)
            {
                continue;
            }
            ws.media_picker.preview_loading.insert(key.clone());
            jobs.push((key, raw_trim.to_string(), max_dim, max_frames, max_bytes));
        }

        if jobs.is_empty() {
            return;
        }
        let eng = ws.engine.clone();
        let disk_cache = ws.disk_cache.clone();
        let sem = ws.picker_preview_semaphore.clone();
        let tx = cx.global::<TokioBridge>().sender();
        for (cache_key, raw_url, max_dim, max_frames, max_bytes) in jobs {
            cx.global::<TokioBridge>().spawn(spawn_picker_preview_fetch(
                eng.clone(),
                disk_cache.clone(),
                sem.clone(),
                tx.clone(),
                cache_key,
                raw_url,
                max_dim,
                max_frames,
                max_bytes,
            ));
        }
    }

    pub(crate) fn ensure_call_timer_loop(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let needs_timer = ws.voice_ui.connected_at.is_some()
            || ws.voice_ui.ringing_started_at.is_some()
            || matches!(
                ws.voice_ui.preview_mode,
                Some(
                    CallUiPreviewMode::Outgoing
                        | CallUiPreviewMode::Incoming
                        | CallUiPreviewMode::Active
                        | CallUiPreviewMode::Stage
                )
            );
        if !needs_timer || ws.voice_ui.call_timer_active {
            return;
        }
        ws.voice_ui.call_timer_active = true;
        cx.spawn(async move |this, cx| {
            enum RingTimeoutAction {
                Incoming(DmCallBanner, String),
                Outgoing(DmCallBanner, String),
            }

            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_going = this
                    .update(cx, |view, cx| {
                        let mut timeout_action: Option<RingTimeoutAction> = None;
                        let still_active = if let AppScreen::Workspace(ref mut ws) = view.screen {
                            let has_ringing = ws.snapshot.incoming_call.is_some()
                                || ws.snapshot.outgoing_call.is_some();
                            if should_timeout_ringing_call(
                                ws.voice_ui.ringing_started_at.map(|t| t.elapsed().as_secs()),
                                has_ringing,
                                ws.voice_ui.preview_mode.is_some(),
                            ) {
                                ws.voice_ui.ringing_started_at = None;
                                ws.voice_ui.ringing_call_key = None;
                                if let Some(inc) = ws.snapshot.incoming_call.clone() {
                                    let caller = inc.caller_name.clone();
                                    timeout_action =
                                        Some(RingTimeoutAction::Incoming(inc, caller));
                                } else if let Some(out) = ws.snapshot.outgoing_call.clone() {
                                    let target = out.caller_name.clone();
                                    timeout_action =
                                        Some(RingTimeoutAction::Outgoing(out, target));
                                }
                            }
                            ws.voice_ui.connected_at.is_some()
                                || ws.voice_ui.ringing_started_at.is_some()
                        } else {
                            false
                        };

                        match timeout_action {
                            Some(RingTimeoutAction::Incoming(banner, caller)) => {
                                view.decline_incoming_call(banner, cx);
                                view.set_status_banner_with_level(
                                    format!(
                                        "📞 Входящий звонок от {caller} пропущен (нет ответа {CALL_RING_TIMEOUT_SECS} с)"
                                    ),
                                    ToastLevel::Warning,
                                    cx,
                                );
                            }
                            Some(RingTimeoutAction::Outgoing(banner, target)) => {
                                view.cancel_outgoing_call(banner, cx);
                                let msg = if target.is_empty() {
                                    format!("📞 Нет ответа (таймаут {CALL_RING_TIMEOUT_SECS} с)")
                                } else {
                                    format!(
                                        "📞 {target} не отвечает (таймаут {CALL_RING_TIMEOUT_SECS} с)"
                                    )
                                };
                                view.set_status_banner_with_level(msg, ToastLevel::Warning, cx);
                            }
                            None => {}
                        }

                        if still_active {
                            cx.notify();
                            true
                        } else {
                            if let AppScreen::Workspace(ref mut ws) = view.screen {
                                ws.voice_ui.call_timer_active = false;
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn trigger_create_tic_tac_toe(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            self.set_status_banner_with_level("Сначала выберите канал", ToastLevel::Warning, cx);
            cx.notify();
            return;
        };
        let is_e2ee_dm = is_channel_e2ee(&ws.snapshot, &channel_id);
        if is_e2ee_dm {
            self.set_status_banner_with_level(
                "Мини-игры недоступны в секретных E2EE-чатах",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.set_status_banner_with_level(
            "Создание игры «Крестики-нолики»...",
            ToastLevel::Info,
            cx,
        );
        cx.global::<TokioBridge>().spawn(async move {
            let res = eng
                .create_tic_tac_toe(&channel_id)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
            let _ = tx
                .send(DesktopCoreEvent::TicTacToeCreateFinished(res))
                .await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_quick_chat_command(
        &mut self,
        command: &'static str,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            self.set_status_banner_with_level("Сначала выберите канал", ToastLevel::Warning, cx);
            cx.notify();
            return;
        };
        if let Some(status) = needs_unencrypted_dm_confirmation(
            &ws.snapshot,
            &channel_id,
            &ws.confirmed_unencrypted_dm_channels,
        ) {
            let canon = canonicalize_channel_id(&channel_id);
            let peer_name = ws
                .snapshot
                .dm_peer_for_channel(&canon)
                .map(|u| u.effective_display_name().to_string())
                .unwrap_or_else(|| "Собеседник".to_string());
            let reply_to = ws.replying_to.clone();
            ws.confirm_unencrypted_dm = Some(UnencryptedDmConfirmState {
                channel_id: canon,
                peer_name,
                status,
                preview_label: format!("Команда {command}"),
                action: PendingUnencryptedDmAction::SlashCommand { command, reply_to },
            });
            cx.notify();
            return;
        }
        let is_e2ee = is_channel_e2ee(&ws.snapshot, &channel_id);
        let outgoing = if is_e2ee {
            evaluate_e2ee_slash_command(command, random_entropy_u64())
                .unwrap_or_else(|| command.to_string())
        } else {
            command.to_string()
        };
        let reply_to = ws.replying_to.take();
        ws.stick_to_bottom = true;
        ws.timeline_scroll.scroll_to_bottom();
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            if let Err(err) = eng
                .send_text_message_with_reply(&channel_id, outgoing, reply_to)
                .await
            {
                let _ = tx
                    .send(DesktopCoreEvent::StatusNotice(format!(
                        "Ошибка команды {command}: {err}"
                    )))
                    .await;
            }
        });
        cx.notify();
    }

    pub(crate) fn submit_poll_modal(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ref mut modal) = ws.poll_modal else {
            return;
        };
        if modal.submitting {
            return;
        }
        let question = modal.question.trim().to_string();
        let options = modal.valid_options();
        if question.is_empty() {
            modal.error = Some("Введите вопрос опроса".into());
            cx.notify();
            return;
        }
        if options.len() < 2 {
            modal.error = Some("Добавьте минимум 2 непустых варианта ответа".into());
            cx.notify();
            return;
        }
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            modal.error = Some("Не выбран активный канал".into());
            cx.notify();
            return;
        };
        modal.error = None;
        modal.submitting = true;
        let multiple = modal.multiple;
        let anonymous = modal.anonymous;
        let eng = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = eng
                .create_poll(&channel_id, question, options, multiple, anonymous)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::PollCreateFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn trigger_download_attachment(
        &mut self,
        att: NexusAttachment,
        e2ee_meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let platform = self.platform.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.set_status_banner_with_level(
            "Скачивание вложения через /api/media/chunk...",
            ToastLevel::Info,
            cx,
        );

        cx.global::<TokioBridge>().spawn(async move {
            match engine
                .download_and_decrypt_attachment(&att, e2ee_meta.as_ref())
                .await
            {
                Ok(dec) => {
                    let save_handle = rfd::AsyncFileDialog::new()
                        .set_title("Сохранить файл из Astra Nexus")
                        .set_file_name(&dec.file_name)
                        .save_file()
                        .await;
                    if let Some(handle) = save_handle {
                        let path = handle.path().to_path_buf();
                        match std::fs::write(&path, &dec.bytes) {
                            Ok(()) => {
                                let _ = platform.apply_download_security_mark(&path);
                                let _ = tx
                                    .send(DesktopCoreEvent::AttachmentDownloadFinished(Ok(path
                                        .display()
                                        .to_string())))
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(DesktopCoreEvent::AttachmentDownloadFinished(Err(
                                        e.to_string()
                                    )))
                                    .await;
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::AttachmentDownloadFinished(Err(
                            err.to_string()
                        )))
                        .await;
                }
            }
        });
        cx.notify();
    }

    /// Loads and caches user/peer avatars (`/uploads/avatars/...`) in RAM using a bounded semaphore.
    fn schedule_avatar_loads(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        const MAX_SCHEDULED_AVATARS: usize = 80;
        let mut to_fetch = Vec::new();
        let mut enqueue = |maybe_url: Option<String>,
                           cache: &HashMap<String, Arc<Image>>,
                           loading: &mut HashSet<String>,
                           failed: &HashSet<String>| {
            if to_fetch.len() >= MAX_SCHEDULED_AVATARS {
                return;
            }
            let Some(url) = maybe_url else {
                return;
            };
            if cache.contains_key(&url) || loading.contains(&url) || failed.contains(&url) {
                return;
            }
            loading.insert(url.clone());
            to_fetch.push(url);
        };

        if let Some(ref cur) = ws.snapshot.current_user {
            enqueue(
                resolve_avatar_url(Some(cur), &cur.avatar),
                &ws.avatar_cache,
                &mut ws.avatars_loading,
                &ws.avatars_failed,
            );
        }
        for msg in ws.snapshot.active_messages().iter().rev() {
            let user_opt = ws.snapshot.users.get(&msg.user_id);
            enqueue(
                resolve_avatar_url(user_opt, &msg.avatar),
                &ws.avatar_cache,
                &mut ws.avatars_loading,
                &ws.avatars_failed,
            );
        }
        for ch in ws.snapshot.channels.iter().filter(|c| c.is_dm()) {
            if let Some(peer) = ws.snapshot.dm_peer_for_channel(&ch.id) {
                enqueue(
                    resolve_avatar_url(Some(peer), &peer.avatar),
                    &ws.avatar_cache,
                    &mut ws.avatars_loading,
                    &ws.avatars_failed,
                );
            }
        }
        for uid in &ws.snapshot.online_user_ids {
            if let Some(user) = ws.snapshot.users.get(uid) {
                enqueue(
                    resolve_avatar_url(Some(user), &user.avatar),
                    &ws.avatar_cache,
                    &mut ws.avatars_loading,
                    &ws.avatars_failed,
                );
            }
        }
        for user in ws.snapshot.users.values() {
            enqueue(
                resolve_avatar_url(Some(user), &user.avatar),
                &ws.avatar_cache,
                &mut ws.avatars_loading,
                &ws.avatars_failed,
            );
        }

        if to_fetch.is_empty() {
            return;
        }
        let http = ws.engine.http().clone();
        let sem = ws.avatar_semaphore.clone();
        let tx = cx.global::<TokioBridge>().sender();
        for url in to_fetch {
            let http_c = http.clone();
            let sem_c = sem.clone();
            let tx_c = tx.clone();
            cx.global::<TokioBridge>().spawn(async move {
                let Ok(_permit) = sem_c.acquire_owned().await else {
                    let _ = tx_c.send(DesktopCoreEvent::AvatarImageFailed { url }).await;
                    return;
                };
                let fetched = tokio::time::timeout(
                    Duration::from_secs(12),
                    http_c.download_media(&url, false),
                )
                .await;
                let Ok(Ok(media)) = fetched else {
                    let _ = tx_c.send(DesktopCoreEvent::AvatarImageFailed { url }).await;
                    return;
                };
                if media.bytes.is_empty() {
                    let _ = tx_c.send(DesktopCoreEvent::AvatarImageFailed { url }).await;
                    return;
                }
                let fmt = detect_image_format_from_bytes(&media.bytes)
                    .or_else(|| image_format_from_mime_or_name(&media.mime_type, &url));
                let Some(img_fmt) = fmt else {
                    let _ = tx_c.send(DesktopCoreEvent::AvatarImageFailed { url }).await;
                    return;
                };
                let decoded = if img_fmt == ImageFormat::Gif && media.bytes.len() > 5 * 1024 * 1024
                {
                    let raw = media.bytes;
                    tokio::task::spawn_blocking(move || {
                        extract_first_gif_frame_as_png(&raw)
                            .map(|png| (ImageFormat::Png, png))
                            .unwrap_or((ImageFormat::Gif, raw))
                    })
                    .await
                    .ok()
                } else {
                    Some((img_fmt, media.bytes))
                };
                match decoded {
                    Some((final_fmt, final_bytes)) => {
                        let image = Arc::new(Image::from_bytes(final_fmt, final_bytes));
                        let _ = tx_c
                            .send(DesktopCoreEvent::AvatarImageReady { url, image })
                            .await;
                    }
                    None => {
                        let _ = tx_c.send(DesktopCoreEvent::AvatarImageFailed { url }).await;
                    }
                }
            });
        }
    }

    /// Automatically loads and decrypts (in RAM!) the most recent `<= 45` image attachments,
    /// `<= 6` video notes, and `<= 12` voice notes (for RMS waveform bars) in the active channel.
    fn schedule_image_previews(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        const MAX_SCHEDULED_IMAGES_PER_CHANNEL: usize = 45;
        const MAX_SCHEDULED_VIDEONOTES_PER_CHANNEL: usize = 6;
        const MAX_SCHEDULED_VOICENOTES_PER_CHANNEL: usize = 12;
        let mut to_fetch = Vec::new();
        let mut video_to_fetch = Vec::new();
        let mut voice_to_fetch = Vec::new();
        let mut eligible_seen = 0usize;
        let mut video_seen = 0usize;
        let mut voice_seen = 0usize;
        for msg in ws.snapshot.active_messages().iter().rev() {
            if eligible_seen >= MAX_SCHEDULED_IMAGES_PER_CHANNEL
                && video_seen >= MAX_SCHEDULED_VIDEONOTES_PER_CHANNEL
                && voice_seen >= MAX_SCHEDULED_VOICENOTES_PER_CHANNEL
            {
                break;
            }
            if msg.is_view_once() {
                continue;
            }
            let msg_atts = message_attachments_with_meta(msg);
            if msg_atts.is_empty() {
                continue;
            }
            for (att, meta) in msg_atts {
                if eligible_seen >= MAX_SCHEDULED_IMAGES_PER_CHANNEL
                    && video_seen >= MAX_SCHEDULED_VIDEONOTES_PER_CHANNEL
                    && voice_seen >= MAX_SCHEDULED_VOICENOTES_PER_CHANNEL
                {
                    break;
                }
                if att.url.is_empty() {
                    continue;
                }
                if is_video_note_attachment(&att, meta.as_ref()) {
                    if video_seen < MAX_SCHEDULED_VIDEONOTES_PER_CHANNEL {
                        video_seen += 1;
                        let cache_key = attachment_cache_key(&msg.id, &att.url);
                        if !ws.media_notes.video_cache.contains_key(&cache_key)
                            && !ws.media_notes.video_loading.contains(&cache_key)
                            && !ws.media_notes.video_failed.contains_key(&cache_key)
                        {
                            ws.media_notes.video_loading.insert(cache_key.clone());
                            video_to_fetch.push((cache_key, att, meta));
                        }
                    }
                    continue;
                }
                if is_voice_note_attachment(&att, meta.as_ref()) {
                    if voice_seen < MAX_SCHEDULED_VOICENOTES_PER_CHANNEL {
                        voice_seen += 1;
                        let cache_key = attachment_cache_key(&msg.id, &att.url);
                        if !ws.media_notes.voice_waveforms.contains_key(&cache_key)
                            && !ws.media_notes.voice_loading.contains(&cache_key)
                            && !ws.media_notes.voice_prefetch_attempted.contains(&cache_key)
                        {
                            ws.media_notes
                                .voice_prefetch_attempted
                                .insert(cache_key.clone());
                            ws.media_notes.voice_loading.insert(cache_key.clone());
                            voice_to_fetch.push((cache_key, att, meta));
                        }
                    }
                    continue;
                }
                if eligible_seen >= MAX_SCHEDULED_IMAGES_PER_CHANNEL {
                    continue;
                }
                let Some(img_fmt) = detect_attachment_image_format(&att, meta.as_ref()) else {
                    continue;
                };
                eligible_seen += 1;
                let cache_key = attachment_cache_key(&msg.id, &att.url);
                if ws.image_cache.contains_key(&cache_key)
                    || ws.images_loading.contains(&cache_key)
                    || ws.images_failed.contains_key(&cache_key)
                {
                    continue;
                }
                ws.images_loading.insert(cache_key.clone());
                to_fetch.push((cache_key, att, meta, img_fmt));
            }
        }

        let engine = ws.engine.clone();
        let disk_cache = ws.disk_cache.clone();
        let sem = ws.preview_semaphore.clone();
        let tx = cx.global::<TokioBridge>().sender();
        for (cache_key, att, meta, img_fmt) in to_fetch {
            cx.global::<TokioBridge>().spawn(spawn_image_preview_fetch(
                engine.clone(),
                disk_cache.clone(),
                sem.clone(),
                tx.clone(),
                cache_key,
                att,
                meta,
                img_fmt,
            ));
        }
        for (cache_key, att, meta) in video_to_fetch {
            cx.global::<TokioBridge>().spawn(spawn_video_note_load(
                engine.clone(),
                disk_cache.clone(),
                sem.clone(),
                tx.clone(),
                cache_key,
                att,
                meta,
                false,
            ));
        }
        for (cache_key, att, meta) in voice_to_fetch {
            cx.global::<TokioBridge>().spawn(spawn_voice_note_load(
                engine.clone(),
                disk_cache.clone(),
                sem.clone(),
                tx.clone(),
                cache_key,
                att,
                meta,
            ));
        }
    }

    fn schedule_feedback_attachment_previews(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        const MAX_SCHEDULED_FEEDBACK_IMAGES: usize = 32;
        let mut to_fetch = Vec::new();
        for ticket in &ws.feedback.tickets {
            if to_fetch.len() >= MAX_SCHEDULED_FEEDBACK_IMAGES {
                break;
            }
            for att in &ticket.attachments {
                if to_fetch.len() >= MAX_SCHEDULED_FEEDBACK_IMAGES {
                    break;
                }
                if att.url.is_empty() {
                    continue;
                }
                let Some(img_fmt) = detect_attachment_image_format(att, None) else {
                    continue;
                };
                let cache_key = feedback_attachment_cache_key(&ticket.id, &att.url);
                if ws.image_cache.contains_key(&cache_key)
                    || ws.images_loading.contains(&cache_key)
                    || ws.images_failed.contains_key(&cache_key)
                {
                    continue;
                }
                ws.images_loading.insert(cache_key.clone());
                to_fetch.push((cache_key, att.clone(), img_fmt));
            }
            for (ri, reply) in ticket.replies.iter().enumerate() {
                if to_fetch.len() >= MAX_SCHEDULED_FEEDBACK_IMAGES {
                    break;
                }
                let owner = feedback_reply_owner_id(&ticket.id, ri, &reply.id);
                for att in &reply.attachments {
                    if to_fetch.len() >= MAX_SCHEDULED_FEEDBACK_IMAGES {
                        break;
                    }
                    if att.url.is_empty() {
                        continue;
                    }
                    let Some(img_fmt) = detect_attachment_image_format(att, None) else {
                        continue;
                    };
                    let cache_key = feedback_attachment_cache_key(&owner, &att.url);
                    if ws.image_cache.contains_key(&cache_key)
                        || ws.images_loading.contains(&cache_key)
                        || ws.images_failed.contains_key(&cache_key)
                    {
                        continue;
                    }
                    ws.images_loading.insert(cache_key.clone());
                    to_fetch.push((cache_key, att.clone(), img_fmt));
                }
            }
        }
        if to_fetch.is_empty() {
            return;
        }
        let engine = ws.engine.clone();
        let disk_cache = ws.disk_cache.clone();
        let sem = ws.preview_semaphore.clone();
        let tx = cx.global::<TokioBridge>().sender();
        for (cache_key, att, img_fmt) in to_fetch {
            cx.global::<TokioBridge>().spawn(spawn_image_preview_fetch(
                engine.clone(),
                disk_cache.clone(),
                sem.clone(),
                tx.clone(),
                cache_key,
                att,
                None,
                img_fmt,
            ));
        }
    }

    pub(crate) fn retry_image_preview(
        &mut self,
        cache_key: String,
        att: NexusAttachment,
        meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.images_loading.contains(&cache_key) || att.url.is_empty() {
            return;
        }
        let Some(img_fmt) = detect_attachment_image_format(&att, meta.as_ref()) else {
            return;
        };
        ws.images_failed.remove(&cache_key);
        ws.images_loading.insert(cache_key.clone());
        let engine = ws.engine.clone();
        let disk_cache = ws.disk_cache.clone();
        let sem = ws.preview_semaphore.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(spawn_image_preview_fetch(
            engine, disk_cache, sem, tx, cache_key, att, meta, img_fmt,
        ));
        cx.notify();
    }

    pub(crate) fn ensure_media_note_playback_tick(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.media_notes.playback_tick_stop.is_some() {
            return;
        }
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        ws.media_notes.playback_tick_stop = Some(stop_tx);
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(80));
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = ticker.tick() => {
                        if tx.send(DesktopCoreEvent::MediaNotePlaybackTick).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    pub(crate) fn start_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.media_notes.voice_recorder.is_some() || ws.media_notes.voice_sending {
            return;
        }
        ws.media_notes.playback.stop();
        ws.media_notes.active_video_silent = None;
        if let Some(stop_tx) = ws.media_notes.playback_tick_stop.take() {
            let _ = stop_tx.send(());
        }
        ws.media_notes.voice_view_once = false;
        let preferred_mic = ws.voice_dsp.selected_input_id.as_deref();
        match VoiceNoteRecorder::start(preferred_mic) {
            Ok(recorder) => {
                ws.media_notes.voice_recorder = Some(recorder);
                let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
                if let Some(old_tx) = ws.media_notes.voice_record_tick_stop.replace(stop_tx) {
                    let _ = old_tx.send(());
                }
                let tx = cx.global::<TokioBridge>().sender();
                cx.global::<TokioBridge>().spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_millis(150));
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            _ = ticker.tick() => {
                                if tx.send(DesktopCoreEvent::VoiceRecordTick).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                self.set_status_banner_with_level(
                    "Запись голосового сообщения...",
                    ToastLevel::Info,
                    cx,
                );
            }
            Err(err) => {
                self.set_status_banner_with_level(
                    format!("Ошибка записи ГС: {err}"),
                    ToastLevel::Error,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_voice_note_pause(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen
            && let Some(ref rec) = ws.media_notes.voice_recorder
        {
            rec.toggle_pause();
            cx.notify();
        }
    }

    pub(crate) fn cancel_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if let Some(stop_tx) = ws.media_notes.voice_record_tick_stop.take() {
                let _ = stop_tx.send(());
            }
            if let Some(rec) = ws.media_notes.voice_recorder.take() {
                rec.cancel();
            }
            ws.media_notes.voice_view_once = false;
            self.set_status_banner_with_level(
                "Запись голосового отменена",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
        }
    }

    pub(crate) fn finish_and_send_voice_note(&mut self, cx: &mut Context<Self>) {
        let Some(channel_id) = (match self.screen {
            AppScreen::Workspace(ref mut ws) => {
                if let Some(stop_tx) = ws.media_notes.voice_record_tick_stop.take() {
                    let _ = stop_tx.send(());
                }
                let Some(rec) = ws.media_notes.voice_recorder.take() else {
                    return;
                };
                if let Some(channel_id) = ws.snapshot.active_channel_id.clone() {
                    Some((channel_id, rec))
                } else {
                    rec.cancel();
                    None
                }
            }
            _ => return,
        }) else {
            self.set_status_banner_with_level(
                "Выберите канал или чат перед отправкой ГС",
                ToastLevel::Warning,
                cx,
            );
            cx.notify();
            return;
        };
        let (channel_id, rec) = channel_id;
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.media_notes.last_voice_rec_secs = rec.elapsed_secs();
        ws.media_notes.voice_sending = true;
        let voice_view_once = std::mem::take(&mut ws.media_notes.voice_view_once);
        ws.stick_to_bottom = true;
        ws.timeline_scroll.scroll_to_bottom();
        let reply_to = ws.replying_to.take();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let encoded = tokio::task::spawn_blocking(move || rec.stop_and_encode())
                .await
                .map_err(|e| format!("Ошибка потока кодирования ГС: {e}"))
                .and_then(|inner| inner);
            let res = match encoded {
                Ok((wav_bytes, dur_sec)) => {
                    let file_name = format!("voice_{dur_sec}s_{}.wav", unix_now_ms());
                    engine
                        .send_attachment_message_with_options(
                            &channel_id,
                            String::new(),
                            file_name,
                            "audio/wav".to_string(),
                            wav_bytes,
                            reply_to,
                            voice_view_once,
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                Err(err) => Err(err),
            };
            let _ = tx
                .send(DesktopCoreEvent::AttachmentUploadFinished(res))
                .await;
        });
        self.set_status_banner_with_level(
            "Кодирование и отправка голосового сообщения...",
            ToastLevel::Info,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn toggle_voice_note_playback(
        &mut self,
        cache_key: String,
        att: NexusAttachment,
        meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let mut should_start_tick = false;
        {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.media_notes.active_video_silent = None;
            if ws.media_notes.playback.active_key() == Some(cache_key.as_str()) {
                if ws.media_notes.playback.toggle_pause() == Some(true) {
                    should_start_tick = true;
                }
                cx.notify();
                if should_start_tick {
                    self.ensure_media_note_playback_tick(cx);
                }
                return;
            }
            if let Some(audio) = ws.media_notes.voice_cache.get(&cache_key).cloned() {
                ws.media_notes.pending_autoplay_key = None;
                let rate = ws.media_notes.rate_for(&cache_key);
                let out_id = ws.voice_dsp.selected_output_id.clone();
                match ws
                    .media_notes
                    .playback
                    .start(cache_key, audio, rate, out_id.as_deref())
                {
                    Ok(()) => should_start_tick = true,
                    Err(err) => {
                        self.set_status_banner_with_level(
                            format!("Ошибка воспроизведения ГС: {err}"),
                            ToastLevel::Error,
                            cx,
                        );
                    }
                }
            } else if ws.media_notes.voice_loading.contains(&cache_key) {
                ws.media_notes.voice_failed.remove(&cache_key);
                ws.media_notes.pending_autoplay_key = Some(cache_key);
            } else if !att.url.is_empty() {
                ws.media_notes.voice_failed.remove(&cache_key);
                ws.media_notes.voice_loading.insert(cache_key.clone());
                ws.media_notes.pending_autoplay_key = Some(cache_key.clone());
                let engine = ws.engine.clone();
                let disk_cache = ws.disk_cache.clone();
                let sem = ws.preview_semaphore.clone();
                let tx = cx.global::<TokioBridge>().sender();
                cx.global::<TokioBridge>().spawn(spawn_voice_note_load(
                    engine, disk_cache, sem, tx, cache_key, att, meta,
                ));
            }
        }
        if should_start_tick {
            self.ensure_media_note_playback_tick(cx);
        }
        cx.notify();
    }

    pub(crate) fn seek_or_play_voice_note(
        &mut self,
        cache_key: String,
        frac: f32,
        att: NexusAttachment,
        meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let mut need_play = false;
        let mut should_start_tick = false;
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.media_notes.playback.active_key() == Some(cache_key.as_str()) {
                ws.media_notes.playback.seek_fraction(frac);
                should_start_tick = ws.media_notes.is_any_playing();
            } else {
                need_play = true;
            }
        }
        if need_play {
            self.toggle_voice_note_playback(cache_key, att, meta, cx);
            return;
        }
        if should_start_tick {
            self.ensure_media_note_playback_tick(cx);
        }
        cx.notify();
    }

    pub(crate) fn cycle_media_note_rate(&mut self, cache_key: &str, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            let next_rate = ws.media_notes.next_rate_for(cache_key);
            if ws.media_notes.playback.active_key() == Some(cache_key) {
                ws.media_notes.playback.set_rate(next_rate);
            }
            if let Some(ref mut sv) = ws.media_notes.active_video_silent
                && sv.key == cache_key
            {
                sv.offset_sec = sv.current_sec();
                sv.started_at = Instant::now();
                sv.rate = next_rate;
            }
            cx.notify();
        }
    }

    pub(crate) fn toggle_video_note_playback(
        &mut self,
        cache_key: String,
        att: NexusAttachment,
        meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let mut should_start_tick = false;
        {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.media_notes.playback.active_key() == Some(cache_key.as_str()) {
                if ws.media_notes.playback.toggle_pause() == Some(true) {
                    should_start_tick = true;
                }
                cx.notify();
                if should_start_tick {
                    self.ensure_media_note_playback_tick(cx);
                }
                return;
            }
            if let Some(ref mut sv) = ws.media_notes.active_video_silent
                && sv.key == cache_key
            {
                if sv.paused {
                    if sv.is_finished() || sv.offset_sec + 0.05 >= sv.duration_sec {
                        sv.offset_sec = 0.0;
                    }
                    sv.started_at = Instant::now();
                    sv.paused = false;
                    should_start_tick = true;
                } else {
                    sv.offset_sec = sv.current_sec();
                    sv.paused = true;
                }
                cx.notify();
                if should_start_tick {
                    self.ensure_media_note_playback_tick(cx);
                }
                return;
            }

            if let Some(cached) = ws.media_notes.video_cache.get(&cache_key) {
                let dur = cached.duration_sec;
                let audio_opt = cached.audio.clone();
                let rate = ws.media_notes.rate_for(&cache_key);
                let out_id = ws.voice_dsp.selected_output_id.clone();
                ws.media_notes.pending_autoplay_key = None;
                if let Some(pcm) = audio_opt {
                    ws.media_notes.active_video_silent = None;
                    match ws
                        .media_notes
                        .playback
                        .start(cache_key, pcm, rate, out_id.as_deref())
                    {
                        Ok(()) => should_start_tick = true,
                        Err(err) => {
                            self.set_status_banner_with_level(
                                format!("Ошибка воспроизведения кружка: {err}"),
                                ToastLevel::Error,
                                cx,
                            );
                        }
                    }
                } else {
                    ws.media_notes.playback.stop();
                    ws.media_notes.active_video_silent = Some(SilentVideoPlayback {
                        key: cache_key,
                        started_at: Instant::now(),
                        offset_sec: 0.0,
                        duration_sec: dur,
                        rate,
                        paused: false,
                    });
                    should_start_tick = true;
                }
            } else if !ws.media_notes.video_loading.contains(&cache_key) && !att.url.is_empty() {
                ws.media_notes.video_failed.remove(&cache_key);
                ws.media_notes.video_loading.insert(cache_key.clone());
                ws.media_notes.pending_autoplay_key = Some(cache_key.clone());
                let engine = ws.engine.clone();
                let disk_cache = ws.disk_cache.clone();
                let sem = ws.preview_semaphore.clone();
                let tx = cx.global::<TokioBridge>().sender();
                cx.global::<TokioBridge>().spawn(spawn_video_note_load(
                    engine, disk_cache, sem, tx, cache_key, att, meta, true,
                ));
            }
        }
        if should_start_tick {
            self.ensure_media_note_playback_tick(cx);
        }
        cx.notify();
    }

    pub(crate) fn refresh_camera_devices(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if ws.voice_ui.camera_devices_refreshing {
                return;
            }
            ws.voice_ui.camera_devices_refreshing = true;
        } else {
            return;
        }
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = tokio::task::spawn_blocking(list_camera_devices)
                .await
                .map_err(|e| format!("Ошибка потока опроса камер: {e}"))
                .and_then(|inner| inner);
            let _ = tx.send(DesktopCoreEvent::CameraDevicesLoaded(res)).await;
        });
        cx.notify();
    }

    fn apply_settings_tab_refresh_plan(
        &mut self,
        plan: SettingsTabRefreshPlan,
        cx: &mut Context<Self>,
    ) {
        if plan.refresh_audio_devices {
            let voice = self.voice.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let snap = voice.list_audio_devices();
                let _ = tx
                    .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                    .await;
            });
        }
        if plan.refresh_camera_devices {
            self.refresh_camera_devices(cx);
        }
        if plan.load_security_state {
            self.trigger_load_security_state(cx);
        }
        if plan.load_server_health {
            self.trigger_load_server_health(cx);
        }
    }

    pub(crate) fn select_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let plan = if let AppScreen::Workspace(ref mut w) = self.screen {
            let is_admin = w
                .snapshot
                .current_user
                .as_ref()
                .map(|u| is_staff_role(u.role.as_str()))
                .unwrap_or(false);
            let plan = settings_tab_refresh_plan(tab, is_admin);
            w.settings_modal.active_tab = plan.effective_tab;
            w.settings_modal.active_input = None;
            w.settings_modal.active_slider = None;
            w.settings_modal.capturing_ptt_hotkey = false;
            w.settings_modal.ptt_capture_initial_capslock = None;
            plan
        } else {
            return;
        };
        self.apply_settings_tab_refresh_plan(plan, cx);
        cx.notify();
    }

    pub(crate) fn open_settings_modal(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let plan = if let AppScreen::Workspace(ref mut w) = self.screen {
            let cur = w.snapshot.current_user.clone();
            let is_admin = cur
                .as_ref()
                .map(|u| is_staff_role(u.role.as_str()))
                .unwrap_or(false);
            let plan = settings_tab_refresh_plan(tab, is_admin);
            w.settings_modal.open_for(cur.as_ref(), plan.effective_tab);
            plan
        } else {
            return;
        };
        self.apply_settings_tab_refresh_plan(plan, cx);
        cx.notify();
    }

    fn start_video_note_camera_preview(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if let Some(stop_tx) = ws.media_notes.video_record_tick_stop.take() {
            let _ = stop_tx.send(());
        }
        if let Some(old_rec) = ws.media_notes.video_recorder.take() {
            cx.global::<TokioBridge>().spawn(async move {
                let _ = tokio::task::spawn_blocking(move || old_rec.cancel()).await;
            });
        }
        ws.media_notes.set_video_note_preview_frame(None, cx);
        ws.media_notes.video_note_session_gen =
            ws.media_notes.video_note_session_gen.wrapping_add(1);
        let generation = ws.media_notes.video_note_session_gen;
        ws.media_notes.video_note_initializing = true;
        ws.media_notes.video_note_error = None;
        ws.media_notes.last_video_rec_secs = 0.0;

        let selected_cam = ws.voice_dsp.selected_camera_id.clone();
        let selected_mic = ws.voice_dsp.selected_input_id.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                VideoNoteRecorder::start_preview(selected_cam.as_deref(), selected_mic.as_deref())
            })
            .await
            .map_err(|e| format!("Ошибка потока инициализации камеры: {e}"))
            .and_then(|inner| inner);
            let _ = tx
                .send(DesktopCoreEvent::VideoNoteCameraReady { generation, res })
                .await;
        });
    }

    pub(crate) fn open_video_note_modal(&mut self, cx: &mut Context<Self>) {
        {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            if ws.media_notes.voice_recorder.is_some()
                || ws.media_notes.voice_sending
                || ws.media_notes.video_note_sending
            {
                self.set_status_banner_with_level(
                    "Дождитесь завершения текущей записи или отправки медиа",
                    ToastLevel::Warning,
                    cx,
                );
                cx.notify();
                return;
            }
            if ws.media_notes.video_note_modal_open {
                return;
            }
            ws.media_notes.playback.stop();
            ws.media_notes.active_video_silent = None;
            if let Some(stop_tx) = ws.media_notes.playback_tick_stop.take() {
                let _ = stop_tx.send(());
            }
            ws.media_notes.video_note_view_once = false;
            ws.media_notes.video_note_modal_open = true;
        }
        self.start_video_note_camera_preview(cx);
        cx.notify();
    }

    pub(crate) fn retry_video_note_camera(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref ws) = self.screen
            && ws.media_notes.video_note_modal_open
            && !ws.media_notes.video_note_initializing
            && !ws.media_notes.video_note_sending
        {
            self.start_video_note_camera_preview(cx);
            cx.notify();
        }
    }

    pub(crate) fn begin_video_note_recording(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen
            && let Some(ref rec) = ws.media_notes.video_recorder
        {
            rec.begin_recording();
            ws.media_notes.video_note_error = None;
            self.set_status_banner_with_level("Идёт запись видеокружка...", ToastLevel::Info, cx);
            cx.notify();
        }
    }

    pub(crate) fn finish_and_send_video_note(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if let Some(stop_tx) = ws.media_notes.video_record_tick_stop.take() {
            let _ = stop_tx.send(());
        }
        ws.media_notes.video_note_session_gen =
            ws.media_notes.video_note_session_gen.wrapping_add(1);
        ws.media_notes.set_video_note_preview_frame(None, cx);

        let Some(rec) = ws.media_notes.video_recorder.take() else {
            return;
        };
        if !rec.is_recording() {
            cx.global::<TokioBridge>().spawn(async move {
                let _ = tokio::task::spawn_blocking(move || rec.cancel()).await;
            });
            cx.notify();
            return;
        }
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            ws.media_notes.video_note_error =
                Some("Выберите канал или чат перед отправкой кружка".into());
            cx.global::<TokioBridge>().spawn(async move {
                let _ = tokio::task::spawn_blocking(move || rec.cancel()).await;
            });
            cx.notify();
            return;
        };

        ws.media_notes.last_video_rec_secs = rec.elapsed_secs();
        ws.media_notes.video_note_sending = true;
        ws.media_notes.video_note_error = None;
        let video_view_once = std::mem::take(&mut ws.media_notes.video_note_view_once);
        ws.stick_to_bottom = true;
        ws.timeline_scroll.scroll_to_bottom();
        let reply_to = ws.replying_to.take();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.set_status_banner_with_level(
            "Кодирование и отправка видеокружка...",
            ToastLevel::Info,
            cx,
        );
        cx.global::<TokioBridge>().spawn(async move {
            let encoded = tokio::task::spawn_blocking(move || rec.stop_and_encode())
                .await
                .map_err(|e| format!("Ошибка потока кодирования кружка: {e}"))
                .and_then(|inner| inner);
            let res = match encoded {
                Ok((mp4_bytes, dur)) => {
                    let file_name = format!("videonote_{dur}s_{}.mp4", unix_now_ms());
                    engine
                        .send_attachment_message_with_options(
                            &channel_id,
                            String::new(),
                            file_name,
                            "video/mp4".to_string(),
                            mp4_bytes,
                            reply_to,
                            video_view_once,
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(DesktopCoreEvent::VideoNoteSendFinished(res)).await;
        });
        cx.notify();
    }

    pub(crate) fn close_video_note_modal(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            ws.media_notes.video_note_session_gen =
                ws.media_notes.video_note_session_gen.wrapping_add(1);
            if let Some(stop_tx) = ws.media_notes.video_record_tick_stop.take() {
                let _ = stop_tx.send(());
            }
            ws.media_notes.video_note_initializing = false;
            ws.media_notes.video_note_error = None;
            ws.media_notes.video_note_modal_open = false;
            ws.media_notes.video_note_view_once = false;
            ws.media_notes.set_video_note_preview_frame(None, cx);
            if let Some(rec) = ws.media_notes.video_recorder.take() {
                cx.global::<TokioBridge>().spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || rec.cancel()).await;
                });
            }
            cx.notify();
        }
    }

    pub(crate) fn open_view_once_message(
        &mut self,
        channel_id: String,
        message_id: String,
        author_name: String,
        cx: &mut Context<Self>,
    ) {
        self.close_media_picker(cx);
        let (generation, engine) = {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            ws.composer_plus_menu_open = false;
            ws.composer_games_submenu_open = false;
            ws.view_once_viewer_gen = ws.view_once_viewer_gen.wrapping_add(1);
            if let Some(prev) = ws.view_once_viewer.take() {
                prev.drop_gpu_images(cx);
            }
            if ws
                .media_notes
                .playback
                .active_key()
                .is_some_and(|k| k.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
            {
                ws.media_notes.playback.stop();
            }
            if ws
                .media_notes
                .active_video_silent
                .as_ref()
                .is_some_and(|v| v.key.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
            {
                ws.media_notes.active_video_silent = None;
            }
            let generation = ws.view_once_viewer_gen;
            ws.view_once_viewer = Some(ViewOnceViewerState {
                channel_id: channel_id.clone(),
                message_id: message_id.clone(),
                author_name,
                generation,
                status: ViewOnceViewerStatus::Loading,
            });
            (generation, ws.engine.clone())
        };

        let tx = cx.global::<TokioBridge>().sender();
        let msg_id_for_spawn = message_id.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let res = match engine
                .open_and_consume_view_once(&channel_id, &msg_id_for_spawn)
                .await
            {
                Ok(opened) => {
                    tokio::task::spawn_blocking(move || decode_view_once_opened_payload(opened))
                        .await
                        .map_err(|e| (format!("Ошибка декодирования вложения: {e}"), true))
                }
                Err(err) => {
                    let can_retry = !matches!(
                        err,
                        astra_core::error::CoreError::HttpStatus {
                            status: 403 | 404 | 410,
                            ..
                        }
                    );
                    let msg = match &err {
                        astra_core::error::CoreError::Crypto(inner) => inner.clone(),
                        other => other.api_error_message(),
                    };
                    Err((msg, can_retry))
                }
            };
            let _ = tx
                .send(DesktopCoreEvent::ViewOnceOpened {
                    generation,
                    message_id: msg_id_for_spawn,
                    res,
                })
                .await;
        });
        cx.notify();
    }

    pub(crate) fn retry_view_once_viewer(&mut self, cx: &mut Context<Self>) {
        let target = if let AppScreen::Workspace(ref ws) = self.screen
            && let Some(ref v) = ws.view_once_viewer
        {
            Some((
                v.channel_id.clone(),
                v.message_id.clone(),
                v.author_name.clone(),
            ))
        } else {
            None
        };
        if let Some((channel_id, message_id, author_name)) = target {
            self.open_view_once_message(channel_id, message_id, author_name, cx);
        }
    }

    pub(crate) fn close_view_once_viewer(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.view_once_viewer_gen = ws.view_once_viewer_gen.wrapping_add(1);
        if let Some(viewer) = ws.view_once_viewer.take() {
            viewer.drop_gpu_images(cx);
        }
        if ws
            .media_notes
            .playback
            .active_key()
            .is_some_and(|k| k.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
        {
            ws.media_notes.playback.stop();
        }
        if ws
            .media_notes
            .active_video_silent
            .as_ref()
            .is_some_and(|v| v.key.starts_with(VIEW_ONCE_PLAYBACK_KEY_PREFIX))
        {
            ws.media_notes.active_video_silent = None;
        }
        cx.notify();
    }

    pub(crate) fn toggle_view_once_media_playback(&mut self, cx: &mut Context<Self>) {
        let mut should_start_tick = false;
        let mut pb_error: Option<String> = None;
        {
            let AppScreen::Workspace(ref mut ws) = self.screen else {
                return;
            };
            let Some(ref viewer) = ws.view_once_viewer else {
                return;
            };
            let ViewOnceViewerStatus::Ready(ref content) = viewer.status else {
                return;
            };
            let out_id = ws.voice_dsp.selected_output_id.clone();
            match &content.media {
                ViewOnceRevealedMedia::Audio {
                    audio,
                    playback_key,
                } => {
                    if ws.media_notes.playback.active_key() == Some(playback_key.as_str()) {
                        if ws.media_notes.playback.toggle_pause() == Some(true) {
                            should_start_tick = true;
                        }
                    } else {
                        ws.media_notes.active_video_silent = None;
                        match ws.media_notes.playback.start(
                            playback_key.clone(),
                            audio.clone(),
                            1.0,
                            out_id.as_deref(),
                        ) {
                            Ok(()) => should_start_tick = true,
                            Err(err) => pb_error = Some(format!("Ошибка воспроизведения: {err}")),
                        }
                    }
                }
                ViewOnceRevealedMedia::Video {
                    duration_sec,
                    audio,
                    playback_key,
                    ..
                } => {
                    if let Some(pcm) = audio {
                        if ws.media_notes.playback.active_key() == Some(playback_key.as_str()) {
                            if ws.media_notes.playback.toggle_pause() == Some(true) {
                                should_start_tick = true;
                            }
                        } else {
                            ws.media_notes.active_video_silent = None;
                            match ws.media_notes.playback.start(
                                playback_key.clone(),
                                pcm.clone(),
                                1.0,
                                out_id.as_deref(),
                            ) {
                                Ok(()) => should_start_tick = true,
                                Err(err) => {
                                    pb_error = Some(format!("Ошибка воспроизведения: {err}"));
                                }
                            }
                        }
                    } else if let Some(ref mut sv) = ws.media_notes.active_video_silent
                        && sv.key == *playback_key
                    {
                        if sv.paused {
                            if sv.is_finished() || sv.offset_sec + 0.05 >= sv.duration_sec {
                                sv.offset_sec = 0.0;
                            }
                            sv.started_at = Instant::now();
                            sv.paused = false;
                            should_start_tick = true;
                        } else {
                            sv.offset_sec = sv.current_sec();
                            sv.paused = true;
                        }
                    } else {
                        ws.media_notes.playback.stop();
                        ws.media_notes.active_video_silent = Some(SilentVideoPlayback {
                            key: playback_key.clone(),
                            started_at: Instant::now(),
                            offset_sec: 0.0,
                            duration_sec: *duration_sec,
                            rate: 1.0,
                            paused: false,
                        });
                        should_start_tick = true;
                    }
                }
                _ => {}
            }
        }
        if let Some(err) = pb_error {
            self.set_status_banner_with_level(err, ToastLevel::Error, cx);
        }
        if should_start_tick {
            self.ensure_media_note_playback_tick(cx);
        }
        cx.notify();
    }

    fn handle_view_once_opened_event(
        &mut self,
        generation: u64,
        message_id: String,
        res: Result<ViewOnceRevealedContent, (String, bool)>,
        cx: &mut Context<Self>,
    ) {
        enum AutoStart {
            None,
            Audio {
                key: String,
                pcm: Arc<crate::rtc::voice_notes::MediaAudioPcm>,
            },
            SilentVideo {
                key: String,
                duration_sec: f32,
            },
        }
        let mut should_start_tick = false;
        let mut pb_error: Option<String> = None;

        if let AppScreen::Workspace(ref mut ws) = self.screen
            && let Some(ref mut viewer) = ws.view_once_viewer
            && viewer.generation == generation
            && viewer.message_id == message_id
        {
            match res {
                Ok(content) => {
                    let autostart = match &content.media {
                        ViewOnceRevealedMedia::Audio {
                            audio,
                            playback_key,
                        } => AutoStart::Audio {
                            key: playback_key.clone(),
                            pcm: audio.clone(),
                        },
                        ViewOnceRevealedMedia::Video {
                            audio: Some(pcm),
                            playback_key,
                            ..
                        } => AutoStart::Audio {
                            key: playback_key.clone(),
                            pcm: pcm.clone(),
                        },
                        ViewOnceRevealedMedia::Video {
                            duration_sec,
                            audio: None,
                            playback_key,
                            ..
                        } => AutoStart::SilentVideo {
                            key: playback_key.clone(),
                            duration_sec: *duration_sec,
                        },
                        _ => AutoStart::None,
                    };
                    viewer.status = ViewOnceViewerStatus::Ready(content);
                    let out_id = ws.voice_dsp.selected_output_id.clone();
                    match autostart {
                        AutoStart::None => {}
                        AutoStart::Audio { key, pcm } => {
                            ws.media_notes.active_video_silent = None;
                            match ws
                                .media_notes
                                .playback
                                .start(key, pcm, 1.0, out_id.as_deref())
                            {
                                Ok(()) => should_start_tick = true,
                                Err(err) => {
                                    pb_error = Some(format!("Ошибка звука: {err}"));
                                }
                            }
                        }
                        AutoStart::SilentVideo { key, duration_sec } => {
                            ws.media_notes.playback.stop();
                            ws.media_notes.active_video_silent = Some(SilentVideoPlayback {
                                key,
                                started_at: Instant::now(),
                                offset_sec: 0.0,
                                duration_sec,
                                rate: 1.0,
                                paused: false,
                            });
                            should_start_tick = true;
                        }
                    }
                }
                Err((message, can_retry)) => {
                    viewer.status = ViewOnceViewerStatus::Error { message, can_retry };
                }
            }
        } else if let Ok(stale) = res {
            stale.drop_gpu_images(cx);
        }

        if let Some(err) = pb_error {
            self.set_status_banner_with_level(err, ToastLevel::Error, cx);
        }
        if should_start_tick {
            self.ensure_media_note_playback_tick(cx);
        }
    }

    pub(crate) fn pick_and_send_video_note_file(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.media_notes.video_note_picking || ws.media_notes.video_note_sending {
            return;
        }
        ws.media_notes.video_note_picking = true;
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Выбрать .mp4 или .mov для отправки как видеокружок")
                .add_filter("Видеокружок (MP4/MOV)", &["mp4", "mov"])
                .pick_file()
                .await;
            let payload = match picked {
                Some(handle) => {
                    let path = handle.path().to_path_buf();
                    let file_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("videonote.mp4")
                        .to_string();
                    let res = tokio::task::spawn_blocking(move || {
                        let b = read_file_within_limit(&path, MAX_UPLOAD_BYTES, "видеофайл")?;
                        let (_ext, mime) = resolve_picked_video_note_format(&file_name, &b)?;
                        let dur = probe_video_duration_secs(&b, &file_name, Some(mime));
                        Ok((
                            PickedAttachmentFile {
                                file_name,
                                mime_type: mime.to_string(),
                                bytes: b,
                            },
                            dur,
                        ))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Ошибка чтения видеофайла: {e}")));
                    Some(res)
                }
                None => None,
            };
            let _ = tx
                .send(DesktopCoreEvent::VideoNoteFilePicked(payload))
                .await;
        });
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match &mut self.screen {
            AppScreen::RestoringSession => {}
            AppScreen::Login(login) => match login.handle_key_down(event, cx) {
                LoginKeyOutcome::Ignored => {}
                LoginKeyOutcome::Changed => cx.notify(),
                LoginKeyOutcome::SubmitPassword => self.submit_password_login(cx),
                LoginKeyOutcome::SubmitRegister => self.submit_register_account(cx),
                LoginKeyOutcome::SubmitResetPassword => self.submit_reset_password(cx),
            },
            AppScreen::Workspace(ws) => {
                if ws.view_once_viewer.is_some() {
                    match event.keystroke.key.as_str() {
                        "escape" => self.close_view_once_viewer(cx),
                        "space" => self.toggle_view_once_media_playback(cx),
                        _ => {}
                    }
                    return;
                }
                if let Some(ref mut pm) = ws.profile_modal {
                    if event.keystroke.key == "escape" {
                        if pm.zoom_avatar {
                            pm.zoom_avatar = false;
                        } else {
                            ws.profile_modal = None;
                        }
                        cx.notify();
                        return;
                    }
                    return;
                }
                if ws.settings_modal.open {
                    if ws.settings_modal.capturing_ptt_hotkey {
                        if event.keystroke.key == "escape" {
                            ws.settings_modal.capturing_ptt_hotkey = false;
                            ws.settings_modal.ptt_capture_initial_capslock = None;
                            ws.settings_modal.ptt_capture_notice = None;
                            cx.notify();
                            return;
                        }
                        let captured =
                            normalize_ptt_hotkey_label(&event.keystroke.key).or_else(|| {
                                event
                                    .keystroke
                                    .key_char
                                    .as_deref()
                                    .and_then(normalize_ptt_hotkey_label)
                            });
                        if let Some(label) = captured {
                            self.apply_ptt_hotkey(label, cx);
                        } else {
                            ws.settings_modal.ptt_capture_notice = Some((
                                false,
                                format!(
                                    "Клавиша «{}» не поддерживается для PTT",
                                    event.keystroke.key
                                ),
                            ));
                            cx.notify();
                        }
                        return;
                    }
                    if ws.settings_modal.handle_key_down(event, cx) {
                        if ws.settings_modal.apply_pending_glow_hex(&mut ws.appearance) {
                            AstraTheme::apply_appearance(&ws.appearance);
                            let _ = DesktopPrefsStore::save_json(
                                &self.store,
                                KEY_APPEARANCE,
                                &ws.appearance,
                            );
                        }
                        cx.notify();
                    }
                    return;
                }
                if ws.admin_modal.open {
                    if let Some(ref confirm) = ws.admin_modal.confirm_delete_user {
                        let key = event.keystroke.key.as_str();
                        if key == "enter" {
                            if ws.admin_modal.busy_user_id.is_none() {
                                let uid = confirm.user_id.clone();
                                self.trigger_admin_delete_user(uid, cx);
                            }
                            return;
                        }
                        if key == "escape" {
                            if ws.admin_modal.busy_user_id.is_none() {
                                ws.admin_modal.cancel_delete_user();
                                cx.notify();
                            }
                            return;
                        }
                    }
                    if ws.admin_modal.active_tab == AdminTab::Fixes
                        && ws.feedback.active_input.is_some()
                    {
                        if ws.feedback.handle_key_down(event, cx) {
                            cx.notify();
                        }
                        return;
                    }
                    if ws.admin_modal.handle_key_down(event, cx) {
                        cx.notify();
                    }
                    return;
                }
                if ws.media_notes.video_note_modal_open {
                    if event.keystroke.key == "escape" {
                        self.close_video_note_modal(cx);
                    }
                    return;
                }
                if let Some(ref mut poll) = ws.poll_modal {
                    match poll.handle_key_down(event, cx) {
                        PollModalKeyOutcome::Ignored => {}
                        PollModalKeyOutcome::Changed => cx.notify(),
                        PollModalKeyOutcome::Close => {
                            ws.poll_modal = None;
                            cx.notify();
                        }
                        PollModalKeyOutcome::Submit => {
                            self.submit_poll_modal(cx);
                        }
                    }
                    return;
                }
                if ws.confirm_delete_message.is_some() {
                    if event.keystroke.key == "escape" {
                        ws.confirm_delete_message = None;
                        cx.notify();
                    } else if event.keystroke.key == "enter" {
                        self.confirm_delete_message_now(cx);
                    }
                    return;
                }
                if ws.confirm_unencrypted_dm.is_some() {
                    if event.keystroke.key == "escape" {
                        ws.confirm_unencrypted_dm = None;
                        cx.notify();
                    } else if event.keystroke.key == "enter" {
                        self.confirm_unencrypted_dm_send_now(cx);
                    }
                    return;
                }
                if matches!(ws.nav_section, NavSection::Suggestions | NavSection::Fixes) {
                    if ws.feedback.handle_key_down(event, cx) {
                        cx.notify();
                    }
                    return;
                }
                // Cmd/Ctrl+F (also Ctrl+а in Russian layout) toggles message search bar
                if is_ctrl_shortcut(event, "f", 'а') {
                    if ws.search_open {
                        ws.reset_and_close_search();
                    } else {
                        ws.search_open = true;
                    }
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" {
                    if ws.voice_ui.peer_volume_menu.is_some() {
                        ws.voice_ui.peer_volume_menu = None;
                        cx.notify();
                        return;
                    }
                    if ws.media_picker.open {
                        self.close_media_picker(cx);
                        return;
                    }
                    if ws.composer_plus_menu_open {
                        ws.composer_plus_menu_open = false;
                        ws.composer_games_submenu_open = false;
                        cx.notify();
                        return;
                    }
                    if ws.safety_modal.is_some() {
                        ws.safety_modal = None;
                        cx.notify();
                        return;
                    }
                    if ws.search_open {
                        ws.reset_and_close_search();
                        cx.notify();
                        return;
                    }
                    if ws.editing_message.is_some() {
                        self.cancel_edit_message(cx);
                        return;
                    }
                    if ws.replying_to.is_some() {
                        ws.replying_to = None;
                        cx.notify();
                        return;
                    }
                }
                if ws.search_open {
                    if event.keystroke.key == "enter" {
                        self.run_search(true, cx);
                        cx.notify();
                        return;
                    }
                    if edit_text_on_key_down(&mut ws.search_query, event, 120, false, cx) {
                        self.run_search(false, cx);
                        cx.notify();
                    }
                    return;
                }
                if ws.media_picker.open && ws.media_picker.search_focused {
                    match ws.media_picker.tab {
                        MediaPickerTab::Emoji => {
                            if edit_text_on_key_down(
                                &mut ws.media_picker.emoji_query,
                                event,
                                64,
                                false,
                                cx,
                            ) {
                                cx.notify();
                            }
                        }
                        MediaPickerTab::Gif => {
                            if event.keystroke.key == "enter" {
                                let q = ws.media_picker.gif_query.clone();
                                self.trigger_gif_search(q, true, cx);
                            } else if edit_text_on_key_down(
                                &mut ws.media_picker.gif_query,
                                event,
                                80,
                                false,
                                cx,
                            ) {
                                let q = ws.media_picker.gif_query.clone();
                                self.trigger_gif_search(q, false, cx);
                            }
                        }
                        MediaPickerTab::Stickers => {}
                    }
                    return;
                }
                match ws.composer.handle_key_down(event, cx) {
                    ComposerKeyOutcome::Ignored => {}
                    ComposerKeyOutcome::CursorMoved => {
                        self.ensure_composer_blink_loop(cx);
                        cx.notify();
                    }
                    ComposerKeyOutcome::Changed => {
                        if ws.editing_message.is_none()
                            && let Some(ch) = ws.snapshot.active_channel_id.clone()
                        {
                            let eng = ws.engine.clone();
                            cx.global::<TokioBridge>().spawn(async move {
                                eng.send_typing(&ch).await;
                            });
                        }
                        self.ensure_composer_blink_loop(cx);
                        cx.notify();
                    }
                    ComposerKeyOutcome::Submit(text) => {
                        ws.composer.set_text(text);
                        self.submit_workspace_composer(cx);
                    }
                }
            }
        }
    }

    fn render_restoring(&self) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(AstraTheme::bg_abyss_gradient())
            .text_color(AstraTheme::text_primary())
            .child(
                div()
                    .size(px(80.0))
                    .rounded(px(22.0))
                    .bg(AstraTheme::brand_badge_bg())
                    .shadow(AstraTheme::active_tab_glow())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_3xl()
                    .child("✦"),
            )
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .child("Astra Nexus"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(AstraTheme::text_secondary())
                    .child(self.status_banner.clone()),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .bg(AstraTheme::glass_bar_bg())
                    .border_1()
                    .border_color(AstraTheme::glass_bar_contour())
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child(self.transport_badge.clone()),
            )
    }

    fn render_login(&self, login: &LoginScreenState, cx: &mut Context<Self>) -> gpui::Div {
        let transport_color = if self.route_16k_capped {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_e2ee()
        };

        let display_name_display = if login.display_name.is_empty() {
            if login.active_field == LoginField::DisplayName {
                "▌".to_string()
            } else {
                "Как вас будут видеть друзья".to_string()
            }
        } else if login.active_field == LoginField::DisplayName {
            format!("{}▌", login.display_name)
        } else {
            login.display_name.clone()
        };

        let user_display = if login.username.is_empty() {
            if login.active_field == LoginField::Username {
                "▌".to_string()
            } else {
                "Введите логин".to_string()
            }
        } else if login.active_field == LoginField::Username {
            format!("{}▌", login.username)
        } else {
            login.username.clone()
        };

        let pass_display =
            masked_password_display(&login.password, login.active_field == LoginField::Password);

        let totp_display = if login.totp_code.is_empty() {
            if login.active_field == LoginField::Totp {
                "▌".to_string()
            } else {
                "6-значный код или backup-код".to_string()
            }
        } else if login.active_field == LoginField::Totp {
            format!("{}▌", login.totp_code)
        } else {
            login.totp_code.clone()
        };

        let reset_code_display = if login.reset_code.is_empty() {
            if login.active_field == LoginField::ResetCode {
                "▌".to_string()
            } else {
                "Например, A1B2C3D4".to_string()
            }
        } else if login.active_field == LoginField::ResetCode {
            format!("{}▌", login.reset_code)
        } else {
            login.reset_code.clone()
        };

        let new_pass_display = masked_password_display_with_placeholder(
            &login.new_password,
            login.active_field == LoginField::NewPassword,
            "Минимум 6 символов",
        );

        let origin_compact = compact_origin_display(&self.active_origin);

        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .bg(AstraTheme::bg_abyss_gradient())
            .text_color(AstraTheme::text_primary())
            .child(
                div()
                    .w(px(420.0))
                    .p(px(26.0))
                    .rounded(px(24.0))
                    .bg(AstraTheme::glass_modal_bg())
                    .border_1()
                    .border_color(AstraTheme::glass_contour())
                    .shadow(AstraTheme::center_island_shadows())
                    .flex()
                    .flex_col()
                    .gap_4()
                    // Brand header + live 18KB mirror status
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .size(px(44.0))
                                            .flex_shrink_0()
                                            .rounded(px(14.0))
                                            .bg(AstraTheme::brand_badge_bg())
                                            .shadow(AstraTheme::active_tab_glow())
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xl()
                                            .child("✦"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(FontWeight::EXTRA_BOLD)
                                                    .child("Astra Nexus"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .child("E2EE • Anti-TSPU • Liquid Glass"),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("login-probe-18k")
                                    .flex_shrink_0()
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .border_1()
                                    .border_color(transport_color)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(transport_color)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_mirror_probe(cx);
                                    }))
                                    .child(if self.probe_in_flight {
                                        "⏳ 18 КБ..."
                                    } else {
                                        "📡 18 КБ"
                                    }),
                            ),
                    )
                    // Active mirror badge
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded(px(10.0))
                            .bg(AstraTheme::input_recessed())
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .text_xs()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(transport_color)
                                    .child(self.transport_badge.clone()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(AstraTheme::text_muted())
                                    .child(origin_compact),
                            ),
                    )
                    // Tabs: Login | Register | QR Code
                    .child(
                        div()
                            .p_1()
                            .rounded(px(12.0))
                            .bg(AstraTheme::input_recessed())
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .gap_1()
                            .child(
                                div()
                                    .id("tab-login-password")
                                    .flex_1()
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .cursor_pointer()
                                    .bg(if login.tab == LoginTab::Password {
                                        AstraTheme::accent_primary()
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .when(login.tab == LoginTab::Password, |el| {
                                        el.shadow(AstraTheme::active_tab_glow())
                                    })
                                    .when(login.tab != LoginTab::Password, |el| {
                                        el.hover(|s| s.bg(AstraTheme::hover_row()))
                                    })
                                    .flex()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(if login.tab == LoginTab::Password {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if login.tab == LoginTab::Password {
                                        AstraTheme::text_primary()
                                    } else {
                                        AstraTheme::text_secondary()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Login(ref mut l) = this.screen {
                                            l.cancel_qr();
                                            l.tab = LoginTab::Password;
                                            l.error_message = None;
                                            l.info_message = None;
                                            if matches!(
                                                l.active_field,
                                                LoginField::DisplayName
                                                    | LoginField::ResetCode
                                                    | LoginField::NewPassword
                                            ) {
                                                l.active_field = LoginField::Username;
                                            }
                                            cx.notify();
                                        }
                                    }))
                                    .child("🔑 Вход"),
                            )
                            .child(
                                div()
                                    .id("tab-login-register")
                                    .flex_1()
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .cursor_pointer()
                                    .bg(if login.tab == LoginTab::Register {
                                        AstraTheme::accent_primary()
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .when(login.tab == LoginTab::Register, |el| {
                                        el.shadow(AstraTheme::active_tab_glow())
                                    })
                                    .when(login.tab != LoginTab::Register, |el| {
                                        el.hover(|s| s.bg(AstraTheme::hover_row()))
                                    })
                                    .flex()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(if login.tab == LoginTab::Register {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if login.tab == LoginTab::Register {
                                        AstraTheme::text_primary()
                                    } else {
                                        AstraTheme::text_secondary()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Login(ref mut l) = this.screen {
                                            l.cancel_qr();
                                            l.tab = LoginTab::Register;
                                            l.reset_2fa();
                                            l.error_message = None;
                                            l.info_message = None;
                                            l.active_field = if l.display_name.is_empty() {
                                                LoginField::DisplayName
                                            } else {
                                                LoginField::Username
                                            };
                                            cx.notify();
                                        }
                                    }))
                                    .child("✨ Регистрация"),
                            )
                            .child(
                                div()
                                    .id("tab-login-qr")
                                    .flex_1()
                                    .py(px(7.0))
                                    .rounded(px(9.0))
                                    .cursor_pointer()
                                    .bg(if login.tab == LoginTab::QrCode {
                                        AstraTheme::accent_primary()
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .when(login.tab == LoginTab::QrCode, |el| {
                                        el.shadow(AstraTheme::active_tab_glow())
                                    })
                                    .when(login.tab != LoginTab::QrCode, |el| {
                                        el.hover(|s| s.bg(AstraTheme::hover_row()))
                                    })
                                    .flex()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(if login.tab == LoginTab::QrCode {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if login.tab == LoginTab::QrCode {
                                        AstraTheme::text_primary()
                                    } else {
                                        AstraTheme::text_secondary()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Login(ref mut l) = this.screen {
                                            l.tab = LoginTab::QrCode;
                                            l.error_message = None;
                                            l.info_message = None;
                                        }
                                        this.start_qr_login(cx);
                                    }))
                                    .child("📱 QR-код"),
                            ),
                    )
                    // Error / Info notices
                    .when_some(login.error_message.clone(), |el, err| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(10.0))
                                .bg(AstraTheme::danger_soft_bg())
                                .border_1()
                                .border_color(AstraTheme::accent_danger())
                                .text_xs()
                                .text_color(AstraTheme::danger_text())
                                .child(err),
                        )
                    })
                    .when_some(login.info_message.clone(), |el, info| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(10.0))
                                .bg(AstraTheme::emerald_soft_bg())
                                .border_1()
                                .border_color(AstraTheme::accent_e2ee())
                                .text_xs()
                                .text_color(AstraTheme::emerald_text())
                                .child(info),
                        )
                    })
                    // Tab content
                    .child(match login.tab {
                        LoginTab::Password => div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Логин"),
                                    )
                                    .child(
                                        div()
                                            .id("field-username")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Username,
                                            ))
                                            .text_sm()
                                            .text_color(if login.username.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Username;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(user_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Пароль"),
                                    )
                                    .child(
                                        div()
                                            .id("field-password")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Password,
                                            ))
                                            .text_sm()
                                            .text_color(if login.password.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Password;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(pass_display),
                                    ),
                            )
                            .when(login.requires_2fa, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(AstraTheme::emerald_text())
                                                        .child("Код двухфакторной защиты (2FA / backup)"),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-reset-2fa")
                                                        .px_2()
                                                        .py(px(2.0))
                                                        .rounded(px(6.0))
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(AstraTheme::hover_row()))
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::text_secondary())
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if let AppScreen::Login(ref mut l) =
                                                                this.screen
                                                            {
                                                                l.reset_2fa();
                                                                l.error_message = None;
                                                                l.info_message = None;
                                                                l.active_field =
                                                                    LoginField::Password;
                                                                cx.notify();
                                                            }
                                                        }))
                                                        .child("Сбросить"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("field-totp")
                                                .px_3()
                                                .py(px(9.0))
                                                .rounded(px(10.0))
                                                .cursor_text()
                                                .bg(AstraTheme::input_recessed())
                                                .border_1()
                                                .border_color(field_border_color(
                                                    login.active_field == LoginField::Totp,
                                                ))
                                                .text_sm()
                                                .text_color(if login.totp_code.is_empty() {
                                                    AstraTheme::text_muted()
                                                } else {
                                                    AstraTheme::text_primary()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let AppScreen::Login(ref mut l) = this.screen {
                                                        l.active_field = LoginField::Totp;
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(totp_display),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("btn-login-submit")
                                    .py(px(10.0))
                                    .rounded(px(12.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .shadow(AstraTheme::active_tab_glow())
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_password_login(cx);
                                    }))
                                    .child(if login.submitting {
                                        "⏳ Выполняется вход..."
                                    } else if login.requires_2fa {
                                        "Подтвердить 2FA и войти"
                                    } else {
                                        "Войти"
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_muted())
                                            .child("Tab — поле • Enter — вход"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-open-reset-password")
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::accent_primary_light())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.switch_to_reset_password();
                                                    cx.notify();
                                                }
                                            }))
                                            .child("🔑 Восстановление по коду"),
                                    ),
                            ),
                        LoginTab::ResetPassword => div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child("🔑 Восстановление по коду"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-back-to-login")
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.switch_to_password_login();
                                                    cx.notify();
                                                }
                                            }))
                                            .child("← Назад ко входу"),
                                    ),
                            )
                            .child(
                                div()
                                    .p_3()
                                    .rounded(px(10.0))
                                    .bg(AstraTheme::warn_soft_bg())
                                    .border_1()
                                    .border_color(AstraTheme::accent_tspu_warn())
                                    .text_xs()
                                    .text_color(AstraTheme::warn_text())
                                    .child(RESET_PASSWORD_E2EE_WARNING),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Логин"),
                                    )
                                    .child(
                                        div()
                                            .id("field-reset-username")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Username,
                                            ))
                                            .text_sm()
                                            .text_color(if login.username.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Username;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(user_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Одноразовый код сброса"),
                                    )
                                    .child(
                                        div()
                                            .id("field-reset-code")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::ResetCode,
                                            ))
                                            .text_sm()
                                            .text_color(if login.reset_code.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::ResetCode;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(reset_code_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Новый пароль"),
                                    )
                                    .child(
                                        div()
                                            .id("field-reset-new-password")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::NewPassword,
                                            ))
                                            .text_sm()
                                            .text_color(if login.new_password.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::NewPassword;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(new_pass_display),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-reset-password-submit")
                                    .py(px(10.0))
                                    .rounded(px(12.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .shadow(AstraTheme::active_tab_glow())
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_reset_password(cx);
                                    }))
                                    .child(if login.submitting {
                                        "⏳ Сброс пароля..."
                                    } else {
                                        "Сбросить пароль"
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("Tab — переключить поле • Enter — сбросить • Ctrl+V — вставить"),
                            ),
                        LoginTab::Register => div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Выберите аватар"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(6.0))
                                            .children(
                                                REGISTER_AVATAR_CHOICES.iter().enumerate().map(
                                                    |(idx, &em)| {
                                                        let selected =
                                                            login.register_avatar == em;
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "reg-avatar-{idx}"
                                                            )))
                                                            .size(px(36.0))
                                                            .rounded_full()
                                                            .cursor_pointer()
                                                            .bg(if selected {
                                                                AstraTheme::accent_primary()
                                                            } else {
                                                                AstraTheme::input_recessed()
                                                            })
                                                            .when(selected, |el| {
                                                                el.shadow(
                                                                    AstraTheme::active_tab_glow(),
                                                                )
                                                            })
                                                            .when(!selected, |el| {
                                                                el.hover(|s| {
                                                                    s.bg(AstraTheme::pill_hover())
                                                                })
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .text_lg()
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if let AppScreen::Login(
                                                                        ref mut l,
                                                                    ) = this.screen
                                                                    {
                                                                        l.register_avatar =
                                                                            em.to_string();
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                            .child(em)
                                                    },
                                                ),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Отображаемое имя"),
                                    )
                                    .child(
                                        div()
                                            .id("field-display-name")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::DisplayName,
                                            ))
                                            .text_sm()
                                            .text_color(if login.display_name.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::DisplayName;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(display_name_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Имя пользователя (логин)"),
                                    )
                                    .child(
                                        div()
                                            .id("field-reg-username")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Username,
                                            ))
                                            .text_sm()
                                            .text_color(if login.username.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Username;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(user_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Пароль"),
                                    )
                                    .child(
                                        div()
                                            .id("field-reg-password")
                                            .px_3()
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .cursor_text()
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Password,
                                            ))
                                            .text_sm()
                                            .text_color(if login.password.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Password;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(pass_display),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-register-submit")
                                    .py(px(10.0))
                                    .rounded(px(12.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .shadow(AstraTheme::active_tab_glow())
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_register_account(cx);
                                    }))
                                    .child(if login.submitting {
                                        "⏳ Создание аккаунта..."
                                    } else {
                                        "Создать аккаунт"
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("Tab — переключить поле • Enter — создать аккаунт • Ctrl+V — вставить"),
                            ),
                        LoginTab::QrCode => div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .when_some(login.qr_matrix.as_ref(), |el, mat| {
                                el.child(render_qr_matrix_element(mat))
                            })
                            .when(login.qr_matrix.is_none(), |el| {
                                el.child(
                                    div()
                                        .size(px(180.0))
                                        .rounded(px(16.0))
                                        .bg(AstraTheme::input_recessed())
                                        .border_1()
                                        .border_color(AstraTheme::divider())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child(if login.qr_loading {
                                            "⏳ Загрузка QR..."
                                        } else {
                                            "QR не активен"
                                        }),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_secondary())
                                    .child(login.qr_status_text.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("btn-qr-refresh")
                                            .px_3()
                                            .py_2()
                                            .rounded(px(10.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .border_1()
                                            .border_color(AstraTheme::divider())
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.start_qr_login(cx);
                                            }))
                                            .child("🔄 Обновить QR"),
                                    )
                                    .when_some(login.qr_payload.clone(), |el, payload| {
                                        el.child(
                                            div()
                                                .id("btn-qr-copy")
                                                .px_3()
                                                .py_2()
                                                .rounded(px(10.0))
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_primary())
                                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                                .shadow(AstraTheme::active_tab_glow())
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    copy_text_to_clipboard(&payload, cx);
                                                    if let AppScreen::Login(ref mut l) = this.screen {
                                                        l.info_message =
                                                            Some("Код astra-qr:... скопирован в буфер обмена".into());
                                                    }
                                                    cx.notify();
                                                }))
                                                .child("📋 Копировать код"),
                                        )
                                    }),
                            ),
                    }),
            )
    }

    pub(crate) fn handle_glass_cursor_move(
        &mut self,
        ev: &gpui::MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let mut slider_released_outside = false;
        let mut peer_slider_drag_pct: Option<(String, u8)> = None;
        let mut peer_slider_released = false;
        let mut drag_changed = false;
        let mut live_voice_dsp = None;
        if let AppScreen::Workspace(ref mut w) = self.screen {
            if let Some(drag) = w.settings_modal.active_slider
                && w.settings_modal.open
            {
                if ev.pressed_button == Some(MouseButton::Left) {
                    let changed = update_active_slider_from_x(w, f32::from(ev.position.x));
                    drag_changed |= changed;
                    if changed && !slider_is_appearance(drag.id) {
                        live_voice_dsp = Some(w.voice_dsp.to_rtc_dsp_config());
                    }
                } else {
                    slider_released_outside = true;
                }
            }
            if let Some(ref menu) = w.voice_ui.peer_volume_menu
                && menu.dragging_slider
            {
                if ev.pressed_button == Some(MouseButton::Left) {
                    let ratio = ((f32::from(ev.position.x) - menu.track_left_px)
                        / menu.track_width_px.max(1.0))
                    .clamp(0.0, 1.0);
                    let next_pct =
                        crate::ui::settings_modal::slider_ratio_to_i32(ratio, 0, 200) as u8;
                    if w.voice_dsp.peer_volume_pct(&menu.user_id) != next_pct {
                        peer_slider_drag_pct = Some((menu.user_id.clone(), next_pct));
                    }
                } else {
                    peer_slider_released = true;
                }
            }
            if w.composer.dragging {
                if ev.pressed_button == Some(MouseButton::Left) {
                    w.composer.set_cursor_from_window_x(ev.position.x, true);
                    drag_changed = true;
                } else {
                    w.composer.dragging = false;
                    drag_changed = true;
                }
            }
            let pos = ev.position;
            let moved = match w.last_parallax_mouse {
                None => true,
                Some(prev) => {
                    let dx = f32::from(pos.x - prev.x).abs();
                    let dy = f32::from(pos.y - prev.y).abs();
                    dx >= 1.5 || dy >= 1.5
                }
            };
            if moved {
                w.last_parallax_mouse = Some(pos);
            }
            if moved || drag_changed {
                cx.notify();
            }
        }
        if let Some((uid, pct)) = peer_slider_drag_pct {
            self.set_remote_peer_volume_pct(&uid, pct, false, cx);
        }
        if let Some(cfg) = live_voice_dsp {
            self.voice.set_dsp_config(cfg);
        }
        if slider_released_outside {
            finish_active_slider_drag(self, false, cx);
        }
        if peer_slider_released {
            self.finish_peer_volume_slider_drag(false, cx);
        }
    }

    fn render_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let now_ms = unix_now_ms();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return div().id("workspace-parallax-empty");
        };

        // Auto-load older messages with scroll anchoring, jump-to-message, and sticky-bottom
        let scroll_off = ws.timeline_scroll.offset();
        let max_scroll = ws.timeline_scroll.max_offset();
        let active_id_snapshot = ws.snapshot.active_channel_id.clone().unwrap_or_default();
        let active_canon_snapshot = canonicalize_channel_id(&active_id_snapshot);
        let has_more_snapshot = ws.snapshot.has_more_messages(&active_id_snapshot);
        let loading_older_snapshot = ws
            .snapshot
            .loading_older_by_channel
            .contains(&active_id_snapshot);
        let active_msgs_slice = ws.snapshot.active_messages();
        let curr_head_id = active_msgs_slice.first().map(|m| m.id.clone());
        let curr_tail_id = active_msgs_slice.last().map(|m| m.id.clone());
        let curr_msg_count = active_msgs_slice.len();

        ws.timeline_msg_child_indices.clear();
        let base_child_idx = usize::from(has_more_snapshot && !active_id_snapshot.is_empty());
        let mut child_ix = base_child_idx;
        for (idx, msg) in active_msgs_slice.iter().enumerate() {
            let prev_msg = idx.checked_sub(1).and_then(|p| active_msgs_slice.get(p));
            if message_needs_day_divider(prev_msg, msg) {
                child_ix += 1;
            }
            ws.timeline_msg_child_indices
                .insert(msg.id.clone(), child_ix);
            child_ix += 1;
        }

        if active_id_snapshot != ws.last_timeline_channel_id {
            ws.last_timeline_channel_id = active_id_snapshot.clone();
            ws.last_timeline_tail_msg_id = curr_tail_id;
            ws.pagination_anchor = None;
            ws.autoload_rearm_required = false;
            let jump_targets_new_channel = ws
                .pending_scroll_target
                .as_ref()
                .is_some_and(|t| t.channel_id == active_canon_snapshot);
            if jump_targets_new_channel {
                ws.stick_to_bottom = false;
            } else {
                ws.pending_scroll_target = None;
                ws.stick_to_bottom = true;
                if curr_msg_count > 0 {
                    ws.timeline_scroll.scroll_to_bottom();
                }
            }
        } else if curr_tail_id != ws.last_timeline_tail_msg_id {
            ws.last_timeline_tail_msg_id = curr_tail_id;
            if ws.stick_to_bottom
                && ws.pagination_anchor.is_none()
                && ws.pending_scroll_target.is_none()
            {
                ws.timeline_scroll.scroll_to_bottom();
            }
        } else if ws.pagination_anchor.is_none() && ws.pending_scroll_target.is_none() {
            ws.stick_to_bottom =
                is_near_timeline_bottom(f32::from(scroll_off.y), f32::from(max_scroll.y), 64.0);
        }

        if let Some(mut anchor) = ws.pagination_anchor.take()
            && anchor.channel_id == active_id_snapshot
        {
            let mut keep_anchor = false;
            if anchor.wait_for_new_head {
                if curr_head_id != anchor.prev_head_id || curr_msg_count > anchor.prev_msg_count {
                    anchor.wait_for_new_head = false;
                    anchor.stage = 0;
                } else if loading_older_snapshot {
                    anchor.saw_loading = true;
                    keep_anchor = true;
                } else if !anchor.saw_loading
                    && now_ms.saturating_sub(anchor.created_at_ms) <= 10_000
                {
                    keep_anchor = true;
                }
            }
            if !anchor.wait_for_new_head
                && let Some(&target_ix) =
                    ws.timeline_msg_child_indices.get(&anchor.anchor_message_id)
            {
                if anchor.stage == 0 {
                    ws.timeline_scroll
                        .scroll_to_top_of_item(target_ix.saturating_sub(1));
                    anchor.stage = 1;
                    keep_anchor = true;
                    window.request_animation_frame();
                } else {
                    let viewport = ws.timeline_scroll.bounds();
                    if f32::from(viewport.size.height) > 0.0
                        && let Some(bounds) = ws.timeline_scroll.bounds_for_item(target_ix)
                    {
                        let desired_y = compute_anchored_scroll_y(
                            f32::from(viewport.top()),
                            f32::from(bounds.top()),
                            anchor.relative_top_px,
                            f32::from(max_scroll.y),
                        );
                        ws.timeline_scroll
                            .set_offset(gpui::point(px(0.0), px(desired_y)));
                        ws.stick_to_bottom =
                            is_near_timeline_bottom(desired_y, f32::from(max_scroll.y), 64.0);
                        window.request_animation_frame();
                    }
                }
            }
            if keep_anchor {
                ws.pagination_anchor = Some(anchor);
            }
        }

        let mut jump_error_toast: Option<String> = None;
        if let Some(mut target) = ws.pending_scroll_target.take() {
            if target.channel_id != active_canon_snapshot {
                if now_ms.saturating_sub(target.last_page_req_ms) <= 8_000 {
                    ws.pending_scroll_target = Some(target);
                }
            } else if let Some(&target_ix) = ws.timeline_msg_child_indices.get(&target.message_id) {
                if target.stage == 0 {
                    ws.timeline_scroll.scroll_to_item(target_ix);
                    target.stage = 1;
                    ws.pending_scroll_target = Some(target);
                    window.request_animation_frame();
                } else {
                    let viewport = ws.timeline_scroll.bounds();
                    if f32::from(viewport.size.height) > 0.0
                        && let Some(bounds) = ws.timeline_scroll.bounds_for_item(target_ix)
                    {
                        let desired_y = compute_centered_scroll_y(
                            f32::from(viewport.top()),
                            f32::from(viewport.size.height),
                            f32::from(bounds.top()),
                            f32::from(bounds.size.height),
                            f32::from(max_scroll.y),
                            TIMELINE_HEADER_CLEARANCE_PX,
                        );
                        ws.timeline_scroll
                            .set_offset(gpui::point(px(0.0), px(desired_y)));
                        ws.stick_to_bottom =
                            is_near_timeline_bottom(desired_y, f32::from(max_scroll.y), 64.0);
                        window.request_animation_frame();
                    }
                    if target.highlight_on_arrive {
                        ws.highlighted_message_id = Some(target.message_id.clone());
                        ws.highlighted_message_started_at = Some(Instant::now());
                        window.request_animation_frame();
                    }
                }
            } else {
                let mut keep_target = false;
                if target.waiting_for_page {
                    if curr_head_id != target.prev_head_id || curr_msg_count > target.prev_msg_count
                    {
                        target.waiting_for_page = false;
                        target.saw_loading = false;
                    } else if loading_older_snapshot {
                        target.saw_loading = true;
                        keep_target = true;
                    } else if !target.saw_loading
                        && now_ms.saturating_sub(target.last_page_req_ms) <= 6_000
                    {
                        keep_target = true;
                    } else {
                        jump_error_toast = Some(
                            "Не удалось загрузить историю для перехода к сообщению".to_string(),
                        );
                    }
                }
                if !target.waiting_for_page && jump_error_toast.is_none() {
                    if has_more_snapshot
                        && target.pages_loaded < 4
                        && !loading_older_snapshot
                        && curr_msg_count > 0
                        && !active_id_snapshot.is_empty()
                    {
                        target.pages_loaded += 1;
                        target.waiting_for_page = true;
                        target.saw_loading = false;
                        target.last_page_req_ms = now_ms;
                        target.prev_head_id = curr_head_id.clone();
                        target.prev_msg_count = curr_msg_count;
                        keep_target = true;
                        let eng = ws.engine.clone();
                        let ch = active_id_snapshot.clone();
                        cx.global::<TokioBridge>().spawn(async move {
                            let _ = eng.load_older_messages(&ch).await;
                        });
                    } else if loading_older_snapshot
                        || (curr_msg_count == 0
                            && now_ms.saturating_sub(target.last_page_req_ms) <= 2_500)
                    {
                        keep_target = true;
                    } else {
                        jump_error_toast = Some(if !has_more_snapshot {
                            "Целевое сообщение удалено или недоступно".to_string()
                        } else {
                            "Сообщение слишком далеко в истории (загружено 4 страницы)".to_string()
                        });
                    }
                }
                if keep_target {
                    ws.pending_scroll_target = Some(target);
                }
            }
        }

        if ws.pagination_anchor.is_none()
            && ws.pending_scroll_target.is_none()
            && f32::from(scroll_off.y) < -80.0
        {
            ws.autoload_rearm_required = false;
        }

        if should_trigger_autoload_older(&AutoloadGuardParams {
            max_scroll_y: f32::from(max_scroll.y),
            scroll_off_y: f32::from(scroll_off.y),
            now_ms,
            last_autoload_ms: ws.last_scroll_autoload_ms,
            autoload_rearm_required: ws.autoload_rearm_required,
            has_more: has_more_snapshot,
            loading_older: loading_older_snapshot,
            has_messages: curr_msg_count > 0,
            has_active_anchor_or_jump: ws.pagination_anchor.is_some()
                || ws.pending_scroll_target.is_some(),
        }) && !active_id_snapshot.is_empty()
        {
            ws.pagination_anchor = Self::capture_pagination_anchor(ws, &active_id_snapshot, now_ms);
            ws.last_scroll_autoload_ms = now_ms;
            ws.autoload_rearm_required = true;
            ws.stick_to_bottom = false;
            let eng = ws.engine.clone();
            let ch = active_id_snapshot.clone();
            cx.global::<TokioBridge>().spawn(async move {
                let _ = eng.load_older_messages(&ch).await;
            });
        }

        let highlight_intensity = if ws.highlighted_message_id.is_some() {
            if let Some(started_at) = ws.highlighted_message_started_at {
                let intensity = highlight_intensity_at(started_at.elapsed().as_millis() as u64);
                if intensity <= 0.0 {
                    ws.highlighted_message_id = None;
                    ws.highlighted_message_started_at = None;
                    0.0
                } else {
                    window.request_animation_frame();
                    intensity
                }
            } else {
                ws.highlighted_message_started_at = Some(Instant::now());
                window.request_animation_frame();
                1.0
            }
        } else {
            0.0
        };

        let channels = ws.visible_channels();
        let active_id = ws.snapshot.active_channel_id.clone().unwrap_or_default();
        let active_ch = ws.active_channel().cloned();
        let messages: Vec<NexusMessage> = ws.snapshot.active_messages().to_vec();
        let is_dm_active = active_ch.as_ref().is_some_and(NexusChannel::is_dm);
        let dm_peer_user = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_for_channel(&c.id))
            .cloned();
        let dm_peer_id = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_id_for_channel(&c.id));
        let dm_peer_online = dm_peer_id
            .as_deref()
            .is_some_and(|pid| ws.snapshot.is_user_online(pid));
        let dm_e2ee_status = dm_e2ee_peer_key_status(&ws.snapshot, &active_id);
        let dm_peer_has_e2ee = dm_e2ee_status.is_encrypted();
        let unencrypted_dm_banner = if is_dm_active {
            dm_e2ee_status.banner_message()
        } else {
            None
        };
        let unencrypted_dm_confirmed = ws
            .confirmed_unencrypted_dm_channels
            .contains(&canonicalize_channel_id(&active_id));
        let dm_safety_badge = if is_dm_active && dm_peer_has_e2ee {
            let key = DmSafetyCacheKey {
                channel_id: canonicalize_channel_id(&active_id),
                peer_user_id: dm_peer_user
                    .as_ref()
                    .map(|u| u.id.clone())
                    .unwrap_or_default(),
                peer_display_name: dm_peer_user
                    .as_ref()
                    .map(|u| u.effective_display_name().to_string())
                    .unwrap_or_default(),
                peer_public_key: dm_peer_user
                    .as_ref()
                    .and_then(|u| u.e2ee_public_key.as_deref())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            };
            let eng = &ws.engine;
            ws.dm_safety_cache
                .get_or_compute(key, || eng.inspect_dm_safety_info(&active_id))
        } else {
            None
        };
        let me_user_id = ws.snapshot.current_user_id.clone().unwrap_or_default();
        let active_pins: Vec<PinnedMessageRecord> = ws
            .snapshot
            .pinned_messages
            .get(&active_id)
            .cloned()
            .unwrap_or_default();
        let pinned_id_set: HashSet<String> = active_pins.iter().map(|p| p.id.clone()).collect();
        let show_pins_panel = ws.show_pins_panel && !active_pins.is_empty();
        let replying_to = ws.replying_to.clone();
        let editing_message = ws.editing_message.clone();
        let editing_msg_id = editing_message.as_ref().map(|e| e.message_id.clone());
        let is_editing = editing_message.is_some();
        let has_delete_confirm_modal = ws.confirm_delete_message.is_some();
        let has_unencrypted_dm_confirm_modal = ws.confirm_unencrypted_dm.is_some();
        let has_view_once_viewer = ws.view_once_viewer.is_some();
        let search_open = ws.search_open;
        let search_query = ws.search_query.clone();
        let search_all_channels = ws.search_all_channels;
        let search_results = ws.search_results.clone();
        let search_server_loading = ws.search_server_loading;
        let channels_for_search = if search_open {
            ws.snapshot.channels.clone()
        } else {
            Vec::new()
        };
        let search_scoped_e2ee = search_open
            && !search_all_channels
            && is_channel_e2ee(&ws.snapshot, &active_id_snapshot);
        let highlighted_message_id = ws.highlighted_message_id.clone();
        let safety_modal = ws.safety_modal.clone();
        let updater_state = self.updater_state.clone();

        let has_more = ws.snapshot.has_more_messages(&active_id);
        let loading_older = ws.snapshot.loading_older_by_channel.contains(&active_id);
        let typing_names = ws.snapshot.typing_names_for_channel(&active_id, now_ms);
        let server_title = if ws.snapshot.server_name.trim().is_empty() {
            "Astra Nexus".to_string()
        } else {
            ws.snapshot.server_name.clone()
        };
        let current_user_opt = ws.snapshot.current_user.clone();
        let me_role = current_user_opt
            .as_ref()
            .map(|u| u.role.clone())
            .unwrap_or_default();
        let me_is_staff = is_staff_role(&me_role);
        let fb_user_unread = ws.feedback.unread_for_user(&me_user_id);
        let fb_dev_unread = ws.feedback.unread_for_developer();
        let me_display_name = current_user_opt
            .as_ref()
            .map(|u| u.effective_display_name().to_string())
            .unwrap_or_else(|| "Вы".into());
        let me_username = current_user_opt
            .as_ref()
            .map(|u| u.username.clone())
            .unwrap_or_default();
        let me_avatar_raw = current_user_opt
            .as_ref()
            .and_then(|u| {
                u.custom_avatar_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| Some(u.avatar.clone()))
            })
            .unwrap_or_default();
        let avatar_cache_snapshot = ws.avatar_cache.clone();
        let me_cached_avatar = lookup_cached_avatar(
            current_user_opt.as_ref(),
            &me_avatar_raw,
            &avatar_cache_snapshot,
        );
        let dm_peer_cached_avatar = dm_peer_user
            .as_ref()
            .and_then(|u| lookup_cached_avatar(Some(u), &u.avatar, &avatar_cache_snapshot));
        let (rt_connected, _rt_transport) = stabilized_realtime_status(
            ws.snapshot.realtime_connected,
            &ws.snapshot.realtime_transport,
            ws.last_realtime_connected_ms,
            &ws.last_realtime_transport,
            now_ms,
        );
        let nav_section = ws.nav_section;
        let is_feedback_section =
            matches!(nav_section, NavSection::Suggestions | NavSection::Fixes);
        let composer_text = ws.composer.text.clone();
        let composer_cursor = ws.composer.cursor;
        let composer_selection = ws.composer.selection_range();
        let composer_focused = ws.composer.focused;
        let composer_caret_visible = ws.composer.caret_visible();
        let composer_scroll_x = ws.composer.scroll_x.clone();
        let composer_hit_layout = ws.composer.hit_layout.clone();
        let composer_plus_open = ws.composer_plus_menu_open;
        let composer_games_open = ws.composer_games_submenu_open;
        let media_picker_open = ws.media_picker.open;
        let picker_btn_bounds_capture = ws.media_picker.anchor_btn_bounds.clone();
        let plus_btn_bounds_capture = ws.plus_btn_bounds.clone();
        let plus_btn_bounds_snapshot = *ws.plus_btn_bounds.borrow();
        let has_poll_modal = ws.poll_modal.is_some();
        let viewport_width = window.viewport_size().width;
        let viewport_height = window.viewport_size().height;
        let pending_att_info = ws
            .pending_attachment
            .as_ref()
            .map(|f| (f.file_name.clone(), f.bytes.len() as u64));
        let pending_view_once = ws.pending_view_once;
        let uploading_att = ws.uploading_attachment;
        let scroll_handle = ws.timeline_scroll.clone();
        let image_cache_snapshot = ws.image_cache.clone();
        let images_loading_snapshot = ws.images_loading.clone();
        let images_failed_snapshot = ws.images_failed.clone();
        let media_notes_snap = ws.media_notes.snapshot();
        let mut users_snapshot = ws.snapshot.users.clone();
        let online_ids_snapshot = ws.snapshot.online_user_ids.clone();

        // Snapshot voice & call state so closures don't borrow `ws`
        let real_incoming_call = ws.snapshot.incoming_call.clone();
        let real_outgoing_call = ws.snapshot.outgoing_call.clone();
        let real_voice_active = ws.voice_ui.is_active();
        let preview_mode = ws.voice_ui.preview_mode;
        let use_call_preview = preview_mode.is_some()
            && real_incoming_call.is_none()
            && real_outgoing_call.is_none()
            && !real_voice_active;

        let preview_peer_candidate: Option<NexusUser> = if use_call_preview {
            let found = ws
                .snapshot
                .sorted_dm_channels()
                .into_iter()
                .find_map(|ch| ws.snapshot.dm_peer_for_channel(&ch.id).cloned())
                .or_else(|| {
                    ws.snapshot
                        .users
                        .values()
                        .find(|u| u.id != me_user_id && !u.id.is_empty())
                        .cloned()
                })
                .unwrap_or_else(|| NexusUser {
                    id: "usr_preview_peer".into(),
                    username: "oksana70".into(),
                    display_name: "Оксана".into(),
                    avatar: "🦊".into(),
                    ..Default::default()
                });
            users_snapshot
                .entry(found.id.clone())
                .or_insert_with(|| found.clone());
            Some(found)
        } else {
            None
        };

        let incoming_call = if use_call_preview && preview_mode == Some(CallUiPreviewMode::Incoming)
        {
            preview_peer_candidate.as_ref().map(|peer| DmCallBanner {
                call_id: "preview_in_1".into(),
                channel_id: make_dm_channel_id(&me_user_id, &peer.id),
                caller_id: peer.id.clone(),
                caller_name: peer.effective_display_name().to_string(),
                target_user_id: me_user_id.clone(),
                with_video: false,
                started_at: now_ms - 7_000,
                incoming: true,
            })
        } else {
            real_incoming_call
        };

        let outgoing_call = if use_call_preview && preview_mode == Some(CallUiPreviewMode::Outgoing)
        {
            preview_peer_candidate.as_ref().map(|peer| DmCallBanner {
                call_id: "preview_out_1".into(),
                channel_id: make_dm_channel_id(&me_user_id, &peer.id),
                caller_id: me_user_id.clone(),
                caller_name: me_display_name.clone(),
                target_user_id: peer.id.clone(),
                with_video: false,
                started_at: now_ms - 7_000,
                incoming: false,
            })
        } else {
            real_outgoing_call
        };

        let (
            voice_active,
            voice_connection,
            voice_connected_room,
            voice_participants,
            voice_local_speaking,
            voice_ping_ms,
            show_voice_stage,
        ) = if use_call_preview
            && matches!(
                preview_mode,
                Some(CallUiPreviewMode::Active | CallUiPreviewMode::Stage)
            )
            && let Some(ref peer) = preview_peer_candidate
        {
            let dm_room = make_dm_channel_id(&me_user_id, &peer.id);
            (
                true,
                VoiceConnectionState::Connected {
                    room_id: dm_room.clone(),
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    screen_share_on: false,
                    noise_suppression: true,
                    ping_ms: 28,
                },
                Some(dm_room),
                vec![crate::rtc::VoiceParticipantView {
                    identity: peer.id.clone(),
                    display_name: peer.effective_display_name().to_string(),
                    is_speaking: true,
                    is_muted: false,
                    has_video: false,
                    has_screen: false,
                    volume: crate::rtc::audio::volume_pct_to_gain(
                        ws.voice_dsp.peer_volume_pct(&peer.id),
                    ),
                }],
                false,
                28,
                preview_mode == Some(CallUiPreviewMode::Stage),
            )
        } else {
            (
                real_voice_active,
                ws.voice_ui.connection.clone(),
                ws.voice_ui
                    .active_or_failed_room_id()
                    .map(ToOwned::to_owned),
                ws.voice_ui.participants.clone(),
                ws.voice_ui.local_speaking,
                ws.voice_ui.ping_ms,
                ws.voice_ui.show_voice_stage && real_voice_active,
            )
        };

        let voice_can_retry = matches!(voice_connection, VoiceConnectionState::Failed(_))
            && voice_connected_room.is_some();
        let voice_local_muted = matches!(
            voice_connection,
            VoiceConnectionState::Connected { muted: true, .. }
                | VoiceConnectionState::Reconnecting { muted: true, .. }
        );
        let voice_local_deafened = matches!(
            voice_connection,
            VoiceConnectionState::Connected { deafened: true, .. }
                | VoiceConnectionState::Reconnecting { deafened: true, .. }
        );
        let show_audio_picker = ws.voice_ui.show_audio_picker && voice_active;
        let show_screen_picker = ws.voice_ui.show_screen_picker && voice_active;
        let ptt_mode = ws.voice_ui.ptt_mode;
        let ptt_active = ws.voice_ui.ptt_active;
        let ptt_hotkey = ws.voice_dsp.normalized_ptt_hotkey();
        let capture_sources = ws.voice_ui.capture_sources.clone();
        let selected_capture_source_id = ws.voice_ui.selected_capture_source_id.clone();
        let capture_process_audio = ws.voice_ui.capture_process_audio;
        let audio_devices = ws.voice_ui.audio_devices.clone();
        let voice_mic_unavailable_reason = ws.voice_ui.mic_unavailable_reason.clone();
        let mut video_frames: Vec<(String, VideoTrackKind, Arc<gpui::RenderImage>)> = ws
            .voice_ui
            .video_frames
            .iter()
            .map(|((id, kind), frame)| (id.clone(), *kind, frame.clone()))
            .collect();
        video_frames.sort_by(|a, b| {
            let a_key = (
                a.1 != VideoTrackKind::ScreenShare,
                a.0 == me_user_id || a.0 == LOCAL_CAMERA_PREVIEW_IDENTITY,
                a.0.as_str(),
            );
            let b_key = (
                b.1 != VideoTrackKind::ScreenShare,
                b.0 == me_user_id || b.0 == LOCAL_CAMERA_PREVIEW_IDENTITY,
                b.0.as_str(),
            );
            a_key.cmp(&b_key)
        });
        let voice_dm_peer: Option<NexusUser> = voice_connected_room
            .as_deref()
            .filter(|rid| rid.starts_with("dm:"))
            .and_then(|rid| {
                ws.snapshot
                    .dm_peer_for_channel(rid)
                    .cloned()
                    .or_else(|| preview_peer_candidate.clone())
            });
        let voice_room_label = voice_connected_room
            .as_deref()
            .and_then(|rid| {
                ws.snapshot
                    .channels
                    .iter()
                    .find(|c| c.id == rid)
                    .map(|c| c.name.clone())
            })
            .or_else(|| {
                voice_dm_peer
                    .as_ref()
                    .map(|u| u.effective_display_name().to_string())
            })
            .or_else(|| voice_connected_room.clone())
            .unwrap_or_default();

        let ringing_key = incoming_call
            .as_ref()
            .map(|b| format!("in:{}:{}", b.channel_id, b.call_id))
            .or_else(|| {
                outgoing_call
                    .as_ref()
                    .map(|b| format!("out:{}:{}", b.channel_id, b.call_id))
            });
        if ringing_key != ws.voice_ui.ringing_call_key {
            if ringing_key.is_some() {
                if !use_call_preview || ws.voice_ui.ringing_started_at.is_none() {
                    ws.voice_ui.ringing_started_at = Some(Instant::now());
                }
                ws.voice_ui.call_card_minimized = false;
            } else if !use_call_preview {
                ws.voice_ui.ringing_started_at = None;
                ws.voice_ui.call_card_minimized = false;
            }
            ws.voice_ui.ringing_call_key = ringing_key;
        }
        let ringing_elapsed_secs = ws
            .voice_ui
            .ringing_started_at
            .map_or(0, |t| t.elapsed().as_secs());
        let call_connected_elapsed_secs = ws
            .voice_ui
            .connected_at
            .map_or(0, |t| t.elapsed().as_secs());
        let call_card_minimized = ws.voice_ui.call_card_minimized;

        // Compute TopNavBar unread totals across Server vs DirectMessages tabs
        let mut dm_unread_total = 0u32;
        let mut server_unread_total = 0u32;
        for ch in &ws.snapshot.channels {
            let unread = ws.snapshot.unread_counts.get(&ch.id).copied().unwrap_or(0);
            if ch.is_dm() || ch.is_saved() {
                dm_unread_total = dm_unread_total.saturating_add(unread);
            } else {
                server_unread_total = server_unread_total.saturating_add(unread);
            }
        }

        // Partition channels matching Electron Sidebar sections (Text, Voice, Groups, Saved, DMs)
        let mut sidebar_source_channels: Vec<NexusChannel> = match nav_section {
            NavSection::Server | NavSection::Suggestions | NavSection::Fixes => ws
                .snapshot
                .channels
                .iter()
                .filter(|c| !c.is_dm() && !c.is_saved())
                .cloned()
                .collect(),
            NavSection::DirectMessages => ws
                .snapshot
                .channels
                .iter()
                .filter(|c| c.is_saved() || c.is_group())
                .cloned()
                .chain(ws.snapshot.sorted_dm_channels().into_iter().cloned())
                .collect(),
        };
        if sidebar_source_channels.is_empty() {
            sidebar_source_channels = channels;
        }
        let mut text_rows = Vec::new();
        let mut voice_rows = Vec::new();
        let mut group_rows = Vec::new();
        let mut saved_rows = Vec::new();
        let mut dm_rows = Vec::new();
        for channel in sidebar_source_channels {
            let unread = if channel.id == active_id {
                0
            } else {
                ws.snapshot
                    .unread_counts
                    .get(&channel.id)
                    .copied()
                    .unwrap_or(0)
            };
            let is_selected = channel.id == active_id
                || (channel.is_voice()
                    && voice_connected_room.as_deref() == Some(channel.id.as_str()));
            let peer_online = if channel.is_dm() {
                ws.snapshot
                    .dm_peer_id_for_channel(&channel.id)
                    .map(|pid| ws.snapshot.is_user_online(&pid))
            } else {
                None
            };
            let peer_avatar = if channel.is_dm() {
                ws.snapshot.dm_peer_for_channel(&channel.id).map(|u| {
                    let cached = lookup_cached_avatar(Some(u), &u.avatar, &avatar_cache_snapshot);
                    let raw = u
                        .custom_avatar_url
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&u.avatar)
                        .to_string();
                    (u.id.clone(), raw, cached)
                })
            } else {
                None
            };
            let voice_peers = if channel.is_voice() {
                ws.snapshot
                    .voice_states
                    .get(&channel.id)
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let row = SidebarChannelRow {
                channel,
                is_selected,
                unread,
                peer_online,
                peer_avatar,
                voice_peers,
            };
            if row.channel.is_dm() {
                dm_rows.push(row);
            } else if row.channel.is_saved() {
                saved_rows.push(row);
            } else if row.channel.is_group() {
                group_rows.push(row);
            } else if row.channel.is_voice() {
                voice_rows.push(row);
            } else {
                text_rows.push(row);
            }
        }

        // Snapshot deduplicated online members for rightBlock MembersList (Server tab)
        let mut online_members: Vec<NexusUser> = Vec::new();
        let mut seen_member_ids = HashSet::new();
        for uid in &ws.snapshot.online_user_ids {
            if seen_member_ids.insert(uid.clone())
                && let Some(u) = ws.snapshot.users.get(uid)
            {
                online_members.push(u.clone());
            }
        }
        if rt_connected
            && let Some(ref cur) = current_user_opt
            && seen_member_ids.insert(cur.id.clone())
        {
            online_members.push(cur.clone());
        }
        online_members.sort_by(|a, b| {
            a.effective_display_name()
                .to_lowercase()
                .cmp(&b.effective_display_name().to_lowercase())
        });

        let transport_color = if self.route_16k_capped {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_e2ee()
        };

        let now_instant = Instant::now();
        let dt_secs = now_instant
            .saturating_duration_since(ws.wallpaper_anim_last_tick)
            .as_secs_f64()
            .min(0.1);
        ws.wallpaper_anim_last_tick = now_instant;
        let animate_wallpaper = ws.should_animate_wallpaper();
        if animate_wallpaper {
            let speed_mul = f64::from(ws.appearance.wallpaper_speed_pct.min(200)) / 100.0;
            ws.wallpaper_anim_phase_secs =
                (ws.wallpaper_anim_phase_secs + dt_secs * speed_mul) % 36_000.0;
        }
        let animate_call_ui = incoming_call.is_some()
            || outgoing_call.is_some()
            || matches!(
                voice_connection,
                VoiceConnectionState::Connecting { .. } | VoiceConnectionState::Reconnecting { .. }
            )
            || (show_voice_stage
                && ((voice_local_speaking && !voice_local_muted)
                    || voice_participants
                        .iter()
                        .any(|p| p.is_speaking && !p.is_muted)));
        if animate_call_ui {
            ws.voice_ui.call_pulse_phase_secs =
                (ws.voice_ui.call_pulse_phase_secs + dt_secs) % 36_000.0;
        }
        if animate_wallpaper || animate_call_ui {
            window.request_animation_frame();
        }
        let wallpaper_phase_secs = ws.wallpaper_anim_phase_secs as f32;
        let call_pulse_phase_secs = ws.voice_ui.call_pulse_phase_secs;

        let has_profile_modal = ws.profile_modal.is_some();
        let has_settings_modal = ws.settings_modal.open;
        let banner_surface_visible = has_profile_modal
            || (has_settings_modal && ws.settings_modal.active_tab == SettingsTab::Profile);
        if ws.banner_surface_was_visible && !banner_surface_visible {
            ws.drop_animated_banner_gpu_tiles(window, cx);
        }
        ws.banner_surface_was_visible = banner_surface_visible;
        let has_admin_modal = ws.admin_modal.open;
        let peer_volumes_pct_snapshot = ws.voice_dsp.peer_volumes_pct.clone();
        let has_peer_volume_menu = ws.voice_ui.peer_volume_menu.is_some();
        let appearance_snapshot = ws.appearance.clone();
        let has_reply_chip = replying_to.is_some() || is_editing;
        let has_pending_att = pending_att_info.is_some();
        let any_modal_open = has_profile_modal
            || has_settings_modal
            || has_admin_modal
            || media_notes_snap.video_note_modal_open
            || has_poll_modal
            || has_delete_confirm_modal;
        if let Some(toast_msg) = jump_error_toast {
            self.set_status_banner_with_level(toast_msg, ToastLevel::Warning, cx);
        }
        let status_toast_el = self.render_status_toast(cx);
        let (center_toast_el, modal_toast_el) = if any_modal_open {
            (None, status_toast_el)
        } else {
            (status_toast_el, None)
        };
        let toast_bottom_px = if show_voice_stage || is_feedback_section {
            18.0 + if voice_active { 68.0 } else { 0.0 }
        } else {
            76.0 + if voice_active { 68.0 } else { 0.0 }
                + if has_reply_chip || has_pending_att {
                    44.0
                } else {
                    0.0
                }
        };

        div()
            .id("workspace-parallax-root")
            .relative()
            .flex()
            .size_full()
            .bg(AstraTheme::bg_abyss_gradient())
            .p(px(10.0))
            .gap(px(10.0))
            .text_color(AstraTheme::text_primary())
            .on_mouse_move(
                cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let mut changed = false;
                    let mut close_picker = false;
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        if w.composer.focused || w.composer.dragging {
                            w.composer.blur();
                            changed = true;
                        }
                        if w.composer_plus_menu_open || w.composer_games_submenu_open {
                            w.composer_plus_menu_open = false;
                            w.composer_games_submenu_open = false;
                            changed = true;
                        }
                        if w.voice_ui.peer_volume_menu.is_some() {
                            w.voice_ui.peer_volume_menu = None;
                            changed = true;
                        }
                        if w.media_picker.open {
                            close_picker = true;
                        }
                    }
                    if close_picker {
                        this.close_media_picker(cx);
                    } else if changed {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    finish_active_slider_drag(this, false, cx);
                    this.finish_peer_volume_slider_drag(false, cx);
                    if let AppScreen::Workspace(ref mut w) = this.screen
                        && w.composer.dragging
                    {
                        w.composer.dragging = false;
                        cx.notify();
                    }
                }),
            )
            .child(render_wallpaper_layer(
                &appearance_snapshot,
                true,
                wallpaper_phase_secs,
            ))
            // 1. Left Island (Sidebar, r=22px — no Discord server rail!)
            .child(self.render_sidebar_island(
                nav_section,
                &server_title,
                rt_connected,
                transport_color,
                &me_user_id,
                &me_display_name,
                &me_username,
                &me_avatar_raw,
                me_cached_avatar.clone(),
                me_is_staff,
                voice_active,
                &voice_connection,
                &voice_room_label,
                voice_local_muted,
                voice_local_deafened,
                voice_local_speaking,
                &peer_volumes_pct_snapshot,
                &users_snapshot,
                text_rows,
                voice_rows,
                group_rows,
                saved_rows,
                dm_rows,
                cx,
            ))
            // 2. Center Island (Floating TopNavBar capsule + Seamless Chat Header + Timeline + Composer, r=22px)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(400.0))
                    .h_full()
                    .rounded(px(22.0))
                    .shadow(AstraTheme::center_island_shadows())
                    .overflow_hidden()
                    .when(
                        appearance_snapshot.chat_canvas_mode == ChatCanvasMode::Glass,
                        |d| {
                            d.child(AstraTheme::glass_backdrop_layer(
                                gpui::Corners::all(px(22.0)),
                                AstraTheme::chat_canvas_glass_params(),
                            ))
                        },
                    )
                    .when(
                        appearance_snapshot.chat_canvas_mode == ChatCanvasMode::Backdrop,
                        |d| {
                            d.border_1()
                                .border_color(AstraTheme::backdrop_canvas_border())
                                .child(render_wallpaper_layer(
                                    &appearance_snapshot,
                                    false,
                                    wallpaper_phase_secs,
                                ))
                        },
                    )
                    // Feedback / Suggestions / Fixes full-center workspace view
                    .when(is_feedback_section, |el| {
                        let fb_mode = if nav_section == NavSection::Fixes && me_is_staff {
                            FeedbackMode::Developer
                        } else {
                            FeedbackMode::User
                        };
                        if let AppScreen::Workspace(ref ws_ref) = self.screen {
                            el.child(render_feedback_hub(ws_ref, fb_mode, false, cx))
                        } else {
                            el
                        }
                    })
                    // Center panel: either Voice Stage OR Scrollable Chat Timeline
                    .when(!is_feedback_section && show_voice_stage, |el| {
                        el.child(render_voice_stage_view(
                            VoiceStageProps {
                                room_id: voice_connected_room.as_deref(),
                                room_label: &voice_room_label,
                                dm_peer: voice_dm_peer.as_ref(),
                                me_user_id: &me_user_id,
                                me_name: &me_display_name,
                                me_avatar_raw: &me_avatar_raw,
                                me_cached_avatar,
                                users: &users_snapshot,
                                avatar_cache: &avatar_cache_snapshot,
                                connection: &voice_connection,
                                local_speaking: voice_local_speaking,
                                ping_ms: voice_ping_ms,
                                elapsed_secs: call_connected_elapsed_secs,
                                pulse_phase_secs: call_pulse_phase_secs,
                                can_retry: voice_can_retry,
                                participants: &voice_participants,
                                video_frames: &video_frames,
                                mic_unavailable_reason: voice_mic_unavailable_reason.as_deref(),
                            },
                            cx,
                        ))
                    })
                    // Scrollable message timeline (Discord-style borderless grouping + real avatars)
                    .when(!is_feedback_section && !show_voice_stage, |el| {
                        let mut timeline_nodes: Vec<gpui::AnyElement> =
                            Vec::with_capacity(messages.len() + 8);
                        for (idx, msg) in messages.iter().enumerate() {
                            let prev_msg = idx.checked_sub(1).and_then(|p| messages.get(p));
                            let show_day_divider = message_needs_day_divider(prev_msg, msg);
                            if show_day_divider {
                                timeline_nodes.push(
                                    div()
                                        .w_full()
                                        .px_5()
                                        .py(px(10.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(div().flex_1().h(px(1.0)).bg(AstraTheme::divider()))
                                        .child(
                                            div()
                                                .px(px(10.0))
                                                .py(px(2.0))
                                                .rounded_full()
                                                .bg(AstraTheme::glass_side_bg())
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::text_muted())
                                                .child(format_day_divider(msg.timestamp, now_ms)),
                                        )
                                        .child(div().flex_1().h(px(1.0)).bg(AstraTheme::divider()))
                                        .into_any_element(),
                                );
                            }

                            let is_grouped = should_group_message(prev_msg, msg);
                            let delivery_badge = match msg.delivery_state {
                                Some(DeliveryState::Sending) => {
                                    Some(("⏳ отправка", AstraTheme::text_muted()))
                                }
                                Some(DeliveryState::Queued) => {
                                    Some(("📦 в очереди", AstraTheme::warn_text()))
                                }
                                Some(DeliveryState::Failed) => {
                                    Some(("⚠️ ошибка", AstraTheme::danger_text()))
                                }
                                None => None,
                            };
                            let body_text = msg.display_text().to_string();
                            let is_e2ee = msg.is_e2ee();
                            let is_vo = msg.is_view_once();
                            let is_edited = msg.edited_at.is_some();
                            let author_user = users_snapshot.get(&msg.user_id);
                            let author = if !msg.display_name.is_empty() {
                                msg.display_name.clone()
                            } else if let Some(u) = author_user {
                                u.effective_display_name().to_string()
                            } else {
                                msg.user_id.clone()
                            };
                            let effective_avatar_raw = author_user
                                .and_then(|u| {
                                    u.custom_avatar_url
                                        .as_deref()
                                        .filter(|s| !s.trim().is_empty())
                                        .or_else(|| {
                                            (!u.avatar.trim().is_empty()).then_some(u.avatar.as_str())
                                        })
                                })
                                .unwrap_or(msg.avatar.as_str())
                                .to_string();
                            let author_cached_avatar =
                                lookup_cached_avatar(author_user, &msg.avatar, &avatar_cache_snapshot);
                            let effective_role = if !msg.role.trim().is_empty() {
                                msg.role.as_str()
                            } else {
                                author_user.map(|u| u.role.as_str()).unwrap_or("")
                            };
                            let effective_hide_role = msg
                                .hide_role_badge
                                .or_else(|| author_user.and_then(|u| u.hide_role_badge))
                                .unwrap_or(false);
                            let effective_custom_title = msg
                                .custom_title
                                .as_deref()
                                .or_else(|| author_user.and_then(|u| u.custom_title.as_deref()));
                            let effective_custom_title_color =
                                msg.custom_title_color.as_deref().or_else(|| {
                                    author_user.and_then(|u| u.custom_title_color.as_deref())
                                });
                            let target_profile_user = author_user.cloned().unwrap_or_else(|| NexusUser {
                                id: msg.user_id.clone(),
                                username: msg
                                    .username
                                    .clone()
                                    .unwrap_or_else(|| msg.user_id.clone()),
                                display_name: author.clone(),
                                avatar: effective_avatar_raw.clone(),
                                role: effective_role.to_string(),
                                custom_title: effective_custom_title.map(ToOwned::to_owned),
                                custom_title_color: effective_custom_title_color
                                    .map(ToOwned::to_owned),
                                hide_role_badge: Some(effective_hide_role),
                                ..Default::default()
                            });
                            let target_prof_av = target_profile_user.clone();
                            let target_prof_name = target_profile_user;
                            let author_online = online_ids_snapshot.contains(&msg.user_id)
                                || msg.user_id == me_user_id;

                            let msg_attachments = message_attachments_with_meta(msg);
                            let is_highlighted =
                                highlighted_message_id.as_deref() == Some(msg.id.as_str());
                            let is_pinned = pinned_id_set.contains(&msg.id);
                            let msg_id_for_actions = msg.id.clone();
                            let msg_ch_for_actions = msg.channel_id.clone();
                            let msg_ts = msg.timestamp;
                            let reply_info = msg.reply_to.clone();
                            let forwarded_info = msg.forwarded_from.clone();
                            let call_info = msg.call_info.clone();
                            let poll_opt = msg.poll.clone();
                            let game_opt = msg.game.clone();
                            let transcript_opt = msg.transcript.clone();
                            let reactions_map = msg.reactions.clone().unwrap_or_default();
                            let author_for_reply = author.clone();
                            let snippet_for_reply: String = if is_vo {
                                "🔥 Одноразовое сообщение".to_string()
                            } else {
                                body_text.chars().take(90).collect()
                            };

                            let group_key =
                                SharedString::from(format!("msg-grp-{idx}-{}", msg.id));
                            let row_id = SharedString::from(format!("msg-row-{idx}-{}", msg.id));
                            let gutter_ts_id =
                                SharedString::from(format!("msg-ts-{idx}-{}", msg.id));
                            let hover_bar_id =
                                SharedString::from(format!("msg-actions-{idx}-{}", msg.id));
                            let header_ts_text = format_header_timestamp(msg.timestamp, now_ms);
                            let short_hhmm = format_short_hhmm(msg.timestamp);

                            let left_gutter: gpui::AnyElement = if is_grouped {
                                div()
                                    .id(gutter_ts_id)
                                    .w(px(40.0))
                                    .flex_shrink_0()
                                    .pt(px(3.0))
                                    .opacity(0.0)
                                    .group_hover(group_key.clone(), |s| s.opacity(1.0))
                                    .flex()
                                    .justify_center()
                                    .text_size(px(10.0))
                                    .text_color(AstraTheme::text_muted())
                                    .child(short_hhmm)
                                    .into_any_element()
                            } else {
                                div()
                                    .id(SharedString::from(format!("msg-av-{idx}-{}", msg.id)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_user_profile(target_prof_av.clone(), cx);
                                    }))
                                    .child(render_nexus_avatar(
                                        40.0,
                                        &msg.user_id,
                                        &effective_avatar_raw,
                                        &author,
                                        author_cached_avatar,
                                        false,
                                        author_online,
                                        false,
                                    ))
                                    .into_any_element()
                            };

                            let quick_emojis = ["👍", "❤️", "🔥", "😂"];
                            let is_local_outbox =
                                msg.id.starts_with("tmp_") || msg.delivery_state.is_some();
                            let is_failed = msg.delivery_state == Some(DeliveryState::Failed);
                            let is_being_edited =
                                editing_msg_id.as_deref() == Some(msg.id.as_str());
                            let failed_tooltip =
                                format_failed_delivery_tooltip(msg.delivery_error.as_deref());
                            let failed_short =
                                format_failed_delivery_short(msg.delivery_error.as_deref());
                            let is_single_sticker_caption = msg_attachments.len() == 1
                                && msg_attachments.first().is_some_and(|(a, m)| {
                                    is_sticker_filename_caption(&body_text, a, m.as_ref())
                                });
                            let is_body_suppressed = is_vo
                                || should_suppress_structured_body_text(
                                    &body_text,
                                    poll_opt.as_ref(),
                                    game_opt.is_some(),
                                )
                                || is_single_sticker_caption;
                            let is_media_only_sticker = !is_vo
                                && !msg_attachments.is_empty()
                                && msg_attachments.iter().all(|(a, m)| {
                                    is_sticker_attachment(a, m.as_ref())
                                        || is_voice_note_attachment(a, m.as_ref())
                                        || is_video_note_attachment(a, m.as_ref())
                                })
                                && (body_text.trim().is_empty() || is_body_suppressed);
                            let allow_edit = !is_vo
                                && can_edit_workspace_message(
                                    msg,
                                    &me_user_id,
                                    &body_text,
                                    is_body_suppressed || is_media_only_sticker,
                                );
                            let allow_delete = can_delete_workspace_message(msg, &me_user_id);
                            let vo_card_kind =
                                is_vo.then(|| classify_view_once_card(msg, &me_user_id));

                            let reply_msg_id = msg_id_for_actions.clone();
                            let reply_author = author_for_reply.clone();
                            let reply_snippet = snippet_for_reply.clone();
                            let pin_ch = msg_ch_for_actions.clone();
                            let pin_mid = msg_id_for_actions.clone();
                            let pin_author = author_for_reply.clone();
                            let pin_preview = pin_preview_text_for_message(
                                is_dm_active && dm_peer_has_e2ee,
                                is_e2ee,
                                &body_text,
                            );
                            let edit_ch = msg_ch_for_actions.clone();
                            let edit_mid = msg_id_for_actions.clone();
                            let edit_text = body_text.clone();
                            let del_ch = msg_ch_for_actions.clone();
                            let del_mid = msg_id_for_actions.clone();
                            let del_preview = if is_vo {
                                "🔥 Одноразовое сообщение".to_string()
                            } else if is_e2ee {
                                E2EE_PIN_PREVIEW_PLACEHOLDER.to_string()
                            } else if !body_text.trim().is_empty() {
                                truncate_snippet(&body_text, 120)
                            } else {
                                "[вложение]".to_string()
                            };

                            let hover_actions_bar: gpui::AnyElement = if is_local_outbox {
                                div().into_any_element()
                            } else {
                                div()
                                    .id(hover_bar_id)
                                    .flex_shrink_0()
                                    .self_start()
                                    .opacity(0.0)
                                    .group_hover(group_key.clone(), |s| s.opacity(1.0))
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(10.0))
                                    .bg(AstraTheme::glass_modal_bg())
                                    .border_1()
                                    .border_color(AstraTheme::glass_contour())
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .children(quick_emojis.into_iter().enumerate().map(
                                        |(q_idx, emoji)| {
                                            let ch_c = msg_ch_for_actions.clone();
                                            let mid_c = msg_id_for_actions.clone();
                                            let em_str = emoji.to_string();
                                            let next_added = should_add_reaction(
                                                &reactions_map,
                                                emoji,
                                                &me_user_id,
                                            );
                                            let already_reacted = !next_added;
                                            let qid = SharedString::from(format!(
                                                "qreact-{idx}-{}-{q_idx}",
                                                msg_id_for_actions
                                            ));
                                            div()
                                                .id(qid)
                                                .px(px(5.0))
                                                .py(px(2.0))
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .when(already_reacted, |btn| {
                                                    btn.bg(AstraTheme::reaction_mine_bg())
                                                })
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .text_xs()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref w) =
                                                        this.screen
                                                    {
                                                        let eng = w.engine.clone();
                                                        let c = ch_c.clone();
                                                        let m = mid_c.clone();
                                                        let e = em_str.clone();
                                                        cx.global::<TokioBridge>().spawn(
                                                            async move {
                                                                eng.toggle_reaction(
                                                                    &c, &m, &e, next_added,
                                                                )
                                                                .await;
                                                            },
                                                        );
                                                    }
                                                }))
                                                .child(emoji)
                                        },
                                    ))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-reply-{idx}-{}",
                                                reply_msg_id
                                            )))
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(6.0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .tooltip_show_delay(Duration::from_millis(220))
                                            .tooltip(|_, cx| {
                                                cx.new(|_| MessageTooltipView {
                                                    text: "Ответить".into(),
                                                })
                                                .into()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut reset_blink = false;
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    if let Some(ed) = w.editing_message.take() {
                                                        w.composer
                                                            .set_text(ed.saved_draft_before_edit);
                                                    }
                                                    w.replying_to = Some(ReplyToInfo {
                                                        id: Some(reply_msg_id.clone()),
                                                        author_name: reply_author.clone(),
                                                        snippet: reply_snippet.clone(),
                                                    });
                                                    w.composer.focus();
                                                    reset_blink = true;
                                                }
                                                if reset_blink {
                                                    this.ensure_composer_blink_loop(cx);
                                                }
                                                cx.notify();
                                            }))
                                            .child("↩"),
                                    )
                                    .when(!is_vo, |bar| {
                                        bar.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-pin-{idx}-{}",
                                                    pin_mid
                                                )))
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .when(is_pinned, |el| el.bg(AstraTheme::pill_idle()))
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .text_xs()
                                                .text_color(if is_pinned {
                                                    AstraTheme::accent_tspu_warn()
                                                } else {
                                                    AstraTheme::text_secondary()
                                                })
                                                .tooltip_show_delay(Duration::from_millis(220))
                                                .tooltip(move |_, cx| {
                                                    cx.new(|_| MessageTooltipView {
                                                        text: if is_pinned {
                                                            "Открепить".into()
                                                        } else {
                                                            "Закрепить".into()
                                                        },
                                                    })
                                                    .into()
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref w) = this.screen
                                                    {
                                                        let eng = w.engine.clone();
                                                        let c = pin_ch.clone();
                                                        let m = pin_mid.clone();
                                                        let a = pin_author.clone();
                                                        let p = pin_preview.clone();
                                                        let next_pin = !is_pinned;
                                                        cx.global::<TokioBridge>().spawn(
                                                            async move {
                                                                eng.toggle_pin_message(
                                                                    &c, &m, next_pin, a, p, msg_ts,
                                                                )
                                                                .await;
                                                            },
                                                        );
                                                    }
                                                }))
                                                .child("📌"),
                                        )
                                    })
                                    .when(allow_edit, |bar| {
                                        let ch_c = edit_ch.clone();
                                        let mid_c = edit_mid.clone();
                                        let txt_c = edit_text.clone();
                                        bar.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-edit-{idx}-{}",
                                                    edit_mid
                                                )))
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .when(is_being_edited, |el| {
                                                    el.bg(AstraTheme::active_channel_bg())
                                                })
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .text_xs()
                                                .text_color(if is_being_edited {
                                                    AstraTheme::accent_primary_light()
                                                } else {
                                                    AstraTheme::text_secondary()
                                                })
                                                .tooltip_show_delay(Duration::from_millis(220))
                                                .tooltip(|_, cx| {
                                                    cx.new(|_| MessageTooltipView {
                                                        text: "Редактировать".into(),
                                                    })
                                                    .into()
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.begin_edit_message(
                                                        ch_c.clone(),
                                                        mid_c.clone(),
                                                        txt_c.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("✏️"),
                                        )
                                    })
                                    .when(allow_delete, |bar| {
                                        let ch_c = del_ch.clone();
                                        let mid_c = del_mid.clone();
                                        let snip_c = del_preview.clone();
                                        bar.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-del-{idx}-{}",
                                                    del_mid
                                                )))
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(AstraTheme::danger_soft_bg()))
                                                .text_xs()
                                                .text_color(AstraTheme::danger_text())
                                                .tooltip_show_delay(Duration::from_millis(220))
                                                .tooltip(|_, cx| {
                                                    cx.new(|_| MessageTooltipView {
                                                        text: "Удалить сообщение".into(),
                                                    })
                                                    .into()
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.confirm_delete_message = Some(
                                                            DeleteMessageConfirmState {
                                                                channel_id: ch_c.clone(),
                                                                message_id: mid_c.clone(),
                                                                preview_snippet: snip_c.clone(),
                                                                is_e2ee,
                                                            },
                                                        );
                                                        cx.notify();
                                                    }
                                                }))
                                                .child("🗑️"),
                                        )
                                    })
                                    .into_any_element()
                            };

                            let mut sorted_reactions: Vec<(String, Vec<String>)> =
                                reactions_map.into_iter().collect();
                            sorted_reactions.sort_by(|a, b| a.0.cmp(&b.0));

                            let mut main_col = div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .when_some(forwarded_info, |col, fwd| {
                                    let fwd_label = if let Some(ref ch_name) = fwd.channel_name {
                                        format!("↪ Переслано от {} • #{ch_name}", fwd.author_name)
                                    } else {
                                        format!("↪ Переслано от {}", fwd.author_name)
                                    };
                                    col.child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(AstraTheme::text_muted())
                                            .child(fwd_label),
                                    )
                                })
                                .when_some(reply_info, |col, r| {
                                    let reply_target_id =
                                        resolve_reply_target_id(&r, &messages, &msg.id);
                                    let reply_ch = active_id.clone();
                                    let mut card = div()
                                        .id(SharedString::from(format!("reply-quote-{idx}-{}", msg.id)))
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(8.0))
                                        .bg(AstraTheme::reply_card_bg())
                                        .border_l_2()
                                        .border_color(AstraTheme::reply_card_border())
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .min_w_0();
                                    if let Some(target_id) = reply_target_id {
                                        card = card
                                            .cursor_pointer()
                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.jump_to_message(
                                                    reply_ch.clone(),
                                                    target_id.clone(),
                                                    cx,
                                                );
                                            }));
                                    }
                                    col.child(
                                        card.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::accent_primary_light())
                                                .child(format!("↩ {}", r.author_name)),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .truncate()
                                                .text_size(AstraTheme::scaled_px(12.0))
                                                .text_color(AstraTheme::text_secondary())
                                                .child(render_markdown_bold_text(&r.snippet)),
                                        ),
                                    )
                                });

                            if !is_grouped {
                                let mut header_line = div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "msg-author-{idx}-{}",
                                                msg.id
                                            )))
                                            .cursor_pointer()
                                            .hover(|s| s.underline())
                                            .text_size(AstraTheme::scaled_px(14.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if is_staff_role(effective_role) {
                                                AstraTheme::accent_staff()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_user_profile(
                                                    target_prof_name.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(author),
                                    );
                                if let Some(role_badge) = render_role_badge(
                                    effective_role,
                                    effective_hide_role,
                                    RoleBadgeVariant::Bordered,
                                ) {
                                    header_line = header_line.child(role_badge);
                                }
                                if let Some(title_badge) = render_custom_title_badge(
                                    effective_custom_title,
                                    effective_custom_title_color,
                                ) {
                                    header_line = header_line.child(title_badge);
                                }
                                header_line = header_line
                                    .child(
                                        div()
                                            .text_size(AstraTheme::scaled_px(11.0))
                                            .text_color(AstraTheme::text_muted())
                                            .child(header_ts_text),
                                    )
                                    .when(is_e2ee, |el| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(AstraTheme::emerald_soft_bg())
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::emerald_text())
                                                .child("🔒 E2EE"),
                                        )
                                    })
                                    .when(is_vo, |el| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(AstraTheme::warn_soft_bg())
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::accent_view_once())
                                                .child("🔥 View-Once"),
                                        )
                                    })
                                    .when(is_pinned, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(AstraTheme::accent_tspu_warn())
                                                .child("📌"),
                                        )
                                    })
                                    .when(is_edited, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(AstraTheme::text_muted())
                                                .child("(ред.)"),
                                        )
                                    })
                                    .when_some(delivery_badge, |el, (label, color)| {
                                        let err_tip = failed_tooltip.clone();
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "msg-dlv-{idx}-{}",
                                                    msg.id
                                                )))
                                                .text_size(px(10.5))
                                                .text_color(color)
                                                .when(is_failed, |badge| {
                                                    badge
                                                        .cursor_pointer()
                                                        .tooltip_show_delay(Duration::from_millis(
                                                            150,
                                                        ))
                                                        .tooltip(move |_, cx| {
                                                            cx.new(|_| MessageTooltipView {
                                                                text: err_tip.clone().into(),
                                                            })
                                                            .into()
                                                        })
                                                })
                                                .child(label),
                                        )
                                    });
                                main_col = main_col.child(header_line);
                            }

                            if let Some(ci) = call_info {
                                let is_bad_call = matches!(
                                    ci.status.as_str(),
                                    "missed" | "declined" | "rejected"
                                ) || ci.failed_connect == Some(true);
                                let call_icon = if ci.with_video { "📹" } else { "📞" };
                                let call_title = match ci.status.as_str() {
                                    "missed" => "Пропущенный звонок",
                                    "declined" | "rejected" => "Звонок отклонён",
                                    "ended" | "completed" => {
                                        if ci.with_video {
                                            "Видеозвонок завершён"
                                        } else {
                                            "Аудиозвонок завершён"
                                        }
                                    }
                                    _ => {
                                        if ci.with_video {
                                            "Видеозвонок"
                                        } else {
                                            "Аудиозвонок"
                                        }
                                    }
                                };
                                let call_sub = if ci.duration_sec > 0 {
                                    format!(
                                        "Длительность: {:02}:{:02}",
                                        ci.duration_sec / 60,
                                        ci.duration_sec % 60
                                    )
                                } else if ci.failed_connect == Some(true) {
                                    "Не удалось установить соединение".to_string()
                                } else if !ci.caller_name.is_empty() {
                                    format!("Инициатор: {}", ci.caller_name)
                                } else {
                                    "Голосовой вызов DM".to_string()
                                };
                                main_col = main_col.child(
                                    div()
                                        .max_w(px(320.0))
                                        .px_3()
                                        .py(px(8.0))
                                        .rounded(px(12.0))
                                        .bg(AstraTheme::glass_side_bg())
                                        .border_1()
                                        .border_color(if is_bad_call {
                                            AstraTheme::accent_danger()
                                        } else {
                                            AstraTheme::card_border()
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .size(px(32.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(if is_bad_call {
                                                    AstraTheme::danger_soft_bg()
                                                } else {
                                                    AstraTheme::emerald_soft_bg()
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_sm()
                                                .child(call_icon),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    div()
                                                        .text_size(px(13.0))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(if is_bad_call {
                                                            AstraTheme::danger_text()
                                                        } else {
                                                            AstraTheme::text_primary()
                                                        })
                                                        .child(call_title),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child(call_sub),
                                                ),
                                        ),
                                );
                            } else if !body_text.is_empty() && !is_body_suppressed {
                                main_col = main_col.child(
                                    div()
                                        .text_size(AstraTheme::scaled_px(14.5))
                                        .text_color(AstraTheme::text_light())
                                        .child(render_markdown_bold_text(&body_text)),
                                );
                            }

                            if is_grouped && (is_edited || delivery_badge.is_some()) {
                                main_col = main_col.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .when(is_edited, |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(AstraTheme::text_muted())
                                                    .child("(ред.)"),
                                            )
                                        })
                                        .when_some(delivery_badge, |el, (label, color)| {
                                            let err_tip = failed_tooltip.clone();
                                            el.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "msg-dlv-grp-{idx}-{}",
                                                        msg.id
                                                    )))
                                                    .text_size(px(10.0))
                                                    .text_color(color)
                                                    .when(is_failed, |badge| {
                                                        badge
                                                            .cursor_pointer()
                                                            .tooltip_show_delay(
                                                                Duration::from_millis(150),
                                                            )
                                                            .tooltip(move |_, cx| {
                                                                cx.new(|_| MessageTooltipView {
                                                                    text: err_tip.clone().into(),
                                                                })
                                                                .into()
                                                            })
                                                    })
                                                    .child(label),
                                            )
                                        }),
                                );
                            }

                            if let Some(card_kind) = vo_card_kind {
                                main_col = main_col.child(render_view_once_timeline_card(
                                    idx,
                                    msg_ch_for_actions.clone(),
                                    msg_id_for_actions.clone(),
                                    author_for_reply.clone(),
                                    card_kind,
                                    cx,
                                ));
                            }

                            if !is_vo && !msg_attachments.is_empty() {
                                let preview_media_count = msg_attachments
                                    .iter()
                                    .filter(|(att, meta)| {
                                        !is_vo
                                            && !att.url.is_empty()
                                            && !is_video_note_attachment(att, meta.as_ref())
                                            && !is_voice_note_attachment(att, meta.as_ref())
                                            && !is_sticker_attachment(att, meta.as_ref())
                                            && detect_attachment_image_format(att, meta.as_ref())
                                                .is_some()
                                    })
                                    .count();
                                let mut media_preview_nodes: Vec<gpui::AnyElement> = Vec::new();
                                let mut other_att_nodes: Vec<gpui::AnyElement> = Vec::new();

                                for (att_idx, (att, meta)) in
                                    msg_attachments.into_iter().enumerate()
                                {
                                    let cache_key = attachment_cache_key(&msg.id, &att.url);
                                    let cached_img = image_cache_snapshot.get(&cache_key).cloned();
                                    let is_img_loading =
                                        images_loading_snapshot.contains(&cache_key);
                                    let img_fail_error =
                                        images_failed_snapshot.get(&cache_key).cloned();
                                    let display_name = meta
                                        .as_ref()
                                        .map(|m| m.name.clone())
                                        .or_else(|| att.file_name.clone())
                                        .unwrap_or_else(|| "Вложение".into());
                                    let size_str = att.size.map(format_bytes).unwrap_or_default();
                                    let is_enc = meta.is_some() || att.encrypted.unwrap_or(false);
                                    let dl_id = SharedString::from(format!(
                                        "dl-{idx}-{}-{att_idx}",
                                        msg.id
                                    ));
                                    let retry_id = SharedString::from(format!(
                                        "img-retry-{idx}-{}-{att_idx}",
                                        msg.id
                                    ));
                                    let load_id = SharedString::from(format!(
                                        "img-load-{idx}-{}-{att_idx}",
                                        msg.id
                                    ));
                                    let slot_msg_id = if att_idx == 0 {
                                        msg.id.clone()
                                    } else {
                                        format!("{}-a{att_idx}", msg.id)
                                    };
                                    let retry_key = cache_key.clone();
                                    let retry_att = att.clone();
                                    let retry_meta = meta.clone();
                                    let load_key = cache_key.clone();
                                    let load_att = att.clone();
                                    let load_meta = meta.clone();
                                    let is_video_note = !is_vo
                                        && !att.url.is_empty()
                                        && is_video_note_attachment(&att, meta.as_ref());
                                    let is_voice_note = !is_vo
                                        && !is_video_note
                                        && !att.url.is_empty()
                                        && is_voice_note_attachment(&att, meta.as_ref());
                                    let is_sticker_msg = !is_vo
                                        && !is_video_note
                                        && !is_voice_note
                                        && !att.url.is_empty()
                                        && is_sticker_attachment(&att, meta.as_ref());
                                    let detected_img_fmt = if !is_vo
                                        && !is_video_note
                                        && !is_voice_note
                                        && !is_sticker_msg
                                        && !att.url.is_empty()
                                    {
                                        detect_attachment_image_format(&att, meta.as_ref())
                                    } else {
                                        None
                                    };
                                    let is_previewable_media = detected_img_fmt.is_some();
                                    let is_gif_msg = detected_img_fmt.is_some_and(|fmt| {
                                        is_gif_attachment(&att, meta.as_ref(), fmt)
                                    });
                                    let known_dims = meta
                                        .as_ref()
                                        .and_then(|m| m.w)
                                        .or(att.width)
                                        .is_some_and(|w| w > 0)
                                        && meta
                                            .as_ref()
                                            .and_then(|m| m.h)
                                            .or(att.height)
                                            .is_some_and(|h| h > 0);
                                    let (box_w, box_h) = compute_media_preview_box_for_count(
                                        meta.as_ref().and_then(|m| m.w).or(att.width),
                                        meta.as_ref().and_then(|m| m.h).or(att.height),
                                        preview_media_count,
                                    );

                                    if is_video_note {
                                        other_att_nodes.push(
                                            render_video_note_player(
                                                &media_notes_snap,
                                                &cache_key,
                                                idx,
                                                &slot_msg_id,
                                                &att,
                                                meta.as_ref(),
                                                is_enc,
                                                cx,
                                            )
                                            .into_any_element(),
                                        );
                                    } else if is_voice_note {
                                        let tr_slice = if att_idx == 0 {
                                            transcript_opt.as_deref()
                                        } else {
                                            None
                                        };
                                        other_att_nodes.push(
                                            render_voice_note_player(
                                                &media_notes_snap,
                                                &cache_key,
                                                idx,
                                                &slot_msg_id,
                                                &att,
                                                meta.as_ref(),
                                                tr_slice,
                                                is_enc,
                                                cx,
                                            )
                                            .into_any_element(),
                                        );
                                    } else if is_sticker_msg {
                                        let sticker_slot: gpui::AnyElement =
                                            if let Some(render_img) = cached_img {
                                                let img_id = SharedString::from(format!(
                                                    "chat-sticker-{}-{att_idx}-{}",
                                                    msg.id, render_img.id.0
                                                ));
                                                img(ImageSource::Render(render_img))
                                                    .id(img_id)
                                                    .size(px(156.0))
                                                    .object_fit(ObjectFit::Contain)
                                                    .into_any_element()
                                            } else if is_img_loading {
                                                div()
                                                    .size(px(156.0))
                                                    .rounded(px(18.0))
                                                    .bg(rgba(0xffffff08))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_muted())
                                                    .child("⏳ Стикер...")
                                                    .into_any_element()
                                            } else if let Some(err_msg) = img_fail_error {
                                                div()
                                                    .size(px(156.0))
                                                    .p_2()
                                                    .rounded(px(18.0))
                                                    .bg(AstraTheme::danger_soft_bg())
                                                    .flex()
                                                    .flex_col()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(AstraTheme::danger_text())
                                                            .child("⚠️ Ошибка стикера"),
                                                    )
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .truncate()
                                                            .text_size(px(10.0))
                                                            .text_color(AstraTheme::text_muted())
                                                            .child(err_msg),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(retry_id)
                                                            .px_3()
                                                            .py(px(4.0))
                                                            .rounded(px(8.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::pill_idle())
                                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.retry_image_preview(
                                                                        retry_key.clone(),
                                                                        retry_att.clone(),
                                                                        retry_meta.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("↻ Повторить"),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .id(load_id)
                                                    .size(px(156.0))
                                                    .rounded(px(18.0))
                                                    .cursor_pointer()
                                                    .bg(rgba(0xffffff08))
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.retry_image_preview(
                                                            load_key.clone(),
                                                            load_att.clone(),
                                                            load_meta.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child("✨ Загрузить стикер")
                                                    .into_any_element()
                                            };
                                        other_att_nodes.push(
                                            div()
                                                .relative()
                                                .size(px(156.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(sticker_slot)
                                                .when(is_enc, |card| {
                                                    card.child(
                                                        div()
                                                            .absolute()
                                                            .top(px(4.0))
                                                            .left(px(4.0))
                                                            .px(px(6.0))
                                                            .py(px(2.0))
                                                            .rounded_full()
                                                            .bg(rgba(0x0b0916b8))
                                                            .text_size(px(10.0))
                                                            .text_color(AstraTheme::emerald_text())
                                                            .child("🔐"),
                                                    )
                                                })
                                                .into_any_element(),
                                        );
                                    } else if is_previewable_media {
                                        let media_group = SharedString::from(format!(
                                            "media-grp-{idx}-{}-{att_idx}",
                                            msg.id
                                        ));
                                        let dl_att = att.clone();
                                        let dl_meta = meta.clone();
                                        let slot: gpui::AnyElement =
                                            if let Some(render_img) = cached_img {
                                                let img_id = SharedString::from(format!(
                                                    "chat-media-{}-{att_idx}-{}",
                                                    msg.id, render_img.id.0
                                                ));
                                                img(ImageSource::Render(render_img))
                                                    .id(img_id)
                                                    .w(px(box_w))
                                                    .h(px(box_h))
                                                    .object_fit(if known_dims {
                                                        ObjectFit::Cover
                                                    } else {
                                                        ObjectFit::Contain
                                                    })
                                                    .rounded(px(14.0))
                                                    .into_any_element()
                                            } else if is_img_loading {
                                                div()
                                                    .w(px(box_w))
                                                    .h(px(box_h))
                                                    .rounded(px(14.0))
                                                    .bg(AstraTheme::input_recessed())
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_muted())
                                                    .child(if is_gif_msg {
                                                        "⏳ Загрузка GIF..."
                                                    } else {
                                                        "⏳ Загрузка фото..."
                                                    })
                                                    .into_any_element()
                                            } else if let Some(err_msg) = img_fail_error {
                                                div()
                                                    .w(px(box_w))
                                                    .h(px(box_h))
                                                    .p_3()
                                                    .rounded(px(14.0))
                                                    .bg(AstraTheme::danger_soft_bg())
                                                    .flex()
                                                    .flex_col()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(AstraTheme::danger_text())
                                                            .child(if is_gif_msg {
                                                                "⚠️ Не удалось загрузить GIF"
                                                            } else {
                                                                "⚠️ Превью не загрузилось"
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .max_w_full()
                                                            .truncate()
                                                            .text_size(px(10.5))
                                                            .text_color(
                                                                AstraTheme::text_secondary(),
                                                            )
                                                            .child(err_msg),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(retry_id)
                                                            .px_3()
                                                            .py(px(4.0))
                                                            .rounded(px(8.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::pill_idle())
                                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.retry_image_preview(
                                                                        retry_key.clone(),
                                                                        retry_att.clone(),
                                                                        retry_meta.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("↻ Повторить"),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .id(load_id)
                                                    .w(px(box_w))
                                                    .h(px(box_h))
                                                    .rounded(px(14.0))
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::input_recessed())
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.retry_image_preview(
                                                            load_key.clone(),
                                                            load_att.clone(),
                                                            load_meta.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(if is_gif_msg {
                                                        "▶ Загрузить GIF"
                                                    } else {
                                                        "🖼️ Загрузить превью"
                                                    })
                                                    .into_any_element()
                                            };

                                        media_preview_nodes.push(
                                            div()
                                                .relative()
                                                .group(media_group.clone())
                                                .w(px(box_w))
                                                .h(px(box_h))
                                                .rounded(px(14.0))
                                                .overflow_hidden()
                                                .bg(AstraTheme::input_recessed())
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(slot)
                                                .when(is_enc, |card| {
                                                    card.child(
                                                        div()
                                                            .absolute()
                                                            .top(px(8.0))
                                                            .left(px(8.0))
                                                            .px(px(6.0))
                                                            .py(px(2.0))
                                                            .rounded_full()
                                                            .bg(rgba(0x0b0916b8))
                                                            .text_size(px(10.0))
                                                            .text_color(AstraTheme::emerald_text())
                                                            .child("🔐"),
                                                    )
                                                })
                                                .when(!att.url.is_empty() && !is_gif_msg, |card| {
                                                    card.child(
                                                        div()
                                                            .id(dl_id)
                                                            .absolute()
                                                            .top(px(8.0))
                                                            .right(px(8.0))
                                                            .size(px(28.0))
                                                            .rounded_full()
                                                            .cursor_pointer()
                                                            .bg(rgba(0x0b0916b8))
                                                            .border_1()
                                                            .border_color(rgba(0xffffff2e))
                                                            .hover(|s| {
                                                                s.bg(AstraTheme::accent_primary())
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .text_xs()
                                                            .text_color(AstraTheme::text_primary())
                                                            .opacity(0.0)
                                                            .group_hover(media_group, |s| {
                                                                s.opacity(1.0)
                                                            })
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.trigger_download_attachment(
                                                                        dl_att.clone(),
                                                                        dl_meta.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("⬇"),
                                                    )
                                                })
                                                .into_any_element(),
                                        );
                                    } else {
                                        other_att_nodes.push(
                                            div()
                                                .max_w(px(364.0))
                                                .p(px(8.0))
                                                .rounded(px(12.0))
                                                .bg(AstraTheme::glass_side_bg())
                                                .border_1()
                                                .border_color(AstraTheme::card_border())
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(5.0))
                                                        .text_xs()
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child(div().flex_shrink_0().child(
                                                            if is_enc { "🔐" } else { "📎" },
                                                        ))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .truncate()
                                                                .child(display_name),
                                                        )
                                                        .when(!size_str.is_empty(), |x| {
                                                            x.child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .text_color(
                                                                        AstraTheme::text_muted(),
                                                                    )
                                                                    .child(format!("({size_str})")),
                                                            )
                                                        }),
                                                )
                                                .when(!att.url.is_empty() && !is_vo, |row| {
                                                    row.child(
                                                        div()
                                                            .id(dl_id)
                                                            .flex_shrink_0()
                                                            .px_2()
                                                            .py(px(3.0))
                                                            .rounded(px(7.0))
                                                            .cursor_pointer()
                                                            .bg(AstraTheme::pill_idle())
                                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.trigger_download_attachment(
                                                                        att.clone(),
                                                                        meta.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("⬇ Скачать"),
                                                    )
                                                })
                                                .into_any_element(),
                                        );
                                    }
                                }

                                if media_preview_nodes.len() == 1 {
                                    if let Some(single_media) = media_preview_nodes.pop() {
                                        main_col = main_col.child(single_media);
                                    }
                                } else if !media_preview_nodes.is_empty() {
                                    main_col = main_col.child(
                                        div()
                                            .max_w(px(460.0))
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(8.0))
                                            .children(media_preview_nodes),
                                    );
                                }
                                for other_node in other_att_nodes {
                                    main_col = main_col.child(other_node);
                                }
                            }

                            if let Some(poll) = poll_opt {
                                let allow_close_poll = can_close_poll(
                                    &poll,
                                    &msg.user_id,
                                    &me_user_id,
                                    &me_role,
                                );
                                main_col = main_col.child(self.render_poll_card(
                                    PollCardProps {
                                        channel_id: &msg_ch_for_actions,
                                        message_id: &msg_id_for_actions,
                                        poll: &poll,
                                        me_user_id: &me_user_id,
                                        can_close: allow_close_poll,
                                    },
                                    cx,
                                ));
                            }

                            if let Some(game) = game_opt
                                && (game.kind.eq_ignore_ascii_case("ttt")
                                    || (game.kind.is_empty() && game.board.len() == 9))
                            {
                                main_col = main_col.child(render_tic_tac_toe_card(
                                    &msg_ch_for_actions,
                                    &msg_id_for_actions,
                                    &game,
                                    &me_user_id,
                                    cx,
                                ));
                            }

                            if !sorted_reactions.is_empty() {
                                main_col = main_col.child(
                                    div()
                                        .pt(px(2.0))
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(5.0))
                                        .children(sorted_reactions.into_iter().enumerate().map(
                                            |(r_idx, (emoji, users))| {
                                                let reacted_by_me =
                                                    users.iter().any(|u| u == &me_user_id);
                                                let count = users.len();
                                                let ch_c = msg_ch_for_actions.clone();
                                                let mid_c = msg_id_for_actions.clone();
                                                let em_c = emoji.clone();
                                                let chip_id = SharedString::from(format!(
                                                    "react-{idx}-{}-{r_idx}",
                                                    msg_id_for_actions
                                                ));
                                                div()
                                                    .id(chip_id)
                                                    .h(px(24.0))
                                                    .px_2()
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(if reacted_by_me {
                                                        AstraTheme::reaction_mine_bg()
                                                    } else {
                                                        AstraTheme::reaction_bg()
                                                    })
                                                    .border_1()
                                                    .border_color(if reacted_by_me {
                                                        AstraTheme::reaction_mine_border()
                                                    } else {
                                                        AstraTheme::reaction_border()
                                                    })
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .flex()
                                                    .items_center()
                                                    .text_size(px(12.0))
                                                    .text_color(if reacted_by_me {
                                                        AstraTheme::reaction_mine_text()
                                                    } else {
                                                        AstraTheme::text_light()
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let AppScreen::Workspace(ref w) =
                                                            this.screen
                                                        {
                                                            let eng = w.engine.clone();
                                                            let c = ch_c.clone();
                                                            let m = mid_c.clone();
                                                            let e = em_c.clone();
                                                            let add = !reacted_by_me;
                                                            cx.global::<TokioBridge>().spawn(
                                                                async move {
                                                                    eng.toggle_reaction(
                                                                        &c, &m, &e, add,
                                                                    )
                                                                    .await;
                                                                },
                                                            );
                                                        }
                                                    }))
                                                    .child(format!("{emoji} {count}"))
                                            },
                                        )),
                                );
                            }

                            if is_failed {
                                let err_tip = failed_tooltip.clone();
                                let retry_ch = msg_ch_for_actions.clone();
                                let retry_mid = msg_id_for_actions.clone();
                                let rm_ch = msg_ch_for_actions.clone();
                                let rm_mid = msg_id_for_actions.clone();
                                main_col = main_col.child(
                                    div()
                                        .mt(px(4.0))
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "fail-err-pill-{idx}-{}",
                                                    msg.id
                                                )))
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::danger_soft_bg())
                                                .border_1()
                                                .border_color(rgba(0xef444466))
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::danger_text())
                                                .tooltip_show_delay(Duration::from_millis(150))
                                                .tooltip(move |_, cx| {
                                                    cx.new(|_| MessageTooltipView {
                                                        text: err_tip.clone().into(),
                                                    })
                                                    .into()
                                                })
                                                .child(format!("⚠️ {failed_short}")),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-retry-failed-{idx}-{}",
                                                    msg.id
                                                )))
                                                .px(px(9.0))
                                                .py(px(2.0))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(rgba(0x7c3aed59))
                                                .hover(|s| s.bg(rgba(0x7c3aed8c)))
                                                .border_1()
                                                .border_color(rgba(0x7c3aed8c))
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.retry_failed_message(
                                                        retry_ch.clone(),
                                                        retry_mid.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("↻ Повторить"),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-del-failed-{idx}-{}",
                                                    msg.id
                                                )))
                                                .px(px(9.0))
                                                .py(px(2.0))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::danger_soft_bg())
                                                .hover(|s| s.bg(rgba(0xef44444d)))
                                                .border_1()
                                                .border_color(rgba(0xef444466))
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::danger_text())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_failed_message(
                                                        rm_ch.clone(),
                                                        rm_mid.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("🗑️ Удалить"),
                                        ),
                                );
                            }

                            let mut row_div = div()
                                .id(row_id)
                                .group(group_key)
                                .w_full()
                                .px_5()
                                .py(px(if is_grouped { 2.5 } else { 4.5 }))
                                .when(!is_grouped && idx > 0, |r| r.mt(px(10.0)))
                                .hover(|s| s.bg(AstraTheme::hover_message()))
                                .flex()
                                .items_start()
                                .gap(px(14.0));

                            if is_being_edited {
                                row_div = row_div
                                    .bg(AstraTheme::highlight_msg_bg())
                                    .border_l_2()
                                    .border_color(AstraTheme::highlight_msg_border());
                            } else if is_highlighted && highlight_intensity > 0.0 {
                                let mut hl_bg = AstraTheme::highlight_msg_bg();
                                hl_bg.a *= highlight_intensity;
                                let mut hl_border = AstraTheme::highlight_msg_border();
                                hl_border.a *= highlight_intensity;
                                row_div = row_div
                                    .bg(hl_bg)
                                    .border_l_2()
                                    .border_color(hl_border);
                            }

                            timeline_nodes.push(
                                row_div
                                    .child(left_gutter)
                                    .child(main_col)
                                    .child(hover_actions_bar)
                                    .into_any_element(),
                            );
                        }

                        if active_ch.is_none() {
                            timeline_nodes.push(
                                div()
                                    .flex_1()
                                    .min_h(px(260.0))
                                    .px_6()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(26.0))
                                            .text_color(AstraTheme::text_muted())
                                            .child("💬"),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child(
                                                "Выберите канал или диалог слева, чтобы открыть переписку",
                                            ),
                                    )
                                    .into_any_element(),
                            );
                        }

                        el.child(
                            div()
                                .id("message-timeline-scroll")
                                .track_scroll(&scroll_handle)
                                .flex_1()
                                .overflow_y_scroll()
                                .pt(px(114.0))
                                .pb_3()
                                .flex()
                                .flex_col()
                                .when(has_more && !active_id.is_empty(), |el| {
                                    let target_ch = active_id.clone();
                                    el.child(
                                        div()
                                            .pb_3()
                                            .flex()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .id("btn-load-older")
                                                    .px_3()
                                                    .py_1()
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::pill_idle())
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .border_1()
                                                    .border_color(AstraTheme::glass_contour())
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_load_older_messages(
                                                            target_ch.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(if loading_older {
                                                        "⏳ Загрузка истории..."
                                                    } else {
                                                        "↑ Загрузить ранние сообщения"
                                                    }),
                                            ),
                                    )
                                })
                                .children(timeline_nodes),
                        )
                    })
                    // Editing or Reply preview chip right above composer
                    .when(!is_feedback_section && !show_voice_stage, |el| {
                        let edit_banner_el = el.when_some(editing_message, |el, ed| {
                            let orig_snip = truncate_snippet(&ed.original_text, 90);
                            el.child(
                                div()
                                    .mx_4()
                                    .mb_1()
                                    .px_3()
                                    .py(px(7.0))
                                    .rounded(px(12.0))
                                    .bg(AstraTheme::glass_bar_bg())
                                    .border_1()
                                    .border_color(AstraTheme::accent_primary())
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(3.0))
                                                    .h(px(18.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(AstraTheme::accent_primary()),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::accent_primary_light())
                                                    .child("✏️ Редактирование сообщения:"),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .child(orig_snip),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("btn-cancel-edit")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::danger_soft_bg())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_edit_message(cx);
                                            }))
                                            .child("✕ Отменить (Esc)"),
                                    ),
                            )
                        });
                        edit_banner_el.when(!is_editing, |el| {
                            el.when_some(replying_to, |el, r| {
                            el.child(
                                div()
                                    .mx_4()
                                    .mb_1()
                                    .px_3()
                                    .py(px(7.0))
                                    .rounded(px(12.0))
                                    .bg(AstraTheme::glass_bar_bg())
                                    .border_1()
                                    .border_color(AstraTheme::glass_bar_contour())
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(3.0))
                                                    .h(px(16.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(AstraTheme::accent_primary()),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_secondary())
                                                    .child(render_markdown_bold_text(&format!(
                                                        "↩ Ответ для {}: {}",
                                                        r.author_name, r.snippet
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("btn-cancel-reply")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::danger_soft_bg())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    w.replying_to = None;
                                                    cx.notify();
                                                }
                                            }))
                                            .child("✕ Отменить"),
                                    ),
                            )
                            })
                        })
                    })
                    // Live typing indicator bar
                    .when(!is_feedback_section && !show_voice_stage && !typing_names.is_empty(), |el| {
                        let text = if typing_names.len() == 1 {
                            format!("{} печатает...", typing_names[0])
                        } else {
                            format!("{} печатают...", typing_names.join(", "))
                        };
                        el.child(
                            div()
                                .px_5()
                                .py_1()
                                .text_xs()
                                .text_color(AstraTheme::accent_primary_light())
                                .child(text),
                        )
                    })
                    // Unencrypted DM warning banner above composer
                    .when(!is_feedback_section && !show_voice_stage, |el| {
                        el.when_some(unencrypted_dm_banner, |el, msg| {
                            el.child(render_unencrypted_dm_banner(msg, unencrypted_dm_confirmed))
                        })
                    })
                    // Pending attachment preview chip
                    .when(!is_feedback_section && !show_voice_stage, |el| {
                        el.when_some(pending_att_info.clone(), |el, (fname, fsize)| {
                            el.child(
                                div()
                                    .mx_4()
                                    .mb_1()
                                    .px_3()
                                    .py(px(7.0))
                                    .rounded(px(12.0))
                                    .bg(AstraTheme::glass_bar_bg())
                                    .border_1()
                                    .border_color(if pending_view_once {
                                        rgba(0xf9731680)
                                    } else {
                                        AstraTheme::glass_bar_contour()
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_xs()
                                            .text_color(AstraTheme::text_primary())
                                            .child(format!(
                                                "{}Файл: {fname} ({})",
                                                if pending_view_once { "🔥 " } else { "" },
                                                format_bytes(fsize)
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("btn-toggle-pending-view-once")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(if pending_view_once {
                                                rgba(0xf9731638)
                                            } else {
                                                AstraTheme::pill_idle()
                                            })
                                            .border_1()
                                            .border_color(if pending_view_once {
                                                AstraTheme::accent_view_once()
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if pending_view_once {
                                                rgba(0xfed7aaff)
                                            } else {
                                                AstraTheme::text_secondary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    w.pending_view_once = !w.pending_view_once;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(if pending_view_once {
                                                "🔥 Одноразовое"
                                            } else {
                                                "🔥 1×"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("btn-clear-pending-att")
                                            .flex_shrink_0()
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::danger_soft_bg())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    w.pending_attachment = None;
                                                    w.pending_view_once = false;
                                                    cx.notify();
                                                }
                                            }))
                                            .child("✕ Отменить"),
                                    ),
                            )
                        })
                    })
                    // Floating barsAndInput Composer capsule (r=22px, DESIGN_SPEC.md)
                    .when(!is_feedback_section && !show_voice_stage, |el| {
                        el.child(div().px_4().pb_3().pt_1().child(
                            if let Some(ref rec_snap) = media_notes_snap.recording_bar {
                                render_voice_recording_bar(rec_snap, cx).into_any_element()
                            } else {
                                div()
                                    .id("composer-glass-capsule")
                                    .relative()
                                    .overflow_hidden()
                                    .rounded(px(22.0))
                                    .shadow(AstraTheme::island_shadows())
                                    .px_3()
                                    .py_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(AstraTheme::glass_backdrop_layer(
                                        gpui::Corners::all(px(22.0)),
                                        AstraTheme::composer_glass_params(),
                                    ))
                                    .when(!is_editing, |cap| {
                                        cap.child(
                                            div()
                                                .id("btn-attach-file")
                                                .relative()
                                                .size(px(32.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(if composer_plus_open {
                                                    AstraTheme::active_channel_bg()
                                                } else {
                                                    AstraTheme::pill_idle()
                                                })
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .border_1()
                                                .border_color(if composer_plus_open {
                                                    AstraTheme::accent_primary()
                                                } else {
                                                    AstraTheme::divider()
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(18.0))
                                                .line_height(px(18.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::text_light())
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let opened = if let AppScreen::Workspace(
                                                        ref mut w,
                                                    ) = this.screen
                                                    {
                                                        w.composer_plus_menu_open =
                                                            !w.composer_plus_menu_open;
                                                        if !w.composer_plus_menu_open {
                                                            w.composer_games_submenu_open = false;
                                                        }
                                                        w.composer_plus_menu_open
                                                    } else {
                                                        false
                                                    };
                                                    if opened {
                                                        this.close_media_picker(cx);
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(
                                                    gpui::canvas(
                                                        move |bounds, _window, _cx| {
                                                            *plus_btn_bounds_capture.borrow_mut() =
                                                                Some(bounds);
                                                        },
                                                        |_, _, _, _| {},
                                                    )
                                                    .absolute()
                                                    .inset_0(),
                                                )
                                                .child(if uploading_att { "…" } else { "+" }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("composer-input-box")
                                            .min_w_0()
                                            .flex_1()
                                            .overflow_hidden()
                                            .cursor_text()
                                            .px_3()
                                            .py(px(7.0))
                                            .rounded(px(14.0))
                                            .bg(AstraTheme::input_recessed())
                                            .border_1()
                                            .border_color(if composer_focused {
                                                AstraTheme::accent_primary()
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.composer_plus_menu_open = false;
                                                        w.composer_games_submenu_open = false;
                                                        w.media_picker.search_focused = false;
                                                        w.composer.focus();
                                                        w.composer.dragging = true;
                                                        w.composer.set_cursor_from_window_x(
                                                            ev.position.x,
                                                            ev.modifiers.shift,
                                                        );
                                                    }
                                                    this.ensure_composer_blink_loop(cx);
                                                    cx.notify();
                                                }),
                                            )
                                            .child({
                                                let placeholder = if is_editing {
                                                    "Введите изменённый текст (Enter — сохранить, Esc — отмена)..."
                                                } else if active_ch.is_none() {
                                                    "Выберите канал или диалог слева..."
                                                } else if pending_att_info.is_some()
                                                    && pending_view_once
                                                {
                                                    "🔥 Подпись к одноразовому вложению (Enter — отправить)..."
                                                } else if is_dm_active && dm_peer_has_e2ee {
                                                    "🔒 Зашифрованное сообщение (Enter — отправить)..."
                                                } else if is_dm_active && dm_e2ee_status.is_unencrypted_dm() {
                                                    "⚠️ Сообщение без E2EE (Enter — отправить)..."
                                                } else {
                                                    "Напишите сообщение (Enter — отправить)..."
                                                };
                                                render_composer_text_canvas(
                                                    composer_text,
                                                    placeholder,
                                                    composer_cursor,
                                                    composer_selection,
                                                    composer_focused,
                                                    composer_caret_visible,
                                                    composer_scroll_x,
                                                    composer_hit_layout,
                                                )
                                            }),
                                    )
                                    .child({
                                        let capture_picker_bounds =
                                            picker_btn_bounds_capture.clone();
                                        div()
                                            .id("btn-composer-media-picker")
                                            .relative()
                                            .size(px(32.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(if media_picker_open {
                                                AstraTheme::active_channel_bg()
                                            } else {
                                                AstraTheme::pill_idle()
                                            })
                                            .border_1()
                                            .border_color(if media_picker_open {
                                                AstraTheme::accent_primary()
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_media_picker(cx);
                                            }))
                                            .child(
                                                gpui::canvas(
                                                    move |bounds, _window, _cx| {
                                                        *capture_picker_bounds.borrow_mut() =
                                                            Some(bounds);
                                                    },
                                                    |_, _, _, _| {},
                                                )
                                                .absolute()
                                                .inset_0(),
                                            )
                                            .child(render_media_picker_trigger_icon(
                                                media_picker_open,
                                            ))
                                    })
                                    .child(
                                        div()
                                            .id("btn-send-msg")
                                            .flex_shrink_0()
                                            .h(px(32.0))
                                            .px_4()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(AstraTheme::accent_primary())
                                            .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                            .shadow(AstraTheme::active_tab_glow())
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_workspace_composer(cx);
                                            }))
                                            .child(if is_editing {
                                                "Сохранить"
                                            } else if uploading_att {
                                                "Загрузка..."
                                            } else {
                                                "Отправить"
                                            }),
                                    )
                                    .when(!is_editing, |cap| {
                                        cap.child(
                                            div()
                                                .id("btn-record-voice")
                                                .size(px(32.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::pill_idle())
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_sm()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_voice_note_recording(cx);
                                                }))
                                                .child("🎙"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-record-video-note")
                                                .size(px(32.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::pill_idle())
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_sm()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_video_note_modal(cx);
                                                }))
                                                .child("🎥"),
                                        )
                                    })
                                    .into_any_element()
                            },
                        ))
                    })
                    // Floating centered Liquid Glass active call dock + Audio Device & WGC Screen Pickers
                    .when(voice_active, |el| {
                        el.child(render_active_call_dock(
                            ActiveCallDockProps {
                                room_label: &voice_room_label,
                                dm_peer: voice_dm_peer.as_ref(),
                                avatar_cache: &avatar_cache_snapshot,
                                connection: &voice_connection,
                                participants_count: voice_participants.len() + 1,
                                local_speaking: voice_local_speaking,
                                ping_ms: voice_ping_ms,
                                elapsed_secs: call_connected_elapsed_secs,
                                show_voice_stage,
                                can_retry: voice_can_retry,
                                ptt_mode,
                                ptt_active,
                                ptt_hotkey: &ptt_hotkey,
                                show_audio_picker,
                                show_screen_picker,
                                capture_sources: &capture_sources,
                                selected_source_id: selected_capture_source_id.as_deref(),
                                capture_process_audio,
                                devices: &audio_devices,
                                mic_unavailable_reason: voice_mic_unavailable_reason.as_deref(),
                            },
                            cx,
                        ))
                    })
                    // Unified floating overlay stack: Liquid Glass TopNavBar capsule + ChatHeader + banners
                    // Stacking them in one column ensures narrow viewports (e.g. 920px) push ChatHeader down cleanly instead of overlapping
                    .child({
                        let active_dm_call_mini = incoming_call
                            .clone()
                            .or_else(|| outgoing_call.clone())
                            .filter(|_| call_card_minimized);
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .flex()
                            .flex_col()
                            .child(self.render_top_nav_bar(
                                nav_section,
                                me_is_staff,
                                dm_unread_total,
                                server_unread_total,
                                fb_user_unread,
                                fb_dev_unread,
                                voice_active,
                                &voice_room_label,
                                cx,
                            ))
                            .when(!is_feedback_section && !show_voice_stage, |el| {
                                el.child(self.render_chat_header(
                                    &active_id,
                                    active_ch.as_ref(),
                                    is_dm_active,
                                    dm_peer_user.as_ref(),
                                    dm_peer_id.as_deref(),
                                    dm_peer_online,
                                    dm_peer_cached_avatar,
                                    dm_e2ee_status,
                                    dm_safety_badge.as_ref(),
                                    voice_active,
                                    show_voice_stage,
                                    search_open,
                                    cx,
                                ))
                                // 3-Stage Anti-TSPU Auto-Updater banner (Available / Downloading / Verified SHA-256 Ready)
                                .when(
                                    matches!(
                                        updater_state,
                                        UpdaterUiState::Available(_)
                                            | UpdaterUiState::Downloading { .. }
                                            | UpdaterUiState::Ready(_)
                                    ),
                                    |el| el.child(self.render_updater_banner(&updater_state, cx)),
                                )
                                // Message search bar + RAM E2EE / SQLite FTS5 / Server hits dropdown
                                .when(search_open, |el| {
                                    el.child(self.render_fts_search_panel(
                                        SearchPanelProps {
                                            query: &search_query,
                                            all_channels: search_all_channels,
                                            server_loading: search_server_loading,
                                            is_scoped_e2ee: search_scoped_e2ee,
                                            results: &search_results,
                                            channels: &channels_for_search,
                                            users: &users_snapshot,
                                            me_user_id: &me_user_id,
                                        },
                                        cx,
                                    ))
                                })
                                // Pinned messages summary bar + expandable pins list
                                .when(!active_pins.is_empty(), |el| {
                                    el.child(self.render_pins_bar(
                                        &active_id,
                                        &active_pins,
                                        show_pins_panel,
                                        cx,
                                    ))
                                })
                                // E2EE Safety Number Verification Modal (6 emojis + 6x4 digits + e2ee_peer_pins)
                                .when_some(safety_modal, |el, info| {
                                    el.child(self.render_safety_number_modal(&info, cx))
                                })
                            })
                            .when_some(active_dm_call_mini, |el, banner| {
                                el.child(render_dm_call_overlay(
                                    DmCallOverlayProps {
                                        banner: &banner,
                                        users: &users_snapshot,
                                        avatar_cache: &avatar_cache_snapshot,
                                        minimized: true,
                                        elapsed_secs: ringing_elapsed_secs,
                                        pulse_phase_secs: call_pulse_phase_secs,
                                    },
                                    cx,
                                ))
                            })
                    })
                    // Centered Liquid Glass DM Call Card Overlay (incoming / outgoing when expanded)
                    .when_some(
                        incoming_call.or(outgoing_call).filter(|_| !call_card_minimized),
                        |el, banner| {
                            el.child(render_dm_call_overlay(
                                DmCallOverlayProps {
                                    banner: &banner,
                                    users: &users_snapshot,
                                    avatar_cache: &avatar_cache_snapshot,
                                    minimized: false,
                                    elapsed_secs: ringing_elapsed_secs,
                                    pulse_phase_secs: call_pulse_phase_secs,
                                },
                                cx,
                            ))
                        },
                    )
                    // Floating Liquid Glass status toast above composer (when no modal covers the canvas)
                    .when_some(center_toast_el, |el, toast| {
                        el.child(
                            div()
                                .absolute()
                                .left_4()
                                .right_4()
                                .bottom(px(toast_bottom_px))
                                .flex()
                                .justify_center()
                                .child(toast),
                        )
                    }),
            )
            // 3. Right Island (MembersList, r=22px — always shown across all tabs matching App.tsx)
            .child(self.render_members_island(
                &me_user_id,
                &online_members,
                &avatar_cache_snapshot,
                cx,
            ))
            .when(
                has_profile_modal
                    || has_settings_modal
                    || has_admin_modal
                    || media_notes_snap.video_note_modal_open
                    || composer_plus_open
                    || media_picker_open
                    || has_poll_modal
                    || has_delete_confirm_modal
                    || has_unencrypted_dm_confirm_modal
                    || has_view_once_viewer
                    || has_peer_volume_menu,
                |el| {
                    let mut res = el;
                    if composer_plus_open {
                        res = res.child(render_composer_plus_menu(
                            plus_btn_bounds_snapshot,
                            viewport_height,
                            composer_games_open,
                            is_dm_active && dm_peer_has_e2ee,
                            uploading_att,
                            cx,
                        ));
                    }
                    if let AppScreen::Workspace(ref ws_ref) = self.screen {
                        if ws_ref.media_picker.open {
                            res = res.child(render_media_picker_popover(
                                ws_ref,
                                viewport_width,
                                viewport_height,
                                cx,
                            ));
                        }
                        if let Some(ref pm) = ws_ref.poll_modal {
                            res = res.child(render_poll_create_modal(pm, cx));
                        }
                        if let Some(ref del) = ws_ref.confirm_delete_message {
                            res = res.child(render_delete_message_confirm_modal(del, cx));
                        }
                        if let Some(ref unenc) = ws_ref.confirm_unencrypted_dm {
                            let reason_banner = unenc.status.banner_message().unwrap_or(
                                "Сообщения в этом чате отправляются без E2EE (нет ключа собеседника)",
                            );
                            res = res.child(render_unencrypted_dm_confirm_modal(
                                UnencryptedDmConfirmView {
                                    peer_name: &unenc.peer_name,
                                    reason_banner,
                                    preview_label: &unenc.preview_label,
                                },
                                cx,
                            ));
                        }
                        if ws_ref.settings_modal.open {
                            res = res.child(render_settings_modal(self, ws_ref, cx));
                        }
                        if ws_ref.admin_modal.open {
                            res = res.child(render_admin_modal(self, ws_ref, cx));
                        }
                        if let Some(ref pm) = ws_ref.profile_modal {
                            res = res.child(render_profile_modal(ws_ref, pm, now_ms, cx));
                        }
                        if let Some(ref menu) = ws_ref.voice_ui.peer_volume_menu {
                            let cur_vol_pct = ws_ref.voice_dsp.peer_volume_pct(&menu.user_id);
                            let has_profile_user = ws_ref.snapshot.users.contains_key(&menu.user_id);
                            res = res.child(render_peer_volume_context_menu(
                                menu,
                                cur_vol_pct,
                                has_profile_user,
                                viewport_width,
                                viewport_height,
                                cx,
                            ));
                        }
                    }
                    if media_notes_snap.video_note_modal_open {
                        res = res.child(render_video_note_modal(&media_notes_snap, cx));
                    }
                    if let AppScreen::Workspace(ref ws_ref) = self.screen
                        && let Some(ref vo) = ws_ref.view_once_viewer
                    {
                        res = res.child(render_view_once_viewer_modal(vo, &media_notes_snap, cx));
                    }
                    res
                },
            )
            // Floating Liquid Glass status toast above active modals
            .when_some(modal_toast_el, |el, toast| {
                el.child(
                    div()
                        .absolute()
                        .left_4()
                        .right_4()
                        .bottom(px(20.0))
                        .flex()
                        .justify_center()
                        .child(toast),
                )
            })
    }

    fn render_status_toast(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.status_toast_visible || self.status_banner.trim().is_empty() {
            return None;
        }
        let elapsed_ms = self
            .status_toast_shown_at
            .map_or(0, |t| t.elapsed().as_millis() as u64);
        let alpha = toast_opacity_at(elapsed_ms);
        if alpha <= 0.005 {
            return None;
        }
        let (accent_hex, border_col, badge_bg, badge_fg, glyph) = match self.status_toast_level {
            ToastLevel::Error => (
                0xef4444u32,
                rgba(0xef444499),
                rgba(0xef44443d),
                AstraTheme::danger_text(),
                "!",
            ),
            ToastLevel::Warning => (
                0xf59e0bu32,
                rgba(0xf59e0b99),
                rgba(0xf59e0b3d),
                AstraTheme::warn_text(),
                "⚠",
            ),
            ToastLevel::Success => (
                0x10b981u32,
                rgba(0x10b98199),
                rgba(0x10b9813d),
                AstraTheme::emerald_text(),
                "✓",
            ),
            ToastLevel::Info => (
                0x38bdf8u32,
                rgba(0x38bdf88c),
                rgba(0x38bdf838),
                AstraTheme::accent_info(),
                "i",
            ),
        };

        Some(
            div()
                .id("workspace-status-toast")
                .relative()
                .occlude()
                .overflow_hidden()
                .max_w(px(520.0))
                .px_3()
                .py(px(8.0))
                .rounded(px(16.0))
                .border_1()
                .border_color(border_col)
                .shadow(AstraTheme::island_shadows())
                .opacity(alpha)
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(16.0)),
                    AstraTheme::toast_glass_params(accent_hex, alpha),
                ))
                .child(
                    div()
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(badge_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(badge_fg)
                        .child(glyph),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(self.status_banner.clone()),
                )
                .child(
                    div()
                        .id("btn-dismiss-status-toast")
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_light())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_status_toast(cx);
                        }))
                        .child("✕"),
                )
                .into_any_element(),
        )
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let captured = if let AppScreen::Workspace(ref mut ws) = self.screen
            && ws.settings_modal.open
            && ws.settings_modal.capturing_ptt_hotkey
        {
            if event.modifiers.control {
                Some("Ctrl".to_string())
            } else if event.modifiers.alt {
                Some("Alt".to_string())
            } else if event.modifiers.shift {
                Some("Shift".to_string())
            } else if ws
                .settings_modal
                .ptt_capture_initial_capslock
                .is_some_and(|prev| prev != event.capslock.on)
            {
                Some("CapsLock".to_string())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(label) = captured {
            self.apply_ptt_hotkey(label, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sidebar_island(
        &self,
        nav_section: NavSection,
        server_title: &str,
        rt_connected: bool,
        transport_color: gpui::Rgba,
        me_user_id: &str,
        me_display_name: &str,
        me_username: &str,
        me_avatar_raw: &str,
        me_cached_avatar: Option<Arc<Image>>,
        me_is_staff: bool,
        voice_active: bool,
        voice_connection: &VoiceConnectionState,
        voice_room_label: &str,
        voice_local_muted: bool,
        voice_local_deafened: bool,
        voice_local_speaking: bool,
        peer_volumes_pct: &BTreeMap<String, u8>,
        users: &HashMap<String, NexusUser>,
        text_rows: Vec<SidebarChannelRow>,
        voice_rows: Vec<SidebarChannelRow>,
        group_rows: Vec<SidebarChannelRow>,
        saved_rows: Vec<SidebarChannelRow>,
        dm_rows: Vec<SidebarChannelRow>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let header_title = match nav_section {
            NavSection::Server => server_title.to_string(),
            NavSection::DirectMessages => "Личные сообщения".to_string(),
            NavSection::Suggestions => "Предложка".to_string(),
            NavSection::Fixes => "Исправления".to_string(),
        };
        let voice_is_connected = matches!(
            voice_connection,
            VoiceConnectionState::Connected { .. } | VoiceConnectionState::Reconnecting { .. }
        );
        let (voice_badge_dot, voice_badge_color, voice_badge_label, voice_leave_label) =
            match voice_connection {
                VoiceConnectionState::Connecting { .. } => (
                    AstraTheme::accent_tspu_warn(),
                    AstraTheme::warn_text(),
                    "⏳ Подключение...",
                    "Отм.",
                ),
                VoiceConnectionState::Reconnecting { .. } => (
                    AstraTheme::accent_tspu_warn(),
                    AstraTheme::warn_text(),
                    "↻ Переподкл...",
                    "Откл.",
                ),
                VoiceConnectionState::Failed(_) => (
                    AstraTheme::accent_danger(),
                    AstraTheme::danger_text(),
                    "Ошибка подключения",
                    "Скрыть",
                ),
                VoiceConnectionState::Connected { .. } => (
                    AstraTheme::online(),
                    AstraTheme::online(),
                    "🔊 В эфире",
                    "Откл.",
                ),
                VoiceConnectionState::Disconnected => (
                    AstraTheme::text_muted(),
                    AstraTheme::text_muted(),
                    "Отключено",
                    "Откл.",
                ),
            };

        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(266.0))
            .h_full()
            .rounded(px(22.0))
            .shadow(AstraTheme::island_shadows())
            .overflow_hidden()
            .child(AstraTheme::glass_backdrop_layer(
                gpui::Corners::all(px(22.0)),
                AstraTheme::side_island_glass_params(),
            ))
            // Top Sidebar Header
            .child(
                div()
                    .px_3()
                    .py(px(14.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .size(px(32.0))
                                    .flex_shrink_0()
                                    .rounded(px(10.0))
                                    .bg(AstraTheme::brand_badge_bg())
                                    .shadow(AstraTheme::active_channel_glow())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_sm()
                                    .child(match nav_section {
                                        NavSection::Server => "⚡",
                                        NavSection::DirectMessages => "💬",
                                        NavSection::Suggestions => "💡",
                                        NavSection::Fixes => "🛠️",
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(header_title),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .size(px(6.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(if rt_connected {
                                                        AstraTheme::online()
                                                    } else {
                                                        AstraTheme::accent_tspu_warn()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(9.0))
                                                    .font_weight(FontWeight::EXTRA_BOLD)
                                                    .text_color(if rt_connected {
                                                        AstraTheme::online()
                                                    } else {
                                                        AstraTheme::warn_text()
                                                    })
                                                    .child(if rt_connected {
                                                        "ПОДКЛЮЧЕНО"
                                                    } else {
                                                        "ОФФЛАЙН-КЭШ"
                                                    }),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-probe-18k")
                            .flex_shrink_0()
                            .h(px(26.0))
                            .px_2()
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .border_1()
                            .border_color(transport_color)
                            .flex()
                            .items_center()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(transport_color)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_mirror_probe(cx);
                            }))
                            .child(if self.probe_in_flight {
                                "⏳ 18КБ"
                            } else {
                                "📡 18КБ"
                            }),
                    ),
            )
            // Scrollable Navigation Sections
            .child({
                let nav_list = div()
                    .id("channel-list-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap(px(14.0));
                match nav_section {
                    NavSection::Server | NavSection::Suggestions | NavSection::Fixes => nav_list
                        .when(!text_rows.is_empty(), |col| {
                            col.child(self.render_sidebar_section(
                                "ТЕКСТОВЫЕ КАНАЛЫ",
                                AstraTheme::text_muted(),
                                text_rows,
                                me_user_id,
                                peer_volumes_pct,
                                users,
                                cx,
                            ))
                        })
                        .when(!voice_rows.is_empty(), |col| {
                            col.child(self.render_sidebar_section(
                                "ГОЛОСОВЫЕ КАНАЛЫ",
                                rgba(0xa855f7d9),
                                voice_rows,
                                me_user_id,
                                peer_volumes_pct,
                                users,
                                cx,
                            ))
                        })
                        .when(!group_rows.is_empty(), |col| {
                            col.child(self.render_sidebar_section(
                                "ПРИВАТНЫЕ ГРУППЫ",
                                rgba(0x38bdf8d9),
                                group_rows,
                                me_user_id,
                                peer_volumes_pct,
                                users,
                                cx,
                            ))
                        }),
                    NavSection::DirectMessages => nav_list
                        .when(!saved_rows.is_empty(), |col| {
                            col.child(self.render_sidebar_section(
                                "ИЗБРАННОЕ",
                                AstraTheme::warn_text(),
                                saved_rows,
                                me_user_id,
                                peer_volumes_pct,
                                users,
                                cx,
                            ))
                        })
                        .when(!group_rows.is_empty(), |col| {
                            col.child(self.render_sidebar_section(
                                "ГРУППЫ",
                                AstraTheme::accent_info(),
                                group_rows,
                                me_user_id,
                                peer_volumes_pct,
                                users,
                                cx,
                            ))
                        })
                        .child(self.render_sidebar_section(
                            "ПРЯМЫЕ СООБЩЕНИЯ",
                            AstraTheme::text_muted(),
                            dm_rows,
                            me_user_id,
                            peer_volumes_pct,
                            users,
                            cx,
                        )),
                }
            })
            // Bottom Active Voice Card (Sidebar.tsx:1110-1140)
            .when(voice_active, |el| {
                el.child(
                    div()
                        .mx_2()
                        .mb_2()
                        .rounded(px(12.0))
                        .bg(AstraTheme::glass_bar_bg())
                        .border_1()
                        .border_color(AstraTheme::voice_mini_border())
                        .px_3()
                        .py_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-sidebar-voice-jump")
                                .min_w_0()
                                .flex_1()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.show_voice_stage = true;
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .size(px(7.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(voice_badge_dot),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(voice_badge_color)
                                                .child(voice_badge_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .child(voice_room_label.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-sidebar-voice-leave")
                                .flex_shrink_0()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(rgba(0xef444466))
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(AstraTheme::accent_danger()))
                                .px(px(10.0))
                                .py(px(5.0))
                                .cursor_pointer()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.leave_voice_channel(cx);
                                }))
                                .child(voice_leave_label),
                        ),
                )
            })
            // Mini User Profile Bar (Sidebar.tsx:1143-1228)
            .child(
                div()
                    .mx_2()
                    .mb_2()
                    .rounded(px(14.0))
                    .bg(AstraTheme::mini_profile_bg())
                    .border_1()
                    .border_color(rgba(0xffffff0f))
                    .px(px(9.0))
                    .py_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-mini-profile-self")
                            .min_w_0()
                            .flex_1()
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(AstraTheme::hover_row()))
                            .flex()
                            .items_center()
                            .gap_2()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cur = if let AppScreen::Workspace(ref w) = this.screen {
                                    w.snapshot.current_user.clone()
                                } else {
                                    None
                                };
                                if let Some(u) = cur {
                                    this.open_user_profile(u, cx);
                                }
                            }))
                            .child(render_nexus_avatar(
                                36.0,
                                me_user_id,
                                me_avatar_raw,
                                me_display_name,
                                me_cached_avatar,
                                false,
                                true,
                                voice_local_speaking && !voice_local_muted,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(me_display_name.to_string()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.5))
                                            .text_color(AstraTheme::text_secondary())
                                            .child(format!("@{me_username}")),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .when(voice_is_connected, |row| {
                                row.child(
                                    div()
                                        .id("btn-mini-mute")
                                        .size(px(24.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if voice_local_muted {
                                            AstraTheme::danger_soft_bg()
                                        } else {
                                            AstraTheme::pill_idle()
                                        })
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(if voice_local_muted {
                                            AstraTheme::accent_danger()
                                        } else if voice_local_speaking {
                                            AstraTheme::online()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_voice_mute(cx);
                                        }))
                                        .child(if voice_local_muted { "🔇" } else { "🎙️" }),
                                )
                                .child(
                                    div()
                                        .id("btn-mini-deafen")
                                        .size(px(24.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if voice_local_deafened {
                                            AstraTheme::danger_soft_bg()
                                        } else {
                                            AstraTheme::pill_idle()
                                        })
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(if voice_local_deafened {
                                            AstraTheme::accent_danger()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_voice_deafen(cx);
                                        }))
                                        .child(if voice_local_deafened { "🔕" } else { "🎧" }),
                                )
                            })
                            .when(me_is_staff, |btns| {
                                btns.child(
                                    div()
                                        .id("btn-open-admin-mini")
                                        .size(px(24.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::accent_primary_light())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_admin_modal(AdminTab::Members, cx);
                                        }))
                                        .child("⚡"),
                                )
                            })
                            .child(
                                div()
                                    .id("btn-open-settings")
                                    .size(px(24.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(AstraTheme::text_secondary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_settings_modal(SettingsTab::VoiceVideo, cx);
                                    }))
                                    .child("⚙️"),
                            ),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sidebar_section(
        &self,
        title: &str,
        title_color: gpui::Rgba,
        rows: Vec<SidebarChannelRow>,
        me_user_id: &str,
        peer_volumes_pct: &BTreeMap<String, u8>,
        users: &HashMap<String, NexusUser>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .px_4()
                    .mb(px(2.0))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(title_color)
                    .child(title.to_string()),
            )
            .child(
                div()
                    .px_2()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .when(rows.is_empty(), |col| {
                        col.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(AstraTheme::text_muted())
                                .child("Нет каналов"),
                        )
                    })
                    .children(rows.into_iter().map(|row| {
                        let SidebarChannelRow {
                            channel: ch,
                            is_selected,
                            unread,
                            peer_online,
                            peer_avatar,
                            voice_peers,
                        } = row;
                        let ch_id = ch.id.clone();
                        let is_voice = ch.is_voice();
                        let is_dm = ch.is_dm();
                        let is_connected_voice = !voice_peers.is_empty() && is_selected;
                        let prefix = if ch.is_dm() {
                            "💬"
                        } else if is_voice {
                            "🔊"
                        } else if ch.is_saved() {
                            "🔖"
                        } else if ch.is_group() {
                            "👥"
                        } else {
                            "#"
                        };

                        let mut row_el = div()
                            .id(SharedString::from(format!("ch-{}", ch.id)))
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if is_voice {
                                    this.join_voice_channel(ch_id.clone(), false, cx);
                                } else if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.voice_ui.show_voice_stage = false;
                                    if matches!(
                                        w.nav_section,
                                        NavSection::Suggestions | NavSection::Fixes
                                    ) {
                                        w.nav_section = if is_dm {
                                            NavSection::DirectMessages
                                        } else {
                                            NavSection::Server
                                        };
                                    }
                                    let eng = w.engine.clone();
                                    let target = ch_id.clone();
                                    cx.global::<TokioBridge>().spawn(async move {
                                        eng.select_channel(&target).await;
                                    });
                                    cx.notify();
                                }
                            }));

                        row_el = if is_selected {
                            row_el
                                .bg(AstraTheme::active_channel_bg())
                                .shadow(AstraTheme::active_channel_glow())
                                .text_color(AstraTheme::text_primary())
                        } else {
                            row_el
                                .hover(|s| s.bg(AstraTheme::hover_row()))
                                .text_color(AstraTheme::text_secondary())
                        };

                        let row_with_content = row_el
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(9.0))
                                    .min_w_0()
                                    .flex_1()
                                    .when_some(peer_avatar, |el, (peer_uid, raw_av, cached_av)| {
                                        el.child(render_nexus_avatar(
                                            26.0,
                                            &peer_uid,
                                            &raw_av,
                                            &ch.name,
                                            cached_av,
                                            true,
                                            peer_online.unwrap_or(false),
                                            false,
                                        ))
                                    })
                                    .when(!ch.is_dm(), |el| {
                                        el.child(
                                            div()
                                                .w(px(18.0))
                                                .flex_shrink_0()
                                                .text_center()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(if is_selected {
                                                    AstraTheme::accent_primary_hover()
                                                } else {
                                                    AstraTheme::text_muted()
                                                })
                                                .child(prefix),
                                        )
                                    })
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_size(AstraTheme::scaled_px(13.5))
                                            .font_weight(if is_selected || unread > 0 {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if is_selected || unread > 0 {
                                                AstraTheme::text_primary()
                                            } else {
                                                AstraTheme::text_secondary()
                                            })
                                            .child(ch.name),
                                    ),
                            )
                            .when(is_connected_voice, |el| {
                                el.child(
                                    div()
                                        .size(px(7.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(AstraTheme::online()),
                                )
                            })
                            .when(!is_voice && unread > 0, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded_full()
                                        .bg(AstraTheme::accent_danger())
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(if unread > 99 {
                                            "99+".to_string()
                                        } else {
                                            unread.to_string()
                                        }),
                                )
                            });

                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(row_with_content)
                            .when(!voice_peers.is_empty(), |col| {
                                col.child(
                                    div()
                                        .pl_6()
                                        .pr_2()
                                        .pb_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .children(voice_peers.into_iter().enumerate().map(
                                            |(peer_idx, peer)| {
                                                let peer_user = users.get(&peer.user_id);
                                                let name = peer_user
                                                    .map(|u| u.effective_display_name().to_string())
                                                    .filter(|s| !s.trim().is_empty())
                                                    .unwrap_or_else(|| {
                                                        if peer.display_name.is_empty() {
                                                            peer.user_id.clone()
                                                        } else {
                                                            peer.display_name.clone()
                                                        }
                                                    });
                                                let handle = peer_user
                                                    .map(|u| u.username.trim())
                                                    .filter(|u| !u.is_empty())
                                                    .map(|u| format!("@{u}"))
                                                    .unwrap_or_default();
                                                let is_remote = !peer.user_id.is_empty()
                                                    && peer.user_id != me_user_id;
                                                let custom_vol_pct = if is_remote {
                                                    peer_volumes_pct
                                                        .get(&peer.user_id)
                                                        .copied()
                                                        .map(|v| {
                                                            v.min(crate::rtc::audio::MAX_VOLUME_PCT)
                                                        })
                                                        .filter(|&v| v != 100)
                                                } else {
                                                    None
                                                };
                                                let ctx_uid = peer.user_id.clone();
                                                let ctx_name = name.clone();
                                                let ctx_handle = handle;

                                                div()
                                                    .id(SharedString::from(format!(
                                                        "voice-peer-{}-{peer_idx}",
                                                        ch.id
                                                    )))
                                                    .px(px(6.0))
                                                    .py(px(2.5))
                                                    .rounded(px(7.0))
                                                    .when(is_remote, |row| {
                                                        row.cursor_pointer()
                                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                                            .on_mouse_down(
                                                                MouseButton::Right,
                                                                cx.listener(
                                                                    move |this,
                                                                          ev: &gpui::MouseDownEvent,
                                                                          _,
                                                                          cx| {
                                                                        cx.stop_propagation();
                                                                        this.open_peer_volume_context_menu(
                                                                            ctx_uid.clone(),
                                                                            ctx_name.clone(),
                                                                            ctx_handle.clone(),
                                                                            ev.position,
                                                                            cx,
                                                                        );
                                                                    },
                                                                ),
                                                            )
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .text_xs()
                                                    .text_color(if peer.is_speaking {
                                                        AstraTheme::online()
                                                    } else {
                                                        AstraTheme::text_muted()
                                                    })
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_2()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .child(
                                                                div()
                                                                    .size(px(7.0))
                                                                    .flex_shrink_0()
                                                                    .rounded_full()
                                                                    .bg(if peer.is_speaking {
                                                                        AstraTheme::online()
                                                                    } else {
                                                                        AstraTheme::border_subtle()
                                                                    }),
                                                            )
                                                            .child(div().truncate().child(name)),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .flex_shrink_0()
                                                            .gap_1()
                                                            .when_some(custom_vol_pct, |x, pct| {
                                                                x.child(
                                                                    div()
                                                                        .px(px(5.0))
                                                                        .py(px(1.0))
                                                                        .rounded_full()
                                                                        .bg(if pct == 0 {
                                                                            AstraTheme::danger_soft_bg()
                                                                        } else {
                                                                            AstraTheme::pill_idle()
                                                                        })
                                                                        .text_size(px(9.5))
                                                                        .font_weight(FontWeight::BOLD)
                                                                        .text_color(if pct == 0 {
                                                                            AstraTheme::danger_text()
                                                                        } else {
                                                                            AstraTheme::accent_primary_light()
                                                                        })
                                                                        .child(format!("{pct}%")),
                                                                )
                                                            })
                                                            .when(peer.is_muted, |x| x.child("🔇"))
                                                            .when(peer.has_screen, |x| x.child("🖥️"))
                                                            .when(peer.has_camera, |x| x.child("📹")),
                                                    )
                                            },
                                        )),
                                )
                            })
                    })),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_top_nav_bar(
        &self,
        nav_section: NavSection,
        is_staff: bool,
        dm_unread_total: u32,
        server_unread_total: u32,
        fb_user_unread: usize,
        fb_dev_unread: usize,
        voice_active: bool,
        voice_room_label: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let render_badge = |count: usize, bg: gpui::Rgba, text_color: gpui::Rgba| {
            div()
                .h(px(16.0))
                .min_w(px(16.0))
                .px(px(5.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(bg)
                .text_size(px(10.0))
                .line_height(px(10.0))
                .font_weight(FontWeight::EXTRA_BOLD)
                .text_color(text_color)
                .child(if count > 99 {
                    "99+".to_string()
                } else {
                    count.to_string()
                })
        };

        let mut dms_btn = div()
            .id("nav-dms")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .whitespace_nowrap()
            .rounded_full()
            .px(px(13.0))
            .py(px(5.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::SEMIBOLD)
            .on_click(cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen {
                    w.nav_section = NavSection::DirectMessages;
                }
                this.schedule_avatar_loads(cx);
                cx.notify();
            }));

        dms_btn = if nav_section == NavSection::DirectMessages {
            dms_btn
                .bg(AstraTheme::accent_primary())
                .shadow(AstraTheme::top_nav_tab_glow())
                .text_color(AstraTheme::text_primary())
        } else {
            dms_btn
                .text_color(AstraTheme::text_secondary())
                .hover(|s| s.bg(AstraTheme::pill_idle()))
        };

        let dms_btn = dms_btn.child("💬 Личные").when(dm_unread_total > 0, |el| {
            el.child(render_badge(
                dm_unread_total as usize,
                if nav_section == NavSection::DirectMessages {
                    rgba(0xffffff42)
                } else {
                    AstraTheme::accent_danger()
                },
                AstraTheme::text_primary(),
            ))
        });

        let mut srv_btn = div()
            .id("nav-server")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .whitespace_nowrap()
            .rounded_full()
            .px(px(13.0))
            .py(px(5.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::SEMIBOLD)
            .on_click(cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen {
                    w.nav_section = NavSection::Server;
                }
                this.schedule_avatar_loads(cx);
                cx.notify();
            }));

        srv_btn = if nav_section == NavSection::Server {
            srv_btn
                .bg(AstraTheme::accent_primary())
                .shadow(AstraTheme::top_nav_tab_glow())
                .text_color(AstraTheme::text_primary())
        } else {
            srv_btn
                .text_color(AstraTheme::text_secondary())
                .hover(|s| s.bg(AstraTheme::pill_idle()))
        };

        let srv_btn = srv_btn
            .child("✦ Сервер")
            .when(server_unread_total > 0, |el| {
                el.child(render_badge(
                    server_unread_total as usize,
                    if nav_section == NavSection::Server {
                        rgba(0xffffff42)
                    } else {
                        AstraTheme::accent_danger()
                    },
                    AstraTheme::text_primary(),
                ))
            });

        let sug_active = nav_section == NavSection::Suggestions;
        let mut sug_btn = div()
            .id("nav-suggestions")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(5.0))
            .whitespace_nowrap()
            .rounded_full()
            .px(px(12.0))
            .py(px(5.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::SEMIBOLD)
            .on_click(cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen {
                    w.nav_section = NavSection::Suggestions;
                    w.voice_ui.show_voice_stage = false;
                    w.confirm_delete_message = None;
                }
                this.trigger_load_feedback(cx);
                this.trigger_mark_feedback_read_all(FeedbackMode::User, cx);
            }));
        sug_btn = if sug_active {
            sug_btn
                .bg(AstraTheme::accent_primary())
                .shadow(AstraTheme::top_nav_tab_glow())
                .text_color(AstraTheme::text_primary())
        } else {
            sug_btn
                .text_color(AstraTheme::text_secondary())
                .hover(|s| s.bg(AstraTheme::pill_idle()))
        };
        let sug_btn = sug_btn
            .child("💡 Предложка")
            .when(fb_user_unread > 0, |el| {
                el.child(render_badge(
                    fb_user_unread,
                    if sug_active {
                        rgba(0xffffff42)
                    } else {
                        AstraTheme::accent_e2ee()
                    },
                    if sug_active {
                        AstraTheme::text_primary()
                    } else {
                        AstraTheme::bg_void()
                    },
                ))
            });

        let fixes_active = nav_section == NavSection::Fixes;
        let mut fixes_btn = div()
            .id("nav-fixes")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(5.0))
            .whitespace_nowrap()
            .rounded_full()
            .px(px(12.0))
            .py(px(5.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::SEMIBOLD)
            .on_click(cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen {
                    w.nav_section = NavSection::Fixes;
                    w.voice_ui.show_voice_stage = false;
                    w.confirm_delete_message = None;
                }
                this.trigger_load_feedback(cx);
                this.trigger_mark_feedback_read_all(FeedbackMode::Developer, cx);
            }));
        fixes_btn = if fixes_active {
            fixes_btn
                .bg(AstraTheme::accent_primary())
                .shadow(AstraTheme::top_nav_tab_glow())
                .text_color(AstraTheme::text_primary())
        } else {
            fixes_btn
                .text_color(AstraTheme::text_secondary())
                .hover(|s| s.bg(AstraTheme::pill_idle()))
        };
        let fixes_btn = fixes_btn
            .child("🛠️ Исправления")
            .when(fb_dev_unread > 0, |el| {
                el.child(render_badge(
                    fb_dev_unread,
                    if fixes_active {
                        rgba(0xffffff42)
                    } else {
                        AstraTheme::accent_danger()
                    },
                    AstraTheme::text_primary(),
                ))
            });

        let active_tab_idx: usize = match nav_section {
            NavSection::DirectMessages => 1,
            NavSection::Server => 2,
            NavSection::Suggestions => 3,
            NavSection::Fixes => 4,
        };
        let accent_col = AstraTheme::accent_primary_hover();
        let danger_col = AstraTheme::accent_danger();
        let emerald_col = AstraTheme::online();
        let unread_tabs: [(usize, bool); 4] = [
            (1, dm_unread_total > 0),
            (2, server_unread_total > 0),
            (3, fb_user_unread > 0),
            (4, is_staff && fb_dev_unread > 0),
        ];
        let voice_child_idx = if is_staff { 6usize } else { 4usize };
        let light_slots: std::rc::Rc<std::cell::RefCell<Vec<gpui::LiquidGlassLight>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::with_capacity(
                gpui::MAX_LIQUID_GLASS_LIGHTS,
            )));
        let light_slots_prepaint = light_slots.clone();
        let light_slots_paint = light_slots;

        div()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .px_2()
            .pt(px(8.0))
            .pb(px(6.0))
            .child(
                div()
                    .on_children_prepainted(move |children_bounds, _window, _cx| {
                        let mut lights = Vec::with_capacity(gpui::MAX_LIQUID_GLASS_LIGHTS);
                        let active_valid = active_tab_idx != 4 || is_staff;
                        if active_valid && let Some(b) = children_bounds.get(active_tab_idx) {
                            let cx_px = f32::from(b.origin.x) + f32::from(b.size.width) * 0.5;
                            let cy_px = f32::from(b.origin.y) + f32::from(b.size.height) * 0.5;
                            let rad_px = (f32::from(b.size.width) * 0.85).max(66.0);
                            lights.push(gpui::LiquidGlassLight {
                                pos_radius_intensity: [cx_px, cy_px, rad_px, 0.95],
                                color: [accent_col.r, accent_col.g, accent_col.b, 1.0],
                            });
                        }
                        for &(idx, has_unread) in &unread_tabs {
                            if lights.len() >= gpui::MAX_LIQUID_GLASS_LIGHTS {
                                break;
                            }
                            if has_unread
                                && idx != active_tab_idx
                                && let Some(b) = children_bounds.get(idx)
                            {
                                let bx = (f32::from(b.origin.x) + f32::from(b.size.width) - 16.0)
                                    .max(f32::from(b.origin.x));
                                let by = f32::from(b.origin.y) + f32::from(b.size.height) * 0.5;
                                lights.push(gpui::LiquidGlassLight {
                                    pos_radius_intensity: [bx, by, 56.0, 0.90],
                                    color: [danger_col.r, danger_col.g, danger_col.b, 1.0],
                                });
                            }
                        }
                        if voice_active
                            && lights.len() < gpui::MAX_LIQUID_GLASS_LIGHTS
                            && let Some(b) = children_bounds.get(voice_child_idx)
                        {
                            let vx = f32::from(b.origin.x) + f32::from(b.size.width) * 0.5;
                            let vy = f32::from(b.origin.y) + f32::from(b.size.height) * 0.5;
                            let vrad = (f32::from(b.size.width) * 0.85).max(62.0);
                            lights.push(gpui::LiquidGlassLight {
                                pos_radius_intensity: [vx, vy, vrad, 0.85],
                                color: [emerald_col.r, emerald_col.g, emerald_col.b, 1.0],
                            });
                        }
                        *light_slots_prepaint.borrow_mut() = lights;
                    })
                    .id("top-nav-glass-capsule")
                    .relative()
                    .overflow_hidden()
                    .rounded(px(22.0))
                    .shadow(AstraTheme::island_shadows())
                    .on_mouse_move(
                        cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                    )
                    .px(px(6.0))
                    .py(px(6.0))
                    .child(
                        gpui::canvas(
                            |_bounds, _window, _cx| {},
                            move |bounds, _, window, _cx| {
                                let mut params = AstraTheme::top_nav_glass_params();
                                let stored = light_slots_paint.borrow();
                                let count = stored.len().min(gpui::MAX_LIQUID_GLASS_LIGHTS);
                                for (idx, light) in stored.iter().take(count).enumerate() {
                                    params.lights[idx] = *light;
                                }
                                params.light_count = count as u32;
                                let radius = px((f32::from(bounds.size.height) * 0.5).min(22.0));
                                window.paint_glass(bounds, gpui::Corners::all(radius), params);
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .child(dms_btn)
                    .child(srv_btn)
                    .child(sug_btn)
                    .when(is_staff, |capsule| {
                        capsule.child(fixes_btn).child(
                            div()
                                .id("nav-admin")
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .rounded_full()
                                .px(px(12.0))
                                .py(px(5.0))
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(12.0))
                                .line_height(px(16.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::accent_primary_light())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_admin_modal(AdminTab::Members, cx);
                                }))
                                .child("⚡ Админ"),
                        )
                    })
                    .when(voice_active, |capsule| {
                        capsule.child(
                            div()
                                .id("nav-active-voice-pill")
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .rounded_full()
                                .bg(AstraTheme::emerald_soft_bg())
                                .hover(|s| s.bg(rgba(0x10b9814d)))
                                .px_3()
                                .py(px(5.0))
                                .cursor_pointer()
                                .text_size(px(12.0))
                                .line_height(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::online())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.show_voice_stage = !w.voice_ui.show_voice_stage;
                                        cx.notify();
                                    }
                                }))
                                .child(div().size(px(7.0)).rounded_full().bg(AstraTheme::online()))
                                .child(
                                    div()
                                        .max_w(px(120.0))
                                        .truncate()
                                        .child(voice_room_label.to_string()),
                                ),
                        )
                    }),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_chat_header(
        &self,
        active_id: &str,
        active_ch: Option<&NexusChannel>,
        is_dm_active: bool,
        dm_peer_user: Option<&NexusUser>,
        dm_peer_id: Option<&str>,
        dm_peer_online: bool,
        dm_peer_cached_avatar: Option<Arc<Image>>,
        dm_e2ee_status: DmE2eeStatus,
        dm_safety_badge: Option<&DmSafetyInfo>,
        voice_active: bool,
        show_voice_stage: bool,
        search_open: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let header_symbol = match active_ch {
            Some(c) if c.is_dm() => "@",
            Some(c) if c.is_voice() => "🔊",
            Some(c) if c.is_group() => "👥",
            Some(c) if c.is_saved() => "🔖",
            _ => "#",
        };
        let header_title = active_ch
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "Выберите канал".to_string());
        let peer_username = dm_peer_user
            .map(|u| u.username.clone())
            .or_else(|| dm_peer_id.map(ToOwned::to_owned))
            .unwrap_or_default();

        div()
            .relative()
            .overflow_hidden()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(AstraTheme::divider())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(AstraTheme::glass_backdrop_layer(
                gpui::Corners::all(px(0.0)),
                AstraTheme::chat_header_glass_params(),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .flex_1()
                    .child(if is_dm_active {
                        let peer_uid = dm_peer_user
                            .map(|u| u.id.as_str())
                            .or(dm_peer_id)
                            .unwrap_or(active_id);
                        let peer_raw_av = dm_peer_user
                            .and_then(|u| {
                                u.custom_avatar_url
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .or(Some(u.avatar.as_str()))
                            })
                            .unwrap_or("");
                        render_nexus_avatar(
                            28.0,
                            peer_uid,
                            peer_raw_av,
                            &header_title,
                            dm_peer_cached_avatar,
                            true,
                            dm_peer_online,
                            false,
                        )
                    } else {
                        div()
                            .flex_shrink_0()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_secondary())
                            .child(header_symbol)
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(AstraTheme::scaled_px(16.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(header_title),
                                    )
                                    .when(is_dm_active && dm_e2ee_status.is_encrypted(), |el| {
                                        let (badge_text, badge_color) = match dm_safety_badge {
                                            Some(info) if info.pin_status.key_changed => (
                                                "⚠️ Ключ E2EE изменился!",
                                                AstraTheme::accent_tspu_warn(),
                                            ),
                                            Some(info) if info.pin_status.verified => {
                                                ("🔒 E2EE ✓", AstraTheme::emerald_text())
                                            }
                                            _ => ("🔒 E2EE", AstraTheme::emerald_text()),
                                        };
                                        el.child(
                                            div()
                                                .id("btn-open-safety-number")
                                                .flex_shrink_0()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::emerald_soft_bg())
                                                .hover(|s| s.bg(rgba(0x10b9814d)))
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::EXTRA_BOLD)
                                                .text_color(badge_color)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_safety_number_modal(cx);
                                                }))
                                                .child(badge_text),
                                        )
                                    })
                                    .when(
                                        is_dm_active && dm_e2ee_status.is_unencrypted_dm(),
                                        |el| {
                                            let badge_text = dm_e2ee_status
                                                .header_badge_label()
                                                .unwrap_or("⚠️ Без E2EE");
                                            el.child(
                                                div()
                                                    .id("badge-dm-no-e2ee")
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py(px(2.0))
                                                    .rounded_full()
                                                    .bg(AstraTheme::warn_soft_bg())
                                                    .border_1()
                                                    .border_color(rgba(0xf59e0b55))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::EXTRA_BOLD)
                                                    .text_color(AstraTheme::warn_text())
                                                    .child(badge_text),
                                            )
                                        },
                                    ),
                            )
                            .when(is_dm_active && !peer_username.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .child(format!("@{peer_username}"))
                                        .child("•")
                                        .child(
                                            div()
                                                .font_weight(if dm_peer_online {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if dm_peer_online {
                                                    AstraTheme::online()
                                                } else {
                                                    AstraTheme::text_muted()
                                                })
                                                .child(if dm_peer_online {
                                                    "в сети"
                                                } else {
                                                    "не в сети"
                                                }),
                                        ),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(6.0))
                    .when(is_dm_active, |el| {
                        let ch_audio = active_id.to_string();
                        let ch_video = active_id.to_string();
                        let peer_audio = dm_peer_id.map(ToOwned::to_owned);
                        let peer_video = dm_peer_id.map(ToOwned::to_owned);
                        el.when_some(peer_audio, |row, pid| {
                            row.child(
                                div()
                                    .id("btn-dm-audio-call")
                                    .h(px(32.0))
                                    .px_3()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::emerald_soft_bg())
                                    .hover(|s| s.bg(rgba(0x10b9814d)))
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(AstraTheme::emerald_text())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_dm_call(
                                            ch_audio.clone(),
                                            pid.clone(),
                                            false,
                                            cx,
                                        );
                                    }))
                                    .child("📞 Позвонить"),
                            )
                        })
                        .when_some(peer_video, |row, pid_video| {
                            row.child(
                                div()
                                    .id("btn-dm-video-call")
                                    .h(px(32.0))
                                    .px_3()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(rgba(0x8b5cf62e))
                                    .hover(|s| s.bg(rgba(0x8b5cf64d)))
                                    .border_1()
                                    .border_color(rgba(0xa78bfa55))
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(AstraTheme::accent_primary_light())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_dm_call(
                                            ch_video.clone(),
                                            pid_video.clone(),
                                            true,
                                            cx,
                                        );
                                    }))
                                    .child("📹 Видеозвонок"),
                            )
                        })
                    })
                    .when(voice_active, |el| {
                        el.child(
                            div()
                                .id("btn-toggle-voice-stage")
                                .h(px(32.0))
                                .px_3()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if show_voice_stage {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::emerald_soft_bg()
                                })
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if show_voice_stage {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::emerald_text()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.show_voice_stage = !w.voice_ui.show_voice_stage;
                                        cx.notify();
                                    }
                                }))
                                .child(if show_voice_stage {
                                    "💬 К чату"
                                } else {
                                    "🎙️ Голос"
                                }),
                        )
                    })
                    .child(
                        div()
                            .id("btn-toggle-fts-search")
                            .h(px(32.0))
                            .px_3()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(if search_open {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::pill_idle()
                            })
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if search_open {
                                AstraTheme::text_primary()
                            } else {
                                AstraTheme::text_light()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    if w.search_open {
                                        w.reset_and_close_search();
                                    } else {
                                        w.search_open = true;
                                    }
                                    cx.notify();
                                }
                            }))
                            .child("Поиск"),
                    ),
            )
    }

    fn render_members_island(
        &self,
        me_user_id: &str,
        online_members: &[NexusUser],
        avatar_cache: &HashMap<String, Arc<Image>>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let count = online_members.len();
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(214.0))
            .h_full()
            .rounded(px(22.0))
            .shadow(AstraTheme::island_shadows())
            .overflow_hidden()
            .child(AstraTheme::glass_backdrop_layer(
                gpui::Corners::all(px(22.0)),
                AstraTheme::side_island_glass_params(),
            ))
            .child(
                div()
                    .px_4()
                    .py(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().size(px(7.0)).rounded_full().bg(AstraTheme::online()))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_secondary())
                            .child(format!("В СЕТИ — {count}")),
                    ),
            )
            .child(
                div()
                    .id("members-list-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(online_members.is_empty(), |col| {
                        col.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(AstraTheme::text_muted())
                                .child("Никого нет в сети"),
                        )
                    })
                    .children(online_members.iter().map(|member| {
                        let is_self = member.id == me_user_id;
                        let name = member.effective_display_name().to_string();
                        let effective_raw_av = member
                            .custom_avatar_url
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(&member.avatar);
                        let cached_avatar =
                            lookup_cached_avatar(Some(member), &member.avatar, avatar_cache);
                        let status_line = if let Some(ref act) = member.activity {
                            format!("🎮 {}", act.name)
                        } else if let Some(ref st) = member.status_text
                            && !st.trim().is_empty()
                        {
                            let emoji = member.status_emoji.as_deref().unwrap_or("⚡");
                            format!("{emoji} {}", st.trim())
                        } else {
                            format!("@{}", member.username)
                        };
                        let dm_ch_for_call = make_dm_channel_id(me_user_id, &member.id);
                        let target_uid = member.id.clone();
                        let member_for_modal = member.clone();

                        div()
                            .id(SharedString::from(format!("member-row-{}", member.id)))
                            .rounded(px(10.0))
                            .px_2()
                            .py(px(6.0))
                            .hover(|s| s.bg(AstraTheme::hover_row()))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!("member-prof-{}", member.id)))
                                    .min_w_0()
                                    .flex_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_user_profile(member_for_modal.clone(), cx);
                                    }))
                                    .child(render_nexus_avatar(
                                        36.0,
                                        &member.id,
                                        effective_raw_av,
                                        &name,
                                        cached_avatar,
                                        true,
                                        true,
                                        false,
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .child({
                                                let mut name_row = div()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(4.0))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .truncate()
                                                            .text_size(AstraTheme::scaled_px(13.5))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(
                                                                if is_staff_role(&member.role) {
                                                                    AstraTheme::accent_staff()
                                                                } else {
                                                                    AstraTheme::text_primary()
                                                                },
                                                            )
                                                            .child(name),
                                                    );
                                                if let Some(mini_badge) = render_role_badge(
                                                    &member.role,
                                                    member.hide_role_badge.unwrap_or(false),
                                                    RoleBadgeVariant::Mini,
                                                ) {
                                                    name_row = name_row.child(mini_badge);
                                                }
                                                name_row
                                            })
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(10.5))
                                                    .text_color(if member.activity.is_some() {
                                                        AstraTheme::accent_staff()
                                                    } else {
                                                        AstraTheme::text_muted()
                                                    })
                                                    .child(status_line),
                                            ),
                                    ),
                            )
                            .when(!is_self, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "member-call-{}",
                                            target_uid
                                        )))
                                        .size(px(28.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::emerald_soft_bg())
                                        .hover(|s| s.bg(rgba(0x10b98166)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::emerald_text())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_dm_call(
                                                dm_ch_for_call.clone(),
                                                target_uid.clone(),
                                                false,
                                                cx,
                                            );
                                        }))
                                        .child("📞"),
                                )
                            })
                    })),
            )
    }

    fn render_updater_banner(&self, state: &UpdaterUiState, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .mx_4()
            .mt_2()
            .px_4()
            .py_2()
            .rounded(px(12.0))
            .bg(AstraTheme::glass_bar_bg())
            .border_1()
            .border_color(AstraTheme::accent_primary())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(match state {
                UpdaterUiState::Available(info) => div()
                    .text_xs()
                    .text_color(AstraTheme::text_primary())
                    .child(format!(
                        "⬆️ Доступно обновление Astra Nexus v{} ({} • SHA-256{})",
                        info.version,
                        update_source_label(info.source),
                        if info.signature_verified {
                            " + Ed25519"
                        } else {
                            ""
                        }
                    )),
                UpdaterUiState::Downloading { info, progress } => div()
                    .text_xs()
                    .text_color(AstraTheme::emerald_text())
                    .child(format!(
                        "⏳ v{} • {} ({}% • {} / {})",
                        info.version,
                        progress.stage_label,
                        progress.percent,
                        format_bytes(progress.downloaded_bytes),
                        format_bytes(progress.total_bytes),
                    )),
                UpdaterUiState::Ready(verified) => div()
                    .text_xs()
                    .text_color(AstraTheme::emerald_text())
                    .child(format!(
                        "✅ Обновление v{} готово ({} • SHA-256: {}…)",
                        verified.version,
                        update_source_label(verified.source),
                        &verified.sha256_hex[..verified.sha256_hex.len().min(12)]
                    )),
                _ => div(),
            })
            .child(match state {
                UpdaterUiState::Available(info) => {
                    let info_c = info.clone();
                    div()
                        .id("btn-start-update-download")
                        .px_3()
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .shadow(AstraTheme::active_tab_glow())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_download_update(info_c.clone(), cx);
                        }))
                        .child("⬇ Скачать (Anti-TSPU)")
                }
                UpdaterUiState::Ready(verified) => {
                    let ver_c = verified.clone();
                    div()
                        .id("btn-install-verified-update")
                        .px_3()
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_e2ee())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::bg_void())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_install_verified_update(ver_c.clone(), cx);
                        }))
                        .child("🚀 Установить")
                }
                _ => div().id("updater-busy-spacer"),
            })
    }

    fn render_fts_search_panel(
        &self,
        props: SearchPanelProps<'_>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let query = props.query;
        let all_channels = props.all_channels;
        let input_display = if query.is_empty() {
            "Поиск по сообщениям (Ctrl+V, пробел, E2EE в памяти)...▌".to_string()
        } else {
            format!("{query}▌")
        };

        div()
            .mx_4()
            .mt_2()
            .px_4()
            .py_3()
            .rounded(px(14.0))
            .bg(AstraTheme::glass_modal_bg())
            .border_1()
            .border_color(AstraTheme::glass_contour())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .bg(AstraTheme::input_recessed())
                            .border_1()
                            .border_color(AstraTheme::accent_primary())
                            .text_xs()
                            .text_color(if query.is_empty() {
                                AstraTheme::text_muted()
                            } else {
                                AstraTheme::text_primary()
                            })
                            .child(input_display),
                    )
                    .child(
                        div()
                            .id("btn-fts-scope-toggle")
                            .flex_shrink_0()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.search_all_channels = !w.search_all_channels;
                                }
                                this.run_search(false, cx);
                                cx.notify();
                            }))
                            .child(if all_channels {
                                "🌐 Все каналы"
                            } else {
                                "# Текущий канал"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-fts-close")
                            .flex_shrink_0()
                            .px(px(9.0))
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::danger_soft_bg())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::danger_text())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.reset_and_close_search();
                                    w.highlighted_message_id = None;
                                    w.highlighted_message_started_at = None;
                                    cx.notify();
                                }
                            }))
                            .child("✕"),
                    ),
            )
            .when(props.is_scoped_e2ee && !all_channels, |el| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::accent_e2ee())
                        .child("🔒 E2EE-канал: поиск только по расшифрованным сообщениям в памяти"),
                )
            })
            .when(!query.trim().is_empty(), |el| {
                el.child(
                    div()
                        .id("fts-search-results-scroll")
                        .flex()
                        .flex_col()
                        .gap_1()
                        .max_h(px(220.0))
                        .overflow_y_scroll()
                        .when(
                            props.server_loading && !props.results.is_empty(),
                            |box_el| {
                                box_el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_muted())
                                        .child("⏳ Поиск на сервере..."),
                                )
                            },
                        )
                        .when(props.results.is_empty(), |box_el| {
                            box_el.child(
                                div().text_xs().text_color(AstraTheme::text_muted()).child(
                                    if props.server_loading {
                                        "⏳ Поиск сообщений на сервере..."
                                    } else if props.is_scoped_e2ee && !all_channels {
                                        "Совпадений среди расшифрованных сообщений не найдено"
                                    } else {
                                        "Совпадений не найдено"
                                    },
                                ),
                            )
                        })
                        .children(props.results.iter().take(25).enumerate().map(|(idx, hit)| {
                            let target_ch = hit.channel_id.clone();
                            let target_mid = hit.id.clone();
                            let ch_label = resolve_search_channel_label(
                                &hit.channel_id,
                                props.channels,
                                props.users,
                                props.me_user_id,
                            );
                            let lock_prefix = if hit.is_e2ee() { "🔒 " } else { "" };
                            let author = if hit.display_name.is_empty() {
                                hit.user_id.clone()
                            } else {
                                hit.display_name.clone()
                            };
                            let preview: String = hit.display_text().chars().take(90).collect();
                            div()
                                .id(SharedString::from(format!("fts-hit-{idx}")))
                                .flex_shrink_0()
                                .px_3()
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(AstraTheme::input_recessed())
                                .hover(|s| s.bg(AstraTheme::hover_row()))
                                .text_xs()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.jump_to_message(target_ch.clone(), target_mid.clone(), cx);
                                }))
                                .child(render_markdown_bold_text(&format!(
                                    "[{ch_label}] {lock_prefix}{author}: {preview}"
                                )))
                        })),
                )
            })
    }

    fn render_pins_bar(
        &self,
        channel_id: &str,
        pins: &[PinnedMessageRecord],
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let latest = &pins[0];
        let latest_id = latest.id.clone();
        let ch_summary = channel_id.to_string();
        let summary = format!(
            "📌 Закреплено ({}): {} — {}",
            pins.len(),
            latest.author_name,
            latest.preview_text.chars().take(70).collect::<String>()
        );

        div()
            .mx_4()
            .mt_2()
            .px_4()
            .py_2()
            .rounded(px(12.0))
            .bg(AstraTheme::glass_bar_bg())
            .border_1()
            .border_color(AstraTheme::divider())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-pin-latest-jump")
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .cursor_pointer()
                            .rounded(px(6.0))
                            .px_1()
                            .hover(|s| s.bg(AstraTheme::hover_row()))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(AstraTheme::warn_text())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_message(ch_summary.clone(), latest_id.clone(), cx);
                            }))
                            .child(render_markdown_bold_text(&summary)),
                    )
                    .child(
                        div()
                            .id("btn-toggle-pins-panel")
                            .flex_shrink_0()
                            .cursor_pointer()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .hover(|s| s.bg(AstraTheme::hover_row()))
                            .text_xs()
                            .text_color(AstraTheme::text_muted())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.show_pins_panel = !w.show_pins_panel;
                                    cx.notify();
                                }
                            }))
                            .child(if expanded {
                                "▲ Скрыть"
                            } else {
                                "▼ Показать все"
                            }),
                    ),
            )
            .when(expanded, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(pins.iter().enumerate().map(|(idx, p)| {
                            let ch_c = channel_id.to_string();
                            let ch_jump = channel_id.to_string();
                            let mid_c = p.id.clone();
                            let mid_hl = p.id.clone();
                            div()
                                .px_3()
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pin-jump-{idx}")))
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.jump_to_message(
                                                ch_jump.clone(),
                                                mid_hl.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(render_markdown_bold_text(&format!(
                                            "{}: {}",
                                            p.author_name, p.preview_text
                                        ))),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pin-remove-{idx}")))
                                        .flex_shrink_0()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::danger_soft_bg())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .text_xs()
                                        .text_color(AstraTheme::danger_text())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let AppScreen::Workspace(ref w) = this.screen {
                                                let eng = w.engine.clone();
                                                let c = ch_c.clone();
                                                let m = mid_c.clone();
                                                cx.global::<TokioBridge>().spawn(async move {
                                                    eng.toggle_pin_message(
                                                        &c,
                                                        &m,
                                                        false,
                                                        String::new(),
                                                        String::new(),
                                                        0,
                                                    )
                                                    .await;
                                                });
                                            }
                                        }))
                                        .child("✕ Открепить"),
                                )
                        })),
                )
            })
    }

    fn render_poll_card(&self, props: PollCardProps<'_>, cx: &mut Context<Self>) -> gpui::Div {
        let poll = props.poll;
        let channel_id = props.channel_id;
        let message_id = props.message_id;
        let me_user_id = props.me_user_id;
        let can_close = props.can_close;
        let total_votes = poll
            .total_votes
            .max(poll.options.iter().map(|o| o.count).sum());
        let is_closed = poll.closed;
        let ch_close = channel_id.to_string();
        let mid_close = message_id.to_string();
        let pid_close = if poll.id.is_empty() {
            None
        } else {
            Some(poll.id.clone())
        };
        let footer_label = if poll.anonymous {
            format!("Голосов: {total_votes} • Анонимный")
        } else {
            format!("Голосов: {total_votes}")
        };

        div()
            .max_w(px(380.0))
            .p_3()
            .rounded(px(14.0))
            .bg(AstraTheme::glass_side_bg())
            .border_1()
            .border_color(AstraTheme::card_border())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(AstraTheme::scaled_px(14.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .child(format!("📊 {}", poll.question)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(if is_closed {
                                AstraTheme::danger_text()
                            } else {
                                AstraTheme::text_muted()
                            })
                            .child(if is_closed {
                                format!("Закрыт • {total_votes} гол.")
                            } else if poll.multiple {
                                format!("Несколько ответов • {total_votes} гол.")
                            } else {
                                format!("Опрос • {total_votes} гол.")
                            }),
                    ),
            )
            .children(poll.options.iter().enumerate().map(|(o_idx, opt)| {
                let pct = if total_votes > 0 {
                    ((u64::from(opt.count) * 100) / u64::from(total_votes)) as u32
                } else {
                    0
                };
                let voted_by_me = poll.my_option_ids.iter().any(|id| id == &opt.id)
                    || opt.voter_ids.iter().any(|u| u == me_user_id);

                let ch_c = channel_id.to_string();
                let mid_c = message_id.to_string();
                let pid_c = if poll.id.is_empty() {
                    None
                } else {
                    Some(poll.id.clone())
                };
                let opt_id = opt.id.clone();
                let multiple = poll.multiple;
                let current_mine: Vec<String> = poll
                    .options
                    .iter()
                    .filter(|o| {
                        poll.my_option_ids.iter().any(|id| id == &o.id)
                            || o.voter_ids.iter().any(|u| u == me_user_id)
                    })
                    .map(|o| o.id.clone())
                    .collect();

                div()
                    .id(SharedString::from(format!("poll-{message_id}-{o_idx}")))
                    .px_3()
                    .py_2()
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .bg(if voted_by_me {
                        AstraTheme::reaction_mine_bg()
                    } else {
                        AstraTheme::input_recessed()
                    })
                    .hover(|s| s.bg(AstraTheme::hover_row()))
                    .border_1()
                    .border_color(if voted_by_me {
                        AstraTheme::reaction_mine_border()
                    } else {
                        AstraTheme::divider()
                    })
                    .flex()
                    .flex_col()
                    .gap_1()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_closed {
                            return;
                        }
                        if let AppScreen::Workspace(ref w) = this.screen {
                            let next_ids = if multiple {
                                let mut set = current_mine.clone();
                                if let Some(pos) = set.iter().position(|id| id == &opt_id) {
                                    set.remove(pos);
                                } else {
                                    set.push(opt_id.clone());
                                }
                                set
                            } else if voted_by_me {
                                Vec::new()
                            } else {
                                vec![opt_id.clone()]
                            };
                            let eng = w.engine.clone();
                            let c = ch_c.clone();
                            let m = mid_c.clone();
                            let p = pid_c.clone();
                            let tx = cx.global::<TokioBridge>().sender();
                            cx.global::<TokioBridge>().spawn(async move {
                                if let Err(err) =
                                    eng.vote_poll(&c, &m, p.as_deref(), next_ids).await
                                {
                                    let _ = tx
                                        .send(DesktopCoreEvent::StatusNotice(format!(
                                            "Ошибка голосования: {err}"
                                        )))
                                        .await;
                                }
                            });
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(AstraTheme::scaled_px(12.5))
                            .child(div().text_color(AstraTheme::text_primary()).child(
                                if voted_by_me {
                                    format!("✓ {}", opt.text)
                                } else {
                                    opt.text.clone()
                                },
                            ))
                            .child(
                                div()
                                    .text_color(AstraTheme::text_secondary())
                                    .child(format!("{} ({pct}%)", opt.count)),
                            ),
                    )
                    .child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded_full()
                            .bg(AstraTheme::input_recessed())
                            .child(
                                div()
                                    .h(px(4.0))
                                    .w(px((pct as f32) * 2.2))
                                    .rounded_full()
                                    .bg(if voted_by_me {
                                        AstraTheme::accent_e2ee()
                                    } else {
                                        AstraTheme::accent_primary()
                                    }),
                            ),
                    )
            }))
            .child(
                div()
                    .pt_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(AstraTheme::text_muted())
                            .child(footer_label),
                    )
                    .when(can_close, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("poll-close-{message_id}")))
                                .flex_shrink_0()
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(7.0))
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref w) = this.screen {
                                        let eng = w.engine.clone();
                                        let c = ch_close.clone();
                                        let m = mid_close.clone();
                                        let p = pid_close.clone();
                                        let tx = cx.global::<TokioBridge>().sender();
                                        cx.global::<TokioBridge>().spawn(async move {
                                            match eng.close_poll(&c, &m, p.as_deref()).await {
                                                Ok(_) => {
                                                    let _ = tx
                                                        .send(DesktopCoreEvent::StatusNotice(
                                                            "Опрос завершён".to_string(),
                                                        ))
                                                        .await;
                                                }
                                                Err(err) => {
                                                    let _ = tx
                                                        .send(DesktopCoreEvent::StatusNotice(
                                                            format!(
                                                                "Ошибка закрытия опроса: {}",
                                                                err.api_error_message()
                                                            ),
                                                        ))
                                                        .await;
                                                }
                                            }
                                        });
                                    }
                                }))
                                .child("Завершить опрос"),
                        )
                    }),
            )
    }

    fn render_safety_number_modal(&self, info: &DmSafetyInfo, cx: &mut Context<Self>) -> gpui::Div {
        let emojis_line = info.fingerprint.emojis.join("  ");
        div()
            .mx_4()
            .mt_2()
            .p_4()
            .rounded(px(16.0))
            .bg(AstraTheme::glass_modal_bg())
            .border_1()
            .border_color(if info.pin_status.key_changed {
                AstraTheme::accent_tspu_warn()
            } else {
                AstraTheme::accent_e2ee()
            })
            .shadow(AstraTheme::island_shadows())
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .child(format!(
                                "🛡️ Код безопасности E2EE (Safety Number) — {}",
                                info.peer_display_name
                            )),
                    )
                    .child(
                        div()
                            .id("btn-close-safety-modal")
                            .px_3()
                            .py(px(5.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.safety_modal = None;
                                    cx.notify();
                                }
                            }))
                            .child("✕ Закрыть"),
                    ),
            )
            .when(info.pin_status.key_changed, |el| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(10.0))
                        .bg(AstraTheme::warn_soft_bg())
                        .border_1()
                        .border_color(AstraTheme::accent_tspu_warn())
                        .text_xs()
                        .text_color(AstraTheme::warn_text())
                        .child("⚠️ Внимание: публичный P-256 ключ собеседника изменился! Сверьте код безопасности лично или по звонку."),
                )
            })
            .child(
                div()
                    .p_3()
                    .rounded(px(12.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::card_border())
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(div().text_2xl().child(emojis_line))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::emerald_text())
                            .child(info.fingerprint.formatted_digits.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::text_muted())
                            .child("SHA-256(AstraNexus-Safety-v1) • 100% совместимо с Android, iOS и Electron"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(if info.pin_status.verified {
                                AstraTheme::emerald_text()
                            } else {
                                AstraTheme::text_secondary()
                            })
                            .child(if info.pin_status.verified {
                                "✓ Статус (e2ee_peer_pins): ключ подтверждён вами"
                            } else {
                                "○ Статус (e2ee_peer_pins): ключ ещё не подтверждён вручную"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-verify-peer-key")
                            .px_3()
                            .py(px(6.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::accent_e2ee())
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::bg_void())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_verify_peer_key(cx);
                            }))
                            .child(if info.pin_status.verified {
                                "✓ Подтвердить повторно"
                            } else {
                                "✓ Подтвердить ключ собеседника"
                            }),
                    ),
            )
    }
}

impl Render for AstraWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: gpui::AnyElement = match &self.screen {
            AppScreen::RestoringSession => self.render_restoring().into_any_element(),
            AppScreen::Login(login) => {
                // Borrow clone-free via temporary screen check
                let login_ref = login;
                self.render_login(login_ref, cx).into_any_element()
            }
            AppScreen::Workspace(_) => self.render_workspace(window, cx).into_any_element(),
        };

        div()
            .id("astra-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .size_full()
            .child(body)
    }
}

fn render_delete_message_confirm_modal(
    del: &DeleteMessageConfirmState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    div()
        .id("delete-confirm-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("delete-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .occlude()
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.confirm_delete_message = None;
                            cx.notify();
                        }
                    }),
                ),
        )
        .child(
            div()
                .id("delete-confirm-card")
                .relative()
                .occlude()
                .w(px(420.0))
                .max_w(px(460.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🗑️")
                                .child("Удалить сообщение?"),
                        )
                        .child(
                            div()
                                .id("btn-close-delete-confirm")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.confirm_delete_message = None;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(del.is_e2ee, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(AstraTheme::emerald_soft_bg())
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(AstraTheme::emerald_text())
                                    .child("🔒 E2EE"),
                            )
                        })
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_xs()
                                .text_color(AstraTheme::text_light())
                                .child(del.preview_snippet.clone()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_muted())
                        .child("Сообщение будет удалено из чата для всех участников. Действие необратимо (Enter — удалить, Esc — отмена)."),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-cancel-delete-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::glass_contour())
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.confirm_delete_message = None;
                                        cx.notify();
                                    }
                                }))
                                .child("Отмена"),
                        )
                        .child(
                            div()
                                .id("btn-submit-delete-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_danger())
                                .hover(|s| s.opacity(0.9))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_message_now(cx);
                                }))
                                .child("Удалить"),
                        ),
                ),
        )
        .into_any_element()
}

struct PollCardProps<'a> {
    channel_id: &'a str,
    message_id: &'a str,
    poll: &'a NexusPoll,
    me_user_id: &'a str,
    can_close: bool,
}

fn should_add_reaction(
    reactions: &HashMap<String, Vec<String>>,
    emoji: &str,
    me_user_id: &str,
) -> bool {
    !reactions
        .get(emoji)
        .is_some_and(|users| users.iter().any(|u| u == me_user_id))
}

fn can_close_poll(poll: &NexusPoll, msg_author_id: &str, me_user_id: &str, me_role: &str) -> bool {
    !poll.closed
        && !me_user_id.is_empty()
        && (msg_author_id == me_user_id
            || poll.created_by.as_deref() == Some(me_user_id)
            || is_staff_role(me_role)
            || is_moderator_role(me_role))
}

fn random_entropy_u64() -> u64 {
    let b = uuid::Uuid::new_v4().into_bytes();
    let lo = u64::from_le_bytes(b[0..8].try_into().unwrap_or([0; 8]));
    let hi = u64::from_le_bytes(b[8..16].try_into().unwrap_or([0; 8]));
    lo ^ hi
}

fn evaluate_e2ee_slash_command(input: &str, entropy_u64: u64) -> Option<String> {
    const MAGIC_8BALL_ANSWERS: [&str; 20] = [
        "Бесспорно",
        "Предрешено",
        "Никаких сомнений",
        "Определённо да",
        "Можешь быть уверен в этом",
        "Мне кажется — да",
        "Вероятнее всего",
        "Хорошие перспективы",
        "Знаки говорят — да",
        "Да",
        "Пока не ясно, попробуй снова",
        "Спроси позже",
        "Лучше не рассказывать",
        "Сейчас нельзя предсказать",
        "Сконцентрируйся и спроси опять",
        "Даже не думай",
        "Мой ответ — нет",
        "По моим данным — нет",
        "Перспективы не очень хорошие",
        "Весьма сомнительно",
    ];

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut split = trimmed.splitn(2, char::is_whitespace);
    let cmd = split.next()?.trim();
    let rest = split.next().map(str::trim).unwrap_or("");

    if cmd.eq_ignore_ascii_case("/coin") {
        let side = if entropy_u64 & 1 == 0 {
            "Орёл"
        } else {
            "Решка"
        };
        return Some(format!("🪙 Бросок монетки: **{side}**"));
    }

    if cmd.eq_ignore_ascii_case("/roll") {
        let requested = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n >= 2);
        let max_n = requested.map_or(100, |n| n.clamp(2, 1_000_000));
        let roll = (entropy_u64 % max_n) + 1;
        return Some(format!("🎲 Случайное число (1–{max_n}): **{roll}**"));
    }

    if cmd.eq_ignore_ascii_case("/8ball") {
        let idx = (entropy_u64 as usize) % MAGIC_8BALL_ANSWERS.len();
        let ans = MAGIC_8BALL_ANSWERS[idx];
        return if rest.is_empty() {
            Some(format!("🔮 Магический шар: **{ans}**"))
        } else {
            Some(format!("🔮 Магический шар («{rest}»): **{ans}**"))
        };
    }

    None
}

fn read_file_within_limit(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("Не удалось проверить размер файла: {e}"))?;
    let len = meta.len();
    if len == 0 {
        return Err(format!("Выбранный {label} пуст."));
    }
    if len > max_bytes as u64 {
        return Err(format!(
            "Файл слишком большой ({}, максимум {}).",
            format_bytes(len),
            format_bytes(max_bytes as u64)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("Не удалось прочитать файл: {e}"))?;
    if bytes.is_empty() {
        return Err(format!("Выбранный {label} пуст."));
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "Файл слишком большой ({}, максимум {}).",
            format_bytes(bytes.len() as u64),
            format_bytes(max_bytes as u64)
        ));
    }
    Ok(bytes)
}

fn message_attachments_with_meta(
    msg: &NexusMessage,
) -> Vec<(NexusAttachment, Option<E2eeAttachmentMetaItem>)> {
    let mut raw_atts: Vec<NexusAttachment> = Vec::new();
    if let Some(ref single) = msg.attachment {
        raw_atts.push(single.clone());
    }
    if let Some(ref list) = msg.attachments {
        for att in list {
            let dup = raw_atts.iter().any(|existing| {
                if !att.url.is_empty() && !existing.url.is_empty() {
                    existing.url == att.url
                } else {
                    existing.url == att.url
                        && existing.file_name == att.file_name
                        && existing.size == att.size
                }
            });
            if !dup {
                raw_atts.push(att.clone());
            }
        }
    }
    let metas = msg.e2ee_att_meta.as_deref().unwrap_or(&[]);
    raw_atts
        .into_iter()
        .enumerate()
        .map(|(i, att)| (att, metas.get(i).cloned()))
        .collect()
}

#[cfg(test)]
fn primary_attachment_and_meta(
    msg: &NexusMessage,
) -> Option<(NexusAttachment, Option<E2eeAttachmentMetaItem>)> {
    message_attachments_with_meta(msg).into_iter().next()
}

fn attachment_cache_key(msg_id: &str, url: &str) -> String {
    format!("{msg_id}:{url}")
}

fn guess_mime_from_filename(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub(crate) fn detect_attachment_image_format(
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> Option<ImageFormat> {
    let effective_mime = meta
        .as_ref()
        .map(|m| m.mime.as_str())
        .or(att.file_type.as_deref())
        .unwrap_or("");
    if let Some(fmt) = image_format_from_mime_or_name(effective_mime, "") {
        return Some(fmt);
    }
    let candidates = [
        meta.as_ref().map(|m| m.name.as_str()),
        att.file_name.as_deref(),
        Some(att.url.as_str()),
        att.thumb_url.as_deref(),
    ];
    for name in candidates.into_iter().flatten() {
        if let Some(fmt) = image_format_from_mime_or_name("", name) {
            return Some(fmt);
        }
    }
    None
}

fn image_format_from_mime_or_name(mime: &str, name: &str) -> Option<ImageFormat> {
    let lower_mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match lower_mime.as_str() {
        "image/png" => return Some(ImageFormat::Png),
        "image/jpeg" | "image/jpg" => return Some(ImageFormat::Jpeg),
        "image/webp" => return Some(ImageFormat::Webp),
        "image/gif" => return Some(ImageFormat::Gif),
        _ => {}
    }
    let clean_name = name.split(['?', '#']).next().unwrap_or(name).trim();
    let lower_clean = clean_name.to_ascii_lowercase();
    let ext = Path::new(&lower_clean)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match ext {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "webp" => Some(ImageFormat::Webp),
        "gif" => Some(ImageFormat::Gif),
        "" if lower_clean.contains("/gifcache/") => Some(ImageFormat::Gif),
        _ => None,
    }
}

pub(crate) fn detect_image_format_from_bytes(bytes: &[u8]) -> Option<ImageFormat> {
    match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => Some(ImageFormat::Png),
        image::ImageFormat::Jpeg => Some(ImageFormat::Jpeg),
        image::ImageFormat::WebP => Some(ImageFormat::Webp),
        image::ImageFormat::Gif => Some(ImageFormat::Gif),
        image::ImageFormat::Bmp => Some(ImageFormat::Bmp),
        _ => None,
    }
}

fn is_gif_attachment(
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
    img_fmt: ImageFormat,
) -> bool {
    if img_fmt == ImageFormat::Gif {
        return true;
    }
    let mime = meta
        .map(|m| m.mime.as_str())
        .or(att.file_type.as_deref())
        .unwrap_or("");
    if mime.trim().eq_ignore_ascii_case("image/gif") {
        return true;
    }
    let url_and_thumb = [
        Some(att.url.as_str()),
        att.thumb_url.as_deref(),
        att.file_name.as_deref(),
        meta.map(|m| m.name.as_str()),
    ];
    url_and_thumb.into_iter().flatten().any(|raw| {
        let lower = raw
            .split(['?', '#'])
            .next()
            .unwrap_or(raw)
            .to_ascii_lowercase();
        lower.ends_with(".gif") || lower.contains("/gifcache/")
    })
}

fn extract_first_gif_frame_as_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use image::AnimationDecoder;
    let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?;
    let frame = decoder.into_frames().next()?.ok()?;
    let dyn_img = image::DynamicImage::ImageRgba8(frame.into_buffer());
    let mut out = Vec::new();
    dyn_img
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

const MAX_PROFILE_AVATAR_BYTES: usize = 12 * 1024 * 1024;

fn ensure_avatar_filename_ext(file_name: &str, ext: &str) -> String {
    let clean = Path::new(file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("avatar");
    let stem = Path::new(clean)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("avatar");
    format!("{stem}.{ext}")
}

fn prepare_picked_profile_avatar(
    file_name: String,
    bytes: Vec<u8>,
) -> Result<PickedProfileAvatar, String> {
    use image::AnimationDecoder;

    if bytes.is_empty() {
        return Err("Выбранный файл аватара пуст.".to_string());
    }
    if bytes.len() > MAX_PROFILE_AVATAR_BYTES {
        return Err("Файл слишком большой — максимум 12 МБ для аватара.".to_string());
    }

    let img_fmt = detect_image_format_from_bytes(&bytes)
        .or_else(|| image_format_from_mime_or_name("", &file_name))
        .ok_or_else(|| {
            "Неподдерживаемый или повреждённый формат изображения. Поддерживаются PNG, JPG, WebP и GIF."
                .to_string()
        })?;

    let (norm_name, mime_type, is_animated, preview_image) = match img_fmt {
        ImageFormat::Gif => {
            let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(&bytes))
                .map_err(|_| "Повреждённый GIF-файл — выберите другое изображение.".to_string())?;
            let mut frames = decoder.into_frames();
            let first = frames
                .next()
                .transpose()
                .map_err(|_| "Повреждённый GIF-файл — выберите другое изображение.".to_string())?;
            if first.is_none() {
                return Err("GIF-файл не содержит ни одного кадра.".to_string());
            }
            let is_animated = frames.next().transpose().ok().flatten().is_some();
            let (preview_fmt, preview_bytes) = if bytes.len() > 5 * 1024 * 1024 {
                extract_first_gif_frame_as_png(&bytes)
                    .map(|png| (ImageFormat::Png, png))
                    .unwrap_or_else(|| (ImageFormat::Gif, bytes.clone()))
            } else {
                (ImageFormat::Gif, bytes.clone())
            };
            (
                ensure_avatar_filename_ext(&file_name, "gif"),
                "image/gif".to_string(),
                is_animated,
                Arc::new(Image::from_bytes(preview_fmt, preview_bytes)),
            )
        }
        ImageFormat::Webp => {
            let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(&bytes))
                .map_err(|_| "Повреждённый WebP-файл — выберите другое изображение.".to_string())?;
            let is_animated = decoder.has_animation();
            if is_animated {
                let mut frames = decoder.into_frames();
                let first = frames.next().transpose().map_err(|_| {
                    "Повреждённый анимированный WebP — выберите другое изображение.".to_string()
                })?;
                if first.is_none() {
                    return Err("WebP-файл не содержит ни одного кадра.".to_string());
                }
            } else {
                image::DynamicImage::from_decoder(decoder).map_err(|_| {
                    "Повреждённый WebP-файл — выберите другое изображение.".to_string()
                })?;
            }
            (
                ensure_avatar_filename_ext(&file_name, "webp"),
                "image/webp".to_string(),
                is_animated,
                Arc::new(Image::from_bytes(ImageFormat::Webp, bytes.clone())),
            )
        }
        ImageFormat::Png => {
            image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
                .map_err(|_| "Повреждённый PNG-файл — выберите другое изображение.".to_string())?;
            (
                ensure_avatar_filename_ext(&file_name, "png"),
                "image/png".to_string(),
                false,
                Arc::new(Image::from_bytes(ImageFormat::Png, bytes.clone())),
            )
        }
        ImageFormat::Jpeg => {
            image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
                .map_err(|_| "Повреждённый JPEG-файл — выберите другое изображение.".to_string())?;
            (
                ensure_avatar_filename_ext(&file_name, "jpg"),
                "image/jpeg".to_string(),
                false,
                Arc::new(Image::from_bytes(ImageFormat::Jpeg, bytes.clone())),
            )
        }
        _ => {
            return Err(
                "Неподдерживаемый формат изображения для аватара. Поддерживаются PNG, JPG, WebP и GIF."
                    .to_string(),
            );
        }
    };

    Ok(PickedProfileAvatar {
        upload_file: PickedAttachmentFile {
            file_name: norm_name,
            mime_type,
            bytes,
        },
        preview_image,
        is_animated,
    })
}

fn extract_upload_path_and_preview_flag(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let parsed_rel = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        url::Url::parse(trimmed)
            .ok()
            .map(|u| {
                let mut s = u.path().to_string();
                if let Some(q) = u.query() {
                    s.push('?');
                    s.push_str(q);
                }
                s
            })
            .unwrap_or_else(|| trimmed.to_string())
    } else {
        trimmed.to_string()
    };

    let no_frag = parsed_rel.split('#').next().unwrap_or(&parsed_rel);
    let mut parts = no_frag.splitn(2, '?');
    let clean_path = parts.next().unwrap_or("").trim().to_string();
    let had_preview_query = parts
        .next()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
                k.eq_ignore_ascii_case("preview") && (v == "1" || v.eq_ignore_ascii_case("true"))
            })
        })
        .unwrap_or(false);
    (clean_path, had_preview_query)
}

pub(crate) fn is_sticker_filename_caption(
    body: &str,
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() || !is_sticker_attachment(att, meta) {
        return false;
    }
    let att_name = att.file_name.as_deref().map(str::trim).unwrap_or("");
    let meta_name = meta.map(|m| m.name.trim()).unwrap_or("");
    if (!att_name.is_empty() && (trimmed == att_name || trimmed == format!("📎 {att_name}")))
        || (!meta_name.is_empty() && (trimmed == meta_name || trimmed == format!("📎 {meta_name}")))
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    !lower.contains(char::is_whitespace)
        && lower.starts_with("sticker_")
        && (lower.ends_with(".webp") || lower.ends_with(".png") || lower.ends_with(".gif"))
}

pub(crate) fn normalize_media_preview_target(
    att: &NexusAttachment,
    is_gif: bool,
    is_e2ee: bool,
) -> (String, bool) {
    if is_e2ee || is_sticker_attachment(att, None) {
        let (clean, _) = extract_upload_path_and_preview_flag(&att.url);
        return (clean, false);
    }
    let raw_candidate = att
        .thumb_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(att.url.as_str());
    let (clean_path, had_preview_query) = extract_upload_path_and_preview_flag(raw_candidate);
    let use_preview = had_preview_query
        || is_gif
        || att.size.is_none()
        || att.size.is_some_and(|sz| sz > 2 * 1024 * 1024);
    (clean_path, use_preview)
}

pub(crate) const DIRECT_IMAGE_PREVIEW_MAX_BYTES: usize = 25 * 1024 * 1024;
pub(crate) const DIRECT_PICKER_MEDIA_MAX_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BoundedBodyError {
    TooLarge { observed: u64, limit: usize },
    Transport(String),
}

enum DirectImageFetchResult {
    Ok {
        bytes: Vec<u8>,
        ttfb_ms: u64,
        download_ms: u64,
    },
    TooLarge {
        observed: u64,
        limit: usize,
    },
    Fallback,
}

pub(crate) async fn read_reqwest_body_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedBodyError> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(BoundedBodyError::TooLarge {
            observed: cl,
            limit: max_bytes,
        });
    }
    let initial_cap = resp
        .content_length()
        .and_then(|cl| usize::try_from(cl).ok())
        .unwrap_or(0)
        .min(max_bytes)
        .min(256 * 1024);
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| BoundedBodyError::Transport(e.to_string()))?
    {
        let next_len = out.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(BoundedBodyError::TooLarge {
                observed: next_len as u64,
                limit: max_bytes,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn try_pooled_direct_upload_get(
    eng: &AstraSessionEngine,
    rel_path: &str,
    use_preview: bool,
    max_bytes: usize,
) -> DirectImageFetchResult {
    let origin = eng.http().active_origin();
    let base = origin.trim_end_matches('/');
    let req_url = if use_preview {
        format!("{base}{rel_path}?preview=1")
    } else {
        format!("{base}{rel_path}")
    };
    let mut req = eng
        .http()
        .pooled_client()
        .get(&req_url)
        .timeout(Duration::from_secs(12));
    if let Some(tok) = eng.http().bearer_token() {
        req = req.bearer_auth(tok);
    }
    let t_req = Instant::now();
    let Ok(resp) = req.send().await else {
        return DirectImageFetchResult::Fallback;
    };
    let ttfb_ms = t_req.elapsed().as_millis() as u64;
    if !resp.status().is_success() {
        return DirectImageFetchResult::Fallback;
    }
    let t_body = Instant::now();
    match read_reqwest_body_bounded(resp, max_bytes).await {
        Ok(bytes) => {
            let download_ms = t_body.elapsed().as_millis() as u64;
            if bytes.is_empty() || detect_image_format_from_bytes(&bytes).is_none() {
                DirectImageFetchResult::Fallback
            } else {
                DirectImageFetchResult::Ok {
                    bytes,
                    ttfb_ms,
                    download_ms,
                }
            }
        }
        Err(BoundedBodyError::TooLarge { observed, limit }) => {
            tracing::warn!(
                target: "astra_desktop::gif_perf",
                url_path = %rel_path,
                preview = use_preview,
                observed_bytes = observed,
                limit_bytes = limit,
                "direct keepalive image exceeded size limit"
            );
            DirectImageFetchResult::TooLarge { observed, limit }
        }
        Err(BoundedBodyError::Transport(_)) => DirectImageFetchResult::Fallback,
    }
}

async fn fetch_public_media_bytes_cached(
    eng: &AstraSessionEngine,
    disk_cache: &Arc<DiskMediaCache>,
    raw_url: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let active_host = url::Url::parse(&eng.http().active_origin())
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
    let is_same_origin_upload = if trimmed.starts_with('/') {
        true
    } else if let Ok(parsed) = url::Url::parse(trimmed) {
        let host_matches = active_host.as_deref().is_some_and(|h| {
            parsed
                .host_str()
                .is_some_and(|ph| ph.eq_ignore_ascii_case(h))
        });
        host_matches && parsed.path().starts_with("/uploads/")
    } else {
        false
    };

    if is_same_origin_upload {
        let (rel_path, want_preview) = extract_upload_path_and_preview_flag(trimmed);
        if rel_path.is_empty() {
            return None;
        }
        {
            let dc = disk_cache.clone();
            let rp = rel_path.clone();
            if let Ok(Some(cached)) =
                tokio::task::spawn_blocking(move || dc.get(&rp, want_preview)).await
                && !cached.is_empty()
                && cached.len() <= max_bytes
                && detect_image_format_from_bytes(&cached).is_some()
            {
                return Some(cached);
            }
        }
        let mut bytes_opt: Option<Vec<u8>> = None;
        if rel_path.starts_with("/uploads/") && !eng.http().is_route_16k_capped() {
            match try_pooled_direct_upload_get(eng, &rel_path, want_preview, max_bytes).await {
                DirectImageFetchResult::Ok { bytes, .. } => {
                    bytes_opt = Some(bytes);
                }
                DirectImageFetchResult::TooLarge { .. } => {
                    return None;
                }
                DirectImageFetchResult::Fallback => {}
            }
        }
        if bytes_opt.is_none()
            && let Ok(Ok(media)) = tokio::time::timeout(
                Duration::from_secs(15),
                eng.http().download_media(&rel_path, want_preview),
            )
            .await
            && !media.bytes.is_empty()
            && media.bytes.len() <= max_bytes
            && detect_image_format_from_bytes(&media.bytes).is_some()
        {
            bytes_opt = Some(media.bytes);
        }
        if let Some(ref bytes) = bytes_opt {
            let dc = disk_cache.clone();
            let rp = rel_path;
            let copy = bytes.clone();
            tokio::task::spawn_blocking(move || dc.put(&rp, want_preview, &copy));
        }
        return bytes_opt;
    }

    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return None;
    }
    {
        let dc = disk_cache.clone();
        let key = trimmed.to_string();
        if let Ok(Some(cached)) = tokio::task::spawn_blocking(move || dc.get(&key, false)).await
            && !cached.is_empty()
            && cached.len() <= max_bytes
            && detect_image_format_from_bytes(&cached).is_some()
        {
            return Some(cached);
        }
    }
    let resp = eng
        .http()
        .pooled_client()
        .get(trimmed)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = match read_reqwest_body_bounded(resp, max_bytes).await {
        Ok(b) => b,
        Err(BoundedBodyError::TooLarge { observed, limit }) => {
            tracing::warn!(
                target: "astra_desktop::gif_perf",
                url = %trimmed,
                observed_bytes = observed,
                limit_bytes = limit,
                "external direct image exceeded size limit"
            );
            return None;
        }
        Err(BoundedBodyError::Transport(_)) => return None,
    };
    if bytes.is_empty() || detect_image_format_from_bytes(&bytes).is_none() {
        return None;
    }
    let dc = disk_cache.clone();
    let key = trimmed.to_string();
    let copy = bytes.clone();
    tokio::task::spawn_blocking(move || dc.put(&key, false, &copy));
    Some(bytes)
}

#[allow(clippy::too_many_arguments)]
async fn spawn_picker_preview_fetch(
    eng: AstraSessionEngine,
    disk_cache: Arc<DiskMediaCache>,
    sem: Arc<tokio::sync::Semaphore>,
    tx_c: async_channel::Sender<DesktopCoreEvent>,
    cache_key: String,
    raw_url: String,
    max_dim: u32,
    max_frames: usize,
    max_bytes: usize,
) {
    let Ok(_permit) = sem.acquire_owned().await else {
        let _ = tx_c
            .send(DesktopCoreEvent::PickerPreviewFailed { cache_key })
            .await;
        return;
    };
    let Some(bytes) =
        fetch_public_media_bytes_cached(&eng, &disk_cache, &raw_url, DIRECT_PICKER_MEDIA_MAX_BYTES)
            .await
    else {
        let _ = tx_c
            .send(DesktopCoreEvent::PickerPreviewFailed { cache_key })
            .await;
        return;
    };
    let decoded = tokio::task::spawn_blocking(move || {
        decode_picker_render_image(&bytes, max_dim, max_frames, max_bytes)
    })
    .await
    .ok()
    .flatten();
    match decoded {
        Some(image) => {
            let _ = tx_c
                .send(DesktopCoreEvent::PickerPreviewReady { cache_key, image })
                .await;
        }
        None => {
            let _ = tx_c
                .send(DesktopCoreEvent::PickerPreviewFailed { cache_key })
                .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_image_preview_fetch(
    eng: AstraSessionEngine,
    disk_cache: Arc<DiskMediaCache>,
    sem: Arc<tokio::sync::Semaphore>,
    tx_c: async_channel::Sender<DesktopCoreEvent>,
    cache_key: String,
    att: NexusAttachment,
    meta: Option<E2eeAttachmentMetaItem>,
    expected_fmt: ImageFormat,
) {
    let Ok(_permit) = sem.acquire_owned().await else {
        let _ = tx_c
            .send(DesktopCoreEvent::ImagePreviewFailed {
                cache_key,
                error: "Отменено".into(),
            })
            .await;
        return;
    };
    let total_start = Instant::now();
    let is_e2ee = meta.is_some() || att.encrypted.unwrap_or(false);
    let allow_disk_cache = should_use_disk_cache_for_attachment(&att, is_e2ee);
    if att.view_once.unwrap_or(false) {
        let _ = tx_c
            .send(DesktopCoreEvent::ImagePreviewFailed {
                cache_key,
                error: "Предпросмотр одноразовых вложений отключён".into(),
            })
            .await;
        return;
    }
    let is_sticker = is_sticker_attachment(&att, meta.as_ref());
    let decode_limits = if is_sticker {
        RenderImageDecodeLimits::chat_sticker()
    } else {
        RenderImageDecodeLimits::chat_media()
    };
    let is_gif = is_gif_attachment(&att, meta.as_ref(), expected_fmt);
    let (rel_path, use_preview) = normalize_media_preview_target(&att, is_gif, is_e2ee);
    let (full_rel_path, _) = extract_upload_path_and_preview_flag(&att.url);
    let raw_target_url = att
        .thumb_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(att.url.as_str())
        .trim()
        .to_string();
    let origin = eng.http().active_origin();
    let active_host = url::Url::parse(&origin)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
    let is_external_http = !is_e2ee
        && (raw_target_url.starts_with("https://") || raw_target_url.starts_with("http://"))
        && url::Url::parse(&raw_target_url).ok().is_none_or(|parsed| {
            let host_matches = active_host.as_deref().is_some_and(|h| {
                parsed
                    .host_str()
                    .is_some_and(|ph| ph.eq_ignore_ascii_case(h))
            });
            !(host_matches && parsed.path().starts_with("/uploads/"))
        });
    let capped = eng.http().is_route_16k_capped();
    let proxy_set = std::env::var_os("HTTPS_PROXY").is_some()
        || std::env::var_os("https_proxy").is_some()
        || std::env::var_os("HTTP_PROXY").is_some()
        || std::env::var_os("http_proxy").is_some();

    let mut downloaded_bytes: Option<Vec<u8>> = None;
    let mut too_large_error: Option<String> = None;
    let mut mode: &'static str = "unknown";
    let mut actual_preview_used = use_preview;
    let mut ttfb_ms: u64 = 0;
    let mut download_ms: u64 = 0;

    if is_external_http {
        if allow_disk_cache
            && let Some(bytes) = fetch_public_media_bytes_cached(
                &eng,
                &disk_cache,
                &raw_target_url,
                DIRECT_IMAGE_PREVIEW_MAX_BYTES,
            )
            .await
        {
            mode = "external_cached";
            actual_preview_used = false;
            downloaded_bytes = Some(bytes);
        }
    } else {
        // 0. Persistent disk cache check (STRICTLY non-E2EE & non-View-Once!)
        if allow_disk_cache && !rel_path.is_empty() {
            let dc = disk_cache.clone();
            let rp = rel_path.clone();
            if let Ok(Some(cached)) =
                tokio::task::spawn_blocking(move || dc.get(&rp, use_preview)).await
                && !cached.is_empty()
                && cached.len() <= DIRECT_IMAGE_PREVIEW_MAX_BYTES
                && detect_image_format_from_bytes(&cached).is_some()
            {
                mode = "disk_cache";
                downloaded_bytes = Some(cached);
            }
        }

        // 1. Direct pooled HTTP keep-alive fast-path on uncapped routes (avoids chunking + TLS close tax)
        if downloaded_bytes.is_none()
            && !is_e2ee
            && !rel_path.is_empty()
            && rel_path.starts_with("/uploads/")
            && !capped
        {
            match try_pooled_direct_upload_get(
                &eng,
                &rel_path,
                use_preview,
                DIRECT_IMAGE_PREVIEW_MAX_BYTES,
            )
            .await
            {
                DirectImageFetchResult::Ok {
                    bytes,
                    ttfb_ms: t_ttfb,
                    download_ms: t_dl,
                } => {
                    ttfb_ms = t_ttfb;
                    download_ms = t_dl;
                    mode = if use_preview {
                        "direct_keepalive_preview"
                    } else {
                        "direct_keepalive_full"
                    };
                    downloaded_bytes = Some(bytes);
                }
                DirectImageFetchResult::TooLarge { observed, limit } => {
                    too_large_error = Some(format!(
                        "Изображение слишком большое для предпросмотра ({} > {})",
                        format_bytes(observed),
                        format_bytes(limit as u64)
                    ));
                }
                DirectImageFetchResult::Fallback => {}
            }
        }

        // 2. Chunked preview fallback (handles anti-TSPU routes or failed direct request)
        if downloaded_bytes.is_none()
            && too_large_error.is_none()
            && !is_e2ee
            && !rel_path.is_empty()
        {
            let t_chunk = Instant::now();
            if let Ok(Ok(media)) = tokio::time::timeout(
                Duration::from_secs(15),
                eng.http().download_media(&rel_path, use_preview),
            )
            .await
                && !media.bytes.is_empty()
                && detect_image_format_from_bytes(&media.bytes).is_some()
            {
                download_ms = t_chunk.elapsed().as_millis() as u64;
                mode = if use_preview {
                    "chunk_preview"
                } else {
                    "chunk_full"
                };
                downloaded_bytes = Some(media.bytes);
            }
        }

        // 3. Full attachment / E2EE decryption fallback
        if downloaded_bytes.is_none() && too_large_error.is_none() {
            let t_full = Instant::now();
            if let Ok(Ok(dec)) = tokio::time::timeout(
                Duration::from_secs(25),
                eng.download_and_decrypt_attachment(&att, meta.as_ref()),
            )
            .await
                && !dec.bytes.is_empty()
            {
                download_ms = t_full.elapsed().as_millis() as u64;
                actual_preview_used = false;
                mode = if is_e2ee {
                    "e2ee_full"
                } else {
                    "full_fallback"
                };
                downloaded_bytes = Some(dec.bytes);
            }
        }
    }

    let Some(raw_bytes) = downloaded_bytes else {
        tracing::warn!(
            target: "astra_desktop::gif_perf",
            url_path = %rel_path,
            preview = use_preview,
            is_gif = is_gif,
            is_e2ee = is_e2ee,
            ttfb_ms = ttfb_ms,
            download_ms = download_ms,
            total_ms = total_start.elapsed().as_millis() as u64,
            origin = %origin,
            capped = capped,
            proxy_set = proxy_set,
            "media preview failed"
        );
        let _ = tx_c
            .send(DesktopCoreEvent::ImagePreviewFailed {
                cache_key,
                error: too_large_error.unwrap_or_else(|| {
                    "Не удалось скачать вложение (ошибка сети или таймаут)".into()
                }),
            })
            .await;
        return;
    };

    let mut bytes_len = raw_bytes.len();
    if allow_disk_cache && !is_external_http && mode != "disk_cache" {
        let cache_key_path = if mode == "full_fallback" {
            full_rel_path.clone()
        } else {
            rel_path.clone()
        };
        if !cache_key_path.is_empty() {
            let dc = disk_cache.clone();
            let bytes_copy = raw_bytes.clone();
            tokio::task::spawn_blocking(move || {
                dc.put(&cache_key_path, actual_preview_used, &bytes_copy);
            });
        }
    }

    let decode_start = Instant::now();
    let mut decode_res =
        tokio::task::spawn_blocking(move || decode_bounded_render_image(&raw_bytes, decode_limits))
            .await
            .map_err(|e| format!("Ошибка потока декодирования: {e}"))
            .and_then(|r| r);

    // If a ?preview=1 GIF response collapsed to 1 frame (or failed), fetch & decode the original GIF
    let need_full_gif_rescue = is_gif
        && actual_preview_used
        && allow_disk_cache
        && !is_external_http
        && !full_rel_path.is_empty()
        && decode_res.as_ref().is_ok_and(|img| img.frame_count() <= 1);
    if (need_full_gif_rescue
        || (is_gif
            && actual_preview_used
            && allow_disk_cache
            && !is_external_http
            && decode_res.is_err()))
        && let Some(full_bytes) = fetch_public_media_bytes_cached(
            &eng,
            &disk_cache,
            &full_rel_path,
            DIRECT_IMAGE_PREVIEW_MAX_BYTES,
        )
        .await
    {
        let full_len = full_bytes.len();
        if let Ok(Ok(full_render)) = tokio::task::spawn_blocking(move || {
            decode_bounded_render_image(&full_bytes, decode_limits)
        })
        .await
            && (full_render.frame_count() > 1 || decode_res.is_err())
        {
            bytes_len = full_len;
            mode = "gif_full_rescue";
            actual_preview_used = false;
            decode_res = Ok(full_render);
        }
    }
    let decode_ms = decode_start.elapsed().as_millis() as u64;

    match decode_res {
        Ok(render_img) => {
            let frames = render_img.frame_count();
            tracing::info!(
                target: "astra_desktop::gif_perf",
                url_path = %rel_path,
                mode = mode,
                preview = actual_preview_used,
                is_gif = is_gif,
                is_e2ee = is_e2ee,
                frames = frames,
                bytes = bytes_len,
                ttfb_ms = ttfb_ms,
                download_ms = download_ms,
                decode_ms = decode_ms,
                total_ms = total_start.elapsed().as_millis() as u64,
                origin = %origin,
                capped = capped,
                proxy_set = proxy_set,
                "media preview loaded"
            );
            let _ = tx_c
                .send(DesktopCoreEvent::ImagePreviewReady {
                    cache_key,
                    image: render_img,
                })
                .await;
        }
        Err(err) => {
            tracing::warn!(
                target: "astra_desktop::gif_perf",
                url_path = %rel_path,
                mode = mode,
                preview = actual_preview_used,
                is_gif = is_gif,
                is_e2ee = is_e2ee,
                bytes = bytes_len,
                error = %err,
                "media decode failed"
            );
            let _ = tx_c
                .send(DesktopCoreEvent::ImagePreviewFailed {
                    cache_key,
                    error: err,
                })
                .await;
        }
    }
}

fn decode_view_once_opened_payload(
    opened: astra_core::session::OpenedViewOncePayload,
) -> ViewOnceRevealedContent {
    let media = match opened.media_bytes {
        None => ViewOnceRevealedMedia::None,
        Some(bytes) => {
            let size_bytes = bytes.len();
            match classify_view_once_media_kind(&opened.mime_type, &opened.file_name, Some(&bytes))
            {
                ViewOnceMediaKind::Image => {
                    match decode_bounded_render_image(&bytes, RenderImageDecodeLimits::chat_media())
                    {
                        Ok(img) => ViewOnceRevealedMedia::Image(img),
                        Err(err) => ViewOnceRevealedMedia::GenericFile {
                            size_bytes,
                            decode_note: Some(format!(
                                "Не удалось декодировать изображение: {err}"
                            )),
                        },
                    }
                }
                ViewOnceMediaKind::Audio => match decode_audio_attachment_bytes(
                    &bytes,
                    &opened.file_name,
                    Some(&opened.mime_type),
                ) {
                    Ok(pcm) => ViewOnceRevealedMedia::Audio {
                        audio: Arc::new(pcm),
                        playback_key: format!(
                            "{VIEW_ONCE_PLAYBACK_KEY_PREFIX}{}",
                            opened.message_id
                        ),
                    },
                    Err(err) => ViewOnceRevealedMedia::GenericFile {
                        size_bytes,
                        decode_note: Some(format!("Не удалось декодировать аудио: {err}")),
                    },
                },
                ViewOnceMediaKind::Video => match decode_video_note_attachment_bytes(
                    &bytes,
                    &opened.file_name,
                    Some(&opened.mime_type),
                ) {
                    Ok(decoded) => {
                        let mut frames = Vec::with_capacity(decoded.frames.len());
                        for f in decoded.frames {
                            if let Some(ri) = bgra_to_render_image(f.width, f.height, f.bgra) {
                                frames.push((f.timestamp_ms, ri));
                            }
                        }
                        if frames.is_empty() {
                            ViewOnceRevealedMedia::GenericFile {
                                size_bytes,
                                decode_note: Some("Предпросмотр видеопотока недоступен.".into()),
                            }
                        } else {
                            ViewOnceRevealedMedia::Video {
                                duration_sec: decoded.duration_sec,
                                frames,
                                audio: decoded.audio.map(Arc::new),
                                playback_key: format!(
                                    "{VIEW_ONCE_PLAYBACK_KEY_PREFIX}{}",
                                    opened.message_id
                                ),
                            }
                        }
                    }
                    Err(err) => ViewOnceRevealedMedia::GenericFile {
                        size_bytes,
                        decode_note: Some(format!("Предпросмотр этого видео недоступен: {err}")),
                    },
                },
                ViewOnceMediaKind::File | ViewOnceMediaKind::TextOnly => {
                    ViewOnceRevealedMedia::GenericFile {
                        size_bytes,
                        decode_note: None,
                    }
                }
            }
        }
    };
    ViewOnceRevealedContent {
        text: opened.text,
        file_name: opened.file_name,
        mime_type: opened.mime_type,
        author_preview: opened.author_preview,
        media,
    }
}

async fn fetch_attachment_bytes_with_disk_cache(
    eng: &AstraSessionEngine,
    disk_cache: &Arc<DiskMediaCache>,
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> Result<(Vec<u8>, String, Option<String>), String> {
    let is_e2ee = meta.is_some() || att.encrypted.unwrap_or(false);
    let allow_disk_cache = should_use_disk_cache_for_attachment(att, is_e2ee);
    let (clean_rel, _) = extract_upload_path_and_preview_flag(&att.url);
    let file_hint = meta
        .map(|m| m.name.clone())
        .or_else(|| att.file_name.clone())
        .unwrap_or_else(|| clean_rel.clone());
    let mime_hint = meta
        .map(|m| m.mime.clone())
        .or_else(|| att.file_type.clone());

    if allow_disk_cache && !clean_rel.is_empty() {
        let dc = disk_cache.clone();
        let rp = clean_rel.clone();
        if let Ok(Some(cached)) = tokio::task::spawn_blocking(move || dc.get(&rp, false)).await
            && !cached.is_empty()
        {
            return Ok((cached, file_hint, mime_hint));
        }
    }

    let dec = tokio::time::timeout(
        Duration::from_secs(30),
        eng.download_and_decrypt_attachment(att, meta),
    )
    .await
    .map_err(|_| "Таймаут загрузки медиавложения".to_string())?
    .map_err(|e| e.to_string())?;

    if allow_disk_cache && !clean_rel.is_empty() && !dec.bytes.is_empty() {
        let dc = disk_cache.clone();
        let rp = clean_rel;
        let copy = dec.bytes.clone();
        tokio::task::spawn_blocking(move || dc.put(&rp, false, &copy));
    }
    Ok((dec.bytes, dec.file_name, Some(dec.mime_type)))
}

#[allow(clippy::too_many_arguments)]
async fn spawn_voice_note_load(
    eng: AstraSessionEngine,
    disk_cache: Arc<DiskMediaCache>,
    sem: Arc<tokio::sync::Semaphore>,
    tx_c: async_channel::Sender<DesktopCoreEvent>,
    cache_key: String,
    att: NexusAttachment,
    meta: Option<E2eeAttachmentMetaItem>,
) {
    let Ok(_permit) = sem.acquire_owned().await else {
        let _ = tx_c
            .send(DesktopCoreEvent::VoiceNoteFailed {
                cache_key,
                error: "Отменено".into(),
            })
            .await;
        return;
    };
    let fetched =
        fetch_attachment_bytes_with_disk_cache(&eng, &disk_cache, &att, meta.as_ref()).await;
    let res = match fetched {
        Ok((bytes, fname, mime)) => tokio::task::spawn_blocking(move || {
            let audio = decode_audio_attachment_bytes(&bytes, &fname, mime.as_deref())?;
            let waveform: Arc<[f32]> =
                Arc::from(compute_rms_waveform_bars(&audio, VOICE_WAVEFORM_BAR_COUNT));
            Ok((Arc::new(audio), waveform))
        })
        .await
        .map_err(|e| format!("Ошибка потока декодирования ГС: {e}"))
        .and_then(|r| r),
        Err(err) => Err(err),
    };
    match res {
        Ok((audio, waveform)) => {
            let _ = tx_c
                .send(DesktopCoreEvent::VoiceNoteLoaded {
                    cache_key,
                    audio,
                    waveform,
                })
                .await;
        }
        Err(error) => {
            let _ = tx_c
                .send(DesktopCoreEvent::VoiceNoteFailed { cache_key, error })
                .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_video_note_load(
    eng: AstraSessionEngine,
    disk_cache: Arc<DiskMediaCache>,
    sem: Arc<tokio::sync::Semaphore>,
    tx_c: async_channel::Sender<DesktopCoreEvent>,
    cache_key: String,
    att: NexusAttachment,
    meta: Option<E2eeAttachmentMetaItem>,
    autoplay: bool,
) {
    let Ok(_permit) = sem.acquire_owned().await else {
        let _ = tx_c
            .send(DesktopCoreEvent::VideoNoteFailed {
                cache_key,
                error: "Отменено".into(),
            })
            .await;
        return;
    };
    let fetched =
        fetch_attachment_bytes_with_disk_cache(&eng, &disk_cache, &att, meta.as_ref()).await;
    let res = match fetched {
        Ok((bytes, fname, mime)) => tokio::task::spawn_blocking(move || {
            let decoded = decode_video_note_attachment_bytes(&bytes, &fname, mime.as_deref())?;
            let mut frames = Vec::with_capacity(decoded.frames.len());
            for frame in decoded.frames {
                if let Some(ri) = bgra_to_render_image(frame.width, frame.height, frame.bgra) {
                    frames.push((frame.timestamp_ms, ri));
                }
            }
            if frames.is_empty() {
                return Err("Не удалось подготовить кадры кружка".into());
            }
            Ok((decoded.duration_sec, frames, decoded.audio.map(Arc::new)))
        })
        .await
        .map_err(|e| format!("Ошибка потока декодирования кружка: {e}"))
        .and_then(|r| r),
        Err(err) => Err(err),
    };
    match res {
        Ok((duration_sec, frames, audio)) => {
            let _ = tx_c
                .send(DesktopCoreEvent::VideoNoteLoaded {
                    cache_key,
                    duration_sec,
                    frames,
                    audio,
                    autoplay,
                })
                .await;
        }
        Err(error) => {
            let _ = tx_c
                .send(DesktopCoreEvent::VideoNoteFailed { cache_key, error })
                .await;
        }
    }
}

fn preview_mode_is_connected(screen: &AppScreen) -> bool {
    matches!(
        screen,
        AppScreen::Workspace(ws) if ws.voice_ui.preview_mode.is_some()
    )
}

pub(crate) fn lookup_cached_avatar(
    user: Option<&NexusUser>,
    fallback_raw: &str,
    avatar_cache: &HashMap<String, Arc<Image>>,
) -> Option<Arc<Image>> {
    resolve_cached_avatar_key(user, fallback_raw).and_then(|key| avatar_cache.get(&key).cloned())
}

fn compute_media_preview_box(width: Option<u32>, height: Option<u32>) -> (f32, f32) {
    const MAX_W: f32 = 340.0;
    const MAX_H: f32 = 260.0;
    const MIN_W: f32 = 140.0;
    const MIN_H: f32 = 96.0;
    match (width.filter(|&w| w > 0), height.filter(|&h| h > 0)) {
        (Some(w), Some(h)) => {
            let fw = w as f32;
            let fh = h as f32;
            let scale = (MAX_W / fw).min(MAX_H / fh).min(1.0);
            (
                (fw * scale).clamp(MIN_W, MAX_W),
                (fh * scale).clamp(MIN_H, MAX_H),
            )
        }
        _ => (340.0, 220.0),
    }
}

fn compute_media_preview_box_for_count(
    width: Option<u32>,
    height: Option<u32>,
    preview_count: usize,
) -> (f32, f32) {
    if preview_count <= 1 {
        return compute_media_preview_box(width, height);
    }
    const MAX_W: f32 = 216.0;
    const MAX_H: f32 = 180.0;
    const MIN_W: f32 = 116.0;
    const MIN_H: f32 = 92.0;
    match (width.filter(|&w| w > 0), height.filter(|&h| h > 0)) {
        (Some(w), Some(h)) => {
            let fw = w as f32;
            let fh = h as f32;
            let scale = (MAX_W / fw).min(MAX_H / fh).min(1.0);
            (
                (fw * scale).clamp(MIN_W, MAX_W),
                (fh * scale).clamp(MIN_H, MAX_H),
            )
        }
        _ => (200.0, 156.0),
    }
}

fn is_near_timeline_bottom(offset_y: f32, max_offset_y: f32, threshold_px: f32) -> bool {
    max_offset_y <= 1.0 || (max_offset_y + offset_y) <= threshold_px
}

fn format_short_hhmm(ms: i64) -> String {
    let (_, _, _, hh, mm, _) = unix_ms_to_utc_ymdhms(ms);
    format!("{hh:02}:{mm:02}")
}

fn format_header_timestamp(msg_ms: i64, now_ms: i64) -> String {
    let (y, m, d, hh, mm, _) = unix_ms_to_utc_ymdhms(msg_ms);
    let msg_day = msg_ms.div_euclid(86_400_000);
    let now_day = now_ms.div_euclid(86_400_000);
    if msg_day == now_day {
        format!("Сегодня, {hh:02}:{mm:02}")
    } else if msg_day + 1 == now_day {
        format!("Вчера, {hh:02}:{mm:02}")
    } else {
        format!("{d:02}.{m:02}.{y} {hh:02}:{mm:02}")
    }
}

fn format_day_divider(msg_ms: i64, now_ms: i64) -> String {
    let msg_day = msg_ms.div_euclid(86_400_000);
    let now_day = now_ms.div_euclid(86_400_000);
    if msg_day == now_day {
        return "Сегодня".to_string();
    }
    if msg_day + 1 == now_day {
        return "Вчера".to_string();
    }
    let (y, m, d, _, _, _) = unix_ms_to_utc_ymdhms(msg_ms);
    let month_name = match m {
        1 => "января",
        2 => "февраля",
        3 => "марта",
        4 => "апреля",
        5 => "мая",
        6 => "июня",
        7 => "июля",
        8 => "августа",
        9 => "сентября",
        10 => "октября",
        11 => "ноября",
        _ => "декабря",
    };
    format!("{d} {month_name} {y}")
}

fn should_group_message(prev: Option<&NexusMessage>, curr: &NexusMessage) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    if prev.user_id != curr.user_id
        || curr.reply_to.is_some()
        || curr.forwarded_from.is_some()
        || curr.call_info.is_some()
        || curr.poll.is_some()
        || prev.call_info.is_some()
    {
        return false;
    }
    if (curr.timestamp - prev.timestamp).abs() > 5 * 60 * 1000 {
        return false;
    }
    let (py, pm, pd, _, _, _) = unix_ms_to_utc_ymdhms(prev.timestamp);
    let (cy, cm, cd, _, _, _) = unix_ms_to_utc_ymdhms(curr.timestamp);
    (py, pm, pd) == (cy, cm, cd)
}

pub(crate) fn update_source_label(source: UpdateSourceKind) -> &'static str {
    match source {
        UpdateSourceKind::GitHubReleases => "GitHub Releases",
        UpdateSourceKind::StaticMirror => "зеркало сервера",
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} Б")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} КБ", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} МБ", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn compact_origin_display(origin: &str) -> String {
    let trimmed = origin.trim();
    trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

pub(crate) const REALTIME_RECONNECT_GRACE_MS: i64 = 10_000;

pub(crate) fn next_realtime_connected_anchor(
    prev_connected: bool,
    now_connected: bool,
    prev_anchor_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    if now_connected || prev_connected {
        Some(now_ms)
    } else {
        prev_anchor_ms
    }
}

pub(crate) fn stabilized_realtime_status(
    connected: bool,
    raw_transport: &str,
    last_connected_ms: Option<i64>,
    last_transport: &str,
    now_ms: i64,
) -> (bool, String) {
    let trimmed = raw_transport.trim();
    if connected {
        return (
            true,
            if trimmed.is_empty() {
                "online".to_string()
            } else {
                trimmed.to_string()
            },
        );
    }
    if trimmed.starts_with("connecting") || trimmed.starts_with("reconnecting") {
        if last_connected_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= REALTIME_RECONNECT_GRACE_MS)
        {
            let fallback = if last_transport.trim().is_empty() {
                "polling"
            } else {
                last_transport.trim()
            };
            return (true, fallback.to_string());
        }
        return (false, "Переподключение…".to_string());
    }
    (false, "Оффлайн".to_string())
}

pub(crate) fn should_suppress_structured_body_text(
    body_text: &str,
    poll: Option<&NexusPoll>,
    has_game: bool,
) -> bool {
    let clean = body_text.trim().trim_start_matches(['📊', '🎮']).trim();
    if clean.is_empty() {
        return false;
    }
    let lower = clean.to_lowercase();
    if let Some(p) = poll {
        if lower.starts_with("опрос:")
            || lower.starts_with("poll:")
            || lower == "опрос"
            || lower == "poll"
        {
            return true;
        }
        let q_lower = p.question.trim().to_lowercase();
        if !q_lower.is_empty() && lower == q_lower {
            return true;
        }
    }
    has_game && (lower.starts_with("крестики-нолики") || lower.starts_with("tic-tac-toe"))
}

pub(crate) fn short_transport_badge(
    probe_in_flight: bool,
    capped: bool,
    rt_transport: &str,
) -> &'static str {
    if probe_in_flight {
        "Поиск..."
    } else if capped {
        "Anti-TSPU 16KB"
    } else if rt_transport.eq_ignore_ascii_case("polling") {
        "Polling"
    } else {
        "Alt-TLS"
    }
}

pub(crate) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_msg(id: &str, user_id: &str, ts: i64) -> NexusMessage {
        NexusMessage {
            id: id.into(),
            user_id: user_id.into(),
            timestamp: ts,
            ..Default::default()
        }
    }

    #[test]
    fn image_format_strips_query_and_detects_gifcache() {
        assert_eq!(
            image_format_from_mime_or_name("", "/uploads/cat.gif?preview=1"),
            Some(ImageFormat::Gif)
        );
        assert_eq!(
            image_format_from_mime_or_name("", "/gifcache/abc123?size=small#top"),
            Some(ImageFormat::Gif)
        );
        assert_eq!(
            image_format_from_mime_or_name("", "/gifcache/abc123.mp4"),
            None
        );
        assert_eq!(
            image_format_from_mime_or_name("image/webp; charset=binary", "/uploads/blob"),
            Some(ImageFormat::Webp)
        );
    }

    #[test]
    fn detect_image_format_from_magic_headers() {
        assert_eq!(
            detect_image_format_from_bytes(b"GIF89a\x01\x00\x01\x00"),
            Some(ImageFormat::Gif)
        );
        assert_eq!(
            detect_image_format_from_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            detect_image_format_from_bytes(b"\xFF\xD8\xFF\xE0\x00\x10JFIF"),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            detect_image_format_from_bytes(b"RIFF\x24\x00\x00\x00WEBP"),
            Some(ImageFormat::Webp)
        );
    }

    #[test]
    fn grouping_respects_author_window_day_and_replies() {
        let base_ts = 1_797_325_000_000i64;
        let a1 = dummy_msg("m1", "u1", base_ts);
        let a2 = dummy_msg("m2", "u1", base_ts + 60_000);
        assert!(should_group_message(Some(&a1), &a2));

        let mut a3_reply = dummy_msg("m3", "u1", base_ts + 90_000);
        a3_reply.reply_to = Some(ReplyToInfo::default());
        assert!(!should_group_message(Some(&a1), &a3_reply));

        let a4_late = dummy_msg("m4", "u1", base_ts + 6 * 60_000);
        assert!(!should_group_message(Some(&a1), &a4_late));

        let b1 = dummy_msg("m5", "u2", base_ts + 30_000);
        assert!(!should_group_message(Some(&a1), &b1));
    }

    #[test]
    fn compact_origin_and_short_badge_stay_single_line() {
        assert_eq!(
            compact_origin_display("https://arlekin.com.ru:8443/"),
            "arlekin.com.ru:8443"
        );
        assert!(!compact_origin_display("https://arlekin.com.ru:8443").contains('\n'));
        assert_eq!(short_transport_badge(false, true, "ws"), "Anti-TSPU 16KB");
    }

    #[test]
    fn media_preview_box_reserves_stable_height_with_and_without_dims() {
        assert_eq!(compute_media_preview_box(None, None), (340.0, 220.0));
        assert_eq!(
            compute_media_preview_box(Some(0), Some(100)),
            (340.0, 220.0)
        );
        let (w_land, h_land) = compute_media_preview_box(Some(1920), Some(1080));
        assert!((w_land - 340.0).abs() < 0.01);
        assert!((h_land - 191.25).abs() < 0.01);
        let (w_port, h_port) = compute_media_preview_box(Some(500), Some(1000));
        assert!((h_port - 260.0).abs() < 0.01);
        assert!((w_port - 140.0).abs() < 0.01); // min width clamp
    }

    #[test]
    fn sticky_bottom_detects_bottom_vs_scrolled_up() {
        assert!(is_near_timeline_bottom(0.0, 0.0, 64.0));
        assert!(is_near_timeline_bottom(-980.0, 1000.0, 64.0));
        assert!(!is_near_timeline_bottom(-500.0, 1000.0, 64.0));
    }

    #[test]
    fn realtime_hysteresis_smooths_brief_reconnect_drops() {
        let now = 50_000;
        assert_eq!(
            stabilized_realtime_status(true, "polling", Some(40_000), "polling", now),
            (true, "polling".to_string())
        );
        // Brief reconnect under 10s grace keeps last stable transport
        assert_eq!(
            stabilized_realtime_status(
                false,
                "reconnecting (network timeout)",
                Some(45_000),
                "polling",
                now
            ),
            (true, "polling".to_string())
        );
        // Stale reconnect beyond 10s surfaces reconnecting state cleanly
        assert_eq!(
            stabilized_realtime_status(false, "connecting", Some(30_000), "polling", now),
            (false, "Переподключение…".to_string())
        );
        assert_eq!(
            stabilized_realtime_status(false, "disconnected", Some(49_000), "polling", now),
            (false, "Оффлайн".to_string())
        );
    }

    #[test]
    fn realtime_hysteresis_anchors_drop_after_long_idle_and_expires_after_grace() {
        // Connected while active, then 2 hours of idle with no state events (anchor = 1_000).
        let anchor_idle = next_realtime_connected_anchor(false, true, None, 1_000);
        assert_eq!(anchor_idle, Some(1_000));

        // Brief ping/reconnect drop after 2 hours idle: true -> false transition anchors NOW
        // so the 10s grace window starts at the drop rather than instantly failing on stale 1_000.
        let drop_time = 7_200_000;
        let anchor_on_drop = next_realtime_connected_anchor(true, false, anchor_idle, drop_time);
        assert_eq!(anchor_on_drop, Some(drop_time));
        assert_eq!(
            stabilized_realtime_status(
                false,
                "reconnecting (ping timeout)",
                anchor_on_drop,
                "ws",
                drop_time + 300,
            ),
            (true, "ws".to_string())
        );

        // Subsequent reconnect error while still dropped preserves the initial drop anchor.
        let anchor_retry =
            next_realtime_connected_anchor(false, false, anchor_on_drop, drop_time + 4_000);
        assert_eq!(anchor_retry, Some(drop_time));
        assert_eq!(
            stabilized_realtime_status(false, "connecting", anchor_retry, "ws", drop_time + 4_000,),
            (true, "ws".to_string())
        );

        // Once grace expires (>10s since drop), indicator cleanly shows Reconnecting.
        assert_eq!(
            stabilized_realtime_status(
                false,
                "reconnecting (dns)",
                anchor_retry,
                "ws",
                drop_time + REALTIME_RECONNECT_GRACE_MS + 150,
            ),
            (false, "Переподключение…".to_string())
        );
    }

    #[test]
    fn structured_body_text_suppression_hides_poll_and_game_duplicates() {
        let poll = NexusPoll {
            question: "Куда идём?".into(),
            ..Default::default()
        };
        assert!(should_suppress_structured_body_text(
            "Опрос: Куда идём?",
            Some(&poll),
            false
        ));
        assert!(should_suppress_structured_body_text(
            "📊 Опрос: Куда идём?",
            Some(&poll),
            false
        ));
        assert!(should_suppress_structured_body_text(
            "Куда идём?",
            Some(&poll),
            false
        ));
        assert!(!should_suppress_structured_body_text(
            "Выберите вариант выше",
            Some(&poll),
            false
        ));
        assert!(should_suppress_structured_body_text(
            "Крестики-нолики: Arlekin вызывает на дуэль!",
            None,
            true
        ));
        assert!(!should_suppress_structured_body_text(
            "Крестики-нолики отличная игра",
            None,
            false
        ));
    }

    #[test]
    fn media_preview_target_strips_thumb_preview_query_and_respects_e2ee() {
        let mut att = NexusAttachment {
            url: "/uploads/gifcache/FtNmILM2m2QAAAAM__dog-cute-dog.gif".into(),
            thumb_url: Some(
                "/uploads/gifcache/FtNmILM2m2QAAAAM__dog-cute-dog.gif?preview=1".into(),
            ),
            file_name: Some("dog.gif".into()),
            file_type: Some("image/gif".into()),
            size: Some(728_996),
            ..Default::default()
        };
        assert_eq!(
            normalize_media_preview_target(&att, true, false),
            (
                "/uploads/gifcache/FtNmILM2m2QAAAAM__dog-cute-dog.gif".to_string(),
                true
            )
        );
        // E2EE never uses plaintext ?preview=1
        assert_eq!(
            normalize_media_preview_target(&att, true, true),
            (
                "/uploads/gifcache/FtNmILM2m2QAAAAM__dog-cute-dog.gif".to_string(),
                false
            )
        );
        // Even without thumbUrl, GIF uses ?preview=1 cleanly
        att.thumb_url = None;
        assert_eq!(
            normalize_media_preview_target(&att, true, false),
            (
                "/uploads/gifcache/FtNmILM2m2QAAAAM__dog-cute-dog.gif".to_string(),
                true
            )
        );
        // Stickers always skip ?preview=1 to preserve transparent WebP / animation
        let stk = NexusAttachment {
            url: "/uploads/stickers/stk_voice.webp?v=2".into(),
            thumb_url: Some("/uploads/stickers/stk_voice.webp?preview=1".into()),
            file_name: Some("sticker_stk_voice.webp".into()),
            file_type: Some("image/webp".into()),
            size: Some(88_000),
            ..Default::default()
        };
        assert_eq!(
            normalize_media_preview_target(&stk, false, false),
            ("/uploads/stickers/stk_voice.webp".to_string(), false)
        );
        assert!(is_sticker_filename_caption(
            "sticker_stk_voice.webp",
            &stk,
            None
        ));
        assert!(is_sticker_filename_caption(
            "📎 sticker_stk_voice.webp",
            &stk,
            None
        ));
        assert!(!is_sticker_filename_caption("классный стикер!", &stk, None));

        let no_ext_gif = NexusAttachment {
            url: "/uploads/gifcache/abc123_clip".into(),
            thumb_url: Some("/uploads/gifcache/abc123_clip?preview=1".into()),
            file_name: Some("reaction".into()),
            file_type: None,
            ..Default::default()
        };
        let detected = detect_attachment_image_format(&no_ext_gif, None);
        assert_eq!(detected, Some(ImageFormat::Gif));
        assert!(is_gif_attachment(&no_ext_gif, None, ImageFormat::Webp));

        let url_ext_gif = NexusAttachment {
            url: "https://media.example.com/funny/cat.gif".into(),
            file_name: Some("clip".into()),
            file_type: None,
            ..Default::default()
        };
        assert_eq!(
            detect_attachment_image_format(&url_ext_gif, None),
            Some(ImageFormat::Gif)
        );
        assert!(is_gif_attachment(&url_ext_gif, None, ImageFormat::Png));
    }

    #[test]
    fn toast_classification_and_fade_curve_behave_cleanly() {
        assert_eq!(
            classify_toast_level("Ошибка отправки файла: timeout"),
            ToastLevel::Error
        );
        assert_eq!(
            classify_toast_level("Камера: нет доступа (E_ACCESSDENIED)"),
            ToastLevel::Error
        );
        assert_eq!(
            classify_toast_level("Опросы недоступны в секретных E2EE-чатах"),
            ToastLevel::Warning
        );
        assert_eq!(
            classify_toast_level("Запись голосового отменена"),
            ToastLevel::Warning
        );
        assert_eq!(
            classify_toast_level("Офлайн-режим (кэш SQLite WAL) • ожидание связи..."),
            ToastLevel::Warning
        );
        assert_eq!(
            classify_toast_level("✨ Шумоподавление RNNoise включено"),
            ToastLevel::Success
        );
        assert_eq!(
            classify_toast_level("Шумоподавление RNNoise выключено"),
            ToastLevel::Info
        );
        assert_eq!(
            classify_toast_level("Клавиша Push-to-Talk: CapsLock"),
            ToastLevel::Success
        );
        assert_eq!(
            classify_toast_level("Подключение к голосовому каналу..."),
            ToastLevel::Info
        );

        assert_eq!(toast_opacity_at(0), 1.0);
        assert_eq!(toast_opacity_at(TOAST_HOLD_MS - 1), 1.0);
        let mid = toast_opacity_at(TOAST_HOLD_MS + TOAST_FADE_MS / 2);
        assert!(mid > 0.45 && mid < 0.55, "mid fade opacity={mid}");
        assert_eq!(toast_opacity_at(TOAST_TOTAL_MS), 0.0);
        assert_eq!(toast_opacity_at(TOAST_TOTAL_MS + 500), 0.0);
    }

    #[test]
    fn e2ee_pin_preview_never_exposes_decrypted_plaintext() {
        assert_eq!(
            pin_preview_text_for_message(true, false, "секретный ключ 12345"),
            "🔒 Зашифрованное сообщение"
        );
        assert_eq!(
            pin_preview_text_for_message(false, true, "e2ee сообщение"),
            "🔒 Зашифрованное сообщение"
        );
        let long_plain = "а".repeat(120);
        let regular = pin_preview_text_for_message(false, false, &long_plain);
        assert_eq!(regular.chars().count(), 90);
    }

    #[test]
    fn voice_state_transition_toast_suppresses_mute_deafen_spam() {
        let connected = VoiceConnectionState::Connected {
            room_id: "voice-1".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 20,
        };
        let connected_muted = VoiceConnectionState::Connected {
            room_id: "voice-1".into(),
            muted: true,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 20,
        };
        let connecting = VoiceConnectionState::Connecting {
            room_id: "voice-1".into(),
        };
        let reconnecting = VoiceConnectionState::Reconnecting {
            room_id: "voice-1".into(),
            muted: true,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
        };

        assert!(voice_state_transition_toast(&connecting, &connected).is_some());
        assert_eq!(
            voice_state_transition_toast(&connected, &connected_muted),
            None
        );
        assert_eq!(
            voice_state_transition_toast(&connected_muted, &reconnecting).map(|(_, l)| l),
            Some(ToastLevel::Warning)
        );
        assert_eq!(
            voice_state_transition_toast(&reconnecting, &reconnecting),
            None
        );
        assert_eq!(
            voice_state_transition_toast(&reconnecting, &connected).map(|(_, l)| l),
            Some(ToastLevel::Success)
        );
    }

    #[test]
    fn voice_state_event_filter_drops_stale_leave_and_room_switch_events() {
        let connecting_b = VoiceConnectionState::Connecting {
            room_id: "voice-b".into(),
        };
        let connecting_c = VoiceConnectionState::Connecting {
            room_id: "voice-c".into(),
        };
        let connected_a = VoiceConnectionState::Connected {
            room_id: "voice-a".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 12,
        };
        let connected_b = VoiceConnectionState::Connected {
            room_id: "voice-b".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 12,
        };
        let connected_c = VoiceConnectionState::Connected {
            room_id: "voice-c".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 12,
        };

        // Leave -> Join B: late Disconnected must NOT stomp Connecting { voice-b }.
        assert!(!should_apply_voice_state_event(
            &connecting_b,
            Some("voice-b"),
            &VoiceConnectionState::Disconnected,
        ));
        // Rapid A -> B -> C: late events for A or B must be dropped once C is expected.
        assert!(!should_apply_voice_state_event(
            &connecting_c,
            Some("voice-c"),
            &connected_a,
        ));
        assert!(!should_apply_voice_state_event(
            &connecting_c,
            Some("voice-c"),
            &connected_b,
        ));
        // Join A -> Leave: late Connected/Failed after Disconnected must be dropped.
        assert!(!should_apply_voice_state_event(
            &VoiceConnectionState::Disconnected,
            None,
            &connected_a,
        ));
        assert!(!should_apply_voice_state_event(
            &VoiceConnectionState::Disconnected,
            None,
            &VoiceConnectionState::Failed("late".into()),
        ));
        // Matching room Connecting -> Connected applies cleanly.
        assert!(should_apply_voice_state_event(
            &connecting_c,
            Some("voice-c"),
            &connected_c,
        ));
        // Explicit Disconnected while Connected applies.
        assert!(should_apply_voice_state_event(
            &connected_c,
            Some("voice-c"),
            &VoiceConnectionState::Disconnected,
        ));
    }

    #[test]
    fn ringing_call_timeout_respects_40s_limit_and_preview_mode() {
        assert!(!should_timeout_ringing_call(Some(39), true, false));
        assert!(should_timeout_ringing_call(Some(40), true, false));
        assert!(!should_timeout_ringing_call(Some(60), false, false));
        assert!(!should_timeout_ringing_call(Some(60), true, true));
        assert!(!should_timeout_ringing_call(None, true, false));
    }

    #[test]
    fn prepare_picked_profile_avatar_validates_png_animated_gif_and_errors() {
        use image::{Delay, Frame, ImageEncoder, RgbaImage};

        // 1. Valid PNG
        let mut png_bytes = Vec::new();
        let img = RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 128, 255]));
        image::codecs::png::PngEncoder::new(&mut png_bytes)
            .write_image(&img, 4, 4, image::ExtendedColorType::Rgba8)
            .unwrap();
        let picked_png = prepare_picked_profile_avatar("photo.bin".into(), png_bytes).unwrap();
        assert_eq!(picked_png.upload_file.file_name, "photo.png");
        assert_eq!(picked_png.upload_file.mime_type, "image/png");
        assert!(!picked_png.is_animated);
        assert_eq!(picked_png.preview_image.format(), ImageFormat::Png);

        // 2. Valid 2-frame animated GIF with mismatched extension normalized to .gif + image/gif
        let mut gif_bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif_bytes);
            enc.encode_frames([
                Frame::from_parts(
                    RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ),
                Frame::from_parts(
                    RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ),
            ])
            .unwrap();
        }
        let picked_gif =
            prepare_picked_profile_avatar("anim_avatar.png".into(), gif_bytes).unwrap();
        assert_eq!(picked_gif.upload_file.file_name, "anim_avatar.gif");
        assert_eq!(picked_gif.upload_file.mime_type, "image/gif");
        assert!(picked_gif.is_animated);
        assert_eq!(picked_gif.preview_image.format(), ImageFormat::Gif);

        // 3. Error cases: empty, oversize > 12 MB, corrupt
        assert!(prepare_picked_profile_avatar("empty.png".into(), vec![]).is_err());
        let too_big = vec![0u8; MAX_PROFILE_AVATAR_BYTES + 1];
        assert!(prepare_picked_profile_avatar("huge.png".into(), too_big).is_err());
        assert!(prepare_picked_profile_avatar("bad.png".into(), b"not-an-image".to_vec()).is_err());
    }

    #[test]
    fn lookup_cached_avatar_resolves_local_draft_without_user() {
        let mut cache = HashMap::new();
        let img = Arc::new(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3, 4]));
        cache.insert("local-avatar://draft-99".to_string(), img.clone());

        let hit = lookup_cached_avatar(None, "local-avatar://draft-99", &cache);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().id(), img.id());
        assert!(lookup_cached_avatar(None, "local-avatar://missing", &cache).is_none());
    }

    #[test]
    fn edit_and_delete_permissions_matrix() {
        let own_plain = NexusMessage {
            id: "m_1".into(),
            user_id: "usr_me".into(),
            text: "Привет".into(),
            ..Default::default()
        };
        assert!(can_edit_workspace_message(
            &own_plain,
            "usr_me",
            "Привет",
            false
        ));
        assert!(can_delete_workspace_message(&own_plain, "usr_me"));

        let peer_msg = NexusMessage {
            id: "m_2".into(),
            user_id: "usr_bob".into(),
            text: "Чужое".into(),
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &peer_msg,
            "usr_me",
            "Чужое",
            false
        ));
        assert!(!can_delete_workspace_message(&peer_msg, "usr_me"));

        let tmp_failed = NexusMessage {
            id: "tmp_9".into(),
            user_id: "usr_me".into(),
            text: "Не ушло".into(),
            delivery_state: Some(DeliveryState::Failed),
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &tmp_failed,
            "usr_me",
            "Не ушло",
            false
        ));
        assert!(can_delete_workspace_message(&tmp_failed, "usr_me"));

        let vo_msg = NexusMessage {
            id: "m_vo".into(),
            user_id: "usr_me".into(),
            text: "Секрет".into(),
            view_once: Some(true),
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &vo_msg,
            "usr_me",
            "Секрет",
            false
        ));

        let call_msg = NexusMessage {
            id: "m_call".into(),
            user_id: "usr_me".into(),
            text: "Звонок".into(),
            call_info: Some(astra_core::models::CallInfoData {
                with_video: false,
                status: "ended".into(),
                duration_sec: 12,
                caller_name: "Me".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &call_msg,
            "usr_me",
            "Звонок",
            false
        ));

        let undecrypted_e2ee = NexusMessage {
            id: "m_e2ee_locked".into(),
            user_id: "usr_me".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            e2ee: Some(astra_core::models::E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "iv".into(),
                ct: "ct".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            decrypted_text: None,
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &undecrypted_e2ee,
            "usr_me",
            "🔒 Зашифрованное сообщение",
            false
        ));

        let sticker_only = NexusMessage {
            id: "m_stk".into(),
            user_id: "usr_me".into(),
            text: "sticker.webp".into(),
            ..Default::default()
        };
        assert!(!can_edit_workspace_message(
            &sticker_only,
            "usr_me",
            "sticker.webp",
            true
        ));
    }

    #[test]
    fn failed_delivery_tooltip_and_short_formatting() {
        assert_eq!(format_failed_delivery_short(None), "Не удалось отправить");
        assert_eq!(
            format_failed_delivery_short(Some("   ")),
            "Не удалось отправить"
        );
        assert_eq!(
            format_failed_delivery_tooltip(None),
            "Не удалось доставить сообщение.\nНажмите «Повторить» или «Удалить»."
        );

        let long_err = "HTTP 503: Сервер временно недоступен из-за высокой нагрузки на шлюз";
        let short = format_failed_delivery_short(Some(long_err));
        assert!(short.chars().count() <= 48);
        assert!(short.ends_with('…'));

        let full_tip = format_failed_delivery_tooltip(Some(long_err));
        assert!(full_tip.contains(long_err));
        assert!(full_tip.contains("Повторить"));
    }

    #[test]
    fn pagination_anchor_and_autoload_rearm_prevent_jump_and_loop() {
        // Unscrolled item at y = 2614 below viewport top 0 -> keeps item visibly at rel top 114
        let anchored_y = compute_anchored_scroll_y(0.0, 2_614.0, 114.0, 3_500.0);
        assert!((anchored_y - (-2_500.0)).abs() < 0.01);
        assert!((2_614.0 + anchored_y - 114.0).abs() < 0.01);

        // Centered jump puts normal item comfortably below floating header (114px)
        let centered_y = compute_centered_scroll_y(50.0, 700.0, 1_800.0, 44.0, 3_000.0, 114.0);
        let vis_top = 1_800.0 + centered_y - 50.0;
        assert!((vis_top - 385.0).abs() < 0.01);

        // Tall item (height = 650px) is clamped so top still clears floating header (>= 126px)
        let tall_y = compute_centered_scroll_y(0.0, 700.0, 1_500.0, 650.0, 3_000.0, 114.0);
        let tall_vis_top = 1_500.0 + tall_y;
        assert!((tall_vis_top - 126.0).abs() < 0.01);

        // Rearm latch blocks immediate or 2-second loop even at scroll top
        let mut guard = AutoloadGuardParams {
            max_scroll_y: 420.0,
            scroll_off_y: 0.0,
            now_ms: 10_000,
            last_autoload_ms: 5_000,
            autoload_rearm_required: true,
            has_more: true,
            loading_older: false,
            has_messages: true,
            has_active_anchor_or_jump: false,
        };
        assert!(!should_trigger_autoload_older(&guard));

        guard.autoload_rearm_required = false;
        assert!(should_trigger_autoload_older(&guard));

        guard.has_active_anchor_or_jump = true;
        assert!(!should_trigger_autoload_older(&guard));
    }

    #[test]
    fn highlight_fade_curve_and_reply_fallback_resolution() {
        assert!((highlight_intensity_at(0) - 1.0).abs() < 1e-4);
        assert!((highlight_intensity_at(MSG_HIGHLIGHT_HOLD_MS) - 1.0).abs() < 1e-4);
        let mid_fade = highlight_intensity_at(MSG_HIGHLIGHT_HOLD_MS + MSG_HIGHLIGHT_FADE_MS / 2);
        assert!(mid_fade > 0.45 && mid_fade < 0.55);
        assert_eq!(highlight_intensity_at(MSG_HIGHLIGHT_TOTAL_MS), 0.0);
        assert_eq!(highlight_intensity_at(MSG_HIGHLIGHT_TOTAL_MS + 200), 0.0);

        let msgs = vec![
            NexusMessage {
                id: "m1".into(),
                user_id: "u1".into(),
                display_name: "Alice".into(),
                text: "Привет мир, старый ответ".into(),
                timestamp: 100,
                ..Default::default()
            },
            NexusMessage {
                id: "m2".into(),
                user_id: "u2".into(),
                display_name: "Bob".into(),
                text: "Ответ без id".into(),
                timestamp: 200,
                ..Default::default()
            },
        ];

        let with_id = ReplyToInfo {
            id: Some(" m_explicit ".into()),
            author_name: "Alice".into(),
            snippet: "Привет".into(),
        };
        assert_eq!(
            resolve_reply_target_id(&with_id, &msgs, "m2").as_deref(),
            Some("m_explicit")
        );

        let without_id = ReplyToInfo {
            id: None,
            author_name: "Alice".into(),
            snippet: "старый ответ".into(),
        };
        assert_eq!(
            resolve_reply_target_id(&without_id, &msgs, "m2").as_deref(),
            Some("m1")
        );
    }

    #[test]
    fn merge_search_results_deduplicates_and_prefers_decrypted_e2ee() {
        let srv_stub = NexusMessage {
            id: "m_e2ee".into(),
            channel_id: "dm:u1:u2".into(),
            user_id: "u2".into(),
            display_name: "Bob".into(),
            text: "🔒 Зашифрованное сообщение".into(),
            timestamp: 500,
            e2ee: Some(astra_core::models::E2eeEnvelope {
                alg: "P256-AES256GCM".into(),
                iv: "iv".into(),
                ct: "ct".into(),
                sender_pub: None,
                recipient_pub: None,
                envelopes: None,
            }),
            decrypted_text: None,
            ..Default::default()
        };
        let ram_decrypted = NexusMessage {
            decrypted_text: Some("секретный план".into()),
            ..srv_stub.clone()
        };
        let old_plain = NexusMessage {
            id: "m_srv".into(),
            channel_id: "general".into(),
            user_id: "u2".into(),
            display_name: "Bob".into(),
            text: "план на завтра".into(),
            timestamp: 200,
            ..Default::default()
        };
        let vo = NexusMessage {
            id: "m_vo".into(),
            text: "план разовый".into(),
            view_once: Some(true),
            timestamp: 900,
            ..Default::default()
        };

        let merged = merge_search_results(
            std::slice::from_ref(&ram_decrypted),
            &[srv_stub, old_plain, vo],
            10,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "m_e2ee");
        assert_eq!(merged[0].display_text(), "секретный план");
        assert_eq!(merged[1].id, "m_srv");

        let chs = vec![NexusChannel {
            id: "general".into(),
            name: "основной".into(),
            kind: "text".into(),
            ..Default::default()
        }];
        let mut users = HashMap::new();
        users.insert(
            "u2".into(),
            NexusUser {
                id: "u2".into(),
                username: "bob".into(),
                display_name: "Боб".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_search_channel_label("general", &chs, &users, "u1"),
            "#основной"
        );
        assert_eq!(
            resolve_search_channel_label("dm:u2:u1", &chs, &users, "u1"),
            "@Боб"
        );
    }

    #[test]
    fn hover_reaction_toggle_and_poll_close_permissions() {
        let mut reactions: HashMap<String, Vec<String>> = HashMap::new();
        reactions.insert("👍".into(), vec!["u_other".into(), "u_me".into()]);
        reactions.insert("❤️".into(), vec!["u_other".into()]);

        assert!(!should_add_reaction(&reactions, "👍", "u_me"));
        assert!(should_add_reaction(&reactions, "❤️", "u_me"));
        assert!(should_add_reaction(&reactions, "🔥", "u_me"));

        let open_poll = NexusPoll {
            id: "p1".into(),
            closed: false,
            created_by: Some("u_creator".into()),
            ..Default::default()
        };
        assert!(can_close_poll(&open_poll, "u_me", "u_me", "user"));
        assert!(can_close_poll(&open_poll, "u_other", "u_creator", "user"));
        assert!(can_close_poll(&open_poll, "u_other", "u_admin", "admin"));
        assert!(can_close_poll(&open_poll, "u_other", "u_dev", "developer"));
        assert!(can_close_poll(&open_poll, "u_other", "u_mod", "moderator"));
        assert!(!can_close_poll(&open_poll, "u_other", "u_bob", "user"));
        assert!(!can_close_poll(&open_poll, "u_me", "", "admin"));

        let closed_poll = NexusPoll {
            closed: true,
            ..open_poll
        };
        assert!(!can_close_poll(&closed_poll, "u_me", "u_me", "admin"));
    }

    #[test]
    fn e2ee_slash_commands_evaluate_coin_roll_8ball_and_ignore_plain() {
        assert_eq!(
            evaluate_e2ee_slash_command("/coin", 0).as_deref(),
            Some("🪙 Бросок монетки: **Орёл**")
        );
        assert_eq!(
            evaluate_e2ee_slash_command(" /COIN ", 1).as_deref(),
            Some("🪙 Бросок монетки: **Решка**")
        );
        assert_eq!(
            evaluate_e2ee_slash_command("/roll", 41).as_deref(),
            Some("🎲 Случайное число (1–100): **42**")
        );
        assert_eq!(
            evaluate_e2ee_slash_command("/roll 20", 25).as_deref(),
            Some("🎲 Случайное число (1–20): **6**")
        );
        assert_eq!(
            evaluate_e2ee_slash_command("/roll 1", 9).as_deref(),
            Some("🎲 Случайное число (1–100): **10**")
        );

        let b_with_q = evaluate_e2ee_slash_command("/8ball Будет ли дождь?", 0).unwrap();
        assert!(b_with_q.starts_with("🔮 Магический шар («Будет ли дождь?»): **"));
        let b_no_q = evaluate_e2ee_slash_command("/8ball", 19).unwrap();
        assert_eq!(b_no_q, "🔮 Магический шар: **Весьма сомнительно**");

        assert!(evaluate_e2ee_slash_command("обычный текст", 0).is_none());
        assert!(evaluate_e2ee_slash_command("/coin_extra", 0).is_none());
    }

    #[test]
    fn multi_attachment_extraction_dedups_and_pairs_e2ee_meta() {
        let att_a = NexusAttachment {
            url: "/uploads/a.png".into(),
            file_name: Some("a.png".into()),
            size: Some(100),
            ..Default::default()
        };
        let att_b = NexusAttachment {
            url: "/uploads/b.png".into(),
            file_name: Some("b.png".into()),
            size: Some(200),
            ..Default::default()
        };
        let att_c = NexusAttachment {
            url: "/uploads/doc.pdf".into(),
            file_name: Some("doc.pdf".into()),
            size: Some(300),
            ..Default::default()
        };
        let msg = NexusMessage {
            id: "m_multi".into(),
            attachment: Some(att_a.clone()),
            attachments: Some(vec![att_a.clone(), att_b.clone(), att_c.clone()]),
            e2ee_att_meta: Some(vec![
                E2eeAttachmentMetaItem {
                    k: "k0".into(),
                    iv: "iv0".into(),
                    mime: "image/png".into(),
                    name: "secret_a.png".into(),
                    w: None,
                    h: None,
                    blur: None,
                    spoiler: None,
                },
                E2eeAttachmentMetaItem {
                    k: "k1".into(),
                    iv: "iv1".into(),
                    mime: "image/png".into(),
                    name: "secret_b.png".into(),
                    w: None,
                    h: None,
                    blur: None,
                    spoiler: None,
                },
            ]),
            ..Default::default()
        };

        let paired = message_attachments_with_meta(&msg);
        assert_eq!(paired.len(), 3);
        assert_eq!(paired[0].0.url, "/uploads/a.png");
        assert_eq!(paired[0].1.as_ref().unwrap().name, "secret_a.png");
        assert_eq!(paired[1].0.url, "/uploads/b.png");
        assert_eq!(paired[1].1.as_ref().unwrap().name, "secret_b.png");
        assert_eq!(paired[2].0.url, "/uploads/doc.pdf");
        assert!(paired[2].1.is_none());

        assert_eq!(
            primary_attachment_and_meta(&msg).unwrap().0.url,
            "/uploads/a.png"
        );
    }

    #[test]
    fn read_file_within_limit_checks_metadata_before_reading() {
        let dir = std::env::temp_dir().join(format!(
            "astra_limit_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let empty_p = dir.join("empty.bin");
        std::fs::write(&empty_p, b"").unwrap();
        let empty_err = read_file_within_limit(&empty_p, 16, "файл").unwrap_err();
        assert!(empty_err.contains("пуст"));

        let ok_p = dir.join("ok.bin");
        std::fs::write(&ok_p, b"hello world").unwrap();
        let read_ok = read_file_within_limit(&ok_p, 16, "файл").unwrap();
        assert_eq!(read_ok, b"hello world");

        let big_p = dir.join("big.bin");
        std::fs::write(&big_p, vec![1u8; 32]).unwrap();
        let big_err = read_file_within_limit(&big_p, 16, "файл").unwrap_err();
        assert!(big_err.contains("слишком большой"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dm_safety_info_cache_reuses_entry_and_invalidates_on_channel_key_or_explicit_clear() {
        let mut cache = DmSafetyInfoCache::default();
        let mut calls = 0usize;
        let sample = |ch: &str, pub_k: &str, verified: bool| DmSafetyInfo {
            channel_id: ch.to_string(),
            peer_user_id: "usr_bob".to_string(),
            peer_display_name: "Bob".to_string(),
            peer_public_key: pub_k.to_string(),
            my_public_key: "MY_PUB".to_string(),
            fingerprint: astra_core::crypto::compute_safety_fingerprint(
                "usr_a", "MY_PUB", "usr_bob", pub_k,
            ),
            pin_status: astra_core::store::PeerKeyPinStatus {
                key_changed: false,
                verified,
                previous_key: None,
            },
        };

        let k1 = DmSafetyCacheKey {
            channel_id: "dm:usr_a_usr_bob".into(),
            peer_user_id: "usr_bob".into(),
            peer_display_name: "Bob".into(),
            peer_public_key: "PUB_1".into(),
        };
        let first = cache.get_or_compute(k1.clone(), || {
            calls += 1;
            Some(sample("dm:usr_a_usr_bob", "PUB_1", false))
        });
        assert_eq!(calls, 1);
        assert!(!first.unwrap().pin_status.verified);

        // Same key across repeated frames reuses cached value without calling compute closure.
        let second = cache.get_or_compute(k1.clone(), || {
            calls += 1;
            Some(sample("dm:usr_a_usr_bob", "PUB_1", true))
        });
        assert_eq!(calls, 1);
        assert!(!second.unwrap().pin_status.verified);

        // Explicit invalidate forces recompute on next frame (e.g. after key verification).
        cache.invalidate();
        let third = cache.get_or_compute(k1, || {
            calls += 1;
            Some(sample("dm:usr_a_usr_bob", "PUB_1", true))
        });
        assert_eq!(calls, 2);
        assert!(third.unwrap().pin_status.verified);

        // Peer key rotation invalidates automatically even in the same DM channel.
        let k2 = DmSafetyCacheKey {
            channel_id: "dm:usr_a_usr_bob".into(),
            peer_user_id: "usr_bob".into(),
            peer_display_name: "Bob".into(),
            peer_public_key: "PUB_2".into(),
        };
        let fourth = cache.get_or_compute(k2, || {
            calls += 1;
            Some(sample("dm:usr_a_usr_bob", "PUB_2", false))
        });
        assert_eq!(calls, 3);
        assert_eq!(fourth.unwrap().peer_public_key, "PUB_2");
    }

    #[test]
    fn desired_call_tone_matches_ringing_and_stops_when_connecting_connected_or_preview() {
        let dc = VoiceConnectionState::Disconnected;
        assert_eq!(
            desired_call_tone(true, false, true, &dc, false),
            Some(CallToneKind::IncomingRing)
        );
        assert_eq!(
            desired_call_tone(false, true, true, &dc, false),
            Some(CallToneKind::OutgoingRingback)
        );
        // If ringing timed out / cancelled locally (`ringing_active = false`), tone must stop.
        assert_eq!(desired_call_tone(true, false, false, &dc, false), None);
        assert_eq!(desired_call_tone(false, true, false, &dc, false), None);
        // Never play call tones during UI preview mode or when Connecting / Connected.
        assert_eq!(desired_call_tone(true, false, true, &dc, true), None);
        assert_eq!(
            desired_call_tone(
                true,
                false,
                true,
                &VoiceConnectionState::Connecting {
                    room_id: "dm:1".into()
                },
                false
            ),
            None
        );
        assert_eq!(
            desired_call_tone(
                false,
                true,
                true,
                &VoiceConnectionState::Connected {
                    room_id: "dm:1".into(),
                    muted: false,
                    deafened: false,
                    camera_on: false,
                    screen_share_on: false,
                    noise_suppression: true,
                    ping_ms: 15,
                },
                false
            ),
            None
        );
    }

    #[test]
    fn message_toast_gating_respects_focus_and_muted_channels() {
        assert!(!should_show_message_toast(true, false));
        assert!(!should_show_message_toast(true, true));
        assert!(!should_show_message_toast(false, true));
        assert!(should_show_message_toast(false, false));
    }

    #[test]
    fn message_toast_formats_titles_and_redacts_private_or_encrypted_previews() {
        let base = IncomingMessageNotice {
            message_id: "m1".into(),
            channel_id: "general".into(),
            channel_name: "общий".into(),
            is_dm: false,
            sender_name: "Алиса".into(),
            preview_text: Some("Привет!\nКак   дела?".into()),
            is_e2ee: false,
            is_view_once: false,
            attachment_hint: None,
            hide_preview_from_account: false,
        };
        assert_eq!(
            format_message_toast_content(&base, false),
            (
                "Алиса • #общий".to_string(),
                "Привет! Как дела?".to_string()
            )
        );

        // Local or account preview-hiding replaces plaintext body
        assert_eq!(
            format_message_toast_content(&base, true),
            ("Алиса • #общий".to_string(), "Новое сообщение".to_string())
        );
        let mut account_hidden = base.clone();
        account_hidden.hide_preview_from_account = true;
        assert_eq!(
            format_message_toast_content(&account_hidden, false),
            ("Алиса • #общий".to_string(), "Новое сообщение".to_string())
        );

        // View-once never exposes plaintext or attachment type
        let mut view_once = base.clone();
        view_once.is_view_once = true;
        assert_eq!(
            format_message_toast_content(&view_once, false).1,
            "🔥 Одноразовое сообщение"
        );

        // DM title uses sender name; undecrypted E2EE is masked while decrypted E2EE honors hide_preview
        let mut e2ee_locked = base.clone();
        e2ee_locked.is_dm = true;
        e2ee_locked.is_e2ee = true;
        e2ee_locked.preview_text = None;
        assert_eq!(
            format_message_toast_content(&e2ee_locked, false),
            (
                "Алиса".to_string(),
                "🔒 Зашифрованное сообщение".to_string()
            )
        );

        let mut e2ee_dec = e2ee_locked.clone();
        e2ee_dec.preview_text = Some("Секрет".into());
        assert_eq!(
            format_message_toast_content(&e2ee_dec, false),
            ("Алиса".to_string(), "Секрет".to_string())
        );
        assert_eq!(
            format_message_toast_content(&e2ee_dec, true),
            (
                "Алиса".to_string(),
                "🔒 Зашифрованное сообщение".to_string()
            )
        );

        // Attachment-only message falls back to media label & Cyrillic truncation stays char-safe
        let mut att_only = base.clone();
        att_only.preview_text = None;
        att_only.attachment_hint = Some("🎤 Голосовое сообщение".into());
        assert_eq!(
            format_message_toast_content(&att_only, false).1,
            "🎤 Голосовое сообщение"
        );

        let mut long_cyrillic = base;
        long_cyrillic.preview_text = Some("Я".repeat(160));
        let truncated = format_message_toast_content(&long_cyrillic, false).1;
        assert_eq!(truncated.chars().count(), 141);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn dm_e2ee_status_distinguishes_valid_missing_invalid_keys_and_non_dm() {
        let mut state = AppState {
            current_user_id: Some("usr_a".into()),
            ..Default::default()
        };
        let dm_id = make_dm_channel_id("usr_a", "usr_b");

        assert_eq!(
            dm_e2ee_peer_key_status(&state, "general"),
            DmE2eeStatus::NotDm
        );

        // Missing peer user or empty key -> MissingPeerKey
        assert_eq!(
            dm_e2ee_peer_key_status(&state, &dm_id),
            DmE2eeStatus::MissingPeerKey
        );
        state.users.insert(
            "usr_b".into(),
            NexusUser {
                id: "usr_b".into(),
                e2ee_public_key: Some("   ".into()),
                ..Default::default()
            },
        );
        let st_missing = dm_e2ee_peer_key_status(&state, &dm_id);
        assert_eq!(st_missing, DmE2eeStatus::MissingPeerKey);
        assert_eq!(
            st_missing.banner_message(),
            Some("Сообщения в этом чате отправляются без E2EE (нет ключа собеседника)")
        );
        assert!(!is_channel_e2ee(&state, &dm_id));

        // Corrupt/invalid key -> InvalidPeerKey (must NEVER be treated as encrypted)
        state.users.get_mut("usr_b").unwrap().e2ee_public_key = Some("not-a-valid-p256-key".into());
        let st_invalid = dm_e2ee_peer_key_status(&state, &dm_id);
        assert_eq!(st_invalid, DmE2eeStatus::InvalidPeerKey);
        assert!(st_invalid.banner_message().is_some());
        assert!(!st_invalid.is_encrypted());
        assert!(!is_channel_e2ee(&state, &dm_id));

        // Valid generated P-256 SEC1 key -> Encrypted
        let peer_id = astra_core::crypto::E2eeIdentity::generate().unwrap();
        state.users.get_mut("usr_b").unwrap().e2ee_public_key =
            Some(peer_id.public_key_base64().to_string());
        let st_ok = dm_e2ee_peer_key_status(&state, &dm_id);
        assert_eq!(st_ok, DmE2eeStatus::Encrypted);
        assert_eq!(st_ok.banner_message(), None);
        assert!(is_channel_e2ee(&state, &dm_id));
    }

    #[test]
    fn unencrypted_dm_confirmation_gates_first_send_and_allows_after_confirm_or_key_added() {
        let mut state = AppState {
            current_user_id: Some("usr_a".into()),
            ..Default::default()
        };
        let dm_id = make_dm_channel_id("usr_a", "usr_b");
        let reversed_dm = "dm:usr_b_usr_a";
        let mut confirmed = HashSet::new();

        // Group/text channels never require unencrypted DM confirmation
        assert_eq!(
            needs_unencrypted_dm_confirmation(&state, "general", &confirmed),
            None
        );

        // First send in DM without peer key requires explicit confirmation
        assert_eq!(
            needs_unencrypted_dm_confirmation(&state, &dm_id, &confirmed),
            Some(DmE2eeStatus::MissingPeerKey)
        );
        assert_eq!(
            needs_unencrypted_dm_confirmation(&state, reversed_dm, &confirmed),
            Some(DmE2eeStatus::MissingPeerKey)
        );

        // After confirming the canonical DM channel, subsequent sends skip modal
        confirmed.insert(canonicalize_channel_id(reversed_dm));
        assert_eq!(
            needs_unencrypted_dm_confirmation(&state, &dm_id, &confirmed),
            None
        );

        // If peer later publishes a valid P-256 key, no confirmation is needed even in fresh map
        let fresh_confirmed = HashSet::new();
        let peer_id = astra_core::crypto::E2eeIdentity::generate().unwrap();
        state.users.insert(
            "usr_b".into(),
            NexusUser {
                id: "usr_b".into(),
                e2ee_public_key: Some(peer_id.public_key_base64().to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            needs_unencrypted_dm_confirmation(&state, &dm_id, &fresh_confirmed),
            None
        );
    }

    #[test]
    fn livekit_refresh_delay_computes_three_quarters_ttl_and_retry_backoff() {
        assert_eq!(compute_livekit_refresh_delay_secs(None, false), 1_350);
        assert_eq!(
            compute_livekit_refresh_delay_secs(Some(1_800), false),
            1_350
        );
        assert_eq!(compute_livekit_refresh_delay_secs(Some(600), false), 450);
        assert_eq!(compute_livekit_refresh_delay_secs(Some(40), false), 60);
        assert_eq!(
            compute_livekit_refresh_delay_secs(Some(3_600), false),
            1_350
        );

        // Failure triggers prompt 60s retry instead of waiting 22.5 minutes
        assert_eq!(compute_livekit_refresh_delay_secs(None, true), 60);
        assert_eq!(compute_livekit_refresh_delay_secs(Some(1_800), true), 60);
    }

    #[test]
    fn audio_device_fallback_toast_formats_switched_and_missing_devices() {
        assert_eq!(
            format_audio_device_fallback_toast(AudioDeviceDirection::Input, Some("Микрофон ПК")),
            (
                "Устройство отключено — переключено на Микрофон ПК".to_string(),
                ToastLevel::Warning
            )
        );
        assert_eq!(
            format_audio_device_fallback_toast(AudioDeviceDirection::Output, Some("Динамики")),
            (
                "Устройство отключено — переключено на Динамики".to_string(),
                ToastLevel::Warning
            )
        );
        assert_eq!(
            format_audio_device_fallback_toast(AudioDeviceDirection::Input, Some("   ")),
            (
                "Устройство ввода отключено — доступный микрофон не найден".to_string(),
                ToastLevel::Error
            )
        );
        assert_eq!(
            format_audio_device_fallback_toast(AudioDeviceDirection::Output, None),
            (
                "Устройство вывода отключено — доступные динамики не найдены".to_string(),
                ToastLevel::Error
            )
        );
    }

    #[test]
    fn video_note_format_resolver_preserves_mov_and_rejects_unsupported() {
        let mp4_bytes = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00";
        let qt_bytes = b"\x00\x00\x00\x14ftypqt  \x20\x05\x03\x00";

        assert_eq!(
            resolve_picked_video_note_format("clip.mov", &[]),
            Ok(("mov", "video/quicktime"))
        );
        assert_eq!(
            resolve_picked_video_note_format("clip.MP4", mp4_bytes),
            Ok(("mp4", "video/mp4"))
        );
        // QuickTime container header wins even if filename says .mp4
        assert_eq!(
            resolve_picked_video_note_format("mislabeled.mp4", qt_bytes),
            Ok(("mov", "video/quicktime"))
        );
        assert!(resolve_picked_video_note_format("clip.avi", mp4_bytes).is_err());
        assert!(resolve_picked_video_note_format("clip.mkv", mp4_bytes).is_err());

        assert_eq!(
            build_picked_video_note_upload_meta("clip.mov", "video/quicktime", 12, 1700000000),
            (
                "videonote_12s_1700000000.mov".into(),
                "video/quicktime".into()
            )
        );
        assert_eq!(
            build_picked_video_note_upload_meta("clip.mp4", "video/mp4", 999, 1700000001),
            ("videonote_60s_1700000001.mp4".into(), "video/mp4".into())
        );
    }

    #[test]
    fn settings_tab_refresh_plan_triggers_cameras_whenever_entering_voice_tab() {
        let voice_plan = settings_tab_refresh_plan(SettingsTab::VoiceVideo, false);
        assert_eq!(voice_plan.effective_tab, SettingsTab::VoiceVideo);
        assert!(voice_plan.refresh_camera_devices);
        assert!(voice_plan.refresh_audio_devices);
        assert!(!voice_plan.load_security_state);
        assert!(!voice_plan.load_server_health);

        let profile_plan = settings_tab_refresh_plan(SettingsTab::Profile, false);
        assert!(!profile_plan.refresh_camera_devices);
        assert!(!profile_plan.refresh_audio_devices);

        let appearance_plan = settings_tab_refresh_plan(SettingsTab::Appearance, true);
        assert!(!appearance_plan.refresh_camera_devices);

        let sec_plan = settings_tab_refresh_plan(SettingsTab::SecurityUpdates, false);
        assert!(sec_plan.load_security_state);
        assert!(!sec_plan.refresh_camera_devices);

        let admin_srv = settings_tab_refresh_plan(SettingsTab::ServerAudit, true);
        assert_eq!(admin_srv.effective_tab, SettingsTab::ServerAudit);
        assert!(admin_srv.load_server_health);
        assert!(!admin_srv.refresh_camera_devices);

        // Non-admin falling back from ServerAudit -> VoiceVideo must also refresh cameras
        let non_admin_fallback = settings_tab_refresh_plan(SettingsTab::ServerAudit, false);
        assert_eq!(non_admin_fallback.effective_tab, SettingsTab::VoiceVideo);
        assert!(non_admin_fallback.refresh_camera_devices);
        assert!(non_admin_fallback.refresh_audio_devices);
    }

    #[test]
    fn realtime_feedback_visibility_and_cache_keys_enforce_isolation() {
        let mut ticket = LocalFeedbackTicket {
            id: "fb_42".into(),
            user_id: "usr_alice".into(),
            username: "alice".into(),
            display_name: "Alice".into(),
            avatar: "🦊".into(),
            category: crate::ui::prefs::FeedbackCategory::Idea,
            status: FeedbackStatus::Open,
            text: "Test".into(),
            attachments: Vec::new(),
            replies: Vec::new(),
            created_at: 100,
            updated_at: 100,
            unread_by_user: false,
            unread_by_dev: true,
        };
        assert!(should_apply_realtime_feedback_ticket(
            &ticket,
            "usr_alice",
            false
        ));
        assert!(!should_apply_realtime_feedback_ticket(
            &ticket, "usr_bob", false
        ));
        assert!(should_apply_realtime_feedback_ticket(
            &ticket, "usr_dev", true
        ));

        ticket.id = "   ".into();
        assert!(!should_apply_realtime_feedback_ticket(
            &ticket, "usr_dev", true
        ));

        assert_eq!(
            feedback_attachment_cache_key("fb_42", "/uploads/shot.png"),
            "fb:fb_42:/uploads/shot.png"
        );
        assert_eq!(feedback_reply_owner_id("fb_42", 2, ""), "fb_42-r2");
        assert_eq!(feedback_reply_owner_id("fb_42", 2, "rep_9"), "rep_9");
    }

    #[tokio::test]
    async fn read_reqwest_body_bounded_enforces_content_length_and_chunked_streaming_limits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 2048];
                    let header_end = loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos;
                                }
                            }
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    match path {
                        "/ok" => {
                            let body = vec![0x42u8; 512];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&body).await;
                        }
                        "/big-cl" => {
                            let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            // Intentionally stop before sending 4096 bytes: Content-Length check
                            // must reject immediately without waiting for the body.
                        }
                        "/big-chunked" => {
                            let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let chunk1 = vec![b'a'; 700];
                            let chunk2 = vec![b'b'; 700];
                            let _ = sock
                                .write_all(format!("{:x}\r\n", chunk1.len()).as_bytes())
                                .await;
                            let _ = sock.write_all(&chunk1).await;
                            let _ = sock.write_all(b"\r\n").await;
                            let _ = sock
                                .write_all(format!("{:x}\r\n", chunk2.len()).as_bytes())
                                .await;
                            let _ = sock.write_all(&chunk2).await;
                            let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
                        }
                        _ => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        let ok_resp = client.get(format!("{base}/ok")).send().await.unwrap();
        let ok_bytes = read_reqwest_body_bounded(ok_resp, 1024).await.unwrap();
        assert_eq!(ok_bytes.len(), 512);

        let cl_resp = client.get(format!("{base}/big-cl")).send().await.unwrap();
        assert_eq!(
            read_reqwest_body_bounded(cl_resp, 1024).await,
            Err(BoundedBodyError::TooLarge {
                observed: 4096,
                limit: 1024,
            })
        );

        let chunked_resp = client
            .get(format!("{base}/big-chunked"))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            read_reqwest_body_bounded(chunked_resp, 1024).await,
            Err(BoundedBodyError::TooLarge { limit: 1024, .. })
        ));

        server.abort();
    }
}
