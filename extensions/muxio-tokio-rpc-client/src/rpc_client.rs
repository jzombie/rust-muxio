use futures_util::StreamExt;
use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveConfig, KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick,
    ProgressProbe, encode_keepalive_pong,
};
use muxio_core::rpc::RpcDispatcher;
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::RpcServiceEndpoint;
use std::{
    fmt, io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::{
    sync::{Mutex as TokioMutex, mpsc},
    task::{AbortHandle, JoinHandle},
};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message as WsMessage};
use tracing::{self, instrument};

type RpcTransportStateChangeHandler =
    Arc<StdMutex<Option<Box<dyn Fn(RpcTransportState) + Send + Sync>>>>;

pub struct RpcClient {
    dispatcher: Arc<TokioMutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    tx: mpsc::UnboundedSender<WsMessage>,
    state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    task_handles: Vec<JoinHandle<()>>,
    /// Abort handles for the writer and reader tasks. Kept separately
    /// from `task_handles` so `shutdown_async` can terminate the
    /// writer (dropping the sink so the peer sees EOF/FIN promptly)
    /// without aborting whichever task happens to be running it.
    writer_abort: AbortHandle,
    recv_abort: AbortHandle,
    keepalive_config: Option<KeepaliveConfig>,
    keepalive_state: Arc<KeepaliveState>,
}

impl fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcClient")
            .field("is_connected", &self.is_connected.load(Ordering::Relaxed))
            .field(
                "keepalive_ping_outstanding",
                &self.keepalive_state.ping_outstanding(),
            )
            .finish()
    }
}

impl Drop for RpcClient {
    #[instrument(skip(self))]
    fn drop(&mut self) {
        tracing::debug!("Client is being dropped. Aborting tasks and calling shutdown_sync.");
        for handle in &self.task_handles {
            handle.abort();
        }
        self.shutdown_sync();
        tracing::debug!("Client dropped finished.");
    }
}

impl RpcClient {
    #[instrument(skip(self))]
    fn shutdown_sync(&self) {
        tracing::debug!(
            "Entered. Current `is_connected`: {}",
            self.is_connected.load(Ordering::Relaxed)
        );
        if self.is_connected.swap(false, Ordering::SeqCst) {
            tracing::debug!("`is_connected` was true, proceeding with sync shutdown.");
            if let Ok(guard) = self.state_change_handler.lock() {
                if let Some(handler) = guard.as_ref() {
                    tracing::debug!("Calling Disconnected handler (sync path).");
                    handler(RpcTransportState::Disconnected);
                } else {
                    tracing::debug!("No `state_change_handler` set.");
                }
            } else {
                tracing::debug!("Failed to acquire `state_change_handler` lock.");
            }
        } else {
            tracing::debug!("Already disconnected or shutting down.");
        }
        tracing::debug!("Exited.");
    }

    #[instrument(skip(self))]
    async fn shutdown_async(&self) {
        // Terminate the writer task first (idempotent): dropping the
        // sink delivers EOF/FIN to the peer promptly. Without this,
        // `self.tx` keeps the priority write loop — and the socket —
        // open for as long as the application retains this client,
        // e.g. after a framing error or peer Close ended the read
        // stream. The reader task is NOT aborted here: shutdown is
        // often invoked BY the reader task, and aborting it would
        // cancel this very teardown mid-flight.
        self.writer_abort.abort();
        tracing::debug!(
            "Entered. Current is_connected: {}",
            self.is_connected.load(Ordering::Relaxed)
        );
        if self.is_connected.swap(false, Ordering::SeqCst) {
            tracing::debug!("`is_connected` was true, proceeding with async shutdown.");
            if let Ok(guard) = self.state_change_handler.lock() {
                if let Some(handler) = guard.as_ref() {
                    tracing::debug!(
                        "Calling `RpcTransportState::Disconnected` handler (async path)."
                    );
                    handler(RpcTransportState::Disconnected);
                } else {
                    tracing::debug!("No state_change_handler set.");
                }
            } else {
                tracing::debug!("Failed to acquire state_change_handler lock.");
            }
            // Ensure dispatcher lock is acquired to prevent other RPC calls during shutdown
            let mut dispatcher = self.dispatcher.lock().await;
            tracing::debug!("Acquired dispatcher lock.");
            dispatcher.fail_all_pending_requests(FrameDecodeError::ReadAfterCancel);
            tracing::debug!("All pending requests failed.");
        } else {
            tracing::debug!("Already disconnected or shutting down.");
        }
        tracing::debug!("Exited.");
    }

