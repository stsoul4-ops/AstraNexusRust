use std::future::Future;

use async_channel::{Receiver, Sender};
use gpui::Global;
use tokio::runtime::{Builder, Handle, Runtime};

use astra_core::models::NexusMessage;
use astra_core::net::MirrorDiscoveryResult;

/// Events pushed asynchronously from the `tokio` background runtime back to the GPUI UI thread.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum DesktopCoreEvent {
    MirrorProbeStarted,
    MirrorProbeFinished(Result<MirrorDiscoveryResult, String>),
    LocalMessagePersisted {
        client_temp_id: String,
        persisted_msg: Box<NexusMessage>,
    },
    StatusNotice(String),
}

/// Global bridge owning the multi-threaded `tokio` runtime and the `async_channel` pipe into GPUI.
/// Guarantees GPUI's main rendering thread NEVER blocks on HTTP, TLS, DNS, or SQLite I/O.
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
