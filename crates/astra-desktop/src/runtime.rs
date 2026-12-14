use std::future::Future;
use std::sync::Arc;

use async_channel::{Receiver, Sender};
use gpui::{Global, Image, RenderImage};
use parking_lot::Mutex;
use tokio::runtime::{Builder, Handle, Runtime};

use astra_core::auth::{
    BootstrapBundle, PasswordLoginOutcome, QrApprovalOutcome, QrCancelGuard, SessionRestoreOutcome,
};
use astra_core::models::{DmCallBanner, NexusMessage, QrInitResponse};
use astra_core::net::MirrorDiscoveryResult;
use astra_core::updater::{UpdateCheckOutcome, UpdateDownloadProgress, VerifiedUpdateFile};

use crate::platform::PlatformEvent;
use crate::rtc::audio::AudioDevicesSnapshot;
use crate::rtc::{VideoTrackKind, VoiceConnectionState, VoiceParticipantView};

#[derive(Debug, Clone)]
pub struct PickedAttachmentFile {
    pub file_name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

pub type SharedQrCancelGuard = Arc<Mutex<Option<QrCancelGuard>>>;

/// Events pushed asynchronously from the `tokio` background runtime back to the GPUI UI thread.
#[allow(dead_code)]
pub enum DesktopCoreEvent {
    MirrorProbeStarted,
    MirrorProbeFinished(Result<MirrorDiscoveryResult, String>),
    SessionRestoreFinished(Result<SessionRestoreOutcome, String>),
    PasswordLoginFinished(Result<PasswordLoginOutcome, String>),
    QrSessionStarted(Result<(QrInitResponse, SharedQrCancelGuard), String>),
    QrApprovalUpdate(QrApprovalOutcome),
    QrBootstrapFinished(Result<Box<BootstrapBundle>, String>),
    EngineStateChanged,
    SessionRevoked(String),
    AttachmentPicked(Option<PickedAttachmentFile>),
    AttachmentUploadFinished(Result<(), String>),
    ImagePreviewReady {
        cache_key: String,
        image: Arc<Image>,
    },
    ImagePreviewFailed {
        cache_key: String,
    },
    AttachmentDownloadFinished(Result<String, String>),
    // --- Stage 3 Voice, Video & Calls ---
    VoiceStateChanged(VoiceConnectionState),
    VoiceParticipantsChanged(Vec<VoiceParticipantView>),
    VoiceLocalSpeakingChanged(bool),
    VoicePingUpdated(u32),
    VoiceVideoFrameReady {
        identity: String,
        kind: VideoTrackKind,
        frame: Arc<RenderImage>,
    },
    VoiceVideoTrackClosed {
        identity: String,
        kind: VideoTrackKind,
    },
    VoiceAudioDevicesLoaded(AudioDevicesSnapshot),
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
    // --- Stage 4 Win32 Platform Events, Local FTS5 Search & Anti-TSPU Updater ---
    PlatformAction(PlatformEvent),
    LocalSearchCompleted {
        query: String,
        results: Vec<NexusMessage>,
    },
    UpdateCheckFinished(Result<UpdateCheckOutcome, String>),
    UpdateDownloadProgress(UpdateDownloadProgress),
    UpdateDownloadFinished(Result<VerifiedUpdateFile, String>),
    LoggedOut,
    StatusNotice(String),
}

/// Global bridge owning the multi-threaded `tokio` runtime and the `async_channel` pipe into GPUI.
/// Guarantees GPUI's main rendering thread NEVER blocks on HTTP, TLS, DNS, SQLite, audio, or file dialogs.
pub struct TokioBridge {
    _runtime: Runtime,
    handle: Handle,
    event_tx: Sender<DesktopCoreEvent>,
    event_rx: Receiver<DesktopCoreEvent>,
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
            _runtime: runtime,
            handle,
            event_tx,
            event_rx,
        }
    }

    #[allow(dead_code)]
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub fn sender(&self) -> Sender<DesktopCoreEvent> {
        self.event_tx.clone()
    }

    pub fn receiver(&self) -> Receiver<DesktopCoreEvent> {
        self.event_rx.clone()
    }

    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handle.spawn(fut);
    }
}

impl Default for TokioBridge {
    fn default() -> Self {
        Self::new()
    }
}
