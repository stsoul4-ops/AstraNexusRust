use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    BoxShadow, Context, FontWeight, KeyDownEvent, LineCap, LineJoin, MouseButton, PathBuilder,
    PathStyle, Rgba, SharedString, StrokeOptions, div, point, prelude::*, px, rgb, rgba,
};
use parking_lot::Mutex;

use crate::ui::login::{
    QrInitCancelGuard, QrMatrixRender, copy_text_to_clipboard, render_qr_matrix_element,
};
use astra_core::crypto::E2EE_BACKUP_MIN_PASSPHRASE_CHARS;
use astra_core::models::{
    ActiveSessionRecord, DmPrivacy, NexusUser, RecoveryCodesStatus, TgProxyInfo,
    TgVerifyStartResponse, TwoFactorSetupPayload, TwoFactorStatus, UserTelegramStatus,
};

use crate::rtc::{VoiceConnectionState, camera_max_bitrate_bps_for_fps};
use crate::runtime::{DesktopCoreEvent, PickedAttachmentFile, TokioBridge};
use crate::ui::admin_modal::{AdminTab, render_server_health_section};
use crate::ui::avatar::{
    RoleBadgeVariant, extract_trusted_upload_path, is_staff_role, render_custom_title_badge,
    render_nexus_avatar, render_role_badge,
};
use crate::ui::prefs::{
    AccentColorId, AppearancePrefs, CUSTOM_BANNER_HINT, CameraFps, ChatCanvasMode, ChatWallpaperId,
    DEFAULT_PTT_HOTKEY, DesktopPrefsStore, EqPresetId, GlassPresetId, GlowColorPreset,
    KEY_APPEARANCE, KEY_VOICE_DSP, PROFILE_BANNERS, PTT_QUICK_PRESETS, ScreenShareFps,
    ScreenShareResolution, banner_gradient, camera_max_bitrate_bps, edit_text_on_key_down,
    format_hex_rgb, format_last_seen_label, parse_hex_rgb, screen_share_max_bitrate_bps,
};
use crate::ui::profile_modal::render_inlaid_banner_surface;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{
    AppScreen, AstraWorkspaceView, LiveWorkspaceState, UpdaterUiState, compact_origin_display,
    format_bytes, lookup_cached_avatar, short_transport_badge, stabilized_realtime_status,
    unix_now_ms, update_source_label,
};

const SETTINGS_MODAL_RADIUS_PX: f32 = 24.0;
const SETTINGS_SIDEBAR_PAD_PX: f32 = 12.0;
const SETTINGS_LOGOUT_RADIUS_PX: f32 = SETTINGS_MODAL_RADIUS_PX - SETTINGS_SIDEBAR_PAD_PX;

const AVATAR_EMOJIS: &[&str] = &[
    "🦊", "⚡", "🐺", "🐲", "🦁", "🦉", "👾", "🦅", "🦇", "🔥", "🔮", "❄️",
];

const STATUS_PRESETS: &[(&str, &str)] = &[
    ("⚡", "На связи"),
    ("🎮", "В игре"),
    ("💻", "Работаю"),
    ("☕", "На чилле"),
    ("🎧", "Слушаю музыку"),
    ("🌙", "Не беспокоить"),
];

