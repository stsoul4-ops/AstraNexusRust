use std::sync::Arc;

use gpui::{
    BoxShadow, Context, FontWeight, ImageSource, ObjectFit, RenderImage, SharedString, div, img,
    linear_color_stop, linear_gradient, point, prelude::*, px, rgba,
};

use astra_core::models::{FriendshipStatus, NexusUser, make_dm_channel_id};

use crate::ui::avatar::{
    RoleBadgeVariant, render_custom_title_badge, render_nexus_avatar, render_role_badge,
    resolve_avatar_url,
};
use crate::ui::prefs::{banner_inlaid_gradient, format_last_seen_label, format_registration_date};
use crate::ui::settings_modal::SettingsTab;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView, LiveWorkspaceState};

#[derive(Debug, Clone)]
pub struct ProfileModalState {
    pub user: NexusUser,
    pub zoom_avatar: bool,
    pub loading: bool,
    pub friend_busy: bool,
}

impl ProfileModalState {
    pub fn open(user: NexusUser) -> Self {
        Self {
            user,
            zoom_avatar: false,
            loading: false,
            friend_busy: false,
        }
    }
}

/// Renders an inlaid "under glass" profile banner container (gradient fallback or `ObjectFit::Cover` photo)
/// with protective top-right/bottom depth veils, uniform border, and diagonal crystal facet sheen.
pub fn render_inlaid_banner_surface(
    slot_id: &'static str,
    height_px: f32,
    outer_radius: f32,
    preset_id: Option<&str>,
    role: &str,
    custom_image: Option<Arc<RenderImage>>,
) -> gpui::Div {
    let inner_r = (outer_radius - 1.0).max(0.0);
    let has_photo = custom_image.is_some();

    let mut banner = div()
        .relative()
        .h(px(height_px))
        .w_full()
        .rounded(px(outer_radius))
        .overflow_hidden()
        .when(!has_photo, |d| {
            d.bg(banner_inlaid_gradient(preset_id, role))
        })
        .when(has_photo, |d| d.bg(rgba(0x0b0a14d8)))
        .border_1()
        .border_color(rgba(0xffffff30))
        .shadow(vec![BoxShadow {
            offset: point(px(0.0), px(4.0)),
            blur_radius: px(12.0),
            spread_radius: px(-2.0),
            color: rgba(0x00000052).into(),
            inset: false,
        }]);

    if let Some(render_img) = custom_image {
        let img_id = SharedString::from(format!("{slot_id}-img-{}", render_img.id.0));
        banner = banner.child(
            img(ImageSource::Render(render_img))
                .absolute()
                .inset_0()
                .size_full()
                .rounded(px(inner_r))
                .object_fit(ObjectFit::Cover)
                .id(img_id),
        );
    }

    banner
        .when(has_photo, |b| {
            b
                // Thin dark atmospheric veil so uploaded photos unify with obsidian glass
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(inner_r))
                        .bg(rgba(0x06050e2e)),
                )
                // Top-right protective vignette behind close button `✕`
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(inner_r))
                        .bg(linear_gradient(
                            225.0,
                            linear_color_stop(rgba(0x04030b78), 0.0),
                            linear_color_stop(rgba(0x04030b00), 0.34),
                        )),
                )
        })
        // Diagonal crystal facet cut (subtle prism sheen)
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(inner_r))
                .bg(linear_gradient(
                    122.0,
                    linear_color_stop(rgba(0xffffff16), 0.44),
                    linear_color_stop(rgba(0xffffff00), 0.49),
                )),
        )
        // Smooth upper-left diagonal corner catchlight wrapping continuously around the arc
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(inner_r))
                .bg(linear_gradient(
                    135.0,
                    linear_color_stop(rgba(0xffffff2c), 0.0),
                    linear_color_stop(rgba(0xffffff00), 0.42),
                )),
        )
        // Soft continuous top edge catchlight across the full width
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(inner_r))
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(rgba(0xffffff1a), 0.0),
                    linear_color_stop(rgba(0xffffff00), 0.15),
                )),
        )
        // Smooth lower recessed depth shadow
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(inner_r))
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(rgba(0x00000000), if has_photo { 0.56 } else { 0.64 }),
                    linear_color_stop(rgba(if has_photo { 0x04030ca8 } else { 0x04030c88 }), 1.0),
                )),
        )
}

