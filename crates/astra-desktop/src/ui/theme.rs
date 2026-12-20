use std::sync::OnceLock;

use gpui::{
    Background, BoxShadow, Pixels, Rgba, linear_color_stop, linear_gradient, px, rgb, rgba,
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

pub(crate) fn compute_glass_alpha(prefs: &AppearancePrefs) -> f32 {
    let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
    if prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte {
        let clarity_adj = (100.0 - f32::from(prefs.clarity_pct.clamp(25, 95))) * 0.0004;
        return (0.96 + clarity_adj + blur_f * 0.02).clamp(0.95, 0.99);
    }
    let c = f32::from(prefs.clarity_pct.clamp(25, 95)) / 100.0;
    let raw = 0.14 + 0.78 * (1.0 - c).powf(1.25);
    let blur_frost = blur_f * 0.09;
    match prefs.glass_preset {
        GlassPresetId::CrystalClear => (raw * 0.68 + blur_frost).clamp(0.18, 0.88),
        GlassPresetId::ArcticIce => (raw * 0.78 + blur_frost).clamp(0.24, 0.90),
        GlassPresetId::AstraSignature => (raw * 0.92 + blur_frost).clamp(0.28, 0.92),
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
                ChatWallpaperId::Aurora => 0x041312,
                ChatWallpaperId::Nebula => 0x090414,
                ChatWallpaperId::CyberGrid => 0x030c18,
                ChatWallpaperId::Stars => 0x04030c,
                ChatWallpaperId::None => 0x020204,
            };
            return linear_gradient(
                180.0,
                linear_color_stop(rgb(0x000000), 0.0),
                linear_color_stop(rgb(bottom), 1.0),
            );
        }
        let (top_hex, bottom_hex) = match prefs.chat_wallpaper {
            ChatWallpaperId::None => match prefs.glass_preset {
                GlassPresetId::ArcticIce => (0x040a14, 0x0a1c30),
                GlassPresetId::CrystalClear => (0x060711, 0x13172b),
                GlassPresetId::VelvetMatte => (0x040307, 0x080611),
                GlassPresetId::AstraSignature => (
                    0x040308,
                    lerp_u32(0x0b0718, prefs.accent.gradient_end_u32(), 0.22),
                ),
            },
            ChatWallpaperId::Stars => (0x02020a, 0x120a2e),
            ChatWallpaperId::CyberGrid => {
                (0x030712, lerp_u32(0x0b1636, prefs.accent.hex_u32(), 0.22))
            }
            ChatWallpaperId::Nebula => (0x090414, 0x220c3f),
            ChatWallpaperId::Aurora => (0x031317, 0x0f2537),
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
            (base + 0.14).clamp(0.84, 0.93)
        };
        let alpha_bot = (alpha_top + 0.04).min(0.97);
        linear_gradient(
            180.0,
            linear_color_stop(rgba_u32_alpha(top_hex, alpha_top), 0.0),
            linear_color_stop(rgba_u32_alpha(bot_hex, alpha_bot), 1.0),
        )
    }

    pub fn glass_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        rgba_u32_alpha(rim_hex, rim_alpha)
    }

    pub fn glass_center_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        rgba_u32_alpha(rim_hex, (rim_alpha * 0.72).clamp(0.10, 0.45))
    }

    pub fn glass_bar_contour() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, rim_hex, rim_alpha, _) = surface_palette(&prefs);
        rgba_u32_alpha(rim_hex, (rim_alpha + 0.04).clamp(0.14, 0.56))
    }

    pub fn glass_catchlight() -> Rgba {
        let prefs = appearance_lock().read();
        let (_, _, _, _, catch_hex) = surface_palette(&prefs);
        let blur_f = f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0;
        rgba_u32_alpha(catch_hex, 0.20 + blur_f * 0.22)
    }

    pub fn modal_backdrop() -> Rgba {
        let prefs = appearance_lock().read();
        if prefs.amoled_black {
            rgba(0x0000006e)
        } else {
            rgba(0x0000004d)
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
        let catch_alpha = match prefs.glass_preset {
            GlassPresetId::CrystalClear => 0.28 + blur_f * 0.20,
            GlassPresetId::ArcticIce => 0.24 + blur_f * 0.20,
            _ => 0.14 + blur_f * 0.16,
        };
        vec![
            BoxShadow::new(
                px(0.0),
                px(1.5),
                rgba_u32_alpha(catch_hex, catch_alpha).into(),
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
        vec![
            BoxShadow::new(
                px(0.0),
                px(0.0),
                rgba_u32_alpha(prefs.accent.hover_u32(), 0.65).into(),
            )
            .blur_radius(px(16.0)),
        ]
    }

    pub fn top_nav_tab_glow() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        vec![
            BoxShadow::new(
                px(0.0),
                px(0.0),
                rgba_u32_alpha(prefs.accent.hover_u32(), 0.42).into(),
            )
            .blur_radius(px(8.0))
            .spread_radius(px(-1.0)),
        ]
    }

    pub fn active_channel_glow() -> Vec<BoxShadow> {
        let prefs = appearance_lock().read();
        vec![
            BoxShadow::new(
                px(0.0),
                px(0.0),
                rgba_u32_alpha(prefs.accent.hover_u32(), 0.28).into(),
            )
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

    pub fn top_nav_glass_params() -> gpui::LiquidGlassParams {
        let prefs = appearance_lock().read();
        let is_matte = prefs.matte_mode || prefs.glass_preset == GlassPresetId::VelvetMatte;
        let clarity = (f32::from(prefs.clarity_pct.clamp(10, 100)) / 100.0).clamp(0.0, 1.0);
        let blur_f = (f32::from(prefs.blur_pct.clamp(0, 100)) / 100.0).clamp(0.0, 1.0);
        let blur_strength = if is_matte || prefs.blur_pct == 0 {
            0.0
        } else if prefs.glass_preset == GlassPresetId::CrystalClear {
            (blur_f * 1.15).clamp(0.0, 1.0)
        } else {
            blur_f
        };

        let tint_hex = if prefs.amoled_black {
            if is_matte { 0x08070d } else { 0x06050a }
        } else if is_matte {
            0x181328
        } else {
            match prefs.glass_preset {
                GlassPresetId::ArcticIce => 0x0f172a,
                GlassPresetId::CrystalClear => 0x0b0817,
                GlassPresetId::AstraSignature | GlassPresetId::VelvetMatte => 0x110c21,
            }
        };

        let tint_alpha = if is_matte {
            (0.965 + (1.0 - clarity) * 0.03).clamp(0.96, 0.995)
        } else {
            let base = match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.06 + (1.0 - clarity) * 0.34,
                GlassPresetId::ArcticIce => 0.14 + (1.0 - clarity) * 0.44,
                _ => 0.12 + (1.0 - clarity) * 0.46,
            };
            if prefs.amoled_black {
                (base + 0.18).clamp(0.18, 0.82)
            } else {
                base.clamp(0.06, 0.72)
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
            0.22
        } else {
            match prefs.glass_preset {
                GlassPresetId::CrystalClear => 0.60,
                GlassPresetId::ArcticIce => 0.50,
                _ => 0.44,
            }
        };

        let (refraction, dispersion, rim_strength) = if is_matte {
            (0.0, 0.0, 0.25)
        } else {
            let r_base = match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.75,
                GlassPresetId::ArcticIce => 1.25,
                _ => 1.45,
            };
            let d_base = match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.35,
                GlassPresetId::ArcticIce => 0.85,
                _ => 1.05,
            };
            let rim_s = match prefs.glass_preset {
                GlassPresetId::CrystalClear => 1.30,
                GlassPresetId::ArcticIce => 1.10,
                _ => 1.05,
            };
            (r_base * (0.55 + clarity * 0.55), d_base, rim_s)
        };

        gpui::LiquidGlassParams {
            tint: rgba_u32_alpha(tint_hex, tint_alpha).into(),
            rim_color: rgba_u32_alpha(rim_hex, rim_alpha).into(),
            border_width: 1.15,
            clarity,
            blur_strength,
            refraction,
            dispersion,
            rim_strength,
            lights: [gpui::LiquidGlassLight::default(); gpui::MAX_LIQUID_GLASS_LIGHTS],
            light_count: 0,
        }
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

        // Verify Liquid Glass parameter mapping across presets and zero-blur matte mode.
        AstraTheme::apply_appearance(&crystal);
        let p_crystal = AstraTheme::top_nav_glass_params();
        assert!(p_crystal.blur_strength > 0.3);
        assert!(p_crystal.refraction > 1.0);
        assert!(p_crystal.tint.a < 0.25);

        AstraTheme::apply_appearance(&velvet);
        let p_velvet = AstraTheme::top_nav_glass_params();
        assert_eq!(p_velvet.blur_strength, 0.0);
        assert_eq!(p_velvet.refraction, 0.0);
        assert!(p_velvet.tint.a >= 0.95);

        let zero_blur = AppearancePrefs {
            blur_pct: 0,
            ..Default::default()
        };
        AstraTheme::apply_appearance(&zero_blur);
        assert_eq!(AstraTheme::top_nav_glass_params().blur_strength, 0.0);

        AstraTheme::apply_appearance(&AppearancePrefs::default());
    }
}