const TITLE_SWATCHES: &[&str] = &[
    "#A855F7", "#38BDF8", "#10B981", "#F59E0B", "#EF4444", "#EC4899",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    VoiceVideo,
    Appearance,
    Profile,
    SecurityUpdates,
    ServerAudit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsInputField {
    ProfileDisplayName,
    ProfileStatusEmoji,
    ProfileStatusText,
    ProfileCustomTitle,
    AppearanceCursorGlowHex,
    AppearanceAmbientGlowHex,
    AppearanceWallpaperHex,
    SecurityCurPass,
    SecurityNewPass,
    SecurityConfirmPass,
    SecurityQrCode,
    TwoFaSetupPassword,
    TwoFaEnableCode,
    TwoFaDisablePassword,
    TwoFaDisableCode,
    RecoveryPassword,
    RecoveryTotpCode,
    E2eeExportPass,
    E2eeExportConfirm,
    E2eeImportPass,
    TgUnlinkPassword,
    TgUnlinkTotp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum E2eeBackupUiMode {
    #[default]
    Idle,
    ExportForm,
    ImportForm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSliderId {
    GlassClarity,
    GlassBlur,
    CursorGlow,
    AmbientGlow,
    WallpaperBrightness,
    WallpaperSpeed,
    VoiceInputGain,
    VoiceNsStrength,
    VoiceGate,
    VoiceEqLow,
    VoiceEqMid,
    VoiceEqHigh,
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveSliderDrag {
    pub id: SettingsSliderId,
    pub track_left_px: f32,
    pub track_width_px: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorTarget {
    CursorGlow,
    AmbientGlow,
    Wallpaper,
}

#[derive(Debug, Clone)]
pub struct SettingsModalState {
    pub open: bool,
    pub active_tab: SettingsTab,
    pub active_input: Option<SettingsInputField>,
    // Profile drafts
    pub display_name: String,
    pub avatar_emoji: String,
    pub custom_avatar_url: String,
    pub banner_preset_id: String,
    pub status_emoji: String,
    pub status_text: String,
    pub custom_title: String,
    pub custom_title_color: String,
    pub hide_role_badge: bool,
    pub dm_privacy: DmPrivacy,
    pub avatar_picking: bool,
    pub pending_avatar_file: Option<PickedAttachmentFile>,
    pub avatar_notice: Option<(bool, String)>,
    pub banner_picking: bool,
    pub banner_notice: Option<(bool, String)>,
    pub profile_saving: bool,
    pub profile_notice: Option<(bool, String)>,
    // Security / QR drafts
    pub cur_pass: String,
    pub new_pass: String,
    pub confirm_pass: String,
    pub pass_saving: bool,
    pub pass_notice: Option<(bool, String)>,
    pub qr_code_input: String,
    pub qr_approving: bool,
    pub qr_notice: Option<(bool, String)>,
    // Appearance custom HEX drafts + smooth drag-sliders
    pub cursor_glow_hex_draft: String,
    pub ambient_glow_hex_draft: String,
    pub wallpaper_hex_draft: String,
    pub active_slider: Option<ActiveSliderDrag>,
    pub suppress_next_backdrop_close: bool,
    pub slider_bounds: Rc<RefCell<HashMap<SettingsSliderId, (f32, f32)>>>,
    // Active sessions & 2FA state
    pub sessions: Vec<ActiveSessionRecord>,
    pub sessions_loading: bool,
    pub revoking_session_id: Option<String>,
    pub sessions_notice: Option<(bool, String)>,
    pub two_fa_status: Option<TwoFactorStatus>,
    pub two_fa_loading: bool,
    pub two_fa_busy: bool,
    pub two_fa_setup: Option<TwoFactorSetupPayload>,
    pub two_fa_qr: Option<QrMatrixRender>,
    pub two_fa_setup_password: String,
    pub two_fa_enable_code: String,
    pub two_fa_disable_password: String,
    pub two_fa_disable_code: String,
    pub two_fa_regen_codes: Option<Vec<String>>,
    pub two_fa_notice: Option<(bool, String)>,
    // Self-service account recovery codes
    pub recovery_status: Option<RecoveryCodesStatus>,
    pub recovery_loading: bool,
    pub recovery_busy: bool,
    pub recovery_password: String,
    pub recovery_totp_code: String,
    pub recovery_generated_codes: Option<Vec<String>>,
    pub recovery_notice: Option<(bool, String)>,
    // Encrypted local E2EE key backup export / import
    pub e2ee_backup_mode: E2eeBackupUiMode,
    pub e2ee_export_pass: String,
    pub e2ee_export_confirm: String,
    pub e2ee_import_pass: String,
    pub e2ee_import_file_name: Option<String>,
    pub e2ee_import_file_bytes: Option<Vec<u8>>,
    pub e2ee_import_confirmed: bool,
    pub e2ee_backup_busy: bool,
    pub e2ee_backup_notice: Option<(bool, String)>,
    // Push-to-Talk keybind capture
    pub capturing_ptt_hotkey: bool,
    pub ptt_capture_initial_capslock: Option<bool>,
    pub ptt_capture_notice: Option<(bool, String)>,
    // Telegram verification & MTProto proxy
    pub tg_status: Option<UserTelegramStatus>,
    pub tg_loading: bool,
    pub tg_busy: bool,
    pub tg_link_session: Option<TgVerifyStartResponse>,
    pub tg_link_gen: u64,
    pub tg_link_cancel_guard: Option<Arc<Mutex<Option<QrInitCancelGuard>>>>,
    pub tg_proxy: Option<TgProxyInfo>,
    pub tg_proxy_busy: bool,
    pub tg_unlink_open: bool,
    pub tg_unlink_password: String,
    pub tg_unlink_totp: String,
    pub tg_notice: Option<(bool, String)>,
}

impl Default for SettingsModalState {
    fn default() -> Self {
        Self {
            open: false,
            active_tab: SettingsTab::VoiceVideo,
            active_input: None,
            display_name: String::new(),
            avatar_emoji: "🦊".to_string(),
            custom_avatar_url: String::new(),
            banner_preset_id: "monarch".to_string(),
            status_emoji: "⚡".to_string(),
            status_text: String::new(),
            custom_title: String::new(),
            custom_title_color: "#A855F7".to_string(),
            hide_role_badge: false,
            dm_privacy: DmPrivacy::FriendsAndServers,
            avatar_picking: false,
            pending_avatar_file: None,
            avatar_notice: None,
            banner_picking: false,
            banner_notice: None,
            profile_saving: false,
            profile_notice: None,
            cur_pass: String::new(),
            new_pass: String::new(),
            confirm_pass: String::new(),
            pass_saving: false,
            pass_notice: None,
            qr_code_input: String::new(),
            qr_approving: false,
            qr_notice: None,
            cursor_glow_hex_draft: String::new(),
            ambient_glow_hex_draft: String::new(),
            wallpaper_hex_draft: String::new(),
            active_slider: None,
            suppress_next_backdrop_close: false,
            slider_bounds: Rc::new(RefCell::new(HashMap::new())),
            sessions: Vec::new(),
            sessions_loading: false,
            revoking_session_id: None,
            sessions_notice: None,
            two_fa_status: None,
            two_fa_loading: false,
            two_fa_busy: false,
            two_fa_setup: None,
            two_fa_qr: None,
            two_fa_setup_password: String::new(),
            two_fa_enable_code: String::new(),
            two_fa_disable_password: String::new(),
            two_fa_disable_code: String::new(),
            two_fa_regen_codes: None,
            two_fa_notice: None,
            recovery_status: None,
            recovery_loading: false,
            recovery_busy: false,
            recovery_password: String::new(),
            recovery_totp_code: String::new(),
            recovery_generated_codes: None,
            recovery_notice: None,
            e2ee_backup_mode: E2eeBackupUiMode::Idle,
            e2ee_export_pass: String::new(),
            e2ee_export_confirm: String::new(),
            e2ee_import_pass: String::new(),
            e2ee_import_file_name: None,
            e2ee_import_file_bytes: None,
            e2ee_import_confirmed: false,
            e2ee_backup_busy: false,
            e2ee_backup_notice: None,
            capturing_ptt_hotkey: false,
            ptt_capture_initial_capslock: None,
            ptt_capture_notice: None,
            tg_status: None,
            tg_loading: false,
            tg_busy: false,
            tg_link_session: None,
            tg_link_gen: 0,
            tg_link_cancel_guard: None,
            tg_proxy: None,
            tg_proxy_busy: false,
            tg_unlink_open: false,
            tg_unlink_password: String::new(),
            tg_unlink_totp: String::new(),
            tg_notice: None,
        }
    }
}

impl SettingsModalState {
    pub fn open_for(&mut self, me: Option<&NexusUser>, tab: SettingsTab) {
        self.open = true;
        self.active_tab = tab;
        self.active_input = None;
        self.active_slider = None;
        self.suppress_next_backdrop_close = false;
        self.pending_avatar_file = None;
        self.avatar_notice = None;
        self.banner_picking = false;
        self.banner_notice = None;
        self.profile_saving = false;
        self.profile_notice = None;
        self.pass_saving = false;
        self.pass_notice = None;
        self.qr_notice = None;
        self.sessions_notice = None;
        self.two_fa_notice = None;
        self.capturing_ptt_hotkey = false;
        self.ptt_capture_initial_capslock = None;
        self.ptt_capture_notice = None;
        self.two_fa_setup = None;
        self.two_fa_qr = None;
        self.cur_pass.clear();
        self.new_pass.clear();
        self.confirm_pass.clear();
        self.two_fa_setup_password.clear();
        self.two_fa_enable_code.clear();
        self.two_fa_disable_password.clear();
        self.two_fa_disable_code.clear();
        self.two_fa_regen_codes = None;
        self.recovery_busy = false;
        self.recovery_password.clear();
        self.recovery_totp_code.clear();
        self.recovery_generated_codes = None;
        self.recovery_notice = None;
        self.clear_e2ee_backup_secrets();
        self.e2ee_backup_busy = false;
        self.e2ee_backup_notice = None;
        if let Some(u) = me {
            self.sync_from_user(u);
        }
    }

    pub fn clear_e2ee_backup_secrets(&mut self) {
        self.e2ee_backup_mode = E2eeBackupUiMode::Idle;
        self.e2ee_export_pass.clear();
        self.e2ee_export_confirm.clear();
        self.e2ee_import_pass.clear();
        self.e2ee_import_file_name = None;
        if let Some(ref mut bytes) = self.e2ee_import_file_bytes {
            bytes.fill(0);
        }
        self.e2ee_import_file_bytes = None;
        self.e2ee_import_confirmed = false;
    }

    pub fn sync_from_user(&mut self, u: &NexusUser) {
        self.display_name = u.display_name.clone();
        let raw_av = u.avatar.trim();
        self.avatar_emoji = if raw_av.is_empty() || raw_av.contains('/') || raw_av.len() > 12 {
            "🦊".to_string()
        } else {
            raw_av.to_string()
        };
        self.custom_avatar_url = u
            .custom_avatar_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| extract_trusted_upload_path(&u.avatar))
            .unwrap_or_default();
        self.banner_preset_id = u
            .banner_preset_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "monarch".to_string());
        self.status_emoji = u
            .status_emoji
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "⚡".to_string());
        self.status_text = u.status_text.clone().unwrap_or_default();
        self.custom_title = u.custom_title.clone().unwrap_or_default();
        self.custom_title_color = u
            .custom_title_color
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "#A855F7".to_string());
        self.hide_role_badge = u.hide_role_badge.unwrap_or(false);
        self.dm_privacy = u.dm_privacy;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.active_input = None;
        self.active_slider = None;
        self.suppress_next_backdrop_close = false;
        self.capturing_ptt_hotkey = false;
        self.ptt_capture_initial_capslock = None;
        self.two_fa_setup_password.clear();
        self.two_fa_enable_code.clear();
        self.two_fa_disable_password.clear();
        self.two_fa_disable_code.clear();
        self.two_fa_regen_codes = None;
        self.recovery_password.clear();
        self.recovery_totp_code.clear();
        self.recovery_generated_codes = None;
        self.clear_e2ee_backup_secrets();
        self.cancel_tg_link();
        self.tg_unlink_open = false;
        self.tg_unlink_password.clear();
        self.tg_unlink_totp.clear();
        self.tg_notice = None;
    }

    pub fn cancel_tg_link(&mut self) {
        self.tg_link_gen = self.tg_link_gen.wrapping_add(1);
        if let Some(guard_arc) = self.tg_link_cancel_guard.take()
            && let Some(mut guard) = guard_arc.lock().take()
        {
            guard.cancel();
        }
        self.tg_busy = false;
        self.tg_link_session = None;
    }

    pub fn begin_tg_link_session(&mut self) -> (u64, tokio::sync::oneshot::Receiver<()>) {
        self.cancel_tg_link();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tg_link_cancel_guard = Some(Arc::new(Mutex::new(Some(QrInitCancelGuard::new(tx)))));
        self.tg_busy = true;
        self.tg_notice = None;
        (self.tg_link_gen, rx)
    }

    fn active_buffer_mut(&mut self) -> Option<(&mut String, usize)> {
        match self.active_input? {
            SettingsInputField::ProfileDisplayName => Some((&mut self.display_name, 40)),
            SettingsInputField::ProfileStatusEmoji => Some((&mut self.status_emoji, 8)),
            SettingsInputField::ProfileStatusText => Some((&mut self.status_text, 64)),
            SettingsInputField::ProfileCustomTitle => Some((&mut self.custom_title, 28)),
            SettingsInputField::AppearanceCursorGlowHex => {
                Some((&mut self.cursor_glow_hex_draft, 7))
            }
            SettingsInputField::AppearanceAmbientGlowHex => {
                Some((&mut self.ambient_glow_hex_draft, 7))
            }
            SettingsInputField::AppearanceWallpaperHex => Some((&mut self.wallpaper_hex_draft, 7)),
            SettingsInputField::SecurityCurPass => Some((&mut self.cur_pass, 128)),
            SettingsInputField::SecurityNewPass => Some((&mut self.new_pass, 128)),
            SettingsInputField::SecurityConfirmPass => Some((&mut self.confirm_pass, 128)),
            SettingsInputField::SecurityQrCode => Some((&mut self.qr_code_input, 512)),
            SettingsInputField::TwoFaSetupPassword => Some((&mut self.two_fa_setup_password, 128)),
            SettingsInputField::TwoFaEnableCode => Some((&mut self.two_fa_enable_code, 32)),
            SettingsInputField::TwoFaDisablePassword => {
                Some((&mut self.two_fa_disable_password, 128))
            }
            SettingsInputField::TwoFaDisableCode => Some((&mut self.two_fa_disable_code, 32)),
            SettingsInputField::RecoveryPassword => Some((&mut self.recovery_password, 128)),
            SettingsInputField::RecoveryTotpCode => Some((&mut self.recovery_totp_code, 32)),
            SettingsInputField::E2eeExportPass => Some((&mut self.e2ee_export_pass, 128)),
            SettingsInputField::E2eeExportConfirm => Some((&mut self.e2ee_export_confirm, 128)),
            SettingsInputField::E2eeImportPass => Some((&mut self.e2ee_import_pass, 128)),
            SettingsInputField::TgUnlinkPassword => Some((&mut self.tg_unlink_password, 128)),
            SettingsInputField::TgUnlinkTotp => Some((&mut self.tg_unlink_totp, 32)),
        }
    }

    pub fn apply_pending_glow_hex(&self, appearance: &mut AppearancePrefs) -> bool {
        match self.active_input {
            Some(SettingsInputField::AppearanceCursorGlowHex) => {
                if let Some(rgb_val) = parse_hex_rgb(&self.cursor_glow_hex_draft) {
                    appearance.cursor_glow_color = GlowColorPreset::Custom;
                    appearance.cursor_glow_custom_hex = Some(format_hex_rgb(rgb_val));
                    return true;
                }
            }
            Some(SettingsInputField::AppearanceAmbientGlowHex) => {
                if let Some(rgb_val) = parse_hex_rgb(&self.ambient_glow_hex_draft) {
                    appearance.ambient_glow_color = GlowColorPreset::Custom;
                    appearance.ambient_glow_custom_hex = Some(format_hex_rgb(rgb_val));
                    return true;
                }
            }
            Some(SettingsInputField::AppearanceWallpaperHex) => {
                if let Some(rgb_val) = parse_hex_rgb(&self.wallpaper_hex_draft) {
                    appearance.wallpaper_color = GlowColorPreset::Custom;
                    appearance.wallpaper_custom_hex = Some(format_hex_rgb(rgb_val));
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> bool {
        if !self.open {
            return false;
        }
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            self.close();
            return true;
        }
        if key == "tab" {
            self.active_input = match self.active_tab {
                SettingsTab::Appearance => Some(match self.active_input {
                    Some(SettingsInputField::AppearanceWallpaperHex) => {
                        SettingsInputField::AppearanceCursorGlowHex
                    }
                    Some(SettingsInputField::AppearanceCursorGlowHex) => {
                        SettingsInputField::AppearanceAmbientGlowHex
                    }
                    _ => SettingsInputField::AppearanceWallpaperHex,
                }),
                SettingsTab::Profile => Some(match self.active_input {
                    Some(SettingsInputField::ProfileDisplayName) => {
                        SettingsInputField::ProfileStatusEmoji
                    }
                    Some(SettingsInputField::ProfileStatusEmoji) => {
                        SettingsInputField::ProfileStatusText
                    }
                    Some(SettingsInputField::ProfileStatusText) => {
                        SettingsInputField::ProfileCustomTitle
                    }
                    _ => SettingsInputField::ProfileDisplayName,
                }),
                SettingsTab::SecurityUpdates => Some(match self.active_input {
                    Some(SettingsInputField::E2eeExportPass) => {
                        SettingsInputField::E2eeExportConfirm
                    }
                    Some(SettingsInputField::E2eeExportConfirm) => {
                        SettingsInputField::E2eeExportPass
                    }
                    Some(SettingsInputField::E2eeImportPass) => SettingsInputField::E2eeImportPass,
                    Some(SettingsInputField::SecurityQrCode) => SettingsInputField::SecurityCurPass,
                    Some(SettingsInputField::SecurityCurPass) => {
                        SettingsInputField::SecurityNewPass
                    }
                    Some(SettingsInputField::SecurityNewPass) => {
                        SettingsInputField::SecurityConfirmPass
                    }
                    Some(SettingsInputField::SecurityConfirmPass) => {
                        SettingsInputField::TwoFaSetupPassword
                    }
                    Some(SettingsInputField::TwoFaSetupPassword) => {
                        SettingsInputField::TwoFaEnableCode
                    }
                    Some(SettingsInputField::TwoFaEnableCode) => {
                        SettingsInputField::TwoFaDisablePassword
                    }
                    Some(SettingsInputField::TwoFaDisablePassword) => {
                        SettingsInputField::TwoFaDisableCode
                    }
                    Some(SettingsInputField::TwoFaDisableCode) => {
                        SettingsInputField::RecoveryPassword
                    }
                    Some(SettingsInputField::RecoveryPassword) => {
                        SettingsInputField::RecoveryTotpCode
                    }
                    Some(SettingsInputField::RecoveryTotpCode) => {
                        SettingsInputField::TgUnlinkPassword
                    }
                    Some(SettingsInputField::TgUnlinkPassword) => SettingsInputField::TgUnlinkTotp,
                    _ => SettingsInputField::SecurityQrCode,
                }),
                _ => self.active_input,
            };
            return true;
        }
        if let Some((buf, max_len)) = self.active_buffer_mut() {
            return edit_text_on_key_down(buf, event, max_len, false, cx);
        }
        true
    }
}

fn masked_dots(len: usize) -> String {
    "•".repeat(len.min(36))
}

fn render_section_card_shell() -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .p_4()
        .rounded(px(16.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(AstraTheme::card_border())
        .flex()
        .flex_col()
        .gap_3()
}

fn render_section_card(title: &str) -> gpui::Div {
    render_section_card_shell().child(
        div()
            .min_w_0()
            .text_xs()
            .font_weight(FontWeight::EXTRA_BOLD)
            .text_color(AstraTheme::text_primary())
            .child(title.to_string()),
    )
}

pub(crate) fn format_ptt_mode_status(ptt_mode_on: bool, hotkey: &str) -> String {
    if ptt_mode_on {
        format!("Режим: Push-to-Talk • Удерживайте {hotkey}, чтобы говорить")
    } else {
        format!("Режим: активация по голосу • Бинд рации: {hotkey} (сейчас не используется)")
    }
}

fn render_voice_mode_pill(
    id: &'static str,
    label: &'static str,
    active: bool,
    target_ptt: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py(px(4.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if active {
            AstraTheme::accent_primary()
        } else {
            gpui::rgba(0x00000000)
        })
        .when(active, |el| el.shadow(AstraTheme::active_tab_glow()))
        .when(!active, |el| el.hover(|s| s.bg(AstraTheme::pill_hover())))
        .border_1()
        .border_color(if active {
            AstraTheme::accent_primary_light()
        } else {
            gpui::rgba(0x00000000)
        })
        .text_size(px(11.0))
        .font_weight(if active {
            FontWeight::BOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            AstraTheme::text_primary()
        } else {
            AstraTheme::text_secondary()
        })
        .whitespace_nowrap()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_ptt_mode(target_ptt, cx);
        }))
        .child(label)
}

fn render_toggle_pill(
    id: impl Into<SharedString>,
    label: &str,
    checked: bool,
    on_click: impl Fn(
        &mut AstraWorkspaceView,
        &gpui::ClickEvent,
        &mut gpui::Window,
        &mut Context<AstraWorkspaceView>,
    ) + 'static,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px_3()
        .py(px(7.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .bg(if checked {
            AstraTheme::emerald_soft_bg()
        } else {
            AstraTheme::input_recessed()
        })
        .border_1()
        .border_color(if checked {
            AstraTheme::accent_e2ee()
        } else {
            AstraTheme::divider()
        })
        .hover(|s| s.bg(AstraTheme::hover_row()))
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .on_click(cx.listener(on_click))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::text_primary())
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_shrink_0()
                .px_2()
                .py(px(2.0))
                .rounded_full()
                .bg(if checked {
                    AstraTheme::accent_e2ee()
                } else {
                    AstraTheme::pill_idle()
                })
                .text_size(px(10.0))
                .font_weight(FontWeight::BOLD)
                .text_color(if checked {
                    AstraTheme::bg_void()
                } else {
                    AstraTheme::text_muted()
                })
                .child(if checked { "ВКЛ" } else { "ВЫКЛ" }),
        )
}

pub fn slider_ratio_to_i32(ratio: f32, min: i32, max: i32) -> i32 {
    let clamped = ratio.clamp(0.0, 1.0);
    let span = (max - min) as f32;
    (min as f32 + span * clamped)
        .round()
        .clamp(min as f32, max as f32) as i32
}

pub fn i32_to_slider_ratio(value: i32, min: i32, max: i32) -> f32 {
    if max <= min {
        return 0.0;
    }
    ((value - min) as f32 / (max - min) as f32).clamp(0.0, 1.0)
}

pub(crate) fn slider_is_appearance(id: SettingsSliderId) -> bool {
    matches!(
        id,
        SettingsSliderId::GlassClarity
            | SettingsSliderId::GlassBlur
            | SettingsSliderId::CursorGlow
            | SettingsSliderId::AmbientGlow
            | SettingsSliderId::WallpaperBrightness
            | SettingsSliderId::WallpaperSpeed
    )
}

pub fn apply_slider_ratio(ws: &mut LiveWorkspaceState, id: SettingsSliderId, ratio: f32) -> bool {
    let ratio = ratio.clamp(0.0, 1.0);
    match id {
        SettingsSliderId::GlassClarity => {
            let next = slider_ratio_to_i32(ratio, 0, 100) as u8;
            if ws.appearance.clarity_pct == next {
                return false;
            }
            ws.appearance.clarity_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::GlassBlur => {
            let next = slider_ratio_to_i32(ratio, 0, 100) as u8;
            if ws.appearance.blur_pct == next {
                return false;
            }
            ws.appearance.blur_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::CursorGlow => {
            let next = slider_ratio_to_i32(ratio, 0, 200) as u8;
            if ws.appearance.cursor_glow_pct == next {
                return false;
            }
            ws.appearance.cursor_glow_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::AmbientGlow => {
            let next = slider_ratio_to_i32(ratio, 0, 200) as u8;
            if ws.appearance.ambient_glow_pct == next {
                return false;
            }
            ws.appearance.ambient_glow_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::WallpaperBrightness => {
            let next = slider_ratio_to_i32(ratio, 0, 200) as u8;
            if ws.appearance.wallpaper_brightness_pct == next {
                return false;
            }
            ws.appearance.wallpaper_brightness_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::WallpaperSpeed => {
            let next = slider_ratio_to_i32(ratio, 0, 200) as u8;
            if ws.appearance.wallpaper_speed_pct == next {
                return false;
            }
            ws.appearance.wallpaper_speed_pct = next;
            AstraTheme::apply_appearance(&ws.appearance);
            true
        }
        SettingsSliderId::VoiceInputGain => {
            let next = slider_ratio_to_i32(ratio, 0, 200) as u8;
            if ws.voice_dsp.input_gain_pct == next {
                return false;
            }
            ws.voice_dsp.input_gain_pct = next;
            true
        }
        SettingsSliderId::VoiceNsStrength => {
            let next = slider_ratio_to_i32(ratio, 0, 100) as u8;
            if ws.voice_dsp.ns_strength_pct == next {
                return false;
            }
            ws.voice_dsp.ns_strength_pct = next;
            true
        }
        SettingsSliderId::VoiceGate => {
            let next = slider_ratio_to_i32(ratio, 0, 80) as u8;
            if ws.voice_dsp.voice_gate_pct == next {
                return false;
            }
            ws.voice_dsp.voice_gate_pct = next;
            true
        }
        SettingsSliderId::VoiceEqLow => {
            let next = slider_ratio_to_i32(ratio, -12, 12) as i8;
            if ws.voice_dsp.eq_low_db == next {
                return false;
            }
            ws.voice_dsp.eq_low_db = next;
            true
        }
        SettingsSliderId::VoiceEqMid => {
            let next = slider_ratio_to_i32(ratio, -12, 12) as i8;
            if ws.voice_dsp.eq_mid_db == next {
                return false;
            }
            ws.voice_dsp.eq_mid_db = next;
            true
        }
        SettingsSliderId::VoiceEqHigh => {
            let next = slider_ratio_to_i32(ratio, -12, 12) as i8;
            if ws.voice_dsp.eq_high_db == next {
                return false;
            }
            ws.voice_dsp.eq_high_db = next;
            true
        }
    }
}

pub fn update_active_slider_from_x(ws: &mut LiveWorkspaceState, mouse_x_px: f32) -> bool {
    let Some(drag) = ws.settings_modal.active_slider else {
        return false;
    };
    let ratio = ((mouse_x_px - drag.track_left_px) / drag.track_width_px.max(1.0)).clamp(0.0, 1.0);
    apply_slider_ratio(ws, drag.id, ratio)
}

pub fn finish_active_slider_drag(
    this: &mut AstraWorkspaceView,
    from_backdrop: bool,
    cx: &mut Context<AstraWorkspaceView>,
) {
    let AppScreen::Workspace(ref mut w) = this.screen else {
        return;
    };
    let Some(drag) = w.settings_modal.active_slider.take() else {
        return;
    };
    if from_backdrop {
        w.settings_modal.suppress_next_backdrop_close = true;
    }
    if slider_is_appearance(drag.id) {
        let _ = DesktopPrefsStore::save_json(&this.store, KEY_APPEARANCE, &w.appearance);
    } else {
        let cfg = w.voice_dsp.to_rtc_dsp_config();
        let _ = DesktopPrefsStore::save_json(&this.store, KEY_VOICE_DSP, &w.voice_dsp);
        this.voice.set_dsp_config(cfg);
    }
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
fn render_slider_row(
    id: &'static str,
    slider_id: SettingsSliderId,
    label: &str,
    subtitle: Option<&str>,
    value_text: String,
    ratio: f32,
    is_dragging: bool,
    slider_bounds: Rc<RefCell<HashMap<SettingsSliderId, (f32, f32)>>>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let clamped_ratio = ratio.clamp(0.0, 1.0);
    let capture_bounds = slider_bounds.clone();
    let read_bounds = slider_bounds;

    let mut card = div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px_3()
        .py(px(8.0))
        .rounded(px(10.0))
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(if is_dragging {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::text_light())
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded_full()
                        .bg(if is_dragging {
                            AstraTheme::active_channel_bg()
                        } else {
                            AstraTheme::pill_idle()
                        })
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::accent_primary_light())
                        .child(value_text),
                ),
        )
        .child(
            div()
                .id(id)
                .w_full()
                .min_w_0()
                .h(px(22.0))
                .px(px(7.0))
                .cursor_pointer()
                .flex()
                .items_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            let (left, width) = read_bounds
                                .borrow()
                                .get(&slider_id)
                                .copied()
                                .unwrap_or((f32::from(ev.position.x) - 100.0, 200.0));
                            let safe_w = width.max(1.0);
                            w.settings_modal.active_slider = Some(ActiveSliderDrag {
                                id: slider_id,
                                track_left_px: left,
                                track_width_px: safe_w,
                            });
                            let initial_ratio =
                                ((f32::from(ev.position.x) - left) / safe_w).clamp(0.0, 1.0);
                            if apply_slider_ratio(w, slider_id, initial_ratio)
                                && !slider_is_appearance(slider_id)
                            {
                                let cfg = w.voice_dsp.to_rtc_dsp_config();
                                this.voice.set_dsp_config(cfg);
                            }
                            cx.notify();
                        }
                    }),
                )
                .child(
                    div()
                        .relative()
                        .w_full()
                        .h(px(6.0))
                        .rounded_full()
                        .bg(rgba(0xffffff22))
                        .child(
                            gpui::canvas(
                                move |bounds, _, _| {
                                    capture_bounds.borrow_mut().insert(
                                        slider_id,
                                        (f32::from(bounds.origin.x), f32::from(bounds.size.width)),
                                    );
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .child(
                            div()
                                .relative()
                                .h_full()
                                .w(gpui::relative(clamped_ratio))
                                .rounded_full()
                                .bg(AstraTheme::accent_primary())
                                .child(
                                    div()
                                        .absolute()
                                        .right(px(-7.0))
                                        .top(px(-4.5))
                                        .size(px(15.0))
                                        .rounded_full()
                                        .bg(rgb(0xffffff))
                                        .border_2()
                                        .border_color(if is_dragging {
                                            AstraTheme::accent_primary_light()
                                        } else {
                                            AstraTheme::accent_primary()
                                        })
                                        .shadow(vec![
                                            BoxShadow::new(
                                                px(0.0),
                                                px(1.0),
                                                rgba(0x00000088).into(),
                                            )
                                            .blur_radius(px(5.0)),
                                        ]),
                                ),
                        ),
                ),
        );

    if let Some(sub) = subtitle {
        card = card.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(10.5))
                .text_color(AstraTheme::text_muted())
                .child(sub.to_string()),
        );
    }

    card
}

pub fn render_settings_modal(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let state = &ws.settings_modal;
    let me_opt = ws.snapshot.current_user.as_ref();
    let me_role = me_opt.map(|u| u.role.as_str()).unwrap_or("user");
    let me_username = me_opt.map(|u| u.username.as_str()).unwrap_or("user");
    let is_admin = is_staff_role(me_role);

    let tabs: Vec<(SettingsTab, &str)> = {
        let mut t = vec![
            (SettingsTab::VoiceVideo, "🎙️ Голос и видео"),
            (SettingsTab::Appearance, "🎨 Внешний вид"),
            (SettingsTab::Profile, "👤 Профиль"),
            (SettingsTab::SecurityUpdates, "🛡️ Безопасность и обновления"),
        ];
        if is_admin {
            t.push((SettingsTab::ServerAudit, "📊 Сервер и аудит"));
        }
        t
    };

    let active_tab = if state.active_tab == SettingsTab::ServerAudit && !is_admin {
        SettingsTab::VoiceVideo
    } else {
        state.active_tab
    };

    let content_body: gpui::Div = match active_tab {
        SettingsTab::VoiceVideo => render_voice_tab(view, ws, cx),
        SettingsTab::Appearance => render_appearance_tab(ws, cx),
        SettingsTab::Profile => render_profile_tab(ws, cx),
        SettingsTab::SecurityUpdates => render_security_tab(view, ws, cx),
        SettingsTab::ServerAudit => render_server_audit_tab(view, ws, cx),
    };

    div()
        .id("settings-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| finish_active_slider_drag(this, false, cx)),
        )
        .child(
            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| finish_active_slider_drag(this, true, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        if w.settings_modal.suppress_next_backdrop_close {
                            w.settings_modal.suppress_next_backdrop_close = false;
                            cx.notify();
                            return;
                        }
                        w.settings_modal.close();
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("settings-modal-card")
                .relative()
                .occlude()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .w(px(780.0))
                .h(px(620.0))
                .rounded(px(SETTINGS_MODAL_RADIUS_PX))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(SETTINGS_MODAL_RADIUS_PX)),
                    AstraTheme::modal_glass_params(),
                ))
                // Header
                .child(
                    div()
                        .px_5()
                        .py(px(14.0))
                        .border_b_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .size(px(32.0))
                                        .rounded(px(10.0))
                                        .bg(AstraTheme::brand_badge_bg())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_sm()
                                        .child("⚙️"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::EXTRA_BOLD)
                                                .text_color(AstraTheme::text_primary())
                                                .child("Настройки Astra Nexus"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(AstraTheme::text_secondary())
                                                .child(format!("@{me_username}")),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-close-settings")
                                .size(px(30.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_light())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.close();
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                // Split body: Sidebar tabs (204px) + Scrollable Tab Content
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(
                            div()
                                .w(px(214.0))
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(AstraTheme::divider())
                                .p(px(SETTINGS_SIDEBAR_PAD_PX))
                                .flex()
                                .flex_col()
                                .justify_between()
                                .child(div().flex().flex_col().gap(px(4.0)).children(
                                    tabs.into_iter().enumerate().map(|(i, (tab, title))| {
                                        let is_sel = active_tab == tab;
                                        div()
                                            .id(SharedString::from(format!("settings-tab-{i}")))
                                            .px_3()
                                            .py(px(8.0))
                                            .rounded(px(10.0))
                                            .cursor_pointer()
                                            .bg(if is_sel {
                                                AstraTheme::active_channel_bg()
                                            } else {
                                                rgba(0x00000000)
                                            })
                                            .when(is_sel, |el| {
                                                el.shadow(AstraTheme::active_channel_glow())
                                            })
                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                            .text_xs()
                                            .font_weight(if is_sel {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if is_sel {
                                                AstraTheme::text_primary()
                                            } else {
                                                AstraTheme::text_secondary()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_settings_tab(tab, cx);
                                            }))
                                            .child(title)
                                    }),
                                ))
                                .child(
                                    div()
                                        .id("btn-settings-logout")
                                        .w_full()
                                        .px_3()
                                        .py(px(9.0))
                                        .rounded(px(SETTINGS_LOGOUT_RADIUS_PX))
                                        .cursor_pointer()
                                        .bg(rgba(0xff5c6c1e))
                                        .border_1()
                                        .border_color(rgba(0xff5c6c38))
                                        .shadow(vec![
                                            BoxShadow::new(
                                                px(0.0),
                                                px(1.0),
                                                rgba(0xffb4bc18).into(),
                                            )
                                            .blur_radius(px(1.0))
                                            .inset(),
                                        ])
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .gap_2()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgba(0xff8a93f0))
                                        .hover(|s| {
                                            s.bg(rgba(0xff5c6c38))
                                                .border_color(rgba(0xff5c6c75))
                                                .text_color(rgb(0xffb4bc))
                                                .shadow(vec![
                                                    BoxShadow::new(
                                                        px(0.0),
                                                        px(1.0),
                                                        rgba(0xffd0d52a).into(),
                                                    )
                                                    .blur_radius(px(1.5))
                                                    .inset(),
                                                    BoxShadow::new(
                                                        px(0.0),
                                                        px(0.0),
                                                        rgba(0xff5c6c3d).into(),
                                                    )
                                                    .blur_radius(px(14.0)),
                                                ])
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_logout(cx);
                                        }))
                                        .child(render_logout_vector_icon(14.0, rgba(0xff8a93e6)))
                                        .child(
                                            div().whitespace_nowrap().child("Выйти из аккаунта"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("settings-tab-scroll")
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .h_full()
                                .overflow_y_scroll()
                                .p_4()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(content_body.flex_shrink_0().pb_8()),
                        ),
                ),
        )
        .into_any_element()
}

fn render_voice_tab(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let dsp = &ws.voice_dsp;
    let modal_state = &ws.settings_modal;
    let devices = &ws.voice_ui.audio_devices;
    let current_ptt = dsp.normalized_ptt_hotkey();
    let ptt_mode_on = ws.voice_ui.ptt_mode;
    let capturing_ptt = modal_state.capturing_ptt_hotkey;
    let rnnoise_live = view.voice.is_noise_suppression_enabled();
    let cam_live_on = matches!(
        ws.voice_ui.connection,
        VoiceConnectionState::Connected {
            camera_on: true,
            ..
        } | VoiceConnectionState::Reconnecting {
            camera_on: true,
            ..
        }
    );

    let mut ptt_card = render_section_card_shell()
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("⌨️ Push-to-Talk (Рация)"),
                )
                .child(
                    div()
                        .p(px(3.0))
                        .rounded_full()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(render_voice_mode_pill(
                            "btn-voice-mode-vad",
                            "По голосу (VAD)",
                            !ptt_mode_on,
                            false,
                            cx,
                        ))
                        .child(render_voice_mode_pill(
                            "btn-voice-mode-ptt",
                            "Рация (PTT)",
                            ptt_mode_on,
                            true,
                            cx,
                        )),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .w(px(7.0))
                                .h(px(7.0))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(if ptt_mode_on {
                                    AstraTheme::accent_e2ee()
                                } else {
                                    AstraTheme::text_muted()
                                }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if ptt_mode_on {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .child(format_ptt_mode_status(ptt_mode_on, &current_ptt)),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(AstraTheme::text_muted())
                        .child(
                            "Глобальный перехват работает даже поверх полноэкранных игр (F9/F10 зарезервированы под Mute/Deafen).",
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .p(px(10.0))
                .rounded(px(12.0))
                .bg(AstraTheme::input_recessed())
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .flex_col()
                .gap_2()
                .when(!ptt_mode_on && !capturing_ptt, |el| el.opacity(0.65))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(11.0))
                                .text_color(AstraTheme::text_secondary())
                                .child(if ptt_mode_on {
                                    "Назначенная клавиша рации"
                                } else {
                                    "Бинд рации (можно назначить заранее)"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-ptt-rebind")
                                        .px_3()
                                        .py(px(6.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(if capturing_ptt {
                                            AstraTheme::active_channel_bg()
                                        } else {
                                            AstraTheme::pill_idle()
                                        })
                                        .when(capturing_ptt, |el| {
                                            el.shadow(AstraTheme::active_tab_glow())
                                        })
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .border_1()
                                        .border_color(if capturing_ptt {
                                            AstraTheme::accent_primary()
                                        } else {
                                            AstraTheme::divider()
                                        })
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.settings_modal.active_input = None;
                                                if w.settings_modal.capturing_ptt_hotkey {
                                                    w.settings_modal.capturing_ptt_hotkey = false;
                                                    w.settings_modal.ptt_capture_initial_capslock =
                                                        None;
                                                } else {
                                                    w.settings_modal.capturing_ptt_hotkey = true;
                                                    w.settings_modal.ptt_capture_notice = None;
                                                    w.settings_modal.ptt_capture_initial_capslock =
                                                        Some(window.capslock().on);
                                                }
                                                cx.notify();
                                            }
                                        }))
                                        .child(if capturing_ptt {
                                            "Нажмите клавишу… (Esc — отмена)".to_string()
                                        } else {
                                            format!("Клавиша: {current_ptt} • Изменить")
                                        }),
                                )
                                .when(current_ptt != DEFAULT_PTT_HOTKEY, |el| {
                                    el.child(
                                        div()
                                            .id("btn-ptt-reset")
                                            .px_3()
                                            .py(px(6.0))
                                            .rounded(px(10.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .border_1()
                                            .border_color(AstraTheme::divider())
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_ptt_hotkey(
                                                    DEFAULT_PTT_HOTKEY.to_string(),
                                                    cx,
                                                );
                                            }))
                                            .child("Сброс (V)"),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .children(PTT_QUICK_PRESETS.iter().enumerate().map(|(i, preset)| {
                            let preset_str = (*preset).to_string();
                            let active = current_ptt.eq_ignore_ascii_case(preset);
                            div()
                                .id(SharedString::from(format!("ptt-preset-{i}")))
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if active {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .when(active, |el| el.shadow(AstraTheme::active_tab_glow()))
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(if active {
                                    AstraTheme::accent_primary_light()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .font_weight(if active {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_ptt_hotkey(preset_str.clone(), cx);
                                }))
                                .child(*preset)
                        })),
                ),
        );

    if let Some((is_ok, ref note)) = modal_state.ptt_capture_notice {
        ptt_card = ptt_card.child(
            div()
                .w_full()
                .min_w_0()
                .px_3()
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(if is_ok {
                    AstraTheme::emerald_soft_bg()
                } else {
                    AstraTheme::warn_soft_bg()
                })
                .border_1()
                .border_color(if is_ok {
                    AstraTheme::accent_e2ee()
                } else {
                    AstraTheme::accent_tspu_warn()
                })
                .text_size(px(11.0))
                .text_color(if is_ok {
                    AstraTheme::emerald_text()
                } else {
                    AstraTheme::warn_text()
                })
                .child(note.clone()),
        );
    }

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(ptt_card)
        .child(
            render_section_card("🎙️ Аудиоустройства (cpal)")
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child(format!(
                                    "Бэкенд: {} • Входов: {} • Выходов: {}",
                                    view.voice.backend_label(),
                                    devices.inputs.len(),
                                    devices.outputs.len()
                                )),
                        )
                        .child(
                            div()
                                .id("btn-settings-refresh-audio")
                                .px_2()
                                .py_1()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(11.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let voice = this.voice.clone();
                                    let tx = cx.global::<TokioBridge>().sender();
                                    cx.global::<TokioBridge>().spawn(async move {
                                        let snap = voice.list_audio_devices();
                                        let _ = tx
                                            .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                                            .await;
                                    });
                                }))
                                .child("🔄 Обновить список"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("Микрофон (ввод)"),
                        )
                        .children(devices.inputs.iter().take(6).enumerate().map(|(idx, dev)| {
                            let dev_id = dev.id.clone();
                            let selected = devices
                                .selected_input
                                .as_deref()
                                .or(dsp.selected_input_id.as_deref())
                                == Some(dev.id.as_str());
                            div()
                                .id(SharedString::from(format!("set-mic-{idx}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if selected {
                                    AstraTheme::emerald_soft_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .hover(|s| s.bg(AstraTheme::hover_row()))
                                .text_xs()
                                .text_color(if selected {
                                    AstraTheme::emerald_text()
                                } else {
                                    AstraTheme::text_primary()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_audio_input(dev_id.clone(), cx);
                                    cx.notify();
                                }))
                                .child(if selected {
                                    format!("✓ {}", dev.name)
                                } else {
                                    dev.name.clone()
                                })
                        })),
                )
                .child({
                    let mic_gain_pct = dsp.normalized_input_gain_pct();
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(render_slider_row(
                            "slider-voice-input-gain",
                            SettingsSliderId::VoiceInputGain,
                            "Громкость микрофона",
                            Some(
                                "0% — тишина, 100% — стандарт, выше 100% — мягкий лимитер без клиппинга",
                            ),
                            format!("{mic_gain_pct}%"),
                            i32_to_slider_ratio(i32::from(mic_gain_pct), 0, 200),
                            ws.settings_modal.active_slider.map(|d| d.id)
                                == Some(SettingsSliderId::VoiceInputGain),
                            ws.settings_modal.slider_bounds.clone(),
                            cx,
                        ))
                        .when(mic_gain_pct != 100, |col| {
                            col.child(
                                div().w_full().flex().justify_end().child(
                                    div()
                                        .id("btn-reset-mic-input-gain")
                                        .px_3()
                                        .py(px(4.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .border_1()
                                        .border_color(AstraTheme::divider())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let mut live_cfg = None;
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.voice_dsp.input_gain_pct =
                                                    crate::rtc::audio::DEFAULT_INPUT_GAIN_PCT;
                                                live_cfg = Some(w.voice_dsp.to_rtc_dsp_config());
                                                let _ = DesktopPrefsStore::save_json(
                                                    &this.store,
                                                    KEY_VOICE_DSP,
                                                    &w.voice_dsp,
                                                );
                                            }
                                            if let Some(cfg) = live_cfg {
                                                this.voice.set_dsp_config(cfg);
                                                cx.notify();
                                            }
                                        }))
                                        .child("↺ Сбросить 100%"),
                                ),
                            )
                        })
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("Динамики / наушники (вывод)"),
                        )
                        .children(devices.outputs.iter().take(6).enumerate().map(|(idx, dev)| {
                            let dev_id = dev.id.clone();
                            let selected = devices
                                .selected_output
                                .as_deref()
                                .or(dsp.selected_output_id.as_deref())
                                == Some(dev.id.as_str());
                            div()
                                .id(SharedString::from(format!("set-spk-{idx}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if selected {
                                    AstraTheme::emerald_soft_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .hover(|s| s.bg(AstraTheme::hover_row()))
                                .text_xs()
                                .text_color(if selected {
                                    AstraTheme::emerald_text()
                                } else {
                                    AstraTheme::text_primary()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_audio_output(dev_id.clone(), cx);
                                    cx.notify();
                                }))
                                .child(if selected {
                                    format!("✓ {}", dev.name)
                                } else {
                                    dev.name.clone()
                                })
                        })),
                ),
        )
        .child(
            render_section_card("🛡️ Шумоподавление и эхоподавление")
                .child(render_toggle_pill(
                    "set-rnnoise-toggle",
                    "✨ Шумоподавление RNNoise (nnnoiseless)",
                    rnnoise_live,
                    |this, _, _, cx| {
                        this.toggle_noise_suppression(cx);
                    },
                    cx,
                ))
                .child(render_slider_row(
                    "slider-ns-strength",
                    SettingsSliderId::VoiceNsStrength,
                    "Интенсивность подавления шума",
                    None,
                    format!("{}%", dsp.ns_strength_pct),
                    i32_to_slider_ratio(i32::from(dsp.ns_strength_pct), 0, 100),
                    ws.settings_modal.active_slider.map(|d| d.id)
                        == Some(SettingsSliderId::VoiceNsStrength),
                    ws.settings_modal.slider_bounds.clone(),
                    cx,
                ))
                .child(render_slider_row(
                    "slider-voice-gate",
                    SettingsSliderId::VoiceGate,
                    "Шумовой порог микрофона (Voice Gate)",
                    None,
                    format!("{}%", dsp.voice_gate_pct),
                    i32_to_slider_ratio(i32::from(dsp.voice_gate_pct), 0, 80),
                    ws.settings_modal.active_slider.map(|d| d.id)
                        == Some(SettingsSliderId::VoiceGate),
                    ws.settings_modal.slider_bounds.clone(),
                    cx,
                ))
                .child(render_toggle_pill(
                    "set-aec3-toggle",
                    "🔇 Аппаратное эхоподавление (AEC3)",
                    dsp.echo_cancellation,
                    |this, _, _, cx| {
                        let mut live_cfg = None;
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.voice_dsp.echo_cancellation = !w.voice_dsp.echo_cancellation;
                            live_cfg = Some(w.voice_dsp.to_rtc_dsp_config());
                            let _ = DesktopPrefsStore::save_json(
                                &this.store,
                                KEY_VOICE_DSP,
                                &w.voice_dsp,
                            );
                        }
                        if let Some(cfg) = live_cfg {
                            this.voice.set_dsp_config(cfg);
                            cx.notify();
                        }
                    },
                    cx,
                ))
                .child(render_toggle_pill(
                    "set-agc-toggle",
                    "📈 Автовыравнивание громкости (AGC)",
                    dsp.auto_gain_control,
                    |this, _, _, cx| {
                        let mut live_cfg = None;
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.voice_dsp.auto_gain_control = !w.voice_dsp.auto_gain_control;
                            live_cfg = Some(w.voice_dsp.to_rtc_dsp_config());
                            let _ = DesktopPrefsStore::save_json(
                                &this.store,
                                KEY_VOICE_DSP,
                                &w.voice_dsp,
                            );
                        }
                        if let Some(cfg) = live_cfg {
                            this.voice.set_dsp_config(cfg);
                            cx.notify();
                        }
                    },
                    cx,
                )),
        )
        .child(
            render_section_card("🎚️ Тембр голоса — 3-полосный эквалайзер (3-Band EQ)")
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .children(EqPresetId::all().iter().enumerate().map(|(i, preset)| {
                            let p = *preset;
                            let active = dsp.eq_preset == p;
                            div()
                                .id(SharedString::from(format!("eq-preset-{i}")))
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if active {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .when(active, |el| el.shadow(AstraTheme::active_tab_glow()))
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let mut live_cfg = None;
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_dsp.apply_eq_preset(p);
                                        live_cfg = Some(w.voice_dsp.to_rtc_dsp_config());
                                        let _ = DesktopPrefsStore::save_json(
                                            &this.store,
                                            KEY_VOICE_DSP,
                                            &w.voice_dsp,
                                        );
                                    }
                                    if let Some(cfg) = live_cfg {
                                        this.voice.set_dsp_config(cfg);
                                        cx.notify();
                                    }
                                }))
                                .child(p.label())
                        })),
                )
                .child(render_slider_row(
                    "slider-eq-low",
                    SettingsSliderId::VoiceEqLow,
                    "Низкие частоты (150 Гц)",
                    None,
                    format!("{:+} дБ", dsp.eq_low_db),
                    i32_to_slider_ratio(i32::from(dsp.eq_low_db), -12, 12),
                    ws.settings_modal.active_slider.map(|d| d.id)
                        == Some(SettingsSliderId::VoiceEqLow),
                    ws.settings_modal.slider_bounds.clone(),
                    cx,
                ))
                .child(render_slider_row(
                    "slider-eq-mid",
                    SettingsSliderId::VoiceEqMid,
                    "Средние частоты (1 кГц)",
                    None,
                    format!("{:+} дБ", dsp.eq_mid_db),
                    i32_to_slider_ratio(i32::from(dsp.eq_mid_db), -12, 12),
                    ws.settings_modal.active_slider.map(|d| d.id)
                        == Some(SettingsSliderId::VoiceEqMid),
                    ws.settings_modal.slider_bounds.clone(),
                    cx,
                ))
                .child(render_slider_row(
                    "slider-eq-high",
                    SettingsSliderId::VoiceEqHigh,
                    "Высокие частоты (5.5 кГц)",
                    None,
                    format!("{:+} дБ", dsp.eq_high_db),
                    i32_to_slider_ratio(i32::from(dsp.eq_high_db), -12, 12),
                    ws.settings_modal.active_slider.map(|d| d.id)
                        == Some(SettingsSliderId::VoiceEqHigh),
                    ws.settings_modal.slider_bounds.clone(),
                    cx,
                )),
        )
        .child({
            let mut camera_options: Vec<(String, String)> =
                vec![(String::new(), "По умолчанию (авто)".to_string())];
            for cam in &ws.voice_ui.camera_devices {
                camera_options.push((cam.id.clone(), cam.name.clone()));
            }
            if let Some(saved_id) = dsp.selected_camera_id.as_deref().map(str::trim)
                && !saved_id.is_empty()
                && !saved_id.eq_ignore_ascii_case("none")
                && !ws.voice_ui.camera_devices.iter().any(|c| c.id == saved_id)
            {
                let short_saved: String = saved_id.chars().take(24).collect();
                camera_options.push((
                    saved_id.to_string(),
                    format!("Выбрана (не подключена: {short_saved})"),
                ));
            }
            camera_options.push(("none".to_string(), "Отключить камеру".to_string()));

            let status_text = if ws.voice_ui.camera_devices_refreshing
                && ws.voice_ui.camera_devices_loaded
            {
                "Обновление списка камер...".to_string()
            } else if ws.voice_ui.camera_devices_error.is_some() {
                "Ошибка опроса камер Windows MediaFoundation".to_string()
            } else if !ws.voice_ui.camera_devices_loaded {
                "Поиск камер Windows MediaFoundation...".to_string()
            } else {
                format!(
                    "Найдено камер (MediaFoundation): {}",
                    ws.voice_ui.camera_devices.len()
                )
            };

            let mut card = render_section_card("📹 Видеокамера").child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .child(status_text),
                    )
                    .child(
                        div()
                            .id("btn-settings-refresh-cameras")
                            .flex_shrink_0()
                            .px_2()
                            .py_1()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_size(px(11.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_camera_devices(cx);
                            }))
                            .child("🔄 Обновить"),
                    ),
            );

            card = card.child(
                div().flex().flex_wrap().gap_2().children(
                    camera_options
                        .into_iter()
                        .enumerate()
                        .map(|(i, (cam_id, label))| {
                            let is_sel = dsp.selected_camera_id.as_deref().unwrap_or("") == cam_id;
                            let val_str = cam_id;
                            div()
                                .id(SharedString::from(format!("cam-opt-{i}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if is_sel {
                                    AstraTheme::active_channel_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .border_1()
                                .border_color(if is_sel {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let next_cam = if val_str.is_empty() {
                                        None
                                    } else {
                                        Some(val_str.clone())
                                    };
                                    this.select_camera_device(next_cam, cx);
                                }))
                                .child(label)
                        }),
                ),
            );

            if let Some(ref cam_err) = ws.voice_ui.camera_devices_error {
                card = card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p_2()
                        .rounded(px(10.0))
                        .bg(AstraTheme::warn_soft_bg())
                        .border_1()
                        .border_color(AstraTheme::accent_tspu_warn())
                        .text_size(px(11.0))
                        .text_color(AstraTheme::warn_text())
                        .child(cam_err.clone()),
                );
            } else if ws.voice_ui.camera_devices_loaded && ws.voice_ui.camera_devices.is_empty() {
                card = card.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child("Веб-камеры не найдены. Подключите камеру и нажмите «Обновить»."),
                );
            }

            let cam_fps_mbps = camera_max_bitrate_bps(dsp.camera_fps) as f64 / 1_000_000.0;
            card = card
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child("Частота кадров камеры (FPS)"),
                )
                .child(
                    div().flex().flex_wrap().gap_2().children(
                        CameraFps::ALL.into_iter().enumerate().map(|(i, fps)| {
                            let is_sel = dsp.camera_fps == fps;
                            div()
                                .id(SharedString::from(format!("settings-cam-fps-{i}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if is_sel {
                                    AstraTheme::active_channel_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .border_1()
                                .border_color(if is_sel {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .font_weight(if is_sel {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_camera_fps(fps, cx);
                                }))
                                .child(fps.label())
                        }),
                    ),
                );

            if let Some(info) = ws.voice_ui.active_camera_info {
                let actual_mbps =
                    camera_max_bitrate_bps_for_fps(info.actual_fps) as f64 / 1_000_000.0;
                if info.actual_fps < info.requested_fps {
                    card = card.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .p_2()
                            .rounded(px(10.0))
                            .bg(AstraTheme::warn_soft_bg())
                            .border_1()
                            .border_color(AstraTheme::accent_tspu_warn())
                            .text_size(px(11.0))
                            .text_color(AstraTheme::warn_text())
                            .child(format!(
                                "⚠ Камера работает в режиме {}×{} @ {} FPS (выбрано {} FPS — выбран ближайший поддерживаемый режим, потолок {:.1} Мбит/с)",
                                info.width, info.height, info.actual_fps, info.requested_fps, actual_mbps
                            )),
                    );
                } else {
                    card = card.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.0))
                            .text_color(AstraTheme::emerald_text())
                            .child(format!(
                                "Активный поток камеры: {}×{} @ {} FPS • потолок {:.1} Мбит/с • H.264",
                                info.width, info.height, info.actual_fps, actual_mbps
                            )),
                    );
                }
            } else {
                card = card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_secondary())
                        .child(format!(
                            "Профиль камеры: до 720p • {} • потолок {:.1} Мбит/с • H.264",
                            dsp.camera_fps.label(),
                            cam_fps_mbps
                        )),
                );
            }

            card.child(render_toggle_pill(
                "set-cam-state",
                "Камера в текущем голосовом канале",
                cam_live_on,
                move |this, _, _, cx| {
                    this.toggle_voice_camera(cx);
                },
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.0))
                    .text_color(AstraTheme::text_muted())
                    .child(
                        "Выбранная камера и частота кадров (30 / 60 / 120 FPS) применяются в видеозвонках на лету; если физическая камера не поддерживает выбранные 60/120 FPS, автоматически выбирается ближайший поддерживаемый режим. Видеокружки всегда пишутся в 24 FPS.",
                    ),
            )
        })
        .child({
            let (ss_w, ss_h) = dsp.screen_share_resolution.dimensions();
            let ss_fps = dsp.screen_share_fps.as_u32();
            let ss_mbps =
                screen_share_max_bitrate_bps(dsp.screen_share_resolution, dsp.screen_share_fps)
                    / 1_000_000;
            render_section_card("🖥️ Демонстрация экрана")
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child("Максимальное разрешение потока"),
                )
                .child(
                    div().flex().flex_wrap().gap_2().children(
                        ScreenShareResolution::ALL.into_iter().enumerate().map(|(i, res)| {
                            let is_sel = dsp.screen_share_resolution == res;
                            div()
                                .id(SharedString::from(format!("settings-ss-res-{i}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if is_sel {
                                    AstraTheme::active_channel_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .border_1()
                                .border_color(if is_sel {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .font_weight(if is_sel {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_screen_share_resolution(res, cx);
                                }))
                                .child(res.label())
                        }),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child("Частота кадров (FPS)"),
                )
                .child(
                    div().flex().flex_wrap().gap_2().children(
                        ScreenShareFps::ALL.into_iter().enumerate().map(|(i, fps)| {
                            let is_sel = dsp.screen_share_fps == fps;
                            div()
                                .id(SharedString::from(format!("settings-ss-fps-{i}")))
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if is_sel {
                                    AstraTheme::active_channel_bg()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .border_1()
                                .border_color(if is_sel {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .font_weight(if is_sel {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_screen_share_fps(fps, cx);
                                }))
                                .child(fps.label())
                        }),
                    ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_secondary())
                        .child(format!(
                            "Активный профиль: {ss_w}×{ss_h} • {ss_fps} FPS • потолок {ss_mbps} Мбит/с • H.264 • приоритет чёткости (без скрытого даунскейла)"
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child(
                            "Реальные 120–180 FPS и 4K зависят от частоты обновления монитора, аппаратного энкодера (NVENC/AMF/QSV) и пропускной способности сети. При захвате монитора процесс Astra автоматически исключён из звука WASAPI Process Loopback.",
                        ),
                )
        })
}

fn update_glow_prefs<F>(
    this: &mut AstraWorkspaceView,
    cx: &mut Context<AstraWorkspaceView>,
    mutate: F,
) where
    F: FnOnce(&mut AppearancePrefs, &mut SettingsModalState),
{
    if let AppScreen::Workspace(ref mut w) = this.screen {
        mutate(&mut w.appearance, &mut w.settings_modal);
        AstraTheme::apply_appearance(&w.appearance);
        let _ = DesktopPrefsStore::save_json(&this.store, KEY_APPEARANCE, &w.appearance);
        cx.notify();
    }
}

#[allow(clippy::too_many_arguments)]
fn render_color_preset_row(
    row_label: &str,
    id_prefix: &str,
    presets: &[GlowColorPreset],
    active_preset: GlowColorPreset,
    auto_fallback_rgb: u32,
    custom_hex_saved: Option<&str>,
    hex_draft: &str,
    hex_focused: bool,
    target: ColorTarget,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let custom_active = active_preset == GlowColorPreset::Custom;
    let hex_dot_rgb = parse_hex_rgb(hex_draft)
        .or_else(|| custom_hex_saved.and_then(parse_hex_rgb))
        .unwrap_or(auto_fallback_rgb);
    let hex_label = if hex_focused {
        if hex_draft.is_empty() {
            "▎".to_string()
        } else {
            format!("{hex_draft}▎")
        }
    } else if custom_active {
        custom_hex_saved
            .and_then(parse_hex_rgb)
            .map(format_hex_rgb)
            .unwrap_or_else(|| "#RRGGBB".to_string())
    } else {
        "#RRGGBB".to_string()
    };

    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_secondary())
                .child(row_label.to_string()),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .children(presets.iter().enumerate().map(|(i, pr)| {
                    let preset = *pr;
                    let is_sel = active_preset == preset;
                    let dot_hex = preset.hex_u32().unwrap_or(auto_fallback_rgb);
                    div()
                        .id(SharedString::from(format!("{id_prefix}-preset-{i}")))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(if is_sel {
                            AstraTheme::active_channel_bg()
                        } else {
                            AstraTheme::input_recessed()
                        })
                        .border_1()
                        .border_color(if is_sel {
                            rgb(dot_hex)
                        } else {
                            AstraTheme::divider()
                        })
                        .hover(|s| s.bg(AstraTheme::hover_row()))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            update_glow_prefs(this, cx, |app, st| {
                                match target {
                                    ColorTarget::CursorGlow => app.cursor_glow_color = preset,
                                    ColorTarget::AmbientGlow => app.ambient_glow_color = preset,
                                    ColorTarget::Wallpaper => app.wallpaper_color = preset,
                                }
                                st.active_input = None;
                            });
                        }))
                        .child(
                            div()
                                .size(px(10.0))
                                .rounded_full()
                                .bg(rgb(dot_hex))
                                .border_1()
                                .border_color(rgba(0xffffff40)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(if is_sel {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .child(preset.label()),
                        )
                }))
                .child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-hex")))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_text()
                        .bg(if custom_active || hex_focused {
                            AstraTheme::active_channel_bg()
                        } else {
                            AstraTheme::input_recessed()
                        })
                        .border_1()
                        .border_color(if hex_focused {
                            AstraTheme::accent_primary_hover()
                        } else if custom_active {
                            rgb(hex_dot_rgb)
                        } else {
                            AstraTheme::divider()
                        })
                        .hover(|s| s.bg(AstraTheme::hover_row()))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            update_glow_prefs(this, cx, |app, st| match target {
                                ColorTarget::CursorGlow => {
                                    st.active_input =
                                        Some(SettingsInputField::AppearanceCursorGlowHex);
                                    if st.cursor_glow_hex_draft.is_empty() {
                                        st.cursor_glow_hex_draft = app
                                            .cursor_glow_custom_hex
                                            .clone()
                                            .unwrap_or_else(|| format_hex_rgb(auto_fallback_rgb));
                                    }
                                    if let Some(rgb_val) = parse_hex_rgb(&st.cursor_glow_hex_draft)
                                    {
                                        app.cursor_glow_color = GlowColorPreset::Custom;
                                        app.cursor_glow_custom_hex = Some(format_hex_rgb(rgb_val));
                                    }
                                }
                                ColorTarget::AmbientGlow => {
                                    st.active_input =
                                        Some(SettingsInputField::AppearanceAmbientGlowHex);
                                    if st.ambient_glow_hex_draft.is_empty() {
                                        st.ambient_glow_hex_draft = app
                                            .ambient_glow_custom_hex
                                            .clone()
                                            .unwrap_or_else(|| format_hex_rgb(auto_fallback_rgb));
                                    }
                                    if let Some(rgb_val) = parse_hex_rgb(&st.ambient_glow_hex_draft)
                                    {
                                        app.ambient_glow_color = GlowColorPreset::Custom;
                                        app.ambient_glow_custom_hex = Some(format_hex_rgb(rgb_val));
                                    }
                                }
                                ColorTarget::Wallpaper => {
                                    st.active_input =
                                        Some(SettingsInputField::AppearanceWallpaperHex);
                                    if st.wallpaper_hex_draft.is_empty() {
                                        st.wallpaper_hex_draft = app
                                            .wallpaper_custom_hex
                                            .clone()
                                            .unwrap_or_else(|| format_hex_rgb(auto_fallback_rgb));
                                    }
                                    if let Some(rgb_val) = parse_hex_rgb(&st.wallpaper_hex_draft) {
                                        app.wallpaper_color = GlowColorPreset::Custom;
                                        app.wallpaper_custom_hex = Some(format_hex_rgb(rgb_val));
                                    }
                                }
                            });
                        }))
                        .child(
                            div()
                                .size(px(10.0))
                                .rounded_full()
                                .bg(rgb(hex_dot_rgb))
                                .border_1()
                                .border_color(rgba(0xffffff40)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(if custom_active || hex_focused {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if custom_active || hex_focused {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .child(hex_label),
                        ),
                ),
        )
}

fn render_appearance_tab(
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let app = &ws.appearance;
    let st = &ws.settings_modal;
    let dragging_id = st.active_slider.map(|d| d.id);
    let bounds_map = st.slider_bounds.clone();
    let auto_ambient_rgb = app.accent.light_u32();
    let auto_wallpaper_rgb = app.accent.hex_u32();
    let default_cursor_rgb = 0xf2f7ff;
    let speed_label = if app.wallpaper_speed_pct == 0 {
        "Пауза (0%)".to_string()
    } else {
        format!("{}%", app.wallpaper_speed_pct)
    };

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            render_section_card("🎨 Акцентный цвет и база")
                .child(div().grid().grid_cols(3).gap_2().children(
                    AccentColorId::all().iter().enumerate().map(|(i, ac)| {
                        let c = *ac;
                        let active = app.accent == c;
                        div()
                            .id(SharedString::from(format!("acc-color-{i}")))
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if active {
                                AstraTheme::pill_hover()
                            } else {
                                AstraTheme::input_recessed()
                            })
                            .border_1()
                            .border_color(if active {
                                rgb(c.hover_u32())
                            } else {
                                AstraTheme::divider()
                            })
                            .flex()
                            .items_center()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.appearance.accent = c;
                                    AstraTheme::apply_appearance(&w.appearance);
                                    let _ = DesktopPrefsStore::save_json(
                                        &this.store,
                                        KEY_APPEARANCE,
                                        &w.appearance,
                                    );
                                    cx.notify();
                                }
                            }))
                            .child(div().size(px(12.0)).rounded_full().bg(rgb(c.hex_u32())))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .child(c.label()),
                            )
                    }),
                ))
                .child(render_toggle_pill(
                    "app-amoled-toggle",
                    "🖤 True #000000 AMOLED-фон",
                    app.amoled_black,
                    |this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.appearance.amoled_black = !w.appearance.amoled_black;
                            AstraTheme::apply_appearance(&w.appearance);
                            let _ = DesktopPrefsStore::save_json(
                                &this.store,
                                KEY_APPEARANCE,
                                &w.appearance,
                            );
                            cx.notify();
                        }
                    },
                    cx,
                )),
        )
        .child(
            render_section_card("🪟 Параметры Liquid Glass / Matte")
                .child(div().grid().grid_cols(2).gap_2().children(
                    GlassPresetId::all().iter().enumerate().map(|(i, pr)| {
                        let p = *pr;
                        let active = app.glass_preset == p;
                        div()
                            .id(SharedString::from(format!("glass-preset-{i}")))
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if active {
                                AstraTheme::active_channel_bg()
                            } else {
                                AstraTheme::input_recessed()
                            })
                            .border_1()
                            .border_color(if active {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::divider()
                            })
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.appearance.apply_preset(p);
                                    AstraTheme::apply_appearance(&w.appearance);
                                    let _ = DesktopPrefsStore::save_json(
                                        &this.store,
                                        KEY_APPEARANCE,
                                        &w.appearance,
                                    );
                                    cx.notify();
                                }
                            }))
                            .child(p.label())
                    }),
                ))
                .child(render_toggle_pill(
                    "app-matte-toggle",
                    "Matte-режим (плотный матовый контраст без полупрозрачности)",
                    app.matte_mode,
                    |this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.appearance.matte_mode = !w.appearance.matte_mode;
                            AstraTheme::apply_appearance(&w.appearance);
                            let _ = DesktopPrefsStore::save_json(
                                &this.store,
                                KEY_APPEARANCE,
                                &w.appearance,
                            );
                            cx.notify();
                        }
                    },
                    cx,
                ))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("Полотно чата"),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .gap_2()
                                .children(ChatCanvasMode::all().iter().enumerate().map(
                                    |(i, mode)| {
                                        let m_id = *mode;
                                        let active = app.chat_canvas_mode == m_id;
                                        div()
                                            .id(SharedString::from(format!("canvas-mode-{i}")))
                                            .flex_1()
                                            .min_w_0()
                                            .p_3()
                                            .rounded(px(12.0))
                                            .cursor_pointer()
                                            .bg(if active {
                                                AstraTheme::active_channel_bg()
                                            } else {
                                                AstraTheme::input_recessed()
                                            })
                                            .when(!active, |s| {
                                                s.hover(|h| h.bg(AstraTheme::pill_hover()))
                                            })
                                            .border_1()
                                            .border_color(if active {
                                                AstraTheme::accent_primary()
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.appearance.chat_canvas_mode = m_id;
                                                    AstraTheme::apply_appearance(&w.appearance);
                                                    let _ = DesktopPrefsStore::save_json(
                                                        &this.store,
                                                        KEY_APPEARANCE,
                                                        &w.appearance,
                                                    );
                                                }
                                                cx.notify();
                                            }))
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.0))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(div().text_sm().child(m_id.emoji()))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(AstraTheme::text_primary())
                                                            .child(m_id.label()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .text_size(px(11.0))
                                                    .line_height(px(14.5))
                                                    .text_color(AstraTheme::text_muted())
                                                    .child(m_id.subtitle()),
                                            )
                                    },
                                )),
                        ),
                )
                .child(render_slider_row(
                    "slider-glass-clarity",
                    SettingsSliderId::GlassClarity,
                    "Прозрачность стекла",
                    Some("Насколько просвечивают обои и сообщения сквозь острова и модалки (0% — плотное, 100% — кристальное)"),
                    format!("{}%", app.clarity_pct),
                    i32_to_slider_ratio(i32::from(app.clarity_pct), 0, 100),
                    dragging_id == Some(SettingsSliderId::GlassClarity),
                    bounds_map.clone(),
                    cx,
                ))
                .child(render_slider_row(
                    "slider-glass-blur",
                    SettingsSliderId::GlassBlur,
                    "Размытие и преломление",
                    Some("Матовое размытие фона (Kawase blur) и сила линзы по краям (0% — резкое стекло без мыла)"),
                    format!("{}%", app.blur_pct),
                    i32_to_slider_ratio(i32::from(app.blur_pct), 0, 100),
                    dragging_id == Some(SettingsSliderId::GlassBlur),
                    bounds_map.clone(),
                    cx,
                )),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .p_4()
                .rounded(px(16.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_xs()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("✨ Подсветка стекла и «фонарик»"),
                        )
                        .child(
                            div()
                                .id("btn-glow-reset")
                                .flex_shrink_0()
                                .px_2()
                                .py(px(3.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_light())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    update_glow_prefs(this, cx, |app, st| {
                                        app.reset_glow_defaults();
                                        st.cursor_glow_hex_draft.clear();
                                        st.ambient_glow_hex_draft.clear();
                                        st.active_input = None;
                                    });
                                }))
                                .child("↺ Сбросить"),
                        ),
                )
                .child(render_slider_row(
                    "slider-cursor-glow",
                    SettingsSliderId::CursorGlow,
                    "Яркость «фонарика» (курсор)",
                    None,
                    format!("{}%", app.cursor_glow_pct),
                    i32_to_slider_ratio(i32::from(app.cursor_glow_pct), 0, 200),
                    dragging_id == Some(SettingsSliderId::CursorGlow),
                    bounds_map.clone(),
                    cx,
                ))
                .child(render_color_preset_row(
                    "Цвет «фонарика» (курсор)",
                    "glow-cursor",
                    GlowColorPreset::cursor_presets(),
                    app.cursor_glow_color,
                    default_cursor_rgb,
                    app.cursor_glow_custom_hex.as_deref(),
                    &st.cursor_glow_hex_draft,
                    st.active_input == Some(SettingsInputField::AppearanceCursorGlowHex),
                    ColorTarget::CursorGlow,
                    cx,
                ))
                .child(render_slider_row(
                    "slider-ambient-glow",
                    SettingsSliderId::AmbientGlow,
                    "Яркость общего свечения (кромки и glow)",
                    None,
                    format!("{}%", app.ambient_glow_pct),
                    i32_to_slider_ratio(i32::from(app.ambient_glow_pct), 0, 200),
                    dragging_id == Some(SettingsSliderId::AmbientGlow),
                    bounds_map.clone(),
                    cx,
                ))
                .child(render_color_preset_row(
                    "Цвет общего свечения (кромки и glow)",
                    "glow-ambient",
                    GlowColorPreset::ambient_presets(),
                    app.ambient_glow_color,
                    auto_ambient_rgb,
                    app.ambient_glow_custom_hex.as_deref(),
                    &st.ambient_glow_hex_draft,
                    st.active_input == Some(SettingsInputField::AppearanceAmbientGlowHex),
                    ColorTarget::AmbientGlow,
                    cx,
                )),
        )
        .child(
            render_section_card("🌌 Процедурные обои (D3D11-шейдер)")
                .child(div().flex().flex_wrap().gap_2().children(
                    ChatWallpaperId::all().iter().enumerate().map(|(i, wp)| {
                        let w_id = *wp;
                        let active = app.chat_wallpaper == w_id;
                        div()
                            .id(SharedString::from(format!("wallpaper-{i}")))
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if active {
                                AstraTheme::active_channel_bg()
                            } else {
                                AstraTheme::input_recessed()
                            })
                            .border_1()
                            .border_color(if active {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::divider()
                            })
                            .text_xs()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.appearance.chat_wallpaper = w_id;
                                    AstraTheme::apply_appearance(&w.appearance);
                                    let _ = DesktopPrefsStore::save_json(
                                        &this.store,
                                        KEY_APPEARANCE,
                                        &w.appearance,
                                    );
                                }
                                cx.notify();
                            }))
                            .child(format!("{} {}", w_id.emoji(), w_id.label()))
                    }),
                ))
                .child(render_color_preset_row(
                    "Цвет обоев / дыма",
                    "wallpaper-color",
                    GlowColorPreset::ambient_presets(),
                    app.wallpaper_color,
                    auto_wallpaper_rgb,
                    app.wallpaper_custom_hex.as_deref(),
                    &st.wallpaper_hex_draft,
                    st.active_input == Some(SettingsInputField::AppearanceWallpaperHex),
                    ColorTarget::Wallpaper,
                    cx,
                ))
                .child(render_slider_row(
                    "slider-wp-brightness",
                    SettingsSliderId::WallpaperBrightness,
                    "Яркость фона",
                    Some("Насыщенность дыма, авроры, каустики и звёзд над обсидиановой базой"),
                    format!("{}%", app.wallpaper_brightness_pct),
                    i32_to_slider_ratio(i32::from(app.wallpaper_brightness_pct), 0, 200),
                    dragging_id == Some(SettingsSliderId::WallpaperBrightness),
                    bounds_map.clone(),
                    cx,
                ))
                .child(render_slider_row(
                    "slider-wp-speed",
                    SettingsSliderId::WallpaperSpeed,
                    "Скорость анимации",
                    Some("Нативный vsync-цикл без CPU-таймера (0% ставит движение на паузу)"),
                    speed_label,
                    i32_to_slider_ratio(i32::from(app.wallpaper_speed_pct), 0, 200),
                    dragging_id == Some(SettingsSliderId::WallpaperSpeed),
                    bounds_map,
                    cx,
                ))
                .child(render_toggle_pill(
                    "toggle-wallpaper-anim",
                    "Анимация фона (плавный VSync)",
                    app.wallpaper_animated,
                    |this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.appearance.wallpaper_animated = !w.appearance.wallpaper_animated;
                            AstraTheme::apply_appearance(&w.appearance);
                            let _ = DesktopPrefsStore::save_json(
                                &this.store,
                                KEY_APPEARANCE,
                                &w.appearance,
                            );
                        }
                        cx.notify();
                    },
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child("Масштаб шрифта:"),
                        )
                        .children([90u16, 100, 112, 125].into_iter().map(|scale| {
                            let active = app.font_scale_pct == scale;
                            div()
                                .id(SharedString::from(format!("font-scale-{scale}")))
                                .px_3()
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if active {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::input_recessed()
                                })
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.appearance.font_scale_pct = scale;
                                        AstraTheme::apply_appearance(&w.appearance);
                                        let _ = DesktopPrefsStore::save_json(
                                            &this.store,
                                            KEY_APPEARANCE,
                                            &w.appearance,
                                        );
                                        cx.notify();
                                    }
                                }))
                                .child(format!("{scale}%"))
                        })),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .mt_1()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::glass_side_bg())
                        .border_1()
                        .border_color(AstraTheme::glass_contour())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(AstraTheme::scaled_px(14.0))
                                .text_color(AstraTheme::text_primary())
                                .child("Предпросмотр размера текста и прозрачности стекла"),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py(px(3.0))
                                .rounded_full()
                                .bg(AstraTheme::active_channel_bg())
                                .text_size(AstraTheme::scaled_px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::accent_primary_light())
                                .child(format!(
                                    "{} • {}%",
                                    app.glass_preset.label(),
                                    app.font_scale_pct
                                )),
                        ),
                ),
        )
}