pub fn render_profile_modal(
    ws: &LiveWorkspaceState,
    state: &ProfileModalState,
    now_ms: i64,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let target_from_snapshot = ws.snapshot.users.get(&state.user.id);
    let current_me = ws.snapshot.current_user.as_ref();
    let me_id = ws
        .snapshot
        .current_user_id
        .as_deref()
        .or_else(|| current_me.map(|u| u.id.as_str()))
        .unwrap_or("");
    let is_self = !me_id.is_empty() && me_id == state.user.id;

    let user = if is_self {
        current_me.unwrap_or(&state.user)
    } else {
        target_from_snapshot.unwrap_or(&state.user)
    };

    let online = is_self || ws.snapshot.is_user_online(&user.id);
    let display_name = user.effective_display_name().to_string();
    let raw_av = user
        .custom_avatar_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&user.avatar);
    let cached_av = resolve_avatar_url(Some(user), &user.avatar)
        .and_then(|url| ws.avatar_cache.get(&url).cloned());
    let reg_date = format_registration_date(user.created_at);
    let last_seen_label = format_last_seen_label(online, user.last_seen, now_ms);
    let status_text = user.status_text.as_deref().map(str::trim).unwrap_or("");
    let status_emoji = user.status_emoji.as_deref().unwrap_or("⚡");
    let hide_badge = user.hide_role_badge.unwrap_or(false);
    let dm_ch_id = make_dm_channel_id(me_id, &user.id);
    let target_uid = user.id.clone();
    let custom_banner = ws.resolve_user_banner_image(user);

    let mut root = div()
        .id("profile-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("profile-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.profile_modal = None;
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("profile-modal-card")
                .relative()
                .occlude()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .w(px(424.0))
                .rounded(px(24.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(24.0)),
                    AstraTheme::modal_glass_params(),
                ))
                // Inlaid faceted gemstone banner (inset 11px inside r=24px glass card for concentric r=13px arcs)
                .child(
                    div().w_full().pt(px(11.0)).px(px(11.0)).child(
                        render_inlaid_banner_surface(
                            "profile-modal-banner",
                            108.0,
                            13.0,
                            user.banner_preset_id.as_deref(),
                            &user.role,
                            custom_banner,
                        )
                        .when(state.loading, |banner| {
                            banner.child(
                                div()
                                    .absolute()
                                    .top(px(10.0))
                                    .left(px(10.0))
                                    .px_2()
                                    .py(px(3.0))
                                    .rounded_full()
                                    .bg(rgba(0x0807148c))
                                    .text_size(px(10.0))
                                    .text_color(AstraTheme::text_secondary())
                                    .child("Обновление профиля..."),
                            )
                        })
                        .child(
                            div()
                                .id("btn-close-profile-modal")
                                .absolute()
                                .top(px(10.0))
                                .right(px(10.0))
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(rgba(0x080714a6))
                                .hover(|s| s.bg(rgba(0x080714d6)))
                                .border_1()
                                .border_color(rgba(0xffffff36))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.profile_modal = None;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                    ),
                )
                // Body
                .child(
                    div()
                        .px_5()
                        .pb_5()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .mt(px(-36.0))
                                .mb_3()
                                .flex()
                                .items_end()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-zoom-profile-avatar")
                                        .p(px(3.5))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(rgba(0x0d0b1ae8))
                                        .border_1()
                                        .border_color(rgba(0xffffff32))
                                        .shadow(vec![BoxShadow {
                                            offset: point(px(0.0), px(4.0)),
                                            blur_radius: px(12.0),
                                            spread_radius: px(0.0),
                                            color: rgba(0x00000066).into(),
                                            inset: false,
                                        }])
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen
                                                && let Some(ref mut pm) = w.profile_modal
                                            {
                                                pm.zoom_avatar = true;
                                                cx.notify();
                                            }
                                        }))
                                        .child(render_nexus_avatar(
                                            76.0,
                                            &user.id,
                                            raw_av,
                                            &display_name,
                                            cached_av.clone(),
                                            true,
                                            online,
                                            false,
                                        )),
                                )
                                .when(!is_self && !me_id.is_empty(), |row| {
                                    let dm_open_user = user.clone();
                                    let dm_audio_ch = dm_ch_id.clone();
                                    let dm_audio_uid = target_uid.clone();
                                    let dm_video_ch = dm_ch_id;
                                    let dm_video_uid = target_uid;
                                    row.child(
                                        div()
                                            .pb_1()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .id("btn-profile-open-dm")
                                                    .px_3()
                                                    .py(px(6.0))
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::pill_idle())
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .border_1()
                                                    .border_color(AstraTheme::divider())
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.open_dm_with_user(
                                                            dm_open_user.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child("💬 Написать"),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-profile-call-audio")
                                                    .px_3()
                                                    .py(px(6.0))
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::accent_e2ee())
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::bg_void())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.profile_modal = None;
                                                        }
                                                        this.start_dm_call(
                                                            dm_audio_ch.clone(),
                                                            dm_audio_uid.clone(),
                                                            false,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("📞"),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-profile-call-video")
                                                    .px_3()
                                                    .py(px(6.0))
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::accent_primary())
                                                    .hover(|s| {
                                                        s.bg(AstraTheme::accent_primary_hover())
                                                    })
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.profile_modal = None;
                                                        }
                                                        this.start_dm_call(
                                                            dm_video_ch.clone(),
                                                            dm_video_uid.clone(),
                                                            true,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("📹"),
                                            ),
                                    )
                                }),
                        )
                        // Name + Badges
                        .child({
                            let mut row =
                                div().flex().flex_wrap().items_center().gap(px(6.0)).child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(display_name.clone()),
                                );
                            if let Some(rb) =
                                render_role_badge(&user.role, hide_badge, RoleBadgeVariant::Pill)
                            {
                                row = row.child(rb);
                            }
                            if let Some(tb) = render_custom_title_badge(
                                user.custom_title.as_deref(),
                                user.custom_title_color.as_deref(),
                            ) {
                                row = row.child(tb);
                            }
                            row
                        })
                        .child(
                            div()
                                .mt(px(2.0))
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_xs()
                                .child(
                                    div()
                                        .text_color(AstraTheme::text_secondary())
                                        .child(format!("@{}", user.username)),
                                )
                                .child(div().text_color(AstraTheme::text_muted()).child("•"))
                                .child(
                                    div()
                                        .font_weight(if online {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if online {
                                            AstraTheme::emerald_text()
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .child(last_seen_label),
                                ),
                        )
                        .when(!status_text.is_empty(), |col| {
                            col.child(
                                div()
                                    .mt_2()
                                    .px_3()
                                    .py(px(5.0))
                                    .rounded_full()
                                    .bg(AstraTheme::pill_idle())
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .text_xs()
                                    .text_color(AstraTheme::text_light())
                                    .child(format!("{status_emoji} {status_text}")),
                            )
                        })
                        .when_some(user.activity.as_ref(), |col, act| {
                            col.child(
                                div()
                                    .mt_3()
                                    .p_3()
                                    .rounded(px(14.0))
                                    .bg(AstraTheme::reply_card_bg())
                                    .border_1()
                                    .border_color(AstraTheme::reply_card_border())
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::EXTRA_BOLD)
                                            .text_color(AstraTheme::accent_primary_light())
                                            .child("АКТИВНОСТЬ СЕЙЧАС"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(format!("🎮 {}", act.name)),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .mt_3()
                                .p_3()
                                .rounded(px(14.0))
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("📅 ДАТА РЕГИСТРАЦИИ"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(reg_date),
                                ),
                        )
                        .child(if is_self {
                            div()
                                .id("btn-profile-edit-self")
                                .mt_3()
                                .py(px(8.0))
                                .rounded(px(12.0))
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .text_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.profile_modal = None;
                                    }
                                    this.open_settings_modal(SettingsTab::Profile, cx);
                                }))
                                .child("✏️ Редактировать свой профиль")
                                .into_any_element()
                        } else {
                            let busy = state.friend_busy;
                            let friend_status = ws.snapshot.friendship_status(&user.id);
                            let uid_for_remove = user.id.clone();
                            let uid_for_block = user.id.clone();
                            let uid_for_unblock = user.id.clone();
                            let add_target = if !user.username.trim().is_empty() {
                                user.username.clone()
                            } else {
                                user.id.clone()
                            };
                            if matches!(friend_status, FriendshipStatus::Blocked) {
                                div()
                                    .mt_3()
                                    .px_3()
                                    .py(px(8.0))
                                    .rounded(px(12.0))
                                    .bg(AstraTheme::danger_soft_bg())
                                    .border_1()
                                    .border_color(gpui::rgba(0xef444455))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .child("🚫 Пользователь заблокирован"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-profile-user-unblock")
                                            .px(px(11.0))
                                            .py(px(4.5))
                                            .rounded(px(9.0))
                                            .when(!busy, |el| el.cursor_pointer())
                                            .when(busy, |el| el.opacity(0.6))
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| {
                                                if busy {
                                                    s
                                                } else {
                                                    s.bg(AstraTheme::emerald_soft_bg())
                                                }
                                            })
                                            .border_1()
                                            .border_color(AstraTheme::divider())
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_unblock_user(
                                                    uid_for_unblock.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(if busy {
                                                "…"
                                            } else {
                                                "Разблокировать"
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                let primary_el = match friend_status {
                                    FriendshipStatus::Blocked => unreachable!(),
                                    FriendshipStatus::Friend => div()
                                        .px_3()
                                        .py(px(7.0))
                                        .rounded(px(12.0))
                                        .bg(AstraTheme::emerald_soft_bg())
                                        .border_1()
                                        .border_color(gpui::rgba(0x10b98148))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::emerald_text())
                                                .child("✓ У вас в друзьях"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-profile-friend-remove")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(9.0))
                                                .when(!busy, |el| el.cursor_pointer())
                                                .when(busy, |el| el.opacity(0.6))
                                                .bg(AstraTheme::danger_soft_bg())
                                                .hover(|s| {
                                                    if busy {
                                                        s
                                                    } else {
                                                        s.bg(gpui::rgba(0xef444455))
                                                    }
                                                })
                                                .border_1()
                                                .border_color(gpui::rgba(0xef444444))
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::danger_text())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_remove_friend(
                                                        uid_for_remove.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(if busy { "…" } else { "Удалить" }),
                                        )
                                        .into_any_element(),
                                    FriendshipStatus::IncomingRequest { request_id } => {
                                        let accept_id = request_id.clone();
                                        let decline_id = request_id;
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .id("btn-profile-friend-accept")
                                                    .flex_1()
                                                    .py(px(8.0))
                                                    .rounded(px(12.0))
                                                    .when(!busy, |el| el.cursor_pointer())
                                                    .when(busy, |el| el.opacity(0.65))
                                                    .bg(AstraTheme::accent_e2ee())
                                                    .hover(|s| {
                                                        if busy {
                                                            s
                                                        } else {
                                                            s.bg(gpui::rgba(0x0ea572ff))
                                                        }
                                                    })
                                                    .text_center()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::bg_void())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_accept_friend_request(
                                                            accept_id.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(if busy {
                                                        "⏳ Принятие..."
                                                    } else {
                                                        "✓ Принять запрос"
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-profile-friend-decline")
                                                    .px_3()
                                                    .py(px(8.0))
                                                    .rounded(px(12.0))
                                                    .when(!busy, |el| el.cursor_pointer())
                                                    .when(busy, |el| el.opacity(0.6))
                                                    .bg(AstraTheme::danger_soft_bg())
                                                    .hover(|s| {
                                                        if busy {
                                                            s
                                                        } else {
                                                            s.bg(gpui::rgba(0xef444455))
                                                        }
                                                    })
                                                    .border_1()
                                                    .border_color(gpui::rgba(0xef444444))
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::danger_text())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_decline_friend_request(
                                                            decline_id.clone(),
                                                            false,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("✕ Отклонить"),
                                            )
                                            .into_any_element()
                                    }
                                    FriendshipStatus::OutgoingRequest { request_id } => div()
                                        .px_3()
                                        .py(px(7.0))
                                        .rounded(px(12.0))
                                        .bg(AstraTheme::input_recessed())
                                        .border_1()
                                        .border_color(gpui::rgba(0xa78bfa48))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::text_secondary())
                                                .child("⏳ Запрос отправлен"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-profile-friend-cancel")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(9.0))
                                                .when(!busy, |el| el.cursor_pointer())
                                                .when(busy, |el| el.opacity(0.6))
                                                .bg(AstraTheme::pill_idle())
                                                .hover(|s| {
                                                    if busy {
                                                        s
                                                    } else {
                                                        s.bg(AstraTheme::pill_hover())
                                                    }
                                                })
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_decline_friend_request(
                                                        request_id.clone(),
                                                        true,
                                                        cx,
                                                    );
                                                }))
                                                .child(if busy {
                                                    "…"
                                                } else {
                                                    "Отменить"
                                                }),
                                        )
                                        .into_any_element(),
                                    FriendshipStatus::None => div()
                                        .id("btn-profile-friend-add")
                                        .py(px(8.0))
                                        .rounded(px(12.0))
                                        .when(!busy, |el| el.cursor_pointer())
                                        .when(busy, |el| el.opacity(0.65))
                                        .bg(gpui::rgba(0x7c3aed59))
                                        .hover(|s| {
                                            if busy {
                                                s
                                            } else {
                                                s.bg(gpui::rgba(0x7c3aed8c))
                                            }
                                        })
                                        .border_1()
                                        .border_color(gpui::rgba(0xa78bfa66))
                                        .text_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.trigger_send_friend_request(
                                                add_target.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(if busy {
                                            "⏳ Отправка..."
                                        } else {
                                            "➕ Добавить в друзья"
                                        })
                                        .into_any_element(),
                                };
                                div()
                                    .mt_3()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(primary_el)
                                    .child(
                                        div()
                                            .id("btn-profile-user-block")
                                            .py(px(6.0))
                                            .rounded(px(10.0))
                                            .when(!busy, |el| el.cursor_pointer())
                                            .when(busy, |el| el.opacity(0.6))
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| {
                                                if busy {
                                                    s
                                                } else {
                                                    s.bg(AstraTheme::danger_soft_bg())
                                                }
                                            })
                                            .border_1()
                                            .border_color(AstraTheme::divider())
                                            .text_center()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_muted())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_block_user(uid_for_block.clone(), cx);
                                            }))
                                            .child("🚫 Заблокировать пользователя"),
                                    )
                                    .into_any_element()
                            }
                        }),
                ),
        );

    if state.zoom_avatar {
        let zoom_img = cached_av;
        let zoom_raw = raw_av.to_string();
        let zoom_name = display_name;
        let zoom_uid = user.id.clone();
        root = root.child(
            div()
                .id(SharedString::from("profile-avatar-zoom-overlay"))
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui::rgba(0x000000d4))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen
                        && let Some(ref mut pm) = w.profile_modal
                    {
                        pm.zoom_avatar = false;
                        cx.notify();
                    }
                }))
                .child(render_nexus_avatar(
                    190.0, &zoom_uid, &zoom_raw, &zoom_name, zoom_img, false, online, false,
                ))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(zoom_name),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child("Нажмите в любое место, чтобы закрыть"),
                ),
        );
    }

    root.into_any_element()
}
