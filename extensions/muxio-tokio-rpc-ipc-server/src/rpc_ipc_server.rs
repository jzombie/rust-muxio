use bytes::Bytes;
use interprocess::local_socket::{
    GenericNamespaced, ListenerOptions, ToNsName,
    tokio::{Listener, prelude::*},
};
use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick, encode_keepalive_pong,
};

pub use muxio_core::keepalive::{KeepaliveConfig, ProgressProbe};
use muxio_core::rpc::RpcDispatcher;
use muxio_core::utils::IdSpace;
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, mpsc, watch};

/// Warn threshold for the unbounded server write queue (minimal visibility,
/// full backpressure deferred).
#[allow(dead_code)]
const SERVER_WRITE_QUEUE_WARN_THRESHOLD: usize = 1024;

static NEXT_CONN_ID: AtomicUsize = AtomicUsize::new(1);

/// Represents events that occur on the `RpcIpcServer`.
pub enum RpcIpcServerEvent {
    ClientConnected(RpcIpcConnectionContextHandle),
    ClientDisconnected(usize),
}

pub struct RpcIpcConnectionContext {
    pub write_tx: mpsc::UnboundedSender<Vec<u8>>,
    pub conn_id: usize,
    pub is_connected: Arc<AtomicBool>,
    pub dispatcher: Arc<Mutex<RpcDispatcher<'static>>>,
    /// Per-connection keepalive bookkeeping (`last_seen`, outstanding
    /// ping). Updated by the reader loop on any inbound frame and by the
    /// connection-task watchdog tick.
    pub(crate) keepalive_state: Arc<KeepaliveState>,
    /// This connection's keepalive configuration, cloned from the
    /// server's at accept time (`None` only when the application
    /// explicitly opted out). Pings are still answered when disabled
    /// so a keepalive-enabled peer interoperates with an opted-out peer.
    pub(crate) keepalive_config: Option<KeepaliveConfig>,
    /// Server-initiated close signal: `true` tears this connection down
    /// through the same path as EOF (see
    /// [`RpcIpcConnectionContextHandle::close`]).
    pub(crate) close_tx: watch::Sender<bool>,
}

impl RpcIpcConnectionContext {
    /// Creates a connection context with fresh keepalive state and an
    /// unsignalled close channel.
    ///
    /// The keepalive and close fields are crate-private, so downstream
    /// code (applications and their tests) cannot use struct literal
    /// syntax outside this crate; use this constructor to fabricate a
    /// context, for example to drive an application registry without a
    /// live socket.
    pub fn new(
        write_tx: mpsc::UnboundedSender<Vec<u8>>,
        conn_id: usize,
        is_connected: Arc<AtomicBool>,
        dispatcher: Arc<Mutex<RpcDispatcher<'static>>>,
        keepalive_config: Option<KeepaliveConfig>,
    ) -> Self {
        Self {
            write_tx,
            conn_id,
            is_connected,
            dispatcher,
            keepalive_state: Arc::new(KeepaliveState::new()),
            keepalive_config,
            close_tx: watch::channel(false).0,
        }
    }

    /// The shared application-progress probe for this connection, when
    /// the server's keepalive configuration carries one. Stamp it once
    /// per application loop iteration via [`ProgressProbe::mark`].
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

    /// Requests server-initiated teardown of this connection. Equivalent
    /// to [`RpcIpcConnectionContextHandle::close`].
    pub fn close(&self) {
        let _ = self.close_tx.send(true);
    }
}

/// A wrapper around `Arc<RpcIpcConnectionContext>` to satisfy Rust's orphan rule.
#[derive(Clone)]
pub struct RpcIpcConnectionContextHandle(pub Arc<RpcIpcConnectionContext>);

impl RpcIpcConnectionContextHandle {
    /// Server-initiated close: tears the connection down through the
    /// exact same path as EOF — reader/writer aborted, `is_connected()`
    /// flips false, pending requests fail, and exactly one
    /// `ClientDisconnected` is emitted. Idempotent.
    pub fn close(&self) {
        self.0.close();
    }

    /// The shared application-progress probe for this connection, when
    /// configured (see [`RpcIpcConnectionContext::progress`]).
    pub fn progress(&self) -> Option<ProgressProbe> {
        self.0.progress()
    }
}