fn render_profile_tab(ws: &LiveWorkspaceState, cx: &mut Context<AstraWorkspaceView>) -> gpui::Div {
    let st = &ws.settings_modal;
    let me = ws.snapshot.current_user.as_ref();
    let me_id = me.map(|u| u.id.as_str()).unwrap_or("me");
    let me_role = me.map(|u| u.role.as_str()).unwrap_or("user");
    let me_username = me.map(|u| u.username.as_str()).unwrap_or("user");
    let preview_name = if st.display_name.trim().is_empty() {
        me.map(|u| u.effective_display_name()).unwrap_or("Вы")
    } else {
        st.display_name.trim()
    };
    let preview_raw_av = if !st.custom_avatar_url.trim().is_empty() {
        st.custom_avatar_url.as_str()
    } else {
        st.avatar_emoji.as_str()
    };
    let preview_cached = if !st.custom_avatar_url.trim().is_empty() {
        lookup_cached_avatar(None, &st.custom_avatar_url, &ws.avatar_cache)
    } else {
        None
    };
    let preview_banner_img = me.and_then(|u| ws.resolve_user_banner_image(u));
    let has_custom_banner = me
        .is_some_and(|u| ws.local_banner_files.contains_key(&u.id) || preview_banner_img.is_some());
    let is_animated_banner = preview_banner_img
        .as_ref()
        .is_some_and(|img| img.frame_count() > 1);

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        // Live banner + avatar preview
        .child(
            div()
                .flex_shrink_0()
                .rounded(px(18.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::card_border())
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .pt(px(8.0))
                        .px(px(8.0))
                        .child(render_inlaid_banner_surface(
                            "settings-profile-live-banner",
                            86.0,
                            12.0,
                            Some(&st.banner_preset_id),
                            me_role,
                            preview_banner_img.clone(),
                        )),
                )
                .child(
                    div()
                        .px_4()
                        .pb_3()
                        .mt(px(-26.0))
                        .flex()
                        .items_end()
                        .gap_3()
                        .child(
                            div()
                                .id("settings-profile-live-avatar")
                                .p_1()
                                .rounded_full()
                                .bg(AstraTheme::bg_void())
                                .child(render_nexus_avatar(
                                    60.0,
                                    me_id,
                                    preview_raw_av,
                                    preview_name,
                                    preview_cached,
                                    true,
                                    true,
                                    false,
                                )),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .pb(px(2.0))
                                .flex()
                                .flex_col()
                                .child({
                                    let mut r =
                                        div().flex().flex_wrap().items_center().gap(px(6.0)).child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::EXTRA_BOLD)
                                                .text_color(AstraTheme::text_primary())
                                                .child(preview_name.to_string()),
                                        );
                                    if let Some(b) = render_role_badge(
                                        me_role,
                                        st.hide_role_badge,
                                        RoleBadgeVariant::Pill,
                                    ) {
                                        r = r.child(b);
                                    }
                                    if let Some(tb) = render_custom_title_badge(
                                        Some(st.custom_title.as_str()),
                                        Some(st.custom_title_color.as_str()),
                                    ) {
                                        r = r.child(tb);
                                    }
                                    r
                                })
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child(if st.status_text.trim().is_empty() {
                                            format!("@{me_username}")
                                        } else {
                                            format!(
                                                "{} {}",
                                                st.status_emoji.trim(),
                                                st.status_text.trim()
                                            )
                                        }),
                                ),
                        ),
                ),
        )
        .child(
            render_section_card("✏️ Имя и аватар")
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(AstraTheme::text_secondary())
                                .child("Отображаемое имя"),
                        )
                        .child(
                            div()
                                .id("input-prof-display-name")
                                .px_3()
                                .py(px(8.0))
                                .rounded(px(10.0))
                                .cursor_text()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileDisplayName)
                                    {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    },
                                )
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.active_input =
                                            Some(SettingsInputField::ProfileDisplayName);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileDisplayName)
                                    {
                                        format!("{}▌", st.display_name)
                                    } else if st.display_name.is_empty() {
                                        "Введите имя...".to_string()
                                    } else {
                                        st.display_name.clone()
                                    },
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .child("Аватар профиля (эмодзи или локальный файл)"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(AstraTheme::text_muted())
                                        .child("PNG, JPG, WebP или GIF (анимация) • до 12 МБ"),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(!st.custom_avatar_url.trim().is_empty(), |row| {
                                    row.child(
                                        div()
                                            .id("btn-prof-clear-avatar")
                                            .px_2()
                                            .py_1()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(AstraTheme::danger_soft_bg())
                                            .text_size(px(11.0))
                                            .text_color(AstraTheme::danger_text())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.settings_modal.custom_avatar_url.clear();
                                                    w.settings_modal.pending_avatar_file = None;
                                                    w.settings_modal.avatar_notice = None;
                                                }
                                                this.clear_draft_avatar_cache(cx);
                                                cx.notify();
                                            }))
                                            .child("Убрать фото"),
                                    )
                                })
                                .child(
                                    div()
                                        .id("btn-prof-pick-avatar")
                                        .px_3()
                                        .py_1()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_pick_profile_avatar(cx);
                                        }))
                                        .child(if st.avatar_picking {
                                            "⏳ Выбор..."
                                        } else {
                                            "🖼️ Выбрать фото/GIF"
                                        }),
                                ),
                        ),
                )
                .when_some(
                    st.avatar_notice.clone().or_else(|| {
                        st.pending_avatar_file.as_ref().map(|f| {
                            (
                                true,
                                format!("Готов к загрузке: {} — нажмите «Сохранить»", f.file_name),
                            )
                        })
                    }),
                    |card, (ok, msg)| {
                        let has_pending = st.pending_avatar_file.is_some();
                        let saving_now = st.profile_saving;
                        card.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px_3()
                                .py(px(6.0))
                                .rounded(px(10.0))
                                .bg(if ok {
                                    AstraTheme::emerald_soft_bg()
                                } else {
                                    AstraTheme::danger_soft_bg()
                                })
                                .border_1()
                                .border_color(if ok {
                                    rgba(0x10b98144)
                                } else {
                                    rgba(0xef444455)
                                })
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .text_size(px(11.0))
                                        .text_color(if ok {
                                            AstraTheme::emerald_text()
                                        } else {
                                            AstraTheme::danger_text()
                                        })
                                        .child(msg),
                                )
                                .when(has_pending, |row| {
                                    row.child(
                                        div()
                                            .id("btn-save-avatar-inline")
                                            .flex_shrink_0()
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(if saving_now {
                                                AstraTheme::pill_idle()
                                            } else {
                                                AstraTheme::accent_primary()
                                            })
                                            .hover(|s| {
                                                s.bg(if saving_now {
                                                    AstraTheme::pill_idle()
                                                } else {
                                                    AstraTheme::accent_primary_hover()
                                                })
                                            })
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_profile_from_settings(cx);
                                            }))
                                            .child(if saving_now {
                                                "⏳ Сохранение..."
                                            } else if ok {
                                                "💾 Сохранить"
                                            } else {
                                                "🔄 Повторить"
                                            }),
                                    )
                                }),
                        )
                    },
                )
                .child(div().flex().flex_wrap().gap_2().children(
                    AVATAR_EMOJIS.iter().enumerate().map(|(i, em)| {
                        let em_s = (*em).to_string();
                        let active =
                            st.custom_avatar_url.trim().is_empty() && st.avatar_emoji == em_s;
                        div()
                            .id(SharedString::from(format!("prof-emoji-{i}")))
                            .size(px(32.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(if active {
                                AstraTheme::active_channel_bg()
                            } else {
                                AstraTheme::input_recessed()
                            })
                            .border_1()
                            .border_color(if active {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::divider()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.settings_modal.avatar_emoji = em_s.clone();
                                    w.settings_modal.custom_avatar_url.clear();
                                    w.settings_modal.pending_avatar_file = None;
                                    w.settings_modal.avatar_notice = None;
                                }
                                this.clear_draft_avatar_cache(cx);
                                cx.notify();
                            }))
                            .child(*em)
                    }),
                )),
        )
        .child(
            render_section_card("🖼️ Баннер профиля")
                .child(
                    render_inlaid_banner_surface(
                        "settings-profile-section-banner",
                        84.0,
                        13.0,
                        Some(&st.banner_preset_id),
                        me_role,
                        preview_banner_img,
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(8.0))
                            .left(px(8.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded_full()
                            .bg(rgba(0x080714a6))
                            .border_1()
                            .border_color(rgba(0xffffff2c))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(AstraTheme::text_secondary())
                            .child(if is_animated_banner {
                                "Анимация • локально"
                            } else if has_custom_banner {
                                "Своё фото • локально"
                            } else {
                                "Градиент по умолчанию"
                            }),
                    ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-prof-pick-banner")
                                .flex_shrink_0()
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_pick_profile_banner(cx);
                                }))
                                .child(if st.banner_picking {
                                    "⏳ Загрузка..."
                                } else {
                                    "🖼️ Загрузить изображение"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-prof-reset-banner")
                                .flex_shrink_0()
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if has_custom_banner {
                                    AstraTheme::danger_soft_bg()
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .hover(|s| {
                                    s.bg(if has_custom_banner {
                                        rgba(0xef444438)
                                    } else {
                                        AstraTheme::pill_hover()
                                    })
                                })
                                .border_1()
                                .border_color(if has_custom_banner {
                                    rgba(0xef444455)
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if has_custom_banner {
                                    AstraTheme::danger_text()
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_profile_banner(cx);
                                }))
                                .child("↺ Сбросить на градиент"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child(CUSTOM_BANNER_HINT),
                )
                .when_some(st.banner_notice.as_ref(), |card, (ok, msg)| {
                    card.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(if *ok {
                                AstraTheme::emerald_soft_bg()
                            } else {
                                AstraTheme::danger_soft_bg()
                            })
                            .text_xs()
                            .text_color(if *ok {
                                AstraTheme::emerald_text()
                            } else {
                                AstraTheme::danger_text()
                            })
                            .child(msg.clone()),
                    )
                })
                .child(div().grid().grid_cols(4).gap_2().children(
                    PROFILE_BANNERS.iter().enumerate().map(|(i, b)| {
                        let active = st.banner_preset_id == b.id;
                        let bid = b.id.to_string();
                        div()
                            .id(SharedString::from(format!("prof-banner-{i}")))
                            .rounded(px(10.0))
                            .overflow_hidden()
                            .cursor_pointer()
                            .border_1()
                            .border_color(if active {
                                AstraTheme::accent_primary_light()
                            } else {
                                AstraTheme::divider()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.settings_modal.banner_preset_id = bid.clone();
                                    cx.notify();
                                }
                            }))
                            .child(
                                div()
                                    .h(px(22.0))
                                    .w_full()
                                    .bg(banner_gradient(Some(b.id), me_role)),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(3.0))
                                    .bg(AstraTheme::input_recessed())
                                    .text_size(px(10.0))
                                    .truncate()
                                    .child(b.name),
                            )
                    }),
                )),
        )
        .child(
            render_section_card("💬 Кастомный статус и титул")
                .child(div().flex().flex_wrap().gap(px(6.0)).children(
                    STATUS_PRESETS.iter().enumerate().map(|(i, (em, tx))| {
                        let em_s = (*em).to_string();
                        let tx_s = (*tx).to_string();
                        div()
                            .id(SharedString::from(format!("prof-st-preset-{i}")))
                            .px_2()
                            .py(px(4.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_size(px(11.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.settings_modal.status_emoji = em_s.clone();
                                    w.settings_modal.status_text = tx_s.clone();
                                    cx.notify();
                                }
                            }))
                            .child(format!("{em} {tx}"))
                    }),
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("input-prof-st-emoji")
                                .w(px(54.0))
                                .px_2()
                                .py(px(7.0))
                                .rounded(px(10.0))
                                .cursor_text()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileStatusEmoji)
                                    {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    },
                                )
                                .text_center()
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.active_input =
                                            Some(SettingsInputField::ProfileStatusEmoji);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileStatusEmoji)
                                    {
                                        format!("{}▌", st.status_emoji)
                                    } else {
                                        st.status_emoji.clone()
                                    },
                                ),
                        )
                        .child(
                            div()
                                .id("input-prof-st-text")
                                .min_w_0()
                                .flex_1()
                                .px_3()
                                .py(px(7.0))
                                .rounded(px(10.0))
                                .cursor_text()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileStatusText)
                                    {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    },
                                )
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.active_input =
                                            Some(SettingsInputField::ProfileStatusText);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileStatusText)
                                    {
                                        format!("{}▌", st.status_text)
                                    } else if st.status_text.is_empty() {
                                        "Текст статуса / описание...".to_string()
                                    } else {
                                        st.status_text.clone()
                                    },
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("input-prof-title")
                                .min_w_0()
                                .flex_1()
                                .px_3()
                                .py(px(7.0))
                                .rounded(px(10.0))
                                .cursor_text()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileCustomTitle)
                                    {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    },
                                )
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.active_input =
                                            Some(SettingsInputField::ProfileCustomTitle);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    if st.active_input
                                        == Some(SettingsInputField::ProfileCustomTitle)
                                    {
                                        format!("{}▌", st.custom_title)
                                    } else if st.custom_title.is_empty() {
                                        "Кастомный титул (напр. Легенда)".to_string()
                                    } else {
                                        st.custom_title.clone()
                                    },
                                ),
                        )
                        .children(TITLE_SWATCHES.iter().enumerate().map(|(i, hex)| {
                            let h_str = (*hex).to_string();
                            let active = st.custom_title_color.eq_ignore_ascii_case(hex);
                            let raw_hex = u32::from_str_radix(&hex[1..], 16).unwrap_or(0xa855f7);
                            div()
                                .id(SharedString::from(format!("prof-title-col-{i}")))
                                .size(px(22.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(rgb(raw_hex))
                                .border_2()
                                .border_color(if active {
                                    AstraTheme::text_primary()
                                } else {
                                    rgba(0x00000000)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.custom_title_color = h_str.clone();
                                        cx.notify();
                                    }
                                }))
                        })),
                )
                .when(is_staff_role(me_role), |card| {
                    card.child(render_toggle_pill(
                        "prof-hide-role-toggle",
                        "Скрыть плашку роли (DEV / MOD)",
                        st.hide_role_badge,
                        |this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.settings_modal.hide_role_badge =
                                    !w.settings_modal.hide_role_badge;
                                cx.notify();
                            }
                        },
                        cx,
                    ))
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p_3()
                        .rounded(px(14.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("🔒 ПРИВАТНОСТЬ ЛИЧНЫХ СООБЩЕНИЙ"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .children(DmPrivacy::ALL_OPTIONS.into_iter().map(|opt| {
                                    let active = st.dm_privacy == opt;
                                    let pill_id = match opt {
                                        DmPrivacy::FriendsOnly => "btn-dm-privacy-friends",
                                        DmPrivacy::FriendsAndServers => "btn-dm-privacy-servers",
                                        DmPrivacy::Everyone => "btn-dm-privacy-everyone",
                                    };
                                    div()
                                        .id(pill_id)
                                        .px_3()
                                        .py(px(6.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(if active {
                                            AstraTheme::active_channel_bg()
                                        } else {
                                            AstraTheme::pill_idle()
                                        })
                                        .hover(|s| {
                                            if active {
                                                s
                                            } else {
                                                s.bg(AstraTheme::pill_hover())
                                            }
                                        })
                                        .border_1()
                                        .border_color(if active {
                                            rgba(0xa78bfa77)
                                        } else {
                                            AstraTheme::divider()
                                        })
                                        .when(active, |el| {
                                            el.shadow(AstraTheme::active_channel_glow())
                                        })
                                        .text_xs()
                                        .font_weight(if active {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::SEMIBOLD
                                        })
                                        .text_color(if active {
                                            AstraTheme::text_primary()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.settings_modal.dm_privacy = opt;
                                                w.settings_modal.profile_notice = None;
                                                cx.notify();
                                            }
                                        }))
                                        .child(opt.label_ru())
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(AstraTheme::text_muted())
                                .child(st.dm_privacy.description_ru()),
                        ),
                )
                .when_some(st.profile_notice.as_ref(), |card, (ok, msg)| {
                    card.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(if *ok {
                                AstraTheme::emerald_soft_bg()
                            } else {
                                AstraTheme::danger_soft_bg()
                            })
                            .text_xs()
                            .text_color(if *ok {
                                AstraTheme::emerald_text()
                            } else {
                                AstraTheme::danger_text()
                            })
                            .child(msg.clone()),
                    )
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .id("btn-save-profile")
                                .flex_shrink_0()
                                .px_4()
                                .py(px(8.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if st.profile_saving {
                                    AstraTheme::pill_idle()
                                } else {
                                    AstraTheme::accent_primary()
                                })
                                .hover(|s| {
                                    s.bg(if st.profile_saving {
                                        AstraTheme::pill_idle()
                                    } else {
                                        AstraTheme::accent_primary_hover()
                                    })
                                })
                                .shadow(AstraTheme::active_tab_glow())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_profile_from_settings(cx);
                                }))
                                .child(if st.profile_saving {
                                    "⏳ Сохранение..."
                                } else {
                                    "💾 Сохранить профиль"
                                }),
                        ),
                ),
        )
}

