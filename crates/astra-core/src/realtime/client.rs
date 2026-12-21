use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

use crate::error::{CoreError, CoreResult};
use crate::models::BackgroundSyncPayload;
use crate::net::AstraHttpClient;
use crate::net::doh::AstraDnsResolver;
use crate::net::tls::build_astra_tls_config;
use crate::realtime::events::{ClientEvent, ServerEvent};
use crate::realtime::protocol::{
    EngineIoPacket, SocketIoPacket, decode_polling_payload, encode_default_polling_batches,
};

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const WS_SIO_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(750);
const WS_CLIENT_PING_INTERVAL: Duration = Duration::from_secs(15);
const WS_CLIENT_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const WS_AUTO_COOLDOWN: Duration = Duration::from_secs(60);
const WS_EARLY_DROP_COOLDOWN_WINDOW: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeTransportMode {
    /// Uses WebSocket on direct alt-TLS ports and automatically locks to `PollingOnly`
    /// whenever `route_16k_capped` or `:443`/Cloudflare is active.
    Auto,
    /// Forces WebSocket Engine.IO v4 (`/socket.io/?EIO=4&transport=websocket`).
    WebSocket,
    /// Mandatory Anti-TSPU HTTP long-polling only (`transport=polling`, `Connection: close`, `<= 9 KB` POST).
    PollingOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeStatus {
    Disconnected,
    Connecting,
    Connected {
        transport: &'static str,
        sid: String,
    },
    Reconnecting {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum RealtimeNotification {
    StatusChanged(RealtimeStatus),
    Event(ServerEvent),
}

struct OutboundFrame {
    packet: EngineIoPacket,
}

enum PacketDispatchOutcome {
    Continue,
    Close,
    FatalAuth(CoreError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollingExitReason {
    Stopped,
    UpgradeToWebSocket,
}

fn classify_connect_error(val: &Value) -> Option<CoreError> {
    let status_code = val.get("status").and_then(|v| v.as_u64());
    let detail = val
        .get("message")
        .or_else(|| val.get("error"))
        .or_else(|| val.get("reason"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .or_else(|| val.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    let lower = detail.to_ascii_lowercase();
    if crate::net::client::contains_ban_indicator(&detail) {
        let msg = if detail.is_empty() {
            "Аккаунт заблокирован".to_string()
        } else {
            detail
        };
        return Some(CoreError::Banned(msg));
    }
    if matches!(status_code, Some(401 | 403))
        || [
            "unauthorized",
            "invalid token",
            "invalid_token",
            "token expired",
            "expired",
            "revoked",
            "jwt",
            "forbidden",
            "not authenticated",
            "auth",
            "401",
            "403",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return Some(CoreError::Unauthorized);
    }
    None
}

fn polling_http_status_error(status: u16, body: String) -> CoreError {
    crate::net::client::classify_json_auth_http_error(status, &body)
        .unwrap_or(CoreError::HttpStatus { status, body })
}

/// Engine.IO v4 / Socket.IO v4 realtime client with mandatory Anti-TSPU `polling-only` mode
/// and dual-path HTTP fallback (`/api/socket-action`, `/api/background/sync`, `/api/dm/call`).
#[derive(Clone)]
pub struct RealtimeClient {
    http: AstraHttpClient,
    mode: Arc<RwLock<RealtimeTransportMode>>,
    status: Arc<RwLock<RealtimeStatus>>,
    events_tx: broadcast::Sender<RealtimeNotification>,
    outbound_tx: Arc<RwLock<Option<mpsc::UnboundedSender<OutboundFrame>>>>,
    pending_acks: Arc<Mutex<HashMap<u64, oneshot::Sender<Vec<Value>>>>>,
    next_ack_id: Arc<AtomicU64>,
    session_gen: Arc<AtomicU64>,
    ws_cooldown_until: Arc<RwLock<Option<Instant>>>,
    ws_cooldown_duration: Arc<RwLock<Duration>>,
    last_inbound_at: Arc<Mutex<Option<Instant>>>,
    in_active_voice: Arc<AtomicBool>,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    #[cfg(test)]
    test_proxy_override: Arc<RwLock<Option<String>>>,
    #[cfg(test)]
    ws_ping_interval_override: Arc<RwLock<Option<Duration>>>,
    #[cfg(test)]
    ws_pong_timeout_override: Arc<RwLock<Option<Duration>>>,
    #[cfg(test)]
    ws_heartbeat_timeout_override: Arc<RwLock<Option<Duration>>>,
    #[cfg(test)]
    ws_write_timeout_override: Arc<RwLock<Option<Duration>>>,
}

impl RealtimeClient {
    pub fn new(http: AstraHttpClient, mode: RealtimeTransportMode) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            http,
            mode: Arc::new(RwLock::new(mode)),
            status: Arc::new(RwLock::new(RealtimeStatus::Disconnected)),
            events_tx,
            outbound_tx: Arc::new(RwLock::new(None)),
            pending_acks: Arc::new(Mutex::new(HashMap::new())),
            next_ack_id: Arc::new(AtomicU64::new(1)),
            session_gen: Arc::new(AtomicU64::new(0)),
            ws_cooldown_until: Arc::new(RwLock::new(None)),
            ws_cooldown_duration: Arc::new(RwLock::new(WS_AUTO_COOLDOWN)),
            last_inbound_at: Arc::new(Mutex::new(None)),
            in_active_voice: Arc::new(AtomicBool::new(false)),
            shutdown_tx: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_proxy_override: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            ws_ping_interval_override: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            ws_pong_timeout_override: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            ws_heartbeat_timeout_override: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            ws_write_timeout_override: Arc::new(RwLock::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_ws_cooldown_duration(&self, duration: Duration) {
        *self.ws_cooldown_duration.write() = duration;
    }

    #[cfg(test)]
    pub(crate) fn set_test_proxy_override(&self, proxy: Option<String>) {
        *self.test_proxy_override.write() = proxy;
    }

    #[cfg(test)]
    pub(crate) fn set_ws_heartbeat_timings(
        &self,
        ping_interval: Option<Duration>,
        pong_timeout: Option<Duration>,
        heartbeat_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) {
        *self.ws_ping_interval_override.write() = ping_interval;
        *self.ws_pong_timeout_override.write() = pong_timeout;
        *self.ws_heartbeat_timeout_override.write() = heartbeat_timeout;
        *self.ws_write_timeout_override.write() = write_timeout;
    }

    fn effective_ws_timings(
        &self,
        open_ping_interval_ms: u64,
        open_ping_timeout_ms: u64,
    ) -> (Duration, Duration, Duration, Duration) {
        let heartbeat_default = Duration::from_millis(
            (open_ping_interval_ms + open_ping_timeout_ms + 5_000).clamp(20_000, 70_000),
        );
        #[cfg(test)]
        {
            let ping_iv = self
                .ws_ping_interval_override
                .read()
                .unwrap_or(WS_CLIENT_PING_INTERVAL);
            let pong_to = self
                .ws_pong_timeout_override
                .read()
                .unwrap_or(WS_CLIENT_PONG_TIMEOUT);
            let hb_to = self
                .ws_heartbeat_timeout_override
                .read()
                .unwrap_or(heartbeat_default);
            let wr_to = self
                .ws_write_timeout_override
                .read()
                .unwrap_or(WS_WRITE_TIMEOUT);
            (ping_iv, pong_to, hb_to, wr_to)
        }
        #[cfg(not(test))]
        {
            let _ = self;
            (
                WS_CLIENT_PING_INTERVAL,
                WS_CLIENT_PONG_TIMEOUT,
                heartbeat_default,
                WS_WRITE_TIMEOUT,
            )
        }
    }

    fn record_inbound_activity(&self) {
        *self.last_inbound_at.lock() = Some(Instant::now());
    }

    fn clear_inbound_activity(&self) {
        *self.last_inbound_at.lock() = None;
    }

    pub fn last_inbound_age(&self) -> Option<Duration> {
        self.last_inbound_at.lock().map(|t| t.elapsed())
    }

    pub fn set_active_voice(&self, active: bool) {
        self.in_active_voice.store(active, Ordering::Release);
    }

    pub fn force_reconnect_on(&self, handle: &tokio::runtime::Handle) {
        let _ = self.http.refresh_connections_on_reconnect();
        self.start_on(handle);
    }

    fn effective_proxy_url(&self, target_url: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(ref overridden) = *self.test_proxy_override.read() {
            return Some(overridden.clone());
        }
        self.http.proxy_url_for(target_url)
    }

    fn is_ws_in_cooldown(&self) -> bool {
        self.ws_cooldown_until
            .read()
            .is_some_and(|until| Instant::now() < until)
    }

    fn set_ws_cooldown(&self, duration: Duration) {
        *self.ws_cooldown_until.write() = Some(Instant::now() + duration);
    }

    fn clear_ws_cooldown(&self) {
        *self.ws_cooldown_until.write() = None;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RealtimeNotification> {
        self.events_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn subscriber_count(&self) -> usize {
        self.events_tx.receiver_count()
    }

    pub fn status(&self) -> RealtimeStatus {
        self.status.read().clone()
    }

    pub fn set_transport_mode(&self, mode: RealtimeTransportMode) {
        *self.mode.write() = mode;
        self.clear_ws_cooldown();
    }

    /// Resolves effective transport mode, forcing `PollingOnly` on 16 KB TSPU-capped / `:443` / Cloudflare routes
    /// or while WebSocket cooldown is active in `Auto` mode.
    pub fn effective_transport_mode(&self) -> RealtimeTransportMode {
        match *self.mode.read() {
            RealtimeTransportMode::PollingOnly => RealtimeTransportMode::PollingOnly,
            RealtimeTransportMode::WebSocket => RealtimeTransportMode::WebSocket,
            RealtimeTransportMode::Auto => {
                if self.http.is_route_16k_capped() || self.is_ws_in_cooldown() {
                    RealtimeTransportMode::PollingOnly
                } else {
                    RealtimeTransportMode::WebSocket
                }
            }
        }
    }

    /// Starts the background Socket.IO connection task on the current Tokio runtime.
    ///
    /// Prefer [`Self::start_on`] when calling from a non-Tokio thread (such as a GUI/UI thread).
    pub fn start(&self) {
        self.start_on(&tokio::runtime::Handle::current());
    }

    /// Starts the background Socket.IO connection task on the provided Tokio runtime `handle`.
    /// Safe to call from threads without an entered Tokio runtime (e.g. GPUI/Win32 UI thread).
    pub fn start_on(&self, handle: &tokio::runtime::Handle) {
        self.stop_internal(false);
        self.clear_ws_cooldown();
        let my_gen = self.session_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (stop_tx, stop_rx) = oneshot::channel();
        *self.shutdown_tx.lock() = Some(stop_tx);

        let me = self.clone();
        handle.spawn(async move {
            me.run_connection_loop(stop_rx, my_gen).await;
        });
    }

    pub fn stop(&self) {
        self.stop_internal(true);
    }

    fn stop_internal(&self, emit_disconnected: bool) {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
        *self.outbound_tx.write() = None;
        self.pending_acks.lock().clear();
        self.clear_inbound_activity();
        if emit_disconnected {
            self.set_status(RealtimeStatus::Disconnected);
        }
    }

    /// Emits a `ClientEvent` over the live Socket.IO session, or falls back to HTTP
    /// (`POST /api/socket-action` / `POST /api/dm/call`) when disconnected.
    pub async fn emit(&self, event: ClientEvent) -> CoreResult<()> {
        let can_http_fallback = event.supports_http_socket_action();
        let (name, payload) = event.into_wire();

        if let Some(tx) = self.outbound_tx.read().clone() {
            let pkt = EngineIoPacket::Message(SocketIoPacket::Event {
                ack_id: None,
                name: name.clone(),
                args: vec![payload.clone()],
            });
            if tx.send(OutboundFrame { packet: pkt }).is_ok() {
                return Ok(());
            }
        }

        if name.starts_with("dm:call_") {
            let action = name.trim_start_matches("dm:call_");
            let _ = self.http.dm_call_http(action, &payload).await?;
            return Ok(());
        }
        if can_http_fallback {
            let _ = self.http.socket_action(&name, &payload).await?;
            return Ok(());
        }

        Err(CoreError::Network(format!(
            "realtime disconnected and event '{name}' has no HTTP fallback"
        )))
    }

    /// Emits a `ClientEvent` with a mandatory Socket.IO ack (`42<id>[...]`), waiting up to `timeout`.
    pub async fn emit_with_ack(
        &self,
        event: ClientEvent,
        timeout: Duration,
    ) -> CoreResult<Vec<Value>> {
        let tx = self
            .outbound_tx
            .read()
            .clone()
            .ok_or_else(|| CoreError::Network("realtime transport not connected".into()))?;
        let ack_id = self.next_ack_id.fetch_add(1, Ordering::SeqCst);
        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_acks.lock().insert(ack_id, ack_tx);

        let (name, payload) = event.into_wire();
        let pkt = EngineIoPacket::Message(SocketIoPacket::Event {
            ack_id: Some(ack_id),
            name,
            args: vec![payload],
        });
        if tx.send(OutboundFrame { packet: pkt }).is_err() {
            self.pending_acks.lock().remove(&ack_id);
            return Err(CoreError::Network(
                "realtime outbound channel closed".into(),
            ));
        }

        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(args)) => Ok(args),
            Ok(Err(_)) => Err(CoreError::Network("ack channel dropped".into())),
            Err(_) => {
                self.pending_acks.lock().remove(&ack_id);
                Err(CoreError::Network("Socket.IO ack timed out".into()))
            }
        }
    }

    /// Triggers an immediate HTTP delta sync (`GET /api/background/sync?since=<ms>`).
    pub async fn poll_background_sync(&self, since_ms: i64) -> CoreResult<BackgroundSyncPayload> {
        self.http.background_sync(since_ms).await
    }

    fn set_status(&self, next: RealtimeStatus) {
        *self.status.write() = next.clone();
        let _ = self
            .events_tx
            .send(RealtimeNotification::StatusChanged(next));
    }

    fn dispatch_incoming_packet(
        &self,
        pkt: EngineIoPacket,
        tx: &mpsc::UnboundedSender<OutboundFrame>,
    ) -> PacketDispatchOutcome {
        match pkt {
            EngineIoPacket::Ping(data) => {
                tracing::debug!(data = %data, "Engine.IO Ping received -> queuing Pong");
                let _ = tx.send(OutboundFrame {
                    packet: EngineIoPacket::Pong(data),
                });
                PacketDispatchOutcome::Continue
            }
            EngineIoPacket::Close => PacketDispatchOutcome::Close,
            EngineIoPacket::Message(SocketIoPacket::Event { name, args, .. }) => {
                let ev = ServerEvent::from_wire(&name, args);
                let _ = self.events_tx.send(RealtimeNotification::Event(ev));
                PacketDispatchOutcome::Continue
            }
            EngineIoPacket::Message(SocketIoPacket::Ack { ack_id, args }) => {
                if let Some(waiter) = self.pending_acks.lock().remove(&ack_id) {
                    let _ = waiter.send(args);
                }
                PacketDispatchOutcome::Continue
            }
            EngineIoPacket::Message(SocketIoPacket::Disconnect) => PacketDispatchOutcome::Close,
            EngineIoPacket::Message(SocketIoPacket::ConnectError(val)) => {
                tracing::warn!(?val, "Socket.IO connect error");
                match classify_connect_error(&val) {
                    Some(auth_err) => PacketDispatchOutcome::FatalAuth(auth_err),
                    None => PacketDispatchOutcome::Close,
                }
            }
            _ => PacketDispatchOutcome::Continue,
        }
    }

    async fn run_connection_loop(self, mut stop_rx: oneshot::Receiver<()>, my_gen: u64) {
        let mut backoff_ms = 500u64;
        let mut consecutive_errors = 0usize;
        loop {
            if stop_rx.try_recv().is_ok() || self.session_gen.load(Ordering::Acquire) != my_gen {
                break;
            }
            self.set_status(RealtimeStatus::Connecting);
            let configured_mode = *self.mode.read();
            let started_at = Instant::now();
            let res: CoreResult<PollingExitReason> = match configured_mode {
                RealtimeTransportMode::PollingOnly => {
                    self.run_polling_session(&mut stop_rx, my_gen).await
                }
                RealtimeTransportMode::WebSocket => self
                    .run_websocket_session(&mut stop_rx, my_gen)
                    .await
                    .map(|()| PollingExitReason::Stopped),
                RealtimeTransportMode::Auto => {
                    if self.http.is_route_16k_capped() || self.is_ws_in_cooldown() {
                        self.run_polling_session(&mut stop_rx, my_gen).await
                    } else {
                        let ws_start = Instant::now();
                        let mut ws_res = self.run_websocket_session(&mut stop_rx, my_gen).await;
                        if let Err(ref first_err) = ws_res
                            && ws_start.elapsed() < Duration::from_secs(4)
                            && stop_rx.try_recv().is_err()
                            && self.session_gen.load(Ordering::Acquire) == my_gen
                        {
                            tracing::debug!(
                                err = %first_err,
                                "WS realtime attempt 1 failed quickly; retrying WS once"
                            );
                            let mut cancelled = false;
                            tokio::select! {
                                _ = &mut stop_rx => cancelled = true,
                                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                            }
                            if cancelled {
                                ws_res = Ok(());
                            } else if self.session_gen.load(Ordering::Acquire) == my_gen {
                                ws_res = self.run_websocket_session(&mut stop_rx, my_gen).await;
                            }
                        }
                        match ws_res {
                            Ok(()) => Ok(PollingExitReason::Stopped),
                            Err(err @ (CoreError::Unauthorized | CoreError::Banned(_))) => Err(err),
                            Err(err) => {
                                if self.session_gen.load(Ordering::Acquire) == my_gen {
                                    *self.outbound_tx.write() = None;
                                    self.pending_acks.lock().clear();
                                    self.clear_inbound_activity();
                                } else {
                                    break;
                                }
                                if ws_start.elapsed() < WS_EARLY_DROP_COOLDOWN_WINDOW {
                                    let cooldown = *self.ws_cooldown_duration.read();
                                    tracing::warn!(
                                        %err,
                                        cooldown_secs = cooldown.as_secs(),
                                        "WS realtime failed; falling back to polling for cooldown"
                                    );
                                    self.set_ws_cooldown(cooldown);
                                    self.run_polling_session(&mut stop_rx, my_gen).await
                                } else {
                                    Err(err)
                                }
                            }
                        }
                    }
                }
            };
            if self.session_gen.load(Ordering::Acquire) == my_gen {
                *self.outbound_tx.write() = None;
                self.pending_acks.lock().clear();
                self.clear_inbound_activity();
            } else {
                break;
            }

            if started_at.elapsed() >= Duration::from_secs(15) {
                backoff_ms = 500;
                consecutive_errors = 0;
            }

            match res {
                Ok(PollingExitReason::Stopped) => break,
                Ok(PollingExitReason::UpgradeToWebSocket) => {
                    tracing::info!("Upgrading realtime transport from polling back to WebSocket");
                    backoff_ms = 500;
                    consecutive_errors = 0;
                    continue;
                }
                Err(CoreError::Unauthorized) => {
                    tracing::warn!("Realtime rejected token (44 / 401); halting reconnects");
                    let _ = self.events_tx.send(RealtimeNotification::Event(
                        ServerEvent::AuthSessionRevoked(
                            json!({ "reason": "Сессия истекла или была отозвана" }),
                        ),
                    ));
                    break;
                }
                Err(CoreError::Banned(reason)) => {
                    tracing::warn!(%reason, "Realtime reported account ban; halting reconnects");
                    let _ =
                        self.events_tx
                            .send(RealtimeNotification::Event(ServerEvent::AuthBanned(
                                json!({ "reason": reason }),
                            )));
                    break;
                }
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    tracing::warn!(
                        %err,
                        backoff_ms,
                        consecutive_errors,
                        "Realtime transport dropped; flushing sockets/DNS and reconnecting"
                    );
                    let _ = self.http.refresh_connections_on_reconnect();
                    self.set_status(RealtimeStatus::Reconnecting {
                        reason: err.to_string(),
                    });
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                    backoff_ms = (backoff_ms * 2).min(10_000);
                }
            }
        }
        if self.session_gen.load(Ordering::Acquire) == my_gen {
            *self.outbound_tx.write() = None;
            self.pending_acks.lock().clear();
            self.clear_inbound_activity();
            self.set_status(RealtimeStatus::Disconnected);
        }
    }

    /// Engine.IO v4 HTTP long-polling transport:
    /// uses `ephemeral_client()` + `Connection: close` when `route_16k_capped == true`, or
    /// `pooled_client()` with HTTP keep-alive on direct/uncapped routes.
    async fn run_polling_session(
        &self,
        stop_rx: &mut oneshot::Receiver<()>,
        my_gen: u64,
    ) -> CoreResult<PollingExitReason> {
        let origin = self.http.active_origin();
        let capped = self.http.is_route_16k_capped();
        let cli = if capped {
            self.http.ephemeral_client().clone()
        } else {
            self.http.pooled_client()
        };
        let token = self.http.bearer_token();

        // 1. Engine.IO Open handshake
        let open_url =
            with_eio_cache_buster(&format!("{origin}/socket.io/?EIO=4&transport=polling"), 0);
        let open_req = maybe_connection_close(cli.get(&open_url), capped)
            .timeout(Duration::from_secs(12))
            .send();
        let open_resp = tokio::select! {
            _ = &mut *stop_rx => return Ok(PollingExitReason::Stopped),
            res = open_req => res?,
        };
        if !open_resp.status().is_success() {
            return Err(polling_http_status_error(
                open_resp.status().as_u16(),
                open_resp.text().await.unwrap_or_default(),
            ));
        }
        let open_body = open_resp.text().await?;
        let open_packets = decode_polling_payload(&open_body)?;
        let open_info = open_packets
            .into_iter()
            .find_map(|p| match p {
                EngineIoPacket::Open(o) => Some(o),
                _ => None,
            })
            .ok_or_else(|| CoreError::Protocol("Engine.IO polling handshake missing sid".into()))?;
        let sid = open_info.sid;
        let poll_timeout = Duration::from_millis(
            (open_info.ping_interval + open_info.ping_timeout).clamp(15_000, 60_000),
        );
        let sid_keepalive_window =
            Duration::from_millis(open_info.ping_timeout.clamp(10_000, 30_000));

        // 2. Socket.IO namespace Connect (`40{"token":"..."}`)
        let auth_val = token.as_ref().map(|t| json!({ "token": t }));
        let connect_pkt = EngineIoPacket::Message(SocketIoPacket::Connect(auth_val));
        let poll_url = format!("{origin}/socket.io/?EIO=4&transport=polling&sid={sid}");
        let post_req = maybe_connection_close(
            cli.post(&poll_url)
                .header("Content-Type", "text/plain;charset=UTF-8"),
            capped,
        )
        .body(connect_pkt.encode())
        .timeout(Duration::from_secs(12))
        .send();
        let post_resp = tokio::select! {
            _ = &mut *stop_rx => return Ok(PollingExitReason::Stopped),
            res = post_req => res?,
        };
        if !post_resp.status().is_success() {
            return Err(polling_http_status_error(
                post_resp.status().as_u16(),
                post_resp.text().await.unwrap_or_default(),
            ));
        }

        if self.session_gen.load(Ordering::Acquire) != my_gen {
            return Ok(PollingExitReason::Stopped);
        }

        self.record_inbound_activity();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundFrame>();
        *self.outbound_tx.write() = Some(out_tx.clone());
        self.set_status(RealtimeStatus::Connected {
            transport: "polling",
            sid: sid.clone(),
        });

        let poll_nonce = Arc::new(AtomicU64::new(1));
        let post_nonce = poll_nonce.clone();

        // Spawn dedicated concurrent outbound POST flusher (never cancels in-flight long-poll GET!).
        let (post_err_tx, mut post_err_rx) = oneshot::channel::<CoreError>();
        let post_cancel = Arc::new(AtomicBool::new(false));
        let post_cancel_c = post_cancel.clone();
        let post_cli = cli.clone();
        let post_url_owned = poll_url.clone();
        let post_handle = tokio::spawn(async move {
            while let Some(first) = out_rx.recv().await {
                if post_cancel_c.load(Ordering::Acquire) {
                    break;
                }
                let mut to_send = vec![first.packet];
                while let Ok(more) = out_rx.try_recv() {
                    to_send.push(more.packet);
                }
                for batch in encode_default_polling_batches(&to_send) {
                    let mut retries_429 = 0u8;
                    let mut retries_net = 0u8;
                    loop {
                        if post_cancel_c.load(Ordering::Acquire) {
                            return;
                        }
                        let seq = post_nonce.fetch_add(1, Ordering::Relaxed);
                        let timed_post_url = with_eio_cache_buster(&post_url_owned, seq);
                        let req = maybe_connection_close(
                            post_cli
                                .post(&timed_post_url)
                                .header("Content-Type", "text/plain;charset=UTF-8"),
                            capped,
                        )
                        .body(batch.clone())
                        .timeout(Duration::from_secs(12));
                        let resp = match req.send().await {
                            Ok(r) => r,
                            Err(e) => {
                                if retries_net < 2 {
                                    retries_net += 1;
                                    let delay_ms = 300 * u64::from(retries_net);
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                    continue;
                                }
                                let _ = post_err_tx.send(CoreError::Network(e.to_string()));
                                return;
                            }
                        };
                        let status = resp.status().as_u16();
                        if status == 429 && retries_429 < 3 {
                            retries_429 += 1;
                            let ra = resp
                                .headers()
                                .get(reqwest::header::RETRY_AFTER)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .unwrap_or(2)
                                .clamp(1, 15);
                            tokio::time::sleep(Duration::from_secs(ra)).await;
                            continue;
                        }
                        if !(200..300).contains(&status) {
                            let body = resp.text().await.unwrap_or_default();
                            let _ = post_err_tx.send(polling_http_status_error(status, body));
                            return;
                        }
                        break;
                    }
                }
            }
        });

        let mut next_upgrade_check_at: Option<tokio::time::Instant> =
            if *self.mode.read() == RealtimeTransportMode::Auto {
                if !capped {
                    self.ws_cooldown_until
                        .read()
                        .map(tokio::time::Instant::from_std)
                } else if !crate::config::is_port_443_or_cloudflare_url(&origin) {
                    Some(tokio::time::Instant::now() + *self.ws_cooldown_duration.read())
                } else {
                    None
                }
            } else {
                None
            };

        let mut alive = true;
        let mut fatal_err: Option<CoreError> = None;
        let mut consecutive_empty_polls = 0u32;
        let mut get_net_retries = 0u8;
        let mut last_server_activity = Instant::now();
        let mut last_meaningful_activity = Instant::now();
        let noop_only_timeout = Duration::from_millis(
            (open_info.ping_interval + open_info.ping_timeout + 10_000).clamp(30_000, 75_000),
        );
        let result: CoreResult<PollingExitReason> = loop {
            if let Some(err) = fatal_err.take() {
                break Err(err);
            }
            if !alive {
                break Err(CoreError::Network(
                    "polling session closed by server".into(),
                ));
            }
            let get_seq = poll_nonce.fetch_add(1, Ordering::Relaxed);
            let timed_get_url = with_eio_cache_buster(&poll_url, get_seq);
            let get_fut = maybe_connection_close(cli.get(&timed_get_url), capped)
                .timeout(poll_timeout)
                .send();
            let upgrade_sleep = async {
                match next_upgrade_check_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = &mut *stop_rx => break Ok(PollingExitReason::Stopped),
                _ = upgrade_sleep => {
                    if *self.mode.read() != RealtimeTransportMode::Auto {
                        next_upgrade_check_at = None;
                        continue;
                    }
                    if self.in_active_voice.load(Ordering::Acquire) {
                        next_upgrade_check_at =
                            Some(tokio::time::Instant::now() + *self.ws_cooldown_duration.read());
                        continue;
                    }
                    if !self.http.is_route_16k_capped() {
                        self.clear_ws_cooldown();
                        break Ok(PollingExitReason::UpgradeToWebSocket);
                    }
                    if self.http.reprobe_active_origin_16k_cap().await == Some(false) {
                        self.clear_ws_cooldown();
                        break Ok(PollingExitReason::UpgradeToWebSocket);
                    }
                    next_upgrade_check_at =
                        Some(tokio::time::Instant::now() + *self.ws_cooldown_duration.read());
                }
                post_err = &mut post_err_rx => {
                    match post_err {
                        Ok(err) => break Err(err),
                        Err(_) => break Err(CoreError::Network("polling POST task stopped".into())),
                    }
                }
                poll_res = get_fut => {
                    let resp = match poll_res {
                        Ok(r) => r,
                        Err(e) => {
                            if get_net_retries < 2
                                && last_server_activity.elapsed() < sid_keepalive_window
                            {
                                get_net_retries += 1;
                                let delay_ms = 250 * u64::from(get_net_retries);
                                tracing::debug!(
                                    retry = get_net_retries,
                                    delay_ms,
                                    err = %e,
                                    sid = %sid,
                                    "long-poll GET network error; retrying same sid"
                                );
                                tokio::select! {
                                    _ = &mut *stop_rx => break Ok(PollingExitReason::Stopped),
                                    post_err = &mut post_err_rx => match post_err {
                                        Ok(pe) => break Err(pe),
                                        Err(_) => break Err(CoreError::Network("polling POST task stopped".into())),
                                    },
                                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                                }
                                continue;
                            }
                            break Err(CoreError::Network(e.to_string()));
                        }
                    };
                    let status = resp.status().as_u16();
                    if status == 429 {
                        let ra = resp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .unwrap_or(2)
                            .clamp(1, 15);
                        tokio::select! {
                            _ = &mut *stop_rx => break Ok(PollingExitReason::Stopped),
                            post_err = &mut post_err_rx => match post_err {
                                Ok(pe) => break Err(pe),
                                Err(_) => break Err(CoreError::Network("polling POST task stopped".into())),
                            },
                            _ = tokio::time::sleep(Duration::from_secs(ra)) => {}
                        }
                        continue;
                    }
                    if !(200..300).contains(&status) {
                        let body = resp.text().await.unwrap_or_default();
                        break Err(polling_http_status_error(status, body));
                    }
                    let body = match resp.text().await {
                        Ok(b) => b,
                        Err(e) => {
                            if get_net_retries < 2
                                && last_server_activity.elapsed() < sid_keepalive_window
                            {
                                get_net_retries += 1;
                                let delay_ms = 250 * u64::from(get_net_retries);
                                tracing::debug!(
                                    retry = get_net_retries,
                                    delay_ms,
                                    err = %e,
                                    sid = %sid,
                                    "long-poll GET body read error; retrying same sid"
                                );
                                tokio::select! {
                                    _ = &mut *stop_rx => break Ok(PollingExitReason::Stopped),
                                    post_err = &mut post_err_rx => match post_err {
                                        Ok(pe) => break Err(pe),
                                        Err(_) => break Err(CoreError::Network("polling POST task stopped".into())),
                                    },
                                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                                }
                                continue;
                            }
                            break Err(CoreError::Network(e.to_string()));
                        }
                    };
                    get_net_retries = 0;
                    last_server_activity = Instant::now();
                    let pkts = match decode_polling_payload(&body) {
                        Ok(p) => p,
                        Err(e) => break Err(e),
                    };
                    if pkts.is_empty() {
                        // Prevent 100% CPU tight-spin on empty 200 OK from captive portals/proxies.
                        consecutive_empty_polls = consecutive_empty_polls.saturating_add(1);
                        if consecutive_empty_polls >= 5 {
                            break Err(CoreError::Network(
                                "polling received 5 consecutive empty 200 OK responses".into(),
                            ));
                        }
                        let wait_ms = 150 * u64::from(consecutive_empty_polls);
                        tokio::select! {
                            _ = &mut *stop_rx => break Ok(PollingExitReason::Stopped),
                            post_err = &mut post_err_rx => match post_err {
                                Ok(pe) => break Err(pe),
                                Err(_) => break Err(CoreError::Network("polling POST task stopped".into())),
                            },
                            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                        }
                        continue;
                    }
                    consecutive_empty_polls = 0;
                    let mut saw_meaningful = false;
                    for pkt in pkts {
                        if !matches!(pkt, EngineIoPacket::Noop) {
                            saw_meaningful = true;
                        }
                        match self.dispatch_incoming_packet(pkt, &out_tx) {
                            PacketDispatchOutcome::Continue => {}
                            PacketDispatchOutcome::Close => {
                                alive = false;
                                break;
                            }
                            PacketDispatchOutcome::FatalAuth(err) => {
                                fatal_err = Some(err);
                                alive = false;
                                break;
                            }
                        }
                    }
                    if saw_meaningful {
                        self.record_inbound_activity();
                        last_meaningful_activity = Instant::now();
                    } else if alive
                        && fatal_err.is_none()
                        && last_meaningful_activity.elapsed() >= noop_only_timeout
                    {
                        break Err(CoreError::Network(
                            "polling heartbeat timeout (noop-only)".into(),
                        ));
                    }
                }
            }
        };

        post_cancel.store(true, Ordering::Release);
        post_handle.abort();
        result
    }

    async fn dial_ws_tcp_stream(&self, ws_url: &str) -> CoreResult<TcpStream> {
        let parsed =
            url::Url::parse(ws_url).map_err(|e| CoreError::InvalidUrl(format!("{ws_url}: {e}")))?;
        let target_host = parsed
            .host_str()
            .ok_or_else(|| CoreError::InvalidUrl(ws_url.to_string()))?;
        let default_port = if parsed.scheme().eq_ignore_ascii_case("wss") {
            443
        } else {
            80
        };
        let target_port = parsed.port_or_known_default().unwrap_or(default_port);
        let dns = self.http.dns_resolver();

        if let Some(proxy_raw) = self.effective_proxy_url(ws_url)
            && let Ok(proxy_parsed) = url::Url::parse(&proxy_raw)
        {
            match proxy_parsed.scheme().to_ascii_lowercase().as_str() {
                "http" | "https" => {
                    tracing::debug!(
                        target_host,
                        target_port,
                        proxy = %proxy_parsed,
                        "Dialing WS via HTTP CONNECT proxy"
                    );
                    return connect_tcp_via_http_proxy(
                        &dns,
                        &proxy_parsed,
                        target_host,
                        target_port,
                    )
                    .await;
                }
                "socks" | "socks5" | "socks5h" => {
                    tracing::debug!(
                        target_host,
                        target_port,
                        proxy = %proxy_parsed,
                        "Dialing WS via SOCKS5 proxy"
                    );
                    return connect_tcp_via_socks5_proxy(
                        &dns,
                        &proxy_parsed,
                        target_host,
                        target_port,
                    )
                    .await;
                }
                other => {
                    tracing::warn!(
                        scheme = other,
                        "Unsupported WS proxy scheme; falling back to direct DNS dial"
                    );
                }
            }
        }

        connect_tcp_via_dns(&dns, target_host, target_port).await
    }

    /// Direct or proxied Engine.IO v4 WebSocket transport with `AstraDirectIpCertVerifier` TLS pinning
    /// and full Socket.IO v4 namespace Connect (`40{...}`) handshake verification.
    async fn run_websocket_session(
        &self,
        stop_rx: &mut oneshot::Receiver<()>,
        my_gen: u64,
    ) -> CoreResult<()> {
        let origin = self.http.active_origin();
        let ws_origin = if let Some(rest) = origin.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = origin.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            return Err(CoreError::InvalidUrl(origin));
        };
        let ws_url = format!("{ws_origin}/socket.io/?EIO=4&transport=websocket");
        let tls_cfg = Arc::new(build_astra_tls_config(true)?);
        let connector = tokio_tungstenite::Connector::Rustls(tls_cfg);

        // Bounded 6s connect timeout raced against stop_rx so TSPU blackholes fail over fast,
        // routing TCP via unified HTTPS_PROXY/ALL_PROXY + AstraDnsResolver.
        let connect_fut = async {
            let tcp = self.dial_ws_tcp_stream(&ws_url).await?;
            tokio_tungstenite::client_async_tls_with_config(&ws_url, tcp, None, Some(connector))
                .await
                .map_err(|e| CoreError::Network(format!("WS connect failed: {e}")))
        };
        let connect_res = tokio::select! {
            _ = &mut *stop_rx => return Ok(()),
            res = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_fut) => res,
        };
        let (mut ws_stream, _) = connect_res
            .map_err(|_| CoreError::Network("WS connect timed out after 6s".into()))??;

        // 1. Expect Engine.IO Open `0{...}`
        let first_msg = tokio::select! {
            _ = &mut *stop_rx => {
                ws_close_bounded(&mut ws_stream).await;
                return Ok(());
            }
            res = tokio::time::timeout(Duration::from_secs(10), ws_stream.next()) => res,
        }
        .map_err(|_| CoreError::Network("WS handshake timed out".into()))?
        .ok_or_else(|| CoreError::Network("WS closed before Open".into()))?
        .map_err(|e| CoreError::Network(e.to_string()))?;
        let open_text = first_msg
            .into_text()
            .map_err(|e| CoreError::Protocol(e.to_string()))?;
        let open_info = match EngineIoPacket::decode(&open_text)? {
            EngineIoPacket::Open(o) => o,
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected Engine.IO Open, got {other:?}"
                )));
            }
        };
        let sid = open_info.sid;
        // Engine.IO v4 heartbeat watchdog + active RFC 6455 client ping/pong timings.
        let (client_ping_interval, client_pong_timeout, heartbeat_timeout, write_timeout) =
            self.effective_ws_timings(open_info.ping_interval, open_info.ping_timeout);

        // 2. Send Socket.IO Connect `40{"token":"..."}` and wait for server ack `40{...}`
        let auth_val = self.http.bearer_token().map(|t| json!({ "token": t }));
        let connect_wire = EngineIoPacket::Message(SocketIoPacket::Connect(auth_val)).encode();
        tokio::select! {
            _ = &mut *stop_rx => {
                drop(ws_stream);
                return Ok(());
            }
            res = ws_send_bounded(&mut ws_stream, WsMessage::Text(connect_wire.into()), write_timeout) => res?,
        }

        let connect_deadline = tokio::time::Instant::now() + WS_SIO_CONNECT_TIMEOUT;
        let mut early_packets = Vec::new();
        loop {
            tokio::select! {
                _ = &mut *stop_rx => {
                    ws_close_bounded(&mut ws_stream).await;
                    return Ok(());
                }
                _ = tokio::time::sleep_until(connect_deadline) => {
                    drop(ws_stream);
                    return Err(CoreError::Network(
                        "Socket.IO Connect ack timed out after 8s".into(),
                    ));
                }
                maybe_msg = ws_stream.next() => {
                    match maybe_msg {
                        Some(Ok(WsMessage::Text(txt))) => {
                            let pkt = EngineIoPacket::decode(&txt)?;
                            match pkt {
                                EngineIoPacket::Message(SocketIoPacket::Connect(payload)) => {
                                    tracing::debug!(
                                        ?payload,
                                        sid = %sid,
                                        "Socket.IO WS Connect ack received"
                                    );
                                    break;
                                }
                                EngineIoPacket::Message(SocketIoPacket::ConnectError(val)) => {
                                    tracing::warn!(
                                        ?val,
                                        "Socket.IO WS ConnectError during handshake"
                                    );
                                    ws_close_bounded(&mut ws_stream).await;
                                    if let Some(auth_err) = classify_connect_error(&val) {
                                        return Err(auth_err);
                                    }
                                    return Err(CoreError::Network(format!(
                                        "Socket.IO connect error: {val}"
                                    )));
                                }
                                EngineIoPacket::Ping(data) => {
                                    tracing::trace!(
                                        data = %data,
                                        "Engine.IO WS handshake Ping -> Pong"
                                    );
                                    let pong = EngineIoPacket::Pong(data).encode();
                                    tokio::select! {
                                        _ = &mut *stop_rx => {
                                            drop(ws_stream);
                                            return Ok(());
                                        }
                                        res = ws_send_bounded(&mut ws_stream, WsMessage::Text(pong.into()), write_timeout) => res?,
                                    }
                                }
                                EngineIoPacket::Close
                                | EngineIoPacket::Message(SocketIoPacket::Disconnect) => {
                                    return Err(CoreError::Network(
                                        "WS closed before Socket.IO Connect ack".into(),
                                    ));
                                }
                                other => {
                                    early_packets.push(other);
                                }
                            }
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            tokio::select! {
                                _ = &mut *stop_rx => {
                                    drop(ws_stream);
                                    return Ok(());
                                }
                                res = ws_send_bounded(&mut ws_stream, WsMessage::Pong(p), write_timeout) => res?,
                            }
                        }
                        Some(Ok(WsMessage::Pong(_))) => {}
                        Some(Ok(WsMessage::Close(frame))) => {
                            let detail = format_ws_close_error(frame.as_ref());
                            tracing::warn!(
                                close_frame = ?frame,
                                "WS closed before Socket.IO Connect ack"
                            );
                            return Err(CoreError::Network(detail));
                        }
                        None => {
                            tracing::warn!("WS stream ended (EOF) before Socket.IO Connect ack");
                            return Err(CoreError::Network(
                                "WS closed before Socket.IO Connect ack (EOF)".into(),
                            ));
                        }
                        Some(Err(e)) => {
                            return Err(CoreError::Network(format!(
                                "WS handshake read failed: {e}"
                            )));
                        }
                        _ => {}
                    }
                }
            }
        }

        if self.session_gen.load(Ordering::Acquire) != my_gen {
            ws_close_bounded(&mut ws_stream).await;
            return Ok(());
        }

        self.record_inbound_activity();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundFrame>();
        *self.outbound_tx.write() = Some(out_tx.clone());
        self.set_status(RealtimeStatus::Connected {
            transport: "websocket",
            sid,
        });
        for pkt in early_packets {
            match self.dispatch_incoming_packet(pkt, &out_tx) {
                PacketDispatchOutcome::Continue => {}
                PacketDispatchOutcome::Close => {
                    ws_close_bounded(&mut ws_stream).await;
                    return Err(CoreError::Network("WS session closed by server".into()));
                }
                PacketDispatchOutcome::FatalAuth(err) => {
                    ws_close_bounded(&mut ws_stream).await;
                    return Err(err);
                }
            }
        }

        // Watchdog & client ping timers live OUTSIDE the loop and ONLY reset on valid inbound server frames!
        let watchdog = tokio::time::sleep(heartbeat_timeout);
        tokio::pin!(watchdog);
        let client_ping_timer = tokio::time::sleep(client_ping_interval);
        tokio::pin!(client_ping_timer);
        let mut awaiting_pong = false;

        loop {
            tokio::select! {
                _ = &mut *stop_rx => {
                    ws_close_bounded(&mut ws_stream).await;
                    return Ok(());
                }
                _ = &mut watchdog => {
                    tracing::warn!("Engine.IO WS heartbeat timeout exceeded; forcing reconnect");
                    drop(ws_stream);
                    return Err(CoreError::Network("WS heartbeat timeout".into()));
                }
                _ = &mut client_ping_timer => {
                    if awaiting_pong {
                        tracing::warn!("WS client Ping/Pong timeout exceeded; forcing reconnect");
                        drop(ws_stream);
                        return Err(CoreError::Network("WS ping/pong timeout".into()));
                    }
                    let ping_res = tokio::select! {
                        _ = &mut *stop_rx => {
                            drop(ws_stream);
                            return Ok(());
                        }
                        res = ws_send_bounded(
                            &mut ws_stream,
                            WsMessage::Ping(b"astra-hb".to_vec().into()),
                            write_timeout,
                        ) => res,
                    };
                    if let Err(err) = ping_res {
                        tracing::warn!(%err, "WS client Ping send failed; dropping socket");
                        drop(ws_stream);
                        return Err(err);
                    }
                    awaiting_pong = true;
                    client_ping_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + client_pong_timeout);
                }
                maybe_out = out_rx.recv() => {
                    match maybe_out {
                        Some(frame) => {
                            let wire = frame.packet.encode();
                            tracing::trace!(wire = %wire, "WS outbound frame sent");
                            let send_res = tokio::select! {
                                _ = &mut *stop_rx => {
                                    drop(ws_stream);
                                    return Ok(());
                                }
                                res = ws_send_bounded(
                                    &mut ws_stream,
                                    WsMessage::Text(wire.into()),
                                    write_timeout,
                                ) => res,
                            };
                            if let Err(err) = send_res {
                                tracing::warn!(%err, "WS outbound send failed; dropping socket");
                                drop(ws_stream);
                                return Err(err);
                            }
                        }
                        None => {
                            drop(ws_stream);
                            return Err(CoreError::Network("WS outbound channel closed".into()));
                        }
                    }
                }
                maybe_in = ws_stream.next() => {
                    match maybe_in {
                        Some(Ok(WsMessage::Text(txt))) => {
                            let now = tokio::time::Instant::now();
                            self.record_inbound_activity();
                            watchdog.as_mut().reset(now + heartbeat_timeout);
                            awaiting_pong = false;
                            client_ping_timer.as_mut().reset(now + client_ping_interval);
                            if let Ok(pkt) = EngineIoPacket::decode(&txt) {
                                match self.dispatch_incoming_packet(pkt, &out_tx) {
                                    PacketDispatchOutcome::Continue => {}
                                    PacketDispatchOutcome::Close => {
                                        ws_close_bounded(&mut ws_stream).await;
                                        return Err(CoreError::Network(
                                            "WS session closed by server".into(),
                                        ));
                                    }
                                    PacketDispatchOutcome::FatalAuth(err) => {
                                        ws_close_bounded(&mut ws_stream).await;
                                        return Err(err);
                                    }
                                }
                            }
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            let now = tokio::time::Instant::now();
                            self.record_inbound_activity();
                            watchdog.as_mut().reset(now + heartbeat_timeout);
                            awaiting_pong = false;
                            client_ping_timer.as_mut().reset(now + client_ping_interval);
                            let pong_res = tokio::select! {
                                _ = &mut *stop_rx => {
                                    drop(ws_stream);
                                    return Ok(());
                                }
                                res = ws_send_bounded(
                                    &mut ws_stream,
                                    WsMessage::Pong(p),
                                    write_timeout,
                                ) => res,
                            };
                            if let Err(err) = pong_res {
                                tracing::warn!(%err, "WS Pong send failed; dropping socket");
                                drop(ws_stream);
                                return Err(err);
                            }
                        }
                        Some(Ok(WsMessage::Pong(_))) => {
                            let now = tokio::time::Instant::now();
                            self.record_inbound_activity();
                            watchdog.as_mut().reset(now + heartbeat_timeout);
                            awaiting_pong = false;
                            client_ping_timer.as_mut().reset(now + client_ping_interval);
                        }
                        Some(Ok(WsMessage::Close(frame))) => {
                            let detail = format_ws_close_error(frame.as_ref());
                            tracing::warn!(close_frame = ?frame, "WS received Close frame");
                            return Err(CoreError::Network(detail));
                        }
                        None => {
                            tracing::warn!("WS stream ended without Close frame (EOF)");
                            return Err(CoreError::Network("WS closed (EOF)".into()));
                        }
                        Some(Err(e)) => {
                            return Err(CoreError::Network(e.to_string()));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

async fn ws_send_bounded<S>(ws_stream: &mut S, msg: WsMessage, timeout: Duration) -> CoreResult<()>
where
    S: futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(timeout, ws_stream.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(CoreError::Network(format!("WS write failed: {e}"))),
        Err(_) => Err(CoreError::Network(format!(
            "WS write timed out after {}ms",
            timeout.as_millis()
        ))),
    }
}

async fn ws_close_bounded<S>(ws_stream: &mut tokio_tungstenite::WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_stream.close(None)).await;
}

fn maybe_connection_close(req: reqwest::RequestBuilder, capped: bool) -> reqwest::RequestBuilder {
    if capped {
        req.header("Connection", "close")
    } else {
        req
    }
}

fn format_ws_close_error(frame: Option<&CloseFrame>) -> String {
    match frame {
        Some(cf) => format!("WS closed (code={}, reason='{}')", cf.code, cf.reason),
        None => "WS closed (no CloseFrame)".to_string(),
    }
}

async fn connect_tcp_via_dns(
    dns: &AstraDnsResolver,
    host: &str,
    port: u16,
) -> CoreResult<TcpStream> {
    let ips = dns.resolve_host(host).await?;
    let mut last_err = None;
    for ip in ips {
        let sa = SocketAddr::new(ip, port);
        match TcpStream::connect(sa).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    Err(CoreError::Network(match last_err {
        Some(e) => format!("TCP connect to {host}:{port} failed: {e}"),
        None => format!("DNS resolved zero addresses for {host}"),
    }))
}

async fn connect_tcp_via_http_proxy(
    dns: &AstraDnsResolver,
    proxy_url: &url::Url,
    target_host: &str,
    target_port: u16,
) -> CoreResult<TcpStream> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| CoreError::InvalidUrl(proxy_url.to_string()))?;
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(8080);
    let mut stream = connect_tcp_via_dns(dns, proxy_host, proxy_port).await?;

    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if !proxy_url.username().is_empty() || proxy_url.password().is_some() {
        let creds = format!(
            "{}:{}",
            proxy_url.username(),
            proxy_url.password().unwrap_or("")
        );
        let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| CoreError::Network(format!("WS proxy CONNECT write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| CoreError::Network(format!("WS proxy CONNECT flush failed: {e}")))?;

    // Read 1 byte at a time so zero TLS ClientHello/ServerHello bytes are over-read into the header buffer.
    let mut resp_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .await
            .map_err(|e| CoreError::Network(format!("WS proxy CONNECT read failed: {e}")))?;
        if n == 0 {
            return Err(CoreError::Network(
                "WS proxy CONNECT closed before response headers".into(),
            ));
        }
        resp_buf.push(byte[0]);
        if resp_buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if resp_buf.len() >= 8192 {
            return Err(CoreError::Network(
                "WS proxy CONNECT headers exceeded 8 KB".into(),
            ));
        }
    }

    let head = String::from_utf8_lossy(&resp_buf);
    let status_line = head.lines().next().unwrap_or("").trim();
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(CoreError::Network(format!(
            "WS proxy CONNECT rejected: {status_line}"
        )));
    }
    Ok(stream)
}

async fn connect_tcp_via_socks5_proxy(
    dns: &AstraDnsResolver,
    proxy_url: &url::Url,
    target_host: &str,
    target_port: u16,
) -> CoreResult<TcpStream> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| CoreError::InvalidUrl(proxy_url.to_string()))?;
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(1080);
    let mut stream = connect_tcp_via_dns(dns, proxy_host, proxy_port).await?;

    let has_creds = !proxy_url.username().is_empty() || proxy_url.password().is_some();
    if has_creds {
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(|e| CoreError::Network(format!("SOCKS5 greeting failed: {e}")))?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| CoreError::Network(format!("SOCKS5 greeting failed: {e}")))?;
    }
    let mut method_resp = [0u8; 2];
    stream
        .read_exact(&mut method_resp)
        .await
        .map_err(|e| CoreError::Network(format!("SOCKS5 method read failed: {e}")))?;
    if method_resp[0] != 0x05 {
        return Err(CoreError::Network("SOCKS5 invalid version".into()));
    }
    match method_resp[1] {
        0x00 => {}
        0x02 if has_creds => {
            let user = proxy_url.username().as_bytes();
            let pass = proxy_url.password().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(CoreError::Network("SOCKS5 credentials too long".into()));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream
                .write_all(&auth)
                .await
                .map_err(|e| CoreError::Network(format!("SOCKS5 auth write failed: {e}")))?;
            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .await
                .map_err(|e| CoreError::Network(format!("SOCKS5 auth read failed: {e}")))?;
            if auth_resp[1] != 0x00 {
                return Err(CoreError::Network("SOCKS5 authentication failed".into()));
            }
        }
        other => {
            return Err(CoreError::Network(format!(
                "SOCKS5 proxy rejected auth method: 0x{other:02x}"
            )));
        }
    }

    let clean_host = target_host.trim_start_matches('[').trim_end_matches(']');
    let mut req = Vec::with_capacity(8 + clean_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        if clean_host.len() > 255 {
            return Err(CoreError::Network("SOCKS5 target hostname too long".into()));
        }
        req.push(0x03);
        req.push(clean_host.len() as u8);
        req.extend_from_slice(clean_host.as_bytes());
    }
    req.extend_from_slice(&target_port.to_be_bytes());

    stream
        .write_all(&req)
        .await
        .map_err(|e| CoreError::Network(format!("SOCKS5 CONNECT write failed: {e}")))?;
    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|e| CoreError::Network(format!("SOCKS5 CONNECT read failed: {e}")))?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(CoreError::Network(format!(
            "SOCKS5 CONNECT failed with code 0x{:02x}",
            hdr[1]
        )));
    }
    let skip_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            stream
                .read_exact(&mut l)
                .await
                .map_err(|e| CoreError::Network(format!("SOCKS5 domain len read failed: {e}")))?;
            usize::from(l[0]) + 2
        }
        other => {
            return Err(CoreError::Network(format!(
                "SOCKS5 unknown ATYP 0x{other:02x}"
            )));
        }
    };
    let mut trash = vec![0u8; skip_len];
    stream
        .read_exact(&mut trash)
        .await
        .map_err(|e| CoreError::Network(format!("SOCKS5 bound addr read failed: {e}")))?;
    Ok(stream)
}

