use gpui::{AnyElement, Bounds, Rgba, canvas, div, fill, point, prelude::*, px, rgb, size};

use crate::ui::prefs::{AppearancePrefs, ChatWallpaperId};

fn rgba_hex(hex_rgb: u32, alpha: f32) -> Rgba {
    let base = rgb(hex_rgb);
    Rgba {
        r: base.r,
        g: base.g,
        b: base.b,
        a: alpha.clamp(0.0, 1.0),
    }
}

fn paint_soft_disc(
    window: &mut gpui::Window,
    cx_pos: f32,
    cy_pos: f32,
    radius: f32,
    hex_rgb: u32,
    peak_alpha: f32,
    rings: usize,
) {
    let rings = rings.max(1);
    for step in 0..rings {
        let frac = 1.0 - (step as f32 / rings as f32);
        let r = radius * frac;
        let alpha = (peak_alpha / rings as f32) * (0.45 + 0.75 * (1.0 - frac));
        window.paint_quad(
            fill(
                Bounds::new(
                    point(px(cx_pos - r), px(cy_pos - r)),
                    size(px(r * 2.0), px(r * 2.0)),
                ),
                rgba_hex(hex_rgb, alpha),
            )
            .corner_radii(px(r)),
        );
    }
}

/// Renders procedural D3D11 window & chat canvas wallpapers matching `design-ref` presets.
pub fn render_wallpaper_layer(prefs: &AppearancePrefs, open_stage: bool) -> AnyElement {
    let wallpaper = prefs.chat_wallpaper;
    let amoled = prefs.amoled_black;
    let accent_hex = prefs.accent.hex_u32();
    let accent_light = prefs.accent.light_u32();
    let accent_end = prefs.accent.gradient_end_u32();
    let blur_pct = prefs.blur_pct;

    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let ox = f32::from(bounds.origin.x);
                    let oy = f32::from(bounds.origin.y);
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    if w <= 2.0 || h <= 2.0 {
                        return;
                    }

                    let stage_boost = if open_stage { 1.0 } else { 0.85 };
                    let blur_soften = if open_stage {
                        1.0
                    } else {
                        1.0 - (f32::from(blur_pct.saturating_sub(25)) / 75.0) * 0.25
                    };

                    match wallpaper {
                        ChatWallpaperId::None => {
                            if !amoled {
                                let base_glow = if open_stage { 0.22 } else { 0.11 };
                                paint_soft_disc(
                                    window,
                                    ox + w * 0.18,
                                    oy + h * 0.22,
                                    w.min(h) * 0.50,
                                    accent_hex,
                                    base_glow,
                                    8,
                                );
                                paint_soft_disc(
                                    window,
                                    ox + w * 0.84,
                                    oy + h * 0.78,
                                    w.min(h) * 0.45,
                                    accent_light,
                                    base_glow * 0.75,
                                    7,
                                );
                            }
                        }
                        ChatWallpaperId::Stars => {
                            // Deterministic tiled starfield matching `design-ref` Starfield backdrop.
                            paint_soft_disc(
                                window,
                                ox + w * 0.50,
                                oy + h * 0.42,
                                w.max(h) * 0.48,
                                accent_end,
                                0.14 * stage_boost,
                                7,
                            );

                            const STAR_LAYOUT: &[(f32, f32, f32, u32, f32)] = &[
                                (0.14, 0.18, 2.2, 0xffffff, 0.90),
                                (0.42, 0.36, 1.8, 0xc4b5fd, 0.85),
                                (0.78, 0.22, 2.6, 0x7dd3fc, 0.90),
                                (0.66, 0.74, 1.7, 0xffffff, 0.80),
                                (0.26, 0.82, 2.4, 0xa78bfa, 0.88),
                                (0.88, 0.62, 1.5, 0xffffff, 0.76),
                                (0.08, 0.54, 2.0, 0x7dd3fc, 0.72),
                                (0.52, 0.12, 1.6, 0xffffff, 0.78),
                                (0.92, 0.88, 2.2, 0xc4b5fd, 0.82),
                                (0.33, 0.60, 1.4, 0xffffff, 0.68),
                                (0.71, 0.45, 2.8, 0xffffff, 0.94),
                                (0.19, 0.39, 1.5, 0x93c5fd, 0.75),
                            ];

                            let tile = 220.0_f32;
                            let cols = ((w / tile).ceil() as usize).min(24);
                            let rows = ((h / tile).ceil() as usize).min(16);
                            for row in 0..rows {
                                for col in 0..cols {
                                    let tx = ox + col as f32 * tile;
                                    let ty = oy + row as f32 * tile;
                                    for &(sx, sy, rad, color, alpha) in STAR_LAYOUT {
                                        let cx_pos = tx + sx * tile;
                                        let cy_pos = ty + sy * tile;
                                        if cx_pos > ox + w + 4.0 || cy_pos > oy + h + 4.0 {
                                            continue;
                                        }
                                        let eff_a = (alpha * 0.75 * stage_boost * blur_soften)
                                            .clamp(0.08, 0.95);
                                        if rad >= 2.2 {
                                            window.paint_quad(
                                                fill(
                                                    Bounds::new(
                                                        point(
                                                            px(cx_pos - rad * 2.6),
                                                            px(cy_pos - rad * 2.6),
                                                        ),
                                                        size(px(rad * 5.2), px(rad * 5.2)),
                                                    ),
                                                    rgba_hex(color, eff_a * 0.20),
                                                )
                                                .corner_radii(px(rad * 2.6)),
                                            );
                                        }
                                        window.paint_quad(
                                            fill(
                                                Bounds::new(
                                                    point(px(cx_pos - rad), px(cy_pos - rad)),
                                                    size(px(rad * 2.0), px(rad * 2.0)),
                                                ),
                                                rgba_hex(color, eff_a),
                                            )
                                            .corner_radii(px(rad)),
                                        );
                                    }
                                }
                            }
                        }
                        ChatWallpaperId::CyberGrid => {
                            let step = 38.0_f32;
                            let line_alpha = 0.22 * stage_boost * blur_soften;
                            let cols = ((w / step).ceil() as usize).min(120);
                            let rows = ((h / step).ceil() as usize).min(80);

                            for col in 0..=cols {
                                let x = ox + col as f32 * step;
                                window.paint_quad(fill(
                                    Bounds::new(point(px(x), px(oy)), size(px(1.0), px(h))),
                                    rgba_hex(accent_light, line_alpha),
                                ));
                            }
                            for row in 0..=rows {
                                let y = oy + row as f32 * step;
                                window.paint_quad(fill(
                                    Bounds::new(point(px(ox), px(y)), size(px(w), px(1.0))),
                                    rgba_hex(accent_light, line_alpha),
                                ));
                            }

                            for row in (0..=rows).step_by(3) {
                                for col in (0..=cols).step_by(3) {
                                    let x = ox + col as f32 * step;
                                    let y = oy + row as f32 * step;
                                    window.paint_quad(
                                        fill(
                                            Bounds::new(
                                                point(px(x - 1.5), px(y - 1.5)),
                                                size(px(3.0), px(3.0)),
                                            ),
                                            rgba_hex(accent_light, line_alpha * 1.9),
                                        )
                                        .corner_radii(px(1.5)),
                                    );
                                }
                            }

                            // Horizon glow near lower half
                            paint_soft_disc(
                                window,
                                ox + w * 0.50,
                                oy + h * 0.88,
                                w * 0.55,
                                accent_hex,
                                0.26 * stage_boost,
                                7,
                            );
                        }
                        ChatWallpaperId::Nebula => {
                            let strength = 0.42 * stage_boost * blur_soften;
                            let scale = w.max(h);
                            paint_soft_disc(
                                window,
                                ox + w * 0.22,
                                oy + h * 0.28,
                                scale * 0.36,
                                accent_hex,
                                strength,
                                10,
                            );
                            paint_soft_disc(
                                window,
                                ox + w * 0.78,
                                oy + h * 0.72,
                                scale * 0.38,
                                0x38bdf8,
                                strength * 0.85,
                                10,
                            );
                            paint_soft_disc(
                                window,
                                ox + w * 0.54,
                                oy + h * 0.46,
                                scale * 0.32,
                                0xec4899,
                                strength * 0.70,
                                9,
                            );
                        }
                        ChatWallpaperId::Aurora => {
                            let bands = 22usize;
                            let alpha = 0.26 * stage_boost * blur_soften;
                            for i in 0..bands {
                                let t = i as f32 / (bands as f32 - 1.0);
                                let bx = ox + w * (-0.10 + t * 0.85);
                                let by = oy + h * (0.04 + (t * std::f32::consts::PI).sin() * 0.16);
                                let bw = w * 0.34;
                                let bh = h * (0.58 - (t - 0.5).abs() * 0.24);
                                let color = if i < bands / 3 {
                                    0x10b981
                                } else if i < (bands * 2) / 3 {
                                    accent_hex
                                } else {
                                    0x0ea5e9
                                };
                                window.paint_quad(
                                    fill(
                                        Bounds::new(point(px(bx), px(by)), size(px(bw), px(bh))),
                                        rgba_hex(color, alpha / 3.2),
                                    )
                                    .corner_radii(px(bw * 0.45)),
                                );
                            }
                        }
                    }

                    // Frost veil modulated by Blur% when drawing inside center chat backdrop.
                    if !open_stage && blur_pct > 25 && wallpaper != ChatWallpaperId::None {
                        let veil_a = (f32::from(blur_pct - 25) / 75.0) * 0.16;
                        window.paint_quad(fill(bounds, rgba_hex(0x060410, veil_a)));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}
