use gpui::{
    Context, FontWeight, KeyDownEvent, MouseButton, SharedString, div, prelude::*, px, rgb, rgba,
};

use astra_core::models::{AdminUserRecord, AdminUserSessionRecord, NexusUser, ServerHealthReport};

use crate::ui::avatar::{
    RoleBadgeVariant, is_staff_role, render_custom_title_badge, render_nexus_avatar,
    render_role_badge,
};
use crate::ui::feedback_view::{FeedbackMode, render_feedback_hub};
use crate::ui::login::copy_text_to_clipboard;
use crate::ui::prefs::{
    edit_text_on_key_down, format_last_seen_label, format_registration_date, unix_ms_to_utc_ymdhms,
};
use crate::ui::settings_modal::SettingsTab;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{
    AppScreen, AstraWorkspaceView, LiveWorkspaceState, compact_origin_display, format_bytes,
    lookup_cached_avatar, short_transport_badge, stabilized_realtime_status, unix_now_ms,
};

const ADMIN_TITLE_SWATCHES: &[&str] = &[
    "#A855F7", "#38BDF8", "#10B981", "#F59E0B", "#EF4444", "#EC4899",
];

pub const ADMIN_DELETE_CONFIRM_TEXT: &str = "Аккаунт, сессии и E2EE-ключи будут удалены без возможности восстановления. По умолчанию логин блокируется на 30 дней (если не включено немедленное освобождение). Это не бан — пользователь сможет зарегистрироваться заново.";

pub const ADMIN_RESET_2FA_CONFIRM_TEXT: &str = "Двухфакторная аутентификация (2FA TOTP) и все активные сессии пользователя будут сброшены. Пользователь сможет войти по паролю и при желании настроить 2FA заново.";

