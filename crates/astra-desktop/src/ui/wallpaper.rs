use gpui::{
    AnyElement, Bounds, Rgba, canvas, div, fill, linear_color_stop, linear_gradient, point,
    prelude::*, px, rgb, size,
};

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

/// Computes the perpendicular inset needed at `dist_from_edge` pixels from a rounded-rect side
/// so a line or span stays strictly inside a circular corner of radius `corner_r`.
fn corner_inset(dist_from_edge: f32, corner_r: f32) -> f32 {
    if corner_r <= 0.0 || dist_from_edge >= corner_r {
        return 0.0;
    }
    let dy = (corner_r - dist_from_edge.max(0.0)).clamp(0.0, corner_r);
    (corner_r - (corner_r * corner_r - dy * dy).max(0.0).sqrt()).max(0.0)
}

/// Returns true iff `(x, y)` lies at least `margin` pixels inside the rounded rectangle `[ox..ox+w, oy..oy+h]`
/// with corner radius `corner_r`.
#[allow(clippy::too_many_arguments)]
fn inside_rounded_rect(
    x: f32,
    y: f32,
    ox: f32,
    oy: f32,
    w: f32,
    h: f32,
    corner_r: f32,
    margin: f32,
) -> bool {
    if w <= 0.0 || h <= 0.0 {
        return false;
    }
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    let rr = corner_r.max(0.0).min(half_w).min(half_h);
    let qx = (x - (ox + half_w)).abs() - (half_w - rr);
    let qy = (y - (oy + half_h)).abs() - (half_h - rr);
    let sdf = (qx.max(0.0).hypot(qy.max(0.0)) + qx.min(0.0).max(qy.min(0.0))) - rr;
    sdf <= -margin
}

/// Clamps a radial disc's radius so it never spills outside the 22px rounded corners of an inner island.
fn clamp_disc_radius_to_corners(
    cx_pos: f32,
    cy_pos: f32,
    desired_r: f32,
    bounds: Bounds<gpui::Pixels>,
    corner_r: f32,
) -> f32 {
    if corner_r <= 0.0 {
        return desired_r;
    }
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let inset_arc = corner_r * (1.0 - std::f32::consts::FRAC_1_SQRT_2) + 2.0;
    let corners = [
        (ox + inset_arc, oy + inset_arc),
        (ox + w - inset_arc, oy + inset_arc),
        (ox + inset_arc, oy + h - inset_arc),
        (ox + w - inset_arc, oy + h - inset_arc),
    ];
    let min_corner_dist = corners
        .iter()
        .map(|(kx, ky)| (cx_pos - *kx).hypot(cy_pos - *ky))
        .fold(f32::INFINITY, f32::min);
    desired_r.min(min_corner_dist.max(16.0))
}

