use std::sync::Arc;

use astra_core::models::NexusUser;
use gpui::{
    Background, FontWeight, Image, ImageSource, ObjectFit, Rgba, SharedString, div, img,
    linear_color_stop, linear_gradient, prelude::*, px, rgb, rgba,
};

use crate::ui::theme::AstraTheme;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleBadgeVariant {
    Pill,
    Bordered,
    Mini,
}

/// Extracts a safe relative `/uploads/...` or `/downloads/...` path (without `?query` or `#fragment`),
/// accepting either relative paths or full `http(s)://` URLs targeting those upload paths.
pub fn extract_trusted_upload_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("/uploads/") || trimmed.starts_with("/downloads/") {
        let clean = trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or(trimmed)
            .to_string();
        return Some(clean);
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
        let no_query = no_frag.split('?').next().unwrap_or(no_frag);
        if let Some(scheme_idx) = no_query.find("://") {
            let after_scheme = &no_query[scheme_idx + 3..];
            if let Some(slash_idx) = after_scheme.find('/') {
                let path = &after_scheme[slash_idx..];
                if path.starts_with("/uploads/") || path.starts_with("/downloads/") {
                    return Some(path.to_string());
                }
            }
        }
    }
    None
}

/// Returns `true` when `raw` references a local unsaved avatar draft cached in memory.
pub fn is_local_avatar_draft_key(raw: &str) -> bool {
    raw.trim().starts_with("local-avatar://")
}

/// Resolves the trusted upload path for a user's avatar (`customAvatarUrl` takes priority over `avatar`).
pub fn resolve_avatar_url(user: Option<&NexusUser>, fallback_avatar: &str) -> Option<String> {
    if let Some(u) = user {
        if let Some(ref custom) = u.custom_avatar_url {
            let t = custom.trim();
            if !t.is_empty()
                && let Some(p) = extract_trusted_upload_path(t)
            {
                return Some(p);
            }
        }
        if let Some(p) = extract_trusted_upload_path(&u.avatar) {
            return Some(p);
        }
    }
    extract_trusted_upload_path(fallback_avatar)
}

/// Resolves the in-memory `avatar_cache` lookup key for a user/draft avatar, accepting both
/// unsaved `local-avatar://...` drafts and trusted server `/uploads/...` paths.
pub fn resolve_cached_avatar_key(
    user: Option<&NexusUser>,
    fallback_avatar: &str,
) -> Option<String> {
    if let Some(u) = user {
        if let Some(ref custom) = u.custom_avatar_url {
            let t = custom.trim();
            if !t.is_empty() {
                if is_local_avatar_draft_key(t) {
                    return Some(t.to_string());
                }
                if let Some(p) = extract_trusted_upload_path(t) {
                    return Some(p);
                }
            }
        }
        if is_local_avatar_draft_key(&u.avatar) {
            return Some(u.avatar.trim().to_string());
        }
        if let Some(p) = extract_trusted_upload_path(&u.avatar) {
            return Some(p);
        }
    }
    let fb = fallback_avatar.trim();
    if is_local_avatar_draft_key(fb) {
        return Some(fb.to_string());
    }
    extract_trusted_upload_path(fb)
}

/// Resolves a clean visual fallback (valid emoji or 1–2 uppercase initials from `display_name`),
/// never exposing raw `/uploads/...` filesystem paths or URLs in the UI.
pub fn fallback_avatar_text(raw_avatar: &str, display_name: &str) -> String {
    let trimmed = raw_avatar.trim();
    let lower = trimmed.to_ascii_lowercase();
    let looks_like_path = trimmed.is_empty()
        || trimmed.len() > 12
        || trimmed.starts_with('/')
        || lower.starts_with("uploads/")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
        || lower.starts_with("local-avatar:")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || [".png", ".jpg", ".jpeg", ".gif", ".webp", ".avif", ".svg"]
            .iter()
            .any(|ext| {
                lower
                    .split(['?', '#'])
                    .next()
                    .unwrap_or(&lower)
                    .ends_with(ext)
            });

    if !looks_like_path {
        return trimmed.to_string();
    }

    let initials: String = display_name
        .split_whitespace()
        .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(|c| c.to_uppercase())
        .collect();
    if initials.is_empty() {
        "👾".to_string()
    } else {
        initials
    }
}

pub fn seeded_avatar_gradient_index(seed: &str) -> usize {
    if seed.is_empty() {
        return 0;
    }
    let mut hash: i32 = 0;
    for unit in seed.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(i32::from(unit));
    }
    (hash.unsigned_abs() as usize) % 6
}