pub fn is_strict_developer_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("developer")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmDeleteUserState {
    pub user_id: String,
    pub display_name: String,
    pub username: String,
    pub release_username_immediately: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmReset2faState {
    pub user_id: String,
    pub display_name: String,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminResetCodeModalState {
    pub user_id: String,
    pub display_name: String,
    pub username: String,
    pub reset_code: String,
    pub expires_at: Option<i64>,
    pub copied: bool,
}

pub fn format_reset_code_expiry(expires_at: Option<i64>, now_ms: i64) -> String {
    let Some(ts) = expires_at.filter(|&v| v > 0) else {
        return "Действует 30 минут (одноразовый)".to_string();
    };
    if ts <= now_ms {
        return "Срок действия кода истёк".to_string();
    }
    let remaining_mins = (((ts - now_ms) + 59_999) / 60_000).max(1);
    let (_, _, _, hh, mm, _) = unix_ms_to_utc_ymdhms(ts);
    format!("Действует ~{remaining_mins} мин. (до {hh:02}:{mm:02} UTC)")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdminTab {
    #[default]
    Members,
    Fixes,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminInputField {
    Search,
    TitleDraft,
}

#[derive(Debug, Clone, Default)]
pub struct AdminModalState {
    pub open: bool,
    pub active_tab: AdminTab,
    pub search: String,
    pub refreshing: bool,
    pub active_input: Option<AdminInputField>,
    pub expanded_ips_user_id: Option<String>,
    pub title_editing_user_id: Option<String>,
    pub title_draft: String,
    pub title_color_draft: String,
    pub hide_role_badge_draft: bool,
    pub action_notice: Option<(bool, String)>,
    pub admin_users: Vec<AdminUserRecord>,
    pub admin_users_loading: bool,
    pub admin_users_error: Option<String>,
    pub busy_user_id: Option<String>,
    pub confirm_delete_user: Option<ConfirmDeleteUserState>,
    pub confirm_reset_2fa: Option<ConfirmReset2faState>,
    pub reset_code_modal: Option<AdminResetCodeModalState>,
}

impl AdminModalState {
    pub fn open_tab(&mut self, tab: AdminTab) {
        self.open = true;
        self.active_tab = tab;
        self.active_input = None;
        self.action_notice = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.active_input = None;
        self.title_editing_user_id = None;
        self.confirm_delete_user = None;
        self.confirm_reset_2fa = None;
        self.reset_code_modal = None;
    }

    pub fn show_reset_code_modal(&mut self, modal: AdminResetCodeModalState) {
        self.active_input = None;
        self.reset_code_modal = Some(modal);
    }

    pub fn dismiss_reset_code_modal(&mut self) {
        self.reset_code_modal = None;
    }

    pub fn mark_reset_code_copied(&mut self) {
        if let Some(ref mut modal) = self.reset_code_modal {
            modal.copied = true;
        }
    }

    pub fn request_delete_user(&mut self, user: &NexusUser) {
        self.active_input = None;
        self.confirm_delete_user = Some(ConfirmDeleteUserState {
            user_id: user.id.clone(),
            display_name: user.effective_display_name().to_string(),
            username: user.username.clone(),
            release_username_immediately: false,
        });
    }

    pub fn cancel_delete_user(&mut self) {
        self.confirm_delete_user = None;
    }

    pub fn request_reset_2fa(&mut self, user: &NexusUser) {
        self.active_input = None;
        self.confirm_reset_2fa = Some(ConfirmReset2faState {
            user_id: user.id.clone(),
            display_name: user.effective_display_name().to_string(),
            username: user.username.clone(),
        });
    }

    pub fn cancel_reset_2fa(&mut self) {
        self.confirm_reset_2fa = None;
    }

    pub fn remove_user(&mut self, user_id: &str) {
        self.admin_users.retain(|r| r.user.id != user_id);
        if self.expanded_ips_user_id.as_deref() == Some(user_id) {
            self.expanded_ips_user_id = None;
        }
        if self.title_editing_user_id.as_deref() == Some(user_id) {
            self.title_editing_user_id = None;
            self.title_draft.clear();
            self.title_color_draft.clear();
            self.hide_role_badge_draft = false;
            if self.active_input == Some(AdminInputField::TitleDraft) {
                self.active_input = None;
            }
        }
        if self.busy_user_id.as_deref() == Some(user_id) {
            self.busy_user_id = None;
        }
        if self
            .confirm_delete_user
            .as_ref()
            .is_some_and(|c| c.user_id == user_id)
        {
            self.confirm_delete_user = None;
        }
        if self
            .confirm_reset_2fa
            .as_ref()
            .is_some_and(|c| c.user_id == user_id)
        {
            self.confirm_reset_2fa = None;
        }
        if self
            .reset_code_modal
            .as_ref()
            .is_some_and(|m| m.user_id == user_id)
        {
            self.reset_code_modal = None;
        }
    }

    pub fn toggle_ips_drawer(&mut self, user_id: &str) {
        if self.expanded_ips_user_id.as_deref() == Some(user_id) {
            self.expanded_ips_user_id = None;
        } else {
            self.expanded_ips_user_id = Some(user_id.to_string());
        }
    }

    pub fn begin_title_edit(&mut self, user_id: &str, existing_title: Option<&str>) {
        if self.title_editing_user_id.as_deref() == Some(user_id) {
            self.title_editing_user_id = None;
            self.title_draft.clear();
            self.title_color_draft.clear();
            self.hide_role_badge_draft = false;
            if self.active_input == Some(AdminInputField::TitleDraft) {
                self.active_input = None;
            }
        } else {
            self.title_editing_user_id = Some(user_id.to_string());
            self.title_draft = existing_title.unwrap_or("").to_string();
            self.active_input = Some(AdminInputField::TitleDraft);
        }
    }

    pub fn seed_title_meta(&mut self, color: Option<&str>, hide_role_badge: Option<bool>) {
        self.title_color_draft = color.unwrap_or("").trim().to_string();
        self.hide_role_badge_draft = hide_role_badge.unwrap_or(false);
    }

    pub fn filtered_members<'a>(
        &'a self,
        ws: &'a LiveWorkspaceState,
    ) -> Vec<(&'a NexusUser, &'a [AdminUserSessionRecord], bool)> {
        let q = self.search.trim().to_lowercase();
        let me_id = ws
            .snapshot
            .current_user_id
            .as_deref()
            .or_else(|| ws.snapshot.current_user.as_ref().map(|u| u.id.as_str()))
            .unwrap_or("");
        let matches_query = |u: &NexusUser| {
            q.is_empty()
                || u.effective_display_name().to_lowercase().contains(&q)
                || u.username.to_lowercase().contains(&q)
                || u.id.to_lowercase().contains(&q)
                || u.custom_title
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&q)
        };
        let mut users: Vec<(&NexusUser, &[AdminUserSessionRecord], bool)> =
            if !self.admin_users.is_empty() {
                self.admin_users
                    .iter()
                    .filter(|r| matches_query(&r.user))
                    .map(|r| (&r.user, r.sessions.as_slice(), r.totp_enabled))
                    .collect()
            } else {
                ws.snapshot
                    .users
                    .values()
                    .filter(|u| matches_query(u))
                    .map(|u| (u, &[][..], false))
                    .collect()
            };
        users.sort_by(|(a, _, _), (b, _, _)| {
            let a_staff = is_staff_role(&a.role);
            let b_staff = is_staff_role(&b.role);
            let a_on = a.id == me_id || ws.snapshot.is_user_online(&a.id);
            let b_on = b.id == me_id || ws.snapshot.is_user_online(&b.id);
            b_staff
                .cmp(&a_staff)
                .then_with(|| b_on.cmp(&a_on))
                .then_with(|| {
                    a.effective_display_name()
                        .to_lowercase()
                        .cmp(&b.effective_display_name().to_lowercase())
                })
        });
        users
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> bool {
        if !self.open {
            return false;
        }
        if event.keystroke.key.as_str() == "escape" {
            if self.reset_code_modal.is_some() {
                self.dismiss_reset_code_modal();
            } else if self.confirm_delete_user.is_some() {
                self.cancel_delete_user();
            } else if self.confirm_reset_2fa.is_some() {
                self.cancel_reset_2fa();
            } else if self.active_input.is_some() {
                self.active_input = None;
            } else if self.title_editing_user_id.is_some() {
                self.title_editing_user_id = None;
            } else {
                self.close();
            }
            return true;
        }
        match self.active_input {
            Some(AdminInputField::Search) => {
                edit_text_on_key_down(&mut self.search, event, 80, false, cx)
            }
            Some(AdminInputField::TitleDraft) => {
                edit_text_on_key_down(&mut self.title_draft, event, 28, false, cx)
            }
            None => true,
        }
    }
}

pub fn render_admin_modal(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let me_opt = ws.snapshot.current_user.as_ref();
    let me_id = ws
        .snapshot
        .current_user_id
        .as_deref()
        .or_else(|| me_opt.map(|u| u.id.as_str()))
        .unwrap_or("");
    let me_role = me_opt.map(|u| u.role.as_str()).unwrap_or("user");
    let st = &ws.admin_modal;

    let card_inner = if !is_staff_role(me_role) {
        div()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(AstraTheme::danger_text())
                    .child("Доступ запрещён"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_secondary())
                    .child("Админ-панель доступна только администраторам и разработчикам."),
            )
    } else {
        let total_users = ws.snapshot.users.len();
        let online_users = ws.snapshot.online_user_ids.len();
        let dev_unread = ws.feedback.unread_for_developer();

        let body: gpui::AnyElement = match st.active_tab {
            AdminTab::Members => render_members_tab(ws, me_id, me_role, cx).into_any_element(),
            AdminTab::Fixes => render_feedback_hub(ws, FeedbackMode::Developer, true, cx),
            AdminTab::Server => render_server_tab(view, ws, cx).into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            // Header
            .child(
                div()
                    .px_5()
                    .py(px(14.0))
                    .border_b_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .size(px(32.0))
                                    .rounded(px(10.0))
                                    .bg(AstraTheme::brand_badge_bg())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_sm()
                                    .child("⚡"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::EXTRA_BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child("Админ-панель Astra Nexus"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(AstraTheme::text_secondary())
                                            .child(format!(
                                                "Участников: {total_users} • Онлайн: {online_users}"
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-admin-refresh")
                                    .px_3()
                                    .py(px(6.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_admin_refresh(cx);
                                    }))
                                    .child(if st.refreshing {
                                        "⏳ Синхронизация..."
                                    } else {
                                        "🔄 Обновить"
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-close-admin")
                                    .size(px(30.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(AstraTheme::text_light())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.admin_modal.close();
                                            cx.notify();
                                        }
                                    }))
                                    .child("✕"),
                            ),
                    ),
            )
            // Navigation Tabs
            .child(
                div()
                    .px_5()
                    .py_2()
                    .border_b_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(render_admin_tab_btn(
                        "admin-tab-members",
                        AdminTab::Members,
                        &format!("👥 Участники ({total_users})"),
                        0,
                        st.active_tab == AdminTab::Members,
                        cx,
                    ))
                    .child(render_admin_tab_btn(
                        "admin-tab-fixes",
                        AdminTab::Fixes,
                        "🛠️ Исправления",
                        dev_unread,
                        st.active_tab == AdminTab::Fixes,
                        cx,
                    ))
                    .child(render_admin_tab_btn(
                        "admin-tab-server",
                        AdminTab::Server,
                        "📊 Сервер и аудит",
                        0,
                        st.active_tab == AdminTab::Server,
                        cx,
                    )),
            )
            // Body
            .child(div().flex_1().min_h_0().p_5().flex().flex_col().child(body))
    };

    let mut root = div()
        .id("admin-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("admin-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.admin_modal.close();
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("admin-modal-card")
                .relative()
                .occlude()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .w(px(860.0))
                .h(px(660.0))
                .rounded(px(24.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(24.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(card_inner),
        );
    if let Some(ref confirm) = st.confirm_delete_user {
        let confirm_busy = st.busy_user_id.as_deref() == Some(confirm.user_id.as_str());
        root = root.child(render_delete_user_confirm_modal(confirm, confirm_busy, cx));
    }
    if let Some(ref confirm_2fa) = st.confirm_reset_2fa {
        let confirm_busy = st.busy_user_id.as_deref() == Some(confirm_2fa.user_id.as_str());
        root = root.child(render_reset_2fa_confirm_modal(
            confirm_2fa,
            confirm_busy,
            cx,
        ));
    }
    if let Some(ref reset_modal) = st.reset_code_modal {
        root = root.child(render_reset_code_modal(reset_modal, unix_now_ms(), cx));
    }
    root.into_any_element()
}

fn render_reset_code_modal(
    modal: &AdminResetCodeModalState,
    now_ms: i64,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let user_line = if modal.username.trim().is_empty() {
        format!("{} • ID: {}", modal.display_name, modal.user_id)
    } else {
        format!(
            "{} (@{}) • ID: {}",
            modal.display_name,
            modal.username.trim(),
            modal.user_id
        )
    };
    let expiry_text = format_reset_code_expiry(modal.expires_at, now_ms);
    let code_for_copy = modal.reset_code.clone();

    div()
        .id("admin-reset-code-overlay")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("admin-reset-code-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.admin_modal.dismiss_reset_code_modal();
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("admin-reset-code-card")
                .relative()
                .occlude()
                .w(px(470.0))
                .max_w(px(520.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🔑")
                                .child("Одноразовый код сброса пароля"),
                        )
                        .child(
                            div()
                                .id("btn-close-admin-reset-code")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.dismiss_reset_code_modal();
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(user_line),
                )
                .child(
                    div()
                        .p(px(14.0))
                        .rounded(px(14.0))
                        .bg(rgba(0x7c3aed24))
                        .border_1()
                        .border_color(rgba(0xa78bfa70))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(18.0))
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(modal.reset_code.clone()),
                        )
                        .child(
                            div()
                                .id("btn-copy-admin-reset-code")
                                .flex_shrink_0()
                                .px_3()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if modal.copied {
                                    AstraTheme::accent_e2ee()
                                } else {
                                    AstraTheme::accent_primary()
                                })
                                .hover(|s| s.opacity(0.92))
                                .shadow(AstraTheme::active_tab_glow())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(if modal.copied {
                                    AstraTheme::bg_void()
                                } else {
                                    AstraTheme::text_primary()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    copy_text_to_clipboard(&code_for_copy, cx);
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.mark_reset_code_copied();
                                        cx.notify();
                                    }
                                }))
                                .child(if modal.copied {
                                    "✓ Скопировано"
                                } else {
                                    "📋 Скопировать"
                                }),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(10.0))
                        .bg(AstraTheme::emerald_soft_bg())
                        .border_1()
                        .border_color(AstraTheme::accent_e2ee())
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::emerald_text())
                                .child(expiry_text),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(AstraTheme::text_secondary())
                                .child("Передайте код пользователю. На сервере хранится только хэш кода — повторно посмотреть его нельзя, а новый запрос отменит этот код."),
                        ),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .id("btn-done-admin-reset-code")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::glass_contour())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.dismiss_reset_code_modal();
                                        cx.notify();
                                    }
                                }))
                                .child("Готово"),
                        ),
                ),
        )
        .into_any_element()
}

