use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    Context, FocusHandle, Focusable, KeyDownEvent, SharedString, Window, div, prelude::*, px,
};
use uuid::Uuid;

use astra_core::config::ALT_TLS_ORIGINS;
use astra_core::models::{
    DeliveryState, InitialDataResponse, NexusChannel, NexusMessage, NexusUser,
};
use astra_core::net::AstraHttpClient;
use astra_core::reducer::{AppState, CoreAction, CoreEffect, reduce};
use astra_core::store::LocalStore;

use crate::platform::{DesktopPlatformHooks, create_platform_hooks};
use crate::rtc::{VoiceEngine, create_voice_engine};
use crate::runtime::{DesktopCoreEvent, TokioBridge};
use crate::ui::composer::{ComposerBuffer, ComposerKeyOutcome};
use crate::ui::theme::AstraTheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Server,
    DirectMessages,
}

pub struct AstraWorkspaceView {
    focus_handle: FocusHandle,
    nav_section: NavSection,
    state: AppState,
    composer: ComposerBuffer,
    store: LocalStore,
    http: AstraHttpClient,
    platform: Box<dyn DesktopPlatformHooks>,
    #[allow(dead_code)]
    voice: Box<dyn VoiceEngine>,
    probe_in_flight: bool,
    status_banner: SharedString,
}

