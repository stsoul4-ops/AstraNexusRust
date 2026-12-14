use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    Context, FocusHandle, Focusable, Image, ImageFormat, ImageSource, KeyDownEvent, ScrollHandle,
    SharedString, Window, div, img, prelude::*, px,
};
use parking_lot::Mutex;

use astra_core::auth::{
    AuthManager, BootstrapBundle, PasswordLoginOutcome, QrApprovalOutcome, SessionRestoreOutcome,
};
use astra_core::config::ALT_TLS_ORIGINS;
use astra_core::models::{
    DeliveryState, E2eeAttachmentMetaItem, NexusAttachment, NexusChannel, NexusMessage,
};
use astra_core::net::AstraHttpClient;
use astra_core::reducer::AppState;
use astra_core::session::{AstraSessionEngine, SessionUiEvent};
use astra_core::store::LocalStore;

use crate::platform::{DesktopPlatformHooks, PlatformSecretStoreAdapter, create_platform_hooks};
use crate::rtc::{VoiceEngine, create_voice_engine};
use crate::runtime::{DesktopCoreEvent, PickedAttachmentFile, TokioBridge};
use crate::ui::composer::{ComposerBuffer, ComposerKeyOutcome};
use crate::ui::login::{
    LoginField, LoginKeyOutcome, LoginScreenState, LoginTab, QrMatrixRender,
    copy_text_to_clipboard, field_border_color, masked_password_display, render_qr_matrix_element,
};
use crate::ui::theme::AstraTheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Server,
    DirectMessages,
}

enum AppScreen {
    RestoringSession,
    Login(Box<LoginScreenState>),
    Workspace(Box<LiveWorkspaceState>),
}

struct LiveWorkspaceState {
    engine: AstraSessionEngine,
    snapshot: AppState,
    nav_section: NavSection,
    composer: ComposerBuffer,
    timeline_scroll: ScrollHandle,
    pending_attachment: Option<PickedAttachmentFile>,
    uploading_attachment: bool,
    /// RAM-only cache of decoded/decrypted `gpui::Image` previews (NEVER written to disk for E2EE!).
    image_cache: HashMap<String, Arc<Image>>,
    images_loading: HashSet<String>,
    images_failed: HashSet<String>,
    last_scroll_autoload_ms: i64,
}

impl LiveWorkspaceState {
    fn new(engine: AstraSessionEngine) -> Self {
        let snapshot = engine.snapshot_state();
        Self {
            engine,
            snapshot,
            nav_section: NavSection::Server,
            composer: ComposerBuffer::default(),
            timeline_scroll: ScrollHandle::new(),
            pending_attachment: None,
            uploading_attachment: false,
            image_cache: HashMap::new(),
            images_loading: HashSet::new(),
            images_failed: HashSet::new(),
            last_scroll_autoload_ms: 0,
        }
    }

    fn visible_channels(&self) -> Vec<NexusChannel> {
        match self.nav_section {
            NavSection::Server => self
                .snapshot
                .channels
                .iter()
                .filter(|c| !c.is_dm())
                .cloned()
                .collect(),
            NavSection::DirectMessages => self
                .snapshot
                .sorted_dm_channels()
                .into_iter()
                .cloned()
                .collect(),
        }
    }

    fn active_channel(&self) -> Option<&NexusChannel> {
        let id = self.snapshot.active_channel_id.as_deref()?;
        self.snapshot.channels.iter().find(|c| c.id == id)
    }
}

/// Top-level GPUI application view orchestrating Session Restore -> Login (Password/2FA/QR) -> Live Workspace.
pub struct AstraWorkspaceView {
    focus_handle: FocusHandle,
    screen: AppScreen,
    auth: AuthManager,
    http: AstraHttpClient,
    store: LocalStore,
    platform: Arc<dyn DesktopPlatformHooks>,
    #[allow(dead_code)]
    voice: Box<dyn VoiceEngine>,
    probe_in_flight: bool,
    active_origin: String,
    route_16k_capped: bool,
    transport_badge: SharedString,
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
        let secret_adapter = Arc::new(PlatformSecretStoreAdapter::new(platform.clone()));
        let auth = AuthManager::new(http.clone(), store.clone(), secret_adapter);

        // Listen for background tokio events without ever blocking GPUI's UI thread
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