fn render_delete_user_confirm_modal(
    confirm: &ConfirmDeleteUserState,
    is_busy: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let target_uid = confirm.user_id.clone();
    let release_now = confirm.release_username_immediately;
    let user_line = if confirm.username.trim().is_empty() {
        format!("{} • ID: {}", confirm.display_name, confirm.user_id)
    } else {
        format!(
            "{} (@{}) • ID: {}",
            confirm.display_name,
            confirm.username.trim(),
            confirm.user_id
        )
    };

    div()
        .id("admin-delete-confirm-overlay")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("admin-delete-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if is_busy {
                        return;
                    }
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.admin_modal.cancel_delete_user();
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("admin-delete-confirm-card")
                .relative()
                .occlude()
                .w(px(460.0))
                .max_w(px(520.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🗑️")
                                .child("Удалить аккаунт?"),
                        )
                        .child(
                            div()
                                .id("btn-close-admin-delete-confirm")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_busy {
                                        return;
                                    }
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.cancel_delete_user();
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(user_line),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_light())
                        .child(ADMIN_DELETE_CONFIRM_TEXT),
                )
                .child(
                    div()
                        .id("btn-toggle-delete-release-username")
                        .px_3()
                        .py_2()
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .bg(AstraTheme::input_recessed())
                        .hover(|s| s.bg(AstraTheme::hover_row()))
                        .border_1()
                        .border_color(if release_now {
                            AstraTheme::accent_danger()
                        } else {
                            AstraTheme::divider()
                        })
                        .flex()
                        .items_center()
                        .gap_2()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_busy {
                                return;
                            }
                            if let AppScreen::Workspace(ref mut w) = this.screen
                                && let Some(ref mut c) = w.admin_modal.confirm_delete_user
                            {
                                c.release_username_immediately = !c.release_username_immediately;
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(if release_now {
                                    AstraTheme::accent_danger()
                                } else {
                                    AstraTheme::text_muted()
                                })
                                .bg(if release_now {
                                    AstraTheme::accent_danger()
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(if release_now { "✓" } else { "" }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child("Освободить логин сразу (без 30-дневного карантина)"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child("Enter — удалить • Esc — отмена"),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-cancel-admin-delete-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::glass_contour())
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_busy {
                                        return;
                                    }
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.cancel_delete_user();
                                        cx.notify();
                                    }
                                }))
                                .child("Отмена"),
                        )
                        .child(
                            div()
                                .id("btn-submit-admin-delete-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_danger())
                                .when(is_busy, |el| el.opacity(0.65))
                                .when(!is_busy, |el| el.hover(|s| s.opacity(0.9)))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_busy {
                                        this.trigger_admin_delete_user(
                                            target_uid.clone(),
                                            release_now,
                                            cx,
                                        );
                                    }
                                }))
                                .child(if is_busy {
                                    "⏳ Удаление..."
                                } else {
                                    "Удалить аккаунт"
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_reset_2fa_confirm_modal(
    confirm: &ConfirmReset2faState,
    is_busy: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let target_uid = confirm.user_id.clone();
    let user_line = if confirm.username.trim().is_empty() {
        format!("{} • ID: {}", confirm.display_name, confirm.user_id)
    } else {
        format!(
            "{} (@{}) • ID: {}",
            confirm.display_name,
            confirm.username.trim(),
            confirm.user_id
        )
    };

    div()
        .id("admin-reset-2fa-confirm-overlay")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("admin-reset-2fa-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if is_busy {
                        return;
                    }
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.admin_modal.cancel_reset_2fa();
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("admin-reset-2fa-confirm-card")
                .relative()
                .occlude()
                .w(px(460.0))
                .max_w(px(520.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🔓")
                                .child("Сбросить 2FA пользователя?"),
                        )
                        .child(
                            div()
                                .id("btn-close-admin-reset-2fa-confirm")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_busy {
                                        return;
                                    }
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.cancel_reset_2fa();
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(user_line),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_light())
                        .child(ADMIN_RESET_2FA_CONFIRM_TEXT),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child("Enter — сбросить 2FA • Esc — отмена"),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-cancel-admin-reset-2fa-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::glass_contour())
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_busy {
                                        return;
                                    }
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.cancel_reset_2fa();
                                        cx.notify();
                                    }
                                }))
                                .child("Отмена"),
                        )
                        .child(
                            div()
                                .id("btn-submit-admin-reset-2fa-confirm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_danger())
                                .when(is_busy, |el| el.opacity(0.65))
                                .when(!is_busy, |el| el.hover(|s| s.opacity(0.9)))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_busy {
                                        this.trigger_admin_reset_user_2fa(target_uid.clone(), cx);
                                    }
                                }))
                                .child(if is_busy {
                                    "⏳ Сброс..."
                                } else {
                                    "Сбросить 2FA"
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_admin_tab_btn(
    id: &'static str,
    tab: AdminTab,
    label: &str,
    badge: usize,
    active: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py(px(6.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if active {
            AstraTheme::active_channel_bg()
        } else {
            AstraTheme::pill_idle()
        })
        .border_1()
        .border_color(if active {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .hover(|s| s.bg(AstraTheme::pill_hover()))
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_xs()
        .font_weight(if active {
            FontWeight::BOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(AstraTheme::text_primary())
        .on_click(cx.listener(move |this, _, _, cx| {
            if let AppScreen::Workspace(ref mut w) = this.screen {
                w.admin_modal.active_tab = tab;
                w.admin_modal.active_input = None;
            }
            match tab {
                AdminTab::Members => this.trigger_load_admin_users(cx),
                AdminTab::Server => this.trigger_load_server_health(cx),
                AdminTab::Fixes => this.trigger_load_feedback(cx),
            }
        }))
        .child(label.to_string())
        .when(badge > 0, |el| {
            el.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(AstraTheme::danger_text())
                    .text_size(px(10.0))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(AstraTheme::bg_void())
                    .child(if badge > 99 {
                        "99+".to_string()
                    } else {
                        badge.to_string()
                    }),
            )
        })
}

fn render_members_tab(
    ws: &LiveWorkspaceState,
    me_id: &str,
    me_role: &str,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let me_is_strict_dev = is_strict_developer_role(me_role);
    let st = &ws.admin_modal;
    let is_search_active = st.active_input == Some(AdminInputField::Search);
    let members = st.filtered_members(ws);
    let now_ms = unix_now_ms();

    let mut root = div().flex_1().min_h_0().flex().flex_col().gap_3();

    // Search + status notice
    root = root.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .id("admin-members-search")
                    .flex_1()
                    .px_3()
                    .py(px(7.0))
                    .rounded(px(12.0))
                    .cursor_text()
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(if is_search_active {
                        AstraTheme::accent_primary()
                    } else {
                        AstraTheme::divider()
                    })
                    .text_xs()
                    .text_color(if st.search.is_empty() {
                        AstraTheme::text_muted()
                    } else {
                        AstraTheme::text_primary()
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.admin_modal.active_input = Some(AdminInputField::Search);
                            cx.notify();
                        }
                    }))
                    .child(if st.search.is_empty() {
                        "🔍 Поиск участника по имени, @username, ID или титулу...".to_string()
                    } else if is_search_active {
                        format!("🔍 {}│", st.search)
                    } else {
                        format!("🔍 {}", st.search)
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(AstraTheme::text_secondary())
                    .child(if st.admin_users_loading {
                        format!("Загрузка... ({})", members.len())
                    } else {
                        format!("Найдено: {}", members.len())
                    }),
            ),
    );

    if let Some(ref err) = st.admin_users_error {
        root = root.child(
            div()
                .px_3()
                .py(px(6.0))
                .rounded(px(10.0))
                .bg(AstraTheme::warn_soft_bg())
                .border_1()
                .border_color(rgba(0xf59e0b55))
                .text_size(px(11.0))
                .text_color(AstraTheme::warn_text())
                .child(format!(
                    "Не удалось загрузить /api/admin/users (показан локальный кэш): {err}"
                )),
        );
    }

    if let Some((is_err, ref msg)) = st.action_notice {
        root = root.child(
            div()
                .px_3()
                .py(px(6.0))
                .rounded(px(10.0))
                .bg(if is_err {
                    AstraTheme::warn_soft_bg()
                } else {
                    AstraTheme::emerald_soft_bg()
                })
                .border_1()
                .border_color(if is_err {
                    rgba(0xf59e0b66)
                } else {
                    AstraTheme::accent_e2ee()
                })
                .text_size(px(11.0))
                .text_color(if is_err {
                    AstraTheme::warn_text()
                } else {
                    AstraTheme::emerald_text()
                })
                .child(msg.clone()),
        );
    }

    let mut list = div()
        .id("admin-members-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2();

    if members.is_empty() {
        list = list.child(
            div()
                .p_5()
                .rounded(px(14.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::card_border())
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .child("По заданному поиску участники не найдены."),
        );
        return root.child(list);
    }

    for (idx, (user, sessions, totp_enabled)) in members.into_iter().enumerate() {
        let is_self = !me_id.is_empty() && user.id == me_id;
        let is_busy = st.busy_user_id.as_deref() == Some(user.id.as_str());
        let online = is_self || ws.snapshot.is_user_online(&user.id);
        let display_name = user.effective_display_name().to_string();
        let raw_av = user
            .custom_avatar_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&user.avatar);
        let cached_av = lookup_cached_avatar(Some(user), &user.avatar, &ws.avatar_cache);
        let hide_badge = user.hide_role_badge.unwrap_or(false);
        let reg = format_registration_date(user.created_at);
        let seen = format_last_seen_label(online, user.last_seen, now_ms);

        let prof_user = user.clone();
        let del_user = user.clone();
        let reset2fa_user = user.clone();
        let uid_ips = user.id.clone();
        let uid_title = user.id.clone();
        let existing_title = user.custom_title.clone();
        let existing_title_color = user.custom_title_color.clone();
        let existing_hide_badge = user.hide_role_badge;
        let uid_title_save = user.id.clone();
        let uid_role = user.id.clone();
        let next_role = if user.role.eq_ignore_ascii_case("moderator") {
            "user".to_string()
        } else {
            "moderator".to_string()
        };
        let is_dev_target = user.role.eq_ignore_ascii_case("developer");
        let uid_ban = user.id.clone();
        let uid_reset = user.id.clone();
        let display_name_reset = display_name.clone();
        let username_reset = user.username.clone();
        let was_banned = user.is_banned;

        let ips_open = st.expanded_ips_user_id.as_deref() == Some(user.id.as_str());
        let title_open = st.title_editing_user_id.as_deref() == Some(user.id.as_str());

        let mut header_left = div()
            .id(SharedString::from(format!("adm-user-prof-{idx}")))
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_user_profile(prof_user.clone(), cx);
            }))
            .child(render_nexus_avatar(
                36.0,
                &user.id,
                raw_av,
                &display_name,
                cached_av,
                true,
                online,
                false,
            ));

        let mut name_line = div().flex().flex_wrap().items_center().gap(px(6.0)).child(
            div()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .child(display_name),
        );
        if let Some(rb) = render_role_badge(&user.role, hide_badge, RoleBadgeVariant::Pill) {
            name_line = name_line.child(rb);
        }
        if let Some(tb) = render_custom_title_badge(
            user.custom_title.as_deref(),
            user.custom_title_color.as_deref(),
        ) {
            name_line = name_line.child(tb);
        }
        if user.is_banned {
            name_line = name_line.child(
                div()
                    .px_2()
                    .py(px(1.5))
                    .rounded_full()
                    .bg(rgba(0xef444438))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::danger_text())
                    .child("🚫 Забанен"),
            );
        }
        if totp_enabled {
            name_line = name_line.child(
                div()
                    .px_2()
                    .py(px(1.5))
                    .rounded_full()
                    .bg(AstraTheme::emerald_soft_bg())
                    .border_1()
                    .border_color(rgba(0x10b98155))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::emerald_text())
                    .child("🔐 2FA"),
            );
        }

        header_left = header_left.child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(name_line)
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_secondary())
                        .child(format!(
                            "@{} • ID: {} • Рег: {} • {}",
                            user.username, user.id, reg, seen
                        )),
                ),
        );

        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(5.0))
            .child(
                div()
                    .id(SharedString::from(format!("adm-ips-{idx}")))
                    .px_2()
                    .py(px(4.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(if ips_open {
                        AstraTheme::active_channel_bg()
                    } else {
                        AstraTheme::pill_idle()
                    })
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .text_size(px(11.0))
                    .text_color(AstraTheme::text_primary())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.admin_modal.toggle_ips_drawer(&uid_ips);
                            cx.notify();
                        }
                    }))
                    .child("🌐 IP / сессии"),
            )
            .child(
                div()
                    .id(SharedString::from(format!("adm-title-{idx}")))
                    .px_2()
                    .py(px(4.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(if title_open {
                        AstraTheme::active_channel_bg()
                    } else {
                        AstraTheme::pill_idle()
                    })
                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                    .text_size(px(11.0))
                    .text_color(AstraTheme::text_primary())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.admin_modal
                                .begin_title_edit(&uid_title, existing_title.as_deref());
                            if w.admin_modal.title_editing_user_id.as_deref()
                                == Some(uid_title.as_str())
                            {
                                w.admin_modal.seed_title_meta(
                                    existing_title_color.as_deref(),
                                    existing_hide_badge,
                                );
                            }
                            cx.notify();
                        }
                    }))
                    .child("🏷️ Титул"),
            );

        if !is_self {
            if !is_dev_target {
                let role_btn_label = if next_role == "moderator" {
                    "🛡️ Дать MOD"
                } else {
                    "👤 Снять MOD"
                };
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("adm-role-{idx}")))
                        .px_2()
                        .py(px(4.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !is_busy {
                                this.trigger_admin_set_role(
                                    uid_role.clone(),
                                    next_role.clone(),
                                    cx,
                                );
                            }
                        }))
                        .child(role_btn_label),
                );
            }
            actions = actions.child(
                div()
                    .id(SharedString::from(format!("adm-ban-{idx}")))
                    .px_2()
                    .py(px(4.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(if was_banned {
                        AstraTheme::emerald_soft_bg()
                    } else {
                        AstraTheme::warn_soft_bg()
                    })
                    .border_1()
                    .border_color(if was_banned {
                        AstraTheme::accent_e2ee()
                    } else {
                        rgba(0xf59e0b55)
                    })
                    .text_size(px(11.0))
                    .text_color(if was_banned {
                        AstraTheme::emerald_text()
                    } else {
                        AstraTheme::warn_text()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !is_busy {
                            this.trigger_admin_toggle_ban(uid_ban.clone(), !was_banned, cx);
                        }
                    }))
                    .child(if is_busy {
                        "⏳..."
                    } else if was_banned {
                        "✅ Разбанить"
                    } else {
                        "🚫 Бан"
                    }),
            );
            if !is_dev_target {
                if me_is_strict_dev && totp_enabled {
                    actions = actions.child(
                        div()
                            .id(SharedString::from(format!("adm-reset-2fa-{idx}")))
                            .px_2()
                            .py(px(4.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::warn_soft_bg())
                            .hover(|s| s.bg(rgba(0xf59e0b38)))
                            .border_1()
                            .border_color(rgba(0xf59e0b55))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(AstraTheme::warn_text())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if is_busy {
                                    return;
                                }
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.admin_modal.request_reset_2fa(&reset2fa_user);
                                    cx.notify();
                                }
                            }))
                            .child(if is_busy {
                                "⏳..."
                            } else {
                                "🔓 Сбросить 2FA"
                            }),
                    );
                }
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("adm-reset-code-{idx}")))
                        .px_2()
                        .py(px(4.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                        .border_1()
                        .border_color(rgba(0xa78bfa55))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::accent_primary_light())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !is_busy {
                                this.trigger_admin_create_reset_code(
                                    uid_reset.clone(),
                                    display_name_reset.clone(),
                                    username_reset.clone(),
                                    cx,
                                );
                            }
                        }))
                        .child(if is_busy {
                            "⏳..."
                        } else {
                            "🔑 Код сброса"
                        }),
                );
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("adm-del-{idx}")))
                        .px_2()
                        .py(px(4.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(rgba(0xef444422))
                        .hover(|s| s.bg(rgba(0xef444438)))
                        .border_1()
                        .border_color(rgba(0xef444466))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::danger_text())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_busy {
                                return;
                            }
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.admin_modal.request_delete_user(&del_user);
                                cx.notify();
                            }
                        }))
                        .child(if is_busy {
                            "⏳..."
                        } else {
                            "🗑️ Удалить"
                        }),
                );
            }
        }

        let mut card = div()
            .id(SharedString::from(format!("adm-member-row-{idx}")))
            .p_3()
            .rounded(px(14.0))
            .bg(AstraTheme::glass_side_bg())
            .border_1()
            .border_color(AstraTheme::card_border())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(header_left)
                    .child(actions),
            );

        if ips_open {
            let mut ips_box = div()
                .p_3()
                .rounded(px(10.0))
                .bg(AstraTheme::input_recessed())
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(format!("🌐 Сессии и IP ({} записей)", sessions.len())),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_secondary())
                        .child(format!(
                            "Статус: {} • P-256 E2EE ключей: {}",
                            seen,
                            user.e2ee_public_keys
                                .len()
                                .max(usize::from(user.e2ee_public_key.is_some()))
                        )),
                );
            if sessions.is_empty() {
                ips_box = ips_box.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(AstraTheme::text_muted())
                        .child(if st.admin_users_loading {
                            "Загрузка активных сессий с сервера..."
                        } else {
                            "Активных сессий и IP в журнале пользователя нет."
                        }),
                );
            } else {
                for sess in sessions {
                    let s_seen = format_last_seen_label(
                        false,
                        (sess.last_seen > 0).then_some(sess.last_seen),
                        now_ms,
                    );
                    let dev = if sess.device_info.trim().is_empty() {
                        "Устройство не указано"
                    } else {
                        sess.device_info.trim()
                    };
                    let ip_str = if sess.ip.trim().is_empty() {
                        "—"
                    } else {
                        sess.ip.trim()
                    };
                    ips_box = ips_box.child(
                        div()
                            .px_2()
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(AstraTheme::bg_void())
                            .border_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .child(format!("{ip_str} • {dev}")),
                            )
                            .child(div().text_color(AstraTheme::text_muted()).child(s_seen)),
                    );
                }
            }
            card = card.child(ips_box);
        }

        if title_open {
            let is_title_input_active = st.active_input == Some(AdminInputField::TitleDraft);
            card = card.child(
                div()
                    .p_2()
                    .rounded(px(10.0))
                    .bg(AstraTheme::input_recessed())
                    .border_1()
                    .border_color(AstraTheme::divider())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id(SharedString::from(format!("adm-title-inp-{idx}")))
                                    .min_w(px(180.0))
                                    .flex_1()
                                    .px_3()
                                    .py(px(5.0))
                                    .rounded(px(8.0))
                                    .cursor_text()
                                    .bg(AstraTheme::bg_void())
                                    .border_1()
                                    .border_color(if is_title_input_active {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    })
                                    .text_xs()
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.admin_modal.active_input =
                                                Some(AdminInputField::TitleDraft);
                                            cx.notify();
                                        }
                                    }))
                                    .child(if st.title_draft.is_empty() {
                                        "Введите новый титул (пусто = сбросить)...".to_string()
                                    } else if is_title_input_active {
                                        format!("{}│", st.title_draft)
                                    } else {
                                        st.title_draft.clone()
                                    }),
                            )
                            .children(ADMIN_TITLE_SWATCHES.iter().enumerate().map(|(ci, hex)| {
                                let h_str = (*hex).to_string();
                                let active = st.title_color_draft.eq_ignore_ascii_case(hex);
                                let raw_hex =
                                    u32::from_str_radix(&hex[1..], 16).unwrap_or(0xa855f7);
                                div()
                                    .id(SharedString::from(format!("adm-title-col-{idx}-{ci}")))
                                    .size(px(20.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(rgb(raw_hex))
                                    .border_2()
                                    .border_color(if active {
                                        AstraTheme::text_primary()
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.admin_modal.title_color_draft = h_str.clone();
                                            cx.notify();
                                        }
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .id(SharedString::from(format!("adm-hide-badge-{idx}")))
                                    .px_2()
                                    .py(px(4.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(if st.hide_role_badge_draft {
                                        AstraTheme::active_channel_bg()
                                    } else {
                                        AstraTheme::pill_idle()
                                    })
                                    .border_1()
                                    .border_color(if st.hide_role_badge_draft {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::divider()
                                    })
                                    .text_size(px(11.0))
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.admin_modal.hide_role_badge_draft =
                                                !w.admin_modal.hide_role_badge_draft;
                                            cx.notify();
                                        }
                                    }))
                                    .child(if st.hide_role_badge_draft {
                                        "🙈 Плашка роли скрыта"
                                    } else {
                                        "👁️ Плашка роли видна"
                                    }),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("adm-title-save-{idx}")))
                                    .px_3()
                                    .py(px(5.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_busy {
                                            return;
                                        }
                                        let (draft, color, hide_badge) =
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                let d =
                                                    w.admin_modal.title_draft.trim().to_string();
                                                let c = w
                                                    .admin_modal
                                                    .title_color_draft
                                                    .trim()
                                                    .to_string();
                                                let h = w.admin_modal.hide_role_badge_draft;
                                                w.admin_modal.title_editing_user_id = None;
                                                w.admin_modal.active_input = None;
                                                (d, c, h)
                                            } else {
                                                return;
                                            };
                                        this.trigger_admin_set_title(
                                            uid_title_save.clone(),
                                            draft,
                                            (!color.is_empty()).then_some(color),
                                            Some(hide_badge),
                                            cx,
                                        );
                                    }))
                                    .child(if is_busy {
                                        "⏳..."
                                    } else {
                                        "Сохранить"
                                    }),
                            ),
                    ),
            );
        }

        list = list.child(card);
    }

    root.child(list)
}