fn with_eio_cache_buster(base_url: &str, seq: u64) -> String {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}t={ts_ms}_{seq}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_realtime_mock<F, Fut>(handler: F) -> String
    where
        F: Fn(String, String, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Vec<(String, String)>, Vec<u8>)> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let hdr = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = hdr.lines();
                    let mut first = lines.next().unwrap_or_default().split_whitespace();
                    let method = first.next().unwrap_or("GET").to_string();
                    let path = first.next().unwrap_or("/").to_string();
                    let mut content_len = 0usize;
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_len {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);

                    let (status, headers, resp_body) = h(method, path, body).await;
                    let mut head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn auto_mode_falls_back_to_polling_when_websocket_upgrade_fails() {
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_c = ws_attempts.clone();

        let origin = spawn_realtime_mock(move |method, path, _body| {
            let ws_ref = ws_c.clone();
            async move {
                if path.contains("transport=websocket") {
                    ws_ref.fetch_add(1, Ordering::SeqCst);
                    return (502, vec![], b"ws blocked".to_vec());
                }
                if path.starts_with("/socket.io/") && path.contains("transport=polling") {
                    if method == "GET" && !path.contains("sid=") {
                        return (
                            200,
                            vec![],
                            br#"0{"sid":"poll_sid_1","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#.to_vec(),
                        );
                    }
                    if method == "POST" {
                        return (200, vec![], b"ok".to_vec());
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    return (200, vec![], b"6".to_vec());
                }
                (404, vec![], Vec::new())
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        assert!(!http.is_route_16k_capped());
        let rt = RealtimeClient::new(http, RealtimeTransportMode::Auto);
        let mut rx = rt.subscribe();
        rt.start();

        let connected_transport = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await {
                    Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                        transport,
                        ..
                    })) => break transport,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("realtime channel closed before connecting")
                    }
                }
            }
        })
        .await
        .expect("Auto mode must fall back to polling after WS failure");

        assert_eq!(connected_transport, "polling");
        assert!(ws_attempts.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            rt.effective_transport_mode(),
            RealtimeTransportMode::PollingOnly
        );
        rt.stop();
    }

    #[tokio::test]
    async fn polling_post_retries_same_batch_after_http_429() {
        let event_posts = Arc::new(AtomicUsize::new(0));
        let event_posts_c = event_posts.clone();
        let (push_tx, push_rx) = mpsc::unbounded_channel::<String>();
        let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
        let push_tx_c = push_tx.clone();
        let push_rx_c = push_rx.clone();

        let origin = spawn_realtime_mock(move |method, path, body| {
            let posts = event_posts_c.clone();
            let ptx = push_tx_c.clone();
            let prx = push_rx_c.clone();
            async move {
                if !path.starts_with("/socket.io/") {
                    return (404, vec![], Vec::new());
                }
                if method == "GET" && !path.contains("sid=") {
                    return (
                        200,
                        vec![],
                        br#"0{"sid":"poll_429","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#.to_vec(),
                    );
                }
                if method == "POST" {
                    let text = String::from_utf8_lossy(&body).to_string();
                    if text.contains("chat:consume_view_once") {
                        let attempt = posts.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            return (
                                429,
                                vec![("Retry-After".into(), "1".into())],
                                b"rate limited".to_vec(),
                            );
                        }
                        if let Ok(pkts) = decode_polling_payload(&text) {
                            for p in pkts {
                                if let EngineIoPacket::Message(SocketIoPacket::Event {
                                    ack_id: Some(id),
                                    ..
                                }) = p
                                {
                                    let _ = ptx.send(format!(r#"43{id}[{{"ok":true}}]"#));
                                }
                            }
                        }
                    }
                    return (200, vec![], b"ok".to_vec());
                }
                let mut rx = prx.lock().await;
                match tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
                    Ok(Some(frame)) => (200, vec![], frame.into_bytes()),
                    _ => (200, vec![], b"6".to_vec()),
                }
            }
        })
        .await;

        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::PollingOnly);
        let mut rx = rt.subscribe();
        rt.start();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                    ..
                })) = rx.recv().await
                {
                    break;
                }
            }
        })
        .await
        .expect("polling client must connect");

        let ack = rt
            .emit_with_ack(
                ClientEvent::ChatConsumeViewOnce(json!({ "messageId": "m429" })),
                Duration::from_secs(4),
            )
            .await
            .expect("polling POST must retry the same batch after HTTP 429");

        assert_eq!(ack, vec![json!({ "ok": true })]);
        assert_eq!(event_posts.load(Ordering::SeqCst), 2);
        rt.stop();
    }

    #[test]
    fn start_on_from_non_tokio_thread_spawns_without_reactor_panic() {
        assert!(tokio::runtime::Handle::try_current().is_err());

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let http = AstraHttpClient::new("http://127.0.0.1:1").expect("http client");
        let client = RealtimeClient::new(http, RealtimeTransportMode::PollingOnly);
        let mut rx = client.subscribe();

        assert!(tokio::runtime::Handle::try_current().is_err());
        client.start_on(rt.handle());

        let reached_connecting = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match rx.recv().await {
                        Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connecting))
                        | Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Reconnecting {
                            ..
                        })) => return true,
                        Ok(_) => continue,
                        Err(_) => return false,
                    }
                }
            })
            .await
            .unwrap_or(false)
        });
        assert!(
            reached_connecting,
            "RealtimeClient::start_on must spawn the connection loop on the provided runtime"
        );

        assert!(tokio::runtime::Handle::try_current().is_err());
        client.stop();
        rt.shutdown_timeout(Duration::from_secs(2));
    }

    #[tokio::test]
    async fn ws_handshake_waits_for_socketio_connect_ack_and_handles_ping() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (saw_pong_tx, saw_pong_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            ws.send(WsMessage::Text(
                r#"0{"sid":"ws_sid_ok","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                    .into(),
            ))
            .await
            .unwrap();

            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(msg.starts_with("40"), "expected 40 connect, got {msg}");

            // Send Ping BEFORE Connect ack and wait until Connected must not fire prematurely!
            ws.send(WsMessage::Text("2".into())).await.unwrap();
            let pong = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(pong, "3");

            // Give client a short moment to ensure it hasn't reported Connected yet, then send 40 ack.
            tokio::time::sleep(Duration::from_millis(60)).await;
            ws.send(WsMessage::Text(r#"40{"sid":"ns_1"}"#.into()))
                .await
                .unwrap();

            // Send runtime Ping and verify Pong
            ws.send(WsMessage::Text("2probe".into())).await.unwrap();
            let runtime_pong = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(runtime_pong, "3probe");
            let _ = saw_pong_tx.send(());

            // Keep connection open until test drops
            let _ = tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_bearer_token(Some("tok_ws_1".into()));
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        let mut rx = rt.subscribe();
        rt.start();

        let status = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(RealtimeNotification::StatusChanged(
                    st @ RealtimeStatus::Connected { .. },
                )) = rx.recv().await
                {
                    break st;
                }
            }
        })
        .await
        .expect("WS must reach Connected after 40 ack");
        assert_eq!(
            status,
            RealtimeStatus::Connected {
                transport: "websocket",
                sid: "ws_sid_ok".into(),
            }
        );

        tokio::time::timeout(Duration::from_secs(2), saw_pong_rx)
            .await
            .expect("WS Ping -> Pong must complete")
            .expect("pong signal");
        rt.stop();
    }

    #[tokio::test]
    async fn ws_handshake_rejects_connect_error_without_reporting_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await
                && let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await
            {
                let _ = ws
                    .send(WsMessage::Text(
                        r#"0{"sid":"ws_err","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                            .into(),
                    ))
                    .await;
                let _ = ws.next().await;
                let _ = ws
                    .send(WsMessage::Text(r#"44{"message":"unauthorized"}"#.into()))
                    .await;
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        let mut rx = rt.subscribe();
        rt.start();

        let saw_revoked_and_disconnected = tokio::time::timeout(Duration::from_secs(3), async {
            let mut saw_revoked = false;
            loop {
                match rx.recv().await {
                    Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                        ..
                    })) => {
                        panic!("must NEVER emit Connected when server sends 44 ConnectError");
                    }
                    Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Reconnecting {
                        ..
                    })) => {
                        panic!("must NEVER enter Reconnecting loop on auth 44 ConnectError");
                    }
                    Ok(RealtimeNotification::Event(ServerEvent::AuthSessionRevoked(_))) => {
                        saw_revoked = true;
                    }
                    Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Disconnected))
                        if saw_revoked =>
                    {
                        return true;
                    }
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);

        assert!(saw_revoked_and_disconnected);
        rt.stop();
    }

    #[tokio::test]
    async fn ws_handshake_non_auth_connect_error_retries_without_revoking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await
                && let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await
            {
                let _ = ws
                    .send(WsMessage::Text(
                        r#"0{"sid":"ws_busy","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                            .into(),
                    ))
                    .await;
                let _ = ws.next().await;
                let _ = ws
                    .send(WsMessage::Text(r#"44{"message":"server busy"}"#.into()))
                    .await;
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        let mut rx = rt.subscribe();
        rt.start();

        let saw_reconnecting = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await {
                    Ok(RealtimeNotification::Event(ServerEvent::AuthSessionRevoked(_))) => {
                        panic!("transient 44 ConnectError must not revoke session");
                    }
                    Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Reconnecting {
                        reason,
                    })) => {
                        assert!(reason.contains("connect error") || reason.contains("busy"));
                        return true;
                    }
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);

        assert!(saw_reconnecting);
        rt.stop();
    }

    #[tokio::test]
    async fn ws_connect_tunnels_through_http_connect_proxy() {
        // Upstream WS server
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            ws.send(WsMessage::Text(
                r#"0{"sid":"proxy_ws_1","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                    .into(),
            ))
            .await
            .unwrap();
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(msg.starts_with("40"));
            ws.send(WsMessage::Text(r#"40{"sid":"ns_p"}"#.into()))
                .await
                .unwrap();
            let _ = tokio::time::sleep(Duration::from_secs(5)).await;
        });

        // Mock HTTP CONNECT proxy forwarding to ws_addr
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let seen_connect_req = Arc::new(AtomicBool::new(false));
        let seen_c = seen_connect_req.clone();
        tokio::spawn(async move {
            let (mut client_sock, _) = proxy_listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            loop {
                let n = client_sock.read(&mut b).await.unwrap();
                assert!(n > 0);
                buf.push(b[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let hdr = String::from_utf8_lossy(&buf);
            assert!(
                hdr.starts_with(&format!("CONNECT {ws_addr} HTTP/1.1")),
                "unexpected CONNECT request: {hdr}"
            );
            seen_c.store(true, Ordering::SeqCst);

            let mut upstream = TcpStream::connect(ws_addr).await.unwrap();
            client_sock
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client_sock, &mut upstream).await;
        });

        let origin = format!("http://{ws_addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        rt.set_test_proxy_override(Some(format!("http://{proxy_addr}")));
        let mut rx = rt.subscribe();
        rt.start();

        let status = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(RealtimeNotification::StatusChanged(
                    st @ RealtimeStatus::Connected { .. },
                )) = rx.recv().await
                {
                    break st;
                }
            }
        })
        .await
        .expect("WS through HTTP CONNECT proxy must reach Connected");

        assert!(seen_connect_req.load(Ordering::SeqCst));
        assert_eq!(
            status,
            RealtimeStatus::Connected {
                transport: "websocket",
                sid: "proxy_ws_1".into(),
            }
        );
        rt.stop();
    }

    #[test]
    fn auto_mode_ws_cooldown_expires_back_to_websocket() {
        let http = AstraHttpClient::new("https://arlekin.com.ru:8443").unwrap();
        assert!(!http.is_route_16k_capped());
        let rt = RealtimeClient::new(http, RealtimeTransportMode::Auto);
        assert_eq!(
            rt.effective_transport_mode(),
            RealtimeTransportMode::WebSocket
        );

        rt.set_ws_cooldown(Duration::from_millis(60));
        assert_eq!(
            rt.effective_transport_mode(),
            RealtimeTransportMode::PollingOnly
        );

        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(
            rt.effective_transport_mode(),
            RealtimeTransportMode::WebSocket
        );
    }

    #[tokio::test]
    async fn polling_get_retries_transient_error_preserving_same_sid() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let poll_get_attempts = Arc::new(AtomicUsize::new(0));
        let poll_get_c = poll_get_attempts.clone();
        let open_count = Arc::new(AtomicUsize::new(0));
        let open_c = open_count.clone();
        let (event_tx, event_rx) = oneshot::channel::<String>();
        let event_tx_shared = Arc::new(Mutex::new(Some(event_tx)));

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let p_att = poll_get_c.clone();
                let o_cnt = open_c.clone();
                let ev_tx = event_tx_shared.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let hdr = String::from_utf8_lossy(&buf[..header_end]);
                    let mut first = hdr.lines().next().unwrap_or_default().split_whitespace();
                    let method = first.next().unwrap_or("GET").to_string();
                    let path = first.next().unwrap_or("/").to_string();

                    if method == "GET" && !path.contains("sid=") {
                        o_cnt.fetch_add(1, Ordering::SeqCst);
                        let body = br#"0{"sid":"same_sid_123","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        return;
                    }
                    if method == "POST" {
                        let head =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = sock.write_all(head.as_bytes()).await;
                        return;
                    }
                    let attempt = p_att.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        // Drop TCP stream cleanly without HTTP response -> triggers transient GET retry.
                        drop(sock);
                        return;
                    }
                    if attempt == 1 && path.contains("sid=same_sid_123") {
                        if let Some(tx) = ev_tx.lock().take() {
                            let _ = tx.send(path);
                        }
                        let body = br#"42["ping_ok",{}]"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n6";
                    let _ = sock.write_all(head.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::PollingOnly);
        rt.start();

        let retry_path = tokio::time::timeout(Duration::from_secs(3), event_rx)
            .await
            .expect("long-poll GET must retry on transient drop preserving same sid")
            .expect("retry path");
        assert!(retry_path.contains("sid=same_sid_123"));
        assert_eq!(open_count.load(Ordering::SeqCst), 1);
        assert!(poll_get_attempts.load(Ordering::SeqCst) >= 2);
        rt.stop();
    }

    #[tokio::test]
    async fn start_on_restart_skips_disconnected_status_and_drop_flushes_dns_cache() {
        use std::net::IpAddr;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let head = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.dns_resolver()
            .insert_test_cache_entry("cdn.example.invalid", "1.2.3.4".parse::<IpAddr>().unwrap());
        assert_eq!(http.dns_resolver().cache_len(), 1);

        let rt = RealtimeClient::new(http.clone(), RealtimeTransportMode::PollingOnly);
        let mut rx = rt.subscribe();
        let handle = tokio::runtime::Handle::current();

        // First start emits Connecting, NOT Disconnected; then 503 triggers reconnect + DNS flush.
        rt.start_on(&handle);
        let first_status = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first status")
            .unwrap();
        assert!(matches!(
            first_status,
            RealtimeNotification::StatusChanged(RealtimeStatus::Connecting)
        ));

        let second_status = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("reconnect status")
            .unwrap();
        assert!(matches!(
            second_status,
            RealtimeNotification::StatusChanged(RealtimeStatus::Reconnecting { .. })
        ));
        assert_eq!(http.dns_resolver().cache_len(), 0);

        // Restarting while active must go straight to Connecting without emitting Disconnected.
        rt.start_on(&handle);
        let mut saw_disconnected_before_connecting = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(st))) =
                tokio::time::timeout(Duration::from_millis(400), rx.recv()).await
            {
                match st {
                    RealtimeStatus::Disconnected => saw_disconnected_before_connecting = true,
                    RealtimeStatus::Connecting => break,
                    _ => {}
                }
            }
        }
        assert!(!saw_disconnected_before_connecting);
        rt.stop();
    }

    #[test]
    fn polling_and_connect_auth_classifiers_ignore_non_json_and_ban_substrings() {
        // Non-JSON / HTML / plain-text captive portal or WAF 401/403 must stay retryable HttpStatus.
        assert!(matches!(
            polling_http_status_error(
                401,
                "<html><title>401 Unauthorized - Captive Portal</title></html>".into(),
            ),
            CoreError::HttpStatus { status: 401, .. }
        ));
        assert!(matches!(
            polling_http_status_error(
                403,
                "<html>403 Forbidden: bandwidth limit & banner block</html>".into(),
            ),
            CoreError::HttpStatus { status: 403, .. }
        ));

        // JSON 403 with "banner"/"bandwidth" substring or generic Forbidden is NOT a ban or logout.
        assert!(matches!(
            polling_http_status_error(403, r#"{"error":"banner upload forbidden"}"#.into()),
            CoreError::HttpStatus { status: 403, .. }
        ));
        assert!(matches!(
            polling_http_status_error(403, r#"{"message":"bandwidth exceeded"}"#.into()),
            CoreError::HttpStatus { status: 403, .. }
        ));
        assert!(matches!(
            polling_http_status_error(403, r#"{"error":"Forbidden"}"#.into()),
            CoreError::HttpStatus { status: 403, .. }
        ));

        // Authentic JSON 401 and auth-rejection 403 map to Unauthorized.
        assert!(matches!(
            polling_http_status_error(401, r#"{"error":"Invalid token"}"#.into()),
            CoreError::Unauthorized
        ));
        assert!(matches!(
            polling_http_status_error(403, r#"{"error":"session expired"}"#.into()),
            CoreError::Unauthorized
        ));

        // Authentic ban payloads map to Banned.
        assert!(matches!(
            polling_http_status_error(403, r#"{"banned":true,"error":"Account banned"}"#.into()),
            CoreError::Banned(_)
        ));
        assert!(matches!(
            polling_http_status_error(403, r#"{"error":"Ваш аккаунт заблокирован"}"#.into()),
            CoreError::Banned(_)
        ));

        // ConnectError must not misclassify "banner" or "bandwidth" as Banned.
        assert!(classify_connect_error(&json!({ "message": "banner unavailable" })).is_none());
        assert!(matches!(
            classify_connect_error(&json!({ "message": "Account banned by admin" })),
            Some(CoreError::Banned(_))
        ));
    }

    #[tokio::test]
    async fn auto_mode_upgrades_from_polling_back_to_websocket_after_cooldown_expires() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_c = ws_attempts.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ws_num = ws_c.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let hdr_end = loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p;
                        }
                    };
                    let hdr = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                    let lower_hdr = hdr.to_ascii_lowercase();
                    let mut first = hdr.lines().next().unwrap_or_default().split_whitespace();
                    let method = first.next().unwrap_or("GET").to_string();
                    let path = first.next().unwrap_or("/").to_string();

                    if lower_hdr.contains("upgrade: websocket") {
                        let n = ws_num.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            let _ = sock
                                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        // 3rd WS attempt (after polling cooldown) succeeds!
                        let sec_key = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| v.trim().to_string())
                            })
                            .unwrap_or_default();
                        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                            sec_key.as_bytes(),
                        );
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                            sock,
                            tokio_tungstenite::tungstenite::protocol::Role::Server,
                            None,
                        )
                        .await;
                        let _ = ws
                            .send(WsMessage::Text(
                                r#"0{"sid":"ws_upgraded_sid","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                                    .into(),
                            ))
                            .await;
                        let _ = ws.next().await;
                        let _ = ws
                            .send(WsMessage::Text(r#"40{"sid":"ns_up"}"#.into()))
                            .await;
                        let _ = tokio::time::sleep(Duration::from_secs(3)).await;
                        return;
                    }

                    if method == "GET" && !path.contains("sid=") {
                        let body = br#"0{"sid":"poll_sid_1","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        return;
                    }
                    if method == "POST" {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                        return;
                    }
                    // Keep long-poll GET pending past cooldown so cooldown upgrade timer triggers.
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n6",
                        )
                        .await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::Auto);
        rt.set_ws_cooldown_duration(Duration::from_millis(250));
        let mut rx = rt.subscribe();
        rt.start();

        let mut saw_polling = false;
        let mut saw_ws_upgrade = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(st))) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match st {
                    RealtimeStatus::Connected {
                        transport: "polling",
                        ..
                    } => saw_polling = true,
                    RealtimeStatus::Connected {
                        transport: "websocket",
                        sid,
                    } if sid == "ws_upgraded_sid" => {
                        saw_ws_upgrade = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_polling,
            "must first fall back to polling after 2 failed WS dials"
        );
        assert!(
            saw_ws_upgrade,
            "must upgrade from polling back to websocket after cooldown expires"
        );
        rt.stop();
    }

    #[tokio::test]
    async fn consecutive_realtime_drops_do_not_latch_route_16k_capped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = sock
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        http.set_route_16k_capped(false);
        let rt = RealtimeClient::new(http.clone(), RealtimeTransportMode::PollingOnly);
        let mut rx = rt.subscribe();
        rt.start();

        let mut reconnecting_count = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline && reconnecting_count < 2 {
            if let Ok(Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Reconnecting {
                ..
            }))) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
            {
                reconnecting_count += 1;
            }
        }
        assert!(reconnecting_count >= 2);
        assert!(
            !http.is_route_16k_capped(),
            "consecutive realtime drops must not permanently latch route_16k_capped"
        );
        rt.stop();
    }

    async fn read_http_head(sock: &mut tokio::net::TcpStream) -> Option<(String, String, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let hdr_end = loop {
            let n = match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
        };
        let hdr = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
        let mut first = hdr.lines().next().unwrap_or_default().split_whitespace();
        let method = first.next().unwrap_or("GET").to_string();
        let path = first.next().unwrap_or("/").to_string();
        Some((method, path, hdr))
    }

    async fn upgrade_test_ws(
        mut sock: tokio::net::TcpStream,
        hdr: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let sec_key = hdr
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .unwrap_or_default();
        let accept =
            tokio_tungstenite::tungstenite::handshake::derive_accept_key(sec_key.as_bytes());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        tokio_tungstenite::WebSocketStream::from_raw_socket(
            sock,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn ws_watchdog_drops_half_open_socket_without_blocking_on_close_and_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_c = ws_attempts.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ws_num = ws_c.clone();
                tokio::spawn(async move {
                    let Some((_method, _path, hdr)) = read_http_head(&mut sock).await else {
                        return;
                    };
                    if !hdr.to_ascii_lowercase().contains("upgrade: websocket") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    }
                    let attempt = ws_num.fetch_add(1, Ordering::SeqCst);
                    let mut ws = upgrade_test_ws(sock, &hdr).await;
                    let sid = if attempt == 0 { "ws_half" } else { "ws_rec" };
                    let ns_sid = if attempt == 0 { "ns_half" } else { "ns_rec" };
                    let _ = ws
                        .send(WsMessage::Text(
                            format!(
                                r#"0{{"sid":"{sid}","upgrades":[],"pingInterval":25000,"pingTimeout":20000}}"#
                            )
                            .into(),
                        ))
                        .await;
                    let _ = ws.next().await;
                    let _ = ws
                        .send(WsMessage::Text(format!(r#"40{{"sid":"{ns_sid}"}}"#).into()))
                        .await;

                    if attempt == 0 {
                        // Blackhole the socket: do not read pings/closes so an unbounded close(None)
                        // would stall forever waiting for a Close frame.
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        return;
                    }
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        rt.set_ws_heartbeat_timings(
            Some(Duration::from_millis(80)),
            Some(Duration::from_millis(80)),
            Some(Duration::from_millis(120)),
            Some(Duration::from_millis(120)),
        );
        let mut rx = rt.subscribe();
        rt.start();

        let mut saw_first = false;
        let mut saw_reconnecting = false;
        let mut saw_reconnected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(st))) =
                tokio::time::timeout(Duration::from_millis(150), rx.recv()).await
            {
                match st {
                    RealtimeStatus::Connected {
                        transport: "websocket",
                        sid,
                    } if sid == "ws_half" => saw_first = true,
                    RealtimeStatus::Reconnecting { .. } if saw_first => {
                        saw_reconnecting = true;
                    }
                    RealtimeStatus::Connected {
                        transport: "websocket",
                        sid,
                    } if sid == "ws_rec" && saw_reconnecting => {
                        saw_reconnected = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_first, "expected initial websocket connection");
        assert!(
            saw_reconnecting,
            "stalled half-open websocket must trigger bounded reconnect"
        );
        assert!(
            saw_reconnected,
            "client must reconnect after dropping stalled half-open socket"
        );
        rt.stop();
    }

    #[tokio::test]
    async fn ws_client_ping_keeps_connection_alive_when_server_replies_pong() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_pings = Arc::new(AtomicUsize::new(0));
        let ws_c = ws_attempts.clone();
        let ping_c = ws_pings.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ws_num = ws_c.clone();
                let ping_ref = ping_c.clone();
                tokio::spawn(async move {
                    let Some((_m, _p, hdr)) = read_http_head(&mut sock).await else {
                        return;
                    };
                    if !hdr.to_ascii_lowercase().contains("upgrade: websocket") {
                        return;
                    }
                    ws_num.fetch_add(1, Ordering::SeqCst);
                    let mut ws = upgrade_test_ws(sock, &hdr).await;
                    let _ = ws
                        .send(WsMessage::Text(
                            r#"0{"sid":"ws_ka","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                                .into(),
                        ))
                        .await;
                    let _ = ws.next().await;
                    let _ = ws
                        .send(WsMessage::Text(r#"40{"sid":"ns_ka"}"#.into()))
                        .await;
                    // Poll ws.next() so tungstenite auto-replies Pong to client WS Pings,
                    // without sending any Socket.IO/Engine.IO packets.
                    while let Some(Ok(frame)) = ws.next().await {
                        if matches!(frame, WsMessage::Ping(_)) {
                            ping_ref.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::WebSocket);
        rt.set_ws_heartbeat_timings(
            Some(Duration::from_millis(60)),
            Some(Duration::from_millis(90)),
            Some(Duration::from_millis(180)),
            Some(Duration::from_millis(180)),
        );
        let mut rx = rt.subscribe();
        rt.start();

        let mut connected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                transport: "websocket",
                ..
            }))) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected websocket connection");

        tokio::time::sleep(Duration::from_millis(450)).await;
        while let Ok(ev) = rx.try_recv() {
            if let RealtimeNotification::StatusChanged(st) = ev {
                assert!(
                    !matches!(st, RealtimeStatus::Reconnecting { .. }),
                    "RFC 6455 Pong replies must keep connection alive without reconnects: {st:?}"
                );
            }
        }
        assert_eq!(ws_attempts.load(Ordering::SeqCst), 1);
        assert!(
            ws_pings.load(Ordering::SeqCst) >= 2,
            "expected client RFC 6455 Ping frames"
        );
        assert!(rt.last_inbound_age().is_some());
        rt.stop();
    }

    #[tokio::test]
    async fn polling_defers_ws_upgrade_during_active_voice_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_c = ws_attempts.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ws_num = ws_c.clone();
                tokio::spawn(async move {
                    let Some((method, path, hdr)) = read_http_head(&mut sock).await else {
                        return;
                    };
                    if hdr.to_ascii_lowercase().contains("upgrade: websocket") {
                        let n = ws_num.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            let _ = sock
                                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        let mut ws = upgrade_test_ws(sock, &hdr).await;
                        let _ = ws
                            .send(WsMessage::Text(
                                r#"0{"sid":"ws_voice_up","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
                                    .into(),
                            ))
                            .await;
                        let _ = ws.next().await;
                        let _ = ws
                            .send(WsMessage::Text(r#"40{"sid":"ns_voice_up"}"#.into()))
                            .await;
                        while let Some(Ok(_)) = ws.next().await {}
                        return;
                    }
                    if method == "GET" && !path.contains("sid=") {
                        let body = br#"0{"sid":"poll_voice_1","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        return;
                    }
                    if method == "POST" {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n6",
                        )
                        .await;
                });
            }
        });

        let origin = format!("http://{addr}");
        let http = AstraHttpClient::new(&origin).unwrap();
        let rt = RealtimeClient::new(http, RealtimeTransportMode::Auto);
        rt.set_ws_cooldown_duration(Duration::from_millis(150));
        rt.set_active_voice(true);
        let mut rx = rt.subscribe();
        rt.start();

        let mut saw_polling = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                transport: "polling",
                ..
            }))) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await
            {
                saw_polling = true;
                break;
            }
        }
        assert!(saw_polling, "expected initial polling fallback");

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            ws_attempts.load(Ordering::SeqCst),
            2,
            "WS upgrade attempts must stay paused while active voice call is running"
        );

        rt.set_active_voice(false);
        let mut saw_ws_upgrade = false;
        let up_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < up_deadline {
            if let Ok(Ok(RealtimeNotification::StatusChanged(RealtimeStatus::Connected {
                transport: "websocket",
                sid,
            }))) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await
                && sid == "ws_voice_up"
            {
                saw_ws_upgrade = true;
                break;
            }
        }
        assert!(
            saw_ws_upgrade,
            "expected WS upgrade to resume after active voice ends"
        );
        rt.stop();
    }
}
