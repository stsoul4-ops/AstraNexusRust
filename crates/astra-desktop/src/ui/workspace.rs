use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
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
    DeliveryState, DmCallBanner, E2eeAttachmentMetaItem, NexusAttachment, NexusChannel,
    NexusMessage, NexusPoll, PinnedMessageRecord, ReplyToInfo, VoicePeerState,
};
use astra_core::net::AstraHttpClient;
use astra_core::reducer::AppState;
use astra_core::session::{AstraSessionEngine, DmSafetyInfo, SessionUiEvent};
use astra_core::store::LocalStore;
use astra_core::updater::{
    AntiTspuUpdater, UpdateArtifactInfo, UpdateCheckOutcome, UpdateDownloadProgress,
    VerifiedUpdateFile,
};

use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, PlatformSecretStoreAdapter, ScreenCaptureSource,
    create_platform_hooks,
};
use crate::rtc::{
    ScreenShareTarget, VideoTrackKind, VoiceConnectionState, VoiceEngine, VoiceEngineEvent,
    VoiceJoinConfig, create_voice_engine,
};
use crate::runtime::{DesktopCoreEvent, PickedAttachmentFile, TokioBridge};
use crate::ui::composer::{ComposerBuffer, ComposerKeyOutcome};
use crate::ui::login::{
    LoginField, LoginKeyOutcome, LoginScreenState, LoginTab, QrMatrixRender,
    copy_text_to_clipboard, field_border_color, masked_password_display, render_qr_matrix_element,
};
use crate::ui::theme::AstraTheme;
use crate::ui::voice::VoiceUiState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Server,
    DirectMessages,
}

struct SidebarChannelRow {
    channel: NexusChannel,
    is_selected: bool,
    unread: u32,
    peer_online: Option<bool>,
    voice_peers: Vec<VoicePeerState>,
}

enum AppScreen {
    RestoringSession,
    Login(Box<LoginScreenState>),
    Workspace(Box<LiveWorkspaceState>),
}

#[derive(Debug, Clone)]
enum UpdaterUiState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateArtifactInfo),
    Downloading {
        info: UpdateArtifactInfo,
        progress: UpdateDownloadProgress,
    },
    Ready(VerifiedUpdateFile),
    Error,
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
    /// FIFO/LRU eviction order paired with `image_cache` (bounded to 60 images with `remove_asset(cx)`).
    image_lru: VecDeque<String>,
    images_loading: HashSet<String>,
    images_failed: HashSet<String>,
    last_scroll_autoload_ms: i64,
    voice_ui: VoiceUiState,
    voice_refresh_stop: Option<tokio::sync::oneshot::Sender<()>>,
    // --- Stage 4 Chat Parity & E2EE Safety Number ---
    replying_to: Option<ReplyToInfo>,
    show_pins_panel: bool,
    search_open: bool,
    search_query: String,
    search_all_channels: bool,
    search_results: Vec<NexusMessage>,
    highlighted_message_id: Option<String>,
    safety_modal: Option<DmSafetyInfo>,
}