fn render_server_tab(
    view: &AstraWorkspaceView,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let snap = &ws.snapshot;
    let total_msgs: usize = snap.messages_by_channel.values().map(Vec::len).sum();
    let voice_rooms = snap.voice_states.values().filter(|v| !v.is_empty()).count();
    let (_rt_connected, rt_transport_label) = stabilized_realtime_status(
        snap.realtime_connected,
        &snap.realtime_transport,
        ws.last_realtime_connected_ms,
        &ws.last_realtime_transport,
        unix_now_ms(),
    );
    let e2ee_peers = snap
        .users
        .values()
        .filter(|u| {
            !u.e2ee_public_keys.is_empty()
                || u.e2ee_public_key
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        })
        .count();

    div()
        .id("admin-server-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .p_4()
                .rounded(px(16.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::card_border())
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("📊 Состояние узла и телеметрия сессии"),
                )
                .child(
                    div().grid().grid_cols(3).gap_2().children(
                        [
                            ("Узел", compact_origin_display(&view.active_origin)),
                            (
                                "Транспорт",
                                short_transport_badge(
                                    view.probe_in_flight,
                                    view.route_16k_capped,
                                    &rt_transport_label,
                                )
                                .to_string(),
                            ),
                            (
                                "16КБ Anti-TSPU",
                                if view.route_16k_capped {
                                    "Активен".to_string()
                                } else {
                                    "Без лимита".to_string()
                                },
                            ),
                            ("Участников (кэш)", snap.users.len().to_string()),
                            ("Онлайн сейчас", snap.online_user_ids.len().to_string()),
                            ("Каналов", snap.channels.len().to_string()),
                            ("Сообщений в RAM", total_msgs.to_string()),
                            ("Голос. комнат", voice_rooms.to_string()),
                            ("E2EE-профилей", e2ee_peers.to_string()),
                        ]
                        .into_iter()
                        .map(|(k, v)| {
                            div()
                                .p_2()
                                .rounded(px(10.0))
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(v),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(AstraTheme::text_muted())
                                        .child(k),
                                )
                        }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .id("adm-srv-sync")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_admin_refresh(cx);
                                }))
                                .child("🔄 Delta-синхронизация"),
                        )
                        .child(
                            div()
                                .id("adm-srv-probe")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_mirror_probe(cx);
                                }))
                                .child("📡 Проба зеркал 18КБ"),
                        )
                        .child(
                            div()
                                .id("adm-srv-open-settings")
                                .px_3()
                                .py(px(6.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::active_channel_bg())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.admin_modal.close();
                                    }
                                    this.open_settings_modal(SettingsTab::ServerAudit, cx);
                                }))
                                .child("⚙️ В настройки (Сервер и аудит)"),
                        ),
                ),
        )
        .child(render_server_health_section("adm-srv", ws, cx))
}

