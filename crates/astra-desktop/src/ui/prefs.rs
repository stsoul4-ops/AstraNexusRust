use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use gpui::{
    Background, Context, KeyDownEvent, RenderImage, linear_color_stop, linear_gradient, rgb, rgba,
};
use image::{DynamicImage, ImageDecoder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use astra_core::models::NexusUser;
use astra_core::store::LocalStore;

use crate::ui::avatar::is_staff_role;

pub const KEY_APPEARANCE: &str = "desktop.appearance.v1";
pub const KEY_VOICE_DSP: &str = "desktop.voice_dsp.v1";
pub const KEY_PROFILE_DRAFT: &str = "desktop.profile_draft.v1";
pub const KEY_FEEDBACK_LOCAL: &str = "desktop.feedback_local.v1";
pub const KEY_LOCAL_BANNERS: &str = "desktop.custom_banners.v1";
pub const MAX_CUSTOM_BANNER_BYTES: usize = 5 * 1024 * 1024;
pub const CUSTOM_BANNER_HINT: &str = "Рекомендуем 1200×360 px (3.3:1), PNG/JPG/WebP, до 5 МБ";
pub const DEFAULT_PTT_HOTKEY: &str = "V";
pub const PTT_QUICK_PRESETS: &[&str] = &["V", "CapsLock", "Alt", "Ctrl", "Shift", "`", "F4", "F8"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AccentColorId {
    #[default]
    Violet,
    Sapphire,
    Emerald,
    Rose,
    Amber,
    Cyan,
}

impl AccentColorId {
    pub fn all() -> &'static [AccentColorId] {
        &[
            AccentColorId::Violet,
            AccentColorId::Sapphire,
            AccentColorId::Emerald,
            AccentColorId::Rose,
            AccentColorId::Amber,
            AccentColorId::Cyan,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            AccentColorId::Violet => "Фиолет",
            AccentColorId::Sapphire => "Сапфир",
            AccentColorId::Emerald => "Изумруд",
            AccentColorId::Rose => "Рубин",
            AccentColorId::Amber => "Янтарь",
            AccentColorId::Cyan => "Неон",
        }
    }

    pub fn hex_u32(self) -> u32 {
        match self {
            AccentColorId::Violet => 0x7c3aed,
            AccentColorId::Sapphire => 0x3b82f6,
            AccentColorId::Emerald => 0x10b981,
            AccentColorId::Rose => 0xec4899,
            AccentColorId::Amber => 0xf59e0b,
            AccentColorId::Cyan => 0x06b6d4,
        }
    }

    pub fn hover_u32(self) -> u32 {
        match self {
            AccentColorId::Violet => 0x8b5cf6,
            AccentColorId::Sapphire => 0x60a5fa,
            AccentColorId::Emerald => 0x34d399,
            AccentColorId::Rose => 0xf472b6,
            AccentColorId::Amber => 0xfbbf24,
            AccentColorId::Cyan => 0x22d3ee,
        }
    }

    pub fn light_u32(self) -> u32 {
        match self {
            AccentColorId::Violet => 0xc4b5fd,
            AccentColorId::Sapphire => 0x93c5fd,
            AccentColorId::Emerald => 0x6ee7b7,
            AccentColorId::Rose => 0xf9a8d4,
            AccentColorId::Amber => 0xfde68a,
            AccentColorId::Cyan => 0x67e8f9,
        }
    }

    pub fn gradient_end_u32(self) -> u32 {
        match self {
            AccentColorId::Violet => 0x4f46e5,
            AccentColorId::Sapphire => 0x1d4ed8,
            AccentColorId::Emerald => 0x059669,
            AccentColorId::Rose => 0xbe185d,
            AccentColorId::Amber => 0xd97706,
            AccentColorId::Cyan => 0x0284c7,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ChatCanvasMode {
    Glass,
    #[default]
    Backdrop,
}

impl ChatCanvasMode {
    pub fn all() -> &'static [ChatCanvasMode] {
        &[ChatCanvasMode::Glass, ChatCanvasMode::Backdrop]
    }

    pub fn label(self) -> &'static str {
        match self {
            ChatCanvasMode::Glass => "Стеклянная панель",
            ChatCanvasMode::Backdrop => "Глубокий фон",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            ChatCanvasMode::Glass => "🪟",
            ChatCanvasMode::Backdrop => "🌌",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            ChatCanvasMode::Glass => "Полотно r=22px с кромкой и размытием (без фонарика)",
            ChatCanvasMode::Backdrop => "Чёткий D3D11-фон без мыла и резкие стеклянные острова",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum GlassPresetId {
    #[default]
    AstraSignature,
    CrystalClear,
    VelvetMatte,
    ArcticIce,
}

impl GlassPresetId {
    pub fn all() -> &'static [GlassPresetId] {
        &[
            GlassPresetId::AstraSignature,
            GlassPresetId::CrystalClear,
            GlassPresetId::VelvetMatte,
            GlassPresetId::ArcticIce,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            GlassPresetId::AstraSignature => "Astra Signature",
            GlassPresetId::CrystalClear => "Кристалл",
            GlassPresetId::VelvetMatte => "Бархат Matte",
            GlassPresetId::ArcticIce => "Арктический лёд",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ChatWallpaperId {
    #[default]
    #[serde(alias = "none")]
    Obsidian,
    #[serde(alias = "nebula", alias = "smoke")]
    GraphiteSmoke,
    #[serde(alias = "aurora")]
    AuroraNoir,
    #[serde(alias = "caustics")]
    LiquidObsidian,
    #[serde(alias = "stars")]
    DeepSpace,
    #[serde(alias = "cyberGrid")]
    TacticalGrid,
}

impl ChatWallpaperId {
    pub fn all() -> &'static [ChatWallpaperId] {
        &[
            ChatWallpaperId::Obsidian,
            ChatWallpaperId::GraphiteSmoke,
            ChatWallpaperId::AuroraNoir,
            ChatWallpaperId::LiquidObsidian,
            ChatWallpaperId::DeepSpace,
            ChatWallpaperId::TacticalGrid,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            ChatWallpaperId::Obsidian => "Обсидиан",
            ChatWallpaperId::GraphiteSmoke => "Дым (fBM)",
            ChatWallpaperId::AuroraNoir => "Аврора Нуар",
            ChatWallpaperId::LiquidObsidian => "Жидкий обсидиан",
            ChatWallpaperId::DeepSpace => "Глубокий космос",
            ChatWallpaperId::TacticalGrid => "Тактическая сетка",
        }
    }

    pub fn emoji(self) -> &'static str {
        match self {
            ChatWallpaperId::Obsidian => "🌑",
            ChatWallpaperId::GraphiteSmoke => "🌫️",
            ChatWallpaperId::AuroraNoir => "🌌",
            ChatWallpaperId::LiquidObsidian => "💧",
            ChatWallpaperId::DeepSpace => "✦",
            ChatWallpaperId::TacticalGrid => "❖",
        }
    }

    pub fn shader_preset_id(self) -> u32 {
        match self {
            ChatWallpaperId::Obsidian => 0,
            ChatWallpaperId::GraphiteSmoke => 1,
            ChatWallpaperId::AuroraNoir => 2,
            ChatWallpaperId::LiquidObsidian => 3,
            ChatWallpaperId::DeepSpace => 4,
            ChatWallpaperId::TacticalGrid => 5,
        }
    }

    pub fn is_animated_capable(self) -> bool {
        self != ChatWallpaperId::Obsidian
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum GlowColorPreset {
    #[default]
    Auto,
    IceWhite,
    Violet,
    Cyan,
    Pink,
    Amber,
    Custom,
}

impl GlowColorPreset {
    pub fn cursor_presets() -> &'static [GlowColorPreset] {
        &[
            GlowColorPreset::IceWhite,
            GlowColorPreset::Violet,
            GlowColorPreset::Cyan,
            GlowColorPreset::Pink,
            GlowColorPreset::Amber,
        ]
    }

    pub fn ambient_presets() -> &'static [GlowColorPreset] {
        &[
            GlowColorPreset::Auto,
            GlowColorPreset::IceWhite,
            GlowColorPreset::Violet,
            GlowColorPreset::Cyan,
            GlowColorPreset::Pink,
            GlowColorPreset::Amber,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            GlowColorPreset::Auto => "Авто (тема)",
            GlowColorPreset::IceWhite => "Белый / Лёд",
            GlowColorPreset::Violet => "Фиолетовый",
            GlowColorPreset::Cyan => "Бирюзовый",
            GlowColorPreset::Pink => "Розовый",
            GlowColorPreset::Amber => "Янтарный",
            GlowColorPreset::Custom => "Свой HEX",
        }
    }

    pub fn hex_u32(self) -> Option<u32> {
        match self {
            GlowColorPreset::IceWhite => Some(0xf2f7ff),
            GlowColorPreset::Violet => Some(0xa855f7),
            GlowColorPreset::Cyan => Some(0x22d3ee),
            GlowColorPreset::Pink => Some(0xf472b6),
            GlowColorPreset::Amber => Some(0xfbbf24),
            GlowColorPreset::Auto | GlowColorPreset::Custom => None,
        }
    }
}

pub fn parse_hex_rgb(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        u32::from_str_radix(trimmed, 16).ok()
    } else if trimmed.len() == 3 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut expanded = String::with_capacity(6);
        for ch in trimmed.chars() {
            expanded.push(ch);
            expanded.push(ch);
        }
        u32::from_str_radix(&expanded, 16).ok()
    } else {
        None
    }
}

pub fn format_hex_rgb(rgb: u32) -> String {
    format!("#{:06X}", rgb & 0x00ff_ffff)
}

fn default_glow_pct() -> u8 {
    100
}

fn default_cursor_glow_preset() -> GlowColorPreset {
    GlowColorPreset::IceWhite
}

fn default_wallpaper_animated() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearancePrefs {
    pub accent: AccentColorId,
    pub amoled_black: bool,
    pub glass_preset: GlassPresetId,
    pub matte_mode: bool,
    pub clarity_pct: u8,
    pub blur_pct: u8,
    pub font_scale_pct: u16,
    pub chat_wallpaper: ChatWallpaperId,
    #[serde(default = "default_wallpaper_animated")]
    pub wallpaper_animated: bool,
    #[serde(default)]
    pub chat_canvas_mode: ChatCanvasMode,
    #[serde(default = "default_glow_pct")]
    pub wallpaper_brightness_pct: u8,
    #[serde(default = "default_glow_pct")]
    pub wallpaper_speed_pct: u8,
    #[serde(default)]
    pub wallpaper_color: GlowColorPreset,
    #[serde(default)]
    pub wallpaper_custom_hex: Option<String>,
    #[serde(default = "default_glow_pct")]
    pub cursor_glow_pct: u8,
    #[serde(default = "default_glow_pct")]
    pub ambient_glow_pct: u8,
    #[serde(default = "default_cursor_glow_preset")]
    pub cursor_glow_color: GlowColorPreset,
    #[serde(default)]
    pub ambient_glow_color: GlowColorPreset,
    #[serde(default)]
    pub cursor_glow_custom_hex: Option<String>,
    #[serde(default)]
    pub ambient_glow_custom_hex: Option<String>,
}

impl Default for AppearancePrefs {
    fn default() -> Self {
        Self {
            accent: AccentColorId::Violet,
            amoled_black: false,
            glass_preset: GlassPresetId::AstraSignature,
            matte_mode: false,
            clarity_pct: 68,
            blur_pct: 65,
            font_scale_pct: 100,
            chat_wallpaper: ChatWallpaperId::Obsidian,
            wallpaper_animated: true,
            chat_canvas_mode: ChatCanvasMode::Backdrop,
            wallpaper_brightness_pct: 100,
            wallpaper_speed_pct: 100,
            wallpaper_color: GlowColorPreset::Auto,
            wallpaper_custom_hex: None,
            cursor_glow_pct: 100,
            ambient_glow_pct: 100,
            cursor_glow_color: GlowColorPreset::IceWhite,
            ambient_glow_color: GlowColorPreset::Auto,
            cursor_glow_custom_hex: None,
            ambient_glow_custom_hex: None,
        }
    }
}

impl AppearancePrefs {
    pub fn apply_preset(&mut self, preset: GlassPresetId) {
        self.glass_preset = preset;
        match preset {
            GlassPresetId::AstraSignature => {
                self.matte_mode = false;
                self.clarity_pct = 64;
                self.blur_pct = 60;
            }
            GlassPresetId::CrystalClear => {
                self.matte_mode = false;
                self.clarity_pct = 88;
                self.blur_pct = 38;
            }
            GlassPresetId::VelvetMatte => {
                self.matte_mode = true;
                self.clarity_pct = 30;
                self.blur_pct = 0;
            }
            GlassPresetId::ArcticIce => {
                self.matte_mode = false;
                self.clarity_pct = 74;
                self.blur_pct = 82;
            }
        }
    }

    pub fn wallpaper_brightness(&self) -> f32 {
        f32::from(self.wallpaper_brightness_pct.min(200)) / 100.0
    }

    pub fn wallpaper_speed(&self) -> f32 {
        f32::from(self.wallpaper_speed_pct.min(200)) / 100.0
    }

    pub fn resolved_wallpaper_rgb(&self) -> u32 {
        let auto_hex = self.accent.hex_u32();
        match self.wallpaper_color {
            GlowColorPreset::Auto => auto_hex,
            GlowColorPreset::Custom => self
                .wallpaper_custom_hex
                .as_deref()
                .and_then(parse_hex_rgb)
                .unwrap_or(auto_hex),
            preset => preset.hex_u32().unwrap_or(auto_hex),
        }
    }

    pub fn cursor_glow_intensity(&self) -> f32 {
        f32::from(self.cursor_glow_pct.min(200)) / 100.0
    }

    pub fn ambient_glow_intensity(&self) -> f32 {
        f32::from(self.ambient_glow_pct.min(200)) / 100.0
    }

    pub fn resolved_cursor_glow_rgb(&self, fallback_rim_hex: u32) -> u32 {
        match self.cursor_glow_color {
            GlowColorPreset::Auto => fallback_rim_hex,
            GlowColorPreset::Custom => self
                .cursor_glow_custom_hex
                .as_deref()
                .and_then(parse_hex_rgb)
                .unwrap_or(0xf2f7ff),
            preset => preset.hex_u32().unwrap_or(0xf2f7ff),
        }
    }

    pub fn resolved_ambient_glow_rgb(&self, fallback_rim_hex: u32) -> u32 {
        match self.ambient_glow_color {
            GlowColorPreset::Auto => fallback_rim_hex,
            GlowColorPreset::Custom => self
                .ambient_glow_custom_hex
                .as_deref()
                .and_then(parse_hex_rgb)
                .unwrap_or(fallback_rim_hex),
            preset => preset.hex_u32().unwrap_or(fallback_rim_hex),
        }
    }

    pub fn reset_glow_defaults(&mut self) {
        self.cursor_glow_pct = 100;
        self.ambient_glow_pct = 100;
        self.cursor_glow_color = GlowColorPreset::IceWhite;
        self.ambient_glow_color = GlowColorPreset::Auto;
        self.cursor_glow_custom_hex = None;
        self.ambient_glow_custom_hex = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum EqPresetId {
    Studio,
    WarmBass,
    Crystal,
    #[default]
    Flat,
}

impl EqPresetId {
    pub fn all() -> &'static [EqPresetId] {
        &[
            EqPresetId::Studio,
            EqPresetId::WarmBass,
            EqPresetId::Crystal,
            EqPresetId::Flat,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            EqPresetId::Studio => "🎙️ Студия",
            EqPresetId::WarmBass => "📻 Тёплый бас",
            EqPresetId::Crystal => "✨ Кристальный",
            EqPresetId::Flat => "⚖️ Сброс",
        }
    }

    pub fn bands(self) -> (i8, i8, i8) {
        match self {
            EqPresetId::Studio => (2, 1, 3),
            EqPresetId::WarmBass => (5, 0, -1),
            EqPresetId::Crystal => (-1, 2, 5),
            EqPresetId::Flat => (0, 0, 0),
        }
    }
}

fn default_ptt_hotkey() -> String {
    DEFAULT_PTT_HOTKEY.to_string()
}

/// Maps a raw key name or Cyrillic ЙЦУКЕН character onto a canonical label accepted by
/// [`astra_win32::parse_virtual_key_label`], rejecting dialog/navigation keys such as `Escape` or `Enter`.
pub fn normalize_ptt_hotkey_label(raw: &str) -> Option<String> {
    if raw == " " {
        return Some("Space".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    let canonical = match lower.as_str() {
        "capslock" | "caps" => "CapsLock".to_string(),
        "space" => "Space".to_string(),
        "tab" => "Tab".to_string(),
        "`" | "~" | "tilde" | "ё" => "`".to_string(),
        "lctrl" | "ctrl" | "control" => "Ctrl".to_string(),
        "rctrl" => "RCtrl".to_string(),
        "lalt" | "alt" => "Alt".to_string(),
        "ralt" => "RAlt".to_string(),
        "lshift" | "shift" => "Shift".to_string(),
        "rshift" => "RShift".to_string(),
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            lower.to_ascii_uppercase()
        }
        _ => {
            let mut chars = lower.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase().to_string()
            } else {
                let mapped = match ch {
                    'ф' => 'A',
                    'и' => 'B',
                    'с' => 'C',
                    'в' => 'D',
                    'у' => 'E',
                    'а' => 'F',
                    'п' => 'G',
                    'р' => 'H',
                    'ш' => 'I',
                    'о' => 'J',
                    'л' => 'K',
                    'д' => 'L',
                    'ь' => 'M',
                    'т' => 'N',
                    'щ' => 'O',
                    'з' => 'P',
                    'й' => 'Q',
                    'к' => 'R',
                    'ы' => 'S',
                    'е' => 'T',
                    'г' => 'U',
                    'м' => 'V',
                    'ц' => 'W',
                    'ч' => 'X',
                    'н' => 'Y',
                    'я' => 'Z',
                    _ => return None,
                };
                mapped.to_string()
            }
        }
    };
    astra_win32::parse_virtual_key_label(&canonical).map(|_| canonical)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceDspPrefs {
    pub selected_input_id: Option<String>,
    pub selected_output_id: Option<String>,
    pub selected_camera_id: Option<String>,
    pub noise_suppression: bool,
    pub ns_strength_pct: u8,
    pub voice_gate_pct: u8,
    pub echo_cancellation: bool,
    pub auto_gain_control: bool,
    pub eq_preset: EqPresetId,
    pub eq_low_db: i8,
    pub eq_mid_db: i8,
    pub eq_high_db: i8,
    #[serde(default)]
    pub ptt_mode: bool,
    #[serde(default = "default_ptt_hotkey")]
    pub ptt_hotkey: String,
}

impl Default for VoiceDspPrefs {
    fn default() -> Self {
        Self {
            selected_input_id: None,
            selected_output_id: None,
            selected_camera_id: None,
            noise_suppression: true,
            ns_strength_pct: 65,
            voice_gate_pct: 10,
            echo_cancellation: true,
            auto_gain_control: true,
            eq_preset: EqPresetId::Flat,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            ptt_mode: false,
            ptt_hotkey: default_ptt_hotkey(),
        }
    }
}

impl VoiceDspPrefs {
    pub fn normalized_ptt_hotkey(&self) -> String {
        normalize_ptt_hotkey_label(&self.ptt_hotkey)
            .unwrap_or_else(|| DEFAULT_PTT_HOTKEY.to_string())
    }

    pub fn apply_eq_preset(&mut self, preset: EqPresetId) {
        let (low, mid, high) = preset.bands();
        self.eq_preset = preset;
        self.eq_low_db = low;
        self.eq_mid_db = mid;
        self.eq_high_db = high;
    }

    pub fn to_rtc_dsp_config(&self) -> crate::rtc::VoiceDspConfig {
        crate::rtc::VoiceDspConfig {
            noise_suppression: self.noise_suppression,
            ns_strength_pct: self.ns_strength_pct,
            voice_gate_pct: self.voice_gate_pct,
            echo_cancellation: self.echo_cancellation,
            auto_gain_control: self.auto_gain_control,
            eq_low_db: self.eq_low_db,
            eq_mid_db: self.eq_mid_db,
            eq_high_db: self.eq_high_db,
        }
        .sanitized()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalProfileOverrides {
    pub display_name: Option<String>,
    pub avatar_emoji: Option<String>,
    pub custom_avatar_url: Option<String>,
    pub banner_preset_id: Option<String>,
    pub status_emoji: Option<String>,
    pub status_text: Option<String>,
    pub custom_title: Option<String>,
    pub custom_title_color: Option<String>,
    pub hide_role_badge: Option<bool>,
}

impl LocalProfileOverrides {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn apply_to_user(&self, user: &mut NexusUser) {
        if let Some(ref name) = self.display_name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                user.display_name = trimmed.to_string();
            }
        }
        if let Some(ref av_url) = self.custom_avatar_url {
            let trimmed = av_url.trim();
            if trimmed.is_empty() {
                user.custom_avatar_url = None;
            } else {
                user.custom_avatar_url = Some(trimmed.to_string());
            }
        }
        if let Some(ref em) = self.avatar_emoji {
            let trimmed = em.trim();
            if !trimmed.is_empty() {
                user.avatar = trimmed.to_string();
            }
        }
        if let Some(ref banner) = self.banner_preset_id
            && !banner.trim().is_empty()
        {
            user.banner_preset_id = Some(banner.trim().to_string());
        }
        if let Some(ref st_em) = self.status_emoji {
            user.status_emoji = Some(st_em.trim().to_string());
        }
        if let Some(ref st_tx) = self.status_text {
            let clean = st_tx.trim();
            user.status_text = (!clean.is_empty()).then(|| clean.to_string());
        }
        if let Some(ref title) = self.custom_title {
            let clean = title.trim();
            user.custom_title = (!clean.is_empty()).then(|| clean.to_string());
        }
        if let Some(ref color) = self.custom_title_color {
            let clean = color.trim();
            user.custom_title_color = (!clean.is_empty()).then(|| clean.to_string());
        }
        if let Some(hide) = self.hide_role_badge {
            user.hide_role_badge = Some(hide);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum FeedbackCategory {
    #[default]
    Idea,
    Bug,
    Other,
}

impl FeedbackCategory {
    pub fn all() -> &'static [FeedbackCategory] {
        &[
            FeedbackCategory::Idea,
            FeedbackCategory::Bug,
            FeedbackCategory::Other,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            FeedbackCategory::Idea => "💡 Пожелание",
            FeedbackCategory::Bug => "🐛 Баг",
            FeedbackCategory::Other => "💬 Другое",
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
    pub fn all() -> &'static [FeedbackStatus] {
        &[
            FeedbackStatus::Open,
            FeedbackStatus::Answered,
            FeedbackStatus::Resolved,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            FeedbackStatus::Open => "Открыто",
            FeedbackStatus::Answered => "Дан ответ",
            FeedbackStatus::Resolved => "Исправлено",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalFeedbackReply {
    pub id: String,
    pub author_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar: String,
    pub is_developer: bool,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<astra_core::models::NexusAttachment>,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalFeedbackTicket {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar: String,
    pub category: FeedbackCategory,
    pub status: FeedbackStatus,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<astra_core::models::NexusAttachment>,
    pub replies: Vec<LocalFeedbackReply>,
    pub created_at: i64,
    pub updated_at: i64,
    pub unread_by_user: bool,
    pub unread_by_dev: bool,
}

impl FeedbackCategory {
    pub fn to_core(self) -> astra_core::models::FeedbackCategory {
        match self {
            FeedbackCategory::Idea => astra_core::models::FeedbackCategory::Idea,
            FeedbackCategory::Bug => astra_core::models::FeedbackCategory::Bug,
            FeedbackCategory::Other => astra_core::models::FeedbackCategory::Other,
        }
    }
}

impl From<astra_core::models::FeedbackCategory> for FeedbackCategory {
    fn from(value: astra_core::models::FeedbackCategory) -> Self {
        match value {
            astra_core::models::FeedbackCategory::Idea => FeedbackCategory::Idea,
            astra_core::models::FeedbackCategory::Bug => FeedbackCategory::Bug,
            astra_core::models::FeedbackCategory::Other => FeedbackCategory::Other,
        }
    }
}

impl FeedbackStatus {
    pub fn to_core(self) -> astra_core::models::FeedbackStatus {
        match self {
            FeedbackStatus::Open => astra_core::models::FeedbackStatus::Open,
            FeedbackStatus::Answered => astra_core::models::FeedbackStatus::Answered,
            FeedbackStatus::Resolved => astra_core::models::FeedbackStatus::Resolved,
        }
    }
}

impl From<astra_core::models::FeedbackStatus> for FeedbackStatus {
    fn from(value: astra_core::models::FeedbackStatus) -> Self {
        match value {
            astra_core::models::FeedbackStatus::Open => FeedbackStatus::Open,
            astra_core::models::FeedbackStatus::Answered => FeedbackStatus::Answered,
            astra_core::models::FeedbackStatus::Resolved => FeedbackStatus::Resolved,
        }
    }
}

impl From<astra_core::models::FeedbackReply> for LocalFeedbackReply {
    fn from(r: astra_core::models::FeedbackReply) -> Self {
        Self {
            id: r.id,
            author_id: r.author_id,
            username: r.username,
            display_name: r.display_name,
            avatar: r.avatar,
            is_developer: r.is_developer,
            text: r.text,
            attachments: r.attachments,
            timestamp: r.timestamp,
        }
    }
}

impl From<astra_core::models::FeedbackTicket> for LocalFeedbackTicket {
    fn from(t: astra_core::models::FeedbackTicket) -> Self {
        Self {
            id: t.id,
            user_id: t.user_id,
            username: t.username,
            display_name: t.display_name,
            avatar: t.avatar,
            category: t.category.into(),
            status: t.status.into(),
            text: t.text,
            attachments: t.attachments,
            replies: t
                .replies
                .into_iter()
                .map(LocalFeedbackReply::from)
                .collect(),
            created_at: t.created_at,
            updated_at: t.updated_at,
            unread_by_user: t.unread_by_user,
            unread_by_dev: t.unread_by_dev,
        }
    }
}

pub struct DesktopPrefsStore;

impl DesktopPrefsStore {
    pub fn load_json<T: DeserializeOwned>(store: &LocalStore, key: &str) -> Option<T> {
        let raw = store.get_meta(key).ok().flatten()?;
        serde_json::from_str::<T>(&raw).ok()
    }

    pub fn save_json<T: Serialize>(store: &LocalStore, key: &str, value: &T) -> Result<(), String> {
        let encoded = serde_json::to_string(value).map_err(|e| e.to_string())?;
        store.set_meta(key, &encoded).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BannerPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub from_hex: u32,
    pub to_hex: u32,
}

pub const PROFILE_BANNERS: &[BannerPreset] = &[
    BannerPreset {
        id: "monarch",
        name: "Монарх Теней",
        from_hex: 0x4c1d95,
        to_hex: 0x0f172a,
    },
    BannerPreset {
        id: "cyber",
        name: "Кибер Неон",
        from_hex: 0x0ea5e9,
        to_hex: 0x3b0764,
    },
    BannerPreset {
        id: "crimson",
        name: "Алый Клинок",
        from_hex: 0xe11d48,
        to_hex: 0x18091c,
    },
    BannerPreset {
        id: "emerald",
        name: "Изумруд",
        from_hex: 0x10b981,
        to_hex: 0x0b132b,
    },
    BannerPreset {
        id: "aurora",
        name: "Аврора",
        from_hex: 0x14b8a6,
        to_hex: 0x1e1b4b,
    },
    BannerPreset {
        id: "obsidian",
        name: "Обсидиан",
        from_hex: 0x1e1b4b,
        to_hex: 0x020617,
    },
];

pub fn banner_gradient_colors(preset_id: Option<&str>, role: &str) -> (u32, u32) {
    if let Some(id) = preset_id {
        if id == "sunset" {
            return (0xd97706, 0x2e1065);
        }
        if let Some(found) = PROFILE_BANNERS.iter().find(|b| b.id == id) {
            return (found.from_hex, found.to_hex);
        }
    }
    if is_staff_role(role) {
        return (0x7c3aed, 0x1e1b4b);
    }
    (PROFILE_BANNERS[0].from_hex, PROFILE_BANNERS[0].to_hex)
}

pub fn banner_gradient(preset_id: Option<&str>, role: &str) -> Background {
    let (from_hex, to_hex) = banner_gradient_colors(preset_id, role);
    linear_gradient(
        135.0,
        linear_color_stop(rgb(from_hex), 0.0),
        linear_color_stop(rgb(to_hex), 1.0),
    )
}

fn scale_rgb_alpha(hex: u32, factor: f32, alpha: u8) -> u32 {
    let r = (((hex >> 16) & 0xFF) as f32 * factor)
        .round()
        .clamp(0.0, 255.0) as u32;
    let g = (((hex >> 8) & 0xFF) as f32 * factor)
        .round()
        .clamp(0.0, 255.0) as u32;
    let b = ((hex & 0xFF) as f32 * factor).round().clamp(0.0, 255.0) as u32;
    (r << 24) | (g << 16) | (b << 8) | u32::from(alpha)
}

/// Deeper translucent gradient for inlaid faceted profile banner inserts so glass texture shows through.
pub fn banner_inlaid_gradient(preset_id: Option<&str>, role: &str) -> Background {
    let (from_hex, to_hex) = banner_gradient_colors(preset_id, role);
    let from_rgba = scale_rgb_alpha(from_hex, 0.78, 0xB8);
    let to_rgba = scale_rgb_alpha(to_hex, 0.72, 0xCC);
    linear_gradient(
        135.0,
        linear_color_stop(rgba(from_rgba), 0.0),
        linear_color_stop(rgba(to_rgba), 1.0),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl BannerImageFormat {
    pub fn ext(self) -> &'static str {
        match self {
            BannerImageFormat::Png => "png",
            BannerImageFormat::Jpeg => "jpg",
            BannerImageFormat::Webp => "webp",
        }
    }

    pub fn to_image_format(self) -> image::ImageFormat {
        match self {
            BannerImageFormat::Png => image::ImageFormat::Png,
            BannerImageFormat::Jpeg => image::ImageFormat::Jpeg,
            BannerImageFormat::Webp => image::ImageFormat::WebP,
        }
    }
}

/// Validates custom banner file size (<= 5 MB) and image magic bytes (PNG / JPEG / WebP only).
pub fn validate_custom_banner_bytes(
    file_name: &str,
    bytes: &[u8],
) -> Result<BannerImageFormat, String> {
    if bytes.is_empty() {
        return Err("Выбранный файл пустой.".to_string());
    }
    if bytes.len() > MAX_CUSTOM_BANNER_BYTES {
        return Err(
            "Файл слишком большой (максимум 5 МБ). Рекомендуем 1200×360 px (3.3:1), PNG/JPG/WebP."
                .to_string(),
        );
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(BannerImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Ok(BannerImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(BannerImageFormat::Webp);
    }
    let display_name = if file_name.trim().is_empty() {
        "файл"
    } else {
        file_name.trim()
    };
    Err(format!(
        "Неподдерживаемый формат файла ({display_name}). Поддерживаются только PNG, JPG и WebP."
    ))
}

/// Decodes PNG/JPG/WebP banner bytes with EXIF orientation, caps size to 1600 px, and builds a GPUI BGRA `RenderImage`.
pub fn decode_banner_render_image(
    bytes: &[u8],
    fmt: BannerImageFormat,
) -> Result<Arc<RenderImage>, String> {
    let mut decoder = image::ImageReader::with_format(Cursor::new(bytes), fmt.to_image_format())
        .into_decoder()
        .map_err(|e| format!("Не удалось декодировать изображение баннера: {e}"))?;
    let orientation = decoder
        .orientation()
        .map_err(|e| format!("Не удалось прочитать ориентацию баннера: {e}"))?;
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("Не удалось декодировать изображение баннера: {e}"))?;
    dyn_img.apply_orientation(orientation);
    if dyn_img.width() == 0 || dyn_img.height() == 0 {
        return Err("Изображение баннера имеет нулевой размер.".to_string());
    }
    if dyn_img.width() > 1600 || dyn_img.height() > 1600 {
        dyn_img = dyn_img.resize(1600, 1600, image::imageops::FilterType::Triangle);
    }
    let mut bgra = dyn_img.into_rgba8();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(bgra)
    ])))
}

fn sanitize_account_id(user_id: &str) -> String {
    let cleaned: String = user_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn save_local_banner_file(
    banners_dir: &Path,
    user_id: &str,
    fmt: BannerImageFormat,
    bytes: &[u8],
) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("Выбранный файл пустой.".to_string());
    }
    fs::create_dir_all(banners_dir)
        .map_err(|e| format!("Не удалось создать папку баннеров: {e}"))?;
    let safe_id = sanitize_account_id(user_id);
    let prefix = format!("banner_{safe_id}.");
    let final_name = format!("{prefix}{}", fmt.ext());
    let tmp_name = format!("{final_name}.{}.tmp", std::process::id());
    let tmp_path = banners_dir.join(&tmp_name);
    let final_path = banners_dir.join(&final_name);

    fs::write(&tmp_path, bytes)
        .map_err(|e| format!("Не удалось сохранить локальный баннер: {e}"))?;
    if fs::rename(&tmp_path, &final_path).is_err() {
        let _ = fs::remove_file(&final_path);
        fs::rename(&tmp_path, &final_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("Не удалось обновить файл баннера: {e}")
        })?;
    }

    if let Ok(entries) = fs::read_dir(banners_dir) {
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name.starts_with(&prefix) && name != final_name {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    Ok(final_name)
}

pub fn remove_local_banner_file(banners_dir: &Path, file_name: &str) {
    let trimmed = file_name.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed.contains("..") {
        return;
    }
    let _ = fs::remove_file(banners_dir.join(trimmed));
}

pub fn load_local_banner_bytes(
    banners_dir: &Path,
    file_name: &str,
) -> Option<(BannerImageFormat, Vec<u8>)> {
    let trimmed = file_name.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed.contains("..") {
        return None;
    }
    let bytes = fs::read(banners_dir.join(trimmed)).ok()?;
    let fmt = validate_custom_banner_bytes(trimmed, &bytes).ok()?;
    Some((fmt, bytes))
}

pub fn load_local_banner_map(store: &LocalStore) -> HashMap<String, String> {
    DesktopPrefsStore::load_json::<HashMap<String, String>>(store, KEY_LOCAL_BANNERS)
        .unwrap_or_default()
}

pub fn save_local_banner_map(
    store: &LocalStore,
    map: &HashMap<String, String>,
) -> Result<(), String> {
    DesktopPrefsStore::save_json(store, KEY_LOCAL_BANNERS, map)
}

pub fn unix_ms_to_utc_ymdhms(ms: i64) -> (i32, u32, u32, u32, u32, u32) {
    let total_secs = ms.div_euclid(1000);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let days = total_secs.div_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d, hour, minute, second)
}

pub fn ru_month_genitive(month: u32) -> &'static str {
    match month {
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
    }
}

pub fn format_last_seen_label(online: bool, last_seen: Option<i64>, now_ms: i64) -> String {
    if online {
        return "В сети".to_string();
    }
    let Some(ts) = last_seen.filter(|&v| v > 0) else {
        return "Не в сети".to_string();
    };
    let diff_sec = (now_ms - ts).max(0) / 1000;
    if diff_sec < 60 {
        "Был(а) только что".to_string()
    } else if diff_sec < 3_600 {
        format!("Был(а) {} мин. назад", diff_sec / 60)
    } else if diff_sec < 86_400 {
        format!("Был(а) {} ч. назад", diff_sec / 3_600)
    } else {
        let (y, m, d, hh, mm, _) = unix_ms_to_utc_ymdhms(ts);
        format!("Был(а) {d:02}.{m:02}.{y} {hh:02}:{mm:02}")
    }
}

pub fn format_registration_date(created_at: Option<i64>) -> String {
    let Some(ts) = created_at.filter(|&v| v > 0) else {
        return "Участник Astra Nexus".to_string();
    };
    let (y, m, d, _, _, _) = unix_ms_to_utc_ymdhms(ts);
    format!("{d} {} {y} г.", ru_month_genitive(m))
}

/// Shared single-line/multi-line safe keyboard editor for modal/page inputs (backspace, Ctrl/Cmd+V, printable chars).
pub fn edit_text_on_key_down<V: 'static>(
    target: &mut String,
    event: &KeyDownEvent,
    max_len: usize,
    allow_newline: bool,
    cx: &mut Context<V>,
) -> bool {
    let key = event.keystroke.key.as_str();
    let mods = event.keystroke.modifiers;

    if (mods.platform || mods.control) && key.eq_ignore_ascii_case("v") {
        if let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let clean = if allow_newline {
                clip.replace('\r', "")
            } else {
                clip.replace(['\r', '\n'], " ")
            };
            if !clean.is_empty() {
                for ch in clean.chars() {
                    if target.chars().count() >= max_len {
                        break;
                    }
                    target.push(ch);
                }
                return true;
            }
        }
        return false;
    }

    if mods.platform || mods.control || mods.alt {
        return false;
    }

    match key {
        "backspace" => target.pop().is_some(),
        "enter" if allow_newline => {
            if target.chars().count() < max_len {
                target.push('\n');
                true
            } else {
                false
            }
        }
        "space" => {
            if target.chars().count() < max_len {
                target.push(' ');
                true
            } else {
                false
            }
        }
        _ => {
            if let Some(ref ch_str) = event.keystroke.key_char
                && !ch_str.chars().any(char::is_control)
            {
                let mut changed = false;
                for ch in ch_str.chars() {
                    if target.chars().count() >= max_len {
                        break;
                    }
                    target.push(ch);
                    changed = true;
                }
                changed
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_prefs_roundtrip_persists_appearance_and_voice_dsp() {
        let store = LocalStore::open_in_memory().expect("in-memory store");
        let app = AppearancePrefs {
            accent: AccentColorId::Emerald,
            amoled_black: true,
            matte_mode: true,
            clarity_pct: 45,
            blur_pct: 80,
            font_scale_pct: 112,
            glass_preset: GlassPresetId::VelvetMatte,
            chat_wallpaper: ChatWallpaperId::AuroraNoir,
            wallpaper_animated: false,
            chat_canvas_mode: ChatCanvasMode::Glass,
            wallpaper_brightness_pct: 135,
            wallpaper_speed_pct: 80,
            wallpaper_color: GlowColorPreset::Cyan,
            wallpaper_custom_hex: None,
            cursor_glow_pct: 140,
            ambient_glow_pct: 120,
            cursor_glow_color: GlowColorPreset::Cyan,
            ambient_glow_color: GlowColorPreset::Custom,
            cursor_glow_custom_hex: None,
            ambient_glow_custom_hex: Some("#F472B6".into()),
        };
        DesktopPrefsStore::save_json(&store, KEY_APPEARANCE, &app).expect("save appearance");
        let loaded_app: AppearancePrefs =
            DesktopPrefsStore::load_json(&store, KEY_APPEARANCE).expect("load appearance");
        assert_eq!(loaded_app, app);

        let mut voice = VoiceDspPrefs::default();
        voice.apply_eq_preset(EqPresetId::Studio);
        voice.voice_gate_pct = 24;
        DesktopPrefsStore::save_json(&store, KEY_VOICE_DSP, &voice).expect("save voice dsp");
        let loaded_voice: VoiceDspPrefs =
            DesktopPrefsStore::load_json(&store, KEY_VOICE_DSP).expect("load voice dsp");
        assert_eq!(loaded_voice.eq_preset, EqPresetId::Studio);
        assert_eq!(
            (
                loaded_voice.eq_low_db,
                loaded_voice.eq_mid_db,
                loaded_voice.eq_high_db
            ),
            (2, 1, 3)
        );
        assert_eq!(loaded_voice.voice_gate_pct, 24);
    }

    #[test]
    fn glow_prefs_backwards_compat_hex_and_color_resolution() {
        assert_eq!(parse_hex_rgb("#22d3ee"), Some(0x22d3ee));
        assert_eq!(parse_hex_rgb("22D3EE"), Some(0x22d3ee));
        assert_eq!(parse_hex_rgb("#f0a"), Some(0xff00aa));
        assert_eq!(parse_hex_rgb("xyz"), None);
        assert_eq!(parse_hex_rgb("#12345"), None);
        assert_eq!(format_hex_rgb(0x22d3ee), "#22D3EE");

        let legacy_json = r#"{
            "accent": "violet",
            "amoledBlack": false,
            "glassPreset": "astraSignature",
            "matteMode": false,
            "clarityPct": 68,
            "blurPct": 65,
            "fontScalePct": 100,
            "chatWallpaper": "cyberGrid"
        }"#;
        let mut parsed: AppearancePrefs =
            serde_json::from_str(legacy_json).expect("legacy appearance JSON must deserialize");
        assert_eq!(parsed.cursor_glow_pct, 100);
        assert_eq!(parsed.ambient_glow_pct, 100);
        assert_eq!(parsed.cursor_glow_color, GlowColorPreset::IceWhite);
        assert_eq!(parsed.ambient_glow_color, GlowColorPreset::Auto);
        assert_eq!(parsed.resolved_cursor_glow_rgb(0xabcdef), 0xf2f7ff);
        assert_eq!(parsed.resolved_ambient_glow_rgb(0xabcdef), 0xabcdef);

        parsed.cursor_glow_color = GlowColorPreset::Amber;
        parsed.ambient_glow_color = GlowColorPreset::Custom;
        parsed.ambient_glow_custom_hex = Some("#38bdf8".into());
        parsed.cursor_glow_pct = 160;
        parsed.ambient_glow_pct = 50;
        assert_eq!(parsed.resolved_cursor_glow_rgb(0xabcdef), 0xfbbf24);
        assert_eq!(parsed.resolved_ambient_glow_rgb(0xabcdef), 0x38bdf8);
        assert!((parsed.cursor_glow_intensity() - 1.6).abs() < 0.001);
        assert!((parsed.ambient_glow_intensity() - 0.5).abs() < 0.001);

        parsed.reset_glow_defaults();
        assert_eq!(parsed.cursor_glow_pct, 100);
        assert_eq!(parsed.ambient_glow_pct, 100);
        assert_eq!(parsed.cursor_glow_color, GlowColorPreset::IceWhite);
        assert_eq!(parsed.ambient_glow_color, GlowColorPreset::Auto);
        assert_eq!(parsed.cursor_glow_custom_hex, None);
        assert_eq!(parsed.ambient_glow_custom_hex, None);
    }

    #[test]
    fn registration_and_last_seen_formatting_work() {
        // 2026-11-08 10:00:00 UTC -> 1794132000000 ms (or let's use exact known UTC epoch)
        let (y, m, d, _, _, _) = unix_ms_to_utc_ymdhms(1_794_136_457_519);
        assert_eq!(y, 2026);
        assert_eq!(m, 11);
        assert_eq!(d, 8);
        assert_eq!(
            format_registration_date(Some(1_794_136_457_519)),
            "8 ноября 2026 г."
        );
        assert_eq!(format_registration_date(None), "Участник Astra Nexus");
        assert_eq!(format_last_seen_label(true, None, 1_000_000), "В сети");
        assert_eq!(
            format_last_seen_label(false, Some(1_000_000), 1_000_000 + 5 * 60_000),
            "Был(а) 5 мин. назад"
        );
    }

    #[test]
    fn banner_and_profile_overrides_behave_deterministically() {
        let _ = banner_gradient(Some("aurora"), "user");
        let _ = banner_gradient(None, "developer");

        let mut user = NexusUser {
            id: "u1".into(),
            username: "arlekin".into(),
            display_name: "Arlekin".into(),
            avatar: "/uploads/avatars/a.webp".into(),
            ..Default::default()
        };
        let ov = LocalProfileOverrides {
            display_name: Some("Creator".into()),
            avatar_emoji: Some("🦊".into()),
            custom_avatar_url: Some("   ".into()),
            banner_preset_id: Some("cyber".into()),
            status_emoji: Some("💻".into()),
            status_text: Some("Coding".into()),
            ..Default::default()
        };
        ov.apply_to_user(&mut user);
        assert_eq!(user.display_name, "Creator");
        assert_eq!(user.avatar, "🦊");
        assert_eq!(user.custom_avatar_url, None);
        assert_eq!(user.banner_preset_id.as_deref(), Some("cyber"));
        assert_eq!(user.status_text.as_deref(), Some("Coding"));
        let _ = banner_gradient(Some("sunset"), "user");
        assert_eq!(PROFILE_BANNERS.len(), 6);
        assert!(PROFILE_BANNERS.iter().all(|b| b.id != "sunset"));
    }

    #[test]
    fn core_feedback_conversion_preserves_attachments_and_enums() {
        let core_ticket = astra_core::models::FeedbackTicket {
            id: "fb_99".into(),
            user_id: "u1".into(),
            username: "arlekin".into(),
            display_name: "Arlekin".into(),
            avatar: String::new(),
            category: astra_core::models::FeedbackCategory::Bug,
            status: astra_core::models::FeedbackStatus::Answered,
            text: "Test ticket".into(),
            attachments: vec![astra_core::models::NexusAttachment {
                url: "/uploads/a.png".into(),
                file_name: Some("a.png".into()),
                ..Default::default()
            }],
            replies: vec![astra_core::models::FeedbackReply {
                id: "rep_1".into(),
                author_id: "u0".into(),
                username: "dev".into(),
                display_name: "Dev".into(),
                avatar: String::new(),
                is_developer: true,
                text: "Fixed".into(),
                attachments: Vec::new(),
                timestamp: 123,
            }],
            created_at: 100,
            updated_at: 123,
            unread_by_user: true,
            unread_by_dev: false,
        };
        let local = LocalFeedbackTicket::from(core_ticket);
        assert_eq!(local.category, FeedbackCategory::Bug);
        assert_eq!(local.status, FeedbackStatus::Answered);
        assert_eq!(local.attachments.len(), 1);
        assert_eq!(local.replies.len(), 1);
        assert_eq!(
            local.category.to_core(),
            astra_core::models::FeedbackCategory::Bug
        );
        assert_eq!(
            local.status.to_core(),
            astra_core::models::FeedbackStatus::Answered
        );
    }

    #[test]
    fn banner_gradient_colors_resolves_presets_and_staff_fallback() {
        assert_eq!(
            banner_gradient_colors(Some("aurora"), "member"),
            (0x14b8a6, 0x1e1b4b)
        );
        assert_eq!(
            banner_gradient_colors(Some("sunset"), "member"),
            (0xd97706, 0x2e1065)
        );
        assert_eq!(banner_gradient_colors(None, "admin"), (0x7c3aed, 0x1e1b4b));
        assert_eq!(
            banner_gradient_colors(Some("unknown"), "member"),
            (PROFILE_BANNERS[0].from_hex, PROFILE_BANNERS[0].to_hex)
        );
    }

    #[test]
    fn wallpaper_enum_deserializes_legacy_aliases_and_animation_default() {
        let cases = [
            (r#""none""#, ChatWallpaperId::Obsidian),
            (r#""obsidian""#, ChatWallpaperId::Obsidian),
            (r#""cyberGrid""#, ChatWallpaperId::TacticalGrid),
            (r#""tacticalGrid""#, ChatWallpaperId::TacticalGrid),
            (r#""nebula""#, ChatWallpaperId::GraphiteSmoke),
            (r#""smoke""#, ChatWallpaperId::GraphiteSmoke),
            (r#""graphiteSmoke""#, ChatWallpaperId::GraphiteSmoke),
            (r#""aurora""#, ChatWallpaperId::AuroraNoir),
            (r#""auroraNoir""#, ChatWallpaperId::AuroraNoir),
            (r#""caustics""#, ChatWallpaperId::LiquidObsidian),
            (r#""liquidObsidian""#, ChatWallpaperId::LiquidObsidian),
            (r#""stars""#, ChatWallpaperId::DeepSpace),
            (r#""deepSpace""#, ChatWallpaperId::DeepSpace),
        ];
        for (raw, expected) in cases {
            let decoded: ChatWallpaperId =
                serde_json::from_str(raw).expect("wallpaper deserialize");
            assert_eq!(decoded, expected, "raw={raw}");
        }

        let legacy_json = r#"{
            "accent":"violet",
            "amoledBlack":false,
            "glassPreset":"crystalClear",
            "matteMode":false,
            "clarityPct":88,
            "blurPct":45,
            "fontScalePct":100,
            "chatWallpaper":"cyberGrid"
        }"#;
        let parsed: AppearancePrefs =
            serde_json::from_str(legacy_json).expect("legacy AppearancePrefs deserialize");
        assert_eq!(parsed.chat_wallpaper, ChatWallpaperId::TacticalGrid);
        assert!(parsed.wallpaper_animated);
        assert_eq!(parsed.chat_canvas_mode, ChatCanvasMode::Backdrop);
        assert_eq!(parsed.wallpaper_brightness_pct, 100);
        assert_eq!(parsed.wallpaper_speed_pct, 100);
        assert_eq!(parsed.wallpaper_color, GlowColorPreset::Auto);
        assert_eq!(
            parsed.resolved_wallpaper_rgb(),
            AccentColorId::Violet.hex_u32()
        );

        let glass_mode: ChatCanvasMode = serde_json::from_str(r#""glass""#).expect("glass mode");
        let backdrop_mode: ChatCanvasMode =
            serde_json::from_str(r#""backdrop""#).expect("backdrop mode");
        assert_eq!(glass_mode, ChatCanvasMode::Glass);
        assert_eq!(backdrop_mode, ChatCanvasMode::Backdrop);
    }

    #[test]
    fn custom_banner_validation_checks_size_and_magic_bytes() {
        assert_eq!(
            validate_custom_banner_bytes("ok.png", b"\x89PNG\r\n\x1a\nxxxx"),
            Ok(BannerImageFormat::Png)
        );
        assert_eq!(
            validate_custom_banner_bytes("ok.jpg", b"\xFF\xD8\xFF\xE0xxxx"),
            Ok(BannerImageFormat::Jpeg)
        );
        assert_eq!(
            validate_custom_banner_bytes("ok.webp", b"RIFF1234WEBPxxxx"),
            Ok(BannerImageFormat::Webp)
        );

        assert!(validate_custom_banner_bytes("empty.png", &[]).is_err());

        let too_big = vec![0xFF, 0xD8, 0xFF, 0xE0];
        let mut oversized = vec![0u8; MAX_CUSTOM_BANNER_BYTES + 1];
        oversized[..4].copy_from_slice(&too_big);
        assert!(validate_custom_banner_bytes("huge.jpg", &oversized).is_err());

        assert!(validate_custom_banner_bytes("anim.gif", b"GIF89a......").is_err());
        assert!(validate_custom_banner_bytes("fake.png", b"not-actually-png").is_err());
    }

    #[test]
    fn custom_banner_decode_and_per_account_storage_roundtrip() {
        let img = image::RgbaImage::from_pixel(16, 8, image::Rgba([0x22, 0xaa, 0xee, 0xff]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode synthetic PNG");

        let fmt = validate_custom_banner_bytes("banner.png", &png_bytes).expect("valid PNG");
        let rendered = decode_banner_render_image(&png_bytes, fmt).expect("decode PNG RenderImage");
        let sz = rendered.size(0);
        assert_eq!((u32::from(sz.width), u32::from(sz.height)), (16, 8));

        let temp_root = std::env::temp_dir().join(format!(
            "astra_banner_test_{}_{}",
            std::process::id(),
            unix_ms_to_utc_ymdhms(1_794_136_457_519).5
        ));
        let _ = fs::remove_dir_all(&temp_root);

        let saved_jpg = save_local_banner_file(
            &temp_root,
            "usr:me/1",
            BannerImageFormat::Jpeg,
            b"\xFF\xD8\xFF\xE0fake",
        )
        .expect("save jpg stub");
        assert!(temp_root.join(&saved_jpg).exists());

        let saved_png =
            save_local_banner_file(&temp_root, "usr:me/1", BannerImageFormat::Png, &png_bytes)
                .expect("replace with png");
        assert!(!temp_root.join(&saved_jpg).exists());
        assert!(temp_root.join(&saved_png).exists());

        let (loaded_fmt, loaded_bytes) =
            load_local_banner_bytes(&temp_root, &saved_png).expect("reload saved png");
        assert_eq!(loaded_fmt, BannerImageFormat::Png);
        assert_eq!(loaded_bytes, png_bytes);

        let store = LocalStore::open_in_memory().expect("store");
        let mut map = HashMap::new();
        map.insert("usr:me/1".to_string(), saved_png.clone());
        save_local_banner_map(&store, &map).expect("save map");
        let reloaded = load_local_banner_map(&store);
        assert_eq!(reloaded.get("usr:me/1"), Some(&saved_png));

        remove_local_banner_file(&temp_root, &saved_png);
        assert!(!temp_root.join(&saved_png).exists());
        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn voice_dsp_ptt_hotkey_backwards_compat_and_normalization() {
        let legacy_json = r#"{
            "selectedInputId": null,
            "selectedOutputId": null,
            "selectedCameraId": null,
            "noiseSuppression": true,
            "nsStrengthPct": 65,
            "voiceGatePct": 10,
            "echoCancellation": true,
            "autoGainControl": true,
            "eqPreset": "flat",
            "eqLowDb": 0,
            "eqMidDb": 0,
            "eqHighDb": 0
        }"#;
        let parsed: VoiceDspPrefs =
            serde_json::from_str(legacy_json).expect("legacy VoiceDspPrefs deserialize");
        assert!(!parsed.ptt_mode);
        assert_eq!(parsed.ptt_hotkey, "V");
        assert_eq!(parsed.normalized_ptt_hotkey(), "V");

        let mut ptt_enabled = parsed.clone();
        ptt_enabled.ptt_mode = true;
        let roundtrip_json =
            serde_json::to_string(&ptt_enabled).expect("serialize VoiceDspPrefs with ptt_mode");
        let roundtrip: VoiceDspPrefs =
            serde_json::from_str(&roundtrip_json).expect("deserialize VoiceDspPrefs with ptt_mode");
        assert!(roundtrip.ptt_mode);
        assert_eq!(roundtrip.ptt_hotkey, "V");

        assert_eq!(normalize_ptt_hotkey_label("v").as_deref(), Some("V"));
        assert_eq!(normalize_ptt_hotkey_label("м").as_deref(), Some("V"));
        assert_eq!(normalize_ptt_hotkey_label("ё").as_deref(), Some("`"));
        assert_eq!(normalize_ptt_hotkey_label("~").as_deref(), Some("`"));
        assert_eq!(
            normalize_ptt_hotkey_label("control").as_deref(),
            Some("Ctrl")
        );
        assert_eq!(
            normalize_ptt_hotkey_label("capslock").as_deref(),
            Some("CapsLock")
        );
        assert_eq!(normalize_ptt_hotkey_label(" ").as_deref(), Some("Space"));
        assert_eq!(
            normalize_ptt_hotkey_label("space").as_deref(),
            Some("Space")
        );
        assert_eq!(normalize_ptt_hotkey_label("f8").as_deref(), Some("F8"));
        assert!(normalize_ptt_hotkey_label("escape").is_none());
        assert!(normalize_ptt_hotkey_label("enter").is_none());
        assert!(normalize_ptt_hotkey_label("").is_none());

        for preset in PTT_QUICK_PRESETS {
            assert!(
                astra_win32::parse_virtual_key_label(preset).is_some(),
                "preset {preset} must parse cleanly in astra_win32"
            );
        }
    }
}