/// An RPC server that listens for local socket connections and handles RPC calls.
pub struct RpcIpcServer {
    endpoint: Arc<RpcServiceEndpoint<Arc<RpcIpcConnectionContext>>>,
    event_tx: Option<mpsc::UnboundedSender<RpcIpcServerEvent>>,
    keepalive_config: Option<KeepaliveConfig>,
}

impl RpcIpcServer {
    /// Creates a new `RpcIpcServer` with frame keepalive **enabled** by
    /// default (`KeepaliveConfig::default()`: 5s ping / 15s idle), so
    /// connection state is reliable out of the box: a peer that goes
    /// silent without closing its socket is torn down through the usual
    /// disconnect path. Opt out with [`without_keepalive`](Self::without_keepalive)
    /// or `with_keepalive_config(None)`.
    pub fn new(event_tx: Option<mpsc::UnboundedSender<RpcIpcServerEvent>>) -> Self {
        RpcIpcServer {
            endpoint: Arc::new(RpcServiceEndpoint::new()),
            event_tx,
            keepalive_config: Some(KeepaliveConfig::default()),
        }
    }

    /// Builder-style opt-out: disables frame keepalive for accepted
    /// connections (the historical behavior: a silent peer stays
    /// connected indefinitely). Equivalent to
    /// `with_keepalive_config(None)`.
    pub fn without_keepalive(mut self) -> Self {
        self.keepalive_config = None;
        self
    }

    /// Builder-style keepalive configuration, applied to every accepted
    /// connection. Call before `serve`/`serve_with_listener`.
    pub fn with_keepalive_config(mut self, config: Option<KeepaliveConfig>) -> Self {
        self.keepalive_config = config;
        self
    }

    /// Sets the keepalive configuration applied to accepted connections.
    pub fn set_keepalive_config(&mut self, config: Option<KeepaliveConfig>) {
        self.keepalive_config = config;
    }

    /// The keepalive configuration applied to accepted connections.
    pub fn keepalive_config(&self) -> Option<&KeepaliveConfig> {
        self.keepalive_config.as_ref()
    }

    /// Returns an `Arc` clone of the underlying RPC service endpoint.
    pub fn endpoint(&self) -> Arc<RpcServiceEndpoint<Arc<RpcIpcConnectionContext>>> {
        self.endpoint.clone()
    }

    /// Starts the RPC server bound to the given local socket path.
    ///
    /// On Unix, this will create a Unix domain socket at the given path.
    /// On Windows, it will create a named pipe with the given name.
    ///
    /// If a stale socket file exists (e.g., from a previous crash), it will
    /// be automatically overwritten.
    pub async fn serve(self, socket_path: &str) -> Result<(), Box<dyn std::error::Error>> {
        let name = socket_path.to_ns_name::<GenericNamespaced>()?;
        let listener = ListenerOptions::new()
            .name(name)
            .try_overwrite(true)
            .create_tokio()?;
        tracing::info!("RPC-IPC server listening on {:?}", socket_path);
        let server = Arc::new(self);
        server.serve_with_listener(listener).await
    }