impl Focusable for AstraWorkspaceView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AstraWorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let platform = create_platform_hooks();
        let voice = create_voice_engine();
        let db_path = platform.app_data_dir().join("astra_desktop.sqlite3");
        let store = LocalStore::open(&db_path).unwrap_or_else(|err| {
            tracing::warn!(%err, "Falling back to in-memory SQLite LocalStore");
            LocalStore::open_in_memory().expect("in-memory SQLite store")
        });

        let default_origin = ALT_TLS_ORIGINS[0];
        let http = AstraHttpClient::new(default_origin).expect("AstraHttpClient init");

        let mut state = AppState {
            active_origin: default_origin.to_string(),
            route_16k_capped: false,
            transport_label: "Офлайн / ожидание пробы 18 КБ".to_string(),
            ..Default::default()
        };

        bootstrap_store_and_state(&store, &mut state);

        // Subscribe to background Tokio events without ever blocking GPUI's UI thread
        let rx = cx.global::<TokioBridge>().receiver();
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let updated = this.update(cx, |view, cx| {
                    view.handle_core_event(ev, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        let status_banner: SharedString = format!(
            "{} • SQLite WAL v{} • {}",
            platform.platform_name(),
            store.schema_version().unwrap_or(1),
            voice.backend_label()
        )
        .into();

        Self {
            focus_handle,
            nav_section: NavSection::Server,
            state,
            composer: ComposerBuffer::default(),
            store,
            http,
            platform,
            voice,
            probe_in_flight: false,
            status_banner,
        }
    }

    fn handle_core_event(&mut self, ev: DesktopCoreEvent, cx: &mut Context<Self>) {
        match ev {
            DesktopCoreEvent::MirrorProbeStarted => {
                self.probe_in_flight = true;
                self.status_banner = "Запущена 2-этапная проба зеркал ?probe=18k...".into();
            }
            DesktopCoreEvent::MirrorProbeFinished(Ok(res)) => {
                self.probe_in_flight = false;
                let mode = if res.route_16k_capped {
                    "16 KB Anti-TSPU (Slice + Polling)"
                } else {
                    "Direct Alt-TLS (Full Speed)"
                };
                let label = format!("{mode} • {} ms", res.latency_ms);
                let _ = reduce(
                    &mut self.state,
                    CoreAction::UpdateTransportStatus {
                        origin: res.origin.clone(),
                        route_16k_capped: res.route_16k_capped,
                        label,
                    },
                );
                self.status_banner =
                    format!("Зеркало: {} ({} ms) • {}", res.origin, res.latency_ms, mode).into();
            }
            DesktopCoreEvent::MirrorProbeFinished(Err(err)) => {
                self.probe_in_flight = false;
                self.status_banner = format!("Проба зеркал не удалась: {err}").into();
            }
            DesktopCoreEvent::LocalMessagePersisted {
                client_temp_id,
                persisted_msg,
            } => {
                let _ = reduce(
                    &mut self.state,
                    CoreAction::OutgoingMessageAcked {
                        client_temp_id,
                        server_message: *persisted_msg,
                    },
                );
                self.status_banner = format!(
                    "Сообщение сохранено в SQLite WAL + outbox ({} в очереди)",
                    self.store.list_outbox_fifo().map(|v| v.len()).unwrap_or(0)
                )
                .into();
            }
            DesktopCoreEvent::StatusNotice(msg) => {
                self.status_banner = msg.into();
            }
        }
        cx.notify();
    }

    fn trigger_mirror_probe(&mut self, cx: &mut Context<Self>) {
        if self.probe_in_flight {
            return;
        }
        self.probe_in_flight = true;
        let bridge = cx.global::<TokioBridge>();
        let tx = bridge.sender();
        let http = self.http.clone();
        let store = self.store.clone();
        bridge.spawn(async move {
            let _ = tx.send(DesktopCoreEvent::MirrorProbeStarted).await;
            let res = http.discover_and_select_mirror(None).await;
            match res {
                Ok(win) => {
                    let _ = store.set_meta("active_origin", &win.origin);
                    let _ = store.set_meta(
                        "route_16k_capped",
                        if win.route_16k_capped { "1" } else { "0" },
                    );
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Ok(win)))
                        .await;
                }
                Err(e) => {
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Err(e.to_string())))
                        .await;
                }
            }
        });
        cx.notify();
    }

    fn select_channel(&mut self, channel_id: String, cx: &mut Context<Self>) {
        let now_ms = unix_now_ms();
        let effects = reduce(
            &mut self.state,
            CoreAction::SetActiveChannel {
                channel_id: channel_id.clone(),
                now_ms,
            },
        );
        self.execute_store_effects(effects, cx);

        let total_unread: u32 = self.state.unread_counts.values().sum();
        self.platform.set_tray_unread_count(total_unread);
        cx.notify();
    }

    fn submit_composer_text(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(channel_id) = self.state.active_channel_id.clone() else {
            return;
        };
        let is_e2ee = channel_id.starts_with("dm:");
        let temp_id = format!("tmp_{}", Uuid::new_v4().simple());
        let now_ms = unix_now_ms();
        let payload_json = serde_json::json!({
            "channelId": channel_id,
            "clientTempId": temp_id,
            "text": if is_e2ee { "🔒 Зашифрованное сообщение" } else { text.as_str() },
        })
        .to_string();

        let effects = reduce(
            &mut self.state,
            CoreAction::QueueOutgoingMessage {
                client_temp_id: temp_id.clone(),
                channel_id: channel_id.clone(),
                text: text.clone(),
                payload_json,
                timestamp_ms: now_ms,
                is_e2ee,
            },
        );

        let store = self.store.clone();
        let bridge = cx.global::<TokioBridge>();
        let tx = bridge.sender();
        let me_id = self
            .state
            .current_user_id
            .clone()
            .unwrap_or_else(|| "usr_local".into());
        let me_name = self
            .state
            .users
            .get(&me_id)
            .map(|u| u.effective_display_name().to_string())
            .unwrap_or_else(|| "Вы".into());

        bridge.spawn(async move {
            for eff in effects {
                match eff {
                    CoreEffect::EnqueueOutbox(item) => {
                        let _ = store.enqueue_outbox(&item);
                    }
                    CoreEffect::PersistMessage(msg) => {
                        let _ = store.upsert_message(&msg);
                    }
                    _ => {}
                }
            }
            let persisted_msg = NexusMessage {
                id: format!("local_{}", Uuid::new_v4().simple()),
                channel_id,
                user_id: me_id,
                display_name: me_name,
                avatar: "🚀".into(),
                role: "developer".into(),
                text: if is_e2ee {
                    "🔒 Зашифрованное сообщение".into()
                } else {
                    text.clone()
                },
                decrypted_text: if is_e2ee { Some(text) } else { None },
                timestamp: now_ms,
                client_temp_id: Some(temp_id.clone()),
                delivery_state: Some(DeliveryState::Queued),
                ..Default::default()
            };
            let _ = store.upsert_message(&persisted_msg);
            let _ = tx
                .send(DesktopCoreEvent::LocalMessagePersisted {
                    client_temp_id: temp_id,
                    persisted_msg: Box::new(persisted_msg),
                })
                .await;
        });

        cx.notify();
    }

    fn execute_store_effects(&self, effects: Vec<CoreEffect>, cx: &mut Context<Self>) {
        if effects.is_empty() {
            return;
        }
        let store = self.store.clone();
        cx.global::<TokioBridge>().spawn(async move {
            for eff in effects {
                match eff {
                    CoreEffect::PersistMessage(m) => {
                        let _ = store.upsert_message(&m);
                    }
                    CoreEffect::PersistReadReceipt {
                        channel_id,
                        user_id,
                        timestamp_ms,
                    } => {
                        let _ = store.upsert_read_receipt(&channel_id, &user_id, timestamp_ms);
                    }
                    CoreEffect::EnqueueOutbox(item) => {
                        let _ = store.enqueue_outbox(&item);
                    }
                    CoreEffect::RemoveOutbox { client_temp_id } => {
                        let _ = store.remove_outbox(&client_temp_id);
                    }
                    _ => {}
                }
            }
        });
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match self.composer.handle_key_down(event, cx) {
            ComposerKeyOutcome::Ignored => {}
            ComposerKeyOutcome::Changed => cx.notify(),
            ComposerKeyOutcome::Submit(text) => self.submit_composer_text(text, cx),
        }
    }

    fn visible_channels(&self) -> Vec<NexusChannel> {
        match self.nav_section {
            NavSection::Server => self
                .state
                .channels
                .iter()
                .filter(|c| !c.is_dm())
                .cloned()
                .collect(),
            NavSection::DirectMessages => self
                .state
                .sorted_dm_channels()
                .into_iter()
                .cloned()
                .collect(),
        }
    }

    fn active_channel(&self) -> Option<&NexusChannel> {
        let id = self.state.active_channel_id.as_deref()?;
        self.state.channels.iter().find(|c| c.id == id)
    }
}