fn render_security_input(
    id: &'static str,
    field: SettingsInputField,
    value: &str,
    placeholder: &'static str,
    masked: bool,
    active: Option<SettingsInputField>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let is_active = active == Some(field);
    div()
        .id(id)
        .min_w_0()
        .min_w(px(140.0))
        .flex_1()
        .px_3()
        .py(px(7.0))
        .rounded(px(10.0))
        .cursor_text()
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(if is_active {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .text_xs()
        .on_click(cx.listener(move |this, _, _, cx| {
            if let AppScreen::Workspace(ref mut w) = this.screen {
                w.settings_modal.active_input = Some(field);
                cx.notify();
            }
        }))
        .child(if value.is_empty() {
            if is_active {
                "▌".to_string()
            } else {
                placeholder.to_string()
            }
        } else if masked {
            masked_dots(value.chars().count())
        } else if is_active {
            format!("{value}▌")
        } else {
            value.to_string()
        })
}

fn render_notice_banner((ok, msg): &(bool, String)) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .px_3()
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(if *ok {
            AstraTheme::emerald_soft_bg()
        } else {
            AstraTheme::danger_soft_bg()
        })
        .text_xs()
        .text_color(if *ok {
            AstraTheme::emerald_text()
        } else {
            AstraTheme::danger_text()
        })
        .child(msg.clone())
}

pub fn validate_e2ee_export_passphrases(pass: &str, confirm: &str) -> Result<(), &'static str> {
    if pass.chars().count() < E2EE_BACKUP_MIN_PASSPHRASE_CHARS {
        return Err("Парольная фраза должна содержать минимум 6 символов.");
    }
    if pass != confirm {
        return Err("Пароли бэкапа не совпадают.");
    }
    Ok(())
}