    /// Starts the RPC server with a pre-created `LocalSocketListener`.
    pub async fn serve_with_listener(
        self: Arc<Self>,
        listener: Listener,
    ) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            let conn = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("Failed to accept RPC-IPC connection: {:?}", e);
                    continue;
                }
            };
            let server_clone = self.clone();
            tokio::spawn(async move {
                server_clone.handle_connection(conn).await;
            });
        }
    }

    async fn handle_connection(self: Arc<Self>, conn: LocalSocketStream) {
        let (mut read_half, write_half) = tokio::io::split(conn);
        let write_half = std::sync::Arc::new(tokio::sync::Mutex::new(write_half));
        let (tx_mpsc, control_tx, writer_handle) =
            muxio_rpc_service_caller::write_channel::spawn_priority_write_loop(
                move |msg: Vec<u8>| {
                    let w = write_half.clone();
                    async move {
                        use tokio::io::AsyncWriteExt;
                        w.lock().await.write_all(&msg).await.map_err(|_| ())
                    }
                },
            );
        let is_connected = Arc::new(AtomicBool::new(true));
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let peer_label = conn_id;

        let (close_tx, _close_rx) = watch::channel(false);
        let context = Arc::new(RpcIpcConnectionContext {
            write_tx: tx_mpsc.clone(),
            conn_id,
            is_connected: is_connected.clone(),
            dispatcher: Arc::new(Mutex::new(RpcDispatcher::new_with_id_space(
                IdSpace::Server,
            ))),
            keepalive_state: Arc::new(KeepaliveState::new()),
            keepalive_config: self.keepalive_config.clone(),
            close_tx,
        });

        if let Some(tx_event) = &self.event_tx {
            let _ = tx_event.send(RpcIpcServerEvent::ClientConnected(
                RpcIpcConnectionContextHandle(context.clone()),
            ));
        }

        let context_for_reader = context.clone();
        let self_for_reader = self.clone();
        let server_disconnect_error = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let server_disconnect_error_for_reader = server_disconnect_error.clone();
        let control_tx_for_reader = control_tx.clone();
        let reader_handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let mut keepalive_filter = KeepaliveFrameFilter::new();
            loop {
                match read_half.read(&mut buf).await {
                    Ok(0) => {
                        tracing::info!("RPC-IPC client {} disconnected (EOF).", peer_label);
                        if let Ok(mut guard) = server_disconnect_error_for_reader.lock() {
                            *guard = Some("unexpected EOF (client closed)".to_string());
                        }
                        break;
                    }
                    Ok(n) => {
                        // Keepalive at runtime level, answered from THIS
                        // reader/dispatch loop (never a detached task):
                        // a handler wedged in `run_handlers` below stalls
                        // the loop and therefore stalls pongs, which is
                        // exactly what the peer watchdog must observe.
                        // Any inbound chunk counts as liveness.
                        context_for_reader.keepalive_state.touch();
                        let (data_bytes, control_frames) = match keepalive_filter.feed(&buf[..n]) {
                            Ok(result) => result,
                            Err(error) => {
                                tracing::warn!(
                                    "RPC-IPC server: framing error from client {peer_label} ({error:?}); disconnecting"
                                );
                                if let Ok(mut guard) = server_disconnect_error_for_reader.lock() {
                                    *guard = Some(format!("framing error: {error:?}"));
                                }
                                break;
                            }
                        };
                        for control in control_frames {
                            match control {
                                KeepaliveFrame::Ping { seq_id, payload } => {
                                    let should_answer = context_for_reader
                                        .keepalive_config
                                        .as_ref()
                                        .map(|c| c.should_answer_ping())
                                        .unwrap_or(true);
                                    if should_answer {
                                        let _ = control_tx_for_reader
                                            .send(encode_keepalive_pong(seq_id, &payload));
                                    }
                                }
                                KeepaliveFrame::Pong { payload } => {
                                    context_for_reader.keepalive_state.on_pong(&payload);
                                }
                            }
                        }
                        if data_bytes.is_empty() {
                            continue;
                        }
                        let bytes = Bytes::from(data_bytes);
                        let dispatcher_arc = context_for_reader.dispatcher.clone();
                        let endpoint = self_for_reader.endpoint.clone();
                        let ctx = context_for_reader.clone();
                        let tx_clone = tx_mpsc.clone();
                        let on_emit = move |chunk: &[u8]| {
                            let _ = tx_clone.send(chunk.to_vec());
                        };

                        // Decode under the dispatcher lock, run handlers WITHOUT
                        // the lock (avoiding a deadlock when a handler needs the
                        // dispatcher), then send responses under the lock again.
                        let requests = {
                            let mut dispatcher = dispatcher_arc.lock().await;
                            match endpoint
                                .decode_bytes(&mut dispatcher, ctx.clone(), &bytes, on_emit.clone())
                                .await
                            {
                                Ok(reqs) => reqs,
                                Err(err) => {
                                    tracing::error!(
                                        "RPC-IPC server: error processing bytes from {}: {:?}",
                                        peer_label,
                                        err
                                    );
                                    continue;
                                }
                            }
                        };
                        let responses = endpoint.run_handlers(ctx.clone(), requests).await;
                        if !responses.is_empty() {
                            let mut dispatcher = dispatcher_arc.lock().await;
                            let _ = endpoint.send_responses(&mut dispatcher, responses, on_emit);
                        }
                    }
                    Err(e) => {
                        tracing::error!("RPC-IPC server: read error from {}: {:?}", peer_label, e);
                        if let Ok(mut guard) = server_disconnect_error_for_reader.lock() {
                            *guard = Some(e.to_string());
                        }
                        break;
                    }
                }
            }
        });

        let mut writer_handle = writer_handle;
        let mut reader_handle = reader_handle;
        // Set when the select arm below already polled the handle to
        // completion — re-awaiting a completed JoinHandle panics.
        let mut writer_done = false;
        let mut reader_done = false;
        let mut close_rx = context.close_tx.subscribe();
        // Deadline-driven watchdog: reset to the state machine's exact
        // next deadline after every tick (see `RpcServer`).
        let mut tick_sleep = self.keepalive_config.as_ref().map(|config| {
            Box::pin(tokio::time::sleep(
                context.keepalive_state.next_deadline(config),
            ))
        });
        loop {
            tokio::select! {
                res = &mut writer_handle => {
                    writer_done = true;
                    if let Err(e) = res
                        && e.is_panic()
                    {
                        tracing::error!("RPC-IPC server: writer task panicked for client {conn_id}: {e:?}");
                    }
                    break;
                },
                res = &mut reader_handle => {
                    reader_done = true;
                    if let Err(e) = res
                        && e.is_panic()
                    {
                        tracing::error!("RPC-IPC server: reader task panicked for client {conn_id}: {e:?}");
                    }
                    break;
                },
                changed = close_rx.changed() => {
                    if changed.is_ok() && *close_rx.borrow() {
                        tracing::info!("RPC-IPC server: closing client {conn_id} (server-initiated close)");
                        if let Ok(mut guard) = server_disconnect_error.lock() {
                            *guard = Some("server closed connection".to_string());
                        }
                        break;
                    }
                    if changed.is_err() {
                        break;
                    }
                },
                _ = async {
                    match tick_sleep.as_mut() {
                        Some(sleep) => sleep.as_mut().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(config) = &self.keepalive_config {
                        match context.keepalive_state.tick(config) {
                            KeepaliveTick::TimedOut { idle_for } => {
                                tracing::warn!(
                                    "RPC-IPC server: keepalive idle timeout for client {conn_id} after {:?} of silence",
                                    idle_for
                                );
                                if let Ok(mut guard) = server_disconnect_error.lock() {
                                    *guard = Some(format!(
                                        "keepalive idle timeout: no frame from client for {idle_for:?}"
                                    ));
                                }
                                break;
                            }
                            KeepaliveTick::SendPing(bytes) => {
                                let _ = control_tx.send(bytes);
                            }
                            KeepaliveTick::Idle => {}
                        }
                        tick_sleep = Some(Box::pin(tokio::time::sleep(
                            context.keepalive_state.next_deadline(config),
                        )));
                    }
                },
            }
        }
        // Flip disconnected IMMEDIATELY on supervisor exit — before the
        // abort waits below — so new outbound calls stop at once.
        is_connected.store(false, Ordering::SeqCst);

        if !writer_done {
            writer_handle.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), writer_handle).await;
        }
        if !reader_done {
            reader_handle.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), reader_handle).await;
        }

        let err = {
            let guard = server_disconnect_error
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.clone() {
                Some(msg) => FrameDecodeError::Transport(msg),
                None => FrameDecodeError::ReadAfterCancel,
            }
        };
        // Reader/writer are aborted and awaited: no handler can hold the
        // dispatcher now, so acquire it unconditionally. Skipping
        // `fail_all_pending_requests` on a lock timeout would leave
        // pending server-to-client RPC futures hung forever.
        context
            .dispatcher
            .lock()
            .await
            .fail_all_pending_requests(err);
        if let Some(tx_event) = &self.event_tx {
            let _ = tx_event.send(RpcIpcServerEvent::ClientDisconnected(conn_id));
        }
    }
}

#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcIpcConnectionContextHandle {
    fn get_dispatcher(&self) -> Arc<Mutex<RpcDispatcher<'static>>> {
        self.0.dispatcher.clone()
    }

    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        Arc::new({
            let write_tx = self.0.write_tx.clone();
            move |chunk: Vec<u8>| {
                let _ = write_tx.send(chunk);
            }
        })
    }

    fn is_connected(&self) -> bool {
        self.0.is_connected.load(Ordering::SeqCst)
    }

    async fn set_state_change_handler(
        &self,
        _handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        tracing::warn!(
            "set_state_change_handler called on server-side RPC-IPC connection context; this is a no-op."
        );
    }
}