/// 6 deterministic `135deg` gradients matching `NexusAvatar.tsx:47-63`.
pub fn seeded_avatar_gradient(seed: &str) -> Background {
    const PALETTE: [(u32, u32); 6] = [
        (0x8b5cf6, 0x4c1d95),
        (0x38bdf8, 0x312e81),
        (0xec4899, 0x581c87),
        (0x6366f1, 0x1e1b4b),
        (0x14b8a6, 0x1e3a8a),
        (0xa855f7, 0x3b0764),
    ];
    let (from_hex, to_hex) = PALETTE[seeded_avatar_gradient_index(seed)];
    linear_gradient(
        135.0,
        linear_color_stop(rgb(from_hex), 0.0),
        linear_color_stop(rgb(to_hex), 1.0),
    )
}

pub fn parse_hex_rgb(hex: &str) -> Option<Rgba> {
    let clean = hex.trim().strip_prefix('#')?;
    if clean.len() != 6 {
        return None;
    }
    let val = u32::from_str_radix(clean, 16).ok()?;
    Some(rgb(val))
}

fn color_with_alpha(c: Rgba, alpha: f32) -> Rgba {
    Rgba {
        r: c.r,
        g: c.g,
        b: c.b,
        a: alpha,
    }
}

fn avatar_fallback_circle(size: f32, font_px: f32, seed: &str, text: String) -> gpui::Div {
    div()
        .size(px(size))
        .rounded_full()
        .bg(seeded_avatar_gradient(seed))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px))
        .font_weight(FontWeight::BOLD)
        .text_color(AstraTheme::text_primary())
        .child(text)
}

/// Renders an avatar with optional cached bitmap, `135deg` gradient + initials/emoji fallback,
/// optional speaking ring, and optional online presence dot (`NexusAvatar.tsx` parity).
#[allow(clippy::too_many_arguments)]
pub fn render_nexus_avatar(
    size: f32,
    seed: &str,
    raw_avatar: &str,
    display_name: &str,
    cached_image: Option<Arc<Image>>,
    show_online_dot: bool,
    online: bool,
    speaking: bool,
) -> gpui::Div {
    let fallback_txt = fallback_avatar_text(raw_avatar, display_name);
    let is_emoji_like = fallback_txt
        .chars()
        .any(|c| !c.is_ascii_alphanumeric() && !c.is_alphabetic());
    let font_px = if is_emoji_like {
        (size * 0.52).max(11.0)
    } else {
        (size * 0.42).max(11.0)
    };

    let mut inner = div()
        .size(px(size))
        .rounded_full()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center();

    inner = if let Some(arc_img) = cached_image {
        let img_id = arc_img.id();
        let seed_loading = seed.to_string();
        let txt_loading = fallback_txt.clone();
        let seed_fallback = seed.to_string();
        let txt_fallback = fallback_txt;
        inner.bg(rgb(0x140f26)).child(
            img(ImageSource::Image(arc_img))
                .id(SharedString::from(format!(
                    "nexus-av-{seed}-{img_id}-{}",
                    size.round() as u32
                )))
                .size(px(size))
                .rounded_full()
                .object_fit(ObjectFit::Cover)
                .with_loading(move || {
                    avatar_fallback_circle(size, font_px, &seed_loading, txt_loading.clone())
                        .into_any_element()
                })
                .with_fallback(move || {
                    avatar_fallback_circle(size, font_px, &seed_fallback, txt_fallback.clone())
                        .into_any_element()
                }),
        )
    } else {
        inner
            .bg(seeded_avatar_gradient(seed))
            .text_size(px(font_px))
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::text_primary())
            .child(fallback_txt)
    };

    if speaking {
        inner = inner.border_2().border_color(AstraTheme::online());
    }

    let dot_size = if size >= 36.0 { 10.0 } else { 8.0 };

    div()
        .relative()
        .flex_shrink_0()
        .size(px(size))
        .child(inner)
        .when(show_online_dot, |wrap| {
            wrap.child(
                div()
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .size(px(dot_size))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(rgb(0x0b0c18))
                    .bg(if online {
                        AstraTheme::online()
                    } else {
                        AstraTheme::text_muted()
                    }),
            )
        })
}

pub fn is_staff_role(role: &str) -> bool {
    let r = role.trim().to_ascii_lowercase();
    matches!(r.as_str(), "developer" | "creator" | "admin")
}

pub fn is_moderator_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("moderator")
}

