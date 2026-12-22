//! Note: This `RpcServer` is a reference implementation and does not include
//! authentication or authorization mechanisms. It is best suited for trusted,
//! internal network communication or as a foundational example. Any struct that
//! utilizes an [`RpcServiceEndpoint`] can function as a "server" for handling
//! RPC requests; this implementation demonstrates one way to do so over WebSockets
//! using the Axum web framework.

use axum::{
    Router,
    extract::ConnectInfo,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    response::IntoResponse,
    routing::get,
};
use bytes::Bytes;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick, encode_keepalive_pong,
};
use muxio_core::rpc::RpcDispatcher;
use muxio_core::utils::IdSpace;
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::{
    net::{TcpListener, ToSocketAddrs},
    sync::{Mutex, mpsc, watch},
    time::timeout,
};

pub use muxio_core::keepalive::{KeepaliveConfig, ProgressProbe};

/// Represents events that occur on the `RpcServer`.
pub enum RpcServerEvent {
    ClientConnected(ConnectionContextHandle),
    ClientDisconnected(SocketAddr),
}

pub struct ConnectionContext {
    pub(crate) sender: WsSenderContext,
    pub addr: SocketAddr,
    pub mpsc_tx: mpsc::UnboundedSender<Message>,
    pub is_connected: Arc<AtomicBool>,
    // Each connection gets its own dispatcher for making server-to-client calls.
    pub dispatcher: Arc<Mutex<RpcDispatcher<'static>>>,
    /// Per-connection keepalive bookkeeping (`last_seen`, outstanding
    /// ping), shared by the reader task and the supervisor watchdog.
    pub(crate) keepalive_state: Arc<KeepaliveState>,
    /// This connection's keepalive configuration (`None` only when the
    /// application explicitly opted out).
    pub(crate) keepalive_config: Option<KeepaliveConfig>,
    /// Server-initiated close signal (see [`ConnectionContextHandle::close`]).
    pub(crate) close_tx: watch::Sender<bool>,
}

impl ConnectionContext {
    /// The shared application-progress probe for this connection, when
    /// the server's keepalive configuration carries one.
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

    /// Requests server-initiated teardown of this connection.
    pub fn close(&self) {
        let _ = self.close_tx.send(true);
    }
}

/// A wrapper around `Arc<ConnectionContext>` to satisfy Rust's orphan rule.
/// This local newtype allows us to implement the foreign `RpcServiceCallerInterface` trait.
#[derive(Clone)]
pub struct ConnectionContextHandle(pub Arc<ConnectionContext>);

impl ConnectionContextHandle {
    /// Server-initiated close: queues a WebSocket `Close`, tears the
    /// connection down through the usual disconnect path (pending
    /// requests fail, exactly one `ClientDisconnected` fires).
    /// Idempotent.
    pub fn close(&self) {
        self.0.close();
    }

    /// The shared application-progress probe for this connection, when
    /// configured (see [`ConnectionContext::progress`]).
    pub fn progress(&self) -> Option<ProgressProbe> {
        self.0.progress()
    }
}

/// A type alias for the WebSocket sender part, wrapped for shared access.
/// The `Option` lets supervisor teardown drop the sink (closing the
/// underlying TCP) even while an application still holds the connection
/// context handle.
type WsSenderContext = Arc<Mutex<Option<SplitSink<WebSocket, Message>>>>;

/// An RPC server that listens for WebSocket connections and handles RPC calls.
pub struct RpcServer {
    endpoint: Arc<RpcServiceEndpoint<Arc<ConnectionContext>>>,
    event_tx: Option<mpsc::UnboundedSender<RpcServerEvent>>,
    keepalive_config: Option<KeepaliveConfig>,
}

impl RpcServer {
    /// Creates a new `RpcServer` with frame-level keepalive **enabled**
    /// by default (`KeepaliveConfig::default()`: 5s ping / 15s idle).
    /// Liveness is unified under frame keepalive: there is no separate
    /// protocol-level WebSocket heartbeat, so detection works at any
    /// configured cadence and a wedged handler or stale progress probe
    /// on either side is observed. Opt out with
    /// [`without_keepalive`](Self::without_keepalive) or
    /// `with_keepalive_config(None)`.
    ///
    /// The optional `event_tx` channel sender can be used to receive
    /// notifications about server events, such as client connections
    /// and disconnections.
    pub fn new(event_tx: Option<mpsc::UnboundedSender<RpcServerEvent>>) -> Self {
        RpcServer {
            endpoint: Arc::new(RpcServiceEndpoint::new()),
            event_tx,
            keepalive_config: Some(KeepaliveConfig::default()),
        }
    }