impl Render for AstraWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let channels = self.visible_channels();
        let active_id = self.state.active_channel_id.clone().unwrap_or_default();
        let active_ch = self.active_channel().cloned();
        let messages: Vec<NexusMessage> = self.state.active_messages().to_vec();
        let is_dm_active = active_ch.as_ref().is_some_and(NexusChannel::is_dm);

        let transport_color = if self.state.route_16k_capped {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_e2ee()
        };

        div()
            .id("astra-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .flex()
            .size_full()
            .bg(AstraTheme::bg_canvas())
            .text_color(AstraTheme::text_primary())
            // 1. Far-left navigation rail (Servers / DMs / Live 18KB Anti-TSPU Probe)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(74.0))
                    .h_full()
                    .bg(AstraTheme::bg_rail())
                    .border_r_1()
                    .border_color(AstraTheme::border_subtle())
                    .py_3()
                    .px_2()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .size(px(44.0))
                                    .rounded_xl()
                                    .bg(AstraTheme::accent_primary())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_lg()
                                    .child("✦"),
                            )
                            .child(
                                div()
                                    .id("nav-server")
                                    .w(px(54.0))
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if self.nav_section == NavSection::Server {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.nav_section = NavSection::Server;
                                        cx.notify();
                                    }))
                                    .child("🛰️")
                                    .child("Сервер"),
                            )
                            .child(
                                div()
                                    .id("nav-dms")
                                    .w(px(54.0))
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if self.nav_section == NavSection::DirectMessages {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.nav_section = NavSection::DirectMessages;
                                        cx.notify();
                                    }))
                                    .child("💬")
                                    .child("ЛС"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-probe-18k")
                            .w(px(58.0))
                            .py_2()
                            .px_1()
                            .rounded_lg()
                            .cursor_pointer()
                            .bg(AstraTheme::bg_surface())
                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                            .border_1()
                            .border_color(transport_color)
                            .flex()
                            .flex_col()
                            .items_center()
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_mirror_probe(cx);
                            }))
                            .child(if self.probe_in_flight { "⏳" } else { "📡" })
                            .child("18 КБ"),
                    ),
            )
            // 2. Channel / DM sidebar column
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(250.0))
                    .h_full()
                    .bg(AstraTheme::bg_sidebar())
                    .border_r_1()
                    .border_color(AstraTheme::border_subtle())
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(AstraTheme::border_subtle())
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(AstraTheme::text_primary())
                                    .child(match self.nav_section {
                                        NavSection::Server => "Astra Nexus • Каналы",
                                        NavSection::DirectMessages => "Личные сообщения (ЛС)",
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("Rust + GPUI • Этап 1"),
                            ),
                    )
                    .child(
                        div()
                            .id("channel-list-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(channels.into_iter().map(|ch| {
                                let is_selected = ch.id == active_id;
                                let unread = self
                                    .state
                                    .unread_counts
                                    .get(&ch.id)
                                    .copied()
                                    .unwrap_or(0);
                                let ch_id = ch.id.clone();
                                let prefix = if ch.is_dm() {
                                    "🔒"
                                } else if ch.is_voice() {
                                    "🔊"
                                } else if ch.is_saved() {
                                    "🔖"
                                } else {
                                    "#"
                                };
                                div()
                                    .id(SharedString::from(format!("ch-{}", ch.id)))
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if is_selected {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_sidebar()
                                    })
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_channel(ch_id.clone(), cx);
                                    }))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_sm()
                                            .text_color(if is_selected {
                                                AstraTheme::text_primary()
                                            } else {
                                                AstraTheme::text_secondary()
                                            })
                                            .child(prefix)
                                            .child(ch.name),
                                    )
                                    .when(unread > 0, |el| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py(px(1.0))
                                                .rounded_full()
                                                .bg(AstraTheme::accent_primary())
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .child(unread.to_string()),
                                        )
                                    })
                            })),
                    )
                    .child(
                        div()
                            .p_3()
                            .border_t_1()
                            .border_color(AstraTheme::border_subtle())
                            .bg(AstraTheme::bg_rail())
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(transport_color)
                                    .child(self.state.transport_label.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child(self.state.active_origin.clone()),
                            ),
                    ),
            )
            // 3. Main chat timeline + interactive composer
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    // Top channel header bar
                    .child(
                        div()
                            .px_5()
                            .py_3()
                            .border_b_1()
                            .border_color(AstraTheme::border_subtle())
                            .bg(AstraTheme::bg_sidebar())
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_base()
                                            .text_color(AstraTheme::text_primary())
                                            .child(
                                                active_ch
                                                    .as_ref()
                                                    .map(|c| c.name.clone())
                                                    .unwrap_or_else(|| "Выберите канал".into()),
                                            ),
                                    )
                                    .when(is_dm_active, |el| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded_md()
                                                .bg(AstraTheme::bg_surface())
                                                .border_1()
                                                .border_color(AstraTheme::accent_e2ee())
                                                .text_xs()
                                                .text_color(AstraTheme::accent_e2ee())
                                                .child("🔒 E2EE P-256 + AES-256-GCM"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_secondary())
                                    .child(self.status_banner.clone()),
                            ),
                    )
                    // Scrollable message timeline
                    .child(
                        div()
                            .id("message-timeline-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .px_5()
                            .py_4()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .children(messages.into_iter().map(|msg| {
                                let badge = match msg.delivery_state {
                                    Some(DeliveryState::Sending) => "⏳ отправка",
                                    Some(DeliveryState::Queued) => "📦 outbox (SQLite)",
                                    Some(DeliveryState::Failed) => "⚠️ ошибка",
                                    None => "✓",
                                };
                                let body_text = msg.display_text().to_string();
                                let is_e2ee = msg.is_e2ee();
                                let is_vo = msg.is_view_once();
                                let author = if msg.display_name.is_empty() {
                                    msg.user_id.clone()
                                } else {
                                    msg.display_name.clone()
                                };
                                let avatar = if msg.avatar.is_empty() {
                                    "💬".to_string()
                                } else {
                                    msg.avatar.clone()
                                };

                                div()
                                    .p_3()
                                    .rounded_xl()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(AstraTheme::border_subtle())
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
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(avatar)
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .text_color(AstraTheme::text_primary())
                                                            .child(author),
                                                    )
                                                    .when(is_e2ee, |el| {
                                                        el.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(AstraTheme::accent_e2ee())
                                                                .child("🔒 E2EE"),
                                                        )
                                                    })
                                                    .when(is_vo, |el| {
                                                        el.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(AstraTheme::accent_tspu_warn())
                                                                .child("🔥 View-Once"),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_muted())
                                                    .child(badge),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(AstraTheme::text_primary())
                                            .child(body_text),
                                    )
                            })),
                    )
                    // Interactive message composer footer
                    .child(
                        div()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(AstraTheme::border_subtle())
                            .bg(AstraTheme::bg_sidebar())
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .px_4()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(AstraTheme::accent_primary())
                                    .text_sm()
                                    .text_color(if self.composer.text.is_empty() {
                                        AstraTheme::text_muted()
                                    } else {
                                        AstraTheme::text_primary()
                                    })
                                    .child(if self.composer.text.is_empty() {
                                        "Напишите сообщение и нажмите Enter (сохраняется в SQLite WAL + outbox)...".to_string()
                                    } else {
                                        format!("{}▌", self.composer.text)
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-send-msg")
                                    .px_4()
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .text_sm()
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(txt) = this.composer.take_trimmed() {
                                            this.submit_composer_text(txt, cx);
                                        }
                                    }))
                                    .child("Отправить"),
                            ),
                    ),
            )
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Loads existing SQLite channels & messages into `AppState`, or seeds initial Stage 1 demo state
/// if the local database is empty so the GPUI client is immediately usable offline.
fn bootstrap_store_and_state(store: &LocalStore, state: &mut AppState) {
    let existing = store.list_channels().unwrap_or_default();
    if existing.is_empty() {
        let now = unix_now_ms();
        let me = NexusUser {
            id: "usr_dev_local".into(),
            username: "arlekin".into(),
            display_name: "Arlekin (Rust GPUI)".into(),
            avatar: "🚀".into(),
            role: "developer".into(),
            ..Default::default()
        };
        let peer_alex = NexusUser {
            id: "usr_alex".into(),
            username: "alex".into(),
            display_name: "Алексей".into(),
            avatar: "🦊".into(),
            role: "user".into(),
            ..Default::default()
        };

        let channels = vec![
            NexusChannel {
                id: "general".into(),
                name: "Основной".into(),
                kind: "text".into(),
                icon: Some("#".into()),
                ..Default::default()
            },
            NexusChannel {
                id: "dev-chat".into(),
                name: "Разработка Rust".into(),
                kind: "text".into(),
                icon: Some("🦀".into()),
                ..Default::default()
            },
            NexusChannel {
                id: "voice-lobby".into(),
                name: "Голосовой лобби".into(),
                kind: "voice".into(),
                icon: Some("🔊".into()),
                ..Default::default()
            },
            NexusChannel {
                id: "dm:usr_alex_usr_dev_local".into(),
                name: "Алексей (E2EE)".into(),
                kind: "dm".into(),
                ..Default::default()
            },
        ];

        let seed_msgs = vec![
            NexusMessage {
                id: "seed_1".into(),
                channel_id: "general".into(),
                user_id: "usr_dev_local".into(),
                display_name: "Astra Core".into(),
                avatar: "✦".into(),
                role: "developer".into(),
                text: "Добро пожаловать в Astra Nexus на Rust + GPUI! Ядро astra-core (E2EE P-256, anti-TSPU 16 КБ, Engine.IO v4, SQLite WAL + FTS5) активно."
                    .into(),
                timestamp: now - 120_000,
                ..Default::default()
            },
            NexusMessage {
                id: "seed_2".into(),
                channel_id: "general".into(),
                user_id: "usr_alex".into(),
                display_name: "Алексей".into(),
                avatar: "🦊".into(),
                role: "user".into(),
                text: "Нажми «📡 18 КБ» на левой панели, чтобы прогнать живую 2-этапную пробу зеркал против VPS, или напиши сообщение ниже."
                    .into(),
                timestamp: now - 60_000,
                ..Default::default()
            },
            NexusMessage {
                id: "seed_3".into(),
                channel_id: "dm:usr_alex_usr_dev_local".into(),
                user_id: "usr_alex".into(),
                display_name: "Алексей".into(),
                avatar: "🦊".into(),
                role: "user".into(),
                text: "Этот диалог защищён сквозным шифрованием P-256 ECDH + HKDF-SHA256 + AES-256-GCM (100% совместимо с Windows/Android/iOS)."
                    .into(),
                timestamp: now - 30_000,
                ..Default::default()
            },
        ];

        let _ = store.upsert_users(&[me.clone(), peer_alex.clone()]);
        let _ = store.upsert_channels(&channels);
        let _ = store.upsert_messages(&seed_msgs);

        let _ = reduce(
            state,
            CoreAction::Bootstrap(InitialDataResponse {
                user: Some(me),
                users: vec![peer_alex],
                channels,
                server_time: Some(now),
                ..Default::default()
            }),
        );
        for m in seed_msgs {
            let _ = reduce(state, CoreAction::ReceiveMessage(m));
        }
    } else {
        let users = store.list_users().unwrap_or_default();
        let channels: Vec<NexusChannel> = existing.iter().map(|r| r.channel.clone()).collect();
        let me = users.first().cloned();
        let _ = reduce(
            state,
            CoreAction::Bootstrap(InitialDataResponse {
                user: me,
                users,
                channels: channels.clone(),
                ..Default::default()
            }),
        );
        for row in existing {
            state
                .last_activity_by_channel
                .insert(row.channel.id.clone(), row.last_activity_ms);
            state
                .unread_counts
                .insert(row.channel.id.clone(), row.unread_count);
            if let Ok(msgs) = store.list_messages(&row.channel.id, 100) {
                state.messages_by_channel.insert(row.channel.id, msgs);
            }
        }
        if let Ok(outbox) = store.list_outbox_fifo() {
            state.outbox = outbox;
        }
    }
}