        // Kick off initial 2-stage mirror discovery + saved session restore on tokio
        let bridge = cx.global::<TokioBridge>();
        let tx = bridge.sender();
        let auth_clone = auth.clone();
        let http_clone = http.clone();
        bridge.spawn(async move {
            let _ = tx.send(DesktopCoreEvent::MirrorProbeStarted).await;
            let probe_res = http_clone.discover_and_select_mirror(None).await;
            match probe_res {
                Ok(win) => {
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Ok(win)))
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::MirrorProbeFinished(Err(err.to_string())))
                        .await;
                }
            }
            let restore_res = auth_clone
                .restore_session()
                .await
                .map_err(|e| e.to_string());
            let _ = tx
                .send(DesktopCoreEvent::SessionRestoreFinished(restore_res))
                .await;
        });

        let status_banner: SharedString = format!(
            "{} • SQLite WAL v{} • Проверка сохранённой сессии...",
            platform.platform_name(),
            store.schema_version().unwrap_or(1),
        )
        .into();

        Self {
            focus_handle,
            screen: AppScreen::RestoringSession,
            auth,
            http,
            store,
            platform,
            voice,
            probe_in_flight: true,
            active_origin: default_origin.to_string(),
            route_16k_capped: false,
            transport_badge: "Поиск зеркала (?probe=18k)...".into(),
            status_banner,
        }
    }

    fn enter_workspace(&mut self, bundle: BootstrapBundle, cx: &mut Context<Self>) {
        if let AppScreen::Login(ref mut login) = self.screen {
            login.cancel_qr();
        }
        let offline_cached = bundle.offline_cached;
        let engine =
            AstraSessionEngine::from_bootstrap(self.http.clone(), self.store.clone(), bundle);
        engine.start();

        // Forward `AstraSessionEngine` UI events into `TokioBridge` -> GPUI
        let mut engine_rx = engine.subscribe_ui();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match engine_rx.recv().await {
                    Ok(SessionUiEvent::StateChanged) => {
                        let _ = tx.send(DesktopCoreEvent::EngineStateChanged).await;
                    }
                    Ok(SessionUiEvent::SessionRevoked) => {
                        let _ = tx
                            .send(DesktopCoreEvent::SessionRevoked(
                                "Сессия завершена на другом устройстве. Войдите снова.".into(),
                            ))
                            .await;
                        break;
                    }
                    Ok(SessionUiEvent::AccountBanned(reason)) => {
                        let _ = tx.send(DesktopCoreEvent::SessionRevoked(reason)).await;
                        break;
                    }
                    Ok(SessionUiEvent::Notice(msg)) => {
                        let _ = tx.send(DesktopCoreEvent::StatusNotice(msg)).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let _ = tx.send(DesktopCoreEvent::EngineStateChanged).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Trigger initial page load for active channel
        let initial_ch = engine.snapshot_state().active_channel_id.clone();
        if let Some(ch_id) = initial_ch {
            let eng = engine.clone();
            cx.global::<TokioBridge>().spawn(async move {
                eng.select_channel(&ch_id).await;
            });
        }

        self.status_banner = if offline_cached {
            "Офлайн-режим (кэш SQLite WAL) • ожидание связи...".into()
        } else {
            format!(
                "В сети • E2EE P-256 активен • {}",
                self.platform.platform_name()
            )
            .into()
        };
        self.screen = AppScreen::Workspace(Box::new(LiveWorkspaceState::new(engine)));
        cx.notify();
    }

    fn handle_core_event(&mut self, ev: DesktopCoreEvent, cx: &mut Context<Self>) {
        match ev {
            DesktopCoreEvent::MirrorProbeStarted => {
                self.probe_in_flight = true;
                self.transport_badge = "Проба зеркал ?probe=18k...".into();
            }
            DesktopCoreEvent::MirrorProbeFinished(Ok(res)) => {
                self.probe_in_flight = false;
                self.active_origin = res.origin.clone();
                self.route_16k_capped = res.route_16k_capped;
                let mode = if res.route_16k_capped {
                    "16 KB Anti-TSPU (Slice + Polling)"
                } else {
                    "Direct Alt-TLS"
                };
                self.transport_badge = format!("{mode} • {} ms", res.latency_ms).into();
                self.status_banner =
                    format!("Зеркало: {} ({} ms)", res.origin, res.latency_ms).into();
            }
            DesktopCoreEvent::MirrorProbeFinished(Err(err)) => {
                self.probe_in_flight = false;
                self.transport_badge = "Нет ответа от зеркал".into();
                self.status_banner = format!("Проба зеркал: {err}").into();
            }
            DesktopCoreEvent::SessionRestoreFinished(res) => match res {
                Ok(SessionRestoreOutcome::Restored(bundle)) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Ok(SessionRestoreOutcome::NeedsLogin) => {
                    self.screen = AppScreen::Login(Box::default());
                    self.status_banner = "Войдите в аккаунт Astra Nexus".into();
                }
                Ok(SessionRestoreOutcome::Banned(reason)) => {
                    let login = LoginScreenState {
                        error_message: Some(reason),
                        ..Default::default()
                    };
                    self.screen = AppScreen::Login(Box::new(login));
                }
                Err(err) => {
                    let login = LoginScreenState {
                        error_message: Some(format!("Ошибка восстановления сессии: {err}")),
                        ..Default::default()
                    };
                    self.screen = AppScreen::Login(Box::new(login));
                }
            },
            DesktopCoreEvent::PasswordLoginFinished(res) => match res {
                Ok(PasswordLoginOutcome::Authenticated(bundle)) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Ok(PasswordLoginOutcome::Requires2FA { message }) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.requires_2fa = true;
                        login.active_field = LoginField::Totp;
                        login.error_message = None;
                        login.info_message = Some(message);
                    }
                }
                Ok(PasswordLoginOutcome::Invalid2FA { message }) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.requires_2fa = true;
                        login.active_field = LoginField::Totp;
                        login.totp_code.clear();
                        login.error_message = Some(message);
                    }
                }
                Err(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.submitting = false;
                        login.error_message = Some(err);
                    }
                }
            },
            DesktopCoreEvent::QrSessionStarted(res) => {
                if let AppScreen::Login(ref mut login) = self.screen {
                    login.qr_loading = false;
                    match res {
                        Ok((info, guard)) => {
                            login.qr_matrix = QrMatrixRender::from_payload(&info.payload);
                            login.qr_payload = Some(info.payload);
                            login.qr_cancel_guard = Some(guard);
                            login.qr_status_text =
                                "Отсканируйте QR в мобильном приложении Astra Nexus (подписка qr:<id> активна)".into();
                            login.error_message = None;
                        }
                        Err(err) => {
                            login.qr_status_text = format!("Ошибка создания QR: {err}");
                            login.error_message = Some(err);
                        }
                    }
                }
            }
            DesktopCoreEvent::QrApprovalUpdate(outcome) => match outcome {
                QrApprovalOutcome::Approved { token, user } => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.qr_status_text = format!(
                            "Подтверждено ({})! Загрузка чатов...",
                            user.effective_display_name()
                        );
                    }
                    let auth = self.auth.clone();
                    let tx = cx.global::<TokioBridge>().sender();
                    cx.global::<TokioBridge>().spawn(async move {
                        let res = auth
                            .complete_login_bootstrap(token, *user)
                            .await
                            .map(Box::new)
                            .map_err(|e| e.to_string());
                        let _ = tx.send(DesktopCoreEvent::QrBootstrapFinished(res)).await;
                    });
                }
                QrApprovalOutcome::Expired => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.cancel_qr();
                        login.qr_status_text =
                            "Срок действия QR-кода истёк (150 с). Нажмите «Обновить QR».".into();
                    }
                }
                QrApprovalOutcome::Cancelled => {}
                QrApprovalOutcome::Error(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.error_message = Some(err);
                    }
                }
            },
            DesktopCoreEvent::QrBootstrapFinished(res) => match res {
                Ok(bundle) => {
                    self.enter_workspace(*bundle, cx);
                    return;
                }
                Err(err) => {
                    if let AppScreen::Login(ref mut login) = self.screen {
                        login.error_message =
                            Some(format!("Ошибка загрузки данных после QR: {err}"));
                    }
                }
            },
            DesktopCoreEvent::EngineStateChanged => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                    let total_unread: u32 = ws.snapshot.unread_counts.values().sum();
                    self.platform.set_tray_unread_count(total_unread);
                    self.schedule_image_previews(cx);
                }
            }
            DesktopCoreEvent::SessionRevoked(reason) => {
                if let AppScreen::Workspace(ref ws) = self.screen {
                    ws.engine.stop();
                }
                self.auth.wipe_local_session_keep_e2ee_key();
                self.screen = AppScreen::Login(Box::new(LoginScreenState {
                    error_message: Some(reason),
                    ..Default::default()
                }));
            }
            DesktopCoreEvent::AttachmentPicked(maybe_file) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && let Some(file) = maybe_file
                {
                    self.status_banner = format!(
                        "Прикреплён файл: {} ({})",
                        file.file_name,
                        format_bytes(file.bytes.len() as u64)
                    )
                    .into();
                    ws.pending_attachment = Some(file);
                }
            }
            DesktopCoreEvent::AttachmentUploadFinished(res) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.uploading_attachment = false;
                    match res {
                        Ok(()) => {
                            self.status_banner =
                                "Файл загружен через anti-TSPU чанки и отправлен".into();
                        }
                        Err(err) => {
                            self.status_banner = format!("Ошибка отправки файла: {err}").into();
                        }
                    }
                }
            }
            DesktopCoreEvent::ImagePreviewReady { cache_key, image } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.images_loading.remove(&cache_key);
                    // Bound RAM LRU image preview map to 60 decoded images
                    if ws.image_cache.len() >= 60
                        && let Some(first_key) = ws.image_cache.keys().next().cloned()
                    {
                        ws.image_cache.remove(&first_key);
                    }
                    ws.image_cache.insert(cache_key, image);
                }
            }
            DesktopCoreEvent::ImagePreviewFailed { cache_key } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.images_loading.remove(&cache_key);
                    ws.images_failed.insert(cache_key);
                }
            }
            DesktopCoreEvent::AttachmentDownloadFinished(res) => match res {
                Ok(saved_path) => {
                    self.status_banner = format!("Сохранено: {saved_path}").into();
                }
                Err(err) => {
                    self.status_banner = format!("Ошибка скачивания: {err}").into();
                }
            },
            DesktopCoreEvent::LoggedOut => {
                self.screen = AppScreen::Login(Box::new(LoginScreenState {
                    info_message: Some("Вы вышли из аккаунта".into()),
                    ..Default::default()
                }));
                self.status_banner = "Сессия завершена".into();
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
        bridge.spawn(async move {
            let _ = tx.send(DesktopCoreEvent::MirrorProbeStarted).await;
            let res = http
                .discover_and_select_mirror(None)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::MirrorProbeFinished(res)).await;
        });
        cx.notify();
    }

    fn submit_password_login(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        if login.submitting {
            return;
        }
        let username = login.username.trim().to_string();
        let password = login.password.clone();
        let totp = if login.requires_2fa {
            Some(login.totp_code.trim().to_string())
        } else {
            None
        };
        if username.is_empty() || password.is_empty() {
            login.error_message = Some("Введите логин и пароль".into());
            cx.notify();
            return;
        }
        login.submitting = true;
        login.error_message = None;

        let auth = self.auth.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = auth
                .login_password(&username, &password, totp.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::PasswordLoginFinished(res)).await;
        });
        cx.notify();
    }

    fn start_qr_login(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Login(ref mut login) = self.screen else {
            return;
        };
        login.cancel_qr();
        login.qr_loading = true;
        login.qr_payload = None;
        login.qr_matrix = None;
        login.qr_status_text = "Генерация QR-кода и подписка на комнату qr:<id>...".into();
        login.error_message = None;

        let auth = self.auth.clone();
        let device_info = format!("Astra Nexus Desktop ({})", self.platform.platform_name());
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match auth.start_qr_login(&device_info).await {
                Ok(handle) => {
                    let (info, result_rx, cancel_guard) = handle.split();
                    let guard_arc = Arc::new(Mutex::new(Some(cancel_guard)));
                    let _ = tx
                        .send(DesktopCoreEvent::QrSessionStarted(Ok((info, guard_arc))))
                        .await;
                    if let Ok(outcome) = result_rx.await {
                        let _ = tx.send(DesktopCoreEvent::QrApprovalUpdate(outcome)).await;
                    }
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::QrSessionStarted(Err(err.to_string())))
                        .await;
                }
            }
        });
        cx.notify();
    }

    fn trigger_logout(&mut self, cx: &mut Context<Self>) {
        if let AppScreen::Workspace(ref ws) = self.screen {
            ws.engine.stop();
        }
        let auth = self.auth.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = auth.logout().await;
            let _ = tx.send(DesktopCoreEvent::LoggedOut).await;
        });
        cx.notify();
    }

    fn trigger_pick_attachment(&mut self, cx: &mut Context<Self>) {
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Выберите файл или изображение для отправки")
                .pick_file()
                .await;
            let payload = if let Some(handle) = picked {
                let file_name = handle.file_name();
                let bytes = handle.read().await;
                if bytes.is_empty() {
                    None
                } else {
                    let mime_type = guess_mime_from_filename(&file_name).to_string();
                    Some(PickedAttachmentFile {
                        file_name,
                        mime_type,
                        bytes,
                    })
                }
            } else {
                None
            };
            let _ = tx.send(DesktopCoreEvent::AttachmentPicked(payload)).await;
        });
    }

    fn submit_workspace_composer(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(channel_id) = ws.snapshot.active_channel_id.clone() else {
            return;
        };
        let caption = ws.composer.take_trimmed().unwrap_or_default();
        let pending_file = ws.pending_attachment.take();

        if let Some(file) = pending_file {
            ws.uploading_attachment = true;
            self.status_banner = format!(
                "Загрузка {} через /api/chat/upload/* (anti-TSPU)...",
                file.file_name
            )
            .into();
            let engine = ws.engine.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let res = engine
                    .send_attachment_message(
                        &channel_id,
                        caption,
                        file.file_name,
                        file.mime_type,
                        file.bytes,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = tx
                    .send(DesktopCoreEvent::AttachmentUploadFinished(res))
                    .await;
            });
            cx.notify();
            return;
        }

        if caption.is_empty() {
            return;
        }
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = engine.send_text_message(&channel_id, caption).await;
        });
        cx.notify();
    }

    fn trigger_download_attachment(
        &mut self,
        att: NexusAttachment,
        e2ee_meta: Option<E2eeAttachmentMetaItem>,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let platform = self.platform.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.status_banner = "Скачивание вложения через /api/media/chunk...".into();

        cx.global::<TokioBridge>().spawn(async move {
            match engine
                .download_and_decrypt_attachment(&att, e2ee_meta.as_ref())
                .await
            {
                Ok(dec) => {
                    let save_handle = rfd::AsyncFileDialog::new()
                        .set_title("Сохранить файл из Astra Nexus")
                        .set_file_name(&dec.file_name)
                        .save_file()
                        .await;
                    if let Some(handle) = save_handle {
                        let path = handle.path().to_path_buf();
                        match std::fs::write(&path, &dec.bytes) {
                            Ok(()) => {
                                let _ = platform.apply_download_security_mark(&path);
                                let _ = tx
                                    .send(DesktopCoreEvent::AttachmentDownloadFinished(Ok(path
                                        .display()
                                        .to_string())))
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(DesktopCoreEvent::AttachmentDownloadFinished(Err(
                                        e.to_string()
                                    )))
                                    .await;
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::AttachmentDownloadFinished(Err(
                            err.to_string()
                        )))
                        .await;
                }
            }
        });
        cx.notify();
    }

    /// Automatically loads and decrypts (in RAM!) image attachments visible in the active channel.
    fn schedule_image_previews(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let mut to_fetch = Vec::new();
        for msg in ws.snapshot.active_messages() {
            if msg.is_view_once() {
                continue;
            }
            let Some((att, meta)) = primary_attachment_and_meta(msg) else {
                continue;
            };
            if att.url.is_empty() {
                continue;
            }
            let effective_mime = meta
                .as_ref()
                .map(|m| m.mime.as_str())
                .or(att.file_type.as_deref())
                .unwrap_or("");
            let Some(img_fmt) = image_format_from_mime_or_name(
                effective_mime,
                meta.as_ref()
                    .map(|m| m.name.as_str())
                    .or(att.file_name.as_deref())
                    .unwrap_or(&att.url),
            ) else {
                continue;
            };
            let cache_key = attachment_cache_key(&msg.id, &att.url);
            if ws.image_cache.contains_key(&cache_key)
                || ws.images_loading.contains(&cache_key)
                || ws.images_failed.contains(&cache_key)
            {
                continue;
            }
            ws.images_loading.insert(cache_key.clone());
            to_fetch.push((cache_key, att, meta, img_fmt));
        }

        if to_fetch.is_empty() {
            return;
        }
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        for (cache_key, att, meta, img_fmt) in to_fetch {
            let eng = engine.clone();
            let tx_c = tx.clone();
            cx.global::<TokioBridge>().spawn(async move {
                match eng
                    .download_and_decrypt_attachment(&att, meta.as_ref())
                    .await
                {
                    Ok(dec) if !dec.bytes.is_empty() => {
                        let image = Arc::new(Image::from_bytes(img_fmt, dec.bytes));
                        let _ = tx_c
                            .send(DesktopCoreEvent::ImagePreviewReady { cache_key, image })
                            .await;
                    }
                    _ => {
                        let _ = tx_c
                            .send(DesktopCoreEvent::ImagePreviewFailed { cache_key })
                            .await;
                    }
                }
            });
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match &mut self.screen {
            AppScreen::RestoringSession => {}
            AppScreen::Login(login) => match login.handle_key_down(event, cx) {
                LoginKeyOutcome::Ignored => {}
                LoginKeyOutcome::Changed => cx.notify(),
                LoginKeyOutcome::SubmitPassword => self.submit_password_login(cx),
            },
            AppScreen::Workspace(ws) => match ws.composer.handle_key_down(event, cx) {
                ComposerKeyOutcome::Ignored => {}
                ComposerKeyOutcome::Changed => {
                    if let Some(ch) = ws.snapshot.active_channel_id.clone() {
                        let eng = ws.engine.clone();
                        cx.global::<TokioBridge>().spawn(async move {
                            eng.send_typing(&ch).await;
                        });
                    }
                    cx.notify();
                }
                ComposerKeyOutcome::Submit(text) => {
                    ws.composer.text = text;
                    self.submit_workspace_composer(cx);
                }
            },
        }
    }

    fn render_restoring(&self) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(AstraTheme::bg_rail())
            .text_color(AstraTheme::text_primary())
            .child(
                div()
                    .size(px(64.0))
                    .rounded_2xl()
                    .bg(AstraTheme::accent_primary())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_2xl()
                    .child("✦"),
            )
            .child(div().text_lg().child("Astra Nexus • Rust + GPUI"))
            .child(
                div()
                    .text_sm()
                    .text_color(AstraTheme::text_secondary())
                    .child(self.status_banner.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(AstraTheme::text_muted())
                    .child(self.transport_badge.clone()),
            )
    }

    fn render_login(&self, login: &LoginScreenState, cx: &mut Context<Self>) -> gpui::Div {
        let transport_color = if self.route_16k_capped {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_e2ee()
        };

        let user_display = if login.username.is_empty() {
            if login.active_field == LoginField::Username {
                "▌".to_string()
            } else {
                "Введите логин".to_string()
            }
        } else if login.active_field == LoginField::Username {
            format!("{}▌", login.username)
        } else {
            login.username.clone()
        };

        let pass_display =
            masked_password_display(&login.password, login.active_field == LoginField::Password);

        let totp_display = if login.totp_code.is_empty() {
            if login.active_field == LoginField::Totp {
                "▌".to_string()
            } else {
                "6-значный код или backup-код".to_string()
            }
        } else if login.active_field == LoginField::Totp {
            format!("{}▌", login.totp_code)
        } else {
            login.totp_code.clone()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .bg(AstraTheme::bg_rail())
            .text_color(AstraTheme::text_primary())
            .child(
                div()
                    .w(px(440.0))
                    .p_6()
                    .rounded_2xl()
                    .bg(AstraTheme::bg_sidebar())
                    .border_1()
                    .border_color(AstraTheme::border_subtle())
                    .flex()
                    .flex_col()
                    .gap_4()
                    // Brand header + live 18KB mirror status
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .size(px(40.0))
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
                                            .flex()
                                            .flex_col()
                                            .child(div().text_base().child("Astra Nexus"))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_muted())
                                                    .child("Rust + GPUI • E2EE + Anti-TSPU"),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("login-probe-18k")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(transport_color)
                                    .text_xs()
                                    .text_color(transport_color)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_mirror_probe(cx);
                                    }))
                                    .child(if self.probe_in_flight {
                                        "⏳ 18 КБ..."
                                    } else {
                                        "📡 18 КБ"
                                    }),
                            ),
                    )
                    // Active mirror badge
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(AstraTheme::bg_rail())
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(div().text_color(transport_color).child(self.transport_badge.clone()))
                            .child(
                                div()
                                    .text_color(AstraTheme::text_muted())
                                    .child(self.active_origin.clone()),
                            ),
                    )
                    // Tabs: Password+2FA | QR Code
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("tab-login-password")
                                    .flex_1()
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if login.tab == LoginTab::Password {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Login(ref mut l) = this.screen {
                                            l.cancel_qr();
                                            l.tab = LoginTab::Password;
                                            cx.notify();
                                        }
                                    }))
                                    .child("🔑 Пароль и 2FA"),
                            )
                            .child(
                                div()
                                    .id("tab-login-qr")
                                    .flex_1()
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if login.tab == LoginTab::QrCode {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Login(ref mut l) = this.screen {
                                            l.tab = LoginTab::QrCode;
                                        }
                                        this.start_qr_login(cx);
                                    }))
                                    .child("📱 Вход по QR"),
                            ),
                    )
                    // Error / Info notices
                    .when_some(login.error_message.clone(), |el, err| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(AstraTheme::bg_surface())
                                .border_1()
                                .border_color(AstraTheme::accent_danger())
                                .text_xs()
                                .text_color(AstraTheme::accent_danger())
                                .child(err),
                        )
                    })
                    .when_some(login.info_message.clone(), |el, info| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(AstraTheme::bg_surface())
                                .border_1()
                                .border_color(AstraTheme::accent_e2ee())
                                .text_xs()
                                .text_color(AstraTheme::accent_e2ee())
                                .child(info),
                        )
                    })
                    // Tab content
                    .child(match login.tab {
                        LoginTab::Password => div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Логин"),
                                    )
                                    .child(
                                        div()
                                            .id("field-username")
                                            .px_3()
                                            .py_2()
                                            .rounded_lg()
                                            .cursor_text()
                                            .bg(AstraTheme::bg_surface())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Username,
                                            ))
                                            .text_sm()
                                            .text_color(if login.username.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Username;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(user_display),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Пароль"),
                                    )
                                    .child(
                                        div()
                                            .id("field-password")
                                            .px_3()
                                            .py_2()
                                            .rounded_lg()
                                            .cursor_text()
                                            .bg(AstraTheme::bg_surface())
                                            .border_1()
                                            .border_color(field_border_color(
                                                login.active_field == LoginField::Password,
                                            ))
                                            .text_sm()
                                            .text_color(if login.password.is_empty() {
                                                AstraTheme::text_muted()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Login(ref mut l) = this.screen {
                                                    l.active_field = LoginField::Password;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(pass_display),
                                    ),
                            )
                            .when(login.requires_2fa, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(AstraTheme::accent_e2ee())
                                                .child("Код двухфакторной защиты (2FA / backup)"),
                                        )
                                        .child(
                                            div()
                                                .id("field-totp")
                                                .px_3()
                                                .py_2()
                                                .rounded_lg()
                                                .cursor_text()
                                                .bg(AstraTheme::bg_surface())
                                                .border_1()
                                                .border_color(field_border_color(
                                                    login.active_field == LoginField::Totp,
                                                ))
                                                .text_sm()
                                                .text_color(if login.totp_code.is_empty() {
                                                    AstraTheme::text_muted()
                                                } else {
                                                    AstraTheme::text_primary()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let AppScreen::Login(ref mut l) = this.screen {
                                                        l.active_field = LoginField::Totp;
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(totp_display),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("btn-login-submit")
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_primary())
                                    .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                    .flex()
                                    .justify_center()
                                    .text_sm()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_password_login(cx);
                                    }))
                                    .child(if login.submitting {
                                        "⏳ Выполняется вход..."
                                    } else if login.requires_2fa {
                                        "Подтвердить 2FA и войти"
                                    } else {
                                        "Войти"
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("Tab — переключить поле • Enter — войти • Cmd/Ctrl+V — вставить"),
                            ),
                        LoginTab::QrCode => div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .when_some(login.qr_matrix.as_ref(), |el, mat| {
                                el.child(render_qr_matrix_element(mat))
                            })
                            .when(login.qr_matrix.is_none(), |el| {
                                el.child(
                                    div()
                                        .size(px(180.0))
                                        .rounded_xl()
                                        .bg(AstraTheme::bg_surface())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child(if login.qr_loading {
                                            "⏳ Загрузка QR..."
                                        } else {
                                            "QR не активен"
                                        }),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_secondary())
                                    .child(login.qr_status_text.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("btn-qr-refresh")
                                            .px_3()
                                            .py_2()
                                            .rounded_lg()
                                            .cursor_pointer()
                                            .bg(AstraTheme::bg_surface())
                                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                            .text_xs()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.start_qr_login(cx);
                                            }))
                                            .child("🔄 Обновить QR"),
                                    )
                                    .when_some(login.qr_payload.clone(), |el, payload| {
                                        el.child(
                                            div()
                                                .id("btn-qr-copy")
                                                .px_3()
                                                .py_2()
                                                .rounded_lg()
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_primary())
                                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                                .text_xs()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    copy_text_to_clipboard(&payload, cx);
                                                    if let AppScreen::Login(ref mut l) = this.screen {
                                                        l.info_message =
                                                            Some("Код astra-qr:... скопирован в буфер обмена".into());
                                                    }
                                                    cx.notify();
                                                }))
                                                .child("📋 Копировать код"),
                                        )
                                    }),
                            ),
                    }),
            )
    }

    fn render_workspace(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        // Trigger image preview loading & scroll-top auto-pagination check cleanly
        self.schedule_image_previews(cx);

        let now_ms = unix_now_ms();
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return div();
        };

        // Auto-load older messages when user scrolls to top of an already-scrollable timeline
        let scroll_off = ws.timeline_scroll.offset();
        let max_scroll = ws.timeline_scroll.max_offset();
        if max_scroll.y > px(80.0)
            && scroll_off.y >= px(-8.0)
            && now_ms - ws.last_scroll_autoload_ms > 2_000
            && let Some(active_ch_id) = ws.snapshot.active_channel_id.clone()
            && ws.snapshot.has_more_messages(&active_ch_id)
            && !ws.snapshot.loading_older_by_channel.contains(&active_ch_id)
            && !ws.snapshot.active_messages().is_empty()
        {
            ws.last_scroll_autoload_ms = now_ms;
            let eng = ws.engine.clone();
            cx.global::<TokioBridge>().spawn(async move {
                let _ = eng.load_older_messages(&active_ch_id).await;
            });
        }

        let channels = ws.visible_channels();
        let active_id = ws.snapshot.active_channel_id.clone().unwrap_or_default();
        let active_ch = ws.active_channel().cloned();
        let messages: Vec<NexusMessage> = ws.snapshot.active_messages().to_vec();
        let is_dm_active = active_ch.as_ref().is_some_and(NexusChannel::is_dm);
        let dm_peer_online = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_id_for_channel(&c.id))
            .is_some_and(|pid| ws.snapshot.is_user_online(&pid));
        let dm_peer_has_e2ee = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_for_channel(&c.id))
            .and_then(|u| u.e2ee_public_key.as_deref())
            .is_some_and(|k| !k.trim().is_empty());

        let has_more = ws.snapshot.has_more_messages(&active_id);
        let loading_older = ws.snapshot.loading_older_by_channel.contains(&active_id);
        let typing_names = ws.snapshot.typing_names_for_channel(&active_id, now_ms);
        let server_title = if ws.snapshot.server_name.trim().is_empty() {
            "Astra Nexus".to_string()
        } else {
            ws.snapshot.server_name.clone()
        };
        let me_label = ws
            .snapshot
            .current_user
            .as_ref()
            .map(|u| format!("{} (@{})", u.effective_display_name(), u.username))
            .unwrap_or_else(|| "Авторизован".into());
        let rt_connected = ws.snapshot.realtime_connected;
        let rt_label = if rt_connected {
            format!("● {}", ws.snapshot.realtime_transport)
        } else {
            format!("○ {}", ws.snapshot.realtime_transport)
        };
        let nav_section = ws.nav_section;
        let composer_text = ws.composer.text.clone();
        let pending_att_info = ws
            .pending_attachment
            .as_ref()
            .map(|f| (f.file_name.clone(), f.bytes.len() as u64));
        let uploading_att = ws.uploading_attachment;
        let scroll_handle = ws.timeline_scroll.clone();
        let image_cache_snapshot = ws.image_cache.clone();
        let images_loading_snapshot = ws.images_loading.clone();

        // Precompute channel metadata tuples so closures don't borrow `ws`
        let channel_rows: Vec<(NexusChannel, bool, u32, Option<bool>)> = channels
            .into_iter()
            .map(|ch| {
                let selected = ch.id == active_id;
                let unread = ws.snapshot.unread_counts.get(&ch.id).copied().unwrap_or(0);
                let peer_online = if ch.is_dm() {
                    ws.snapshot
                        .dm_peer_id_for_channel(&ch.id)
                        .map(|pid| ws.snapshot.is_user_online(&pid))
                } else {
                    None
                };
                (ch, selected, unread, peer_online)
            })
            .collect();

        let transport_color = if self.route_16k_capped {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_e2ee()
        };

        div()
            .flex()
            .size_full()
            .bg(AstraTheme::bg_canvas())
            .text_color(AstraTheme::text_primary())
            // 1. Far-left navigation rail
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(76.0))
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
                                    .w(px(56.0))
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if nav_section == NavSection::Server {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.nav_section = NavSection::Server;
                                            cx.notify();
                                        }
                                    }))
                                    .child("🛰️")
                                    .child("Сервер"),
                            )
                            .child(
                                div()
                                    .id("nav-dms")
                                    .w(px(56.0))
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(if nav_section == NavSection::DirectMessages {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.nav_section = NavSection::DirectMessages;
                                            cx.notify();
                                        }
                                    }))
                                    .child("💬")
                                    .child("ЛС"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .items_center()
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
                            )
                            .child(
                                div()
                                    .id("btn-logout")
                                    .w(px(58.0))
                                    .py_2()
                                    .px_1()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(AstraTheme::bg_surface())
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .border_1()
                                    .border_color(AstraTheme::accent_danger())
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .text_xs()
                                    .text_color(AstraTheme::accent_danger())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_logout(cx);
                                    }))
                                    .child("🚪")
                                    .child("Выйти"),
                            ),
                    ),
            )
            // 2. Sidebar (Server channels / Live DMs with online indicators)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(260.0))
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
                                    .child(match nav_section {
                                        NavSection::Server => server_title,
                                        NavSection::DirectMessages => "Личные сообщения (ЛС)".into(),
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .child(
                                        div()
                                            .text_color(if rt_connected {
                                                AstraTheme::accent_e2ee()
                                            } else {
                                                AstraTheme::accent_tspu_warn()
                                            })
                                            .child(rt_label),
                                    )
                                    .child(
                                        div()
                                            .text_color(AstraTheme::text_muted())
                                            .child(me_label),
                                    ),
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
                            .children(channel_rows.into_iter().map(
                                |(ch, is_selected, unread, peer_online)| {
                                    let ch_id = ch.id.clone();
                                    let prefix = if ch.is_dm() {
                                        "🔒"
                                    } else if ch.is_voice() {
                                        "🔊"
                                    } else if ch.is_saved() {
                                        "🔖"
                                    } else if ch.is_group() {
                                        "👥"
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
                                            if let AppScreen::Workspace(ref w) = this.screen {
                                                let eng = w.engine.clone();
                                                let target = ch_id.clone();
                                                cx.global::<TokioBridge>().spawn(async move {
                                                    eng.select_channel(&target).await;
                                                });
                                            }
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
                                                .when_some(peer_online, |el, online| {
                                                    el.child(
                                                        div()
                                                            .size(px(8.0))
                                                            .rounded_full()
                                                            .bg(if online {
                                                                AstraTheme::accent_e2ee()
                                                            } else {
                                                                AstraTheme::text_muted()
                                                            }),
                                                    )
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
                                },
                            )),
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
                                    .child(self.transport_badge.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child(self.active_origin.clone()),
                            ),
                    ),
            )
            // 3. Main chat timeline + attachments + typing + composer
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    // Header bar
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
                                                .text_xs()
                                                .text_color(if dm_peer_online {
                                                    AstraTheme::accent_e2ee()
                                                } else {
                                                    AstraTheme::text_muted()
                                                })
                                                .child(if dm_peer_online {
                                                    "● В сети"
                                                } else {
                                                    "○ Не в сети"
                                                }),
                                        )
                                    })
                                    .when(is_dm_active && dm_peer_has_e2ee, |el| {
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
                                                .child("🔒 E2EE P-256"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .child(self.status_banner.clone()),
                                    )
                                    .child(
                                        div()
                                            .id("btn-delta-sync")
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(AstraTheme::bg_surface())
                                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                            .text_xs()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref w) = this.screen {
                                                    let eng = w.engine.clone();
                                                    let tx = cx.global::<TokioBridge>().sender();
                                                    cx.global::<TokioBridge>().spawn(async move {
                                                        match eng.sync_delta_now().await {
                                                            Ok(n) => {
                                                                let _ = tx
                                                                    .send(DesktopCoreEvent::StatusNotice(format!(
                                                                        "Дельта-синк: получено {n} сообщ."
                                                                    )))
                                                                    .await;
                                                            }
                                                            Err(e) => {
                                                                let _ = tx
                                                                    .send(DesktopCoreEvent::StatusNotice(format!(
                                                                        "Ошибка синка: {e}"
                                                                    )))
                                                                    .await;
                                                            }
                                                        }
                                                    });
                                                }
                                            }))
                                            .child("🔄 Синхр."),
                                    ),
                            ),
                    )
                    // Scrollable message timeline
                    .child(
                        div()
                            .id("message-timeline-scroll")
                            .track_scroll(&scroll_handle)
                            .flex_1()
                            .overflow_y_scroll()
                            .px_5()
                            .py_4()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .when(has_more && !active_id.is_empty(), |el| {
                                let target_ch = active_id.clone();
                                el.child(
                                    div()
                                        .flex()
                                        .justify_center()
                                        .child(
                                            div()
                                                .id("btn-load-older")
                                                .px_3()
                                                .py_1()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::bg_surface())
                                                .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                                .border_1()
                                                .border_color(AstraTheme::border_subtle())
                                                .text_xs()
                                                .text_color(AstraTheme::text_secondary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref w) = this.screen {
                                                        let eng = w.engine.clone();
                                                        let ch = target_ch.clone();
                                                        cx.global::<TokioBridge>().spawn(async move {
                                                            let _ = eng.load_older_messages(&ch).await;
                                                        });
                                                    }
                                                }))
                                                .child(if loading_older {
                                                    "⏳ Загрузка истории..."
                                                } else {
                                                    "↑ Загрузить ранние сообщения"
                                                }),
                                        ),
                                )
                            })
                            .children(messages.into_iter().map(|msg| {
                                let badge = match msg.delivery_state {
                                    Some(DeliveryState::Sending) => "⏳ отправка",
                                    Some(DeliveryState::Queued) => "📦 outbox",
                                    Some(DeliveryState::Failed) => "⚠️ повтор...",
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
                                let att_pair = primary_attachment_and_meta(&msg);

                                div()
                                    .p_3()
                                    .rounded_xl()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(AstraTheme::border_subtle())
                                    .flex()
                                    .flex_col()
                                    .gap_2()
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
                                                                .text_color(
                                                                    AstraTheme::accent_tspu_warn(),
                                                                )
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
                                    .when(!body_text.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_sm()
                                                .text_color(AstraTheme::text_primary())
                                                .child(body_text),
                                        )
                                    })
                                    .when_some(att_pair, |el, (att, meta)| {
                                        let cache_key = attachment_cache_key(&msg.id, &att.url);
                                        let cached_img = image_cache_snapshot.get(&cache_key).cloned();
                                        let is_img_loading = images_loading_snapshot.contains(&cache_key);
                                        let display_name = meta
                                            .as_ref()
                                            .map(|m| m.name.clone())
                                            .or_else(|| att.file_name.clone())
                                            .unwrap_or_else(|| "Вложение".into());
                                        let size_str = att
                                            .size
                                            .map(format_bytes)
                                            .unwrap_or_default();
                                        let is_enc = meta.is_some() || att.encrypted.unwrap_or(false);
                                        let dl_id = SharedString::from(format!("dl-{}", msg.id));

                                        el.child(
                                            div()
                                                .p_2()
                                                .rounded_lg()
                                                .bg(AstraTheme::bg_rail())
                                                .border_1()
                                                .border_color(AstraTheme::border_subtle())
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .when_some(cached_img, |card, arc_img| {
                                                    card.child(
                                                        img(ImageSource::Image(arc_img))
                                                            .max_w(px(320.0))
                                                            .max_h(px(240.0))
                                                            .rounded_lg(),
                                                    )
                                                })
                                                .when(is_img_loading, |card| {
                                                    card.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(AstraTheme::text_muted())
                                                            .child("⏳ Загрузка / расшифровка изображения..."),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_3()
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2()
                                                                .text_xs()
                                                                .text_color(AstraTheme::text_secondary())
                                                                .child(if is_enc { "🔐" } else { "📎" })
                                                                .child(display_name)
                                                                .when(!size_str.is_empty(), |x| {
                                                                    x.child(
                                                                        div()
                                                                            .text_color(
                                                                                AstraTheme::text_muted(),
                                                                            )
                                                                            .child(format!("({size_str})")),
                                                                    )
                                                                }),
                                                        )
                                                        .when(!att.url.is_empty() && !is_vo, |row| {
                                                            row.child(
                                                                div()
                                                                    .id(dl_id)
                                                                    .px_2()
                                                                    .py_1()
                                                                    .rounded_md()
                                                                    .cursor_pointer()
                                                                    .bg(AstraTheme::bg_surface())
                                                                    .hover(|s| {
                                                                        s.bg(AstraTheme::bg_surface_hover())
                                                                    })
                                                                    .text_xs()
                                                                    .text_color(
                                                                        AstraTheme::text_primary(),
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.trigger_download_attachment(
                                                                                att.clone(),
                                                                                meta.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child("⬇ Скачать"),
                                                            )
                                                        }),
                                                ),
                                        )
                                    })
                            })),
                    )
                    // Live typing indicator bar
                    .when(!typing_names.is_empty(), |el| {
                        let text = if typing_names.len() == 1 {
                            format!("{} печатает...", typing_names[0])
                        } else {
                            format!("{} печатают...", typing_names.join(", "))
                        };
                        el.child(
                            div()
                                .px_5()
                                .py_1()
                                .bg(AstraTheme::bg_canvas())
                                .text_xs()
                                .text_color(AstraTheme::accent_e2ee())
                                .child(text),
                        )
                    })
                    // Pending attachment preview chip
                    .when_some(pending_att_info, |el, (fname, fsize)| {
                        el.child(
                            div()
                                .px_5()
                                .py_2()
                                .bg(AstraTheme::bg_rail())
                                .border_t_1()
                                .border_color(AstraTheme::border_subtle())
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .child(format!(
                                            "📎 Готово к отправке: {fname} ({})",
                                            format_bytes(fsize)
                                        )),
                                )
                                .child(
                                    div()
                                        .id("btn-clear-pending-att")
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(AstraTheme::bg_surface())
                                        .text_xs()
                                        .text_color(AstraTheme::accent_danger())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.pending_attachment = None;
                                                cx.notify();
                                            }
                                        }))
                                        .child("✕ Отменить"),
                                ),
                        )
                    })
                    // Composer footer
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
                                    .id("btn-attach-file")
                                    .px_3()
                                    .py_2()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .bg(AstraTheme::bg_surface())
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .border_1()
                                    .border_color(AstraTheme::border_subtle())
                                    .text_sm()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_pick_attachment(cx);
                                    }))
                                    .child(if uploading_att { "⏳" } else { "📎" }),
                            )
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
                                    .text_color(if composer_text.is_empty() {
                                        AstraTheme::text_muted()
                                    } else {
                                        AstraTheme::text_primary()
                                    })
                                    .child(if composer_text.is_empty() {
                                        if is_dm_active && dm_peer_has_e2ee {
                                            "🔒 Зашифрованное сообщение (Enter — отправить)...".to_string()
                                        } else {
                                            "Напишите сообщение (Enter — отправить)...".to_string()
                                        }
                                    } else {
                                        format!("{composer_text}▌")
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
                                        this.submit_workspace_composer(cx);
                                    }))
                                    .child(if uploading_att {
                                        "Загрузка..."
                                    } else {
                                        "Отправить"
                                    }),
                            ),
                    ),
            )
    }
}

