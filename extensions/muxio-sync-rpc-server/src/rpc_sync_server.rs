use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveConfig, KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick,
    ProgressProbe, encode_keepalive_pong,
};
use muxio_core::rpc::RpcDispatcher;
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use std::{
    collections::VecDeque,
    fmt,
    io::{Read, Write},
    sync::{
        Arc, Condvar, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};
use tokio::sync::Mutex;

type RpcTransportStateChangeHandler =
    Arc<Mutex<Option<Box<dyn Fn(RpcTransportState) + Send + Sync>>>>;

/// A sync RPC server: no async runtime inside.
///
/// Drives one [`RpcServiceEndpoint`] over owned byte halves on std
/// threads: the writer drains the emit queue with blocking writes, the
/// reader feeds inbound bytes through the endpoint until EOF.
/// Callers pass the current process stdin/stdout halves themselves for
/// guests that ARE the server (see [`RpcSyncServer::stdio`]). Teardown
/// is exactly-once via a shared swap token (`SyncTeardown`): whichever
/// of reader EOF, keepalive idle timeout, or server-initiated `close()`
/// (monitor thread) gets there first fires `Disconnected` and fails
/// pending requests. `Drop` performs no teardown of its own: it cannot
/// block (it may run on a runtime thread) and cannot interrupt a
/// generic blocking read, so transports die via peer EOF like the
/// client side does via child-kill.
pub struct RpcSyncServer {
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_tx: WriteQueue,
    state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    disconnected_rx: StdMutex<mpsc::Receiver<()>>,
    keepalive_config: Option<KeepaliveConfig>,
    monitor_signal: MonitorSignal,
}

/// Exactly-once teardown shared by the reader thread (EOF) and the
/// monitor thread (keepalive timeout / server-initiated close). The
/// `is_connected` swap is the token: whichever caller wins it runs the
/// handler notification and pending-request failure; the other no-ops.
#[derive(Clone)]
struct SyncTeardown {
    is_connected: Arc<AtomicBool>,
    disconnect_error: Arc<StdMutex<Option<String>>>,
    state_change_handler: RpcTransportStateChangeHandler,
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    disconnected_tx: Option<mpsc::Sender<()>>,
    write_queue: WriteQueue,
    monitor_signal: MonitorSignal,
}

impl SyncTeardown {
    fn run(&self) {
        if !self.is_connected.swap(false, Ordering::SeqCst) {
            return;
        }
        // Wake the monitor and close the write queue so the writer
        // thread drops the write half promptly (peer sees EOF).
        self.monitor_signal.notify();
        self.write_queue.close();
        // Blocking primitives are safe here: callers are std threads
        // (reader/monitor), never an async runtime thread.
        let guard = self.state_change_handler.blocking_lock();
        if let Some(handler) = guard.as_ref() {
            handler(RpcTransportState::Disconnected);
        }
        drop(guard);
        let err = self
            .disconnect_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .map(FrameDecodeError::Transport)
            .unwrap_or(FrameDecodeError::ReadAfterCancel);
        futures_executor::block_on(self.dispatcher.lock()).fail_all_pending_requests(err);
        if let Some(tx) = &self.disconnected_tx {
            let _ = tx.send(());
        }
    }
}

fn set_disconnect_error(disconnect_error: &Arc<StdMutex<Option<String>>>, message: &str) {
    if let Ok(mut guard) = disconnect_error.lock()
        && guard.is_none()
    {
        *guard = Some(message.to_string());
    }
}

/// Priority write queue shared by every emit path of one connection.
///
/// Two FIFO deques behind one mutex+condvar: control frames
/// (keepalive `Ping`/`Pong`) always drain ahead of bulk data chunks,
/// so a multi-megabyte streaming backlog cannot delay a pong past the
/// peer's idle timeout (the head-of-line deadlock the async
/// transports solve with a biased priority channel). The writer
/// thread blocks in `pop` with zero idle wakeups; `close` (called by
/// exactly-once teardown) discards pending items, wakes the writer,
/// and it exits promptly, dropping the write half so the peer sees
/// EOF instead of a half-open pipe held by a lingering thread.
#[derive(Clone)]
struct WriteQueue {
    inner: Arc<(StdMutex<WriteQueueState>, Condvar)>,
}

struct WriteQueueState {
    control: VecDeque<Vec<u8>>,
    data: VecDeque<Vec<u8>>,
    closed: bool,
}

impl WriteQueue {
    fn new() -> Self {
        Self {
            inner: Arc::new((
                StdMutex::new(WriteQueueState {
                    control: VecDeque::new(),
                    data: VecDeque::new(),
                    closed: false,
                }),
                Condvar::new(),
            )),
        }
    }

    fn push_data(&self, chunk: Vec<u8>) {
        let mut state = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.closed {
            return;
        }
        state.data.push_back(chunk);
        self.inner.1.notify_one();
    }

    fn push_control(&self, chunk: Vec<u8>) {
        let mut state = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.closed {
            return;
        }
        state.control.push_back(chunk);
        self.inner.1.notify_one();
    }

    /// Discards pending items and wakes the writer to exit (dropping
    /// the write half). Idempotent; later pushes are dropped.
    fn close(&self) {
        let mut state = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        state.control.clear();
        state.data.clear();
        self.inner.1.notify_all();
    }

    /// Blocks until an item is available; `None` once closed. Control
    /// items always pop ahead of data items (FIFO within each class).
    fn pop(&self) -> Option<Vec<u8>> {
        let mut state = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            if state.closed {
                return None;
            }
            if let Some(chunk) = state.control.pop_front() {
                return Some(chunk);
            }
            if let Some(chunk) = state.data.pop_front() {
                return Some(chunk);
            }
            state = self
                .inner
                .1
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

/// Server-initiated-close signaling for the monitor thread: `wait`
/// blocks until notified or a timeout elapses, so an idle monitor
/// spends zero wakeups polling — even with keepalive disabled, where
/// it blocks indefinitely until `close()` or teardown notifies.
/// Teardown notifies; `close()` additionally latches the request flag
/// the monitor checks on wake.
#[derive(Clone)]
struct MonitorSignal {
    inner: Arc<(StdMutex<bool>, Condvar)>,
}

impl MonitorSignal {
    fn new() -> Self {
        Self {
            inner: Arc::new((StdMutex::new(false), Condvar::new())),
        }
    }

    /// Latches a close request and wakes the monitor immediately —
    /// close latency no longer depends on the keepalive tick cadence.
    fn request_close(&self) {
        let mut flag = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *flag = true;
        self.inner.1.notify_all();
    }

    fn close_requested(&self) -> bool {
        *self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn notify(&self) {
        let _guard = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.inner.1.notify_all();
    }

    /// Blocks until notified or `timeout` elapses (`None` = until
    /// notified). Spurious wakeups are fine: callers re-check flags
    /// and recompute the remaining wait.
    fn wait(&self, timeout: Option<std::time::Duration>) {
        let guard = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match timeout {
            Some(duration) => {
                let _ = self
                    .inner
                    .1
                    .wait_timeout(guard, duration)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            None => {
                drop(
                    self.inner
                        .1
                        .wait(guard)
                        .unwrap_or_else(|poison| poison.into_inner()),
                );
            }
        }
    }
}

impl fmt::Debug for RpcSyncServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcSyncServer")
            .field("is_connected", &self.is_connected.load(Ordering::Relaxed))
            .finish()
    }
}

impl RpcSyncServer {
    /// Attach to owned pipe halves. No threads start here by design:
    /// inbound bytes arriving before handler registration would route to
    /// "method not found", so the consumer registers handlers on
    /// [`endpoint`](Self::endpoint) first and then calls
    /// [`start`](ServerSetup::start).
    pub fn setup(
        reader: Box<dyn Read + Send + 'static>,
        writer: Box<dyn Write + Send + 'static>,
    ) -> ServerSetup {
        let dispatcher = Arc::new(Mutex::new(RpcDispatcher::new()));
        let endpoint = Arc::new(RpcServiceEndpoint::new());
        let state_change_handler: RpcTransportStateChangeHandler = Arc::new(Mutex::new(None));
        let is_connected = Arc::new(AtomicBool::new(true));
        let disconnect_error = Arc::new(StdMutex::new(None::<String>));
        let write_queue = WriteQueue::new();
        let monitor_signal = MonitorSignal::new();
        let (disconnected_tx, disconnected_rx) = mpsc::channel::<()>();
        ServerSetup {
            reader: Some(reader),
            writer: Some(writer),
            dispatcher,
            endpoint,
            emit_tx: write_queue,
            state_change_handler,
            is_connected,
            disconnect_error,
            disconnected_tx: Some(disconnected_tx),
            disconnected_rx,
            keepalive_config: Some(KeepaliveConfig::default()),
            keepalive_state: Arc::new(KeepaliveState::new()),
            monitor_signal,
        }
    }

    /// Bind the current process stdio: the guest shape, where this
    /// process IS the server and the host parents its stdin/stdout.
    pub fn stdio() -> ServerSetup {
        Self::setup(Box::new(std::io::stdin()), Box::new(std::io::stdout()))
    }
}

/// A server under setup: endpoint and dispatcher ready for handler
/// registration, pipe halves held, no threads running, no bytes routed.
/// Call [`start`](ServerSetup::start) once every handler is registered.
pub struct ServerSetup {
    reader: Option<Box<dyn Read + Send + 'static>>,
    writer: Option<Box<dyn Write + Send + 'static>>,
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_tx: WriteQueue,
    state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    disconnect_error: Arc<StdMutex<Option<String>>>,
    disconnected_tx: Option<mpsc::Sender<()>>,
    disconnected_rx: mpsc::Receiver<()>,
    keepalive_config: Option<KeepaliveConfig>,
    keepalive_state: Arc<KeepaliveState>,
    monitor_signal: MonitorSignal,
}

impl ServerSetup {
    /// The endpoint to register handlers on before starting.
    pub fn endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        Arc::clone(&self.endpoint)
    }

    /// Builder-style keepalive configuration (see [`KeepaliveConfig`]),
    /// applied when pumping starts. Enabled by default
    /// (`KeepaliveConfig::default()`); pass `None` to opt out.
    pub fn with_keepalive_config(mut self, config: Option<KeepaliveConfig>) -> Self {
        self.keepalive_config = config;
        self
    }

    /// Builder-style opt-out: disables keepalive when pumping starts
    /// (a silent peer then stays connected indefinitely, as before).
    /// Equivalent to `with_keepalive_config(None)`.
    pub fn without_keepalive(mut self) -> Self {
        self.keepalive_config = None;
        self
    }

    /// The keepalive configuration that will apply at `start()`.
    pub fn keepalive_config(&self) -> Option<&KeepaliveConfig> {
        self.keepalive_config.as_ref()
    }

    /// Start pump threads and return the live server. Call only after
    /// registering every stream handler: bytes arriving earlier would
    /// route to "method not found".
    pub fn start(mut self) -> Arc<RpcSyncServer> {
        let mut writer = self.writer.take().expect("server halves taken");
        let writer_queue = self.emit_tx.clone();
        std::thread::Builder::new()
            .name("muxio-sync-srv-write".to_string())
            .spawn(move || {
                // Blocks on the queue (zero idle wakeups); teardown
                // (EOF, keepalive timeout, or server-initiated close)
                // closes it, this thread then exits and drops
                // `writer`, delivering a prompt EOF to the peer.
                while let Some(chunk) = writer_queue.pop() {
                    if writer.write_all(&chunk).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .expect("sync server writer thread spawn failed");

        let server = Arc::new(RpcSyncServer {
            dispatcher: Arc::clone(&self.dispatcher),
            endpoint: Arc::clone(&self.endpoint),
            emit_tx: self.emit_tx.clone(),
            state_change_handler: Arc::clone(&self.state_change_handler),
            is_connected: Arc::clone(&self.is_connected),
            disconnected_rx: StdMutex::new(self.disconnected_rx),
            keepalive_config: self.keepalive_config.clone(),
            monitor_signal: self.monitor_signal.clone(),
        });
        let disconnected_tx = self.disconnected_tx.take().expect("server halves taken");
        let teardown = SyncTeardown {
            is_connected: Arc::clone(&self.is_connected),
            disconnect_error: self.disconnect_error.clone(),
            state_change_handler: Arc::clone(&self.state_change_handler),
            dispatcher: Arc::clone(&self.dispatcher),
            disconnected_tx: Some(disconnected_tx),
            write_queue: self.emit_tx.clone(),
            monitor_signal: self.monitor_signal.clone(),
        };
        RpcSyncServer::spawn_monitor(
            teardown.clone(),
            Arc::clone(&self.keepalive_state),
            self.keepalive_config.clone(),
            self.monitor_signal.clone(),
            Arc::clone(&self.disconnect_error),
        );
        RpcSyncServer::spawn_reader(ReaderConfig {
            reader: self.reader.take().expect("server halves taken"),
            dispatcher: self.dispatcher,
            endpoint: self.endpoint,
            emit_tx: self.emit_tx,
            teardown,
            keepalive_state: self.keepalive_state,
            keepalive_config: self.keepalive_config,
        });
        server
    }
}

/// Reader thread inputs, bundled so `spawn_reader` stays under the
/// argument-count lint as the pump gains disconnect plumbing.
struct ReaderConfig {
    reader: Box<dyn Read + Send + 'static>,
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_tx: WriteQueue,
    teardown: SyncTeardown,
    keepalive_state: Arc<KeepaliveState>,
    keepalive_config: Option<KeepaliveConfig>,
}

impl RpcSyncServer {
    /// Block until the reader thread observes EOF. Used by hosts that own
    /// the server lifetime explicitly; guests call this after `start()`
    /// to serve until the host disconnects.
    pub fn join_reader(&self) {
        if let Ok(rx) = self.disconnected_rx.lock() {
            let _ = rx.recv();
        }
    }

    pub fn endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::Relaxed)
    }

    /// The shared application-progress probe, when configured.
    pub fn progress(&self) -> Option<ProgressProbe> {
        self.keepalive_config
            .as_ref()
            .and_then(|config| config.progress.clone())
    }

    /// The keepalive configuration this server started with.
    pub fn keepalive_config(&self) -> Option<&KeepaliveConfig> {
        self.keepalive_config.as_ref()
    }

    /// Server-initiated close: the monitor thread tears the connection
    /// down through the same exactly-once path as EOF (handler fires,
    /// pending requests fail, `join_reader` unblocks). Idempotent; safe
    /// to call from any thread including an async runtime thread (it
    /// latches a flag and wakes the monitor — whose thread does the
    /// blocking work — so close latency is immediate, not tick-bound).
    pub fn close(&self) {
        self.monitor_signal.request_close();
    }

    /// Monitor thread: drives server-initiated close checks and, when a
    /// keepalive config is present, the ping/watchdog tick. A generic
    /// blocking `Read` cannot be interrupted, so close/timeout teardown
    /// happens here rather than in the reader thread; the shared
    /// [`SyncTeardown`] swap token keeps it exactly-once against EOF.
    ///
    /// The thread blocks on the monitor signal (zero idle wakeups):
    /// it wakes when `close()` latches a request, when teardown
    /// notifies, or when the next keepalive tick falls due — and
    /// blocks indefinitely in that wait when keepalive is disabled.
    fn spawn_monitor(
        teardown: SyncTeardown,
        keepalive_state: Arc<KeepaliveState>,
        keepalive_config: Option<KeepaliveConfig>,
        monitor_signal: MonitorSignal,
        disconnect_error: Arc<StdMutex<Option<String>>>,
    ) {
        let tick_interval = keepalive_config
            .as_ref()
            .map(|config| config.tick_duration());
        std::thread::Builder::new()
            .name("muxio-sync-srv-keepalive".to_string())
            .spawn(move || {
                let mut next_tick = tick_interval.map(|d| std::time::Instant::now() + d);
                loop {
                    if !teardown.is_connected.load(Ordering::Relaxed) {
                        break;
                    }
                    if monitor_signal.close_requested() {
                        set_disconnect_error(&disconnect_error, "server closed connection");
                        teardown.run();
                        break;
                    }
                    let wait = next_tick
                        .map(|due| due.saturating_duration_since(std::time::Instant::now()));
                    monitor_signal.wait(wait);
                    let tick_due =
                        next_tick.is_some_and(|due| std::time::Instant::now() >= due);
                    if tick_due {
                        next_tick = tick_interval.map(|d| std::time::Instant::now() + d);
                    }
                    if tick_due
                        && let Some(config) = &keepalive_config
                    {
                        match keepalive_state.tick(config) {
                            KeepaliveTick::TimedOut { idle_for } => {
                                set_disconnect_error(
                                    &disconnect_error,
                                    &format!(
                                        "keepalive idle timeout: no frame from peer for {idle_for:?}"
                                    ),
                                );
                                teardown.run();
                                break;
                            }
                            KeepaliveTick::SendPing(bytes) => {
                                teardown.write_queue.push_control(bytes);
                            }
                            KeepaliveTick::Idle => {}
                        }
                    }
                }
            })
            .expect("sync server monitor thread spawn failed");
    }

    fn spawn_reader(config: ReaderConfig) {
        let ReaderConfig {
            mut reader,
            dispatcher,
            endpoint,
            emit_tx,
            teardown,
            keepalive_state,
            keepalive_config,
        } = config;
        let disconnect_error = teardown.disconnect_error.clone();
        std::thread::Builder::new()
            .name("muxio-sync-srv-read".to_string())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                let mut keepalive_filter = KeepaliveFrameFilter::new();
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            set_disconnect_error(
                                &disconnect_error,
                                "unexpected EOF (transport closed)",
                            );
                            break;
                        }
                        Ok(n) => {
                            // Keepalive answered here in the reader
                            // thread: a wedged handler stalls this loop
                            // (in `run_handlers` below) and therefore
                            // stalls pongs. Blocking primitives are safe
                            // (plain std thread, never an async context).
                            keepalive_state.touch();
                            let (data, controls) = match keepalive_filter.feed(&buf[..n]) {
                                Ok(result) => result,
                                Err(error) => {
                                    set_disconnect_error(
                                        &disconnect_error,
                                        &format!("framing error: {error:?}"),
                                    );
                                    break;
                                }
                            };
                            if !data.is_empty() {
                                keepalive_state.note_data_frame();
                            }
                            for control in controls {
                                match control {
                                    KeepaliveFrame::Ping { seq_id, payload } => {
                                        let should_answer = keepalive_config
                                            .as_ref()
                                            .map(|c| c.should_answer_ping())
                                            .unwrap_or(true);
                                        if should_answer {
                                            emit_tx.push_control(encode_keepalive_pong(
                                                seq_id, &payload,
                                            ));
                                        }
                                    }
                                    KeepaliveFrame::Pong { payload } => {
                                        keepalive_state.on_pong(&payload);
                                    }
                                }
                            }
                            if data.is_empty() {
                                continue;
                            }
                            let emit_tx_clone = emit_tx.clone();
                            let on_emit = move |chunk: &[u8]| {
                                emit_tx_clone.push_data(chunk.to_vec());
                            };
                            // Three-stage dispatch: decode under the
                            // lock, run handlers WITHOUT it (a wedged
                            // handler must not deadlock the monitor's
                            // teardown), send under the lock again.
                            let requests = {
                                let mut dispatcher_guard =
                                    futures_executor::block_on(dispatcher.lock());
                                futures_executor::block_on(endpoint.decode_bytes(
                                    &mut dispatcher_guard,
                                    (),
                                    &data,
                                    on_emit.clone(),
                                ))
                                .unwrap_or_default()
                            };
                            let responses =
                                futures_executor::block_on(endpoint.run_handlers((), requests));
                            if keepalive_config
                                .as_ref()
                                .is_some_and(|c| c.mark_progress_on_handler_completion)
                                && let Some(probe) =
                                    keepalive_config.as_ref().and_then(|c| c.progress.clone())
                            {
                                probe.mark();
                            }
                            if !responses.is_empty() {
                                let mut dispatcher_guard =
                                    futures_executor::block_on(dispatcher.lock());
                                let _ = endpoint.send_responses(
                                    &mut dispatcher_guard,
                                    responses,
                                    on_emit,
                                );
                            }
                        }
                        Err(_) => {
                            break;
                        }
                    }
                }
                teardown.run();
            })
            .expect("sync server reader thread spawn failed");
    }
}
#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcSyncServer {
    fn get_dispatcher(&self) -> Arc<tokio::sync::Mutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }

    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        Arc::new({
            let queue = self.emit_tx.clone();
            move |chunk: Vec<u8>| {
                queue.push_data(chunk);
            }
        })
    }

    fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::Relaxed)
    }

    async fn set_state_change_handler(
        &self,
        handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        let mut state_handler = self.state_change_handler.lock().await;
        *state_handler = Some(Box::new(handler));
        if self.is_connected.load(Ordering::Relaxed) {
            if let Some(h) = state_handler.as_ref() {
                h(RpcTransportState::Connected);
            }
        } else if let Some(h) = state_handler.as_ref() {
            // Late registration on a dead transport reports the terminal
            // state immediately; otherwise the observer would wait for an
            // EOF that already happened.
            h(RpcTransportState::Disconnected);
        }
    }
}

/// Server-side caller handle for server-initiated calls over an established
/// sync connection. Wraps the shared server (its dispatcher routes
/// responses, its emit half carries requests) so fixture `connect_s2c`
/// shapes match the other transports.
#[derive(Clone)]
pub struct RpcSyncServerHandle(pub Arc<RpcSyncServer>);

impl RpcSyncServerHandle {
    /// Server-initiated close (see [`RpcSyncServer::close`]).
    pub fn close(&self) {
        self.0.close();
    }

    /// The shared application-progress probe, when configured.
    pub fn progress(&self) -> Option<ProgressProbe> {
        self.0.progress()
    }
}

#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcSyncServerHandle {
    fn get_dispatcher(&self) -> Arc<tokio::sync::Mutex<RpcDispatcher<'static>>> {
        self.0.get_dispatcher()
    }

    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        self.0.get_emit_fn()
    }

    fn is_connected(&self) -> bool {
        self.0.is_connected()
    }

    async fn set_state_change_handler(
        &self,
        handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        self.0.set_state_change_handler(handler).await;
    }
}
