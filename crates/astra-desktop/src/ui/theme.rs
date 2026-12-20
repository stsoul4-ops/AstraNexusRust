use std::sync::OnceLock;

use gpui::{
    Background, BoxShadow, Pixels, Rgba, Styled, linear_color_stop, linear_gradient, px, rgb, rgba,
};
use parking_lot::RwLock;

use crate::ui::prefs::{AppearancePrefs, ChatWallpaperId, GlassPresetId};

static ACTIVE_APPEARANCE: OnceLock<RwLock<AppearancePrefs>> = OnceLock::new();

fn appearance_lock() -> &'static RwLock<AppearancePrefs> {
    ACTIVE_APPEARANCE.get_or_init(|| RwLock::new(AppearancePrefs::default()))
}

fn rgba_u32_alpha(hex_rgb: u32, alpha: f32) -> Rgba {
    let base = rgb(hex_rgb);
    Rgba {
        r: base.r,
        g: base.g,
        b: base.b,
        a: alpha.clamp(0.0, 1.0),
    }
}

fn lerp_u32(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xff) as f32;
        let cb = ((b >> shift) & 0xff) as f32;
        ((ca + (cb - ca) * t).round().clamp(0.0, 255.0)) as u32
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

fn rgb_u32_to_f32(hex: u32) -> [f32; 3] {
    [
        ((hex >> 16) & 0xff) as f32 / 255.0,
        ((hex >> 8) & 0xff) as f32 / 255.0,
        (hex & 0xff) as f32 / 255.0,
    ]
}

pub(crate) fn compute_glass_alpha(prefs: &AppearancePrefs) -> f32 {
    if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
        let clarity_adj = (100.0 - f32::from(prefs.clarity_pct.min(100))) * 0.0003;
        return (0.96 + clarity_adj).clamp(0.95, 0.99);
    }
    let clarity_t = f32::from(prefs.clarity_pct.min(100)) / 100.0;
    let raw = 0.86 - clarity_t * 0.68;
    match prefs.glass_preset {
        GlassPresetId::CrystalClear => (raw - 0.05).clamp(0.14, 0.86),
        GlassPresetId::ArcticIce => (raw + 0.03).clamp(0.18, 0.90),
        GlassPresetId::AstraSignature => raw.clamp(0.16, 0.88),
        GlassPresetId::VelvetMatte => 0.97,
    }
}

/// `(top_hex, bot_hex, rim_hex, rim_alpha, catchlight_hex)` tailored to preset, accent, AMOLED & Blur.
fn surface_palette(prefs: &AppearancePrefs) -> (u32, u32, u32, f32, u32) {
    let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
    if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
        let (top, bot) = if prefs.amoled_black {
            (0x07060b, 0x020204)
        } else {
            (0x161224, 0x0d0a16)
        };
        return (top, bot, prefs.accent.hover_u32(), 0.20, 0xffffff);
    }
    match prefs.glass_preset {
        GlassPresetId::CrystalClear => {
            let (top, bot) = if prefs.amoled_black {
                (0x161b29, 0x080a10)
            } else {
                (lerp_u32(0x262e42, 0x3b4663, blur_f * 0.25), 0x111524)
            };
            (top, bot, 0xdce8ff, 0.34 + blur_f * 0.14, 0xeff6ff)
        }
        GlassPresetId::ArcticIce => {
            let (top, bot) = if prefs.amoled_black {
                (0x0a1c30, 0x040b14)
            } else {
                (lerp_u32(0x102a46, 0x1b456d, blur_f * 0.22), 0x08182e)
            };
            (top, bot, 0x38bdf8, 0.36 + blur_f * 0.18, 0x7dd3fc)
        }
        GlassPresetId::AstraSignature => {
            let (top, bot) = if prefs.amoled_black {
                (0x0b0815, 0x030206)
            } else {
                (lerp_u32(0x141024, prefs.accent.hex_u32(), 0.14), 0x080710)
            };
            (
                top,
                bot,
                prefs.accent.hover_u32(),
                0.24 + blur_f * 0.16,
                prefs.accent.light_u32(),
            )
        }
        GlassPresetId::VelvetMatte => {
            (0x110e1c, 0x080710, prefs.accent.hover_u32(), 0.14, 0xffffff)
        }
    }
}

/// Astra Nexus Obsidian + Liquid Glass (Matte / Eco) palette reactive to `AppearancePrefs`.
#[allow(dead_code)]
pub struct AstraTheme;

#[allow(dead_code)]
impl AstraTheme {
    pub fn apply_appearance(prefs: &AppearancePrefs) {
        *appearance_lock().write() = prefs.clone();
    }

    pub fn current_appearance() -> AppearancePrefs {
        appearance_lock().read().clone()
    }

    pub fn font_scale_multiplier() -> f32 {
        f32::from(appearance_lock().read().font_scale_pct.clamp(85, 135)) / 100.0
    }

    pub fn scaled_px(base: f32) -> Pixels {
        px((base * Self::font_scale_multiplier()).max(8.0))
    }

    // --- Base Void & Abyss Canvas ---

    pub fn bg_void() -> Rgba {
        let prefs = appearance_lock().read();
        if prefs.amoled_black {
            rgb(0x000000)
        } else {
            rgb(0x08060f)
        }
    }

    pub fn bg_abyss_gradient() -> Background {
        let prefs = appearance_lock().read();
        if prefs.amoled_black {
            let bottom = match prefs.chat_wallpaper {
                ChatWallpaperId::AuroraNoir => 0x05090d,
                ChatWallpaperId::GraphiteSmoke => 0x08070d,
                ChatWallpaperId::LiquidObsidian => 0x04070d,
                ChatWallpaperId::TacticalGrid => 0x04070b,
                ChatWallpaperId::DeepSpace => 0x05040b,
                ChatWallpaperId::Obsidian => 0x020204,
            };
            return linear_gradient(
                180.0,
                linear_color_stop(rgb(0x000000), 0.0),
                linear_color_stop(rgb(bottom), 1.0),
            );
        }
        let (top_hex, bottom_hex) = match prefs.chat_wallpaper {
            ChatWallpaperId::Obsidian => match prefs.glass_preset {
                GlassPresetId::ArcticIce => (0x05070c, 0x090d16),
                GlassPresetId::CrystalClear => (0x05060b, 0x0a0b14),
                GlassPresetId::VelvetMatte => (0x050508, 0x08070d),
                GlassPresetId::AstraSignature => (
                    0x050508,
                    lerp_u32(0x090811, prefs.accent.gradient_end_u32(), 0.08),
                ),
            },
            ChatWallpaperId::DeepSpace => (0x040407, 0x090811),
            ChatWallpaperId::LiquidObsidian => (0x04050a, 0x080b13),
            ChatWallpaperId::TacticalGrid => {
                (0x050609, lerp_u32(0x090a10, prefs.accent.hex_u32(), 0.06))
            }
            ChatWallpaperId::GraphiteSmoke => (0x050509, 0x0b0a12),
            ChatWallpaperId::AuroraNoir => (0x05060a, 0x080c12),
        };
        linear_gradient(
            180.0,
            linear_color_stop(rgb(top_hex), 0.0),
            linear_color_stop(rgb(bottom_hex), 1.0),
        )
    }