    /// Builder-style opt-out: disables keepalive for accepted
    /// connections entirely — silent peers then stay connected until
    /// the transport itself closes. Equivalent to
    /// `with_keepalive_config(None)`.
    pub fn without_keepalive(mut self) -> Self {
        self.keepalive_config = None;
        self
    }

    /// Builder-style frame keepalive configuration applied to every
    /// accepted connection. Call before serving.
    pub fn with_keepalive_config(mut self, config: Option<KeepaliveConfig>) -> Self {
        self.keepalive_config = config;
        self
    }

    /// Sets the frame keepalive configuration for accepted connections.
    pub fn set_keepalive_config(&mut self, config: Option<KeepaliveConfig>) {
        self.keepalive_config = config;
    }

    /// The frame keepalive configuration applied to accepted connections.
    pub fn keepalive_config(&self) -> Option<&KeepaliveConfig> {
        self.keepalive_config.as_ref()
    }

    /// Returns an `Arc` clone of the underlying RPC service endpoint.
    pub fn endpoint(&self) -> Arc<RpcServiceEndpoint<Arc<ConnectionContext>>> {
        self.endpoint.clone()
    }

    /// Binds to an address and starts the RPC server.
    pub async fn serve<A: ToSocketAddrs>(self, addr: A) -> Result<SocketAddr, axum::BoxError> {
        let listener = TcpListener::bind(addr).await?;
        let server = Arc::new(self);
        server.serve_with_listener(listener).await
    }

    /// Starts the RPC server on a specific host and port.
    pub async fn serve_on(self, host: &str, port: u16) -> Result<SocketAddr, axum::BoxError> {
        let addr = format!("{host}:{port}");
        self.serve(addr).await
    }

    /// Starts the RPC server with a pre-bound `TcpListener`.
    pub async fn serve_with_listener(
        self: Arc<Self>,
        listener: TcpListener,
    ) -> Result<SocketAddr, axum::BoxError> {
        let address = listener.local_addr()?;
        let app = Router::new().route(
            "/ws",
            get({
                let server = self.clone();
                move |ws, conn| Self::ws_handler(ws, conn, server)
            }),
        );
        tracing::info!("Server running on {:?}", address);
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await?;
        Ok(address)
    }

    /// Manages a new, established WebSocket connection.
    async fn ws_handler(
        ws: WebSocketUpgrade,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        server: Arc<RpcServer>,
    ) -> impl IntoResponse {
        // TODO: Implement custom authentication hook.
        //
        // 1. Define an `AuthHook` trait:
        //    #[async_trait]
        //    pub trait AuthHook: Send + Sync {
        //        async fn authenticate(&self, req: &axum::http::Request<()>) -> Result<(), axum::http::StatusCode>;
        //    }
        //
        // 2. Add `auth_hook: Option<Arc<dyn AuthHook>>` to the `RpcServer` struct.
        //
        // 3. Before upgrading the connection, check the hook:
        //    if let Some(hook) = &server.auth_hook {
        //        // This requires capturing the original request, which can be done
        //        // by modifying the handler signature to include `axum::http::Request`.
        //        if let Err(status_code) = hook.authenticate(&original_request).await {
        //            return (status_code, status_code.to_string()).into_response();
        //        }
        //    }

        tracing::info!("Client connected: {}", addr);
        ws.on_upgrade(move |socket| server.handle_socket(socket, addr))
    }