impl Drop for LiveWorkspaceState {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        self.engine.stop();
    }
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
            image_lru: VecDeque::new(),
            images_loading: HashSet::new(),
            images_failed: HashSet::new(),
            last_scroll_autoload_ms: 0,
            voice_ui: VoiceUiState::default(),
            voice_refresh_stop: None,
            replying_to: None,
            show_pins_panel: false,
            search_open: false,
            search_query: String::new(),
            search_all_channels: false,
            search_results: Vec::new(),
            highlighted_message_id: None,
            safety_modal: None,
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
    voice: Arc<dyn VoiceEngine>,
    probe_in_flight: bool,
    active_origin: String,
    route_16k_capped: bool,
    transport_badge: SharedString,
    status_banner: SharedString,
    updater_state: UpdaterUiState,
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

        // Register clean app-quit hook so LiveKit, WGC, WASAPI, and session tasks stop before exit.
        let voice_on_quit = voice.clone();
        let tokio_handle_on_quit = cx.global::<TokioBridge>().handle();
        cx.on_app_quit(move |view, cx| {
            view.clear_workspace_gpu_assets(cx);
            if let AppScreen::Workspace(ref mut ws) = view.screen {
                if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                    let _ = stop_tx.send(());
                }
                ws.engine.stop();
            }
            let voice_q = voice_on_quit.clone();
            let rt_q = tokio_handle_on_quit.clone();
            async move {
                let _ = rt_q
                    .spawn(async move {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_millis(1_500),
                            voice_q.leave_room(),
                        )
                        .await;
                    })
                    .await;
            }
        })
        .detach();

        // Listen for background tokio events without ever blocking GPUI's UI thread
        if let Some(rx) = cx.global::<TokioBridge>().take_receiver() {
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
        }

        // Forward `VoiceEngine` events (connection state, participants, VAD, ping, coalesced video frames) to GPUI
        let mut voice_rx = voice.subscribe_events();
        let voice_tx = cx.global::<TokioBridge>().sender();
        let (video_slot, video_wake) = cx.global::<TokioBridge>().latest_video_slot();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match voice_rx.recv().await {
                    Ok(VoiceEngineEvent::StateChanged(st)) => {
                        let _ = voice_tx.send(DesktopCoreEvent::VoiceStateChanged(st)).await;
                    }
                    Ok(VoiceEngineEvent::ParticipantsChanged(list)) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceParticipantsChanged(list))
                            .await;
                    }
                    Ok(VoiceEngineEvent::ActiveSpeakersChanged(_)) => {}
                    Ok(VoiceEngineEvent::LocalSpeakingChanged(speaking)) => {
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceLocalSpeakingChanged(speaking))
                            .await;
                    }
                    Ok(VoiceEngineEvent::PingUpdated(ms)) => {
                        let _ = voice_tx.send(DesktopCoreEvent::VoicePingUpdated(ms)).await;
                    }
                    Ok(VoiceEngineEvent::VideoFrameReady {
                        identity,
                        kind,
                        frame,
                    }) => {
                        // Coalesce into latest-frame slot so paused/minimized UI never queues >1 frame/track!
                        video_slot.lock().insert((identity, kind), frame);
                        if !video_wake.swap(true, Ordering::AcqRel) {
                            let _ = voice_tx
                                .send(DesktopCoreEvent::VoiceVideoFramesPending)
                                .await;
                        }
                    }
                    Ok(VoiceEngineEvent::VideoTrackClosed { identity, kind }) => {
                        video_slot.lock().remove(&(identity.clone(), kind));
                        let _ = voice_tx
                            .send(DesktopCoreEvent::VoiceVideoTrackClosed { identity, kind })
                            .await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Forward OS tray commands & global WH_KEYBOARD_LL hotkeys (PTT / Mute / Deafen) into GPUI
        let mut platform_rx = platform.subscribe_platform_events();
        let platform_tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            loop {
                match platform_rx.recv().await {
                    Ok(ev) => {
                        let _ = platform_tx.send(DesktopCoreEvent::PlatformAction(ev)).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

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
            updater_state: UpdaterUiState::Idle,
        }
    }

    fn enter_workspace(&mut self, bundle: BootstrapBundle, cx: &mut Context<Self>) {
        if let AppScreen::Login(ref mut login) = self.screen {
            login.cancel_qr();
        }
        let offline_cached = bundle.offline_cached;
        let engine =
            AstraSessionEngine::from_bootstrap(self.http.clone(), self.store.clone(), bundle);
        let rt_handle = cx.global::<TokioBridge>().handle();
        engine.start_on(&rt_handle);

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
                    Ok(SessionUiEvent::IncomingCall(banner)) => {
                        let _ = tx
                            .send(DesktopCoreEvent::IncomingCallReceived(banner))
                            .await;
                    }
                    Ok(SessionUiEvent::CallAccepted {
                        channel_id,
                        with_video,
                    }) => {
                        let _ = tx
                            .send(DesktopCoreEvent::CallAccepted {
                                channel_id,
                                with_video,
                            })
                            .await;
                    }
                    Ok(SessionUiEvent::CallEnded { channel_id, reason }) => {
                        let _ = tx
                            .send(DesktopCoreEvent::CallEnded { channel_id, reason })
                            .await;
                    }
                    Ok(SessionUiEvent::VoiceKicked { channel_id }) => {
                        let _ = tx.send(DesktopCoreEvent::VoiceKicked(channel_id)).await;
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
        self.schedule_image_previews(cx);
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
                Ok(SessionRestoreOutcome::TransientSecretStoreError(msg)) => {
                    let login = LoginScreenState {
                        error_message: Some(format!(
                            "Хранилище ключей временно недоступно ({msg}). Разблокируйте связку ключей и повторите попытку."
                        )),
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
                self.clear_workspace_gpu_assets(cx);
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                        let _ = stop_tx.send(());
                    }
                    ws.engine.stop();
                }
                let voice = self.voice.clone();
                cx.global::<TokioBridge>().spawn(async move {
                    let _ = voice.leave_room().await;
                });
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
                    ws.images_failed.remove(&cache_key);
                    // True bounded LRU (60 images): explicitly remove evicted assets from GPUI `App.loading_assets`!
                    while ws.image_cache.len() >= 60 {
                        if let Some(oldest_key) = ws.image_lru.pop_front() {
                            if let Some(evicted) = ws.image_cache.remove(&oldest_key) {
                                evicted.remove_asset(cx);
                            }
                        } else {
                            break;
                        }
                    }
                    ws.image_lru.retain(|k| k != &cache_key);
                    ws.image_lru.push_back(cache_key.clone());
                    if let Some(prev) = ws.image_cache.insert(cache_key, image) {
                        prev.remove_asset(cx);
                    }
                }
            }
            DesktopCoreEvent::ImagePreviewFailed { cache_key } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.images_loading.remove(&cache_key);
                    if ws.images_failed.len() >= 200 {
                        ws.images_failed.clear();
                    }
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
            DesktopCoreEvent::VoiceStateChanged(state) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    match &state {
                        VoiceConnectionState::Connected { room_id, .. } => {
                            self.status_banner = format!(
                                "🎙️ Голос подключён ({}) • {}",
                                self.voice.backend_label(),
                                room_id
                            )
                            .into();
                        }
                        VoiceConnectionState::Failed(err) => {
                            self.status_banner = format!("Ошибка голоса: {err}").into();
                        }
                        VoiceConnectionState::Disconnected => {
                            ws.voice_ui.clear_all_video_frames(cx);
                            ws.voice_ui.participants.clear();
                            ws.voice_ui.local_speaking = false;
                            ws.voice_ui.ping_ms = 0;
                            ws.voice_ui.show_voice_stage = false;
                            ws.voice_ui.show_audio_picker = false;
                            ws.voice_ui.show_screen_picker = false;
                            ws.voice_ui.capture_sources.clear();
                            if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                                let _ = stop_tx.send(());
                            }
                        }
                        VoiceConnectionState::Connecting { room_id } => {
                            self.status_banner =
                                format!("⏳ Подключение к голосовому каналу {room_id}...").into();
                        }
                    }
                    ws.voice_ui.connection = state;
                }
            }
            DesktopCoreEvent::VoiceParticipantsChanged(participants) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.participants = participants;
                }
            }
            DesktopCoreEvent::VoiceLocalSpeakingChanged(speaking) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.local_speaking = speaking;
                    let eng = ws.engine.clone();
                    cx.global::<TokioBridge>().spawn(async move {
                        eng.emit_voice_speaking(speaking).await;
                    });
                }
            }
            DesktopCoreEvent::VoicePingUpdated(ping_ms) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.ping_ms = ping_ms;
                }
            }
            DesktopCoreEvent::VoiceVideoFramesPending => {
                let pending = cx.global::<TokioBridge>().take_pending_video_frames();
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    for (identity, kind, frame) in pending {
                        ws.voice_ui.push_video_frame(identity, kind, frame, cx);
                    }
                } else {
                    for (_, _, frame) in pending {
                        cx.drop_image(frame, None);
                    }
                }
            }
            DesktopCoreEvent::VoiceVideoTrackClosed { identity, kind } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.remove_video_frame(&identity, kind, cx);
                }
            }
            DesktopCoreEvent::VoiceAudioDevicesLoaded(snap) => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.voice_ui.audio_devices = snap;
                }
            }
            DesktopCoreEvent::IncomingCallReceived(banner) => {
                let kind_label = if banner.with_video {
                    "Входящий видеозвонок"
                } else {
                    "Входящий аудиозвонок"
                };
                self.platform.show_desktop_notification(
                    "Astra Nexus — Входящий звонок",
                    &format!("{kind_label} от {}", banner.caller_name),
                );
                self.status_banner = format!("📞 {kind_label} от {}", banner.caller_name).into();
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                }
            }
            DesktopCoreEvent::CallAccepted {
                channel_id,
                with_video,
            } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                }
                self.join_voice_channel(channel_id, with_video, cx);
                return;
            }
            DesktopCoreEvent::CallEnded { channel_id, reason } => {
                let should_leave = if let AppScreen::Workspace(ref mut ws) = self.screen {
                    ws.snapshot = ws.engine.snapshot_state();
                    ws.voice_ui.connected_room_id() == Some(channel_id.as_str())
                } else {
                    false
                };
                self.status_banner = format!("📞 Звонок завершён: {reason}").into();
                if should_leave {
                    self.leave_voice_channel(cx);
                    return;
                }
            }
            DesktopCoreEvent::VoiceKicked(channel_id) => {
                self.status_banner =
                    format!("Вы были отключены от голосового канала {channel_id}").into();
                self.leave_voice_channel(cx);
                return;
            }
            DesktopCoreEvent::PlatformAction(act) => match act {
                PlatformEvent::TrayShowWindow => {
                    cx.activate(true);
                }
                PlatformEvent::TrayToggleMute | PlatformEvent::HotkeyToggleMute => {
                    self.toggle_voice_mute(cx);
                }
                PlatformEvent::TrayToggleDeafen | PlatformEvent::HotkeyToggleDeafen => {
                    self.toggle_voice_deafen(cx);
                }
                PlatformEvent::PushToTalkPressed(down) => {
                    self.handle_push_to_talk(down, cx);
                }
                PlatformEvent::TrayQuit => {
                    self.clear_workspace_gpu_assets(cx);
                    if let AppScreen::Workspace(ref mut ws) = self.screen {
                        if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                            let _ = stop_tx.send(());
                        }
                        ws.engine.stop();
                    }
                    cx.quit();
                }
            },
            DesktopCoreEvent::LocalSearchCompleted { query, results } => {
                if let AppScreen::Workspace(ref mut ws) = self.screen
                    && ws.search_query == query
                {
                    ws.search_results = results;
                }
            }
            DesktopCoreEvent::UpdateCheckFinished(res) => match res {
                Ok(UpdateCheckOutcome::UpToDate { current_version }) => {
                    self.updater_state = UpdaterUiState::UpToDate;
                    self.status_banner =
                        format!("Актуальная версия v{current_version} (обновлений нет)").into();
                }
                Ok(UpdateCheckOutcome::Available(info)) => {
                    self.status_banner =
                        format!("⬆️ Доступно обновление v{} (SHA-256)", info.version).into();
                    self.updater_state = UpdaterUiState::Available(info);
                }
                Err(err) => {
                    self.updater_state = UpdaterUiState::Error;
                    self.status_banner = format!("Обновления: {err}").into();
                }
            },
            DesktopCoreEvent::UpdateDownloadProgress(progress) => {
                if let UpdaterUiState::Downloading { ref info, .. } = self.updater_state {
                    let info_clone = info.clone();
                    self.status_banner =
                        format!("{} ({}%)", progress.stage_label, progress.percent).into();
                    self.updater_state = UpdaterUiState::Downloading {
                        info: info_clone,
                        progress,
                    };
                }
            }
            DesktopCoreEvent::UpdateDownloadFinished(res) => match res {
                Ok(verified) => {
                    self.status_banner =
                        format!("✅ Обновление v{} проверено (SHA-256 OK)", verified.version)
                            .into();
                    self.updater_state = UpdaterUiState::Ready(verified);
                }
                Err(err) => {
                    self.status_banner = format!("Ошибка загрузки обновления: {err}").into();
                    self.updater_state = UpdaterUiState::Error;
                }
            },
            DesktopCoreEvent::LoggedOut => {
                self.clear_workspace_gpu_assets(cx);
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

    /// Releases all decoded E2EE/attachment `gpui::Image` assets from `App.loading_assets`
    /// and all LiveKit video `RenderImage` GPU textures on logout, revocation, or app quit.
    fn clear_workspace_gpu_assets(&mut self, cx: &mut Context<Self>) {
        let pending = cx.global::<TokioBridge>().take_pending_video_frames();
        for (_, _, frame) in pending {
            cx.drop_image(frame, None);
        }
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            for (_, img) in ws.image_cache.drain() {
                img.remove_asset(cx);
            }
            ws.image_lru.clear();
            ws.images_loading.clear();
            ws.images_failed.clear();
            ws.voice_ui.clear_all_video_frames(cx);
        }
    }

    fn trigger_logout(&mut self, cx: &mut Context<Self>) {
        self.clear_workspace_gpu_assets(cx);
        if let AppScreen::Workspace(ref mut ws) = self.screen {
            if let Some(stop_tx) = ws.voice_refresh_stop.take() {
                let _ = stop_tx.send(());
            }
            ws.engine.stop();
        }
        let auth = self.auth.clone();
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = voice.leave_room().await;
            let _ = auth.logout().await;
            let _ = tx.send(DesktopCoreEvent::LoggedOut).await;
        });
        cx.notify();
    }

    fn join_voice_channel(
        &mut self,
        channel_id: String,
        enable_camera: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if ws.voice_ui.connected_room_id() == Some(channel_id.as_str()) {
            ws.voice_ui.show_voice_stage = true;
            cx.notify();
            return;
        }
        if let Some(stop_tx) = ws.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        ws.voice_ui.clear_all_video_frames(cx);
        ws.voice_ui.connection = VoiceConnectionState::Connecting {
            room_id: channel_id.clone(),
        };
        ws.voice_ui.show_voice_stage = true;
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        ws.voice_refresh_stop = Some(stop_tx);

        let engine = ws.engine.clone();
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        let ch = channel_id.clone();

        cx.global::<TokioBridge>().spawn(async move {
            let snap = voice.list_audio_devices();
            let _ = tx
                .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                .await;

            let token_res = tokio::select! {
                biased;
                _ = &mut stop_rx => return,
                res = engine.fetch_livekit_token(&ch) => res,
            };

            match token_res {
                Ok(resp) => {
                    if !matches!(
                        stop_rx.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ) {
                        return;
                    }
                    if resp.enabled == Some(false) {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(
                                    "LiveKit SFU отключён на сервере".into(),
                                ),
                            ))
                            .await;
                        return;
                    }
                    let Some(cfg) = VoiceJoinConfig::from_token_response(ch.clone(), &resp) else {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(
                                    "Сервер не вернул URL/токен LiveKit".into(),
                                ),
                            ))
                            .await;
                        return;
                    };
                    let refresh_sec = resp
                        .ttl_seconds
                        .map(|t| (t * 3 / 4).clamp(60, 1_350))
                        .unwrap_or(1_350);

                    match voice.join_room(cfg).await {
                        Ok(()) => {
                            if !matches!(
                                stop_rx.try_recv(),
                                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                            ) {
                                let _ = voice.leave_room().await;
                                return;
                            }
                            // Never auto-enable camera on audio calls — only if explicitly requested
                            if enable_camera {
                                let _ = voice.set_camera_enabled(true).await;
                            }
                            engine
                                .join_voice_signaling(&ch, false, true, enable_camera, false)
                                .await;

                            // Background 22.5-min LiveKit JWT refresh keep-alive loop
                            loop {
                                tokio::select! {
                                    _ = &mut stop_rx => break,
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(refresh_sec)) => {
                                        if let Err(err) = engine.refresh_livekit_token(&ch).await {
                                            tracing::warn!(%err, "LiveKit JWT refresh failed");
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if matches!(
                                stop_rx.try_recv(),
                                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                            ) {
                                let _ = tx
                                    .send(DesktopCoreEvent::VoiceStateChanged(
                                        VoiceConnectionState::Failed(err),
                                    ))
                                    .await;
                            }
                        }
                    }
                }
                Err(err) => {
                    if matches!(
                        stop_rx.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ) {
                        let _ = tx
                            .send(DesktopCoreEvent::VoiceStateChanged(
                                VoiceConnectionState::Failed(format!("Ошибка токена LiveKit: {err}")),
                            ))
                            .await;
                    }
                }
            }
        });
        cx.notify();
    }

    fn leave_voice_channel(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if let Some(stop_tx) = ws.voice_refresh_stop.take() {
            let _ = stop_tx.send(());
        }
        let active_room = ws.voice_ui.connected_room_id().map(ToOwned::to_owned);
        let dm_peer = active_room
            .as_deref()
            .filter(|id| id.starts_with("dm:"))
            .and_then(|id| ws.snapshot.dm_peer_id_for_channel(id));

        ws.voice_ui.clear_all_video_frames(cx);
        ws.voice_ui.show_voice_stage = false;
        ws.voice_ui.show_audio_picker = false;
        ws.voice_ui.show_screen_picker = false;
        ws.voice_ui.capture_sources.clear();

        let engine = ws.engine.clone();
        let voice = self.voice.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = voice.leave_room().await;
            engine.leave_voice_signaling().await;
            if let (Some(ch), Some(peer)) = (active_room, dm_peer) {
                engine.cancel_or_end_dm_call(&ch, &peer, false).await;
            }
        });
        cx.notify();
    }

    fn toggle_voice_mute(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected { muted, .. } = ws.voice_ui.connection else {
            return;
        };
        let next = !muted;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_microphone_muted(next).await.is_ok() {
                engine.emit_voice_mute_state(next).await;
            }
        });
    }

    fn toggle_voice_deafen(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected { deafened, .. } = ws.voice_ui.connection else {
            return;
        };
        let next = !deafened;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_deafened(next).await.is_ok() && next {
                engine.emit_voice_mute_state(true).await;
            }
        });
    }

    fn toggle_noise_suppression(&mut self, cx: &mut Context<Self>) {
        let next = !self.voice.is_noise_suppression_enabled();
        self.voice.set_noise_suppression_enabled(next);
        self.status_banner = if next {
            "✨ Шумоподавление RNNoise включено".into()
        } else {
            "Шумоподавление RNNoise выключено".into()
        };
        cx.notify();
    }

    fn toggle_screen_share(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected {
            camera_on,
            screen_share_on,
            ..
        } = ws.voice_ui.connection
        else {
            return;
        };

        if screen_share_on {
            // Stop active screen share & WASAPI loopback immediately
            ws.voice_ui.show_screen_picker = false;
            let voice = self.voice.clone();
            let engine = ws.engine.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                match voice.set_screen_share_enabled(false, None).await {
                    Ok(()) => {
                        engine
                            .emit_voice_video_state("screen", camera_on, false)
                            .await;
                        let _ = tx
                            .send(DesktopCoreEvent::StatusNotice(
                                "Демонстрация экрана остановлена".into(),
                            ))
                            .await;
                    }
                    Err(err) => {
                        let _ = tx
                            .send(DesktopCoreEvent::StatusNotice(format!(
                                "Ошибка остановки экрана: {err}"
                            )))
                            .await;
                    }
                }
            });
            cx.notify();
            return;
        }

        // Open WGC window/monitor + WASAPI Process Loopback source picker
        ws.voice_ui.show_screen_picker = !ws.voice_ui.show_screen_picker;
        if ws.voice_ui.show_screen_picker {
            ws.voice_ui.show_audio_picker = false;
            let sources = self.platform.list_capture_sources();
            if ws.voice_ui.selected_capture_source_id.is_none()
                && let Some(first) = sources.first()
            {
                ws.voice_ui.selected_capture_source_id = Some(first.id.clone());
            }
            ws.voice_ui.capture_sources = sources;
        }
        cx.notify();
    }

    fn start_selected_screen_share(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let VoiceConnectionState::Connected { camera_on, .. } = ws.voice_ui.connection else {
            return;
        };
        let chosen = ws
            .voice_ui
            .selected_capture_source_id
            .as_deref()
            .and_then(|id| ws.voice_ui.capture_sources.iter().find(|s| s.id == id))
            .or_else(|| ws.voice_ui.capture_sources.first())
            .cloned();
        let cap_audio = ws.voice_ui.capture_process_audio;
        ws.voice_ui.show_screen_picker = false;

        let (target, label) = match chosen {
            Some(src) => {
                let with_audio = cap_audio && src.process_id > 0;
                let desc = if with_audio {
                    format!("🖥️ Экран: {} + 🔊 звук процесса (WASAPI)", src.title)
                } else {
                    format!("🖥️ Экран: {}", src.title)
                };
                (
                    Some(ScreenShareTarget {
                        is_monitor: src.is_monitor,
                        handle_raw: src.handle_raw,
                        process_id: src.process_id,
                        capture_process_audio: with_audio,
                    }),
                    desc,
                )
            }
            None => (None, "🖥️ Демонстрация экрана (LiveKit H.264)".to_string()),
        };

        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.set_screen_share_enabled(true, target).await {
                Ok(()) => {
                    engine
                        .emit_voice_video_state("screen", camera_on, true)
                        .await;
                    let _ = tx.send(DesktopCoreEvent::StatusNotice(label)).await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка демонстрации экрана: {err}"
                        )))
                        .await;
                }
            }
        });
        cx.notify();
    }

    fn toggle_ptt_mode(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.voice_ui.ptt_mode = !ws.voice_ui.ptt_mode;
        ws.voice_ui.ptt_active = false;
        let enabled = ws.voice_ui.ptt_mode;
        let _ = self
            .platform
            .set_push_to_talk_hotkey(if enabled { Some("V") } else { None });
        if enabled {
            let voice = self.voice.clone();
            let engine = ws.engine.clone();
            cx.global::<TokioBridge>().spawn(async move {
                if voice.set_microphone_muted(true).await.is_ok() {
                    engine.emit_voice_mute_state(true).await;
                }
            });
            self.status_banner = "⌨️ Режим Push-to-Talk включён (удерживайте V поверх игр)".into();
        } else {
            self.status_banner = "🎙️ Режим активации голосом (VAD)".into();
        }
        cx.notify();
    }

    fn handle_push_to_talk(&mut self, pressed: bool, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        if !ws.voice_ui.ptt_mode || !ws.voice_ui.is_active() {
            return;
        }
        ws.voice_ui.ptt_active = pressed;
        let voice = self.voice.clone();
        let engine = ws.engine.clone();
        let should_mute = !pressed;
        cx.global::<TokioBridge>().spawn(async move {
            if voice.set_microphone_muted(should_mute).await.is_ok() {
                engine.emit_voice_mute_state(should_mute).await;
            }
        });
    }

    fn trigger_check_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.updater_state,
            UpdaterUiState::Checking | UpdaterUiState::Downloading { .. }
        ) {
            return;
        }
        self.updater_state = UpdaterUiState::Checking;
        self.status_banner = "Этап 1/3: Проверка обновлений со статических хостов Astra...".into();
        let updater = AntiTspuUpdater::new(self.http.clone(), true);
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let res = updater.check_for_update().await.map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::UpdateCheckFinished(res)).await;
        });
        cx.notify();
    }

    fn trigger_download_update(&mut self, info: UpdateArtifactInfo, cx: &mut Context<Self>) {
        self.updater_state = UpdaterUiState::Downloading {
            info: info.clone(),
            progress: UpdateDownloadProgress {
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: info.expected_size.unwrap_or(0),
                stage_label: "Этап 2/3: Подготовка Anti-TSPU загрузки...".into(),
            },
        };
        let updater = AntiTspuUpdater::new(self.http.clone(), info.is_portable);
        let dest_dir = self.platform.app_data_dir().join("updates");
        let tx = cx.global::<TokioBridge>().sender();
        let tx_prog = tx.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let res = updater
                .download_and_verify(&info, &dest_dir, cfg!(target_os = "windows"), move |p| {
                    let _ = tx_prog.try_send(DesktopCoreEvent::UpdateDownloadProgress(p));
                })
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(DesktopCoreEvent::UpdateDownloadFinished(res)).await;
        });
        cx.notify();
    }

    fn trigger_install_verified_update(
        &mut self,
        verified: VerifiedUpdateFile,
        cx: &mut Context<Self>,
    ) {
        match self.platform.launch_verified_update(&verified.path) {
            Ok(()) => {
                self.status_banner = format!(
                    "🚀 Запущено обновление v{} ({})",
                    verified.version,
                    verified.path.display()
                )
                .into();
            }
            Err(err) => {
                self.status_banner = format!("Ошибка запуска обновления: {err}").into();
            }
        }
        cx.notify();
    }

    fn run_local_fts_search(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let query = ws.search_query.clone();
        if query.trim().is_empty() {
            ws.search_results.clear();
            return;
        }
        let scope_ch = if ws.search_all_channels {
            None
        } else {
            ws.snapshot.active_channel_id.clone()
        };
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            let results = engine
                .search_messages_local(&query, scope_ch.as_deref(), 25)
                .unwrap_or_default();
            let _ = tx
                .send(DesktopCoreEvent::LocalSearchCompleted { query, results })
                .await;
        });
    }

    fn open_safety_number_modal(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ch_id) = ws.snapshot.active_channel_id.clone() else {
            return;
        };
        ws.safety_modal = ws.engine.inspect_dm_safety_info(&ch_id);
        cx.notify();
    }

    fn confirm_verify_peer_key(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        let Some(ch_id) = ws.safety_modal.as_ref().map(|m| m.channel_id.clone()) else {
            return;
        };
        match ws.engine.verify_dm_peer_key(&ch_id) {
            Ok(updated) => {
                self.status_banner = format!(
                    "✓ E2EE-ключ {} подтверждён в локальном хранилище",
                    updated.peer_display_name
                )
                .into();
                ws.safety_modal = Some(updated);
            }
            Err(err) => {
                self.status_banner = format!("Ошибка верификации ключа: {err}").into();
            }
        }
        cx.notify();
    }

    fn toggle_audio_picker(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        ws.voice_ui.show_audio_picker = !ws.voice_ui.show_audio_picker;
        if ws.voice_ui.show_audio_picker {
            let voice = self.voice.clone();
            let tx = cx.global::<TokioBridge>().sender();
            cx.global::<TokioBridge>().spawn(async move {
                let snap = voice.list_audio_devices();
                let _ = tx
                    .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                    .await;
            });
        }
        cx.notify();
    }

    fn select_audio_input(&mut self, device_id: String, cx: &mut Context<Self>) {
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.select_input_device(Some(device_id.clone())).await {
                Ok(()) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "🎙️ Микрофон: {device_id}"
                        )))
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка выбора микрофона: {err}"
                        )))
                        .await;
                }
            }
        });
    }

    fn select_audio_output(&mut self, device_id: String, cx: &mut Context<Self>) {
        let voice = self.voice.clone();
        let tx = cx.global::<TokioBridge>().sender();
        cx.global::<TokioBridge>().spawn(async move {
            match voice.select_output_device(Some(device_id.clone())).await {
                Ok(()) => {
                    let snap = voice.list_audio_devices();
                    let _ = tx
                        .send(DesktopCoreEvent::VoiceAudioDevicesLoaded(snap))
                        .await;
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "🔊 Динамики: {device_id}"
                        )))
                        .await;
                }
                Err(err) => {
                    let _ = tx
                        .send(DesktopCoreEvent::StatusNotice(format!(
                            "Ошибка выбора динамиков: {err}"
                        )))
                        .await;
                }
            }
        });
    }

    fn start_dm_call(
        &mut self,
        channel_id: String,
        peer_id: String,
        with_video: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let tx = cx.global::<TokioBridge>().sender();
        self.status_banner = if with_video {
            "📹 Исходящий видеозвонок...".into()
        } else {
            "📞 Исходящий аудиозвонок (камера выключена)...".into()
        };
        cx.global::<TokioBridge>().spawn(async move {
            if let Err(err) = engine
                .start_dm_call(&channel_id, &peer_id, with_video)
                .await
            {
                let _ = tx
                    .send(DesktopCoreEvent::StatusNotice(format!(
                        "Не удалось начать звонок: {err}"
                    )))
                    .await;
            }
        });
        cx.notify();
    }

    fn accept_incoming_call(
        &mut self,
        banner: DmCallBanner,
        with_video: bool,
        cx: &mut Context<Self>,
    ) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        let ch = banner.channel_id.clone();
        let caller = banner.caller_id.clone();
        cx.global::<TokioBridge>().spawn(async move {
            let _ = engine.accept_dm_call(&ch, &caller, with_video).await;
        });
        self.join_voice_channel(banner.channel_id, with_video, cx);
    }

    fn decline_incoming_call(&mut self, banner: DmCallBanner, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            engine
                .decline_dm_call(&banner.channel_id, &banner.caller_id)
                .await;
        });
        cx.notify();
    }

    fn cancel_outgoing_call(&mut self, banner: DmCallBanner, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref ws) = self.screen else {
            return;
        };
        let engine = ws.engine.clone();
        cx.global::<TokioBridge>().spawn(async move {
            engine
                .cancel_or_end_dm_call(&banner.channel_id, &banner.target_user_id, true)
                .await;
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
        let reply_to = ws.replying_to.take();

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
                    .send_attachment_message_with_reply(
                        &channel_id,
                        caption,
                        file.file_name,
                        file.mime_type,
                        file.bytes,
                        reply_to,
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
            let _ = engine
                .send_text_message_with_reply(&channel_id, caption, reply_to)
                .await;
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

    /// Automatically loads and decrypts (in RAM!) the most recent `<= 45` image attachments in the
    /// active channel (strictly below the 60-entry LRU ceiling so >60-image channels never thrash!).
    fn schedule_image_previews(&mut self, cx: &mut Context<Self>) {
        let AppScreen::Workspace(ref mut ws) = self.screen else {
            return;
        };
        const MAX_SCHEDULED_IMAGES_PER_CHANNEL: usize = 45;
        let mut to_fetch = Vec::new();
        let mut eligible_seen = 0usize;
        for msg in ws.snapshot.active_messages().iter().rev() {
            if eligible_seen >= MAX_SCHEDULED_IMAGES_PER_CHANNEL {
                break;
            }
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
            eligible_seen += 1;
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
            AppScreen::Workspace(ws) => {
                // Cmd/Ctrl+F toggles local SQLite FTS5 search bar
                let mods = &event.keystroke.modifiers;
                if (mods.platform || mods.control) && event.keystroke.key.eq_ignore_ascii_case("f")
                {
                    ws.search_open = !ws.search_open;
                    if !ws.search_open {
                        ws.search_query.clear();
                        ws.search_results.clear();
                    }
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "escape" {
                    if ws.safety_modal.is_some() {
                        ws.safety_modal = None;
                        cx.notify();
                        return;
                    }
                    if ws.search_open {
                        ws.search_open = false;
                        ws.search_query.clear();
                        ws.search_results.clear();
                        cx.notify();
                        return;
                    }
                    if ws.replying_to.is_some() {
                        ws.replying_to = None;
                        cx.notify();
                        return;
                    }
                }
                if ws.search_open {
                    let key = event.keystroke.key.as_str();
                    if key == "backspace" {
                        ws.search_query.pop();
                        self.run_local_fts_search(cx);
                        cx.notify();
                        return;
                    }
                    if let Some(ref ch) = event.keystroke.key_char
                        && !mods.control
                        && !mods.platform
                        && !mods.alt
                        && !ch.chars().any(char::is_control)
                    {
                        ws.search_query.push_str(ch);
                        self.run_local_fts_search(cx);
                        cx.notify();
                        return;
                    }
                    return;
                }
                match ws.composer.handle_key_down(event, cx) {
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
                }
            }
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

    fn render_workspace(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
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
        let dm_peer_id = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_id_for_channel(&c.id));
        let dm_peer_online = dm_peer_id
            .as_deref()
            .is_some_and(|pid| ws.snapshot.is_user_online(pid));
        let dm_peer_has_e2ee = active_ch
            .as_ref()
            .and_then(|c| ws.snapshot.dm_peer_for_channel(&c.id))
            .and_then(|u| u.e2ee_public_key.as_deref())
            .is_some_and(|k| !k.trim().is_empty());
        let dm_safety_badge = if is_dm_active && dm_peer_has_e2ee {
            ws.engine.inspect_dm_safety_info(&active_id)
        } else {
            None
        };
        let me_user_id = ws.snapshot.current_user_id.clone().unwrap_or_default();
        let active_pins: Vec<PinnedMessageRecord> = ws
            .snapshot
            .pinned_messages
            .get(&active_id)
            .cloned()
            .unwrap_or_default();
        let pinned_id_set: HashSet<String> = active_pins.iter().map(|p| p.id.clone()).collect();
        let show_pins_panel = ws.show_pins_panel && !active_pins.is_empty();
        let replying_to = ws.replying_to.clone();
        let search_open = ws.search_open;
        let search_query = ws.search_query.clone();
        let search_all_channels = ws.search_all_channels;
        let search_results = ws.search_results.clone();
        let highlighted_message_id = ws.highlighted_message_id.clone();
        let safety_modal = ws.safety_modal.clone();
        let updater_state = self.updater_state.clone();

        let has_more = ws.snapshot.has_more_messages(&active_id);
        let loading_older = ws.snapshot.loading_older_by_channel.contains(&active_id);
        let typing_names = ws.snapshot.typing_names_for_channel(&active_id, now_ms);
        let server_title = if ws.snapshot.server_name.trim().is_empty() {
            "Astra Nexus".to_string()
        } else {
            ws.snapshot.server_name.clone()
        };
        let me_display_name = ws
            .snapshot
            .current_user
            .as_ref()
            .map(|u| u.effective_display_name().to_string())
            .unwrap_or_else(|| "Вы".into());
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

        // Snapshot voice & call state so closures don't borrow `ws`
        let incoming_call = ws.snapshot.incoming_call.clone();
        let outgoing_call = ws.snapshot.outgoing_call.clone();
        let voice_active = ws.voice_ui.is_active();
        let voice_connection = ws.voice_ui.connection.clone();
        let voice_connected_room = ws.voice_ui.connected_room_id().map(ToOwned::to_owned);
        let voice_participants = ws.voice_ui.participants.clone();
        let voice_local_speaking = ws.voice_ui.local_speaking;
        let voice_ping_ms = ws.voice_ui.ping_ms;
        let show_voice_stage = ws.voice_ui.show_voice_stage && voice_active;
        let show_audio_picker = ws.voice_ui.show_audio_picker && voice_active;
        let show_screen_picker = ws.voice_ui.show_screen_picker && voice_active;
        let ptt_mode = ws.voice_ui.ptt_mode;
        let ptt_active = ws.voice_ui.ptt_active;
        let capture_sources = ws.voice_ui.capture_sources.clone();
        let selected_capture_source_id = ws.voice_ui.selected_capture_source_id.clone();
        let capture_process_audio = ws.voice_ui.capture_process_audio;
        let audio_devices = ws.voice_ui.audio_devices.clone();
        let video_frames: Vec<(String, VideoTrackKind, Arc<gpui::RenderImage>)> = ws
            .voice_ui
            .video_frames
            .iter()
            .map(|((id, kind), frame)| (id.clone(), *kind, frame.clone()))
            .collect();
        let voice_room_label = voice_connected_room
            .as_deref()
            .and_then(|rid| {
                ws.snapshot
                    .channels
                    .iter()
                    .find(|c| c.id == rid)
                    .map(|c| c.name.clone())
            })
            .or_else(|| voice_connected_room.clone())
            .unwrap_or_default();

        // Precompute channel metadata rows (including nested voice channel participants)
        let channel_rows: Vec<SidebarChannelRow> = channels
            .into_iter()
            .map(|channel| {
                let is_selected = channel.id == active_id
                    || (channel.is_voice()
                        && voice_connected_room.as_deref() == Some(channel.id.as_str()));
                let unread = ws
                    .snapshot
                    .unread_counts
                    .get(&channel.id)
                    .copied()
                    .unwrap_or(0);
                let peer_online = if channel.is_dm() {
                    ws.snapshot
                        .dm_peer_id_for_channel(&channel.id)
                        .map(|pid| ws.snapshot.is_user_online(&pid))
                } else {
                    None
                };
                let voice_peers = if channel.is_voice() {
                    ws.snapshot
                        .voice_states
                        .get(&channel.id)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                SidebarChannelRow {
                    channel,
                    is_selected,
                    unread,
                    peer_online,
                    voice_peers,
                }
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
                            .children(channel_rows.into_iter().map(|row| {
                                let SidebarChannelRow {
                                    channel: ch,
                                    is_selected,
                                    unread,
                                    peer_online,
                                    voice_peers,
                                } = row;
                                let ch_id = ch.id.clone();
                                    let is_voice = ch.is_voice();
                                    let is_connected_voice = is_voice
                                        && voice_connected_room.as_deref() == Some(ch.id.as_str());
                                    let prefix = if ch.is_dm() {
                                        "🔒"
                                    } else if is_voice {
                                        "🔊"
                                    } else if ch.is_saved() {
                                        "🔖"
                                    } else if ch.is_group() {
                                        "👥"
                                    } else {
                                        "#"
                                    };
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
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
                                                    if is_voice {
                                                        this.join_voice_channel(
                                                            ch_id.clone(),
                                                            false,
                                                            cx,
                                                        );
                                                    } else if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.voice_ui.show_voice_stage = false;
                                                        let eng = w.engine.clone();
                                                        let target = ch_id.clone();
                                                        cx.global::<TokioBridge>().spawn(
                                                            async move {
                                                                eng.select_channel(&target).await;
                                                            },
                                                        );
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .text_sm()
                                                        .text_color(if is_connected_voice {
                                                            AstraTheme::accent_e2ee()
                                                        } else if is_selected {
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
                                                .when(is_connected_voice, |el| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(AstraTheme::accent_e2ee())
                                                            .child("LIVE"),
                                                    )
                                                })
                                                .when(!is_voice && unread > 0, |el| {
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
                                                }),
                                        )
                                        .when(!voice_peers.is_empty(), |col| {
                                            col.child(
                                                div()
                                                    .pl_6()
                                                    .pr_2()
                                                    .pb_1()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(3.0))
                                                    .children(voice_peers.into_iter().map(
                                                        |peer| {
                                                            let name =
                                                                if peer.display_name.is_empty() {
                                                                    peer.user_id
                                                                } else {
                                                                    peer.display_name
                                                                };
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .text_xs()
                                                                .text_color(if peer.is_speaking {
                                                                    AstraTheme::accent_e2ee()
                                                                } else {
                                                                    AstraTheme::text_muted()
                                                                })
                                                                .child(
                                                                    div()
                                                                        .flex()
                                                                        .items_center()
                                                                        .gap_2()
                                                                        .child(
                                                                            div()
                                                                                .size(px(7.0))
                                                                                .rounded_full()
                                                                                .bg(if peer
                                                                                    .is_speaking
                                                                                {
                                                                                    AstraTheme::accent_e2ee()
                                                                                } else {
                                                                                    AstraTheme::border_subtle()
                                                                                }),
                                                                        )
                                                                        .child(name),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex()
                                                                        .gap_1()
                                                                        .when(peer.is_muted, |x| {
                                                                            x.child("🔇")
                                                                        })
                                                                        .when(
                                                                            peer.has_screen,
                                                                            |x| x.child("🖥️"),
                                                                        )
                                                                        .when(
                                                                            peer.has_camera,
                                                                            |x| x.child("📹"),
                                                                        ),
                                                                )
                                                        },
                                                    )),
                                            )
                                        })
                                })
                            ),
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
                                        let (badge_text, badge_color) = match dm_safety_badge
                                            .as_ref()
                                        {
                                            Some(info) if info.pin_status.key_changed => (
                                                "⚠️ Ключ E2EE изменился!",
                                                AstraTheme::accent_tspu_warn(),
                                            ),
                                            Some(info) if info.pin_status.verified => {
                                                ("🔒✓ E2EE подтверждён", AstraTheme::accent_e2ee())
                                            }
                                            _ => ("🔒 E2EE • Проверить", AstraTheme::accent_e2ee()),
                                        };
                                        el.child(
                                            div()
                                                .id("btn-open-safety-number")
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::bg_surface())
                                                .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                                .border_1()
                                                .border_color(badge_color)
                                                .text_xs()
                                                .text_color(badge_color)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_safety_number_modal(cx);
                                                }))
                                                .child(badge_text),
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
                                    .when(is_dm_active, |el| {
                                        let ch_audio = active_id.clone();
                                        let ch_video = active_id.clone();
                                        let peer_audio = dm_peer_id.clone();
                                        let peer_video = dm_peer_id.clone();
                                        el.when_some(peer_audio, |row, pid| {
                                            row.child(
                                                div()
                                                    .id("btn-dm-audio-call")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::bg_surface())
                                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                                    .border_1()
                                                    .border_color(AstraTheme::accent_e2ee())
                                                    .text_xs()
                                                    .text_color(AstraTheme::accent_e2ee())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        // Audio call MUST keep with_video = false
                                                        this.start_dm_call(
                                                            ch_audio.clone(),
                                                            pid.clone(),
                                                            false,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("📞 Позвонить"),
                                            )
                                        })
                                        .when_some(peer_video, |row, pid| {
                                            row.child(
                                                div()
                                                    .id("btn-dm-video-call")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::bg_surface())
                                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                                    .border_1()
                                                    .border_color(AstraTheme::accent_primary())
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.start_dm_call(
                                                            ch_video.clone(),
                                                            pid.clone(),
                                                            true,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("📹 Видео"),
                                            )
                                        })
                                    })
                                    .when(voice_active, |el| {
                                        el.child(
                                            div()
                                                .id("btn-toggle-voice-stage")
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(if show_voice_stage {
                                                    AstraTheme::bg_active_item()
                                                } else {
                                                    AstraTheme::bg_surface()
                                                })
                                                .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                                .border_1()
                                                .border_color(AstraTheme::accent_e2ee())
                                                .text_xs()
                                                .text_color(AstraTheme::accent_e2ee())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.voice_ui.show_voice_stage =
                                                            !w.voice_ui.show_voice_stage;
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(if show_voice_stage {
                                                    "💬 К чату"
                                                } else {
                                                    "🎙️ Голос"
                                                }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("btn-toggle-fts-search")
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(if search_open {
                                                AstraTheme::bg_active_item()
                                            } else {
                                                AstraTheme::bg_surface()
                                            })
                                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                            .text_xs()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                {
                                                    w.search_open = !w.search_open;
                                                    if !w.search_open {
                                                        w.search_query.clear();
                                                        w.search_results.clear();
                                                    }
                                                    cx.notify();
                                                }
                                            }))
                                            .child("🔍 Поиск"),
                                    )
                                    .child(
                                        div()
                                            .id("btn-check-updates")
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(AstraTheme::bg_surface())
                                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                            .text_xs()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.trigger_check_updates(cx);
                                            }))
                                            .child(match &updater_state {
                                                UpdaterUiState::Checking => "⏳ Обнов...",
                                                UpdaterUiState::Available(_) => "⬆️ Есть обнов.!",
                                                UpdaterUiState::Ready(_) => "✅ Готово",
                                                _ => "⬆️ Обнов.",
                                            }),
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
                    // 3-Stage Anti-TSPU Auto-Updater banner (Available / Downloading / Verified SHA-256 Ready)
                    .when(
                        matches!(
                            updater_state,
                            UpdaterUiState::Available(_)
                                | UpdaterUiState::Downloading { .. }
                                | UpdaterUiState::Ready(_)
                        ),
                        |el| el.child(self.render_updater_banner(&updater_state, cx)),
                    )
                    // Local SQLite FTS5 Search bar + live hits dropdown
                    .when(search_open, |el| {
                        el.child(self.render_fts_search_panel(
                            &search_query,
                            search_all_channels,
                            &search_results,
                            cx,
                        ))
                    })
                    // Pinned messages summary bar + expandable pins list
                    .when(!show_voice_stage && !active_pins.is_empty(), |el| {
                        el.child(self.render_pins_bar(&active_id, &active_pins, show_pins_panel, cx))
                    })
                    // E2EE Safety Number Verification Modal (6 emojis + 6x4 digits + e2ee_peer_pins)
                    .when_some(safety_modal, |el, info| {
                        el.child(self.render_safety_number_modal(&info, cx))
                    })
                    // Incoming DM call banner
                    .when_some(incoming_call, |el, banner| {
                        let accept_audio = banner.clone();
                        let accept_video = banner.clone();
                        let decline_b = banner.clone();
                        let title = if banner.with_video {
                            format!("📹 Входящий видеозвонок от {}", banner.caller_name)
                        } else {
                            format!("📞 Входящий аудиозвонок от {}", banner.caller_name)
                        };
                        el.child(
                            div()
                                .px_5()
                                .py_2()
                                .bg(AstraTheme::bg_active_item())
                                .border_b_1()
                                .border_color(AstraTheme::accent_e2ee())
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(AstraTheme::text_primary())
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("btn-accept-audio-call")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_e2ee())
                                                .text_xs()
                                                .text_color(AstraTheme::bg_rail())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.accept_incoming_call(
                                                        accept_audio.clone(),
                                                        false,
                                                        cx,
                                                    );
                                                }))
                                                .child("📞 Принять"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-accept-video-call")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_primary())
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.accept_incoming_call(
                                                        accept_video.clone(),
                                                        true,
                                                        cx,
                                                    );
                                                }))
                                                .child("📹 С видео"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-decline-call")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_danger())
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.decline_incoming_call(
                                                        decline_b.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("✕ Отклонить"),
                                        ),
                                ),
                        )
                    })
                    // Outgoing DM call banner
                    .when_some(outgoing_call, |el, banner| {
                        let cancel_b = banner.clone();
                        let label = if banner.with_video {
                            "📹 Исходящий видеозвонок... ожидание ответа"
                        } else {
                            "📞 Исходящий аудиозвонок... ожидание ответа"
                        };
                        el.child(
                            div()
                                .px_5()
                                .py_2()
                                .bg(AstraTheme::bg_surface())
                                .border_b_1()
                                .border_color(AstraTheme::accent_primary())
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(AstraTheme::text_primary())
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .id("btn-cancel-outgoing-call")
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_danger())
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.cancel_outgoing_call(cancel_b.clone(), cx);
                                        }))
                                        .child("✕ Отменить"),
                                ),
                        )
                    })
                    // Center panel: either LiveKit Voice & Video Stage OR Scrollable Chat Timeline
                    .when(show_voice_stage, |el| {
                        el.child(self.render_voice_stage(
                            &voice_room_label,
                            &me_display_name,
                            &voice_connection,
                            voice_local_speaking,
                            &voice_participants,
                            &video_frames,
                            cx,
                        ))
                    })
                    // Scrollable message timeline (visible when not on full Voice Stage)
                    .when(!show_voice_stage, |el| {
                        el.child(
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
                                let is_highlighted = highlighted_message_id.as_deref()
                                    == Some(msg.id.as_str());
                                let is_pinned = pinned_id_set.contains(&msg.id);
                                let msg_id_for_actions = msg.id.clone();
                                let msg_ch_for_actions = msg.channel_id.clone();
                                let msg_ts = msg.timestamp;
                                let reply_info = msg.reply_to.clone();
                                let poll_opt = msg.poll.clone();
                                let reactions_map = msg.reactions.clone().unwrap_or_default();
                                let author_for_reply = author.clone();
                                let snippet_for_reply: String =
                                    body_text.chars().take(90).collect();

                                div()
                                    .p_3()
                                    .rounded_xl()
                                    .bg(if is_highlighted {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .border_1()
                                    .border_color(if is_highlighted {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::border_subtle()
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .when_some(reply_info, |card, r| {
                                        card.child(
                                            div()
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .bg(AstraTheme::bg_rail())
                                                .border_l_2()
                                                .border_color(AstraTheme::accent_primary())
                                                .text_xs()
                                                .text_color(AstraTheme::text_secondary())
                                                .child(format!(
                                                    "↩ {}: {}",
                                                    r.author_name, r.snippet
                                                )),
                                        )
                                    })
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
                                     // Poll card (display + interactive voting)
                                     .when_some(poll_opt, |card, poll| {
                                         card.child(self.render_poll_card(
                                             &msg_ch_for_actions,
                                             &msg_id_for_actions,
                                             &poll,
                                             &me_user_id,
                                             cx,
                                         ))
                                     })
                                     // Existing reactions + quick reaction / reply / pin action bar
                                     .child({
                                         let mut sorted_reactions: Vec<(String, Vec<String>)> =
                                             reactions_map.into_iter().collect();
                                         sorted_reactions.sort_by(|a, b| a.0.cmp(&b.0));
                                         let quick_emojis = ["👍", "❤️", "🔥", "😂", "👀"];
                                         let reply_msg_id = msg_id_for_actions.clone();
                                         let reply_author = author_for_reply.clone();
                                         let reply_snippet = snippet_for_reply.clone();
                                         let pin_ch = msg_ch_for_actions.clone();
                                         let pin_mid = msg_id_for_actions.clone();
                                         let pin_author = author_for_reply.clone();
                                         let pin_preview = snippet_for_reply.clone();

                                         div()
                                             .flex()
                                             .flex_wrap()
                                             .items_center()
                                             .justify_between()
                                             .gap_2()
                                             .pt_1()
                                             .child(
                                                 div()
                                                     .flex()
                                                     .flex_wrap()
                                                     .items_center()
                                                     .gap_1()
                                                     .children(sorted_reactions.into_iter().enumerate().map(
                                                         |(r_idx, (emoji, users))| {
                                                             let reacted_by_me = users
                                                                 .iter()
                                                                 .any(|u| u == &me_user_id);
                                                             let count = users.len();
                                                             let ch_c = msg_ch_for_actions.clone();
                                                             let mid_c = msg_id_for_actions.clone();
                                                             let em_c = emoji.clone();
                                                             let chip_id = SharedString::from(format!(
                                                                 "react-{}-{r_idx}",
                                                                 msg_id_for_actions
                                                             ));
                                                             div()
                                                                 .id(chip_id)
                                                                 .px_2()
                                                                 .py(px(1.0))
                                                                 .rounded_full()
                                                                 .cursor_pointer()
                                                                 .bg(if reacted_by_me {
                                                                     AstraTheme::bg_active_item()
                                                                 } else {
                                                                     AstraTheme::bg_rail()
                                                                 })
                                                                 .border_1()
                                                                 .border_color(if reacted_by_me {
                                                                     AstraTheme::accent_primary()
                                                                 } else {
                                                                     AstraTheme::border_subtle()
                                                                 })
                                                                 .text_xs()
                                                                 .on_click(cx.listener(
                                                                     move |this, _, _, cx| {
                                                                         if let AppScreen::Workspace(
                                                                             ref w,
                                                                         ) = this.screen
                                                                         {
                                                                             let eng =
                                                                                 w.engine.clone();
                                                                             let c = ch_c.clone();
                                                                             let m = mid_c.clone();
                                                                             let e = em_c.clone();
                                                                             let add =
                                                                                 !reacted_by_me;
                                                                             cx.global::<TokioBridge>()
                                                                                 .spawn(async move {
                                                                                     eng.toggle_reaction(
                                                                                         &c, &m, &e, add,
                                                                                     )
                                                                                     .await;
                                                                                 });
                                                                         }
                                                                     },
                                                                 ))
                                                                 .child(format!("{emoji} {count}"))
                                                         },
                                                     )),
                                             )
                                             .child(
                                                 div()
                                                     .flex()
                                                     .items_center()
                                                     .gap_1()
                                                     .children(quick_emojis.into_iter().enumerate().map(
                                                         |(q_idx, emoji)| {
                                                             let ch_c = msg_ch_for_actions.clone();
                                                             let mid_c = msg_id_for_actions.clone();
                                                             let em_str = emoji.to_string();
                                                             let qid = SharedString::from(format!(
                                                                 "qreact-{}-{q_idx}",
                                                                 msg_id_for_actions
                                                             ));
                                                             div()
                                                                 .id(qid)
                                                                 .px_1()
                                                                 .py(px(1.0))
                                                                 .rounded_md()
                                                                 .cursor_pointer()
                                                                 .hover(|s| {
                                                                     s.bg(AstraTheme::bg_surface_hover())
                                                                 })
                                                                 .text_xs()
                                                                 .on_click(cx.listener(
                                                                     move |this, _, _, cx| {
                                                                         if let AppScreen::Workspace(
                                                                             ref w,
                                                                         ) = this.screen
                                                                         {
                                                                             let eng =
                                                                                 w.engine.clone();
                                                                             let c = ch_c.clone();
                                                                             let m = mid_c.clone();
                                                                             let e = em_str.clone();
                                                                             cx.global::<TokioBridge>()
                                                                                 .spawn(async move {
                                                                                     eng.toggle_reaction(
                                                                                         &c, &m, &e, true,
                                                                                     )
                                                                                     .await;
                                                                                 });
                                                                         }
                                                                     },
                                                                 ))
                                                                 .child(emoji)
                                                         },
                                                     ))
                                                     .child(
                                                         div()
                                                             .id(SharedString::from(format!(
                                                                 "btn-reply-{}",
                                                                 reply_msg_id
                                                             )))
                                                             .px_2()
                                                             .py(px(1.0))
                                                             .rounded_md()
                                                             .cursor_pointer()
                                                             .bg(AstraTheme::bg_rail())
                                                             .hover(|s| {
                                                                 s.bg(AstraTheme::bg_surface_hover())
                                                             })
                                                             .text_xs()
                                                             .text_color(AstraTheme::text_secondary())
                                                             .on_click(cx.listener(
                                                                 move |this, _, _, cx| {
                                                                     if let AppScreen::Workspace(
                                                                         ref mut w,
                                                                     ) = this.screen
                                                                     {
                                                                         w.replying_to =
                                                                             Some(ReplyToInfo {
                                                                                 id: Some(
                                                                                     reply_msg_id
                                                                                         .clone(),
                                                                                 ),
                                                                                 author_name:
                                                                                     reply_author
                                                                                         .clone(),
                                                                                 snippet:
                                                                                     reply_snippet
                                                                                         .clone(),
                                                                             });
                                                                         cx.notify();
                                                                     }
                                                                 },
                                                             ))
                                                             .child("↩"),
                                                     )
                                                     .child(
                                                         div()
                                                             .id(SharedString::from(format!(
                                                                 "btn-pin-{}",
                                                                 pin_mid
                                                             )))
                                                             .px_2()
                                                             .py(px(1.0))
                                                             .rounded_md()
                                                             .cursor_pointer()
                                                             .bg(if is_pinned {
                                                                 AstraTheme::bg_active_item()
                                                             } else {
                                                                 AstraTheme::bg_rail()
                                                             })
                                                             .hover(|s| {
                                                                 s.bg(AstraTheme::bg_surface_hover())
                                                             })
                                                             .text_xs()
                                                             .text_color(if is_pinned {
                                                                 AstraTheme::accent_tspu_warn()
                                                             } else {
                                                                 AstraTheme::text_secondary()
                                                             })
                                                             .on_click(cx.listener(
                                                                 move |this, _, _, cx| {
                                                                     if let AppScreen::Workspace(
                                                                         ref w,
                                                                     ) = this.screen
                                                                     {
                                                                         let eng = w.engine.clone();
                                                                         let c = pin_ch.clone();
                                                                         let m = pin_mid.clone();
                                                                         let a = pin_author.clone();
                                                                         let p =
                                                                             pin_preview.clone();
                                                                         let next_pin = !is_pinned;
                                                                         cx.global::<TokioBridge>()
                                                                             .spawn(async move {
                                                                                 eng.toggle_pin_message(
                                                                                     &c, &m,
                                                                                     next_pin, a, p,
                                                                                     msg_ts,
                                                                                 )
                                                                                 .await;
                                                                             });
                                                                     }
                                                                 },
                                                             ))
                                                             .child("📌"),
                                                     ),
                                             )
                                     })
                             })),
                     )
                    })
                    // Reply preview chip right above composer
                    .when(!show_voice_stage, |el| {
                        el.when_some(replying_to, |el, r| {
                            el.child(
                                div()
                                    .px_5()
                                    .py_2()
                                    .bg(AstraTheme::bg_rail())
                                    .border_t_1()
                                    .border_color(AstraTheme::accent_primary())
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .child(format!(
                                                "↩ Ответ для {}: {}",
                                                r.author_name, r.snippet
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("btn-cancel-reply")
                                            .px_2()
                                            .py(px(2.0))
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(AstraTheme::bg_surface())
                                            .text_xs()
                                            .text_color(AstraTheme::accent_danger())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    w.replying_to = None;
                                                    cx.notify();
                                                }
                                            }))
                                            .child("✕ Отменить"),
                                    ),
                            )
                        })
                    })
                     // Live typing indicator bar
                    .when(!show_voice_stage && !typing_names.is_empty(), |el| {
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
                    .when(!show_voice_stage, |el| {
                        el.when_some(pending_att_info, |el, (fname, fsize)| {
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
                    })
                    // Composer footer (hidden while inspecting Voice Stage)
                    .when(!show_voice_stage, |el| {
                        el.child(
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
                        )
                    })
                    // Pinned bottom LiveKit Voice Control Bar + Audio Device & WGC Screen Pickers
                    .when(voice_active, |el| {
                        el.child(self.render_voice_control_bar(
                            &voice_room_label,
                            &voice_connection,
                            voice_local_speaking,
                            voice_ping_ms,
                            ptt_mode,
                            ptt_active,
                            show_audio_picker,
                            show_screen_picker,
                            &capture_sources,
                            selected_capture_source_id.as_deref(),
                            capture_process_audio,
                            &audio_devices,
                            cx,
                        ))
                    }),
            )
    }

    fn render_updater_banner(&self, state: &UpdaterUiState, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .px_5()
            .py_2()
            .bg(AstraTheme::bg_active_item())
            .border_b_1()
            .border_color(AstraTheme::accent_primary())
            .flex()
            .items_center()
            .justify_between()
            .child(match state {
                UpdaterUiState::Available(info) => div()
                    .text_xs()
                    .text_color(AstraTheme::text_primary())
                    .child(format!(
                        "⬆️ Доступно обновление Astra Nexus v{} (статический хост • SHA-256)",
                        info.version
                    )),
                UpdaterUiState::Downloading { info, progress } => div()
                    .text_xs()
                    .text_color(AstraTheme::accent_e2ee())
                    .child(format!(
                        "⏳ v{} • {} ({}% • {} / {})",
                        info.version,
                        progress.stage_label,
                        progress.percent,
                        format_bytes(progress.downloaded_bytes),
                        format_bytes(progress.total_bytes),
                    )),
                UpdaterUiState::Ready(verified) => div()
                    .text_xs()
                    .text_color(AstraTheme::accent_e2ee())
                    .child(format!(
                        "✅ Обновление v{} готово (SHA-256: {}…)",
                        verified.version,
                        &verified.sha256_hex[..verified.sha256_hex.len().min(12)]
                    )),
                _ => div(),
            })
            .child(match state {
                UpdaterUiState::Available(info) => {
                    let info_c = info.clone();
                    div()
                        .id("btn-start-update-download")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .text_xs()
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_download_update(info_c.clone(), cx);
                        }))
                        .child("⬇ Скачать (Anti-TSPU)")
                }
                UpdaterUiState::Ready(verified) => {
                    let ver_c = verified.clone();
                    div()
                        .id("btn-install-verified-update")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_e2ee())
                        .text_xs()
                        .text_color(AstraTheme::bg_rail())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_install_verified_update(ver_c.clone(), cx);
                        }))
                        .child("🚀 Установить")
                }
                _ => div().id("updater-busy-spacer"),
            })
    }

    fn render_fts_search_panel(
        &self,
        query: &str,
        all_channels: bool,
        results: &[NexusMessage],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let input_display = if query.is_empty() {
            "Введите текст для поиска в SQLite FTS5 (E2EE исключены)...▌".to_string()
        } else {
            format!("{query}▌")
        };

        div()
            .px_5()
            .py_2()
            .bg(AstraTheme::bg_rail())
            .border_b_1()
            .border_color(AstraTheme::accent_primary())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(AstraTheme::bg_surface())
                            .border_1()
                            .border_color(AstraTheme::accent_primary())
                            .text_xs()
                            .text_color(if query.is_empty() {
                                AstraTheme::text_muted()
                            } else {
                                AstraTheme::text_primary()
                            })
                            .child(input_display),
                    )
                    .child(
                        div()
                            .id("btn-fts-scope-toggle")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(AstraTheme::bg_surface())
                            .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.search_all_channels = !w.search_all_channels;
                                }
                                this.run_local_fts_search(cx);
                                cx.notify();
                            }))
                            .child(if all_channels {
                                "🌐 Все каналы"
                            } else {
                                "# Текущий канал"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-fts-close")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(AstraTheme::bg_surface())
                            .text_xs()
                            .text_color(AstraTheme::accent_danger())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.search_open = false;
                                    w.search_query.clear();
                                    w.search_results.clear();
                                    w.highlighted_message_id = None;
                                    cx.notify();
                                }
                            }))
                            .child("✕"),
                    ),
            )
            .when(!query.trim().is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .max_h(px(170.0))
                        .overflow_hidden()
                        .when(results.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child("Совпадений в локальном индексе FTS5 не найдено"),
                            )
                        })
                        .children(results.iter().take(6).enumerate().map(|(idx, hit)| {
                            let target_ch = hit.channel_id.clone();
                            let target_mid = hit.id.clone();
                            let author = if hit.display_name.is_empty() {
                                hit.user_id.clone()
                            } else {
                                hit.display_name.clone()
                            };
                            let preview: String = hit.display_text().chars().take(80).collect();
                            div()
                                .id(SharedString::from(format!("fts-hit-{idx}")))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(AstraTheme::bg_surface())
                                .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                .text_xs()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.highlighted_message_id = Some(target_mid.clone());
                                        w.voice_ui.show_voice_stage = false;
                                        let eng = w.engine.clone();
                                        let ch = target_ch.clone();
                                        cx.global::<TokioBridge>().spawn(async move {
                                            eng.select_channel(&ch).await;
                                        });
                                        cx.notify();
                                    }
                                }))
                                .child(format!("[{}] {}: {preview}", hit.channel_id, author))
                        })),
                )
            })
    }

    fn render_pins_bar(
        &self,
        channel_id: &str,
        pins: &[PinnedMessageRecord],
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let latest = &pins[0];
        let summary = format!(
            "📌 Закреплено ({}): {} — {}",
            pins.len(),
            latest.author_name,
            latest.preview_text.chars().take(70).collect::<String>()
        );

        div()
            .px_5()
            .py_2()
            .bg(AstraTheme::bg_rail())
            .border_b_1()
            .border_color(AstraTheme::border_subtle())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .id("btn-toggle-pins-panel")
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.show_pins_panel = !w.show_pins_panel;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::accent_tspu_warn())
                            .child(summary),
                    )
                    .child(div().text_xs().text_color(AstraTheme::text_muted()).child(
                        if expanded {
                            "▲ Скрыть"
                        } else {
                            "▼ Показать все"
                        },
                    )),
            )
            .when(expanded, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(pins.iter().enumerate().map(|(idx, p)| {
                            let ch_c = channel_id.to_string();
                            let mid_c = p.id.clone();
                            let mid_hl = p.id.clone();
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(AstraTheme::bg_surface())
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pin-jump-{idx}")))
                                        .flex_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.highlighted_message_id = Some(mid_hl.clone());
                                                cx.notify();
                                            }
                                        }))
                                        .child(format!("{}: {}", p.author_name, p.preview_text)),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("pin-remove-{idx}")))
                                        .px_2()
                                        .py(px(1.0))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(AstraTheme::bg_rail())
                                        .text_xs()
                                        .text_color(AstraTheme::accent_danger())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let AppScreen::Workspace(ref w) = this.screen {
                                                let eng = w.engine.clone();
                                                let c = ch_c.clone();
                                                let m = mid_c.clone();
                                                cx.global::<TokioBridge>().spawn(async move {
                                                    eng.toggle_pin_message(
                                                        &c,
                                                        &m,
                                                        false,
                                                        String::new(),
                                                        String::new(),
                                                        0,
                                                    )
                                                    .await;
                                                });
                                            }
                                        }))
                                        .child("✕ Открепить"),
                                )
                        })),
                )
            })
    }

    fn render_poll_card(
        &self,
        channel_id: &str,
        message_id: &str,
        poll: &NexusPoll,
        me_user_id: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let total_votes = poll
            .total_votes
            .max(poll.options.iter().map(|o| o.count).sum());
        let is_closed = poll.closed;

        div()
            .p_3()
            .rounded_lg()
            .bg(AstraTheme::bg_rail())
            .border_1()
            .border_color(AstraTheme::accent_primary())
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
                            .text_sm()
                            .text_color(AstraTheme::text_primary())
                            .child(format!("📊 {}", poll.question)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_closed {
                                AstraTheme::accent_danger()
                            } else {
                                AstraTheme::text_muted()
                            })
                            .child(if is_closed {
                                format!("Закрыт • {total_votes} гол.")
                            } else if poll.multiple {
                                format!("Несколько ответов • {total_votes} гол.")
                            } else {
                                format!("Опрос • {total_votes} гол.")
                            }),
                    ),
            )
            .children(poll.options.iter().enumerate().map(|(o_idx, opt)| {
                let pct = if total_votes > 0 {
                    ((u64::from(opt.count) * 100) / u64::from(total_votes)) as u32
                } else {
                    0
                };
                let voted_by_me = poll.my_option_ids.iter().any(|id| id == &opt.id)
                    || opt.voter_ids.iter().any(|u| u == me_user_id);

                let ch_c = channel_id.to_string();
                let mid_c = message_id.to_string();
                let pid_c = if poll.id.is_empty() {
                    None
                } else {
                    Some(poll.id.clone())
                };
                let opt_id = opt.id.clone();
                let multiple = poll.multiple;
                let current_mine: Vec<String> = poll
                    .options
                    .iter()
                    .filter(|o| {
                        poll.my_option_ids.iter().any(|id| id == &o.id)
                            || o.voter_ids.iter().any(|u| u == me_user_id)
                    })
                    .map(|o| o.id.clone())
                    .collect();

                div()
                    .id(SharedString::from(format!("poll-{message_id}-{o_idx}")))
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if voted_by_me {
                        AstraTheme::bg_active_item()
                    } else {
                        AstraTheme::bg_surface()
                    })
                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                    .border_1()
                    .border_color(if voted_by_me {
                        AstraTheme::accent_e2ee()
                    } else {
                        AstraTheme::border_subtle()
                    })
                    .flex()
                    .flex_col()
                    .gap_1()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_closed {
                            return;
                        }
                        if let AppScreen::Workspace(ref w) = this.screen {
                            let next_ids = if multiple {
                                let mut set = current_mine.clone();
                                if let Some(pos) = set.iter().position(|id| id == &opt_id) {
                                    set.remove(pos);
                                } else {
                                    set.push(opt_id.clone());
                                }
                                set
                            } else if voted_by_me {
                                Vec::new()
                            } else {
                                vec![opt_id.clone()]
                            };
                            let eng = w.engine.clone();
                            let c = ch_c.clone();
                            let m = mid_c.clone();
                            let p = pid_c.clone();
                            let tx = cx.global::<TokioBridge>().sender();
                            cx.global::<TokioBridge>().spawn(async move {
                                if let Err(err) =
                                    eng.vote_poll(&c, &m, p.as_deref(), next_ids).await
                                {
                                    let _ = tx
                                        .send(DesktopCoreEvent::StatusNotice(format!(
                                            "Ошибка голосования: {err}"
                                        )))
                                        .await;
                                }
                            });
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(div().text_color(AstraTheme::text_primary()).child(
                                if voted_by_me {
                                    format!("✓ {}", opt.text)
                                } else {
                                    opt.text.clone()
                                },
                            ))
                            .child(
                                div()
                                    .text_color(AstraTheme::text_secondary())
                                    .child(format!("{} ({pct}%)", opt.count)),
                            ),
                    )
                    .child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded_full()
                            .bg(AstraTheme::bg_rail())
                            .child(
                                div()
                                    .h(px(4.0))
                                    .w(px((pct as f32) * 2.2))
                                    .rounded_full()
                                    .bg(if voted_by_me {
                                        AstraTheme::accent_e2ee()
                                    } else {
                                        AstraTheme::accent_primary()
                                    }),
                            ),
                    )
            }))
    }

    fn render_safety_number_modal(&self, info: &DmSafetyInfo, cx: &mut Context<Self>) -> gpui::Div {
        let emojis_line = info.fingerprint.emojis.join("  ");
        div()
            .px_5()
            .py_4()
            .bg(AstraTheme::bg_sidebar())
            .border_b_2()
            .border_color(if info.pin_status.key_changed {
                AstraTheme::accent_tspu_warn()
            } else {
                AstraTheme::accent_e2ee()
            })
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(AstraTheme::text_primary())
                            .child(format!(
                                "🛡️ Код безопасности E2EE (Safety Number) — {}",
                                info.peer_display_name
                            )),
                    )
                    .child(
                        div()
                            .id("btn-close-safety-modal")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(AstraTheme::bg_surface())
                            .text_xs()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.safety_modal = None;
                                    cx.notify();
                                }
                            }))
                            .child("✕ Закрыть"),
                    ),
            )
            .when(info.pin_status.key_changed, |el| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(AstraTheme::bg_rail())
                        .border_1()
                        .border_color(AstraTheme::accent_tspu_warn())
                        .text_xs()
                        .text_color(AstraTheme::accent_tspu_warn())
                        .child("⚠️ Внимание: публичный P-256 ключ собеседника изменился! Сверьте код безопасности лично или по звонку."),
                )
            })
            .child(
                div()
                    .p_3()
                    .rounded_xl()
                    .bg(AstraTheme::bg_rail())
                    .border_1()
                    .border_color(AstraTheme::border_subtle())
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(div().text_2xl().child(emojis_line))
                    .child(
                        div()
                            .text_sm()
                            .text_color(AstraTheme::accent_e2ee())
                            .child(info.fingerprint.formatted_digits.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::text_muted())
                            .child("SHA-256(AstraNexus-Safety-v1) • 100% совместимо с Android, iOS и Electron"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(if info.pin_status.verified {
                                AstraTheme::accent_e2ee()
                            } else {
                                AstraTheme::text_secondary()
                            })
                            .child(if info.pin_status.verified {
                                "✓ Статус (e2ee_peer_pins): ключ подтверждён вами"
                            } else {
                                "○ Статус (e2ee_peer_pins): ключ ещё не подтверждён вручную"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-verify-peer-key")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(AstraTheme::accent_e2ee())
                            .text_xs()
                            .text_color(AstraTheme::bg_rail())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_verify_peer_key(cx);
                            }))
                            .child(if info.pin_status.verified {
                                "✓ Подтвердить повторно"
                            } else {
                                "✓ Подтвердить ключ собеседника"
                            }),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_voice_stage(
        &self,
        room_label: &str,
        me_name: &str,
        connection: &VoiceConnectionState,
        local_speaking: bool,
        participants: &[crate::rtc::VoiceParticipantView],
        video_frames: &[(String, VideoTrackKind, Arc<gpui::RenderImage>)],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (local_muted, local_deafened, local_screen, local_rnnoise) = match connection {
            VoiceConnectionState::Connected {
                muted,
                deafened,
                screen_share_on,
                noise_suppression,
                ..
            } => (*muted, *deafened, *screen_share_on, *noise_suppression),
            _ => (false, false, false, true),
        };

        div()
            .id("voice-stage-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p_5()
            .flex()
            .flex_col()
            .gap_4()
            .bg(AstraTheme::bg_canvas())
            // Stage header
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
                            .child(div().text_base().child(format!("🔊 {room_label}")))
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded_md()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(AstraTheme::accent_e2ee())
                                    .text_xs()
                                    .text_color(AstraTheme::accent_e2ee())
                                    .child(self.voice.backend_label()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .child(format!("Участников: {}", participants.len() + 1)),
                    ),
            )
            // Live video / screen share tiles (zero-encode GPUI RenderImage)
            .when(!video_frames.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_4()
                        .children(video_frames.iter().map(|(identity, kind, frame)| {
                            let badge = match kind {
                                VideoTrackKind::ScreenShare => "🖥️ Демонстрация экрана",
                                VideoTrackKind::Camera => "📹 Камера",
                            };
                            div()
                                .p_2()
                                .rounded_xl()
                                .bg(AstraTheme::bg_rail())
                                .border_1()
                                .border_color(AstraTheme::accent_primary())
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    img(ImageSource::Render(frame.clone()))
                                        .max_w(px(640.0))
                                        .max_h(px(360.0))
                                        .rounded_lg(),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .text_xs()
                                        .child(
                                            div()
                                                .text_color(AstraTheme::text_primary())
                                                .child(identity.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_color(AstraTheme::accent_primary_hover())
                                                .child(badge),
                                        ),
                                )
                        })),
                )
            })
            // Participant cards grid (local user + remote participants with per-user volume controls)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    // Local user tile
                    .child(
                        div()
                            .w(px(230.0))
                            .p_4()
                            .rounded_xl()
                            .bg(AstraTheme::bg_surface())
                            .border_2()
                            .border_color(if local_speaking && !local_muted {
                                AstraTheme::accent_e2ee()
                            } else {
                                AstraTheme::border_subtle()
                            })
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
                                            .text_sm()
                                            .text_color(AstraTheme::text_primary())
                                            .child(format!("{me_name} (Вы)")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if local_speaking && !local_muted {
                                                AstraTheme::accent_e2ee()
                                            } else {
                                                AstraTheme::text_muted()
                                            })
                                            .child(if local_muted {
                                                "🔇"
                                            } else if local_speaking {
                                                "🎙️ Говорит"
                                            } else {
                                                "🎙️"
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(AstraTheme::text_secondary())
                                    .when(local_deafened, |x| x.child("🔕 Звук выкл."))
                                    .when(local_rnnoise, |x| x.child("✨ RNNoise"))
                                    .when(local_screen, |x| x.child("🖥️ Экран")),
                            ),
                    )
                    // Remote participants with volume control pills (0% .. 200%)
                    .children(participants.iter().map(|p| {
                        let vol_pct = (p.volume * 100.0).round() as u32;
                        let identity_base = p.identity.clone();
                        let presets: [(f32, &str); 5] = [
                            (0.0, "🔇"),
                            (0.5, "50%"),
                            (1.0, "100%"),
                            (1.5, "150%"),
                            (2.0, "200%"),
                        ];
                        div()
                            .w(px(230.0))
                            .p_4()
                            .rounded_xl()
                            .bg(AstraTheme::bg_surface())
                            .border_2()
                            .border_color(if p.is_speaking {
                                AstraTheme::accent_e2ee()
                            } else {
                                AstraTheme::border_subtle()
                            })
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
                                            .text_sm()
                                            .text_color(AstraTheme::text_primary())
                                            .child(p.display_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .text_xs()
                                            .when(p.is_muted, |x| x.child("🔇"))
                                            .when(p.has_screen, |x| x.child("🖥️"))
                                            .when(p.has_video, |x| x.child("📹")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child(format!("Громкость: {vol_pct}%")),
                            )
                            .child(div().flex().gap_1().children(presets.into_iter().map(
                                |(gain, label)| {
                                    let id_clone = identity_base.clone();
                                    let is_active = (p.volume - gain).abs() < 0.08;
                                    let pill_id = SharedString::from(format!(
                                        "vol-{}-{}",
                                        identity_base,
                                        (gain * 100.0) as u32
                                    ));
                                    div()
                                        .id(pill_id)
                                        .px_1()
                                        .py(px(2.0))
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if is_active {
                                            AstraTheme::accent_primary()
                                        } else {
                                            AstraTheme::bg_rail()
                                        })
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.voice.set_participant_volume(&id_clone, gain);
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                for item in &mut w.voice_ui.participants {
                                                    if item.identity == id_clone {
                                                        item.volume = gain;
                                                    }
                                                }
                                            }
                                            cx.notify();
                                        }))
                                        .child(label)
                                },
                            )))
                    })),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_voice_control_bar(
        &self,
        room_label: &str,
        connection: &VoiceConnectionState,
        local_speaking: bool,
        ping_ms: u32,
        ptt_mode: bool,
        ptt_active: bool,
        show_audio_picker: bool,
        show_screen_picker: bool,
        capture_sources: &[ScreenCaptureSource],
        selected_source_id: Option<&str>,
        capture_process_audio: bool,
        devices: &crate::rtc::audio::AudioDevicesSnapshot,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (status_text, status_color, muted, deafened, screen_on, rnnoise_on) = match connection {
            VoiceConnectionState::Connecting { .. } => (
                "⏳ Подключение к LiveKit...".to_string(),
                AstraTheme::accent_tspu_warn(),
                false,
                false,
                false,
                self.voice.is_noise_suppression_enabled(),
            ),
            VoiceConnectionState::Connected {
                muted,
                deafened,
                screen_share_on,
                noise_suppression,
                ..
            } => (
                if local_speaking && !muted {
                    "● LiveKit SFU • 🎙️ Голос активен".to_string()
                } else {
                    "● LiveKit SFU подключён".to_string()
                },
                AstraTheme::accent_e2ee(),
                *muted,
                *deafened,
                *screen_share_on,
                *noise_suppression,
            ),
            VoiceConnectionState::Failed(err) => (
                format!("⚠️ {err}"),
                AstraTheme::accent_danger(),
                false,
                false,
                false,
                self.voice.is_noise_suppression_enabled(),
            ),
            VoiceConnectionState::Disconnected => (
                "Отключено".to_string(),
                AstraTheme::text_muted(),
                false,
                false,
                false,
                false,
            ),
        };

        div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(AstraTheme::border_subtle())
            .bg(AstraTheme::bg_rail())
            // Inline WGC Window/Monitor + WASAPI Process Loopback source picker
            .when(show_screen_picker, |el| {
                let selected_is_window = selected_source_id
                    .and_then(|id| capture_sources.iter().find(|s| s.id == id))
                    .is_some_and(|s| !s.is_monitor && s.process_id > 0);
                el.child(
                    div()
                        .px_5()
                        .py_3()
                        .border_b_1()
                        .border_color(AstraTheme::border_subtle())
                        .bg(AstraTheme::bg_sidebar())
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
                                        .text_xs()
                                        .text_color(AstraTheme::text_primary())
                                        .child("🖥️ Выберите экран или окно игры (WGC + WASAPI Process Loopback)"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("btn-start-screen-capture")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::accent_primary())
                                                .text_xs()
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_selected_screen_share(cx);
                                                }))
                                                .child("▶ Начать трансляцию"),
                                        )
                                        .child(
                                            div()
                                                .id("btn-cancel-screen-picker")
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .cursor_pointer()
                                                .bg(AstraTheme::bg_surface())
                                                .text_xs()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let AppScreen::Workspace(ref mut w) =
                                                        this.screen
                                                    {
                                                        w.voice_ui.show_screen_picker = false;
                                                        cx.notify();
                                                    }
                                                }))
                                                .child("✕"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .children(capture_sources.iter().take(12).enumerate().map(
                                    |(idx, src)| {
                                        let src_id = src.id.clone();
                                        let selected = selected_source_id == Some(src.id.as_str());
                                        let label = if src.is_monitor {
                                            format!("🖥️ {}", src.title)
                                        } else {
                                            format!("🪟 {} (PID {})", src.title, src.process_id)
                                        };
                                        div()
                                            .id(SharedString::from(format!("cap-src-{idx}")))
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .bg(if selected {
                                                AstraTheme::bg_active_item()
                                            } else {
                                                AstraTheme::bg_surface()
                                            })
                                            .border_1()
                                            .border_color(if selected {
                                                AstraTheme::accent_e2ee()
                                            } else {
                                                AstraTheme::border_subtle()
                                            })
                                            .text_xs()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) =
                                                    this.screen
                                                {
                                                    w.voice_ui.selected_capture_source_id =
                                                        Some(src_id.clone());
                                                    cx.notify();
                                                }
                                            }))
                                            .child(label)
                                    },
                                )),
                        )
                        .child(
                            div()
                                .id("btn-toggle-wasapi-loopback")
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(AstraTheme::bg_surface())
                                .border_1()
                                .border_color(if capture_process_audio && selected_is_window {
                                    AstraTheme::accent_e2ee()
                                } else {
                                    AstraTheme::border_subtle()
                                })
                                .text_xs()
                                .text_color(if selected_is_window {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::text_muted()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.capture_process_audio =
                                            !w.voice_ui.capture_process_audio;
                                        cx.notify();
                                    }
                                }))
                                .child(if capture_process_audio {
                                    "☑ 🔊 Захватывать звук выбранного окна/игры (WASAPI Process Loopback, без эха голосов)"
                                } else {
                                    "☐ 🔇 Без звука приложения (только видео)"
                                }),
                        ),
                )
            })
            // Inline microphone / speaker selector panel
            .when(show_audio_picker, |el| {
                el.child(
                    div()
                        .px_5()
                        .py_3()
                        .border_b_1()
                        .border_color(AstraTheme::border_subtle())
                        .bg(AstraTheme::bg_sidebar())
                        .flex()
                        .gap_6()
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child("🎙️ Микрофон (ввод)"),
                                )
                                .children(devices.inputs.iter().enumerate().map(|(idx, dev)| {
                                    let dev_id = dev.id.clone();
                                    let selected =
                                        devices.selected_input.as_deref() == Some(dev.id.as_str());
                                    div()
                                        .id(SharedString::from(format!("mic-dev-{idx}")))
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if selected {
                                            AstraTheme::bg_active_item()
                                        } else {
                                            AstraTheme::bg_surface()
                                        })
                                        .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                        .text_xs()
                                        .text_color(if selected {
                                            AstraTheme::accent_e2ee()
                                        } else {
                                            AstraTheme::text_primary()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_audio_input(dev_id.clone(), cx);
                                        }))
                                        .child(if selected {
                                            format!("✓ {}", dev.name)
                                        } else {
                                            dev.name.clone()
                                        })
                                })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child("🔊 Динамики / наушники (вывод)"),
                                )
                                .children(devices.outputs.iter().enumerate().map(|(idx, dev)| {
                                    let dev_id = dev.id.clone();
                                    let selected =
                                        devices.selected_output.as_deref() == Some(dev.id.as_str());
                                    div()
                                        .id(SharedString::from(format!("spk-dev-{idx}")))
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .bg(if selected {
                                            AstraTheme::bg_active_item()
                                        } else {
                                            AstraTheme::bg_surface()
                                        })
                                        .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                        .text_xs()
                                        .text_color(if selected {
                                            AstraTheme::accent_e2ee()
                                        } else {
                                            AstraTheme::text_primary()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_audio_output(dev_id.clone(), cx);
                                        }))
                                        .child(if selected {
                                            format!("✓ {}", dev.name)
                                        } else {
                                            dev.name.clone()
                                        })
                                })),
                        ),
                )
            })
            // Main bottom control bar row
            .child(
                div()
                    .px_5()
                    .py_2()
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
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div().text_xs().text_color(status_color).child(status_text),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_muted())
                                            .child(format!("🔊 {room_label}")),
                                    ),
                            )
                            .when(ping_ms > 0, |x| {
                                x.child(
                                    div()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded_md()
                                        .bg(AstraTheme::bg_surface())
                                        .text_xs()
                                        .text_color(if ping_ms < 120 {
                                            AstraTheme::accent_e2ee()
                                        } else {
                                            AstraTheme::accent_tspu_warn()
                                        })
                                        .child(format!("{ping_ms} ms")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-voice-mute")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if muted {
                                        AstraTheme::accent_danger()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_voice_mute(cx);
                                    }))
                                    .child(if muted {
                                        "🔇 Вкл. микр."
                                    } else {
                                        "🎙️ Микр."
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-voice-deafen")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if deafened {
                                        AstraTheme::accent_danger()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_voice_deafen(cx);
                                    }))
                                    .child(if deafened {
                                        "🔕 Звук выкл."
                                    } else {
                                        "🎧 Звук"
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-voice-ptt-mode")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if ptt_active {
                                        AstraTheme::accent_e2ee()
                                    } else if ptt_mode {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .border_1()
                                    .border_color(if ptt_mode {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::border_subtle()
                                    })
                                    .text_xs()
                                    .text_color(if ptt_active {
                                        AstraTheme::bg_rail()
                                    } else {
                                        AstraTheme::text_primary()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_ptt_mode(cx);
                                    }))
                                    .child(if ptt_active {
                                        "⌨️ PTT (ГОВОРЮ)"
                                    } else if ptt_mode {
                                        "⌨️ PTT (V)"
                                    } else {
                                        "🎙️ VAD"
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-voice-rnnoise")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(AstraTheme::bg_surface())
                                    .border_1()
                                    .border_color(if rnnoise_on {
                                        AstraTheme::accent_e2ee()
                                    } else {
                                        AstraTheme::border_subtle()
                                    })
                                    .text_xs()
                                    .text_color(if rnnoise_on {
                                        AstraTheme::accent_e2ee()
                                    } else {
                                        AstraTheme::text_muted()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_noise_suppression(cx);
                                    }))
                                    .child("✨ RNNoise"),
                            )
                            .child(
                                div()
                                    .id("btn-voice-screen")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if screen_on {
                                        AstraTheme::accent_primary()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_screen_share(cx);
                                    }))
                                    .child(if screen_on {
                                        "🖥️ Стоп экран"
                                    } else {
                                        "🖥️ Экран"
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-voice-devices")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if show_audio_picker {
                                        AstraTheme::bg_active_item()
                                    } else {
                                        AstraTheme::bg_surface()
                                    })
                                    .hover(|s| s.bg(AstraTheme::bg_surface_hover()))
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_audio_picker(cx);
                                    }))
                                    .child("⚙️ Аудио"),
                            )
                            .child(
                                div()
                                    .id("btn-voice-leave")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(AstraTheme::accent_danger())
                                    .text_xs()
                                    .text_color(AstraTheme::text_primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.leave_voice_channel(cx);
                                    }))
                                    .child("📞 Выйти"),
                            ),
                    ),
            )
    }
}

impl Render for AstraWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.screen {
            AppScreen::RestoringSession => self.render_restoring(),
            AppScreen::Login(login) => {
                // Borrow clone-free via temporary screen check
                let login_ref = login;
                self.render_login(login_ref, cx)
            }
            AppScreen::Workspace(_) => self.render_workspace(window, cx),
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