    // --- Liquid Glass Islands ---

    pub fn glass_side_bg() -> Background {
        let prefs = appearance_lock().read();
        let alpha_top = compute_glass_alpha(&prefs);
        let alpha_bot = (alpha_top + 0.07).min(0.98);
        let (top_hex, bot_hex, _, _, _) = surface_palette(&prefs);
        linear_gradient(
            180.0,
            linear_color_stop(rgba_u32_alpha(top_hex, alpha_top), 0.0),
            linear_color_stop(rgba_u32_alpha(bot_hex, alpha_bot), 1.0),
        )
    }

    pub fn glass_center_bg() -> Background {
        let prefs = appearance_lock().read();
        let base = compute_glass_alpha(&prefs);
        let alpha_top = if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
            base
        } else {
            (base * 0.94).max(0.16)
        };
        let alpha_bot = (alpha_top + 0.05).min(0.98);
        let (top_hex, bot_hex, _, _, _) = surface_palette(&prefs);
        linear_gradient(
            180.0,
            linear_color_stop(rgba_u32_alpha(top_hex, alpha_top), 0.0),
            linear_color_stop(rgba_u32_alpha(bot_hex, alpha_bot), 1.0),
        )
    }

    pub fn glass_bar_bg() -> Background {
        let prefs = appearance_lock().read();
        let base = compute_glass_alpha(&prefs);
        let alpha_top = (base + 0.06).min(0.96);
        let alpha_bot = (alpha_top + 0.04).min(0.98);
        let (top_hex, bot_hex, _, _, _) = surface_palette(&prefs);
        linear_gradient(
            180.0,
            linear_color_stop(rgba_u32_alpha(top_hex, alpha_top), 0.0),
            linear_color_stop(rgba_u32_alpha(bot_hex, alpha_bot), 1.0),
        )
    }

    pub fn glass_modal_bg() -> Background {
        let prefs = appearance_lock().read();
        let base = compute_glass_alpha(&prefs);
        let (top_hex, bot_hex, _, _, _) = surface_palette(&prefs);
        let alpha_top = if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
            0.96
        } else {
            (base + 0.08).clamp(0.24, 0.92)
        };
        let alpha_bot = (alpha_top + 0.04).min(0.96);
        linear_gradient(
            180.0,
            linear_color_stop(rgba_u32_alpha(top_hex, alpha_top), 0.0),
            linear_color_stop(rgba_u32_alpha(bot_hex, alpha_bot), 1.0),
        )
    }

    pub fn glass_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        let amb_col = prefs.resolved_ambient_glow_rgb(rim_hex);
        let amb_k = prefs.ambient_glow_intensity();
        rgba_u32_alpha(amb_col, (rim_alpha * amb_k).clamp(0.0, 0.92))
    }

    pub fn glass_center_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        let amb_col = prefs.resolved_ambient_glow_rgb(rim_hex);
        let amb_k = prefs.ambient_glow_intensity();
        rgba_u32_alpha(
            amb_col,
            ((rim_alpha * 0.72).clamp(0.10, 0.45) * amb_k).clamp(0.0, 0.85),
        )
    }

    pub fn glass_bar_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        let amb_col = prefs.resolved_ambient_glow_rgb(rim_hex);
        let amb_k = prefs.ambient_glow_intensity();
        rgba_u32_alpha(
            amb_col,
            ((rim_alpha + 0.04).clamp(0.14, 0.56) * amb_k).clamp(0.0, 0.92),
        )
    }

    pub fn glass_catchlight() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, _, _, catch_hex) = surface_palette(&prefs);
        let catch_col = prefs.resolved_ambient_glow_rgb(catch_hex);
        let amb_k = prefs.ambient_glow_intensity();
        let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
        rgba_u32_alpha(catch_col, ((0.20 + blur_f * 0.22) * amb_k).clamp(0.0, 0.85))
    }

    pub fn modal_backdrop() -> Rgba {
        let prefs = appearance_lock().read();
        if prefs.amoled_black {
            rgba(0x0000006e)
        } else {
            rgba(0x0000004d)
        }
    }

    /// Crisp subtle hairline frame for the center chat canvas in [`crate::ui::prefs::ChatCanvasMode::Backdrop`].
    pub fn backdrop_canvas_border() -> Rgba {
        let prefs = appearance_lock().read();
        if prefs.amoled_black {
            rgba(0xffffff10)
        } else {
            rgba(0xffffff18)
        }
    }

    pub fn island_shadows() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
        if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
            return vec![
                BoxShadow::new(px(0.0), px(8.0), rgba(0x0000007a).into())
                    .blur_radius(px(14.0))
                    .spread_radius(px(-4.0)),
            ];
        }
        let (_, _, _, _, catch_hex) = surface_palette(&prefs);
        let catch_col = prefs.resolved_ambient_glow_rgb(catch_hex);
        let amb_k = prefs.ambient_glow_intensity();
        let catch_alpha = match prefs.glass_preset {
            GlassPresetId::CrystalClear => 0.28 + blur_f * 0.20,
            GlassPresetId::ArcticIce => 0.24 + blur_f * 0.20,
            _ => 0.14 + blur_f * 0.16,
        };
        vec![
            BoxShadow::new(
                px(0.0),
                px(1.5),
                rgba_u32_alpha(catch_col, (catch_alpha * amb_k).clamp(0.0, 0.85)).into(),
            )
            .blur_radius(px(2.0 + blur_f * 4.0))
            .inset(),
            BoxShadow::new(px(0.0), px(12.0), rgba(0x0000008c).into())
                .blur_radius(px(14.0 + blur_f * 18.0))
                .spread_radius(px(-6.0)),
        ]
    }

    pub fn center_island_shadows() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
        vec![
            BoxShadow::new(px(0.0), px(16.0), rgba(0x020109ab).into())
                .blur_radius(px(22.0 + blur_f * 26.0))
                .spread_radius(px(-10.0)),
        ]
    }

    pub fn active_tab_glow() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        let glow_col = prefs.resolved_ambient_glow_rgb(prefs.accent.hover_u32());
        let alpha = (0.65 * prefs.ambient_glow_intensity()).clamp(0.0, 0.95);
        vec![
            BoxShadow::new(px(0.0), px(0.0), rgba_u32_alpha(glow_col, alpha).into())
                .blur_radius(px(16.0)),
        ]
    }

    pub fn top_nav_tab_glow() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        let glow_col = prefs.resolved_ambient_glow_rgb(prefs.accent.hover_u32());
        let alpha = (0.42 * prefs.ambient_glow_intensity()).clamp(0.0, 0.85);
        vec![
            BoxShadow::new(px(0.0), px(0.0), rgba_u32_alpha(glow_col, alpha).into())
                .blur_radius(px(8.0))
                .spread_radius(px(-1.0)),
        ]
    }

    pub fn active_channel_glow() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        let glow_col = prefs.resolved_ambient_glow_rgb(prefs.accent.hover_u32());
        let alpha = (0.28 * prefs.ambient_glow_intensity()).clamp(0.0, 0.72);
        vec![
            BoxShadow::new(px(0.0), px(0.0), rgba_u32_alpha(glow_col, alpha).into())
                .blur_radius(px(16.0)),
        ]
    }

    pub fn brand_badge_bg() -> Background {
        let prefs = appearance_lock().read();
        linear_gradient(
            135.0,
            linear_color_stop(rgb(prefs.accent.hover_u32()), 0.0),
            linear_color_stop(rgb(prefs.accent.gradient_end_u32()), 1.0),
        )
    }

    // --- Accents & Semantics (DESIGN_SPEC.md §2.3 & §2.4) ---

    pub fn accent_primary() -> Rgba {
        rgb(appearance_lock().read().accent.hex_u32())
    }

    pub fn accent_primary_hover() -> Rgba {
        rgb(appearance_lock().read().accent.hover_u32())
    }

    pub fn accent_primary_light() -> Rgba {
        rgb(appearance_lock().read().accent.light_u32())
    }

    pub fn accent_staff() -> Rgba {
        rgb(0xa78bfa)
    }

    pub fn accent_e2ee() -> Rgba {
        rgb(0x10b981)
    }

    pub fn online() -> Rgba {
        rgb(0x10b981)
    }

    pub fn emerald_text() -> Rgba {
        rgb(0x6ee7b7)
    }

    pub fn emerald_soft_bg() -> Rgba {
        rgba(0x10b98133)
    }

    pub fn accent_danger() -> Rgba {
        rgb(0xef4444)
    }

    pub fn danger_soft_bg() -> Rgba {
        rgba(0xef444433)
    }

    pub fn danger_text() -> Rgba {
        rgb(0xfca5a5)
    }

    pub fn accent_tspu_warn() -> Rgba {
        rgb(0xf59e0b)
    }

    pub fn warn_text() -> Rgba {
        rgb(0xfde68a)
    }

    pub fn warn_soft_bg() -> Rgba {
        rgba(0xf59e0b33)
    }

    pub fn accent_view_once() -> Rgba {
        rgb(0xf97316)
    }

    pub fn accent_info() -> Rgba {
        rgb(0x38bdf8)
    }

    pub fn accent_draft() -> Rgba {
        rgb(0xf472b6)
    }

    // --- Typography Colors ---

    pub fn text_primary() -> Rgba {
        rgb(0xf8fafc)
    }

    pub fn text_light() -> Rgba {
        rgb(0xcbd5e1)
    }

    pub fn text_secondary() -> Rgba {
        rgb(0x94a3b8)
    }

    pub fn text_muted() -> Rgba {
        rgb(0x64748b)
    }

    // --- Interactive Surfaces & Cards ---

    pub fn hover_row() -> Rgba {
        rgba(0xffffff0d)
    }

    pub fn hover_message() -> Rgba {
        rgba(0xffffff0a)
    }

    pub fn pill_idle() -> Rgba {
        rgba(0xffffff0f)
    }

    pub fn pill_hover() -> Rgba {
        rgba(0xffffff21)
    }

    pub fn active_channel_bg() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hex_u32(), 0.28)
    }

    pub fn highlight_msg_bg() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hex_u32(), 0.22)
    }

    pub fn highlight_msg_border() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hover_u32(), 0.60)
    }

    pub fn reply_card_bg() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hex_u32(), 0.13)
    }

    pub fn reply_card_border() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hex_u32(), 0.28)
    }

    pub fn reaction_bg() -> Rgba {
        rgba(0xffffff0f)
    }

    pub fn reaction_border() -> Rgba {
        rgba(0xffffff1a)
    }

    pub fn reaction_mine_bg() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.hex_u32(), 0.35)
    }

    pub fn reaction_mine_border() -> Rgba {
        let prefs = appearance_lock().read();
        rgba_u32_alpha(prefs.accent.light_u32(), 0.55)
    }

    pub fn reaction_mine_text() -> Rgba {
        rgb(0xede9fe)
    }

    pub fn divider() -> Rgba {
        rgba(0xffffff14)
    }

    pub fn card_border() -> Rgba {
        rgba(0xffffff21)
    }

    pub fn mini_profile_bg() -> Rgba {
        rgba(0xffffff0c)
    }

    pub fn input_recessed() -> Rgba {
        rgba(0x06041085)
    }

    pub fn voice_mini_bg() -> Rgba {
        rgba(0x101824eb)
    }

    pub fn voice_mini_border() -> Rgba {
        rgba(0x10b98161)
    }

    // --- Compatibility Aliases (Obsidian-Amethyst mapped) ---

    pub fn bg_rail() -> Rgba {
        Self::bg_void()
    }

    pub fn bg_sidebar() -> Rgba {
        rgb(0x110f1e)
    }

    pub fn bg_canvas() -> Rgba {
        rgb(0x0d0b18)
    }

    pub fn bg_surface() -> Rgba {
        rgb(0x19152b)
    }

    pub fn bg_surface_hover() -> Rgba {
        rgb(0x241e3d)
    }

    pub fn bg_active_item() -> Rgba {
        rgb(0x2b1e4d)
    }

    pub fn border_subtle() -> Rgba {
        Self::glass_contour()
    }

    /// Transparent out-of-flow backdrop layer that paints native D3D11 `LiquidGlass` behind an island or modal card.
    pub fn glass_backdrop_layer(
        corners: gpui::Corners<Pixels>,
        params: gpui::LiquidGlassParams,
    ) -> gpui::Canvas<()> {
        gpui::canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _, window, _cx| {
                window.paint_glass(bounds, corners, params);
            },
        )
        .absolute()
        .inset_0()
    }

    pub fn top_nav_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::TopNav)
    }

    /// Denser frosted strip for `ChatHeader` so scrolled messages underneath stay smoothly blurred without text doubling.
    pub fn chat_header_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::ChatHeader)
    }

    /// Medium-density floating capsule optics for the bottom message composer.
    pub fn composer_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::Composer)
    }

    /// Calm frosted glass base for left `Sidebar` and right `MembersList` with gentle edge refraction for list legibility.
    pub fn side_island_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::SideIsland)
    }

    /// High-legibility dense glass for modal cards (`SettingsModal`, `AdminModal`, `UserProfileModal`).
    pub fn modal_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::Modal)
    }

    /// Floating Liquid Glass popover optics for the Emoji / Stickers / GIF picker above the composer.
    pub fn picker_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        let mut p = glass_params_for_zone(&prefs, GlassZoneProfile::Modal);
        if p.blur_strength > 0.001 {
            p.refraction *= 1.28;
            p.dispersion *= 1.30;
            p.rim_strength *= 1.08;
        }
        p
    }

    /// Full center chat canvas glass optics (with `cursor_glow_intensity = 0.0` so no flashlight spotlight covers the chat).
    pub fn chat_canvas_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        glass_params_for_zone(&prefs, GlassZoneProfile::Canvas)
    }

    /// High-contrast floating Liquid Glass toast optics reactive to fade-out `opacity`.
    pub fn toast_glass_params(accent_hex: u32, opacity: f32) -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        let is_matte = prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte;
        let op = opacity.clamp(0.0, 1.0);
        let clarity_t = f32::from(prefs.clarity_pct.min(100)) / 100.0;
        let blur_t = if is_matte {
            0.0
        } else {
            f32::from(prefs.blur_pct.min(100)) / 100.0
        };
        let base_dark = if prefs.amoled_black {
            0x050409
        } else if is_matte {
            0x100d1b
        } else {
            0x0b0916
        };
        let tint_hex = lerp_u32(base_dark, accent_hex, 0.14);
        let base_alpha = if is_matte {
            0.94
        } else if prefs.amoled_black {
            (0.86 + (1.0 - clarity_t) * 0.09).clamp(0.84, 0.95)
        } else {
            (0.82 + (1.0 - clarity_t) * 0.11).clamp(0.82, 0.94)
        };
        let rim_hex = lerp_u32(accent_hex, 0xffffff, 0.25);
        let cursor_hex = prefs.resolved_cursor_glow_rgb(lerp_u32(0xffffff, rim_hex, 0.22));
        let (blur_strength, refraction, dispersion) = if is_matte || blur_t <= 0.001 {
            (0.0, 0.0, 0.0)
        } else {
            (
                blur_t * 0.85 * op,
                (0.35 + 0.95 * blur_t) * op,
                0.35 * blur_t * op,
            )
        };
        gpui::LiquidGlassParams {
            tint: rgba_u32_alpha(tint_hex, base_alpha * op).into(),
            rim_color: rgba_u32_alpha(rim_hex, 0.56 * op).into(),
            border_width: 1.10,
            clarity: (0.14 + clarity_t * 0.56).clamp(0.14, 0.70),
            blur_strength,
            refraction,
            dispersion,
            rim_strength: 0.95 * op,
            cursor_glow_color: rgb_u32_to_f32(cursor_hex),
            cursor_glow_intensity: prefs.cursor_glow_intensity() * op,
            ambient_glow_color: rgb_u32_to_f32(rim_hex),
            ambient_glow_intensity: prefs.ambient_glow_intensity() * op,
            lights: [gpui::LiquidGlassLight::default(); gpui::MAX_LIQUID_GLASS_LIGHTS],
            light_count: 0,
        }
    }

    /// Floating call card Liquid Glass optics (centered outgoing / incoming / participant / voice cards).
    pub fn call_card_glass_params(accent_hex: u32) -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        call_zone_glass_params(&prefs, accent_hex, false)
    }

    /// Floating compact call control dock Liquid Glass optics (active call bar & minimized banner).
    pub fn call_dock_glass_params(accent_hex: u32) -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        call_zone_glass_params(&prefs, accent_hex, true)
    }
}