pub fn validate_e2ee_import_inputs(
    has_file: bool,
    pass: &str,
    confirmed: bool,
) -> Result<(), &'static str> {
    if !has_file {
        return Err("Сначала выберите файл бэкапа ключей E2EE.");
    }
    if pass.is_empty() {
        return Err("Введите парольную фразу для расшифровки бэкапа.");
    }
    if !confirmed {
        return Err("Подтвердите замену текущего приватного ключа E2EE.");
    }
    Ok(())
}

fn render_e2ee_backup_card(
    st: &SettingsModalState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let mut card = render_section_card("🔐 Резервное копирование ключей E2EE").child(
        div()
            .w_full()
            .min_w_0()
            .text_size(px(11.5))
            .text_color(AstraTheme::text_secondary())
            .child("Экспорт шифрует приватный ключ P-256 парольной фразой (PBKDF2-HMAC-SHA256 + AES-256-GCM) без записи открытого ключа на диск."),
    );

    card = match st.e2ee_backup_mode {
        E2eeBackupUiMode::Idle => card.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id("btn-sec-e2ee-open-export")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen
                                && !w.settings_modal.e2ee_backup_busy
                            {
                                w.settings_modal.clear_e2ee_backup_secrets();
                                w.settings_modal.e2ee_backup_notice = None;
                                w.settings_modal.e2ee_backup_mode = E2eeBackupUiMode::ExportForm;
                                w.settings_modal.active_input =
                                    Some(SettingsInputField::E2eeExportPass);
                                cx.notify();
                            }
                        }))
                        .child("📤 Экспорт ключей E2EE"),
                )
                .child(
                    div()
                        .id("btn-sec-e2ee-open-import")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_pick_e2ee_backup_file(cx);
                        }))
                        .child(if st.e2ee_backup_busy {
                            "⏳ Открытие..."
                        } else {
                            "📥 Импорт ключей E2EE"
                        }),
                ),
        ),
        E2eeBackupUiMode::ExportForm => card
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(render_security_input(
                        "input-sec-e2ee-export-pass",
                        SettingsInputField::E2eeExportPass,
                        &st.e2ee_export_pass,
                        "Пароль бэкапа (от 6 символов)",
                        true,
                        st.active_input,
                        cx,
                    ))
                    .child(render_security_input(
                        "input-sec-e2ee-export-confirm",
                        SettingsInputField::E2eeExportConfirm,
                        &st.e2ee_export_confirm,
                        "Повторите пароль бэкапа",
                        true,
                        st.active_input,
                        cx,
                    )),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-sec-e2ee-cancel-export")
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen
                                    && !w.settings_modal.e2ee_backup_busy
                                {
                                    w.settings_modal.clear_e2ee_backup_secrets();
                                    w.settings_modal.e2ee_backup_notice = None;
                                    w.settings_modal.active_input = None;
                                    cx.notify();
                                }
                            }))
                            .child("Отмена"),
                    )
                    .child(
                        div()
                            .id("btn-sec-e2ee-do-export")
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if st.e2ee_backup_busy {
                                AstraTheme::pill_idle()
                            } else {
                                AstraTheme::accent_primary()
                            })
                            .hover(|s| {
                                s.bg(if st.e2ee_backup_busy {
                                    AstraTheme::pill_idle()
                                } else {
                                    AstraTheme::accent_primary_hover()
                                })
                            })
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_export_e2ee_backup(cx);
                            }))
                            .child(if st.e2ee_backup_busy {
                                "⏳ Шифрование..."
                            } else {
                                "💾 Сохранить бэкап..."
                            }),
                    ),
            ),
        E2eeBackupUiMode::ImportForm => {
            let file_name = st
                .e2ee_import_file_name
                .as_deref()
                .unwrap_or("файл не выбран");
            let byte_len = st
                .e2ee_import_file_bytes
                .as_ref()
                .map_or(0, |b| b.len() as u64);
            card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_2()
                    .rounded(px(10.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(11.5))
                            .text_color(AstraTheme::text_light())
                            .child(format!("📄 {file_name} ({})", format_bytes(byte_len))),
                    )
                    .child(
                        div()
                            .id("btn-sec-e2ee-reselect-file")
                            .flex_shrink_0()
                            .px_2()
                            .py(px(4.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_size(px(10.5))
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_pick_e2ee_backup_file(cx);
                            }))
                            .child("Выбрать другой"),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(render_security_input(
                        "input-sec-e2ee-import-pass",
                        SettingsInputField::E2eeImportPass,
                        &st.e2ee_import_pass,
                        "Пароль от файла бэкапа",
                        true,
                        st.active_input,
                        cx,
                    )),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(AstraTheme::warn_soft_bg())
                    .text_size(px(11.0))
                    .text_color(AstraTheme::warn_text())
                    .child("⚠️ Импорт заменит текущий приватный ключ E2EE и перерасшифрует кэш сообщений."),
            )
            .child(render_toggle_pill(
                "sec-e2ee-import-confirm-toggle",
                "Подтверждаю замену текущего приватного ключа E2EE",
                st.e2ee_import_confirmed,
                |this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen
                        && !w.settings_modal.e2ee_backup_busy
                    {
                        w.settings_modal.e2ee_import_confirmed =
                            !w.settings_modal.e2ee_import_confirmed;
                        cx.notify();
                    }
                },
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-sec-e2ee-cancel-import")
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen
                                    && !w.settings_modal.e2ee_backup_busy
                                {
                                    w.settings_modal.clear_e2ee_backup_secrets();
                                    w.settings_modal.e2ee_backup_notice = None;
                                    w.settings_modal.active_input = None;
                                    cx.notify();
                                }
                            }))
                            .child("Отмена"),
                    )
                    .child(
                        div()
                            .id("btn-sec-e2ee-do-import")
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if st.e2ee_backup_busy {
                                AstraTheme::pill_idle()
                            } else {
                                AstraTheme::accent_primary()
                            })
                            .hover(|s| {
                                s.bg(if st.e2ee_backup_busy {
                                    AstraTheme::pill_idle()
                                } else {
                                    AstraTheme::accent_primary_hover()
                                })
                            })
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_import_e2ee_backup(cx);
                            }))
                            .child(if st.e2ee_backup_busy {
                                "⏳ Восстановление..."
                            } else {
                                "🔑 Восстановить ключи"
                            }),
                    ),
            )
        }
    };

    if let Some(ref notice) = st.e2ee_backup_notice {
        card = card.child(render_notice_banner(notice));
    }
    card
}