impl Render for AstraWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.screen {
            AppScreen::RestoringSession => self.render_restoring(),
            AppScreen::Login(login) => {
                // Borrow clone-free via temporary screen check
                let login_ref = login;
                self.render_login(login_ref, cx)
            }
            AppScreen::Workspace(_) => self.render_workspace(cx),
        };

        div()
            .id("astra-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .child(body)
    }
}

fn primary_attachment_and_meta(
    msg: &NexusMessage,
) -> Option<(NexusAttachment, Option<E2eeAttachmentMetaItem>)> {
    let att = msg
        .attachment
        .clone()
        .or_else(|| msg.attachments.as_ref().and_then(|v| v.first().cloned()))?;
    let meta = msg.e2ee_att_meta.as_ref().and_then(|v| v.first().cloned());
    Some((att, meta))
}

fn attachment_cache_key(msg_id: &str, url: &str) -> String {
    format!("{msg_id}:{url}")
}

fn guess_mime_from_filename(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn image_format_from_mime_or_name(mime: &str, name: &str) -> Option<ImageFormat> {
    let lower_mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match lower_mime.as_str() {
        "image/png" => return Some(ImageFormat::Png),
        "image/jpeg" | "image/jpg" => return Some(ImageFormat::Jpeg),
        "image/webp" => return Some(ImageFormat::Webp),
        "image/gif" => return Some(ImageFormat::Gif),
        _ => {}
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "webp" => Some(ImageFormat::Webp),
        "gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} Б")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} КБ", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} МБ", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
