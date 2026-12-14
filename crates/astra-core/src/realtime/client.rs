use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::error::{CoreError, CoreResult};
use crate::models::BackgroundSyncPayload;
use crate::net::AstraHttpClient;
use crate::net::tls::build_astra_tls_config;
use crate::realtime::events::{ClientEvent, ServerEvent};
use crate::realtime::protocol::{
    EngineIoPacket, SocketIoPacket, decode_polling_payload, encode_default_polling_batches,
};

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
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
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
            shutdown_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RealtimeNotification> {
        self.events_tx.subscribe()
    }

    pub fn status(&self) -> RealtimeStatus {
        self.status.read().clone()
    }

    pub fn set_transport_mode(&self, mode: RealtimeTransportMode) {
        *self.mode.write() = mode;
    }

    /// Resolves effective transport mode, forcing `PollingOnly` on 16 KB TSPU-capped / `:443` / Cloudflare routes.
    pub fn effective_transport_mode(&self) -> RealtimeTransportMode {
        match *self.mode.read() {
            RealtimeTransportMode::PollingOnly => RealtimeTransportMode::PollingOnly,
            RealtimeTransportMode::WebSocket => RealtimeTransportMode::WebSocket,
            RealtimeTransportMode::Auto => {
                if self.http.is_route_16k_capped() {
                    RealtimeTransportMode::PollingOnly
                } else {
                    RealtimeTransportMode::WebSocket
                }
            }
        }
    }

    /// Starts the background Socket.IO connection task (WebSocket or Anti-TSPU `polling`-only).
    pub fn start(&self) {
        self.stop();
        let (stop_tx, stop_rx) = oneshot::channel();
        *self.shutdown_tx.lock() = Some(stop_tx);

        let me = self.clone();
        tokio::spawn(async move {
            me.run_connection_loop(stop_rx).await;
        });
    }

    pub fn stop(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
        *self.outbound_tx.write() = None;
        self.set_status(RealtimeStatus::Disconnected);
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
    ) -> bool {
        match pkt {
            EngineIoPacket::Ping(data) => {
                let _ = tx.send(OutboundFrame {
                    packet: EngineIoPacket::Pong(data),
                });
                true
            }
            EngineIoPacket::Close => false,
            EngineIoPacket::Message(SocketIoPacket::Event { name, args, .. }) => {
                let ev = ServerEvent::from_wire(&name, args);
                let _ = self.events_tx.send(RealtimeNotification::Event(ev));
                true
            }
            EngineIoPacket::Message(SocketIoPacket::Ack { ack_id, args }) => {
                if let Some(waiter) = self.pending_acks.lock().remove(&ack_id) {
                    let _ = waiter.send(args);
                }
                true
            }
            EngineIoPacket::Message(SocketIoPacket::Disconnect) => false,
            EngineIoPacket::Message(SocketIoPacket::ConnectError(val)) => {
                tracing::warn!(?val, "Socket.IO connect error");
                false
            }
            _ => true,
        }
    }

    async fn run_connection_loop(self, mut stop_rx: oneshot::Receiver<()>) {
        let mut backoff_ms = 500u64;
        loop {
            if stop_rx.try_recv().is_ok() {
                break;
            }
            self.set_status(RealtimeStatus::Connecting);
            let mode = self.effective_transport_mode();
            let res = match mode {
                RealtimeTransportMode::PollingOnly => self.run_polling_session(&mut stop_rx).await,
                RealtimeTransportMode::WebSocket | RealtimeTransportMode::Auto => {
                    match self.run_websocket_session(&mut stop_rx).await {
                        Ok(()) => Ok(()),
                        Err(err) => {
                            tracing::warn!(%err, "WS realtime failed; retrying via polling-only");
                            self.run_polling_session(&mut stop_rx).await
                        }
                    }
                }
            };
            *self.outbound_tx.write() = None;

            match res {
                Ok(()) => break,
                Err(err) => {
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
        self.set_status(RealtimeStatus::Disconnected);
    }

    /// Mandatory Anti-TSPU Engine.IO v4 HTTP long-polling transport:
    /// ephemeral `Connection: close` requests + `<= 9000 B` `\x1e`-delimited POST batches.
    async fn run_polling_session(&self, stop_rx: &mut oneshot::Receiver<()>) -> CoreResult<()> {
        let origin = self.http.active_origin();
        let cli = self.http.ephemeral_client().clone();
        let token = self.http.bearer_token();

        // 1. Engine.IO Open handshake
        let open_url = format!("{origin}/socket.io/?EIO=4&transport=polling");
        let open_resp = cli
            .get(&open_url)
            .header("Connection", "close")
            .timeout(Duration::from_secs(12))
            .send()
            .await?;
        if !open_resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status: open_resp.status().as_u16(),
                body: open_resp.text().await.unwrap_or_default(),
            });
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

        // 2. Socket.IO namespace Connect (`40{"token":"..."}`)
        let auth_val = token.as_ref().map(|t| json!({ "token": t }));
        let connect_pkt = EngineIoPacket::Message(SocketIoPacket::Connect(auth_val));
        let post_url = format!("{origin}/socket.io/?EIO=4&transport=polling&sid={sid}");
        let post_resp = cli
            .post(&post_url)
            .header("Content-Type", "text/plain;charset=UTF-8")
            .header("Connection", "close")
            .body(connect_pkt.encode())
            .timeout(Duration::from_secs(12))
            .send()
            .await?;
        if !post_resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status: post_resp.status().as_u16(),
                body: post_resp.text().await.unwrap_or_default(),
            });
        }

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundFrame>();
        *self.outbound_tx.write() = Some(out_tx.clone());
        self.set_status(RealtimeStatus::Connected {
            transport: "polling",
            sid: sid.clone(),
        });

        let poll_url = format!("{origin}/socket.io/?EIO=4&transport=polling&sid={sid}");
        let mut alive = true;

        while alive {
            // Drain queued outbound frames and ship in <= 9 KB batches
            let mut to_send = Vec::new();
            while let Ok(frame) = out_rx.try_recv() {
                to_send.push(frame.packet);
            }
            if !to_send.is_empty() {
                for batch in encode_default_polling_batches(&to_send) {
                    let resp = cli
                        .post(&poll_url)
                        .header("Content-Type", "text/plain;charset=UTF-8")
                        .header("Connection", "close")
                        .body(batch)
                        .timeout(Duration::from_secs(12))
                        .send()
                        .await?;
                    if !resp.status().is_success() {
                        return Err(CoreError::HttpStatus {
                            status: resp.status().as_u16(),
                            body: resp.text().await.unwrap_or_default(),
                        });
                    }
                }
            }

            // Long-poll GET concurrently with outbound flush wakeup & stop signal
            let get_fut = cli
                .get(&poll_url)
                .header("Connection", "close")
                .timeout(poll_timeout)
                .send();

            tokio::select! {
                _ = &mut *stop_rx => return Ok(()),
                maybe_out = out_rx.recv() => {
                    if let Some(frame) = maybe_out {
                        let batches = encode_default_polling_batches(&[frame.packet]);
                        for batch in batches {
                            let _ = cli
                                .post(&poll_url)
                                .header("Content-Type", "text/plain;charset=UTF-8")
                                .header("Connection", "close")
                                .body(batch)
                                .timeout(Duration::from_secs(12))
                                .send()
                                .await?;
                        }
                    } else {
                        break;
                    }
                }
                poll_res = get_fut => {
                    let resp = poll_res?;
                    if !resp.status().is_success() {
                        return Err(CoreError::HttpStatus {
                            status: resp.status().as_u16(),
                            body: resp.text().await.unwrap_or_default(),
                        });
                    }
                    let body = resp.text().await?;
                    for pkt in decode_polling_payload(&body)? {
                        if !self.dispatch_incoming_packet(pkt, &out_tx) {
                            alive = false;
                            break;
                        }
                    }
                }
            }
        }

        Err(CoreError::Network(
            "polling session closed by server".into(),
        ))
    }

    /// Direct Engine.IO v4 WebSocket transport with custom `AstraDirectIpCertVerifier` TLS pinning.
    async fn run_websocket_session(&self, stop_rx: &mut oneshot::Receiver<()>) -> CoreResult<()> {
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

        let (mut ws_stream, _) =
            tokio_tungstenite::connect_async_tls_with_config(&ws_url, None, false, Some(connector))
                .await
                .map_err(|e| CoreError::Network(format!("WS connect failed: {e}")))?;

        // Expect Engine.IO Open `0{...}`
        let first_msg = tokio::time::timeout(Duration::from_secs(10), ws_stream.next())
            .await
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
        // Engine.IO v4 heartbeat watchdog: server MUST ping within ping_interval + ping_timeout.
        let heartbeat_timeout = Duration::from_millis(
            (open_info.ping_interval + open_info.ping_timeout + 5_000).clamp(20_000, 70_000),
        );

        // Send Socket.IO Connect `40{"token":"..."}`
        let auth_val = self.http.bearer_token().map(|t| json!({ "token": t }));
        let connect_wire = EngineIoPacket::Message(SocketIoPacket::Connect(auth_val)).encode();
        ws_stream
            .send(WsMessage::Text(connect_wire.into()))
            .await
            .map_err(|e| CoreError::Network(e.to_string()))?;

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundFrame>();
        *self.outbound_tx.write() = Some(out_tx.clone());
        self.set_status(RealtimeStatus::Connected {
            transport: "websocket",
            sid,
        });

        loop {
            let watchdog = tokio::time::sleep(heartbeat_timeout);
            tokio::select! {
                _ = &mut *stop_rx => {
                    let _ = ws_stream.close(None).await;
                    return Ok(());
                }
                _ = watchdog => {
                    tracing::warn!("Engine.IO WS heartbeat timeout exceeded; forcing reconnect");
                    let _ = ws_stream.close(None).await;
                    return Err(CoreError::Network("WS heartbeat timeout".into()));
                }
                maybe_out = out_rx.recv() => {
                    match maybe_out {
                        Some(frame) => {
                            let wire = frame.packet.encode();
                            ws_stream
                                .send(WsMessage::Text(wire.into()))
                                .await
                                .map_err(|e| CoreError::Network(e.to_string()))?;
                        }
                        None => return Ok(()),
                    }
                }
                maybe_in = ws_stream.next() => {
                    match maybe_in {
                        Some(Ok(WsMessage::Text(txt))) => {
                            if let Ok(pkt) = EngineIoPacket::decode(&txt)
                                && !self.dispatch_incoming_packet(pkt, &out_tx)
                            {
                                return Err(CoreError::Network("WS session closed by server".into()));
                            }
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            let _ = ws_stream.send(WsMessage::Pong(p)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None => {
                            return Err(CoreError::Network("WS closed".into()));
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
