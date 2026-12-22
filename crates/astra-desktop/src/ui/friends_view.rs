use gpui::{
    AnyElement, Context, FontWeight, KeyDownEvent, MouseButton, SharedString, div, prelude::*, px,
    rgb, rgba,
};

use astra_core::models::{BlockedUserItem, FriendRequestItem, NexusUser, make_dm_channel_id};

use crate::ui::avatar::{
    RoleBadgeVariant, is_staff_role, render_custom_title_badge, render_nexus_avatar,
    render_role_badge,
};
use crate::ui::prefs::{edit_text_on_key_down, format_last_seen_label};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{
    AppScreen, AstraWorkspaceView, LiveWorkspaceState, lookup_cached_avatar,
};

pub const MAX_FRIEND_NOTE_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FriendsTab {
    #[default]
    Online,
    All,
    Pending,
    Blocked,
    AddFriend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendsInputField {
    Search,
    AddUsername,
    AddNote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendsKeyOutcome {
    NotHandled,
    Changed,
    SubmitAddFriend,
}

#[derive(Debug, Clone, Default)]
pub struct FriendsUiState {
    pub hub_open: bool,
    pub tab: FriendsTab,
    pub active_input: Option<FriendsInputField>,
    pub search_query: String,
    pub add_username_draft: String,
    pub add_note_draft: String,
    pub menu_open_user_id: Option<String>,
    pub busy: bool,
    pub add_notice: Option<(bool, String)>,
}

impl FriendsUiState {
    pub fn open_hub(&mut self, tab: FriendsTab) {
        self.hub_open = true;
        self.tab = tab;
        self.menu_open_user_id = None;
        self.active_input = if tab == FriendsTab::AddFriend {
            Some(FriendsInputField::AddUsername)
        } else {
            None
        };
    }

    pub fn switch_tab(&mut self, tab: FriendsTab) {
        self.tab = tab;
        self.menu_open_user_id = None;
        if tab == FriendsTab::AddFriend {
            self.active_input = Some(FriendsInputField::AddUsername);
        } else if matches!(
            self.active_input,
            Some(FriendsInputField::AddUsername | FriendsInputField::AddNote)
        ) {
            self.active_input = None;
        }
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> FriendsKeyOutcome {
        let key = event.keystroke.key.as_str();

        if key == "escape" {
            if self.menu_open_user_id.take().is_some() {
                return FriendsKeyOutcome::Changed;
            }
            if self.active_input == Some(FriendsInputField::Search) && !self.search_query.is_empty()
            {
                self.search_query.clear();
                return FriendsKeyOutcome::Changed;
            }
            if self.active_input.take().is_some() {
                return FriendsKeyOutcome::Changed;
            }
            return FriendsKeyOutcome::NotHandled;
        }

        if self.tab == FriendsTab::AddFriend && key == "tab" {
            self.active_input = Some(match self.active_input {
                Some(FriendsInputField::AddUsername) => FriendsInputField::AddNote,
                _ => FriendsInputField::AddUsername,
            });
            return FriendsKeyOutcome::Changed;
        }

        if self.tab == FriendsTab::AddFriend
            && key == "enter"
            && !self.busy
            && matches!(
                self.active_input,
                Some(FriendsInputField::AddUsername | FriendsInputField::AddNote)
            )
        {
            return FriendsKeyOutcome::SubmitAddFriend;
        }

        match self.active_input {
            Some(FriendsInputField::Search) => {
                if edit_text_on_key_down(&mut self.search_query, event, 64, false, cx) {
                    return FriendsKeyOutcome::Changed;
                }
                FriendsKeyOutcome::Changed
            }
            Some(FriendsInputField::AddUsername) => {
                if edit_text_on_key_down(&mut self.add_username_draft, event, 48, false, cx) {
                    self.add_notice = None;
                }
                FriendsKeyOutcome::Changed
            }
            Some(FriendsInputField::AddNote) => {
                let _ = edit_text_on_key_down(
                    &mut self.add_note_draft,
                    event,
                    MAX_FRIEND_NOTE_CHARS,
                    false,
                    cx,
                );
                FriendsKeyOutcome::Changed
            }
            None => FriendsKeyOutcome::NotHandled,
        }
    }
}

fn matches_friend_search(user: &NexusUser, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    user.effective_display_name()
        .to_lowercase()
        .contains(needle_lower)
        || user.username.to_lowercase().contains(needle_lower)
}

pub fn render_friends_hub(
    ws: &LiveWorkspaceState,
    now_ms: i64,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let ui = &ws.friends_ui;
    let me_id = ws
        .snapshot
        .current_user_id
        .as_deref()
        .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.as_str()))
        .unwrap_or("")
        .to_string();
    let fstate = &ws.snapshot.friends_state;
    let needle = ui
        .search_query
        .trim()
        .trim_start_matches('@')
        .to_lowercase();

    let mut all_friends: Vec<(NexusUser, bool)> = fstate
        .friends
        .iter()
        .filter(|u| !u.id.is_empty() && u.id != me_id && !u.is_banned && !fstate.is_blocked(&u.id))
        .map(|u| {
            let resolved = ws
                .snapshot
                .users
                .get(&u.id)
                .cloned()
                .unwrap_or_else(|| u.clone());
            let is_on = ws.snapshot.is_user_online(&u.id) || u.is_online.unwrap_or(false);
            (resolved, is_on)
        })
        .collect();
    all_friends.sort_by(|(a, a_on), (b, b_on)| {
        b_on.cmp(a_on).then_with(|| {
            a.effective_display_name()
                .to_lowercase()
                .cmp(&b.effective_display_name().to_lowercase())
        })
    });

    let online_total = all_friends.iter().filter(|(_, on)| *on).count();
    let all_total = all_friends.len();
    let incoming_total = fstate.incoming_requests.len();
    let outgoing_total = fstate.outgoing_requests.len();
    let blocked_total = fstate.blocked_users.len();

    let filtered_online: Vec<(NexusUser, bool)> = all_friends
        .iter()
        .filter(|(u, on)| *on && matches_friend_search(u, &needle))
        .cloned()
        .collect();
    let filtered_all: Vec<(NexusUser, bool)> = all_friends
        .into_iter()
        .filter(|(u, _)| matches_friend_search(u, &needle))
        .collect();

    let filtered_incoming: Vec<&FriendRequestItem> = fstate
        .incoming_requests
        .iter()
        .filter(|r| {
            r.from_user
                .as_ref()
                .is_none_or(|u| matches_friend_search(u, &needle))
        })
        .collect();
    let filtered_outgoing: Vec<&FriendRequestItem> = fstate
        .outgoing_requests
        .iter()
        .filter(|r| {
            r.to_user
                .as_ref()
                .is_none_or(|u| matches_friend_search(u, &needle))
        })
        .collect();
    let filtered_blocked: Vec<&BlockedUserItem> = fstate
        .blocked_users
        .iter()
        .filter(|b| {
            b.user
                .as_ref()
                .or_else(|| ws.snapshot.users.get(&b.user_id))
                .is_none_or(|u| matches_friend_search(u, &needle))
        })
        .collect();

    let make_tab_pill = |id: &'static str,
                         tab: FriendsTab,
                         label: &'static str,
                         count: Option<usize>,
                         alert_badge: bool,
                         cx: &mut Context<AstraWorkspaceView>| {
        let active = ui.tab == tab;
        div()
            .id(id)
            .px(px(12.0))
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
                rgba(0xffffff12)
            })
            .when(active, |el| el.shadow(AstraTheme::active_channel_glow()))
            .flex()
            .items_center()
            .gap(px(6.0))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen {
                    w.friends_ui.switch_tab(tab);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if active {
                        AstraTheme::text_primary()
                    } else {
                        AstraTheme::text_secondary()
                    })
                    .child(label),
            )
            .when_some(count.filter(|&c| c > 0), |el, c| {
                el.child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(if alert_badge {
                            AstraTheme::accent_danger()
                        } else if active {
                            rgba(0xffffff28)
                        } else {
                            rgba(0xffffff14)
                        })
                        .text_size(px(10.0))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(if c > 99 {
                            "99+".to_string()
                        } else {
                            c.to_string()
                        }),
                )
            })
    };

    let add_active = ui.tab == FriendsTab::AddFriend;
    let add_btn = div()
        .id("friends-tab-add")
        .px(px(13.0))
        .py(px(6.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .bg(if add_active {
            rgba(0x10b9813d)
        } else {
            AstraTheme::accent_primary()
        })
        .hover(|s| {
            s.bg(if add_active {
                rgba(0x10b98152)
            } else {
                AstraTheme::accent_primary_hover()
            })
        })
        .border_1()
        .border_color(if add_active {
            rgba(0x10b98188)
        } else {
            rgba(0xc4b5fd66)
        })
        .shadow(AstraTheme::active_tab_glow())
        .text_size(px(12.5))
        .font_weight(FontWeight::BOLD)
        .text_color(if add_active {
            AstraTheme::emerald_text()
        } else {
            AstraTheme::text_primary()
        })
        .on_click(cx.listener(|this, _, _, cx| {
            if let AppScreen::Workspace(ref mut w) = this.screen {
                w.friends_ui.switch_tab(FriendsTab::AddFriend);
                cx.notify();
            }
        }))
        .child("➕ Добавить в друзья");

    let search_focused = ui.active_input == Some(FriendsInputField::Search);

    div()
        .id("friends-hub-root-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_5()
        .pt(px(58.0))
        .flex()
        .flex_col()
        .gap_3()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                if let AppScreen::Workspace(ref mut w) = this.screen
                    && w.friends_ui.menu_open_user_id.take().is_some()
                {
                    cx.notify();
                }
            }),
        )
        // Top Header + 5 Tabs
        .child(
            div()
                .p_3()
                .rounded(px(16.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .mr_2()
                        .child(
                            div()
                                .size(px(30.0))
                                .rounded(px(9.0))
                                .bg(AstraTheme::brand_badge_bg())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_sm()
                                .child("👥"),
                        )
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("Друзья"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .child(make_tab_pill(
                            "friends-tab-online",
                            FriendsTab::Online,
                            "В сети",
                            Some(online_total),
                            false,
                            cx,
                        ))
                        .child(make_tab_pill(
                            "friends-tab-all",
                            FriendsTab::All,
                            "Все",
                            Some(all_total),
                            false,
                            cx,
                        ))
                        .child(make_tab_pill(
                            "friends-tab-pending",
                            FriendsTab::Pending,
                            "Ожидание",
                            Some(if incoming_total > 0 {
                                incoming_total
                            } else {
                                outgoing_total
                            }),
                            incoming_total > 0,
                            cx,
                        ))
                        .child(make_tab_pill(
                            "friends-tab-blocked",
                            FriendsTab::Blocked,
                            "Заблокированные",
                            Some(blocked_total),
                            false,
                            cx,
                        ))
                        .child(add_btn),
                ),
        )
        // Search Input Bar (shown on Online / All / Pending / Blocked tabs)
        .when(ui.tab != FriendsTab::AddFriend, |root| {
            root.child(
                div()
                    .id("friends-search-input-box")
                    .px_3()
                    .py(px(8.0))
                    .rounded(px(13.0))
                    .cursor_text()
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(if search_focused {
                        AstraTheme::accent_primary()
                    } else {
                        AstraTheme::divider()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.friends_ui.active_input = Some(FriendsInputField::Search);
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("🔍"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(if ui.search_query.is_empty() && !search_focused {
                                        AstraTheme::text_muted()
                                    } else {
                                        AstraTheme::text_primary()
                                    })
                                    .child(if search_focused {
                                        format!("{}▌", ui.search_query)
                                    } else if ui.search_query.is_empty() {
                                        "Поиск по списку друзей (имя или @username)...".to_string()
                                    } else {
                                        ui.search_query.clone()
                                    }),
                            ),
                    )
                    .when(!ui.search_query.is_empty(), |bar| {
                        bar.child(
                            div()
                                .id("btn-friends-search-clear")
                                .size(px(20.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.0))
                                .text_color(AstraTheme::text_secondary())
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.friends_ui.search_query.clear();
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        )
                    }),
            )
        })
        // Tab Body
        .child(match ui.tab {
            FriendsTab::Online => render_friends_list_section(
                ws,
                &me_id,
                &filtered_online,
                true,
                !needle.is_empty(),
                now_ms,
                cx,
            ),
            FriendsTab::All => render_friends_list_section(
                ws,
                &me_id,
                &filtered_all,
                false,
                !needle.is_empty(),
                now_ms,
                cx,
            ),
            FriendsTab::Pending => {
                render_pending_section(ws, &filtered_incoming, &filtered_outgoing, cx)
            }
            FriendsTab::Blocked => render_blocked_section(ws, &filtered_blocked, cx),
            FriendsTab::AddFriend => render_add_friend_section(ws, cx),
        })
        .into_any_element()
}

fn render_friends_list_section(
    ws: &LiveWorkspaceState,
    me_id: &str,
    items: &[(NexusUser, bool)],
    online_only: bool,
    has_search_filter: bool,
    now_ms: i64,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let header_label = if online_only {
        format!("В СЕТИ — {}", items.len())
    } else {
        format!("ВСЕ ДРУЗЬЯ — {}", items.len())
    };

    if items.is_empty() {
        let (icon, title, subtitle) = if has_search_filter {
            (
                "🔍",
                "Ничего не найдено",
                "Попробуйте другой запрос или проверьте написание @username.",
            )
        } else if online_only {
            (
                "🌙",
                "Сейчас никого из друзей нет в сети",
                "Когда ваши друзья зайдут в Astra Nexus, они появятся здесь.",
            )
        } else {
            (
                "👥",
                "Ваш список друзей пока пуст",
                "Нажмите «Добавить в друзья», чтобы отправить первый запрос по @username.",
            )
        };
        return render_empty_friends_card(icon, title, subtitle, !has_search_filter, cx);
    }

    let menu_open_uid = ws.friends_ui.menu_open_user_id.as_deref();
    let busy = ws.friends_ui.busy;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_2()
                .text_size(px(11.0))
                .font_weight(FontWeight::EXTRA_BOLD)
                .text_color(AstraTheme::text_muted())
                .child(header_label),
        )
        .children(items.iter().map(|(friend, is_online)| {
            let uid = friend.id.clone();
            let uid_call = friend.id.clone();
            let uid_menu = friend.id.clone();
            let uid_rm = friend.id.clone();
            let uid_blk = friend.id.clone();
            let friend_for_dm = friend.clone();
            let friend_for_prof = friend.clone();
            let dm_ch_id = make_dm_channel_id(me_id, &friend.id);
            let name = friend.effective_display_name().to_string();
            let raw_av = friend
                .custom_avatar_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&friend.avatar);
            let cached_av = lookup_cached_avatar(Some(friend), &friend.avatar, &ws.avatar_cache);
            let menu_is_open = menu_open_uid == Some(friend.id.as_str());

            let subtitle = if let Some(ref act) = friend.activity {
                format!("🎮 {} • @{}", act.name, friend.username)
            } else if let Some(ref st) = friend.status_text
                && !st.trim().is_empty()
            {
                let em = friend.status_emoji.as_deref().unwrap_or("⚡");
                format!("{em} {} • @{}", st.trim(), friend.username)
            } else if *is_online {
                format!("В сети • @{}", friend.username)
            } else if let Some(ls) = friend.last_seen.filter(|&v| v > 0) {
                format!(
                    "{} • @{}",
                    format_last_seen_label(false, Some(ls), now_ms),
                    friend.username
                )
            } else {
                format!("Не в сети • @{}", friend.username)
            };

            div()
                .p(px(11.0))
                .rounded(px(14.0))
                .bg(AstraTheme::glass_side_bg())
                .hover(|s| s.bg(AstraTheme::hover_row()))
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .id(SharedString::from(format!("friend-row-prof-{uid}")))
                                .min_w_0()
                                .flex_1()
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(11.0))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_user_profile(friend_for_prof.clone(), cx);
                                }))
                                .child(render_nexus_avatar(
                                    40.0, &friend.id, raw_av, &name, cached_av, true, *is_online,
                                    false,
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child({
                                            let mut title_row = div()
                                                .min_w_0()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(13.5))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(
                                                            if is_staff_role(&friend.role) {
                                                                AstraTheme::accent_staff()
                                                            } else {
                                                                AstraTheme::text_primary()
                                                            },
                                                        )
                                                        .child(name),
                                                );
                                            if let Some(badge) = render_role_badge(
                                                &friend.role,
                                                friend.hide_role_badge.unwrap_or(false),
                                                RoleBadgeVariant::Mini,
                                            ) {
                                                title_row = title_row.child(badge);
                                            }
                                            if let Some(ct_badge) = render_custom_title_badge(
                                                friend.custom_title.as_deref(),
                                                friend.custom_title_color.as_deref(),
                                            ) {
                                                title_row = title_row.child(ct_badge);
                                            }
                                            title_row
                                        })
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .text_color(if *is_online {
                                                    AstraTheme::text_secondary()
                                                } else {
                                                    AstraTheme::text_muted()
                                                })
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        // Action Buttons: Написать, Позвонить, Меню ⋯
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("friend-btn-msg-{uid}")))
                                        .px_3()
                                        .py(px(6.5))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                                        .border_1()
                                        .border_color(rgba(0xa78bfa44))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_dm_with_user(friend_for_dm.clone(), cx);
                                        }))
                                        .child("💬 Написать"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("friend-btn-call-{uid}")))
                                        .px_3()
                                        .py(px(6.5))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(AstraTheme::emerald_soft_bg())
                                        .hover(|s| s.bg(rgba(0x10b98155)))
                                        .border_1()
                                        .border_color(rgba(0x10b98155))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::emerald_text())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_dm_call_checked(
                                                dm_ch_id.clone(),
                                                uid_call.clone(),
                                                cx,
                                            );
                                        }))
                                        .child("📞 Позвонить"),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("friend-btn-more-{uid}")))
                                        .size(px(31.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(if menu_is_open {
                                            AstraTheme::active_channel_bg()
                                        } else {
                                            AstraTheme::pill_idle()
                                        })
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .border_1()
                                        .border_color(if menu_is_open {
                                            AstraTheme::accent_primary()
                                        } else {
                                            AstraTheme::divider()
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_sm()
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                if w.friends_ui.menu_open_user_id.as_deref()
                                                    == Some(uid_menu.as_str())
                                                {
                                                    w.friends_ui.menu_open_user_id = None;
                                                } else {
                                                    w.friends_ui.menu_open_user_id =
                                                        Some(uid_menu.clone());
                                                }
                                                cx.notify();
                                            }
                                        }))
                                        .child("⋯"),
                                ),
                        ),
                )
                // Expandable Action Menu: «Удалить из друзей» / «Заблокировать»
                .when(menu_is_open, |card| {
                    card.child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("friend-menu-rm-{uid}")))
                                    .px_3()
                                    .py(px(5.5))
                                    .rounded(px(9.0))
                                    .when(!busy, |el| el.cursor_pointer())
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::danger_soft_bg()))
                                    .border_1()
                                    .border_color(rgba(0xef444444))
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::danger_text())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_remove_friend(uid_rm.clone(), cx);
                                    }))
                                    .child("✕ Удалить из друзей"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("friend-menu-block-{uid}")))
                                    .px_3()
                                    .py(px(5.5))
                                    .rounded(px(9.0))
                                    .when(!busy, |el| el.cursor_pointer())
                                    .bg(AstraTheme::danger_soft_bg())
                                    .hover(|s| s.bg(rgba(0xef444455)))
                                    .border_1()
                                    .border_color(rgba(0xef444466))
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::danger_text())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_block_user(uid_blk.clone(), cx);
                                    }))
                                    .child("🚫 Заблокировать"),
                            ),
                    )
                })
        }))
}