struct OneTimeCodesBoxSpec<'a> {
    title: &'a str,
    codes: &'a [String],
    copy_btn_id: &'static str,
    save_btn_id: &'static str,
    dismiss_btn_id: &'static str,
    save_file_name: &'static str,
    save_context: &'static str,
    notice_target: &'static str,
    extra_warning: Option<&'a str>,
}

fn render_one_time_codes_box(
    spec: OneTimeCodesBoxSpec<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let OneTimeCodesBoxSpec {
        title,
        codes,
        copy_btn_id,
        save_btn_id,
        dismiss_btn_id,
        save_file_name,
        save_context,
        notice_target,
        extra_warning,
    } = spec;
    let codes_text = codes.join("\n");
    let codes_copy = codes_text.clone();
    let codes_save = codes_text;

    let mut box_el = div()
        .w_full()
        .min_w_0()
        .p_3()
        .rounded(px(12.0))
        .bg(AstraTheme::input_recessed())
        .border_1()
        .border_color(rgba(0xf59e0b66))
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::warn_text())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id(copy_btn_id)
                                .px_2()
                                .py(px(3.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    copy_text_to_clipboard(&codes_copy, cx);
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        let notice = Some((
                                            true,
                                            "Коды скопированы в буфер обмена.".to_string(),
                                        ));
                                        if notice_target == "recovery" {
                                            w.settings_modal.recovery_notice = notice;
                                        } else {
                                            w.settings_modal.two_fa_notice = notice;
                                        }
                                        cx.notify();
                                    }
                                }))
                                .child("📋 Скопировать все"),
                        )
                        .child(
                            div()
                                .id(save_btn_id)
                                .px_2()
                                .py(px(3.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_save_codes_txt(
                                        save_file_name,
                                        codes_save.clone(),
                                        save_context,
                                        cx,
                                    );
                                }))
                                .child("💾 Сохранить .txt"),
                        )
                        .child(
                            div()
                                .id(dismiss_btn_id)
                                .px_2()
                                .py(px(3.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        if notice_target == "recovery" {
                                            w.settings_modal.recovery_generated_codes = None;
                                        } else {
                                            w.settings_modal.two_fa_regen_codes = None;
                                        }
                                        cx.notify();
                                    }
                                }))
                                .child("✕ Скрыть"),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(codes.iter().map(|c| {
                    div()
                        .px_2()
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(AstraTheme::bg_void())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_light())
                        .child(c.clone())
                })),
        );

    if let Some(warn) = extra_warning {
        box_el = box_el.child(
            div()
                .text_size(px(11.0))
                .text_color(AstraTheme::warn_text())
                .child(warn.to_string()),
        );
    }

    box_el
}

fn render_recovery_codes_card(
    st: &SettingsModalState,
    two_fa_enabled: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let status_text = if st.recovery_loading && st.recovery_status.is_none() {
        "Загрузка статуса кодов восстановления...".to_string()
    } else if let Some(ref rs) = st.recovery_status {
        if rs.total > 0 {
            format!(
                "Активных кодов восстановления: {} из {}",
                rs.remaining, rs.total
            )
        } else {
            "Коды восстановления ещё не выпущены.".to_string()
        }
    } else {
        "Выпустите 8 одноразовых кодов для самостоятельного сброса пароля без админа.".to_string()
    };

    let has_existing = st.recovery_status.as_ref().is_some_and(|s| s.total > 0);
    let mut card = render_section_card("🆘 Коды восстановления аккаунта (без участия админа)")
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_xs()
                        .text_color(if st.recovery_status.as_ref().is_some_and(|s| s.remaining > 0) {
                            AstraTheme::emerald_text()
                        } else {
                            AstraTheme::text_secondary()
                        })
                        .child(status_text),
                )
                .child(
                    div()
                        .id("btn-sec-recovery-refresh")
                        .px_3()
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_load_recovery_codes_status(cx);
                        }))
                        .child(if st.recovery_loading {
                            "⏳..."
                        } else {
                            "🔄 Обновить"
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(AstraTheme::text_muted())
                .child(if two_fa_enabled {
                    "Одноразовые 12-символьные коды для восстановления входа через «Забыли пароль?». Поскольку у вас включена 2FA, выпуск требует пароль и 6-значный код из приложения."
                } else {
                    "Одноразовые 12-символьные коды для самостоятельного восстановления входа через «Забыли пароль?». Хранятся на сервере только в виде необратимых хешей."
                }),
        );

    let mut form_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(render_security_input(
            "input-sec-recovery-pass",
            SettingsInputField::RecoveryPassword,
            &st.recovery_password,
            "Текущий пароль",
            true,
            st.active_input,
            cx,
        ));

    if two_fa_enabled {
        form_row = form_row.child(render_security_input(
            "input-sec-recovery-totp",
            SettingsInputField::RecoveryTotpCode,
            &st.recovery_totp_code,
            "6-значный код 2FA",
            false,
            st.active_input,
            cx,
        ));
    }

    card = card.child(form_row).child(
        div().w_full().flex().justify_end().child(
            div()
                .id("btn-sec-recovery-generate")
                .px_3()
                .py(px(7.0))
                .rounded(px(10.0))
                .cursor_pointer()
                .bg(if st.recovery_busy {
                    AstraTheme::pill_idle()
                } else {
                    AstraTheme::accent_primary()
                })
                .hover(|s| {
                    s.bg(if st.recovery_busy {
                        AstraTheme::pill_idle()
                    } else {
                        AstraTheme::accent_primary_hover()
                    })
                })
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.trigger_generate_recovery_codes(cx);
                }))
                .child(if st.recovery_busy {
                    "⏳ Выпуск кодов..."
                } else if has_existing {
                    "🔄 Перевыпустить 8 кодов"
                } else {
                    "🔑 Выпустить 8 кодов"
                }),
        ),
    );

    if let Some(ref codes) = st.recovery_generated_codes {
        card = card.child(render_one_time_codes_box(
            OneTimeCodesBoxSpec {
                title: "Новые коды восстановления (показываются один раз — старые аннулированы):",
                codes,
                copy_btn_id: "btn-sec-recovery-copy",
                save_btn_id: "btn-sec-recovery-save",
                dismiss_btn_id: "btn-sec-recovery-dismiss",
                save_file_name: "astra-recovery-codes.txt",
                save_context: "recovery",
                notice_target: "recovery",
                extra_warning: Some(
                    "⚠️ Если сбросить пароль через код восстановления без резервной копии ключа E2EE, прежняя зашифрованная переписка останется недоступна.",
                ),
            },
            cx,
        ));
    }

    if let Some(ref notice) = st.recovery_notice {
        card = card.child(render_notice_banner(notice));
    }

    card
}