    async fn handle_socket(self: Arc<Self>, socket: WebSocket, addr: SocketAddr) {
        let (sender_ws, receiver_ws) = socket.split();

        let sender_arc = Arc::new(Mutex::new(Some(sender_ws)));
        let (tx_mpsc, control_tx, sender_handle) =
            muxio_rpc_service_caller::write_channel::spawn_priority_write_loop({
                let s = sender_arc.clone();
                move |msg: Message| {
                    let s = s.clone();
                    async move {
                        let mut guard = s.lock().await;
                        match guard.as_mut() {
                            Some(sink) => sink.send(msg).await.map_err(|_| ()),
                            None => Err(()),
                        }
                    }
                }
            });

        let is_connected_atomic = Arc::new(AtomicBool::new(true));
        let (close_tx, _close_rx) = watch::channel(false);

        let context = Arc::new(ConnectionContext {
            sender: sender_arc,
            mpsc_tx: tx_mpsc.clone(),
            is_connected: is_connected_atomic.clone(),
            addr,
            dispatcher: Arc::new(Mutex::new(RpcDispatcher::new_with_id_space(
                IdSpace::Server,
            ))),
            keepalive_state: Arc::new(KeepaliveState::new()),
            keepalive_config: self.keepalive_config.clone(),
            close_tx,
        });

        if let Some(tx_event) = &self.event_tx {
            let _ = tx_event.send(RpcServerEvent::ClientConnected(ConnectionContextHandle(
                context.clone(),
            )));
        }

        let reader_handle = tokio::spawn(Self::reader_task(
            self.endpoint.clone(),
            context.clone(),
            receiver_ws,
            tx_mpsc.clone(),
            control_tx.clone(),
            addr,
        ));
        let event_tx_clone = self.event_tx.clone();
        tokio::spawn(Self::supervise_connection(
            context,
            sender_handle,
            reader_handle,
            tx_mpsc,
            control_tx,
            addr,
            event_tx_clone,
            is_connected_atomic,
        ));
    }

    /// Reader task: frame-level keepalive filtering. Pure-ping chunks
    /// never reach the endpoint; handlers run outside the dispatcher
    /// lock (three-stage decode / run / send, as in the IPC server) so
    /// the supervisor watchdog can fail pending requests even while a
    /// handler is wedged — aborting this task drops the wedged handler
    /// future. Protocol-level WebSocket Ping/Pong frames are NOT
    /// liveness signals: they never touch keepalive state, so they
    /// cannot mask a wedged peer or a stale progress probe at any
    /// configured cadence.
    async fn reader_task(
        endpoint: Arc<RpcServiceEndpoint<Arc<ConnectionContext>>>,
        context: Arc<ConnectionContext>,
        mut receiver: SplitStream<WebSocket>,
        tx: mpsc::UnboundedSender<Message>,
        control_tx: mpsc::UnboundedSender<Message>,
        addr: SocketAddr,
    ) {
        let mut keepalive_filter = KeepaliveFrameFilter::new();

        loop {
            match receiver.next().await {
                None | Some(Err(_)) => {
                    tracing::info!("Client {} disconnected.", addr);
                    break;
                }
                Some(Ok(msg)) => match msg {
                    Message::Binary(bytes) => {
                        context.keepalive_state.touch();
                        let (data_bytes, control_frames) = match keepalive_filter.feed(&bytes) {
                            Ok(result) => result,
                            Err(error) => {
                                tracing::warn!(
                                    "Client {} framing error ({error:?}); closing connection.",
                                    addr
                                );
                                break;
                            }
                        };
                        if !data_bytes.is_empty() {
                            context.keepalive_state.note_data_frame();
                        }
                        for control in control_frames {
                            match control {
                                KeepaliveFrame::Ping { seq_id, payload } => {
                                    let should_answer = context
                                        .keepalive_config
                                        .as_ref()
                                        .map(|c| c.should_answer_ping())
                                        .unwrap_or(true);
                                    if should_answer {
                                        let _ = control_tx.send(Message::Binary(
                                            encode_keepalive_pong(seq_id, &payload).into(),
                                        ));
                                    }
                                }
                                KeepaliveFrame::Pong { payload } => {
                                    context.keepalive_state.on_pong(&payload);
                                }
                            }
                        }
                        if data_bytes.is_empty() {
                            continue;
                        }
                        let bytes = Bytes::from(data_bytes);
                        let tx_clone = tx.clone();
                        let on_emit = move |chunk: &[u8]| {
                            let _ = tx_clone.send(Message::Binary(Bytes::copy_from_slice(chunk)));
                        };
                        let requests = {
                            let mut dispatcher = context.dispatcher.lock().await;
                            match endpoint
                                .decode_bytes(
                                    &mut dispatcher,
                                    context.clone(),
                                    &bytes,
                                    on_emit.clone(),
                                )
                                .await
                            {
                                Ok(requests) => requests,
                                Err(err) => {
                                    tracing::error!(
                                        "Server reader_task: Error processing bytes from {}. Handler returned: {:?}",
                                        addr,
                                        err
                                    );
                                    continue;
                                }
                            }
                        };
                        let responses = endpoint.run_handlers(context.clone(), requests).await;
                        if context
                            .keepalive_config
                            .as_ref()
                            .is_some_and(|c| c.mark_progress_on_handler_completion)
                        {
                            context.mark_progress();
                        }
                        if !responses.is_empty() {
                            let mut dispatcher = context.dispatcher.lock().await;
                            let _ = endpoint.send_responses(&mut dispatcher, responses, on_emit);
                        }
                    }
                    Message::Pong(_) => {
                        tracing::trace!("Received protocol pong from {}", addr);
                    }
                    Message::Ping(_) => {
                        // Protocol pings get no liveness credit (the
                        // WebSocket layer still auto-queues a pong).
                        tracing::trace!("Received protocol ping from {}", addr);
                    }
                    Message::Close(_) => {
                        tracing::info!("Client {} initiated close.", addr);
                        break;
                    }
                    _ => {}
                },
            }
        }
    }