fn render_pending_section(
    ws: &LiveWorkspaceState,
    incoming: &[&FriendRequestItem],
    outgoing: &[&FriendRequestItem],
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    if incoming.is_empty() && outgoing.is_empty() {
        return render_empty_friends_card(
            "⏳",
            "Нет активных заявок в друзья",
            "Входящие и отправленные вами запросы дружбы будут отображаться здесь.",
            true,
            cx,
        );
    }

    let busy = ws.friends_ui.busy;

    div()
        .flex()
        .flex_col()
        .gap_4()
        .when(!incoming.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::EXTRA_BOLD)
                            .text_color(AstraTheme::accent_primary_light())
                            .child(format!("ВХОДЯЩИЕ ЗАЯВКИ — {}", incoming.len())),
                    )
                    .children(incoming.iter().enumerate().map(|(idx, req)| {
                        let peer = req.from_user.clone().unwrap_or_else(|| NexusUser {
                            id: req.user_id.clone(),
                            display_name: "Пользователь".into(),
                            ..Default::default()
                        });
                        let req_id_acc = req.id.clone();
                        let req_id_dec = req.id.clone();
                        let peer_id_blk = peer.id.clone();
                        let peer_for_prof = peer.clone();
                        let name = peer.effective_display_name().to_string();
                        let raw_av = peer
                            .custom_avatar_url
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(&peer.avatar);
                        let cached_av =
                            lookup_cached_avatar(Some(&peer), &peer.avatar, &ws.avatar_cache);
                        let note = req.note.trim().to_string();

                        div()
                            .p(px(12.0))
                            .rounded(px(14.0))
                            .bg(AstraTheme::glass_side_bg())
                            .border_1()
                            .border_color(rgba(0xa78bfa48))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-in-prof-{idx}")))
                                    .min_w_0()
                                    .flex_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(11.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_user_profile(peer_for_prof.clone(), cx);
                                    }))
                                    .child(render_nexus_avatar(
                                        40.0, &peer.id, raw_av, &name, cached_av, false, false,
                                        false,
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .child(name),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(AstraTheme::text_secondary())
                                                    .child(format!(
                                                        "@{} • Входящий запрос дружбы",
                                                        peer.username
                                                    )),
                                            )
                                            .when(!note.is_empty(), |info| {
                                                info.child(
                                                    div()
                                                        .mt_1()
                                                        .px_2()
                                                        .py(px(3.5))
                                                        .rounded(px(8.0))
                                                        .bg(AstraTheme::input_recessed())
                                                        .border_1()
                                                        .border_color(rgba(0xa78bfa33))
                                                        .text_size(px(11.5))
                                                        .text_color(AstraTheme::text_light())
                                                        .child(format!("«{note}»")),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("freq-in-acc-{idx}")))
                                            .px_3()
                                            .py(px(6.5))
                                            .rounded(px(10.0))
                                            .when(!busy, |el| el.cursor_pointer())
                                            .bg(AstraTheme::accent_e2ee())
                                            .hover(|s| s.bg(rgba(0x0ea572ff)))
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::bg_void())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_accept_friend_request(
                                                    req_id_acc.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child("✓ Принять"),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("freq-in-dec-{idx}")))
                                            .px_3()
                                            .py(px(6.5))
                                            .rounded(px(10.0))
                                            .when(!busy, |el| el.cursor_pointer())
                                            .bg(AstraTheme::danger_soft_bg())
                                            .hover(|s| s.bg(rgba(0xef444455)))
                                            .border_1()
                                            .border_color(rgba(0xef444444))
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::danger_text())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.trigger_decline_friend_request(
                                                    req_id_dec.clone(),
                                                    false,
                                                    cx,
                                                );
                                            }))
                                            .child("✕ Отклонить"),
                                    )
                                    .when(!peer_id_blk.is_empty(), |btns| {
                                        btns.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "freq-in-blk-{idx}"
                                                )))
                                                .px(px(9.0))
                                                .py(px(6.5))
                                                .rounded(px(10.0))
                                                .when(!busy, |el| el.cursor_pointer())
                                                .bg(AstraTheme::pill_idle())
                                                .hover(|s| s.bg(AstraTheme::danger_soft_bg()))
                                                .border_1()
                                                .border_color(AstraTheme::divider())
                                                .text_xs()
                                                .text_color(AstraTheme::text_muted())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_block_user(
                                                        peer_id_blk.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("🚫"),
                                        )
                                    }),
                            )
                    })),
            )
        })
        .when(!outgoing.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::EXTRA_BOLD)
                            .text_color(AstraTheme::text_muted())
                            .child(format!("ИСХОДЯЩИЕ ЗАЯВКИ — {}", outgoing.len())),
                    )
                    .children(outgoing.iter().enumerate().map(|(idx, req)| {
                        let peer = req.to_user.clone().unwrap_or_else(|| NexusUser {
                            id: req.user_id.clone(),
                            display_name: "Пользователь".into(),
                            ..Default::default()
                        });
                        let req_id_cancel = req.id.clone();
                        let peer_for_prof = peer.clone();
                        let name = peer.effective_display_name().to_string();
                        let raw_av = peer
                            .custom_avatar_url
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(&peer.avatar);
                        let cached_av =
                            lookup_cached_avatar(Some(&peer), &peer.avatar, &ws.avatar_cache);
                        let note = req.note.trim().to_string();

                        div()
                            .p(px(12.0))
                            .rounded(px(14.0))
                            .bg(AstraTheme::glass_side_bg())
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-out-prof-{idx}")))
                                    .min_w_0()
                                    .flex_1()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(11.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_user_profile(peer_for_prof.clone(), cx);
                                    }))
                                    .child(render_nexus_avatar(
                                        40.0, &peer.id, raw_av, &name, cached_av, false, false,
                                        false,
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .child(name),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(AstraTheme::text_muted())
                                                    .child(format!(
                                                        "@{} • Ожидает подтверждения",
                                                        peer.username
                                                    )),
                                            )
                                            .when(!note.is_empty(), |info| {
                                                info.child(
                                                    div()
                                                        .mt_1()
                                                        .px_2()
                                                        .py(px(3.0))
                                                        .rounded(px(8.0))
                                                        .bg(AstraTheme::input_recessed())
                                                        .text_size(px(11.0))
                                                        .text_color(AstraTheme::text_secondary())
                                                        .child(format!("Заметка: «{note}»")),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-out-cancel-{idx}")))
                                    .flex_shrink_0()
                                    .px_3()
                                    .py(px(6.5))
                                    .rounded(px(10.0))
                                    .when(!busy, |el| el.cursor_pointer())
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::danger_soft_bg()))
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_decline_friend_request(
                                            req_id_cancel.clone(),
                                            true,
                                            cx,
                                        );
                                    }))
                                    .child("Отменить"),
                            )
                    })),
            )
        })
}