#[allow(clippy::too_many_arguments)]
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
    let mut weights = Vec::with_capacity(rings);
    let mut weight_sum = 0.0_f32;
    for step in 0..rings {
        let u = (step as f32 + 0.5) / rings as f32;
        let gaussian = (-u * u * 2.2).exp();
        weights.push(gaussian);
        weight_sum += gaussian;
    }
    for (step, w) in weights.into_iter().enumerate() {
        let frac = 1.0 - (step as f32 / rings as f32);
        let r = radius * frac;
        let alpha = peak_alpha * (w / weight_sum.max(1e-5));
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
        .when(!open_stage, |el| el.rounded(px(22.0)))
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

                    let corner_r = if open_stage { 0.0_f32 } else { 22.0_f32 };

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
                                let c1x = ox + w * 0.18;
                                let c1y = oy + h * 0.22;
                                let r1 = clamp_disc_radius_to_corners(
                                    c1x,
                                    c1y,
                                    w.min(h) * 0.50,
                                    bounds,
                                    corner_r,
                                );
                                paint_soft_disc(window, c1x, c1y, r1, accent_hex, base_glow, 12);

                                let c2x = ox + w * 0.84;
                                let c2y = oy + h * 0.78;
                                let r2 = clamp_disc_radius_to_corners(
                                    c2x,
                                    c2y,
                                    w.min(h) * 0.45,
                                    bounds,
                                    corner_r,
                                );
                                paint_soft_disc(
                                    window,
                                    c2x,
                                    c2y,
                                    r2,
                                    accent_light,
                                    base_glow * 0.75,
                                    10,
                                );
                            }
                        }
                        ChatWallpaperId::Stars => {
                            // Deterministic tiled starfield matching `design-ref` Starfield backdrop.
                            let scx = ox + w * 0.50;
                            let scy = oy + h * 0.42;
                            let sr = clamp_disc_radius_to_corners(
                                scx,
                                scy,
                                w.max(h) * 0.48,
                                bounds,
                                corner_r,
                            );
                            paint_soft_disc(
                                window,
                                scx,
                                scy,
                                sr,
                                accent_end,
                                0.14 * stage_boost,
                                12,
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
                            let cols = ((w / tile).ceil() as isize).min(24);
                            let rows = ((h / tile).ceil() as isize).min(16);
                            for row in -1..=rows {
                                for col in -1..=cols {
                                    let tx = ox + col as f32 * tile;
                                    let ty = oy + row as f32 * tile;
                                    for &(sx, sy, rad, color, alpha) in STAR_LAYOUT {
                                        let cx_pos = tx + sx * tile;
                                        let cy_pos = ty + sy * tile;
                                        let halo_r = if rad >= 2.2 { rad * 2.6 } else { rad };
                                        if !inside_rounded_rect(
                                            cx_pos, cy_pos, ox, oy, w, h, corner_r, halo_r,
                                        ) {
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
                            let cols = ((w / step).ceil() as isize).min(120);
                            let rows = ((h / step).ceil() as isize).min(80);

                            for col in -1..=cols + 1 {
                                let x = ox + col as f32 * step;
                                let dx_left = x - ox;
                                let dx_right = (ox + w) - x;
                                if dx_left < 0.5 || dx_right < 0.5 {
                                    continue;
                                }
                                let inset_y = corner_inset(dx_left.min(dx_right), corner_r);
                                let line_h = (h - inset_y * 2.0).max(0.0);
                                if line_h <= 1.0 {
                                    continue;
                                }
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(px(x), px(oy + inset_y)),
                                        size(px(1.0), px(line_h)),
                                    ),
                                    rgba_hex(accent_light, line_alpha),
                                ));
                            }
                            for row in -1..=rows + 1 {
                                let y = oy + row as f32 * step;
                                let dy_top = y - oy;
                                let dy_bot = (oy + h) - y;
                                if dy_top < 0.5 || dy_bot < 0.5 {
                                    continue;
                                }
                                let inset_x = corner_inset(dy_top.min(dy_bot), corner_r);
                                let line_w = (w - inset_x * 2.0).max(0.0);
                                if line_w <= 1.0 {
                                    continue;
                                }
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(px(ox + inset_x), px(y)),
                                        size(px(line_w), px(1.0)),
                                    ),
                                    rgba_hex(accent_light, line_alpha),
                                ));
                            }

                            for row in (-1..=rows + 1).filter(|r| r.rem_euclid(3) == 0) {
                                for col in (-1..=cols + 1).filter(|c| c.rem_euclid(3) == 0) {
                                    let x = ox + col as f32 * step;
                                    let y = oy + row as f32 * step;
                                    if !inside_rounded_rect(x, y, ox, oy, w, h, corner_r, 2.0) {
                                        continue;
                                    }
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

                            // Horizon glow clipped strictly to Center Island corners via linear gradient
                            window.paint_quad(
                                fill(
                                    bounds,
                                    linear_gradient(
                                        180.0,
                                        linear_color_stop(rgba_hex(accent_hex, 0.0), 0.52),
                                        linear_color_stop(
                                            rgba_hex(accent_hex, 0.24 * stage_boost),
                                            1.0,
                                        ),
                                    ),
                                )
                                .corner_radii(px(corner_r)),
                            );
                        }
                        ChatWallpaperId::Nebula => {
                            let strength = 0.42 * stage_boost * blur_soften;
                            let scale = w.max(h);
                            for &(fx, fy, rf, col, mult, rings) in &[
                                (0.24_f32, 0.30_f32, 0.36_f32, accent_hex, 1.0_f32, 18usize),
                                (0.76, 0.70, 0.38, 0x38bdf8, 0.85, 18),
                                (0.54, 0.46, 0.32, 0xec4899, 0.70, 16),
                            ] {
                                let cx_pos = ox + w * fx;
                                let cy_pos = oy + h * fy;
                                let r = clamp_disc_radius_to_corners(
                                    cx_pos,
                                    cy_pos,
                                    scale * rf,
                                    bounds,
                                    corner_r,
                                );
                                paint_soft_disc(
                                    window,
                                    cx_pos,
                                    cy_pos,
                                    r,
                                    col,
                                    strength * mult,
                                    rings,
                                );
                            }
                        }
                        ChatWallpaperId::Aurora => {
                            let strength = 0.34 * stage_boost * blur_soften;
                            // Smooth GPU-interpolated aurora curtains clipped cleanly to `corner_r`.
                            for &(angle, c_hex, peak_a, stop_start, stop_end) in &[
                                (128.0, 0x10b981_u32, strength * 0.78, 0.0_f32, 0.78_f32),
                                (232.0, 0x0ea5e9, strength * 0.72, 0.0, 0.82),
                                (176.0, accent_hex, strength * 0.65, 0.0, 0.88),
                                (24.0, accent_end, strength * 0.44, 0.0, 0.70),
                            ] {
                                window.paint_quad(
                                    fill(
                                        bounds,
                                        linear_gradient(
                                            angle,
                                            linear_color_stop(rgba_hex(c_hex, peak_a), stop_start),
                                            linear_color_stop(rgba_hex(c_hex, 0.0), stop_end),
                                        ),
                                    )
                                    .corner_radii(px(corner_r)),
                                );
                            }

                            // Soft high-ring radial aurora pools with parallax & corner-safe clamping.
                            let scale = w.min(h);
                            for &(fx, fy, rf, col, mult) in &[
                                (0.28_f32, 0.24_f32, 0.34_f32, 0x10b981_u32, 0.58_f32),
                                (0.52, 0.36, 0.38, accent_hex, 0.54),
                                (0.74, 0.26, 0.34, 0x0ea5e9, 0.56),
                            ] {
                                let cx_pos = ox + w * fx;
                                let cy_pos = oy + h * fy;
                                let r = clamp_disc_radius_to_corners(
                                    cx_pos,
                                    cy_pos,
                                    scale * rf,
                                    bounds,
                                    corner_r,
                                );
                                paint_soft_disc(
                                    window,
                                    cx_pos,
                                    cy_pos,
                                    r,
                                    col,
                                    strength * mult,
                                    24,
                                );
                            }
                        }
                    }

                    // Frost veil modulated by Blur% when drawing inside center chat backdrop.
                    if !open_stage && blur_pct > 25 && wallpaper != ChatWallpaperId::None {
                        let veil_a = (f32::from(blur_pct - 25) / 75.0) * 0.16;
                        window.paint_quad(
                            fill(bounds, rgba_hex(0x060410, veil_a)).corner_radii(px(corner_r)),
                        );
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{corner_inset, inside_rounded_rect};

    #[test]
    fn cybergrid_corner_helpers_clip_rounded_island_corners() {
        let r = 22.0;
        assert!((corner_inset(0.0, r) - r).abs() < 0.01);
        assert!(corner_inset(2.0, r) > 12.0);
        assert_eq!(corner_inset(r, r), 0.0);

        // Top-left and top-right corners (outside the r=22 circular arc) must be excluded.
        assert!(!inside_rounded_rect(
            102.0, 102.0, 100.0, 100.0, 600.0, 500.0, r, 1.5
        ));
        assert!(!inside_rounded_rect(
            698.0, 102.0, 100.0, 100.0, 600.0, 500.0, r, 1.5
        ));
        // Interior point well inside the rounded box must be preserved.
        assert!(inside_rounded_rect(
            140.0, 140.0, 100.0, 100.0, 600.0, 500.0, r, 1.5
        ));
    }
}