    /// Supervisor task: owns the frame keepalive watchdog and the
    /// server-initiated close signal alongside reader/writer completion.
    /// Any exit runs the single teardown path below (status flip, fail
    /// pending, `ClientDisconnected` exactly once).
    ///
    /// Teardown never waits on the writer: the writer may be wedged in
    /// `sink.send().await` holding the sender lock against a peer that
    /// stopped draining its socket (backpressure). Locking the sender
    /// before aborting would deadlock every observable disconnect
    /// effect. Instead, tasks are aborted (bounded await) first; only
    /// an explicit server-initiated close attempts a graceful sink
    /// close, and always under a short timeout.
    #[allow(clippy::too_many_arguments)]
    async fn supervise_connection(
        context: Arc<ConnectionContext>,
        mut sender_handle: tokio::task::JoinHandle<()>,
        mut reader_handle: tokio::task::JoinHandle<()>,
        _tx: mpsc::UnboundedSender<Message>,
        control_tx: mpsc::UnboundedSender<Message>,
        addr: SocketAddr,
        event_tx: Option<mpsc::UnboundedSender<RpcServerEvent>>,
        is_connected_atomic: Arc<AtomicBool>,
    ) {
        #[derive(PartialEq)]
        enum ExitReason {
            ExplicitClose,
            Other,
        }
        let mut exit_reason = ExitReason::Other;
        // Set when the select arm below already polled the handle to
        // completion — re-awaiting a completed JoinHandle panics.
        let mut sender_done = false;
        let mut reader_done = false;
        let mut close_rx = context.close_tx.subscribe();
        let mut tick_interval = context
            .keepalive_config
            .as_ref()
            .map(|config| tokio::time::interval(config.tick_duration()));
        if let Some(interval) = tick_interval.as_mut() {
            interval.tick().await;
        }

        loop {
            tokio::select! {
                res = &mut sender_handle => {
                    sender_done = true;
                    if let Err(e) = res
                        && e.is_panic()
                    {
                        tracing::error!("Server supervisor: sender task panicked for {}: {e:?}", addr);
                    }
                    break;
                }
                res = &mut reader_handle => {
                    reader_done = true;
                    if let Err(e) = res
                        && e.is_panic()
                    {
                        tracing::error!("Server supervisor: reader task panicked for {}: {e:?}", addr);
                    }
                    break;
                }
                changed = close_rx.changed() => {
                    if changed.is_ok() && *close_rx.borrow() {
                        tracing::info!("Server supervisor: closing {} (server-initiated close)", addr);
                        let _ = control_tx.send(Message::Close(None));
                        exit_reason = ExitReason::ExplicitClose;
                        break;
                    }
                    if changed.is_err() {
                        break;
                    }
                }
                _ = async {
                    match tick_interval.as_mut() {
                        Some(interval) => interval.tick().await,
                        None => std::future::pending::<tokio::time::Instant>().await,
                    }
                } => {
                    if let Some(config) = &context.keepalive_config {
                        match context.keepalive_state.tick(config) {
                            KeepaliveTick::TimedOut { idle_for } => {
                                tracing::warn!(
                                    "Client {} keepalive idle timeout after {:?} of silence. Closing connection.",
                                    addr,
                                    idle_for
                                );
                                break;
                            }
                            KeepaliveTick::SendPing(bytes) => {
                                let _ = control_tx.send(Message::Binary(bytes.into()));
                            }
                            KeepaliveTick::Idle => {}
                        }
                    }
                }
            }
        }

        // Explicit close only: opportunistically flush a Close frame by
        // closing the sink — bounded, and only when the sender lock is
        // immediately available (no writer wedged in `send`).
        if exit_reason == ExitReason::ExplicitClose {
            let graceful = timeout(Duration::from_millis(250), async {
                let mut sender = context.sender.lock().await;
                if let Some(mut sink) = sender.take() {
                    let _ = timeout(Duration::from_millis(250), sink.close()).await;
                    drop(sink);
                }
            })
            .await;
            if graceful.is_err() {
                tracing::warn!(
                    "Server supervisor: graceful sink close for {} timed out; \
                     aborting tasks instead",
                    addr
                );
            }
        }
        // Abort BEFORE touching the sender lock or dispatcher:
        // aborting cancels a writer wedged in `sink.send().await`
        // (releasing the sender lock) and a reader wedged in a handler.
        if !sender_done {
            sender_handle.abort();
            let _ = timeout(Duration::from_millis(250), sender_handle).await;
        }
        if !reader_done {
            reader_handle.abort();
            let _ = timeout(Duration::from_millis(250), reader_handle).await;
        }
        // Now the sink can be dropped without waiting on a wedged
        // writer, so the socket closes promptly even while an
        // application-held context keeps `sender_arc` alive.
        if let Ok(mut sender) = timeout(Duration::from_millis(250), context.sender.lock()).await
            && let Some(sink) = sender.take()
        {
            drop(sink);
        }

        // Execution reaches here when the connection is considered disconnected.
        is_connected_atomic.store(false, Ordering::SeqCst);
        tracing::debug!("Client {} connection status set to Disconnected.", addr);

        match timeout(Duration::from_secs(1), context.dispatcher.lock()).await {
            Ok(mut dispatcher_guard) => {
                dispatcher_guard.fail_all_pending_requests(FrameDecodeError::ReadAfterCancel);
                tracing::debug!("Dispatcher for {} failed all pending requests.", addr);
            }
            Err(_) => {
                tracing::warn!(
                    "Server supervisor: dispatcher lock for {} unavailable during teardown; \
                     pending requests may remain unresolved",
                    addr
                );
            }
        }

        if let Some(tx_event) = event_tx {
            let _ = tx_event.send(RpcServerEvent::ClientDisconnected(addr));
        }
    }
}