pub fn render_role_badge(
    role: &str,
    hide_role_badge: bool,
    variant: RoleBadgeVariant,
) -> Option<gpui::Div> {
    if hide_role_badge {
        return None;
    }
    let staff = is_staff_role(role);
    let mod_role = is_moderator_role(role);
    if !staff && !mod_role {
        return None;
    }
    let label = if staff { "DEV ⚡" } else { "MOD 🛡️" };

    Some(match variant {
        RoleBadgeVariant::Bordered => div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .rounded(px(5.0))
            .border_1()
            .border_color(rgba(0xc4b5fd66))
            .bg(rgba(0x7c3aed33))
            .px(px(6.0))
            .py(px(2.0))
            .text_size(px(9.5))
            .font_weight(FontWeight::EXTRA_BOLD)
            .text_color(AstraTheme::accent_primary_light())
            .child(label),
        RoleBadgeVariant::Mini => div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .rounded(px(3.0))
            .bg(rgba(0x7c3aed40))
            .px(px(4.0))
            .py(px(1.5))
            .text_size(px(8.5))
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::accent_primary_light())
            .child(label),
        RoleBadgeVariant::Pill => div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .rounded_full()
            .bg(if staff {
                rgba(0x8b5cf652)
            } else {
                rgba(0x7c3aed47)
            })
            .px(px(5.5))
            .py(px(2.0))
            .text_size(px(8.5))
            .font_weight(FontWeight::EXTRA_BOLD)
            .text_color(if staff {
                rgb(0xddd6fe)
            } else {
                AstraTheme::accent_primary_light()
            })
            .child(label),
    })
}

pub fn render_custom_title_badge(title: Option<&str>, color: Option<&str>) -> Option<gpui::Div> {
    let clean = title?.trim();
    if clean.is_empty() {
        return None;
    }
    let hex_color = color
        .and_then(parse_hex_rgb)
        .unwrap_or_else(|| rgb(0xa855f7));
    Some(
        div()
            .flex_shrink_0()
            .max_w(px(148.0))
            .truncate()
            .rounded_full()
            .border_1()
            .border_color(color_with_alpha(hex_color, 0.40))
            .bg(color_with_alpha(hex_color, 0.15))
            .px(px(6.0))
            .py(px(2.0))
            .text_size(px(9.0))
            .font_weight(FontWeight::EXTRA_BOLD)
            .text_color(hex_color)
            .child(clean.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_trusted_upload_path_accepts_relative_and_https_uploads() {
        assert_eq!(
            extract_trusted_upload_path("/uploads/avatars/av_123.webp?v=2"),
            Some("/uploads/avatars/av_123.webp".into())
        );
        assert_eq!(
            extract_trusted_upload_path(
                "https://arlekin.com.ru:8443/uploads/avatars/av_123.webp#top"
            ),
            Some("/uploads/avatars/av_123.webp".into())
        );
        assert_eq!(extract_trusted_upload_path("🦊"), None);
        assert_eq!(
            extract_trusted_upload_path("https://evil.example/avatar.png"),
            None
        );
    }

    #[test]
    fn fallback_avatar_text_never_leaks_upload_paths() {
        assert_eq!(
            fallback_avatar_text("/uploads/avatars/av_abc.webp", "Arlekin"),
            "A"
        );
        assert_eq!(
            fallback_avatar_text("https://host/uploads/avatars/x.png", "Иван Петров"),
            "ИП"
        );
        assert_eq!(fallback_avatar_text("", "..."), "👾");
        assert_eq!(fallback_avatar_text("🦊", "Arlekin"), "🦊");
    }

    #[test]
    fn seeded_gradient_index_is_deterministic_within_bounds() {
        for seed in ["", "usr_1", "arlekin", "usr_1794136457_abc"] {
            assert!(seeded_avatar_gradient_index(seed) < 6);
        }
        assert_eq!(
            seeded_avatar_gradient_index("arlekin"),
            seeded_avatar_gradient_index("arlekin")
        );
    }

    #[test]
    fn parse_hex_rgb_parses_valid_colors_and_rejects_invalid() {
        assert_eq!(parse_hex_rgb("#EC4899"), Some(rgb(0xec4899)));
        assert_eq!(parse_hex_rgb("EC4899"), None);
        assert_eq!(parse_hex_rgb("#ZZZZZZ"), None);
    }

    #[test]
    fn resolve_avatar_url_falls_back_when_custom_avatar_is_empty() {
        let user = NexusUser {
            id: "u1".into(),
            avatar: "/uploads/avatars/av_1.webp".into(),
            custom_avatar_url: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_avatar_url(Some(&user), ""),
            Some("/uploads/avatars/av_1.webp".into())
        );
    }

    #[test]
    fn resolve_avatar_url_rejects_local_draft_while_cached_key_accepts_it() {
        assert_eq!(resolve_avatar_url(None, "local-avatar://draft-123"), None);
        assert_eq!(
            resolve_cached_avatar_key(None, "local-avatar://draft-123"),
            Some("local-avatar://draft-123".into())
        );
        let user_with_draft = NexusUser {
            id: "u1".into(),
            avatar: "🦊".into(),
            custom_avatar_url: Some("local-avatar://draft-456".into()),
            ..Default::default()
        };
        assert_eq!(resolve_avatar_url(Some(&user_with_draft), ""), None);
        assert_eq!(
            resolve_cached_avatar_key(Some(&user_with_draft), ""),
            Some("local-avatar://draft-456".into())
        );
        assert_eq!(
            resolve_cached_avatar_key(None, "/uploads/avatars/av_anim.webp"),
            Some("/uploads/avatars/av_anim.webp".into())
        );
    }
}