fn render_telegram_security_card(
    st: &SettingsModalState,
    two_fa_enabled: bool,
    now_ms: i64,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let linked = st.tg_status.as_ref().is_some_and(|s| s.linked);
    let proxy_enabled = st.tg_status.as_ref().is_some_and(|s| s.proxy_enabled);
    let bot_configured = st
        .tg_status
        .as_ref()
        .is_some_and(|s| !s.bot_username.trim().is_empty());

    let status_text = if st.tg_loading && st.tg_status.is_none() {
        "Проверка статуса привязки Telegram...".to_string()
    } else if linked {
        if let Some(ts) = st.tg_status.as_ref().and_then(|s| s.linked_at) {
            let (y, m, d, _, _, _) = astra_core::time::unix_ms_to_local_ymdhms(ts);
            format!("✅ Привязан • {y:04}-{m:02}-{d:02}")
        } else {
            "✅ Привязан".to_string()
        }
    } else {
        "Не привязан".to_string()
    };

    let mut card = render_section_card("✈️ Telegram")
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if linked {
                            AstraTheme::emerald_text()
                        } else {
                            AstraTheme::text_secondary()
                        })
                        .child(status_text),
                )
                .child(
                    div()
                        .id("btn-sec-tg-refresh")
                        .px_3()
                        .py(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_load_user_telegram_status(cx);
                        }))
                        .child(if st.tg_loading {
                            "⏳..."
                        } else {
                            "🔄 Обновить"
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(AstraTheme::text_muted())
                .child("Подтверждение через Telegram (1 Telegram = 1 аккаунт): используется для защиты регистрации, 6-значных кодов сброса пароля и уведомлений о входах."),
        );

    if linked {
        card = card.child(
            div().w_full().flex().flex_wrap().gap_2().child(
                div()
                    .id("btn-sec-tg-unlink-toggle")
                    .px_3()
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .bg(AstraTheme::danger_soft_bg())
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::danger_text())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut ws) = this.screen {
                            ws.settings_modal.tg_unlink_open = !ws.settings_modal.tg_unlink_open;
                            ws.settings_modal.tg_notice = None;
                            if !ws.settings_modal.tg_unlink_open {
                                ws.settings_modal.tg_unlink_password.clear();
                                ws.settings_modal.tg_unlink_totp.clear();
                            }
                            cx.notify();
                        }
                    }))
                    .child(if st.tg_unlink_open {
                        "Скрыть форму отвязки"
                    } else {
                        "Отвязать Telegram"
                    }),
            ),
        );

        if st.tg_unlink_open {
            let mut unlink_row = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(render_security_input(
                    "input-sec-tg-unlink-pass",
                    SettingsInputField::TgUnlinkPassword,
                    &st.tg_unlink_password,
                    "Текущий пароль",
                    true,
                    st.active_input,
                    cx,
                ));
            if two_fa_enabled {
                unlink_row = unlink_row.child(render_security_input(
                    "input-sec-tg-unlink-totp",
                    SettingsInputField::TgUnlinkTotp,
                    &st.tg_unlink_totp,
                    "Код 2FA / backup",
                    false,
                    st.active_input,
                    cx,
                ));
            }
            unlink_row = unlink_row.child(
                div()
                    .id("btn-sec-tg-unlink-confirm")
                    .px_3()
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .bg(AstraTheme::danger_soft_bg())
                    .border_1()
                    .border_color(AstraTheme::accent_danger())
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::danger_text())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_unlink_user_telegram(cx);
                    }))
                    .child(if st.tg_busy {
                        "⏳..."
                    } else {
                        "✓ Подтвердить отвязку"
                    }),
            );
            card = card.child(unlink_row);
        }
    } else {
        let mut actions = div().w_full().min_w_0().flex().flex_wrap().gap_2();
        if bot_configured {
            actions = actions.child(
                div()
                    .id("btn-sec-tg-link-start")
                    .px_3()
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .bg(AstraTheme::accent_primary())
                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_start_user_telegram_link(cx);
                    }))
                    .child(if st.tg_busy {
                        "⏳ Ожидание бота..."
                    } else if st.tg_link_session.is_some() {
                        "🔄 Новая ссылка привязки"
                    } else {
                        "✈️ Привязать Telegram"
                    }),
            );
        } else {
            actions = actions.child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child("Telegram-бот на сервере ещё не настроен."),
            );
        }

        if let Some(ref sess) = st.tg_link_session
            && let Some(countdown) =
                crate::ui::login::LoginScreenState::format_qr_countdown(sess.expires_at, now_ms)
        {
            let link_open = sess.deep_link.clone();
            let link_copy = sess.deep_link.clone();
            actions = actions
                .child(
                    div()
                        .id("btn-sec-tg-open-bot")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_xs()
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_telegram_url_with_feedback(&link_open, cx);
                        }))
                        .child(format!("↗️ Открыть бота ({countdown})")),
                )
                .child(
                    div()
                        .id("btn-sec-tg-copy-bot")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            copy_text_to_clipboard(&link_copy, cx);
                            if let AppScreen::Workspace(ref mut ws) = this.screen {
                                ws.settings_modal.tg_notice =
                                    Some((true, "Ссылка на бота скопирована".into()));
                                cx.notify();
                            }
                        }))
                        .child("📋 Копировать ссылку"),
                );
        }

        if proxy_enabled {
            actions = actions.child(
                div()
                    .id("btn-sec-tg-proxy")
                    .px_3()
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .bg(AstraTheme::pill_idle())
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .text_xs()
                    .text_color(AstraTheme::text_light())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_request_tg_temp_proxy(true, false, cx);
                    }))
                    .child(if st.tg_proxy_busy {
                        "⏳ Выдача прокси..."
                    } else {
                        "🔒 Временный прокси (10 мин)"
                    }),
            );
        }
        card = card.child(actions);

        if let Some(ref proxy) = st.tg_proxy {
            let open_proxy = proxy.proxy_url.clone();
            let copy_proxy = proxy.proxy_url.clone();
            let label = match crate::ui::login::LoginScreenState::format_qr_countdown(
                proxy.expires_at,
                now_ms,
            ) {
                Some(t) => format!("🔌 MTProto-прокси активен • осталось {t}"),
                None => "⌛ Временный прокси истёк — запросите новый".to_string(),
            };
            card = card.child(
                div()
                    .w_full()
                    .p_2()
                    .rounded(px(10.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(AstraTheme::text_light())
                            .child(label),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-sec-tg-proxy-open")
                                    .px_2()
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .text_size(px(11.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_telegram_url_with_feedback(&open_proxy, cx);
                                    }))
                                    .child("↗️ tg://proxy"),
                            )
                            .child(
                                div()
                                    .id("btn-sec-tg-proxy-copy")
                                    .px_2()
                                    .py(px(4.0))
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .text_size(px(11.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        copy_text_to_clipboard(&copy_proxy, cx);
                                        if let AppScreen::Workspace(ref mut ws) = this.screen {
                                            ws.settings_modal.tg_notice =
                                                Some((true, "Ссылка прокси скопирована".into()));
                                            cx.notify();
                                        }
                                    }))
                                    .child("📋"),
                            ),
                    ),
            );
        }
    }

    if let Some(ref notice) = st.tg_notice {
        card = card.child(render_notice_banner(notice));
    }

    card
}

fn render_security_tab(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let st = &ws.settings_modal;
    let me = ws.snapshot.current_user.as_ref();
    let username = me.map(|u| u.username.as_str()).unwrap_or("—");
    let e2ee_pub = ws.engine.e2ee_public_key_b64();
    let e2ee_short: String = if e2ee_pub.len() > 28 {
        format!("{}…{}", &e2ee_pub[..14], &e2ee_pub[e2ee_pub.len() - 10..])
    } else {
        e2ee_pub.to_string()
    };

    let now_ms = unix_now_ms();
    let (_rt_connected, rt_transport) = stabilized_realtime_status(
        ws.snapshot.realtime_connected,
        &ws.snapshot.realtime_transport,
        ws.last_realtime_connected_ms,
        &ws.last_realtime_transport,
        now_ms,
    );

    let two_fa_enabled = st.two_fa_status.as_ref().is_some_and(|s| s.enabled);
    let backup_left = st
        .two_fa_status
        .as_ref()
        .map(|s| s.backup_codes_left)
        .unwrap_or(0);
    let has_other_sessions = st.sessions.iter().any(|s| !s.is_current);

    let mut two_fa_card = render_section_card("🔐 Двухфакторная аутентификация (2FA TOTP)").child(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(if two_fa_enabled {
                        AstraTheme::emerald_text()
                    } else {
                        AstraTheme::text_secondary()
                    })
                    .child(if st.two_fa_loading && st.two_fa_status.is_none() {
                        "Проверка статуса 2FA...".to_string()
                    } else if two_fa_enabled {
                        format!("2FA включена • Резервных кодов осталось: {backup_left}")
                    } else {
                        "2FA отключена — рекомендуется включить TOTP.".to_string()
                    }),
            )
            .child(
                div()
                    .id("btn-sec-2fa-refresh")
                    .px_3()
                    .py(px(5.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(AstraTheme::pill_idle())
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .text_size(px(11.0))
                    .text_color(AstraTheme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_load_2fa_status(cx);
                    }))
                    .child(if st.two_fa_loading {
                        "⏳..."
                    } else {
                        "🔄 Обновить"
                    }),
            ),
    );

    if two_fa_enabled {
        two_fa_card = two_fa_card
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(render_security_input(
                        "input-sec-2fa-dis-pass",
                        SettingsInputField::TwoFaDisablePassword,
                        &st.two_fa_disable_password,
                        "Пароль от аккаунта",
                        true,
                        st.active_input,
                        cx,
                    ))
                    .child(render_security_input(
                        "input-sec-2fa-dis-code",
                        SettingsInputField::TwoFaDisableCode,
                        &st.two_fa_disable_code,
                        "6-значный TOTP (перевыпуск) или резервный",
                        false,
                        st.active_input,
                        cx,
                    )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-sec-2fa-regen")
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_regenerate_2fa_backup_codes(cx);
                            }))
                            .child(if st.two_fa_busy {
                                "⏳..."
                            } else {
                                "🔄 Перевыпустить backup-коды"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-sec-2fa-disable")
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(AstraTheme::danger_soft_bg())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::danger_text())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_disable_2fa(cx);
                            }))
                            .child(if st.two_fa_busy {
                                "⏳ Отключение..."
                            } else {
                                "Отключить 2FA"
                            }),
                    ),
            );
        if let Some(ref regen_codes) = st.two_fa_regen_codes {
            two_fa_card = two_fa_card.child(render_one_time_codes_box(
                OneTimeCodesBoxSpec {
                    title: "Новые резервные коды 2FA (старые больше не действуют):",
                    codes: regen_codes,
                    copy_btn_id: "btn-sec-2fa-regen-copy",
                    save_btn_id: "btn-sec-2fa-regen-save",
                    dismiss_btn_id: "btn-sec-2fa-regen-dismiss",
                    save_file_name: "astra-2fa-backup-codes.txt",
                    save_context: "2fa_regen",
                    notice_target: "2fa",
                    extra_warning: None,
                },
                cx,
            ));
        }
    } else if let Some(ref setup) = st.two_fa_setup {
        let secret_copy = setup.secret_base32.clone();
        let codes_copy = setup.backup_codes.join("\n");
        let codes_save_setup = codes_copy.clone();
        let mut setup_col = div()
            .w_full()
            .min_w_0()
            .p_3()
            .rounded(px(12.0))
            .bg(AstraTheme::input_recessed())
            .border_1()
            .border_color(AstraTheme::divider())
            .flex()
            .flex_col()
            .gap_3();

        if let Some(ref qr) = st.two_fa_qr {
            setup_col = setup_col.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(render_qr_matrix_element(qr))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(AstraTheme::text_secondary())
                                    .child(
                                        "Отсканируйте QR в Authenticator / Ente / 1Password или введите секрет вручную:",
                                    ),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(AstraTheme::bg_void())
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .child(setup.secret_base32.clone()),
                            )
                            .child(
                                div()
                                    .id("btn-sec-2fa-copy-secret")
                                    .self_start()
                                    .px_2()
                                    .py(px(4.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .text_size(px(10.5))
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        copy_text_to_clipboard(&secret_copy, cx);
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.settings_modal.two_fa_notice = Some((
                                                true,
                                                "Секрет Base32 скопирован в буфер.".into(),
                                            ));
                                            cx.notify();
                                        }
                                    }))
                                    .child("📋 Скопировать секрет"),
                            ),
                    ),
            );
        }

        if !setup.backup_codes.is_empty() {
            setup_col = setup_col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::warn_text())
                                    .child(
                                        "Одноразовые резервные коды (сохраните в надёжном месте):",
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id("btn-sec-2fa-copy-codes")
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_size(px(10.5))
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                copy_text_to_clipboard(&codes_copy, cx);
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.settings_modal.two_fa_notice = Some((
                                                        true,
                                                        "Резервные коды скопированы.".into(),
                                                    ));
                                                    cx.notify();
                                                }
                                            }))
                                            .child("📋 Коды"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-sec-2fa-save-setup-codes")
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .text_size(px(10.5))
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_save_codes_txt(
                                                    "astra-2fa-backup-codes.txt",
                                                    codes_save_setup.clone(),
                                                    "2fa_setup",
                                                    cx,
                                                );
                                            }))
                                            .child("💾 .txt"),
                                    ),
                            ),
                    )
                    .child(div().flex().flex_wrap().gap_1().children(
                        setup.backup_codes.iter().map(|c| {
                            div()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(AstraTheme::bg_void())
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_light())
                                .child(c.clone())
                        }),
                    )),
            );
        }

        setup_col = setup_col.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(render_security_input(
                    "input-sec-2fa-enable-code",
                    SettingsInputField::TwoFaEnableCode,
                    &st.two_fa_enable_code,
                    "6-значный код из приложения",
                    false,
                    st.active_input,
                    cx,
                ))
                .child(
                    div()
                        .id("btn-sec-2fa-enable")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_enable_2fa(cx);
                        }))
                        .child(if st.two_fa_busy {
                            "⏳..."
                        } else {
                            "✓ Подтвердить и включить 2FA"
                        }),
                )
                .child(
                    div()
                        .id("btn-sec-2fa-cancel")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.settings_modal.two_fa_setup = None;
                                w.settings_modal.two_fa_qr = None;
                                w.settings_modal.two_fa_enable_code.clear();
                                cx.notify();
                            }
                        }))
                        .child("Отмена"),
                ),
        );

        two_fa_card = two_fa_card.child(setup_col);
    } else {
        two_fa_card = two_fa_card.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(render_security_input(
                    "input-sec-2fa-setup-pass",
                    SettingsInputField::TwoFaSetupPassword,
                    &st.two_fa_setup_password,
                    "Текущий пароль для настройки 2FA",
                    true,
                    st.active_input,
                    cx,
                ))
                .child(
                    div()
                        .id("btn-sec-2fa-setup")
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_setup_2fa(cx);
                        }))
                        .child(if st.two_fa_busy {
                            "⏳..."
                        } else {
                            "🔐 Настроить 2FA"
                        }),
                ),
        );
    }

    if let Some(ref notice) = st.two_fa_notice {
        two_fa_card = two_fa_card.child(render_notice_banner(notice));
    }

    let mut sessions_card = render_section_card("💻 Активные сессии").child(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_secondary())
                    .child(if st.sessions_loading {
                        "Загрузка активных сессий...".to_string()
                    } else {
                        format!("Всего устройств в сессии: {}", st.sessions.len())
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("btn-sec-sess-refresh")
                            .px_3()
                            .py(px(5.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::pill_idle())
                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                            .text_size(px(11.0))
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_load_user_sessions(cx);
                            }))
                            .child("🔄 Обновить"),
                    )
                    .when(has_other_sessions, |hdr| {
                        hdr.child(
                            div()
                                .id("btn-sec-sess-revoke-others")
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_revoke_user_session(None, true, cx);
                                }))
                                .child("🚫 Завершить все остальные"),
                        )
                    }),
            ),
    );

    if let Some(ref notice) = st.sessions_notice {
        sessions_card = sessions_card.child(render_notice_banner(notice));
    }

    if st.sessions.is_empty() {
        sessions_card =
            sessions_card.child(div().text_xs().text_color(AstraTheme::text_muted()).child(
                if st.sessions_loading {
                    "Запрос GET /api/user/sessions..."
                } else {
                    "Нажмите «Обновить», чтобы загрузить список устройств."
                },
            ));
    } else {
        for (idx, s) in st.sessions.iter().enumerate() {
            let sid = s.id.clone();
            let revoking_this = st.revoking_session_id.as_deref() == Some(s.id.as_str());
            let seen = format_last_seen_label(
                s.is_current,
                (s.last_seen > 0).then_some(s.last_seen),
                now_ms,
            );
            let dev = if s.device_info.trim().is_empty() {
                "Устройство"
            } else {
                s.device_info.trim()
            };
            let ip_s = if s.ip.trim().is_empty() {
                "—"
            } else {
                s.ip.trim()
            };
            sessions_card = sessions_card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .p(px(8.0))
                    .rounded(px(10.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(if s.is_current {
                        AstraTheme::accent_e2ee()
                    } else {
                        AstraTheme::divider()
                    })
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(dev.to_string()),
                                    )
                                    .when(s.is_current, |row| {
                                        row.child(
                                            div()
                                                .px_2()
                                                .py(px(1.0))
                                                .rounded_full()
                                                .bg(AstraTheme::emerald_soft_bg())
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::emerald_text())
                                                .child("Текущая"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(AstraTheme::text_secondary())
                                    .child(format!("IP: {ip_s} • {seen}")),
                            ),
                    )
                    .when(!s.is_current, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("btn-sec-revoke-{idx}")))
                                .px_2()
                                .py(px(4.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_revoke_user_session(Some(sid.clone()), false, cx);
                                }))
                                .child(if revoking_this {
                                    "⏳..."
                                } else {
                                    "Завершить"
                                }),
                        )
                    }),
            );
        }
    }

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            render_section_card("🛡️ Сессия, E2EE и зеркало")
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_light())
                        .child(format!(
                            "Аккаунт: @{username} • Сервер: {} • Транспорт: {}",
                            compact_origin_display(&view.active_origin),
                            short_transport_badge(
                                view.probe_in_flight,
                                view.route_16k_capped,
                                &rt_transport
                            )
                        )),
                )
                .child(
                    div()
                        .px_3()
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(AstraTheme::input_recessed())
                        .text_size(px(11.0))
                        .text_color(AstraTheme::emerald_text())
                        .child(format!("🔑 P-256 E2EE ключ: {e2ee_short}")),
                ),
        )
        .child(render_e2ee_backup_card(st, cx))
        .child(
            render_section_card("📱 Подтверждение входа по QR (astra-qr:...)")
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(render_security_input(
                            "input-sec-qr",
                            SettingsInputField::SecurityQrCode,
                            &st.qr_code_input,
                            "Вставьте код astra-qr:... (Ctrl+V)",
                            false,
                            st.active_input,
                            cx,
                        ))
                        .child(
                            div()
                                .id("btn-sec-qr-approve")
                                .flex_shrink_0()
                                .px_3()
                                .py(px(7.0))
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_approve_qr_from_settings(cx);
                                }))
                                .child(if st.qr_approving {
                                    "⏳..."
                                } else {
                                    "✓ Подтвердить QR"
                                }),
                        ),
                )
                .when_some(st.qr_notice.as_ref(), |card, notice| {
                    card.child(render_notice_banner(notice))
                }),
        )
        .child(
            render_section_card("🔑 Смена пароля")
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(render_security_input(
                            "input-sec-cur-pass",
                            SettingsInputField::SecurityCurPass,
                            &st.cur_pass,
                            "Текущий пароль",
                            true,
                            st.active_input,
                            cx,
                        ))
                        .child(render_security_input(
                            "input-sec-new-pass",
                            SettingsInputField::SecurityNewPass,
                            &st.new_pass,
                            "Новый пароль (от 8)",
                            true,
                            st.active_input,
                            cx,
                        ))
                        .child(render_security_input(
                            "input-sec-conf-pass",
                            SettingsInputField::SecurityConfirmPass,
                            &st.confirm_pass,
                            "Повторите пароль",
                            true,
                            st.active_input,
                            cx,
                        )),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child(astra_core::models::PASSWORD_RULES_HINT),
                )
                .when_some(st.pass_notice.as_ref(), |card, notice| {
                    card.child(render_notice_banner(notice))
                })
                .child(
                    div().w_full().flex().justify_end().child(
                        div()
                            .id("btn-sec-change-pass")
                            .flex_shrink_0()
                            .px_3()
                            .py(px(7.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(if st.pass_saving {
                                AstraTheme::pill_idle()
                            } else {
                                AstraTheme::accent_primary()
                            })
                            .hover(|s| {
                                s.bg(if st.pass_saving {
                                    AstraTheme::pill_idle()
                                } else {
                                    AstraTheme::accent_primary_hover()
                                })
                            })
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_change_password(cx);
                            }))
                            .child(if st.pass_saving {
                                "⏳ Сохранение..."
                            } else {
                                "Сменить пароль"
                            }),
                    ),
                ),
        )
        .child(two_fa_card)
        .child(render_recovery_codes_card(st, two_fa_enabled, cx))
        .child(render_telegram_security_card(
            st,
            two_fa_enabled,
            now_ms,
            cx,
        ))
        .child(sessions_card)
        .child(
            render_section_card("⬆️ Обновления и зеркала (Anti-TSPU)")
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_xs()
                                .text_color(AstraTheme::text_light())
                                .child(match &view.updater_state {
                                    UpdaterUiState::Idle => {
                                        format!("Текущая версия: v{}", env!("CARGO_PKG_VERSION"))
                                    }
                                    UpdaterUiState::Checking => {
                                        "⏳ Проверка зеркал Astra (резерв: GitHub)...".to_string()
                                    }
                                    UpdaterUiState::UpToDate => format!(
                                        "✅ Установлена актуальная версия v{}",
                                        env!("CARGO_PKG_VERSION")
                                    ),
                                    UpdaterUiState::Available(info) => {
                                        let src = update_source_label(info.source);
                                        format!("⬆️ Доступна v{} ({src})", info.version)
                                    }
                                    UpdaterUiState::Downloading { info, progress } => format!(
                                        "⏳ Скачивание v{}: {}% ({} / {})",
                                        info.version,
                                        progress.percent,
                                        format_bytes(progress.downloaded_bytes),
                                        format_bytes(progress.total_bytes)
                                    ),
                                    UpdaterUiState::Ready(v) => {
                                        format!("✅ Готово к установке: v{}", v.version)
                                    }
                                    UpdaterUiState::Error => {
                                        "⚠️ Ошибка проверки обновлений".to_string()
                                    }
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-sec-probe-18k")
                                        .px_3()
                                        .py(px(6.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .text_xs()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_mirror_probe(cx);
                                        }))
                                        .child("📡 Зеркало 18КБ"),
                                )
                                .child(
                                    div()
                                        .id("btn-sec-check-update")
                                        .px_3()
                                        .py(px(6.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.trigger_check_updates(cx);
                                        }))
                                        .child("🔄 Проверить версию"),
                                ),
                        ),
                )
                .when_some(
                    match &view.updater_state {
                        UpdaterUiState::Available(info) => Some(Err(info.clone())),
                        UpdaterUiState::Ready(v) => Some(Ok(v.clone())),
                        _ => None,
                    },
                    |card, res| match res {
                        Err(info) => card.child(
                            div()
                                .id("btn-sec-dl-update")
                                .px_3()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_download_update(info.clone(), cx);
                                }))
                                .child("⬇ Скачать обновление (Anti-TSPU)"),
                        ),
                        Ok(verified) => card.child(
                            div()
                                .id("btn-sec-inst-update")
                                .px_3()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_e2ee())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::bg_void())
                                .text_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_install_verified_update(verified.clone(), cx);
                                }))
                                .child("🚀 Установить и перезапустить"),
                        ),
                    },
                ),
        )
}

