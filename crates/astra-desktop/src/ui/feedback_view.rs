use gpui::{Context, FontWeight, KeyDownEvent, SharedString, div, prelude::*, px, rgba};

use astra_core::models::NexusUser;

use crate::ui::avatar::{is_staff_role, render_nexus_avatar};
use crate::ui::prefs::{
    FeedbackCategory, FeedbackStatus, LocalFeedbackReply, LocalFeedbackTicket,
    edit_text_on_key_down, unix_ms_to_utc_ymdhms,
};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{
    AppScreen, AstraWorkspaceView, LiveWorkspaceState, lookup_cached_avatar,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackMode {
    User,
    Developer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeedbackFilter {
    #[default]
    All,
    Open,
    Answered,
    Resolved,
}

impl FeedbackFilter {
    pub fn all() -> &'static [FeedbackFilter] {
        &[
            FeedbackFilter::All,
            FeedbackFilter::Open,
            FeedbackFilter::Answered,
            FeedbackFilter::Resolved,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            FeedbackFilter::All => "Все",
            FeedbackFilter::Open => "Открыто",
            FeedbackFilter::Answered => "Дан ответ",
            FeedbackFilter::Resolved => "Исправлено",
        }
    }

    fn matches(self, status: FeedbackStatus) -> bool {
        match self {
            FeedbackFilter::All => true,
            FeedbackFilter::Open => status == FeedbackStatus::Open,
            FeedbackFilter::Answered => status == FeedbackStatus::Answered,
            FeedbackFilter::Resolved => status == FeedbackStatus::Resolved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackInputTarget {
    NewTicketText,
    Search,
    ReplyText(String),
}

#[derive(Debug, Clone, Default)]
pub struct FeedbackUiState {
    pub tickets: Vec<LocalFeedbackTicket>,
    pub category: FeedbackCategory,
    pub new_text: String,
    pub error: Option<String>,
    pub filter: FeedbackFilter,
    pub search: String,
    pub reply_target_id: Option<String>,
    pub reply_text: String,
    pub delete_confirm_id: Option<String>,
    pub active_input: Option<FeedbackInputTarget>,
    pub sync_notice: Option<String>,
    pub sync_error: Option<String>,
    pub loading: bool,
    pub submitting: bool,
    pub busy_ticket_id: Option<String>,
}

impl FeedbackUiState {
    pub fn from_tickets(mut tickets: Vec<LocalFeedbackTicket>) -> Self {
        tickets.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        Self {
            tickets,
            ..Default::default()
        }
    }

    pub fn unread_for_user(&self, user_id: &str) -> usize {
        if user_id.is_empty() {
            return 0;
        }
        self.tickets
            .iter()
            .filter(|t| t.user_id == user_id && t.unread_by_user)
            .count()
    }

    pub fn unread_for_developer(&self) -> usize {
        self.tickets.iter().filter(|t| t.unread_by_dev).count()
    }

    pub fn mark_visible_read(&mut self, mode: FeedbackMode, user_id: &str) -> bool {
        let mut changed = false;
        for t in &mut self.tickets {
            match mode {
                FeedbackMode::User => {
                    if !user_id.is_empty() && t.user_id == user_id && t.unread_by_user {
                        t.unread_by_user = false;
                        changed = true;
                    }
                }
                FeedbackMode::Developer => {
                    if t.unread_by_dev {
                        t.unread_by_dev = false;
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub fn replace_from_server(&mut self, mut tickets: Vec<LocalFeedbackTicket>) {
        tickets.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        self.tickets = tickets;
        self.sync_error = None;
    }

    pub fn upsert_ticket(&mut self, ticket: LocalFeedbackTicket) {
        if let Some(existing) = self.tickets.iter_mut().find(|t| t.id == ticket.id) {
            *existing = ticket;
        } else {
            self.tickets.insert(0, ticket);
        }
        self.tickets.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
    }

    pub fn remove_ticket(&mut self, ticket_id: &str) {
        self.tickets.retain(|t| t.id != ticket_id);
        if self.delete_confirm_id.as_deref() == Some(ticket_id) {
            self.delete_confirm_id = None;
        }
        if self.reply_target_id.as_deref() == Some(ticket_id) {
            self.reply_target_id = None;
            self.reply_text.clear();
        }
    }

    #[allow(dead_code)]
    pub fn create_ticket(
        &mut self,
        user: Option<&NexusUser>,
        fallback_user_id: &str,
        now_ms: i64,
    ) -> Result<LocalFeedbackTicket, &'static str> {
        let text = self.new_text.trim().to_string();
        if text.is_empty() {
            self.error = Some("Введите текст пожелания или описания бага.".to_string());
            return Err("empty feedback text");
        }
        let user_id = user
            .map(|u| u.id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_user_id.to_string());
        let username = user
            .map(|u| u.username.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "user".to_string());
        let display_name = user
            .map(|u| u.effective_display_name().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| username.clone());
        let avatar = user
            .and_then(|u| {
                u.custom_avatar_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!u.avatar.trim().is_empty()).then_some(u.avatar.as_str()))
            })
            .unwrap_or("🦊")
            .to_string();

        let ticket = LocalFeedbackTicket {
            id: format!("fb_{now_ms}_{}", self.tickets.len() + 1),
            user_id,
            username,
            display_name,
            avatar,
            category: self.category,
            status: FeedbackStatus::Open,
            text,
            attachments: Vec::new(),
            replies: Vec::new(),
            created_at: now_ms,
            updated_at: now_ms,
            unread_by_user: false,
            unread_by_dev: true,
        };
        self.tickets.insert(0, ticket.clone());
        self.new_text.clear();
        self.error = None;
        self.active_input = None;
        self.sync_notice = Some("Обращение сохранено в локальном кэше SQLite.".to_string());
        Ok(ticket)
    }

    #[allow(dead_code)]
    pub fn submit_reply(
        &mut self,
        ticket_id: &str,
        author: Option<&NexusUser>,
        fallback_author_id: &str,
        is_developer: bool,
        now_ms: i64,
    ) -> Result<(), &'static str> {
        let text = self.reply_text.trim().to_string();
        if text.is_empty() {
            return Err("empty reply text");
        }
        let Some(ticket) = self.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return Err("ticket not found");
        };
        let author_id = author
            .map(|u| u.id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_author_id.to_string());
        let username = author
            .map(|u| u.username.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "user".to_string());
        let display_name = author
            .map(|u| u.effective_display_name().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| username.clone());
        let avatar = author
            .and_then(|u| {
                u.custom_avatar_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!u.avatar.trim().is_empty()).then_some(u.avatar.as_str()))
            })
            .unwrap_or("⚡")
            .to_string();

        ticket.replies.push(LocalFeedbackReply {
            id: format!("fbr_{now_ms}_{}", ticket.replies.len() + 1),
            author_id,
            username,
            display_name,
            avatar,
            is_developer,
            text,
            attachments: Vec::new(),
            timestamp: now_ms,
        });
        ticket.updated_at = now_ms;
        if is_developer {
            ticket.unread_by_user = true;
            ticket.unread_by_dev = false;
            if ticket.status == FeedbackStatus::Open {
                ticket.status = FeedbackStatus::Answered;
            }
        } else {
            ticket.unread_by_dev = true;
            ticket.unread_by_user = false;
        }
        self.reply_text.clear();
        self.reply_target_id = None;
        self.active_input = None;
        self.tickets
            .sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        Ok(())
    }

    #[allow(dead_code)]
    pub fn set_status(&mut self, ticket_id: &str, status: FeedbackStatus, now_ms: i64) -> bool {
        let Some(ticket) = self.tickets.iter_mut().find(|t| t.id == ticket_id) else {
            return false;
        };
        if ticket.status == status {
            return false;
        }
        ticket.status = status;
        ticket.updated_at = now_ms;
        ticket.unread_by_user = true;
        true
    }

    #[allow(dead_code)]
    pub fn toggle_or_confirm_delete(&mut self, ticket_id: &str) -> bool {
        if self.delete_confirm_id.as_deref() == Some(ticket_id) {
            let before = self.tickets.len();
            self.tickets.retain(|t| t.id != ticket_id);
            self.delete_confirm_id = None;
            if self.reply_target_id.as_deref() == Some(ticket_id) {
                self.reply_target_id = None;
                self.reply_text.clear();
            }
            return self.tickets.len() < before;
        }
        self.delete_confirm_id = Some(ticket_id.to_string());
        false
    }

    pub fn filtered_tickets(
        &self,
        mode: FeedbackMode,
        my_user_id: &str,
    ) -> Vec<&LocalFeedbackTicket> {
        let q = self.search.trim().to_lowercase();
        let mut list: Vec<&LocalFeedbackTicket> = self
            .tickets
            .iter()
            .filter(|t| match mode {
                FeedbackMode::User => !my_user_id.is_empty() && t.user_id == my_user_id,
                FeedbackMode::Developer => {
                    self.filter.matches(t.status)
                        && (q.is_empty()
                            || t.text.to_lowercase().contains(&q)
                            || t.display_name.to_lowercase().contains(&q)
                            || t.username.to_lowercase().contains(&q)
                            || t.id.to_lowercase().contains(&q))
                }
            })
            .collect();
        list.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        list
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> bool {
        let Some(target) = self.active_input.clone() else {
            return false;
        };
        if event.keystroke.key.as_str() == "escape" {
            self.active_input = None;
            return true;
        }
        match target {
            FeedbackInputTarget::NewTicketText => {
                edit_text_on_key_down(&mut self.new_text, event, 2000, true, cx)
            }
            FeedbackInputTarget::Search => {
                edit_text_on_key_down(&mut self.search, event, 80, false, cx)
            }
            FeedbackInputTarget::ReplyText(_) => {
                edit_text_on_key_down(&mut self.reply_text, event, 1500, true, cx)
            }
        }
    }
}

fn format_feedback_time(ms: i64) -> String {
    if ms <= 0 {
        return "только что".to_string();
    }
    let (y, m, d, hh, mm, _) = unix_ms_to_utc_ymdhms(ms);
    format!("{d:02}.{m:02}.{y} {hh:02}:{mm:02} UTC")
}

fn status_badge_style(status: FeedbackStatus) -> (gpui::Rgba, gpui::Rgba) {
    match status {
        FeedbackStatus::Open => (AstraTheme::warn_soft_bg(), AstraTheme::warn_text()),
        FeedbackStatus::Answered => (
            AstraTheme::active_channel_bg(),
            AstraTheme::accent_primary_light(),
        ),
        FeedbackStatus::Resolved => (AstraTheme::emerald_soft_bg(), AstraTheme::emerald_text()),
    }
}

pub fn render_feedback_hub(
    ws: &LiveWorkspaceState,
    mode: FeedbackMode,
    embedded_in_modal: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let me_opt = ws.snapshot.current_user.as_ref();
    let me_id = ws
        .snapshot
        .current_user_id
        .as_deref()
        .or_else(|| me_opt.map(|u| u.id.as_str()))
        .unwrap_or("")
        .to_string();
    let me_role = me_opt.map(|u| u.role.as_str()).unwrap_or("user");
    let is_dev = is_staff_role(me_role);

    if mode == FeedbackMode::Developer && !is_dev {
        return div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .p_5()
                    .rounded(px(18.0))
                    .bg(rgba(0xef444420))
                    .border_1()
                    .border_color(rgba(0xef444466))
                    .text_sm()
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::danger_text())
                    .child(
                        "Раздел «🛠️ Исправления» доступен только администратору или разработчику.",
                    ),
            )
            .into_any_element();
    }

    let fb = &ws.feedback;
    let visible_tickets = fb.filtered_tickets(mode, &me_id);
    let total_count = fb.tickets.len();
    let open_count = fb
        .tickets
        .iter()
        .filter(|t| t.status == FeedbackStatus::Open)
        .count();
    let answered_count = fb
        .tickets
        .iter()
        .filter(|t| t.status == FeedbackStatus::Answered)
        .count();
    let resolved_count = fb
        .tickets
        .iter()
        .filter(|t| t.status == FeedbackStatus::Resolved)
        .count();

    let mut container = div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .when(!embedded_in_modal, |el| el.p_5().pt(px(58.0)))
        .id(if embedded_in_modal {
            "feedback-hub-embedded-scroll"
        } else {
            "feedback-hub-scroll"
        })
        .overflow_y_scroll();

    if !embedded_in_modal {
        container = container.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(match mode {
                                    FeedbackMode::User => "💡 Предложка и баг-репорты",
                                    FeedbackMode::Developer => "🛠️ Входящие пожелания и исправления",
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child(match mode {
                                    FeedbackMode::User => "Отправьте идею для обновления или сообщите о проблеме.",
                                    FeedbackMode::Developer => "Входящие обращения от пользователей: фильтрация, ответы и статусы.",
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-fb-refresh")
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
                                    this.trigger_load_feedback(cx);
                                }))
                                .child(if fb.loading {
                                    "⏳ Синхронизация..."
                                } else {
                                    "🔄 Обновить"
                                }),
                        )
                        .when(mode == FeedbackMode::Developer, |hdr| {
                            hdr.child(
                                div()
                                    .id("btn-fb-mark-all-read")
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
                                        this.trigger_mark_feedback_read_all(
                                            FeedbackMode::Developer,
                                            cx,
                                        );
                                    }))
                                    .child("✅ Всё прочитано"),
                            )
                        }),
                ),
        );
    }

    if let Some(ref err) = fb.sync_error {
        container = container.child(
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
                    "Сервер /api/feedback недоступен (показан оффлайн-кэш SQLite): {err}"
                )),
        );
    }

    if let Some(ref notice) = fb.sync_notice {
        container = container.child(
            div()
                .px_3()
                .py(px(6.0))
                .rounded(px(10.0))
                .bg(AstraTheme::emerald_soft_bg())
                .border_1()
                .border_color(AstraTheme::accent_e2ee())
                .text_size(px(11.0))
                .text_color(AstraTheme::emerald_text())
                .child(notice.clone()),
        );
    }

    if mode == FeedbackMode::User {
        let is_text_active = fb.active_input == Some(FeedbackInputTarget::NewTicketText);
        container = container.child(
            div()
                .p_4()
                .rounded(px(18.0))
                .bg(AstraTheme::glass_side_bg())
                .border_1()
                .border_color(AstraTheme::card_border())
                .flex()
                .flex_col()
                .gap_3()
                .child(div().flex().flex_wrap().items_center().gap_2().children(
                    FeedbackCategory::all().iter().enumerate().map(|(i, &cat)| {
                        let active = fb.category == cat;
                        div()
                            .id(SharedString::from(format!("fb-cat-{i}")))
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
                            .text_xs()
                            .font_weight(if active {
                                FontWeight::BOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.feedback.category = cat;
                                    cx.notify();
                                }
                            }))
                            .child(cat.label())
                    }),
                ))
                .child(
                    div()
                        .id("fb-new-ticket-input")
                        .min_h(px(82.0))
                        .p_3()
                        .rounded(px(12.0))
                        .cursor_text()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(if is_text_active {
                            AstraTheme::accent_primary()
                        } else {
                            AstraTheme::divider()
                        })
                        .text_xs()
                        .text_color(if fb.new_text.is_empty() {
                            AstraTheme::text_muted()
                        } else {
                            AstraTheme::text_primary()
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.feedback.active_input = Some(FeedbackInputTarget::NewTicketText);
                                cx.notify();
                            }
                        }))
                        .child(if fb.new_text.is_empty() {
                            "Нажмите и опишите пожелание или шаги воспроизведения бага..."
                                .to_string()
                        } else if is_text_active {
                            format!("{}│", fb.new_text)
                        } else {
                            fb.new_text.clone()
                        }),
                )
                .when_some(fb.error.clone(), |box_el, err| {
                    box_el.child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::danger_text())
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(AstraTheme::text_muted())
                                .child(format!("{}/2000 символов", fb.new_text.chars().count())),
                        )
                        .child(
                            div()
                                .id("btn-fb-submit")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if fb.submitting {
                                    AstraTheme::pill_idle()
                                } else {
                                    AstraTheme::accent_primary()
                                })
                                .hover(|s| {
                                    s.bg(if fb.submitting {
                                        AstraTheme::pill_idle()
                                    } else {
                                        AstraTheme::accent_primary_hover()
                                    })
                                })
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_create_feedback(cx);
                                }))
                                .child(if fb.submitting {
                                    "⏳ Отправка..."
                                } else {
                                    "📨 Отправить в предложку"
                                }),
                        ),
                ),
        );
    } else {
        // Developer stats + filter + search bar
        let is_search_active = fb.active_input == Some(FeedbackInputTarget::Search);
        container = container
            .child(
                div().grid().grid_cols(4).gap_2().children(
                    [
                        ("Всего", total_count),
                        ("Открыто", open_count),
                        ("Дан ответ", answered_count),
                        ("Исправлено", resolved_count),
                    ]
                    .into_iter()
                    .map(|(k, v)| {
                        div()
                            .px_3()
                            .py_2()
                            .rounded(px(12.0))
                            .bg(AstraTheme::glass_side_bg())
                            .border_1()
                            .border_color(AstraTheme::card_border())
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::EXTRA_BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .child(v.to_string()),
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
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().flex().flex_wrap().gap_1().children(
                        FeedbackFilter::all().iter().enumerate().map(|(i, &f)| {
                            let active = fb.filter == f;
                            div()
                                .id(SharedString::from(format!("fb-filter-{i}")))
                                .px_3()
                                .py(px(5.0))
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
                                .text_xs()
                                .font_weight(if active {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.feedback.filter = f;
                                        cx.notify();
                                    }
                                }))
                                .child(f.label())
                        }),
                    ))
                    .child(
                        div()
                            .id("fb-dev-search")
                            .w(px(230.0))
                            .px_3()
                            .py(px(6.0))
                            .rounded_full()
                            .cursor_text()
                            .bg(AstraTheme::input_recessed())
                            .border_1()
                            .border_color(if is_search_active {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::divider()
                            })
                            .text_xs()
                            .text_color(if fb.search.is_empty() {
                                AstraTheme::text_muted()
                            } else {
                                AstraTheme::text_primary()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.feedback.active_input = Some(FeedbackInputTarget::Search);
                                    cx.notify();
                                }
                            }))
                            .child(if fb.search.is_empty() {
                                "🔍 Поиск по тикетам...".to_string()
                            } else if is_search_active {
                                format!("🔍 {}│", fb.search)
                            } else {
                                format!("🔍 {}", fb.search)
                            }),
                    ),
            );
    }

    container = container.child(
        div()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::text_secondary())
            .child(match mode {
                FeedbackMode::User => format!("Мои обращения ({})", visible_tickets.len()),
                FeedbackMode::Developer => format!("Список обращений ({})", visible_tickets.len()),
            }),
    );

    if visible_tickets.is_empty() {
        return container
            .child(
                div()
                    .p_6()
                    .rounded(px(16.0))
                    .bg(AstraTheme::glass_side_bg())
                    .border_1()
                    .border_color(AstraTheme::card_border())
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child(match mode {
                        FeedbackMode::User => {
                            "У вас пока нет отправленных пожеланий или баг-репортов."
                        }
                        FeedbackMode::Developer => "По выбранному фильтру пока нет обращений.",
                    }),
            )
            .into_any_element();
    }

    for (idx, ticket) in visible_tickets.into_iter().enumerate() {
        let (st_bg, st_fg) = status_badge_style(ticket.status);
        let author_user = ws.snapshot.users.get(&ticket.user_id).cloned();
        let cached_av =
            lookup_cached_avatar(author_user.as_ref(), &ticket.avatar, &ws.avatar_cache);
        let profile_target = author_user.unwrap_or_else(|| NexusUser {
            id: ticket.user_id.clone(),
            username: ticket.username.clone(),
            display_name: ticket.display_name.clone(),
            avatar: ticket.avatar.clone(),
            ..Default::default()
        });
        let ticket_id_del = ticket.id.clone();
        let ticket_id_reply_toggle = ticket.id.clone();
        let ticket_id_reply_input = ticket.id.clone();
        let ticket_id_reply_send = ticket.id.clone();
        let confirm_delete = fb.delete_confirm_id.as_deref() == Some(ticket.id.as_str());
        let reply_open = fb.reply_target_id.as_deref() == Some(ticket.id.as_str());
        let reply_input_active =
            fb.active_input == Some(FeedbackInputTarget::ReplyText(ticket.id.clone()));

        let mut card = div()
            .id(SharedString::from(format!("fb-ticket-{idx}")))
            .p_4()
            .rounded(px(16.0))
            .bg(AstraTheme::glass_side_bg())
            .border_1()
            .border_color(AstraTheme::card_border())
            .flex()
            .flex_col()
            .gap_2()
            // Card header
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id(SharedString::from(format!("fb-author-{idx}")))
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_user_profile(profile_target.clone(), cx);
                            }))
                            .child(render_nexus_avatar(
                                28.0,
                                &ticket.user_id,
                                &ticket.avatar,
                                &ticket.display_name,
                                cached_av,
                                false,
                                false,
                                false,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(format!(
                                                "{} (@{})",
                                                ticket.display_name, ticket.username
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(AstraTheme::text_muted())
                                            .child(format_feedback_time(ticket.created_at)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded_full()
                                    .bg(AstraTheme::pill_idle())
                                    .text_size(px(10.5))
                                    .text_color(AstraTheme::text_light())
                                    .child(ticket.category.label()),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded_full()
                                    .bg(st_bg)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(st_fg)
                                    .child(ticket.status.label()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("fb-del-{idx}")))
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(if confirm_delete {
                                        rgba(0xef444438)
                                    } else {
                                        AstraTheme::pill_idle()
                                    })
                                    .border_1()
                                    .border_color(if confirm_delete {
                                        rgba(0xef4444aa)
                                    } else {
                                        AstraTheme::divider()
                                    })
                                    .text_size(px(10.5))
                                    .text_color(AstraTheme::danger_text())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let should_send =
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                if w.feedback.busy_ticket_id.is_some() {
                                                    false
                                                } else if w.feedback.delete_confirm_id.as_deref()
                                                    == Some(ticket_id_del.as_str())
                                                {
                                                    w.feedback.delete_confirm_id = None;
                                                    true
                                                } else {
                                                    w.feedback.delete_confirm_id =
                                                        Some(ticket_id_del.clone());
                                                    false
                                                }
                                            } else {
                                                false
                                            };
                                        if should_send {
                                            this.trigger_delete_feedback(ticket_id_del.clone(), cx);
                                        } else {
                                            cx.notify();
                                        }
                                    }))
                                    .child(if confirm_delete {
                                        "Удалить?"
                                    } else {
                                        "🗑️"
                                    }),
                            ),
                    ),
            )
            // Body
            .child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_primary())
                    .child(ticket.text.clone()),
            );

        // Replies thread
        if !ticket.replies.is_empty() {
            let mut thread = div()
                .mt_1()
                .pl_3()
                .border_l_2()
                .border_color(AstraTheme::accent_primary())
                .flex()
                .flex_col()
                .gap(px(6.0));
            for r in &ticket.replies {
                thread = thread.child(
                    div()
                        .p_2()
                        .rounded(px(10.0))
                        .bg(AstraTheme::input_recessed())
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if r.is_developer {
                                            AstraTheme::accent_primary_light()
                                        } else {
                                            AstraTheme::text_light()
                                        })
                                        .child(if r.is_developer {
                                            format!("{} (Разработчик)", r.display_name)
                                        } else {
                                            r.display_name.clone()
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(AstraTheme::text_muted())
                                        .child(format_feedback_time(r.timestamp)),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child(r.text.clone()),
                        ),
                );
            }
            card = card.child(thread);
        }

        // Actions footer (status switcher for developer + inline reply for ticket owner/dev)
        let mut actions_row = div()
            .pt_1()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2();

        if mode == FeedbackMode::Developer {
            actions_row = actions_row.child(div().flex().flex_wrap().gap_1().children(
                FeedbackStatus::all().iter().enumerate().map(|(si, &st)| {
                    let active = ticket.status == st;
                    let tid = ticket.id.clone();
                    div()
                        .id(SharedString::from(format!("fb-st-{idx}-{si}")))
                        .px_2()
                        .py(px(3.0))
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
                        .text_size(px(10.5))
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_set_feedback_status(tid.clone(), st, cx);
                        }))
                        .child(st.label())
                }),
            ));
        } else {
            actions_row = actions_row.child(div());
        }

        actions_row = actions_row.child(
            div()
                .id(SharedString::from(format!("fb-reply-toggle-{idx}")))
                .px_3()
                .py(px(4.0))
                .rounded_full()
                .cursor_pointer()
                .bg(AstraTheme::pill_idle())
                .hover(|s| s.bg(AstraTheme::pill_hover()))
                .text_size(px(11.0))
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        if w.feedback.reply_target_id.as_deref()
                            == Some(ticket_id_reply_toggle.as_str())
                        {
                            w.feedback.reply_target_id = None;
                            w.feedback.active_input = None;
                        } else {
                            w.feedback.reply_target_id = Some(ticket_id_reply_toggle.clone());
                            w.feedback.reply_text.clear();
                            w.feedback.active_input = Some(FeedbackInputTarget::ReplyText(
                                ticket_id_reply_toggle.clone(),
                            ));
                        }
                        cx.notify();
                    }
                }))
                .child(if reply_open {
                    "Скрыть ответ"
                } else {
                    "💬 Ответить"
                }),
        );

        card = card.child(actions_row);

        if reply_open {
            card = card.child(
                div()
                    .mt_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id(SharedString::from(format!("fb-reply-input-{idx}")))
                            .min_h(px(54.0))
                            .p_2()
                            .rounded(px(10.0))
                            .cursor_text()
                            .bg(AstraTheme::input_recessed())
                            .border_1()
                            .border_color(if reply_input_active {
                                AstraTheme::accent_primary()
                            } else {
                                AstraTheme::divider()
                            })
                            .text_xs()
                            .text_color(if fb.reply_text.is_empty() {
                                AstraTheme::text_muted()
                            } else {
                                AstraTheme::text_primary()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.feedback.active_input = Some(FeedbackInputTarget::ReplyText(
                                        ticket_id_reply_input.clone(),
                                    ));
                                    cx.notify();
                                }
                            }))
                            .child(if fb.reply_text.is_empty() {
                                "Введите текст ответа...".to_string()
                            } else if reply_input_active {
                                format!("{}│", fb.reply_text)
                            } else {
                                fb.reply_text.clone()
                            }),
                    )
                    .child(
                        div().flex().justify_end().child(
                            div()
                                .id(SharedString::from(format!("fb-reply-send-{idx}")))
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.trigger_reply_feedback(ticket_id_reply_send.clone(), cx);
                                }))
                                .child("Отправить ответ"),
                        ),
                    ),
            );
        }

        container = container.child(card);
    }

    container.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_user(id: &str, name: &str, role: &str) -> NexusUser {
        NexusUser {
            id: id.to_string(),
            username: name.to_string(),
            display_name: name.to_string(),
            role: role.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn create_reply_status_unread_and_delete_ticket_lifecycle() {
        let mut st = FeedbackUiState::default();
        let author = test_user("u_1", "alice", "user");
        let dev = test_user("u_dev", "arlekin", "developer");

        st.category = FeedbackCategory::Bug;
        st.new_text = "Скролл дергается при GIF".to_string();
        let ticket = st
            .create_ticket(Some(&author), "u_1", 1_000)
            .expect("ticket created");

        assert_eq!(st.tickets.len(), 1);
        assert_eq!(st.unread_for_developer(), 1);
        assert_eq!(st.unread_for_user("u_1"), 0);
        assert_eq!(ticket.status, FeedbackStatus::Open);

        st.reply_text = "Исправлено резервированием высоты!".to_string();
        st.submit_reply(&ticket.id, Some(&dev), "u_dev", true, 2_000)
            .expect("reply submitted");

        assert_eq!(st.tickets[0].replies.len(), 1);
        assert_eq!(st.tickets[0].status, FeedbackStatus::Answered);
        assert_eq!(st.unread_for_developer(), 0);
        assert_eq!(st.unread_for_user("u_1"), 1);

        assert!(st.set_status(&ticket.id, FeedbackStatus::Resolved, 3_000));
        assert_eq!(st.tickets[0].status, FeedbackStatus::Resolved);
        assert!(st.mark_visible_read(FeedbackMode::User, "u_1"));
        assert_eq!(st.unread_for_user("u_1"), 0);

        // Two-step confirmation before deleting
        assert!(!st.toggle_or_confirm_delete(&ticket.id));
        assert_eq!(st.tickets.len(), 1);
        assert!(st.toggle_or_confirm_delete(&ticket.id));
        assert!(st.tickets.is_empty());
    }
}
