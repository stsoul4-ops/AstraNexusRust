use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_channel::{Receiver, Sender};
use gpui::{Global, Image, RenderImage};
use parking_lot::Mutex;
use tokio::runtime::{Builder, Handle, Runtime};

use astra_core::auth::{
    BootstrapBundle, PasswordLoginOutcome, QrApprovalOutcome, QrCancelGuard, SessionRestoreOutcome,
};
use astra_core::models::{
    ActiveSessionRecord, AdminReset2faResponse, AdminResetCodeResponse, AdminUserRecord,
    CustomEmojiItem, DmCallBanner, GifItem, NexusMessage, NexusUser, QrInitResponse,
    RecoveryCodesGenerateResponse, RecoveryCodesStatus, ServerBackupItem, ServerHealthReport,
    StickerPack, TgAuthConfigResponse, TgProxyInfo, TgResetRequestResponse, TgVerifyStartResponse,
    TgVerifyStatusResponse, TwoFactorBackupCodesRegenResponse, TwoFactorSetupPayload,
    TwoFactorStatus, UserTelegramLinkStatusResponse, UserTelegramStatus,
    UsernameAvailabilityResponse,
};
use astra_core::net::MirrorDiscoveryResult;
use astra_core::session::{E2eeBackupImportSummary, IncomingMessageNotice};
use astra_core::updater::{UpdateCheckOutcome, UpdateDownloadProgress, VerifiedUpdateFile};

use crate::platform::{PlatformEvent, ScreenCaptureSource};
use crate::rtc::audio::AudioDevicesSnapshot;
use crate::rtc::voice_notes::{CameraDeviceEntry, MediaAudioPcm, VideoNoteRecorder};
use crate::rtc::{
    ActiveCameraStreamInfo, AudioDeviceDirection, VideoTrackKind, VoiceConnectionState,
    VoiceParticipantView,
};
use crate::ui::clipboard_image::{PreparedAttachmentPreview, PreparedClipboardAttachment};
use crate::ui::prefs::LocalFeedbackTicket;
use crate::ui::voice::ScreenPickerTab;

#[derive(Debug, Clone)]
pub struct PickedAttachmentFile {
    pub file_name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone)]
pub struct PickedProfileAvatar {
    pub upload_file: PickedAttachmentFile,
    pub preview_image: Arc<Image>,
    pub is_animated: bool,
}

