use gpui::{AnyElement, Corners, canvas, div, prelude::*, px};

use crate::ui::prefs::{AppearancePrefs, ChatCanvasMode};

fn rgb_u32_to_f32(hex: u32) -> [f32; 3] {
    [
        ((hex >> 16) & 0xff) as f32 / 255.0,
        ((hex >> 8) & 0xff) as f32 / 255.0,
        (hex & 0xff) as f32 / 255.0,
    ]
}

/// Converts [`AppearancePrefs`] into GPU shader parameters for [`gpui::Window::paint_wallpaper`].
pub fn wallpaper_params_from_prefs(
    prefs: &AppearancePrefs,
    open_stage: bool,
    anim_phase_secs: f32,
) -> gpui::WallpaperParams {
    let animated = prefs.wallpaper_animated
        && prefs.wallpaper_speed_pct > 0
        && prefs.chat_wallpaper.is_animated_capable();
    let blur_soften = if open_stage || prefs.chat_canvas_mode == ChatCanvasMode::Backdrop {
        1.0
    } else {
        1.0 - (f32::from(prefs.blur_pct.saturating_sub(35)) / 65.0) * 0.12
    };
    gpui::WallpaperParams {
        preset_id: prefs.chat_wallpaper.shader_preset_id(),
        accent_rgb: rgb_u32_to_f32(prefs.resolved_wallpaper_rgb()),
        brightness: prefs.wallpaper_brightness(),
        time_secs: anim_phase_secs.max(0.0),
        speed: prefs.wallpaper_speed(),
        amoled_black: prefs.amoled_black,
        open_stage,
        animated,
        blur_soften,
    }
}

/// Renders procedural D3D11 shader wallpapers clipped cleanly to `r = 22px` for the center island.
pub fn render_wallpaper_layer(
    prefs: &AppearancePrefs,
    open_stage: bool,
    anim_phase_secs: f32,
) -> AnyElement {
    let params = wallpaper_params_from_prefs(prefs, open_stage, anim_phase_secs);
    let corner_radii = if open_stage {
        Corners::all(px(0.0))
    } else {
        Corners::all(px(22.0))
    };

    div()
        .absolute()
        .inset_0()
        .when(!open_stage, |el| el.rounded(px(22.0)))
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    if w <= 2.0 || h <= 2.0 {
                        return;
                    }
                    window.paint_wallpaper(bounds, corner_radii, params);
                },
            )
            .size_full(),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::wallpaper_params_from_prefs;
    use crate::ui::prefs::{
        AccentColorId, AppearancePrefs, ChatCanvasMode, ChatWallpaperId, GlowColorPreset,
    };

    #[test]
    fn gpu_wallpaper_params_cover_all_six_presets_and_controls() {
        let presets = [
            (ChatWallpaperId::Obsidian, 0u32),
            (ChatWallpaperId::GraphiteSmoke, 1),
            (ChatWallpaperId::AuroraNoir, 2),
            (ChatWallpaperId::LiquidObsidian, 3),
            (ChatWallpaperId::DeepSpace, 4),
            (ChatWallpaperId::TacticalGrid, 5),
        ];

        for (wp, expected_id) in presets {
            let prefs = AppearancePrefs {
                chat_wallpaper: wp,
                wallpaper_brightness_pct: 165,
                wallpaper_speed_pct: 140,
                wallpaper_color: GlowColorPreset::Cyan,
                ..Default::default()
            };
            let params = wallpaper_params_from_prefs(&prefs, false, 12.5);
            assert_eq!(params.preset_id, expected_id);
            assert!((params.brightness - 1.65).abs() < 0.001);
            assert!((params.speed - 1.40).abs() < 0.001);
            assert!((params.time_secs - 12.5).abs() < 0.001);
            assert_eq!(params.animated, wp != ChatWallpaperId::Obsidian);
            assert!(params.accent_rgb[2] > 0.9);
            assert!(!params.open_stage);
        }

        // Speed 0% pauses animation cleanly while keeping current phase time intact.
        let paused = AppearancePrefs {
            accent: AccentColorId::Rose,
            chat_wallpaper: ChatWallpaperId::GraphiteSmoke,
            wallpaper_speed_pct: 0,
            wallpaper_color: GlowColorPreset::Auto,
            amoled_black: true,
            ..Default::default()
        };
        let paused_params = wallpaper_params_from_prefs(&paused, true, 42.25);
        assert!(!paused_params.animated);
        assert_eq!(paused_params.speed, 0.0);
        assert!((paused_params.time_secs - 42.25).abs() < 0.001);
        assert!(paused_params.amoled_black);
        assert!(paused_params.open_stage);
        assert!(paused_params.accent_rgb[0] > 0.85);

        let backdrop_high_blur = AppearancePrefs {
            chat_wallpaper: ChatWallpaperId::GraphiteSmoke,
            chat_canvas_mode: ChatCanvasMode::Backdrop,
            blur_pct: 90,
            ..Default::default()
        };
        let backdrop_params = wallpaper_params_from_prefs(&backdrop_high_blur, false, 3.0);
        assert!((backdrop_params.blur_soften - 1.0).abs() < 0.0001);

        let glass_high_blur = AppearancePrefs {
            chat_canvas_mode: ChatCanvasMode::Glass,
            ..backdrop_high_blur
        };
        let glass_params = wallpaper_params_from_prefs(&glass_high_blur, false, 3.0);
        assert!(glass_params.blur_soften < 1.0);
    }
}