    /// Connects with frame-level keepalive **enabled** by default
    /// (`KeepaliveConfig::default()`: 5s ping / 15s idle). Liveness is
    /// unified under frame keepalive: no protocol-level WebSocket
    /// ping task runs, so protocol pings cannot mask a wedged handler
    /// or a stale progress probe at any configured cadence. Opt out
    /// with `new_with_keepalive_config(host, port, None)`; inbound
    /// frame pings are answered either way.
    #[instrument]
    pub async fn new(host: &str, port: u16) -> Result<Arc<Self>, io::Error> {
        Self::new_with_keepalive_config(host, port, Some(KeepaliveConfig::default())).await
    }

    /// Connects with an opt-in frame keepalive configuration (see
    /// [`KeepaliveConfig`]): pings are sent/answered at frame level and
    /// a silent peer disconnects this client through the usual shutdown
    /// path once `idle_timeout` elapses without any inbound frame.
    #[instrument(skip(keepalive_config))]
    pub async fn new_with_keepalive_config(
        host: &str,
        port: u16,
        keepalive_config: Option<KeepaliveConfig>,
    ) -> Result<Arc<Self>, io::Error> {
        let websocket_url = match host.parse::<IpAddr>() {
            Ok(ip) => format!("ws://{}/ws", SocketAddr::new(ip, port)),
            Err(_) => format!("ws://{host}:{port}/ws"),
        };
        tracing::debug!("Attempting to connect to: {}", websocket_url);

        let (ws_stream, response) = connect_async(&websocket_url).await.map_err(|e| {
            tracing::debug!("Connection failed: {}", e);
            io::Error::new(io::ErrorKind::ConnectionRefused, e)
        })?;
        tracing::debug!(
            "Successfully connected to WebSocket. Response status: {}",
            response.status()
        );

        let (ws_sender, ws_receiver) = ws_stream.split();
        let ws_sender = std::sync::Arc::new(tokio::sync::Mutex::new(ws_sender));
        let (app_tx, control_tx, ws_sender_handle) =
            muxio_rpc_service_caller::write_channel::spawn_priority_write_loop(
                move |msg: WsMessage| {
                    let s = ws_sender.clone();
                    async move {
                        use futures_util::SinkExt;
                        s.lock().await.send(msg).await.map_err(|_| ())
                    }
                },
            );

        let client = Arc::new_cyclic(|weak_client: &Weak<RpcClient>| {
            let state_change_handler: RpcTransportStateChangeHandler =
                Arc::new(StdMutex::new(None));
            let is_connected = Arc::new(AtomicBool::new(true));
            let dispatcher = Arc::new(TokioMutex::new(RpcDispatcher::new()));
            let endpoint = Arc::new(RpcServiceEndpoint::new());
            let keepalive_state = Arc::new(KeepaliveState::new());
            let mut task_handles = Vec::new();

            // Frame-level keepalive filtering lives in this unfold: it is
            // pulled item-by-item by the dispatch loop, so pongs are
            // generated in-loop (a wedged handler stalls the next poll
            // and therefore pong generation), never detached.
            let read_tx = control_tx.clone();
            let state_for_read = keepalive_state.clone();
            let config_for_read = keepalive_config.clone();
            let read_stream = futures_util::stream::unfold(
                (
                    ws_receiver,
                    KeepaliveFrameFilter::new(),
                    state_for_read,
                    config_for_read,
                    read_tx,
                ),
                move |(mut receiver, mut filter, state, config, tx)| async move {
                    loop {
                        let msg_result = receiver.next().await;
                        match msg_result {
                            Some(Ok(WsMessage::Binary(bytes))) => {
                                state.touch();
                                let (data, controls) = match filter.feed(&bytes) {
                                    Ok(result) => result,
                                    Err(error) => {
                                        tracing::warn!(
                                            "RPC WebSocket client: framing error ({error:?}); disconnecting"
                                        );
                                        return None;
                                    }
                                };
                                for control in controls {
                                    match control {
                                        KeepaliveFrame::Ping { seq_id, payload } => {
                                            let should_answer = config
                                                .as_ref()
                                                .map(|c| c.should_answer_ping())
                                                .unwrap_or(true);
                                            if should_answer {
                                                let _ = tx.send(WsMessage::Binary(
                                                    encode_keepalive_pong(seq_id, &payload).into(),
                                                ));
                                            }
                                        }
                                        KeepaliveFrame::Pong { payload } => {
                                            state.on_pong(&payload);
                                        }
                                    }
                                }
                                if data.is_empty() {
                                    continue;
                                }
                                return Some((
                                    bytes::Bytes::from(data),
                                    (receiver, filter, state, config, tx),
                                ));
                            }
                            Some(Ok(WsMessage::Ping(data))) => {
                                // Protocol-level pings are NOT liveness
                                // and must not touch keepalive state,
                                // or a wedged dispatch loop / stale
                                // progress probe on this client would
                                // be masked from the server watchdog.
                                // Answer only while the application is
                                // demonstrably progressing.
                                let should_answer = config
                                    .as_ref()
                                    .map(|c| c.should_answer_ping())
                                    .unwrap_or(true);
                                if should_answer {
                                    let _ = tx.send(WsMessage::Pong(data));
                                }
                                continue;
                            }
                            Some(Ok(WsMessage::Pong(_))) => {
                                continue;
                            }
                            // A Close frame is terminal: end the stream
                            // (driving the usual shutdown path) instead of
                            // polling again — tungstenite may otherwise
                            // pend awaiting TCP EOF from a peer whose
                            // sink half is still held by its handle.
                            Some(Ok(WsMessage::Close(_))) => return None,
                            Some(Ok(_)) => continue,
                            Some(Err(_)) | None => return None,
                        }
                    }
                },
            );
            let weak_for_read = weak_client.clone();
            let emit_tx = app_tx.clone();
            let recv_handle =
                muxio_rpc_service_endpoint::client_read_channel::spawn_client_read_loop(
                    weak_for_read,
                    Box::pin(read_stream),
                    move |bytes: Vec<u8>| {
                        let _ = emit_tx.send(WsMessage::Binary(bytes.into()));
                    },
                );
            let recv_abort = recv_handle.abort_handle();
            task_handles.push(recv_handle);
            let writer_abort = ws_sender_handle.abort_handle();
            task_handles.push(ws_sender_handle);

            if let Some(config) = keepalive_config.clone() {
                let control_for_watchdog = control_tx.clone();
                let weak_for_watchdog = weak_client.clone();
                let state_for_watchdog = keepalive_state.clone();
                let watchdog_handle = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(config.tick_duration());
                    interval.tick().await;
                    loop {
                        interval.tick().await;
                        let Some(client) = weak_for_watchdog.upgrade() else {
                            break;
                        };
                        if !client.is_connected() {
                            break;
                        }
                        match state_for_watchdog.tick(&config) {
                            KeepaliveTick::TimedOut { idle_for } => {
                                tracing::warn!(
                                    "RPC WebSocket client: keepalive idle timeout after {:?} of silence",
                                    idle_for
                                );
                                // Abort reader + writer BEFORE teardown
                                // callbacks/failure run, so no task is
                                // still active against the socket while
                                // `Disconnected` fires. (This watchdog
                                // task's own handle is aborted by the
                                // loop below, after shutdown completes.)
                                client.writer_abort.abort();
                                client.recv_abort.abort();
                                client.shutdown_async().await;
                                for handle in &client.task_handles {
                                    handle.abort();
                                }
                                break;
                            }
                            KeepaliveTick::SendPing(bytes) => {
                                let _ = control_for_watchdog.send(WsMessage::Binary(bytes.into()));
                            }
                            KeepaliveTick::Idle => {}
                        }
                    }
                });
                task_handles.push(watchdog_handle);
            }

            Self {
                dispatcher,
                endpoint,
                tx: app_tx,
                state_change_handler,
                is_connected,
                task_handles,
                writer_abort,
                recv_abort,
                keepalive_config,
                keepalive_state,
            }
        });

        tracing::debug!("Client instance created successfully.");
        Ok(client)
    }

    pub fn get_endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }

    /// The shared application-progress probe from this client's
    /// keepalive configuration, when configured. Stamp it once per
    /// application loop iteration via [`ProgressProbe::mark`].
    pub fn progress(&self) -> Option<ProgressProbe> {
        self.keepalive_config
            .as_ref()
            .and_then(|config| config.progress.clone())
    }

    /// Records application progress now (see [`progress`](Self::progress)).
    pub fn mark_progress(&self) {
        if let Some(probe) = self.progress() {
            probe.mark();
        }
    }

    /// The keepalive configuration this client was constructed with.
    pub fn keepalive_config(&self) -> Option<&KeepaliveConfig> {
        self.keepalive_config.as_ref()
    }
}

