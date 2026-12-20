use gpui::{Context, FontWeight, SharedString, div, prelude::*, px};

use astra_core::models::{NexusUser, make_dm_channel_id};

use crate::runtime::TokioBridge;
use crate::ui::avatar::{
    RoleBadgeVariant, render_custom_title_badge, render_nexus_avatar, render_role_badge,
    resolve_avatar_url,
};
use crate::ui::prefs::{banner_gradient, format_last_seen_label, format_registration_date};
use crate::ui::settings_modal::SettingsTab;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView, LiveWorkspaceState};

#[derive(Debug, Clone)]
pub struct ProfileModalState {
    pub user: NexusUser,
    pub zoom_avatar: bool,
    pub loading: bool,
}

impl ProfileModalState {
    pub fn open(user: NexusUser) -> Self {
        Self {
            user,
            zoom_avatar: false,
            loading: false,
        }
    }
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
                // Banner 112px
                .child(
                    div()
                        .relative()
                        .h(px(112.0))
                        .w_full()
                        .rounded_t(px(24.0))
                        .bg(banner_gradient(user.banner_preset_id.as_deref(), &user.role))
                        .when(state.loading, |banner| {
                            banner.child(
                                div()
                                    .absolute()
                                    .top_3()
                                    .left_3()
                                    .px_2()
                                    .py(px(3.0))
                                    .rounded_full()
                                    .bg(gpui::rgba(0x00000070))
                                    .text_size(px(10.0))
                                    .text_color(AstraTheme::text_secondary())
                                    .child("Обновление профиля..."),
                            )
                        })
                        .child(
                            div()
                                .id("btn-close-profile-modal")
                                .absolute()
                                .top_3()
                                .right_3()
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(gpui::rgba(0x00000070))
                                .hover(|s| s.bg(gpui::rgba(0x000000a6)))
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
                                .mt(px(-38.0))
                                .mb_3()
                                .flex()
                                .items_end()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-zoom-profile-avatar")
                                        .p_1()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::bg_void())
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
                                    let dm_open_ch = dm_ch_id.clone();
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
                                                        if let AppScreen::Workspace(ref mut w) =
                                                            this.screen
                                                        {
                                                            w.profile_modal = None;
                                                            w.voice_ui.show_voice_stage = false;
                                                            let eng = w.engine.clone();
                                                            let ch = dm_open_ch.clone();
                                                            cx.global::<TokioBridge>().spawn(
                                                                async move {
                                                                    eng.select_channel(&ch).await;
                                                                },
                                                            );
                                                            cx.notify();
                                                        }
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
                            let mut row = div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(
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
                                        let cur_u = w.snapshot.current_user.clone();
                                        w.profile_modal = None;
                                        w.settings_modal
                                            .open_for(cur_u.as_ref(), SettingsTab::Profile);
                                        cx.notify();
                                    }
                                }))
                                .child("✏️ Редактировать свой профиль")
                                .into_any_element()
                        } else {
                            div()
                                .mt_3()
                                .px_3()
                                .py_2()
                                .rounded(px(12.0))
                                .bg(AstraTheme::warn_soft_bg())
                                .border_1()
                                .border_color(gpui::rgba(0xf59e0b55))
                                .text_size(px(11.0))
                                .text_color(AstraTheme::warn_text())
                                .child("TODO(astra-core): добавление в друзья и список друзей (/api/friends/*) пока не реализованы в astra-core.")
                                .into_any_element()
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