fn render_blocked_section(
    ws: &LiveWorkspaceState,
    blocked: &[&BlockedUserItem],
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    if blocked.is_empty() {
        return render_empty_friends_card(
            "🛡️",
            "Заблокированных пользователей нет",
            "Заблокированные пользователи не смогут писать вам в ЛС, звонить или отправлять заявки.",
            false,
            cx,
        );
    }

    let busy = ws.friends_ui.busy;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_2()
                .text_size(px(11.0))
                .font_weight(FontWeight::EXTRA_BOLD)
                .text_color(AstraTheme::text_muted())
                .child(format!("ЗАБЛОКИРОВАННЫЕ — {}", blocked.len())),
        )
        .children(blocked.iter().enumerate().map(|(idx, item)| {
            let user = item
                .user
                .clone()
                .or_else(|| ws.snapshot.users.get(&item.user_id).cloned())
                .unwrap_or_else(|| NexusUser {
                    id: item.user_id.clone(),
                    display_name: "Пользователь".into(),
                    ..Default::default()
                });
            let uid = if !item.user_id.is_empty() {
                item.user_id.clone()
            } else {
                user.id.clone()
            };
            let name = user.effective_display_name().to_string();
            let raw_av = user
                .custom_avatar_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&user.avatar);
            let cached_av = lookup_cached_avatar(Some(&user), &user.avatar, &ws.avatar_cache);

            div()
                .p(px(11.0))
                .rounded(px(14.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(11.0))
                        .child(render_nexus_avatar(
                            38.0, &user.id, raw_av, &name, cached_av, false, false, false,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_muted())
                                        .child(if user.username.is_empty() {
                                            "Заблокирован".to_string()
                                        } else {
                                            format!("@{} • Заблокирован", user.username)
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-unblock-user-{idx}")))
                        .flex_shrink_0()
                        .px_3()
                        .py(px(6.5))
                        .rounded(px(10.0))
                        .when(!busy, |el| el.cursor_pointer())
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::emerald_soft_bg()))
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_unblock_user(uid.clone(), cx);
                        }))
                        .child("Разблокировать"),
                )
        }))
}