fn render_server_audit_tab(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let snap = &ws.snapshot;
    let total_loaded_msgs: usize = snap.messages_by_channel.values().map(Vec::len).sum();
    let voice_rooms = snap.voice_states.values().filter(|v| !v.is_empty()).count();
    let (_rt_connected, rt_transport_label) = stabilized_realtime_status(
        snap.realtime_connected,
        &snap.realtime_transport,
        ws.last_realtime_connected_ms,
        &ws.last_realtime_transport,
        unix_now_ms(),
    );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            render_section_card("📊 Состояние сервера и подключения")
                .child(
                    div()
                        .grid()
                        .grid_cols(3)
                        .gap_2()
                        .children(
                            [
                                ("Участников (кэш)", snap.users.len().to_string()),
                                ("Сейчас онлайн", snap.online_user_ids.len().to_string()),
                                ("Каналов", snap.channels.len().to_string()),
                                ("Сообщений в RAM", total_loaded_msgs.to_string()),
                                ("Голос. комнат", voice_rooms.to_string()),
                                ("Realtime", rt_transport_label),
                            ]
                            .into_iter()
                            .map(|(k, v)| {
                                div()
                                    .p_2()
                                    .rounded(px(10.0))
                                    .bg(AstraTheme::input_recessed())
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::EXTRA_BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(v),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(AstraTheme::text_muted())
                                            .child(k),
                                    )
                            }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child(format!(
                            "Активный узел: {} • Ограничение 16КБ: {}",
                            compact_origin_display(&view.active_origin),
                            if view.route_16k_capped { "Да" } else { "Нет" }
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-audit-sync")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref w) = this.screen {
                                        let eng = w.engine.clone();
                                        let tx = cx.global::<TokioBridge>().sender();
                                        cx.global::<TokioBridge>().spawn(async move {
                                            match eng.sync_delta_now().await {
                                                Ok(n) => {
                                                    let _ = tx
                                                        .send(DesktopCoreEvent::StatusNotice(format!(
                                                            "🔄 Синхронизация завершена (новых событий: {n})"
                                                        )))
                                                        .await;
                                                }
                                                Err(e) => {
                                                    let _ = tx
                                                        .send(DesktopCoreEvent::StatusNotice(format!(
                                                            "Ошибка синхронизации: {e}"
                                                        )))
                                                        .await;
                                                }
                                            }
                                        });
                                    }
                                }))
                                .child("🔄 Delta-синхронизация"),
                        )
                        .child(
                            div()
                                .id("btn-audit-probe")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_mirror_probe(cx);
                                }))
                                .child("📡 Проба зеркал 18КБ"),
                        )
                        .child(
                            div()
                                .id("btn-audit-open-admin")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::active_channel_bg())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.settings_modal.close();
                                    }
                                    this.open_admin_modal(AdminTab::Members, cx);
                                }))
                                .child("⚡ Открыть Админ-панель"),
                        ),
                ),
        )
        .child(render_server_health_section("set-srv", ws, cx))
}

fn build_logout_icon_paths(origin_x: f32, origin_y: f32, size_px: f32) -> Vec<gpui::Path> {
    let scale = size_px / 24.0;
    let pt = |vx: f32, vy: f32| point(px(origin_x + vx * scale), px(origin_y + vy * scale));
    let stroke_width = 1.55;
    let make_pb = || {
        PathBuilder::stroke(px(stroke_width)).with_style(PathStyle::Stroke(StrokeOptions {
            line_width: stroke_width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        }))
    };

    let mut door = make_pb();
    door.move_to(pt(9.0, 21.0));
    door.line_to(pt(5.0, 21.0));
    door.curve_to(pt(3.0, 19.0), pt(3.0, 21.0));
    door.line_to(pt(3.0, 5.0));
    door.curve_to(pt(5.0, 3.0), pt(3.0, 3.0));
    door.line_to(pt(9.0, 3.0));

    let mut shaft = make_pb();
    shaft.move_to(pt(10.0, 12.0));
    shaft.line_to(pt(21.0, 12.0));

    let mut head = make_pb();
    head.move_to(pt(16.0, 7.0));
    head.line_to(pt(21.0, 12.0));
    head.line_to(pt(16.0, 17.0));

    [door, shaft, head]
        .into_iter()
        .filter_map(|pb| pb.build().ok())
        .collect()
}

fn render_logout_vector_icon(size_px: f32, color: Rgba) -> gpui::Canvas<()> {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let draw_size = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            let ox = f32::from(bounds.left()) + (f32::from(bounds.size.width) - draw_size) * 0.5;
            let oy = f32::from(bounds.top()) + (f32::from(bounds.size.height) - draw_size) * 0.5;
            for path in build_logout_icon_paths(ox, oy, draw_size) {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(size_px))
    .flex_shrink_0()
}

#[cfg(test)]
mod tests {
    use super::{
        SETTINGS_LOGOUT_RADIUS_PX, SETTINGS_MODAL_RADIUS_PX, SETTINGS_SIDEBAR_PAD_PX,
        build_logout_icon_paths, format_ptt_mode_status, i32_to_slider_ratio, slider_ratio_to_i32,
    };

    #[test]
    fn ptt_mode_status_copy_matches_vad_and_ptt_modes() {
        assert_eq!(
            format_ptt_mode_status(false, "V"),
            "Режим: активация по голосу • Бинд рации: V (сейчас не используется)"
        );
        assert_eq!(
            format_ptt_mode_status(true, "CapsLock"),
            "Режим: Push-to-Talk • Удерживайте CapsLock, чтобы говорить"
        );
    }

    #[test]
    fn settings_logout_corner_is_concentric_and_vector_icon_builds() {
        assert!(
            (SETTINGS_MODAL_RADIUS_PX - SETTINGS_SIDEBAR_PAD_PX - SETTINGS_LOGOUT_RADIUS_PX).abs()
                < 0.001
        );
        assert_eq!(SETTINGS_LOGOUT_RADIUS_PX, 12.0);
        let paths = build_logout_icon_paths(10.0, 10.0, 14.0);
        assert_eq!(paths.len(), 3);
    }

    #[test]
    fn slider_ratio_maps_and_clamps_ranges_cleanly() {
        // 0..=100% (clarity, blur, noise suppression)
        assert_eq!(slider_ratio_to_i32(-0.25, 0, 100), 0);
        assert_eq!(slider_ratio_to_i32(0.0, 0, 100), 0);
        assert_eq!(slider_ratio_to_i32(0.5, 0, 100), 50);
        assert_eq!(slider_ratio_to_i32(1.0, 0, 100), 100);
        assert_eq!(slider_ratio_to_i32(1.5, 0, 100), 100);
        assert!((i32_to_slider_ratio(50, 0, 100) - 0.5).abs() < 0.001);

        // 0..=200% (glow, wallpaper brightness/speed)
        assert_eq!(slider_ratio_to_i32(0.0, 0, 200), 0);
        assert_eq!(slider_ratio_to_i32(0.5, 0, 200), 100);
        assert_eq!(slider_ratio_to_i32(1.0, 0, 200), 200);
        assert!((i32_to_slider_ratio(100, 0, 200) - 0.5).abs() < 0.001);

        // 0..=80% (voice gate)
        assert_eq!(slider_ratio_to_i32(0.0, 0, 80), 0);
        assert_eq!(slider_ratio_to_i32(0.25, 0, 80), 20);
        assert_eq!(slider_ratio_to_i32(1.0, 0, 80), 80);
        assert!((i32_to_slider_ratio(40, 0, 80) - 0.5).abs() < 0.001);

        // Signed -12..=12 dB (3-Band EQ)
        assert_eq!(slider_ratio_to_i32(-0.1, -12, 12), -12);
        assert_eq!(slider_ratio_to_i32(0.0, -12, 12), -12);
        assert_eq!(slider_ratio_to_i32(0.5, -12, 12), 0);
        assert_eq!(slider_ratio_to_i32(1.0, -12, 12), 12);
        assert_eq!(slider_ratio_to_i32(1.3, -12, 12), 12);
        assert!((i32_to_slider_ratio(0, -12, 12) - 0.5).abs() < 0.001);
        assert!((i32_to_slider_ratio(-12, -12, 12) - 0.0).abs() < 0.001);
        assert!((i32_to_slider_ratio(12, -12, 12) - 1.0).abs() < 0.001);
    }

    #[test]
    fn e2ee_backup_validation_and_close_clears_sensitive_drafts() {
        use super::{
            E2eeBackupUiMode, SettingsModalState, validate_e2ee_export_passphrases,
            validate_e2ee_import_inputs,
        };

        assert!(validate_e2ee_export_passphrases("12345", "12345").is_err());
        assert!(validate_e2ee_export_passphrases("secret1", "secret2").is_err());
        assert!(validate_e2ee_export_passphrases("secret1", "secret1").is_ok());

        assert!(validate_e2ee_import_inputs(false, "secret1", true).is_err());
        assert!(validate_e2ee_import_inputs(true, "", true).is_err());
        assert!(validate_e2ee_import_inputs(true, "secret1", false).is_err());
        assert!(validate_e2ee_import_inputs(true, "secret1", true).is_ok());

        let mut modal = SettingsModalState {
            open: true,
            e2ee_backup_mode: E2eeBackupUiMode::ImportForm,
            e2ee_export_pass: "passA".into(),
            e2ee_export_confirm: "passA".into(),
            e2ee_import_pass: "passB".into(),
            e2ee_import_file_name: Some("backup.astra-e2ee".into()),
            e2ee_import_file_bytes: Some(vec![1, 2, 3, 4]),
            e2ee_import_confirmed: true,
            ..Default::default()
        };
        modal.close();
        assert!(!modal.open);
        assert_eq!(modal.e2ee_backup_mode, E2eeBackupUiMode::Idle);
        assert!(modal.e2ee_export_pass.is_empty());
        assert!(modal.e2ee_export_confirm.is_empty());
        assert!(modal.e2ee_import_pass.is_empty());
        assert!(modal.e2ee_import_file_name.is_none());
        assert!(modal.e2ee_import_file_bytes.is_none());
        assert!(!modal.e2ee_import_confirmed);
    }

    #[test]
    fn settings_close_clears_recovery_and_2fa_sensitive_fields() {
        use super::SettingsModalState;

        let mut modal = SettingsModalState {
            open: true,
            two_fa_setup_password: "pw".into(),
            two_fa_enable_code: "123456".into(),
            two_fa_disable_password: "pw2".into(),
            two_fa_disable_code: "654321".into(),
            two_fa_regen_codes: Some(vec!["ABCD-EFGH".into()]),
            recovery_password: "pw3".into(),
            recovery_totp_code: "112233".into(),
            recovery_generated_codes: Some(vec!["QWER-TYUI-ASDF".into()]),
            ..Default::default()
        };
        modal.close();
        assert!(modal.two_fa_setup_password.is_empty());
        assert!(modal.two_fa_enable_code.is_empty());
        assert!(modal.two_fa_disable_password.is_empty());
        assert!(modal.two_fa_disable_code.is_empty());
        assert!(modal.two_fa_regen_codes.is_none());
        assert!(modal.recovery_password.is_empty());
        assert!(modal.recovery_totp_code.is_empty());
        assert!(modal.recovery_generated_codes.is_none());
    }
}