pub struct PickedProfileBanner {
    pub user_id: String,
    pub file_name: String,
    pub image: Arc<RenderImage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackAttachmentTarget {
    NewTicket,
    Reply(String),
}

#[derive(Debug, Clone)]
pub struct FeedbackMutationResult {
    pub ticket: LocalFeedbackTicket,
    pub notice: &'static str,
    pub clear_new_draft_ids: Vec<String>,
    pub clear_reply_draft_ids: Vec<String>,
    pub close_reply_box: bool,
}

pub type SharedQrCancelGuard = Arc<Mutex<Option<QrCancelGuard>>>;

/// Events pushed asynchronously from the `tokio` background runtime back to the GPUI UI thread.
#[allow(dead_code)]
pub enum DesktopCoreEvent {
    MirrorProbeStarted,
    MirrorProbeFinished(Result<MirrorDiscoveryResult, String>),
    SessionRestoreFinished(Result<SessionRestoreOutcome, String>),
    PasswordLoginFinished(Result<PasswordLoginOutcome, String>),
    RegisterFinished(Result<Box<BootstrapBundle>, String>),
    PasswordResetFinished(Result<String, String>),
    QrSessionStarted {
        session_gen: u64,
        res: Result<(QrInitResponse, SharedQrCancelGuard), String>,
    },
    QrApprovalUpdate {
        session_gen: u64,
        outcome: QrApprovalOutcome,
    },
    QrBootstrapFinished {
        session_gen: u64,
        res: Result<Box<BootstrapBundle>, String>,
    },
    EngineStateChanged,
    SessionRevoked(String),
    AccountDeleted(String),
    IncomingMessageToast(Box<IncomingMessageNotice>),
    MirrorSwitched(MirrorDiscoveryResult),
    AttachmentPicked(
        Option<Result<(PickedAttachmentFile, Option<PreparedAttachmentPreview>), String>>,
    ),
    ClipboardImagePrepared(Result<PreparedClipboardAttachment, String>),
    AttachmentUploadFinished(Result<(), String>),
    ImagePreviewReady {
        cache_key: String,
        image: Arc<RenderImage>,
    },
    ImagePreviewFailed {
        cache_key: String,
        error: String,
    },
    AvatarImageReady {
        url: String,
        image: Arc<Image>,
    },
    AvatarImageFailed {
        url: String,
    },
    AttachmentDownloadFinished(Result<String, String>),
    // --- Stage 3 Voice, Video & Calls ---
    VoiceStateChanged(VoiceConnectionState),
    VoiceParticipantsChanged(Vec<VoiceParticipantView>),
    VoiceLaggedResync {
        state: VoiceConnectionState,
        participants: Vec<VoiceParticipantView>,
    },
    VoiceLocalSpeakingChanged(bool),
    VoicePingUpdated(u32),
    /// Coalesced wake signal indicating 1+ tracks have a newer `RenderImage` waiting in `TokioBridge`.
    VoiceVideoFramesPending,
    VoiceVideoTrackClosed {
        identity: String,
        kind: VideoTrackKind,
    },
    VoiceScreenShareEnded(String),
    VoiceAudioDevicesLoaded(AudioDevicesSnapshot),
    VoiceInputApplied {
        device_id: Option<String>,
        snap: AudioDevicesSnapshot,
    },
    VoiceOutputApplied {
        device_id: Option<String>,
        snap: AudioDevicesSnapshot,
    },
    VoiceCameraApplied {
        device_id: Option<String>,
    },
    VoiceCameraNotice {
        message: String,
        is_error: bool,
    },
    VoiceCameraStreamInfoChanged(Option<ActiveCameraStreamInfo>),
    VoiceMicrophoneStatusChanged(Option<String>),
    VoiceAudioDeviceFallback {
        direction: AudioDeviceDirection,
        previous_device: Option<String>,
        new_device: Option<String>,
        reason: String,
        snap: AudioDevicesSnapshot,
    },
    IncomingCallReceived(Box<DmCallBanner>),
    CallAccepted {
        channel_id: String,
        with_video: bool,
    },
    CallEnded {
        channel_id: String,
        reason: String,
    },
    VoiceKicked(String),
    VoiceUnexpectedlyDisconnected {
        room_id: String,
        reason: String,
    },
    DmCallStartFinished(Result<(), String>),
    // --- Stage 4 Win32 Platform Events, Local FTS5 Search & Anti-TSPU Updater ---
    PlatformAction(PlatformEvent),
    LocalSearchCompleted {
        seq: u64,
        query: String,
        results: Vec<NexusMessage>,
        from_server: bool,
    },
    UpdateCheckFinished(Result<UpdateCheckOutcome, String>),
    UpdateDownloadProgress(UpdateDownloadProgress),
    UpdateDownloadFinished(Result<VerifiedUpdateFile, String>),
    UpdateInstallPrepared {
        version: String,
        res: Result<(), String>,
    },
    QrApproveFinished(Result<String, String>),
    ProfileAvatarPicked(Option<Result<PickedProfileAvatar, String>>),
    ProfileBannerPicked(Option<Result<PickedProfileBanner, String>>),
    ProfileBannerLoaded {
        cache_key: String,
        res: Result<Arc<RenderImage>, String>,
    },
    AdminRefreshFinished(Result<usize, String>),
    // --- Stage 5 Voice Messages & Video Notes ---
    VoiceRecordTick,
    MediaNotePlaybackTick,
    CameraDevicesLoaded(Result<Vec<CameraDeviceEntry>, String>),
    VideoNoteCameraReady {
        generation: u64,
        res: Result<VideoNoteRecorder, String>,
    },
    VideoNoteRecordTick,
    VideoNoteSendFinished(Result<(), String>),
    VoiceNoteLoaded {
        cache_key: String,
        audio: Arc<MediaAudioPcm>,
        waveform: Arc<[f32]>,
    },
    VoiceNoteFailed {
        cache_key: String,
        error: String,
    },
    VideoNoteLoaded {
        cache_key: String,
        duration_sec: f32,
        frames: Vec<(u32, Arc<RenderImage>)>,
        audio: Option<Arc<MediaAudioPcm>>,
        autoplay: bool,
    },
    VideoNoteFailed {
        cache_key: String,
        error: String,
    },
    VideoNoteFilePicked(Option<Result<(PickedAttachmentFile, Option<u32>), String>>),
    ViewOnceOpened {
        generation: u64,
        message_id: String,
        res: Result<crate::ui::view_once::ViewOnceRevealedContent, (String, bool)>,
    },
    // --- Account Profile, Admin Telemetry, Feedback & Security ---
    UserProfileFetched(Result<NexusUser, String>),
    FriendActionFinished(Result<String, String>),
    ProfileSaved {
        uploaded_avatar: bool,
        res: Result<NexusUser, String>,
    },
    AdminUsersLoaded(Result<Vec<AdminUserRecord>, String>),
    AdminActionFinished {
        user_id: String,
        res: Result<(String, Option<NexusUser>), String>,
    },
    AdminUserDeleted {
        user_id: String,
        res: Result<String, String>,
    },
    AdminResetCodeCreated {
        user_id: String,
        display_name: String,
        username: String,
        res: Result<AdminResetCodeResponse, String>,
    },
    AdminUser2faReset {
        user_id: String,
        res: Result<AdminReset2faResponse, String>,
    },
    AdminUserDeletedRealtime(String),
    ServerHealthLoaded(Result<ServerHealthReport, String>),
    ServerBackupFinished(Result<Vec<ServerBackupItem>, String>),
    FeedbackListLoaded(Result<Vec<LocalFeedbackTicket>, String>),
    FeedbackMutationFinished(Result<FeedbackMutationResult, String>),
    FeedbackDeleteFinished(Result<(String, String), String>),
    FeedbackRealtimeUpdated(Box<LocalFeedbackTicket>),
    FeedbackRealtimeDeleted(String),
    FeedbackRealtimeRefreshRequested,
    FeedbackAttachmentsPicked {
        target: FeedbackAttachmentTarget,
        res: Option<Result<Vec<PickedAttachmentFile>, String>>,
    },
    PasswordChanged(Result<String, String>),
    UserSessionsLoaded(Result<Vec<ActiveSessionRecord>, String>),
    UserSessionRevoked(Result<Vec<ActiveSessionRecord>, String>),
    UsernameCheckFinished {
        check_gen: u64,
        username: String,
        res: Result<UsernameAvailabilityResponse, String>,
    },
    QrCountdownTick {
        session_gen: u64,
    },
    TwoFaStatusLoaded(Result<TwoFactorStatus, String>),
    TwoFaSetupReady(Result<TwoFactorSetupPayload, String>),
    TwoFaEnabled(Result<TwoFactorStatus, String>),
    TwoFaDisabled(Result<String, String>),
    TwoFaBackupRegenerated(Result<TwoFactorBackupCodesRegenResponse, String>),
    RecoveryCodesStatusLoaded(Result<RecoveryCodesStatus, String>),
    RecoveryCodesGenerated(Result<RecoveryCodesGenerateResponse, String>),
    CodesTextFileSaved {
        context: &'static str,
        res: Option<Result<String, String>>,
    },
    E2eeBackupExportFinished(Option<Result<String, String>>),
    E2eeBackupFilePicked(Option<Result<(String, Vec<u8>), String>>),
    E2eeBackupImportFinished(Result<E2eeBackupImportSummary, String>),
    PollCreateFinished(Result<(), String>),
    TicTacToeCreateFinished(Result<(), String>),
    StickersLoaded(Result<Vec<StickerPack>, String>),
    CustomEmojisLoaded(Result<Vec<CustomEmojiItem>, String>),
    GifsLoaded {
        seq: u64,
        is_trending: bool,
        res: Result<Vec<GifItem>, String>,
    },
    FavoriteGifsUpdated(Result<Vec<GifItem>, String>),
    ScreenCaptureSourcesLoaded {
        generation: u64,
        tab_override: Option<ScreenPickerTab>,
        sources: Vec<ScreenCaptureSource>,
    },
    ScreenCapturePreviewLoaded {
        generation: u64,
        source_id: String,
        thumbnail: Option<Arc<RenderImage>>,
        icon: Option<Arc<RenderImage>>,
    },
    PickerPreviewReady {
        cache_key: String,
        image: Arc<RenderImage>,
    },
    PickerPreviewFailed {
        cache_key: String,
    },
    PickerMediaSendFinished(Result<(), String>),
    MessageEditFinished(Result<(), String>),
    MessageDeleteFinished {
        is_local: bool,
        res: Result<(), String>,
    },
    FailedMessageRetryFinished(Result<(), String>),
    TgAuthConfigLoaded(Result<TgAuthConfigResponse, String>),
    TgVerifyStarted {
        verify_gen: u64,
        res: Result<TgVerifyStartResponse, String>,
    },
    TgVerifyPolled {
        verify_gen: u64,
        res: Result<TgVerifyStatusResponse, String>,
    },
    TgProxyIssued {
        for_settings: bool,
        res: Result<TgProxyInfo, String>,
    },
    TgResetRequested(Result<TgResetRequestResponse, String>),
    UserTelegramStatusLoaded(Result<UserTelegramStatus, String>),
    UserTelegramLinkStarted {
        link_gen: u64,
        res: Result<TgVerifyStartResponse, String>,
    },
    UserTelegramLinkPolled {
        link_gen: u64,
        res: Result<UserTelegramLinkStatusResponse, String>,
    },
    UserTelegramUnlinked(Result<bool, String>),
    TgCountdownTick,
    ServerModalOpFinished(Result<crate::ui::server_modals::ServerModalOpOutcome, String>),
    ServerIconUploadedResult {
        for_create_modal: bool,
        res: Option<Result<(String, PickedProfileAvatar), String>>,
    },
    LoggedOut,
    StatusNotice(String),
}

/// Global bridge owning the multi-threaded `tokio` runtime and the `async_channel` pipe into GPUI.
/// Guarantees GPUI's main rendering thread NEVER blocks on HTTP, TLS, DNS, SQLite, audio, or file dialogs,
/// and coalesces 30 FPS video frames into a latest-frame slot so paused/minimized UI never accumulates RAM.
pub type LatestVideoFramesMap = Arc<Mutex<HashMap<(String, VideoTrackKind), Arc<RenderImage>>>>;

pub struct TokioBridge {
    runtime: Option<Runtime>,
    handle: Handle,
    event_tx: Sender<DesktopCoreEvent>,
    event_rx: Mutex<Option<Receiver<DesktopCoreEvent>>>,
    latest_video_frames: LatestVideoFramesMap,
    video_wake_pending: Arc<AtomicBool>,
}

impl Drop for TokioBridge {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(std::time::Duration::from_millis(500));
        }
    }
}