#[async_trait::async_trait]
impl muxio_rpc_service_endpoint::client_read_channel::ClientReadTarget for RpcClient {
    fn dispatcher(&self) -> Arc<TokioMutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }
    fn endpoint(&self) -> Arc<muxio_rpc_service_endpoint::RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }
    async fn shutdown(&self) {
        self.shutdown_async().await;
    }

    fn progress_probe(&self) -> Option<ProgressProbe> {
        self.progress()
    }

    fn mark_progress_on_handler_completion(&self) -> bool {
        self.keepalive_config
            .as_ref()
            .is_some_and(|config| config.mark_progress_on_handler_completion)
    }
}

#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcClient {
    fn get_dispatcher(&self) -> Arc<TokioMutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }

    fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::Relaxed)
    }

    #[instrument(skip(self))]
    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        Arc::new({
            let tx = self.tx.clone();
            let is_connected_clone = self.is_connected.clone();
            move |chunk: Vec<u8>| {
                if !is_connected_clone.load(Ordering::Relaxed) {
                    tracing::warn!("Client is disconnected, dropping outgoing RPC data.");
                    return; // Do not send if disconnected
                }

                let chunk_len = chunk.len();
                let send_result = tx.send(WsMessage::Binary(chunk.into()));
                match send_result {
                    Ok(_) => {
                        tracing::debug!("Emitted binary chunk ({} bytes) via mpsc.", chunk_len)
                    }
                    Err(e) => tracing::debug!(
                        "Failed to send binary chunk ({} bytes) via mpsc: {}",
                        chunk_len,
                        e
                    ),
                }
            }
        })
    }

    #[instrument(skip(self, handler))]
    async fn set_state_change_handler(
        &self,
        handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        let mut state_handler = self.state_change_handler.lock().unwrap();
        *state_handler = Some(Box::new(handler));
        tracing::debug!("Handler set.");

        if self.is_connected.load(Ordering::Relaxed) {
            if let Some(h) = state_handler.as_ref() {
                tracing::debug!("Calling Connected handler (initial state).");
                h(RpcTransportState::Connected);
            } else {
                tracing::error!("Handler disappeared after setting?");
            }
        } else {
            tracing::debug!("Client not connected, skipping initial Connected call.");
        }
    }
}