fn format_uptime_human(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}д {hours}ч {mins}м")
    } else if hours > 0 {
        format!("{hours}ч {mins}м")
    } else {
        format!("{mins}м")
    }
}

pub fn render_server_health_section(
    id_prefix: &'static str,
    ws: &LiveWorkspaceState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let mut card = div()
        .w_full()
        .min_w_0()
        .p_4()
        .rounded(px(16.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(AstraTheme::card_border())
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child("🖥️ Состояние сервера (/api/admin/server-health) и бэкапы"),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-health-refresh")))
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_load_server_health(cx);
                                }))
                                .child(if ws.server_health_loading {
                                    "⏳ Загрузка..."
                                } else {
                                    "🔄 Обновить метрики"
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-backup-now")))
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_server_backup_now(cx);
                                }))
                                .child(if ws.backup_busy {
                                    "⏳ Бэкап..."
                                } else {
                                    "💾 Создать бэкап сейчас"
                                }),
                        ),
                ),
        );

    if let Some(ref err) = ws.server_health_error {
        card = card.child(
            div()
                .px_3()
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(AstraTheme::danger_soft_bg())
                .text_size(px(11.0))
                .text_color(AstraTheme::danger_text())
                .child(format!("Ошибка /api/admin/server-health: {err}")),
        );
    }
    if let Some((ok, ref msg)) = ws.backup_notice {
        card = card.child(
            div()
                .px_3()
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(if ok {
                    AstraTheme::emerald_soft_bg()
                } else {
                    AstraTheme::danger_soft_bg()
                })
                .text_size(px(11.0))
                .text_color(if ok {
                    AstraTheme::emerald_text()
                } else {
                    AstraTheme::danger_text()
                })
                .child(msg.clone()),
        );
    }

    if let Some(ref h) = ws.server_health {
        let report: &ServerHealthReport = h;
        let load = if report.load_avg.is_empty() {
            "—".to_string()
        } else {
            report
                .load_avg
                .iter()
                .take(3)
                .map(|x| format!("{x:.2}"))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let db_bytes = report.db_size_bytes.max(report.sqlite_size_bytes);
        let uploads_bytes = report
            .uploads_size_bytes
            .max(report.counts.uploads_size_bytes);

        card = card.child(
            div().grid().grid_cols(3).gap_2().children(
                [
                    (
                        "CPU",
                        format!(
                            "{:.1}% ({} ядер) • load {load}",
                            report.cpu_percent, report.cpu_count
                        ),
                    ),
                    (
                        "RAM",
                        format!(
                            "{} / {} МБ ({}%)",
                            report.mem_used_mb, report.mem_total_mb, report.mem_percent
                        ),
                    ),
                    (
                        "SSD Диск",
                        format!(
                            "{:.1} / {:.1} ГБ ({:.0}%)",
                            report.disk.used_gb, report.disk.total_gb, report.disk.use_percent
                        ),
                    ),
                    ("Uptime сервиса", format_uptime_human(report.uptime_sec)),
                    ("БД SQLite", format_bytes(db_bytes)),
                    (
                        "Загрузки",
                        format!("{} ({})", format_bytes(uploads_bytes), report.uploads_count),
                    ),
                    (
                        "Пользователи / Онлайн",
                        format!(
                            "{} / {} (сокетов: {})",
                            report.counts.users, report.counts.online_users, report.counts.sockets
                        ),
                    ),
                    (
                        "Чаты / Сообщения",
                        format!(
                            "{} кан. / {} сообщ.",
                            report.counts.channels, report.counts.messages
                        ),
                    ),
                    (
                        "Голос / Звонки",
                        format!(
                            "{} комн. / {} звонков",
                            report.counts.active_voice_rooms, report.counts.active_calls
                        ),
                    ),
                ]
                .into_iter()
                .map(|(k, v)| {
                    div()
                        .p_2()
                        .rounded(px(10.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(v),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_muted())
                                .child(k),
                        )
                }),
            ),
        );

        if !report.services.is_empty() {
            let mut services: Vec<(&String, &String)> = report.services.iter().collect();
            services.sort_by(|a, b| a.0.cmp(b.0));
            card = card.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .children(services.into_iter().map(|(svc, status)| {
                        let ok = status == "active" || status == "ok" || status == "running";
                        div()
                            .px_2()
                            .py(px(3.0))
                            .rounded_full()
                            .bg(if ok {
                                AstraTheme::emerald_soft_bg()
                            } else {
                                AstraTheme::warn_soft_bg()
                            })
                            .text_size(px(10.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(if ok {
                                AstraTheme::emerald_text()
                            } else {
                                AstraTheme::warn_text()
                            })
                            .child(format!("{svc}: {status}"))
                    })),
            );
        }

        if !report.backups.is_empty() {
            let mut blist = div().flex().flex_col().gap_1();
            for b in report.backups.iter().take(5) {
                blist = blist.child(
                    div()
                        .px_2()
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .bg(AstraTheme::input_recessed())
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(
                            div()
                                .text_color(AstraTheme::text_primary())
                                .child(b.name.clone()),
                        )
                        .child(
                            div()
                                .text_color(AstraTheme::text_muted())
                                .child(format_bytes(b.size_bytes)),
                        ),
                );
            }
            card = card.child(blist);
        }
    } else if !ws.server_health_loading {
        card = card.child(
            div()
                .text_xs()
                .text_color(AstraTheme::text_muted())
                .child("Нажмите «Обновить метрики», чтобы загрузить состояние сервера."),
        );
    }

    card.child(
        div()
            .text_size(px(10.5))
            .text_color(AstraTheme::text_muted())
            .child("Отдельный журнал аудита (/api/admin/audit) на сервере отсутствует."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_modal_toggles_ips_and_manages_delete_confirmation() {
        let mut adm = AdminModalState::default();
        adm.open_tab(AdminTab::Members);
        assert!(adm.open);
        assert_eq!(adm.active_tab, AdminTab::Members);

        adm.toggle_ips_drawer("usr_42");
        assert_eq!(adm.expanded_ips_user_id.as_deref(), Some("usr_42"));
        adm.toggle_ips_drawer("usr_42");
        assert!(adm.expanded_ips_user_id.is_none());

        assert!(ADMIN_DELETE_CONFIRM_TEXT.contains("не бан"));
        assert!(ADMIN_DELETE_CONFIRM_TEXT.contains("зарегистрироваться заново"));

        let bob = NexusUser {
            id: "usr_42".into(),
            username: "bob".into(),
            display_name: "Bob".into(),
            ..Default::default()
        };
        adm.admin_users.push(AdminUserRecord {
            user: bob.clone(),
            sessions: vec![],
            totp_enabled: false,
        });
        adm.request_delete_user(&bob);
        assert_eq!(
            adm.confirm_delete_user.as_ref().map(|c| c.user_id.as_str()),
            Some("usr_42")
        );
        adm.cancel_delete_user();
        assert!(adm.confirm_delete_user.is_none());

        adm.request_delete_user(&bob);
        adm.toggle_ips_drawer("usr_42");
        adm.begin_title_edit("usr_42", Some("Tester"));
        adm.remove_user("usr_42");
        assert!(adm.admin_users.is_empty());
        assert!(adm.confirm_delete_user.is_none());
        assert!(adm.expanded_ips_user_id.is_none());
        assert!(adm.title_editing_user_id.is_none());

        adm.request_delete_user(&bob);
        adm.close();
        assert!(!adm.open);
        assert!(adm.confirm_delete_user.is_none());
    }

    #[test]
    fn admin_modal_begin_title_edit_seeds_and_toggles_draft() {
        let mut adm = AdminModalState::default();
        adm.begin_title_edit("u1", Some("VIP"));
        assert_eq!(adm.title_editing_user_id.as_deref(), Some("u1"));
        assert_eq!(adm.title_draft, "VIP");
        assert_eq!(adm.active_input, Some(AdminInputField::TitleDraft));

        adm.begin_title_edit("u1", Some("VIP"));
        assert!(adm.title_editing_user_id.is_none());
        assert!(adm.title_draft.is_empty());
    }

    #[test]
    fn admin_reset_code_modal_lifecycle_and_expiry_formatting() {
        assert!(format_reset_code_expiry(None, 1_000).contains("30 минут"));
        assert!(format_reset_code_expiry(Some(1_000), 1_000).contains("истёк"));
        let future_txt = format_reset_code_expiry(Some(1_000 + 15 * 60_000), 1_000);
        assert!(future_txt.contains("~15 мин."));
        assert!(future_txt.contains("UTC"));

        let mut adm = AdminModalState {
            open: true,
            active_input: Some(AdminInputField::Search),
            ..Default::default()
        };
        adm.show_reset_code_modal(AdminResetCodeModalState {
            user_id: "usr_target".into(),
            display_name: "Алиса".into(),
            username: "alice".into(),
            reset_code: "AB12CD34".into(),
            expires_at: Some(1_000 + 30 * 60_000),
            copied: false,
        });
        assert!(adm.active_input.is_none());
        assert!(
            adm.reset_code_modal
                .as_ref()
                .is_some_and(|m| m.reset_code == "AB12CD34" && !m.copied)
        );

        adm.mark_reset_code_copied();
        assert!(adm.reset_code_modal.as_ref().is_some_and(|m| m.copied));

        // Removing unrelated user leaves modal open; removing target clears it.
        adm.remove_user("usr_other");
        assert!(adm.reset_code_modal.is_some());
        adm.remove_user("usr_target");
        assert!(adm.reset_code_modal.is_none());

        adm.show_reset_code_modal(AdminResetCodeModalState {
            user_id: "usr_target".into(),
            display_name: "Алиса".into(),
            username: "alice".into(),
            reset_code: "ZY98XW76".into(),
            expires_at: None,
            copied: false,
        });
        adm.close();
        assert!(!adm.open);
        assert!(adm.reset_code_modal.is_none());
    }

    #[test]
    fn strict_developer_role_and_reset_2fa_modal_work() {
        assert!(is_strict_developer_role("developer"));
        assert!(is_strict_developer_role(" Developer "));
        assert!(!is_strict_developer_role("admin"));
        assert!(!is_strict_developer_role("creator"));
        assert!(!is_strict_developer_role("moderator"));
        assert!(!is_strict_developer_role("user"));

        let target = NexusUser {
            id: "usr_2fa".into(),
            username: "target".into(),
            display_name: "Target".into(),
            ..Default::default()
        };
        let mut adm = AdminModalState::default();
        adm.admin_users.push(AdminUserRecord {
            user: target.clone(),
            sessions: vec![],
            totp_enabled: true,
        });
        assert!(adm.admin_users[0].totp_enabled);

        adm.request_reset_2fa(&target);
        assert_eq!(
            adm.confirm_reset_2fa.as_ref().map(|c| c.user_id.as_str()),
            Some("usr_2fa")
        );
        adm.cancel_reset_2fa();
        assert!(adm.confirm_reset_2fa.is_none());

        adm.request_reset_2fa(&target);
        adm.remove_user("usr_2fa");
        assert!(adm.confirm_reset_2fa.is_none());

        adm.request_reset_2fa(&target);
        adm.close();
        assert!(adm.confirm_reset_2fa.is_none());
    }
}