fn render_add_friend_section(
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let ui = &ws.friends_ui;
    let user_focused = ui.active_input == Some(FriendsInputField::AddUsername);
    let note_focused = ui.active_input == Some(FriendsInputField::AddNote);
    let note_chars = ui.add_note_draft.chars().count();
    let can_submit = !ui.busy
        && !ui
            .add_username_draft
            .trim()
            .trim_start_matches('@')
            .is_empty();

    div()
        .p_5()
        .rounded(px(18.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(rgba(0xa78bfa48))
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("Добавить в друзья"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child("Введите @username пользователя Astra Nexus и при желании добавьте короткую заметку к запросу."),
                ),
        )
        // @username input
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
                        .child("НИКНЕЙМ ПОЛЬЗОВАТЕЛЯ"),
                )
                .child(
                    div()
                        .id("friends-add-username-input")
                        .px_3()
                        .py(px(10.0))
                        .rounded(px(12.0))
                        .cursor_text()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(if user_focused {
                            AstraTheme::accent_primary()
                        } else {
                            AstraTheme::divider()
                        })
                        .flex()
                        .items_center()
                        .gap_2()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.friends_ui.active_input =
                                        Some(FriendsInputField::AddUsername);
                                    cx.notify();
                                }
                            }),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(rgb(0xc4b5fd))
                                .child("@"),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(13.5))
                                .text_color(if ui.add_username_draft.is_empty() && !user_focused {
                                    AstraTheme::text_muted()
                                } else {
                                    AstraTheme::text_primary()
                                })
                                .child({
                                    let stripped =
                                        ui.add_username_draft.trim_start_matches('@');
                                    if user_focused {
                                        format!("{stripped}▌")
                                    } else if stripped.is_empty() {
                                        "username".to_string()
                                    } else {
                                        stripped.to_string()
                                    }
                                }),
                        ),
                ),
        )
        // Optional Note input (max 120 chars)
        .child(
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
                                .text_color(AstraTheme::text_secondary())
                                .child("ЗАМЕТКА К ЗАПРОСУ (НЕОБЯЗАТЕЛЬНО)"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(if note_chars >= MAX_FRIEND_NOTE_CHARS {
                                    AstraTheme::warn_text()
                                } else {
                                    AstraTheme::text_muted()
                                })
                                .child(format!("{note_chars} / {MAX_FRIEND_NOTE_CHARS}")),
                        ),
                )
                .child(
                    div()
                        .id("friends-add-note-input")
                        .px_3()
                        .py(px(9.0))
                        .rounded(px(12.0))
                        .cursor_text()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(if note_focused {
                            AstraTheme::accent_primary()
                        } else {
                            AstraTheme::divider()
                        })
                        .text_size(px(12.5))
                        .text_color(if ui.add_note_draft.is_empty() && !note_focused {
                            AstraTheme::text_muted()
                        } else {
                            AstraTheme::text_primary()
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.friends_ui.active_input = Some(FriendsInputField::AddNote);
                                    cx.notify();
                                }
                            }),
                        )
                        .child(if note_focused {
                            format!("{}▌", ui.add_note_draft)
                        } else if ui.add_note_draft.is_empty() {
                            "Например: Привет! Играли вместе на сервере Astra".to_string()
                        } else {
                            ui.add_note_draft.clone()
                        }),
                ),
        )
        .when_some(ui.add_notice.as_ref(), |card, (ok, msg)| {
            card.child(
                div()
                    .px_3()
                    .py(px(8.0))
                    .rounded(px(11.0))
                    .bg(if *ok {
                        AstraTheme::emerald_soft_bg()
                    } else {
                        AstraTheme::danger_soft_bg()
                    })
                    .border_1()
                    .border_color(if *ok {
                        rgba(0x10b98155)
                    } else {
                        rgba(0xef444455)
                    })
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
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
                .pt_1()
                .flex()
                .justify_end()
                .child(
                    div()
                        .id("btn-submit-friend-request")
                        .px_4()
                        .py(px(9.0))
                        .rounded(px(12.0))
                        .when(can_submit, |el| {
                            el.cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .shadow(AstraTheme::active_tab_glow())
                        })
                        .when(!can_submit, |el| el.opacity(0.55).bg(AstraTheme::pill_idle()))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_add_friend_from_hub(cx);
                        }))
                        .child(if ui.busy {
                            "⏳ Отправка запроса..."
                        } else {
                            "Отправить запрос дружбы"
                        }),
                ),
        )
}

fn render_empty_friends_card(
    icon: &'static str,
    title: &'static str,
    subtitle: &'static str,
    show_add_cta: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    div()
        .mt_2()
        .p_6()
        .rounded(px(18.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(AstraTheme::divider())
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            div()
                .size(px(48.0))
                .rounded_full()
                .bg(rgba(0x7c3aed24))
                .border_1()
                .border_color(rgba(0xa78bfa38))
                .flex()
                .items_center()
                .justify_center()
                .text_xl()
                .child(icon),
        )
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .text_center()
                .child(title),
        )
        .child(
            div()
                .max_w(px(380.0))
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .text_center()
                .child(subtitle),
        )
        .when(show_add_cta, |card| {
            card.child(
                div()
                    .id("btn-empty-friends-add-cta")
                    .mt_2()
                    .px_4()
                    .py(px(7.5))
                    .rounded(px(11.0))
                    .cursor_pointer()
                    .bg(AstraTheme::accent_primary())
                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                    .shadow(AstraTheme::active_tab_glow())
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.friends_ui.switch_tab(FriendsTab::AddFriend);
                            cx.notify();
                        }
                    }))
                    .child("➕ Добавить в друзья"),
            )
        })
}