/// Implements the `RpcServiceCallerInterface` to enable server-initiated RPC calls.
///
/// This implementation allows the server to act as a "client" by using a specific
/// connection handle (`ConnectionContextHandle`) to send new, unsolicited RPC requests
/// to that connected client. This is distinct from simply replying to a client's
/// initial request and is the foundation for fully bidirectional communication,
/// such as server-push notifications or commands.
#[async_trait::async_trait]
impl RpcServiceCallerInterface for ConnectionContextHandle {
    fn get_dispatcher(&self) -> Arc<Mutex<RpcDispatcher<'static>>> {
        // Return the dispatcher associated with this specific connection.
        self.0.dispatcher.clone()
    }

    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        Arc::new({
            let mpsc_tx = self.0.mpsc_tx.clone(); // <--- CLONE THE MPSC SENDER

            // This closure will be called by the RpcDispatcher/RpcServiceCallerInterface.
            // It must be synchronous (not `async move` returning a Future)
            // and should not block.
            move |chunk: Vec<u8>| {
                // This now sends the message to the internal MPSC channel, which is non-blocking.
                // The actual async WebSocket send happens in the separate sender_task.
                let _ = mpsc_tx.send(Message::Binary(chunk.into()));
                // Ignoring the error if the receiver is dropped is acceptable for a "fire and forget"
                // emit_fn, as the sender_task will handle the actual WebSocket error.
            }
        })
    }

    fn is_connected(&self) -> bool {
        self.0.is_connected.load(Ordering::SeqCst) // Load from the AtomicBool
    }

    /// This is a client-side concept, so it's a no-op on the server.
    /// The server manages the connection state directly.
    async fn set_state_change_handler(
        &self,
        _handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        // It doesn't make sense for the server to set a state change handler
        // on a connection it owns, so we do nothing.
        tracing::warn!(
            "set_state_change_handler called on server-side connection context; this is a no-op."
        );
    }
}