fn call_zone_glass_params(
    prefs: &AppearancePrefs,
    accent_hex: u32,
    is_dock: bool,
) -> gpui::LiquidGlassParams {
    let is_matte = prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte;
    let clarity_t = f32::from(prefs.clarity_pct.min(100)) / 100.0;
    let blur_t = if is_matte {
        0.0
    } else {
        f32::from(prefs.blur_pct.min(100)) / 100.0
    };

    let base_dark = if prefs.amoled_black {
        if is_matte { 0x07060c } else { 0x05040a }
    } else if is_matte {
        0x151123
    } else {
        match prefs.glass_preset {
            GlassPresetId::ArcticIce => 0x0f172a,
            GlassPresetId::CrystalClear => 0x0c091a,
            _ => 0x110d22,
        }
    };
    let tint_mix = if is_dock { 0.08 } else { 0.10 };
    let tint_hex = lerp_u32(base_dark, accent_hex, tint_mix);

    let tint_alpha = if is_matte {
        (0.96 + (1.0 - clarity_t) * 0.025).clamp(0.955, 0.99)
    } else {
        let (opaque_a, clear_a, min_a, max_a): (f32, f32, f32, f32) = if is_dock {
            (0.85, 0.18, 0.16, 0.90)
        } else {
            (0.86, 0.24, 0.22, 0.92)
        };
        let preset_offset = match prefs.glass_preset {
            GlassPresetId::CrystalClear => -0.04,
            GlassPresetId::ArcticIce => 0.03,
            _ => 0.0,
        };
        let linear = opaque_a + (clear_a - opaque_a) * clarity_t + preset_offset;
        if prefs.amoled_black {
            (linear + 0.06).clamp(min_a + 0.03, (max_a + 0.03).min(0.94))
        } else {
            linear.clamp(min_a, max_a)
        }
    };

    let clarity = if is_dock {
        (0.10 + clarity_t * 0.76).clamp(0.10, 0.86)
    } else {
        (0.12 + clarity_t * 0.78).clamp(0.12, 0.90)
    };

    let base_rim = if is_matte {
        0xcbd5e1
    } else {
        match prefs.glass_preset {
            GlassPresetId::ArcticIce => 0xcffafe,
            GlassPresetId::CrystalClear => 0xf8fafc,
            _ => prefs.accent.light_u32(),
        }
    };
    let rim_hex = lerp_u32(base_rim, accent_hex, if is_matte { 0.18 } else { 0.28 });
    let rim_alpha = if is_matte {
        if is_dock { 0.20 } else { 0.24 }
    } else {
        match prefs.glass_preset {
            GlassPresetId::CrystalClear => 0.50,
            GlassPresetId::ArcticIce => 0.44,
            _ => 0.42,
        }
    };

    let (blur_strength, refraction, dispersion, rim_strength) = if is_matte {
        (0.0, 0.0, 0.0, if is_dock { 0.34 } else { 0.38 })
    } else {
        let rim_s = match prefs.glass_preset {
            GlassPresetId::CrystalClear => {
                if is_dock {
                    1.22
                } else {
                    1.18
                }
            }
            GlassPresetId::ArcticIce => 1.06,
            _ => 1.02,
        };
        if blur_t <= 0.001 {
            (0.0, 0.0, 0.0, rim_s)
        } else {
            let refr_scale = 0.20 + 0.80 * blur_t;
            if is_dock {
                (blur_t * 0.98, 1.85 * refr_scale, 0.52 * blur_t, rim_s)
            } else {
                (blur_t * 0.96, 1.55 * refr_scale, 0.45 * blur_t, rim_s)
            }
        }
    };

    let ambient_hex = prefs.resolved_ambient_glow_rgb(rim_hex);
    let cursor_hex = prefs.resolved_cursor_glow_rgb(lerp_u32(0xffffff, rim_hex, 0.22));

    gpui::LiquidGlassParams {
        tint: rgba_u32_alpha(tint_hex, tint_alpha).into(),
        rim_color: rgba_u32_alpha(ambient_hex, rim_alpha).into(),
        border_width: 1.15,
        clarity,
        blur_strength,
        refraction,
        dispersion,
        rim_strength,
        cursor_glow_color: rgb_u32_to_f32(cursor_hex),
        cursor_glow_intensity: prefs.cursor_glow_intensity(),
        ambient_glow_color: rgb_u32_to_f32(ambient_hex),
        ambient_glow_intensity: prefs.ambient_glow_intensity(),
        lights: [gpui::LiquidGlassLight::default(); gpui::MAX_LIQUID_GLASS_LIGHTS],
        light_count: 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlassZoneProfile {
    TopNav,
    ChatHeader,
    Composer,
    SideIsland,
    Modal,
    Canvas,
}

fn glass_params_for_zone(
    prefs: &AppearancePrefs,
    zone: GlassZoneProfile,
) -> gpui::LiquidGlassParams {
    let is_matte = prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte;
    let clarity_t = f32::from(prefs.clarity_pct.min(100)) / 100.0;
    let blur_t = if is_matte {
        0.0
    } else {
        f32::from(prefs.blur_pct.min(100)) / 100.0
    };

    let blur_strength = if is_matte || blur_t <= 0.001 {
        0.0
    } else {
        match zone {
            GlassZoneProfile::TopNav => blur_t * 0.92,
            GlassZoneProfile::Canvas => blur_t * 0.90,
            GlassZoneProfile::Composer => blur_t * 0.95,
            GlassZoneProfile::SideIsland => blur_t * 0.96,
            GlassZoneProfile::ChatHeader | GlassZoneProfile::Modal => blur_t,
        }
    };

    let clarity = match zone {
        GlassZoneProfile::TopNav => clarity_t,
        GlassZoneProfile::Canvas => (0.14 + clarity_t * 0.80).clamp(0.14, 0.94),
        GlassZoneProfile::Composer => (0.15 + clarity_t * 0.80).clamp(0.15, 0.95),
        GlassZoneProfile::SideIsland => (0.12 + clarity_t * 0.78).clamp(0.12, 0.90),
        GlassZoneProfile::ChatHeader => (0.08 + clarity_t * 0.76).clamp(0.08, 0.84),
        GlassZoneProfile::Modal => (0.10 + clarity_t * 0.78).clamp(0.10, 0.88),
    };

    let tint_hex = if prefs.amoled_black {
        if is_matte { 0x08070d } else { 0x06050a }
    } else if is_matte {
        match zone {
            GlassZoneProfile::ChatHeader | GlassZoneProfile::Modal => 0x161224,
            _ => 0x181328,
        }
    } else {
        match (prefs.glass_preset, zone) {
            (GlassPresetId::ArcticIce, _) => 0x0f172a,
            (GlassPresetId::CrystalClear, GlassZoneProfile::Modal) => 0x0e0a1d,
            (GlassPresetId::CrystalClear, _) => 0x0b0817,
            (_, GlassZoneProfile::Modal) => 0x120e24,
            _ => 0x110c21,
        }
    };

    let tint_alpha = if is_matte {
        let base_matte = match zone {
            GlassZoneProfile::ChatHeader => 0.97 + (1.0 - clarity_t) * 0.025,
            GlassZoneProfile::Modal => 0.975 + (1.0 - clarity_t) * 0.02,
            _ => 0.965 + (1.0 - clarity_t) * 0.03,
        };
        base_matte.clamp(0.96, 0.995)
    } else {
        // `clarity_pct` (`0%..=100%`) directly and linearly controls glass opacity across every zone,
        // independent of `blur_pct` so `blur_pct == 0%` yields sharp crystal glass rather than opaque matte.
        let (opaque_a, clear_a, min_a, max_a): (f32, f32, f32, f32) = match zone {
            GlassZoneProfile::TopNav => (0.76, 0.04, 0.04, 0.78),
            GlassZoneProfile::Composer => (0.82, 0.10, 0.08, 0.84),
            GlassZoneProfile::Canvas => (0.84, 0.12, 0.10, 0.86),
            GlassZoneProfile::SideIsland => (0.86, 0.14, 0.12, 0.88),
            GlassZoneProfile::ChatHeader => (0.88, 0.18, 0.15, 0.90),
            GlassZoneProfile::Modal => (0.92, 0.24, 0.20, 0.92),
        };
        let preset_offset = match prefs.glass_preset {
            GlassPresetId::CrystalClear => -0.04,
            GlassPresetId::ArcticIce => 0.03,
            _ => 0.0,
        };
        let linear = opaque_a + (clear_a - opaque_a) * clarity_t + preset_offset;
        if prefs.amoled_black {
            (linear + 0.08).clamp(min_a + 0.04, (max_a + 0.04).min(0.95))
        } else {
            linear.clamp(min_a, max_a)
        }
    };

    let rim_hex = if is_matte {
        0xcbd5e1
    } else {
        match prefs.glass_preset {
            GlassPresetId::ArcticIce => 0xcffafe,
            GlassPresetId::CrystalClear => 0xf8fafc,
            _ => prefs.accent.light_u32(),
        }
    };

    let rim_alpha = if is_matte {
        match zone {
            GlassZoneProfile::ChatHeader => 0.16,
            _ => 0.22,
        }
    } else {
        match zone {
            GlassZoneProfile::TopNav => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.60,
                GlassPresetId::ArcticIce => 0.50,
                _ => 0.44,
            },
            GlassZoneProfile::ChatHeader => match prefs.glass_preset {
                GlassPresetId::ArcticIce => 0.35,
                _ => 0.38,
            },
            GlassZoneProfile::Composer | GlassZoneProfile::Canvas => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.50,
                GlassPresetId::ArcticIce => 0.44,
                _ => 0.40,
            },
            GlassZoneProfile::SideIsland => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.46,
                GlassPresetId::ArcticIce => 0.40,
                _ => 0.36,
            },
            GlassZoneProfile::Modal => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.48,
                GlassPresetId::ArcticIce => 0.42,
                _ => 0.36,
            },
        }
    };

    let border_width = match zone {
        GlassZoneProfile::ChatHeader => 0.0,
        GlassZoneProfile::SideIsland => 1.10,
        GlassZoneProfile::TopNav
        | GlassZoneProfile::Composer
        | GlassZoneProfile::Modal
        | GlassZoneProfile::Canvas => 1.15,
    };

    let (refraction, dispersion, rim_strength) = if is_matte {
        let matte_rim = if zone == GlassZoneProfile::Modal {
            0.38
        } else {
            0.28
        };
        (0.0, 0.0, matte_rim)
    } else {
        let rim_s = match zone {
            GlassZoneProfile::TopNav => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.30,
                GlassPresetId::ArcticIce => 1.10,
                _ => 1.05,
            },
            GlassZoneProfile::ChatHeader | GlassZoneProfile::SideIsland => match prefs.glass_preset
            {
                GlassPresetId::CrystalClear => 0.95,
                GlassPresetId::ArcticIce => 0.85,
                _ => 0.78,
            },
            GlassZoneProfile::Canvas => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.10,
                GlassPresetId::ArcticIce => 0.98,
                _ => 0.92,
            },
            GlassZoneProfile::Composer | GlassZoneProfile::Modal => match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.15,
                GlassPresetId::ArcticIce => 1.02,
                _ => 0.95,
            },
        };
        if blur_t <= 0.001 {
            (0.0, 0.0, rim_s)
        } else {
            let refr_scale = 0.20 + 0.80 * blur_t;
            match zone {
                GlassZoneProfile::TopNav => (2.6 * refr_scale, 0.95 * blur_t, rim_s),
                GlassZoneProfile::Composer => (2.1 * refr_scale, 0.72 * blur_t, rim_s),
                GlassZoneProfile::Canvas => (1.65 * refr_scale, 0.55 * blur_t, rim_s),
                GlassZoneProfile::SideIsland => (1.45 * refr_scale, 0.45 * blur_t, rim_s),
                GlassZoneProfile::ChatHeader => (1.15 * refr_scale, 0.35 * blur_t, rim_s),
                GlassZoneProfile::Modal => (1.05 * refr_scale, 0.30 * blur_t, rim_s),
            }
        }
    };

    let ambient_hex = prefs.resolved_ambient_glow_rgb(rim_hex);
    let cursor_hex = prefs.resolved_cursor_glow_rgb(lerp_u32(0xffffff, rim_hex, 0.22));
    let cursor_glow_intensity = if zone == GlassZoneProfile::Canvas {
        0.0
    } else {
        prefs.cursor_glow_intensity()
    };

    gpui::LiquidGlassParams {
        tint: rgba_u32_alpha(tint_hex, tint_alpha).into(),
        rim_color: rgba_u32_alpha(ambient_hex, rim_alpha).into(),
        border_width,
        clarity,
        blur_strength,
        refraction,
        dispersion,
        rim_strength,
        cursor_glow_color: rgb_u32_to_f32(cursor_hex),
        cursor_glow_intensity,
        ambient_glow_color: rgb_u32_to_f32(ambient_hex),
        ambient_glow_intensity: prefs.ambient_glow_intensity(),
        lights: [gpui::LiquidGlassLight::default(); gpui::MAX_LIQUID_GLASS_LIGHTS],
        light_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_presets_and_clarity_drive_distinct_glass_alpha() {
        let mut crystal = AppearancePrefs::default();
        crystal.apply_preset(GlassPresetId::CrystalClear);
        let mut velvet = AppearancePrefs::default();
        velvet.apply_preset(GlassPresetId::VelvetMatte);
        let mut arctic = AppearancePrefs::default();
        arctic.apply_preset(GlassPresetId::ArcticIce);

        let a_crystal = compute_glass_alpha(&crystal);
        let a_velvet = compute_glass_alpha(&velvet);
        let a_arctic = compute_glass_alpha(&arctic);
        assert!(
            a_crystal < a_arctic && a_arctic < a_velvet,
            "expected crystal ({a_crystal}) < arctic ({a_arctic}) < velvet ({a_velvet})"
        );
        assert!(a_velvet >= 0.90);

        let mut high_clarity = AppearancePrefs {
            clarity_pct: 95,
            blur_pct: 20,
            ..Default::default()
        };
        let low_clarity = AppearancePrefs {
            clarity_pct: 30,
            blur_pct: 20,
            ..Default::default()
        };
        assert!(compute_glass_alpha(&high_clarity) < compute_glass_alpha(&low_clarity));

        high_clarity.font_scale_pct = 125;
        AstraTheme::apply_appearance(&high_clarity);
        assert!((f32::from(AstraTheme::scaled_px(16.0)) - 20.0).abs() < 0.01);

        // Verify Liquid Glass parameter mapping across all 5 zones, clarity 0/50/100, blur 0/50/100, and VelvetMatte.
        AstraTheme::apply_appearance(&crystal);
        let p_nav = AstraTheme::top_nav_glass_params();
        let p_hdr = AstraTheme::chat_header_glass_params();
        let p_cmp = AstraTheme::composer_glass_params();
        let p_side = AstraTheme::side_island_glass_params();
        let p_mod = AstraTheme::modal_glass_params();
        let p_canvas = AstraTheme::chat_canvas_glass_params();

        assert!(p_nav.blur_strength > 0.3);
        assert!(p_nav.refraction > p_cmp.refraction);
        assert!(p_cmp.refraction > p_side.refraction);
        assert!(p_side.refraction > p_hdr.refraction);
        assert!(p_hdr.refraction > p_mod.refraction);
        assert!(p_canvas.blur_strength > 0.2);
        assert!(p_canvas.refraction > 0.5);
        assert_eq!(p_canvas.cursor_glow_intensity, 0.0);
        assert!(p_canvas.ambient_glow_intensity > 0.0);
        assert!(p_canvas.rim_strength >= 0.90);
        assert!(p_nav.tint.a < p_cmp.tint.a);
        assert!(p_cmp.tint.a < p_side.tint.a);
        assert!(p_side.tint.a < p_hdr.tint.a);
        assert!(p_hdr.tint.a < p_mod.tint.a);
        assert_eq!(p_hdr.border_width, 0.0);
        assert!(p_mod.rim_strength >= 0.90);
        assert!((p_mod.cursor_glow_intensity - 1.0).abs() < 0.001);
        assert!((p_mod.ambient_glow_intensity - 1.0).abs() < 0.001);

        let max_cursor_canvas = AppearancePrefs {
            cursor_glow_pct: 200,
            clarity_pct: 60,
            blur_pct: 70,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&max_cursor_canvas);
        assert_eq!(
            AstraTheme::chat_canvas_glass_params().cursor_glow_intensity,
            0.0
        );
        assert!((AstraTheme::top_nav_glass_params().cursor_glow_intensity - 2.0).abs() < 0.001);
        assert!((AstraTheme::composer_glass_params().cursor_glow_intensity - 2.0).abs() < 0.001);
        assert!((AstraTheme::side_island_glass_params().cursor_glow_intensity - 2.0).abs() < 0.001);
        assert!((AstraTheme::modal_glass_params().cursor_glow_intensity - 2.0).abs() < 0.001);

        // Clarity 0% -> 50% -> 100% must drive wide, clean opacity deltas across every zone (including Modal).
        let c0 = AppearancePrefs {
            clarity_pct: 0,
            blur_pct: 50,
            ..Default::default()
        };
        let c50 = AppearancePrefs {
            clarity_pct: 50,
            blur_pct: 50,
            ..Default::default()
        };
        let c100 = AppearancePrefs {
            clarity_pct: 100,
            blur_pct: 50,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&c0);
        let mod_c0 = AstraTheme::modal_glass_params();
        let nav_c0 = AstraTheme::top_nav_glass_params();
        AstraTheme::apply_appearance(&c50);
        let mod_c50 = AstraTheme::modal_glass_params();
        let nav_c50 = AstraTheme::top_nav_glass_params();
        AstraTheme::apply_appearance(&c100);
        let mod_c100 = AstraTheme::modal_glass_params();
        let nav_c100 = AstraTheme::top_nav_glass_params();
        assert!(
            nav_c0.tint.a > 0.70 && nav_c50.tint.a > nav_c100.tint.a && nav_c100.tint.a <= 0.06
        );
        assert!(mod_c0.tint.a >= 0.88 && mod_c50.tint.a < mod_c0.tint.a && mod_c100.tint.a <= 0.26);

        // Blur 0% -> 50% -> 100% must drive proportional blur/refraction WITHOUT turning 0% opaque matte.
        let b0 = AppearancePrefs {
            clarity_pct: 90,
            blur_pct: 0,
            ..Default::default()
        };
        let b50 = AppearancePrefs {
            clarity_pct: 90,
            blur_pct: 50,
            ..Default::default()
        };
        let b100 = AppearancePrefs {
            clarity_pct: 90,
            blur_pct: 100,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&b0);
        let mod_b0 = AstraTheme::modal_glass_params();
        let nav_b0 = AstraTheme::top_nav_glass_params();
        AstraTheme::apply_appearance(&b50);
        let mod_b50 = AstraTheme::modal_glass_params();
        let nav_b50 = AstraTheme::top_nav_glass_params();
        AstraTheme::apply_appearance(&b100);
        let mod_b100 = AstraTheme::modal_glass_params();
        let nav_b100 = AstraTheme::top_nav_glass_params();

        assert_eq!(nav_b0.blur_strength, 0.0);
        assert_eq!(nav_b0.refraction, 0.0);
        assert_eq!(mod_b0.blur_strength, 0.0);
        assert!(nav_b0.tint.a < 0.20 && mod_b0.tint.a < 0.35);
        assert!(mod_b50.blur_strength > 0.45 && mod_b50.blur_strength < 0.55);
        assert!(mod_b100.blur_strength >= 0.99);
        assert!(nav_b100.refraction > nav_b50.refraction && nav_b50.refraction > 0.0);

        let custom_glow = AppearancePrefs {
            cursor_glow_pct: 170,
            ambient_glow_pct: 40,
            cursor_glow_color: crate::ui::prefs::GlowColorPreset::Cyan,
            ambient_glow_color: crate::ui::prefs::GlowColorPreset::Custom,
            ambient_glow_custom_hex: Some("#FF8800".into()),
            ..Default::default()
        };
        AstraTheme::apply_appearance(&custom_glow);
        let p_custom = AstraTheme::modal_glass_params();
        assert!((p_custom.cursor_glow_intensity - 1.7).abs() < 0.001);
        assert!((p_custom.ambient_glow_intensity - 0.4).abs() < 0.001);
        assert!((p_custom.cursor_glow_color[0] - (0x22 as f32 / 255.0)).abs() < 0.01);
        assert!((p_custom.cursor_glow_color[2] - (0xee as f32 / 255.0)).abs() < 0.01);
        assert!((p_custom.ambient_glow_color[0] - 1.0).abs() < 0.01);
        assert!((p_custom.ambient_glow_color[1] - (0x88 as f32 / 255.0)).abs() < 0.01);
        assert!(p_custom.ambient_glow_color[2] < 0.01);

        let zero_glow = AppearancePrefs {
            cursor_glow_pct: 0,
            ambient_glow_pct: 0,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&zero_glow);
        let p_zero_glow = AstraTheme::top_nav_glass_params();
        assert_eq!(p_zero_glow.cursor_glow_intensity, 0.0);
        assert_eq!(p_zero_glow.ambient_glow_intensity, 0.0);
        assert_eq!(AstraTheme::glass_contour().a, 0.0);

        AstraTheme::apply_appearance(&velvet);
        for p_velvet in [
            AstraTheme::top_nav_glass_params(),
            AstraTheme::chat_header_glass_params(),
            AstraTheme::composer_glass_params(),
            AstraTheme::side_island_glass_params(),
            AstraTheme::modal_glass_params(),
        ] {
            assert_eq!(p_velvet.blur_strength, 0.0);
            assert_eq!(p_velvet.refraction, 0.0);
            assert_eq!(p_velvet.dispersion, 0.0);
            assert!(p_velvet.tint.a >= 0.96);
        }

        let zero_blur = AppearancePrefs {
            clarity_pct: 90,
            blur_pct: 0,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&zero_blur);
        for p_zb in [
            AstraTheme::top_nav_glass_params(),
            AstraTheme::chat_header_glass_params(),
            AstraTheme::composer_glass_params(),
            AstraTheme::side_island_glass_params(),
            AstraTheme::modal_glass_params(),
        ] {
            assert_eq!(p_zb.blur_strength, 0.0);
            assert_eq!(p_zb.refraction, 0.0);
            assert_eq!(p_zb.dispersion, 0.0);
            assert!(p_zb.tint.a < 0.35);
        }

        AstraTheme::apply_appearance(&AppearancePrefs::default());

        let toast_full = AstraTheme::toast_glass_params(0xef4444, 1.0);
        assert!(toast_full.tint.a >= 0.78);
        assert!(toast_full.rim_color.a > 0.4);
        assert!(toast_full.rim_strength > 0.5);

        let toast_faded = AstraTheme::toast_glass_params(0xef4444, 0.0);
        assert_eq!(toast_faded.tint.a, 0.0);
        assert_eq!(toast_faded.rim_color.a, 0.0);
        assert_eq!(toast_faded.blur_strength, 0.0);
        assert_eq!(toast_faded.refraction, 0.0);
        assert_eq!(toast_faded.dispersion, 0.0);
        assert_eq!(toast_faded.rim_strength, 0.0);
        assert_eq!(toast_faded.cursor_glow_intensity, 0.0);
        assert_eq!(toast_faded.ambient_glow_intensity, 0.0);

        AstraTheme::apply_appearance(&crystal);
        let c_card = AstraTheme::call_card_glass_params(0x7c3aed);
        let c_dock = AstraTheme::call_dock_glass_params(0x10b981);
        assert!(c_card.blur_strength > 0.3 && c_dock.blur_strength > 0.3);
        assert!(c_dock.refraction > c_card.refraction);
        assert_eq!(c_card.border_width, 1.15);
        assert_eq!(c_dock.border_width, 1.15);

        AstraTheme::apply_appearance(&velvet);
        for p_call_matte in [
            AstraTheme::call_card_glass_params(0x7c3aed),
            AstraTheme::call_dock_glass_params(0x10b981),
        ] {
            assert_eq!(p_call_matte.blur_strength, 0.0);
            assert_eq!(p_call_matte.refraction, 0.0);
            assert_eq!(p_call_matte.dispersion, 0.0);
            assert!(p_call_matte.tint.a >= 0.955);
        }

        AstraTheme::apply_appearance(&zero_blur);
        for p_call_zb in [
            AstraTheme::call_card_glass_params(0x7c3aed),
            AstraTheme::call_dock_glass_params(0x10b981),
        ] {
            assert_eq!(p_call_zb.blur_strength, 0.0);
            assert_eq!(p_call_zb.refraction, 0.0);
            assert_eq!(p_call_zb.dispersion, 0.0);
            assert!(p_call_zb.tint.a < 0.35);
        }

        AstraTheme::apply_appearance(&AppearancePrefs::default());
    }

    #[test]
    fn multi_island_liquid_glass_coalesces_batches_and_segments_modals() {
        use gpui::{
            Background, Bounds, ContentMask, Corners, D3D11PrimitiveBatch, Edges, Hsla,
            LiquidGlassQuad, Quad, ScaledPixels, Scene, point, size,
        };

        let mut scene = Scene::default();
        let make_bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(w), ScaledPixels(h)),
        };
        let make_glass = |x: f32, y: f32, w: f32, h: f32| {
            let b = make_bounds(x, y, w, h);
            LiquidGlassQuad {
                order: 0,
                pad: 0,
                bounds: b,
                content_mask: ContentMask { bounds: b },
                ..Default::default()
            }
        };
        let make_quad = |x: f32, y: f32, w: f32, h: f32| {
            let b = make_bounds(x, y, w, h);
            Quad {
                order: 0,
                border_style: Default::default(),
                bounds: b,
                content_mask: ContentMask { bounds: b },
                corner_radii: Corners::default(),
                background: Background::default(),
                border_color: Hsla::default(),
                border_widths: Edges::default(),
            }
        };

        // Shared full-window wallpaper quad behind 5 disjoint islands:
        // Sidebar, TopNavBar, ChatHeader, Composer, and MembersList.
        scene.insert_primitive(make_quad(0.0, 0.0, 1200.0, 800.0));
        scene.insert_primitive(make_glass(10.0, 10.0, 260.0, 780.0));
        scene.insert_primitive(make_glass(290.0, 10.0, 680.0, 44.0));
        scene.insert_primitive(make_glass(290.0, 64.0, 680.0, 48.0));
        scene.insert_primitive(make_glass(290.0, 730.0, 680.0, 56.0));
        scene.insert_primitive(make_glass(980.0, 10.0, 210.0, 780.0));
        // Foreground button inside TopNavBar.
        scene.insert_primitive(make_quad(310.0, 18.0, 90.0, 28.0));
        // Overlapping modal glass card + inner form quad in a higher batch.
        scene.insert_primitive(make_glass(220.0, 90.0, 760.0, 620.0));
        scene.insert_primitive(make_quad(250.0, 140.0, 700.0, 40.0));
        scene.finish();

        let batches: Vec<String> = scene
            .d3d11_batches()
            .map(|b| match b {
                D3D11PrimitiveBatch::Shadows(r) => format!("shadows ({})", r.len()),
                D3D11PrimitiveBatch::Quads(r) => format!("quads ({})", r.len()),
                D3D11PrimitiveBatch::Wallpapers(r) => format!("wallpapers ({})", r.len()),
                D3D11PrimitiveBatch::LiquidGlass(r) => format!("liquid glass ({})", r.len()),
                D3D11PrimitiveBatch::Paths(r) => format!("paths ({})", r.len()),
                D3D11PrimitiveBatch::Underlines(r) => format!("underlines ({})", r.len()),
                D3D11PrimitiveBatch::MonochromeSprites { range, .. } => {
                    format!("mono ({})", range.len())
                }
                D3D11PrimitiveBatch::SubpixelSprites { range, .. } => {
                    format!("subpixel ({})", range.len())
                }
                D3D11PrimitiveBatch::PolychromeSprites { range, .. } => {
                    format!("poly ({})", range.len())
                }
                D3D11PrimitiveBatch::Surfaces(r) => format!("surfaces ({})", r.len()),
                D3D11PrimitiveBatch::NativeViews(r) => format!("native ({})", r.len()),
            })
            .collect();
        assert_eq!(
            batches,
            [
                "quads (1)",
                "liquid glass (5)",
                "quads (1)",
                "liquid glass (1)",
                "quads (1)",
            ]
        );

        // Verify procedural D3D11 WallpaperQuad renders strictly before overlapping LiquidGlass islands.
        let mut wp_scene = Scene::default();
        let stage_b = make_bounds(0.0, 0.0, 1200.0, 800.0);
        let center_b = make_bounds(280.0, 10.0, 700.0, 780.0);
        wp_scene.insert_primitive(make_quad(0.0, 0.0, 1200.0, 800.0));
        wp_scene.insert_primitive(gpui::WallpaperQuad {
            order: 0,
            preset_id: 1,
            bounds: stage_b,
            content_mask: ContentMask { bounds: stage_b },
            ..Default::default()
        });
        wp_scene.insert_primitive(make_quad(280.0, 10.0, 700.0, 780.0));
        wp_scene.insert_primitive(gpui::WallpaperQuad {
            order: 0,
            preset_id: 1,
            bounds: center_b,
            content_mask: ContentMask { bounds: center_b },
            ..Default::default()
        });
        wp_scene.insert_primitive(make_glass(290.0, 18.0, 680.0, 44.0));
        wp_scene.finish();
        let wp_batches: Vec<String> = wp_scene.d3d11_batches().map(|b| b.label()).collect();
        assert_eq!(
            wp_batches,
            [
                "quads (1)",
                "wallpapers (1)",
                "quads (1)",
                "wallpapers (1)",
                "liquid glass (1)",
            ]
        );

        // Verify outer Glass canvas coalesces with Sidebar/MembersList and segments inner floating glass islands.
        let mut glass_canvas_scene = Scene::default();
        let stage_b = make_bounds(0.0, 0.0, 1200.0, 800.0);
        glass_canvas_scene.insert_primitive(gpui::WallpaperQuad {
            order: 0,
            preset_id: 1,
            bounds: stage_b,
            content_mask: ContentMask { bounds: stage_b },
            ..Default::default()
        });
        glass_canvas_scene.insert_primitive(make_glass(10.0, 10.0, 260.0, 780.0));
        glass_canvas_scene.insert_primitive(make_glass(280.0, 10.0, 690.0, 780.0));
        glass_canvas_scene.insert_primitive(make_glass(980.0, 10.0, 210.0, 780.0));
        glass_canvas_scene.insert_primitive(make_glass(292.0, 18.0, 666.0, 44.0));
        glass_canvas_scene.insert_primitive(make_glass(292.0, 720.0, 666.0, 56.0));
        glass_canvas_scene.finish();
        let gc_batches: Vec<String> = glass_canvas_scene
            .d3d11_batches()
            .map(|b| b.label())
            .collect();
        assert_eq!(
            gc_batches,
            ["wallpapers (1)", "liquid glass (3)", "liquid glass (2)"]
        );
    }
}