impl Global for TokioBridge {}

impl TokioBridge {
    pub fn new() -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("astra-tokio")
            .enable_all()
            .build()
            .expect("failed to initialize tokio runtime");
        let handle = runtime.handle().clone();
        let (event_tx, event_rx) = async_channel::unbounded();
        Self {
            runtime: Some(runtime),
            handle,
            event_tx,
            event_rx: Mutex::new(Some(event_rx)),
            latest_video_frames: Arc::new(Mutex::new(HashMap::new())),
            video_wake_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    #[allow(dead_code)]
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub fn sender(&self) -> Sender<DesktopCoreEvent> {
        self.event_tx.clone()
    }

    /// Takes ownership of the single UI receiver so dropping the workspace view closes the channel
    /// cleanly instead of accumulating events forever inside the global bridge.
    pub fn take_receiver(&self) -> Option<Receiver<DesktopCoreEvent>> {
        self.event_rx.lock().take()
    }

    pub fn latest_video_slot(&self) -> (LatestVideoFramesMap, Arc<AtomicBool>) {
        (
            self.latest_video_frames.clone(),
            self.video_wake_pending.clone(),
        )
    }

    pub fn take_pending_video_frames(&self) -> Vec<(String, VideoTrackKind, Arc<RenderImage>)> {
        self.video_wake_pending.store(false, Ordering::Release);
        let mut guard = self.latest_video_frames.lock();
        guard
            .drain()
            .map(|((id, kind), frame)| (id, kind, frame))
            .collect()
    }

    pub fn drop_pending_video_frames_where<F>(&self, mut pred: F) -> Vec<Arc<RenderImage>>
    where
        F: FnMut(&str, VideoTrackKind) -> bool,
    {
        let mut guard = self.latest_video_frames.lock();
        let keys: Vec<(String, VideoTrackKind)> = guard
            .keys()
            .filter(|(id, kind)| pred(id, *kind))
            .cloned()
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(frame) = guard.remove(&key) {
                removed.push(frame);
            }
        }
        removed
    }

    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handle.spawn(fut);
    }

    pub fn spawn_abortable<F>(&self, fut: F) -> tokio::task::AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handle.spawn(fut).abort_handle()
    }
}

impl Default for TokioBridge {
    fn default() -> Self {
        Self::new()
    }
}
