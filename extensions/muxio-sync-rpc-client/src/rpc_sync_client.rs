use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveConfig, KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick,
    ProgressProbe, encode_keepalive_pong,
};
use muxio_core::rpc::RpcDispatcher;
use muxio_rpc_service_caller::sync_transport::{MonitorSignal, WriteQueue};
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use std::{
    fmt,
    io::{Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Mutex;
use tracing::{self, instrument};

type RpcTransportStateChangeHandler =
    Arc<Mutex<Option<Box<dyn Fn(RpcTransportState) + Send + Sync>>>>;

/// A sync RPC client: no async runtime inside.
///
/// Owns one half of a byte pipe (or a spawned child speaking the framing
/// protocol on its stdio) and pumps both directions on std threads: a
/// writer thread drains the emit queue with blocking writes, a reader
/// thread feeds inbound bytes through the endpoint. Dropping the client
/// fails every pending request, fires `Disconnected`, and terminates the
/// child when spawned via [`RpcSyncClient::spawn`].
pub struct RpcSyncClient {
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_tx: WriteQueue,
    state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    child: Arc<StdMutex<Option<Child>>>,
    keepalive_config: Option<KeepaliveConfig>,
    /// Retained so `Drop` can wake the monitor thread immediately
    /// (latched notification) instead of leaving it parked until the
    /// next tick.
    monitor_signal: MonitorSignal,
}

/// Bundled reader-thread inputs (keeps `spawn_reader` under the
/// argument-count lint).
struct ReaderConfig {
    reader: Box<dyn Read + Send + 'static>,
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_tx: WriteQueue,
    is_connected: Arc<AtomicBool>,
    disconnect_error: Arc<StdMutex<Option<String>>>,
    state_change_handler: RpcTransportStateChangeHandler,
    keepalive_state: Arc<KeepaliveState>,
    keepalive_config: Option<KeepaliveConfig>,
    monitor_signal: MonitorSignal,
}

/// Exactly-once teardown shared by the reader thread (EOF) and the
/// monitor thread (keepalive idle timeout). The `is_connected` swap is
/// the token. `blocking_lock` is safe: callers are std threads, never a
/// runtime thread (contrast `Drop`, which uses `try_lock`).
#[allow(clippy::too_many_arguments)]
fn run_teardown(
    is_connected: &Arc<AtomicBool>,
    disconnect_error: &Arc<StdMutex<Option<String>>>,
    state_change_handler: &RpcTransportStateChangeHandler,
    dispatcher: &Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    write_queue: &WriteQueue,
    monitor_signal: &MonitorSignal,
    graceful: bool,
) {
    if !is_connected.swap(false, Ordering::SeqCst) {
        return;
    }
    // Wake the monitor (latched — it may be the caller, or may not
    // have parked yet) and shut the write queue down: drained on
    // clean EOF (half-close responses still deliver), discarded on
    // timeout/framing errors.
    monitor_signal.notify();
    if graceful {
        write_queue.finish();
    } else {
        write_queue.abort();
    }
    let guard = state_change_handler.blocking_lock();
    if let Some(handler) = guard.as_ref() {
        handler(RpcTransportState::Disconnected);
    }
    drop(guard);
    let err = disconnect_error
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
        .map(FrameDecodeError::Transport)
        .unwrap_or(FrameDecodeError::ReadAfterCancel);
    futures_executor::block_on(dispatcher.lock()).fail_all_pending_requests(err);
}

fn set_disconnect_error(disconnect_error: &Arc<StdMutex<Option<String>>>, message: &str) {
    if let Ok(mut guard) = disconnect_error.lock()
        && guard.is_none()
    {
        *guard = Some(message.to_string());
    }
}

impl fmt::Debug for RpcSyncClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcSyncClient")
            .field("is_connected", &self.is_connected.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for RpcSyncClient {
    fn drop(&mut self) {
        tracing::debug!("RpcSyncClient is being dropped. Shutting down.");
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.shutdown_sync();
        // Wake the monitor immediately (latched) and discard queued
        // writes: drop is abortive teardown, not a half-close drain.
        self.monitor_signal.notify();
        self.emit_tx.abort();
    }
}

impl RpcSyncClient {
    /// Attach to owned pipe halves. Reader and writer threads start
    /// immediately; the first `read` returning `Ok(0)` (EOF) or any read
    /// error drives the disconnect path exactly once.
    pub fn new(
        reader: Box<dyn Read + Send + 'static>,
        writer: Box<dyn Write + Send + 'static>,
    ) -> Arc<Self> {
        Self::new_with_keepalive_config(reader, writer, Some(KeepaliveConfig::default()))
    }

    /// Attach with an explicit keepalive configuration (see
    /// [`KeepaliveConfig`]): a monitor thread sends pings and tears the
    /// client down through the usual disconnect path when the peer is
    /// silent beyond `idle_timeout`.
    pub fn new_with_keepalive_config(
        reader: Box<dyn Read + Send + 'static>,
        writer: Box<dyn Write + Send + 'static>,
        keepalive_config: Option<KeepaliveConfig>,
    ) -> Arc<Self> {
        let dispatcher = Arc::new(Mutex::new(RpcDispatcher::new()));
        let endpoint = Arc::new(RpcServiceEndpoint::new());
        let state_change_handler: RpcTransportStateChangeHandler = Arc::new(Mutex::new(None));
        let is_connected = Arc::new(AtomicBool::new(true));
        let disconnect_error = Arc::new(StdMutex::new(None::<String>));
        let write_queue = WriteQueue::new();
        let monitor_signal = MonitorSignal::new();

        let writer_queue = write_queue.clone();
        std::thread::Builder::new()
            .name("muxio-sync-write".to_string())
            .spawn(move || {
                let mut writer = writer;
                // Blocks on the queue (zero idle wakeups); teardown
                // closes it, this thread then exits and drops
                // `writer`, promptly EOF-ing the peer (and a spawned
                // child's stdin).
                while let Some(chunk) = writer_queue.pop() {
                    if writer.write_all(&chunk).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .expect("sync writer thread spawn failed");

        let keepalive_state = Arc::new(KeepaliveState::new());
        let client = Arc::new(Self {
            dispatcher: Arc::clone(&dispatcher),
            endpoint: Arc::clone(&endpoint),
            emit_tx: write_queue.clone(),
            state_change_handler: Arc::clone(&state_change_handler),
            is_connected: Arc::clone(&is_connected),
            child: Arc::new(StdMutex::new(None)),
            keepalive_config: keepalive_config.clone(),
            monitor_signal: monitor_signal.clone(),
        });

        if let Some(config) = &keepalive_config {
            Self::spawn_monitor(
                Arc::clone(&is_connected),
                Arc::clone(&disconnect_error),
                Arc::clone(&state_change_handler),
                Arc::clone(&dispatcher),
                write_queue.clone(),
                Arc::clone(&keepalive_state),
                config.clone(),
                monitor_signal.clone(),
            );
        }
        Self::spawn_reader(ReaderConfig {
            reader,
            dispatcher,
            endpoint,
            emit_tx: write_queue,
            is_connected,
            disconnect_error,
            state_change_handler,
            keepalive_state,
            keepalive_config,
            monitor_signal,
        });
        client
    }

    /// Attach to the current process stdio: the inverse guest shape, for
    /// processes whose parent speaks the protocol over their stdin/stdout.
    pub fn stdio() -> Arc<Self> {
        Self::new(Box::new(std::io::stdin()), Box::new(std::io::stdout()))
    }

    /// Spawn `program` with `args` plus piped stdio and attach to the
    /// child halves. The child is killed on client drop.
    pub fn spawn(program: &str, args: &[&str]) -> Result<Arc<Self>, std::io::Error> {
        Self::spawn_with_keepalive_config(program, args, Some(KeepaliveConfig::default()))
    }

    /// [`spawn`](Self::spawn) with an explicit keepalive configuration.
    /// `spawn` itself uses `KeepaliveConfig::default()` (enabled).
    pub fn spawn_with_keepalive_config(
        program: &str,
        args: &[&str],
        keepalive_config: Option<KeepaliveConfig>,
    ) -> Result<Arc<Self>, std::io::Error> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin: ChildStdin = child.stdin.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "child has no piped stdin")
        })?;
        let stdout: ChildStdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "child has no piped stdout")
        })?;
        let client =
            Self::new_with_keepalive_config(Box::new(stdout), Box::new(stdin), keepalive_config);
        if let Ok(mut guard) = client.child.lock() {
            guard.replace(child);
        }
        Ok(client)
    }

    /// Monitor thread: ping/watchdog tick for the sync client. On idle
    /// timeout it runs the shared exactly-once teardown (the reader
    /// thread may be blocked indefinitely in a generic `Read` and can
    /// never observe the timeout itself).
    #[allow(clippy::too_many_arguments)]
    fn spawn_monitor(
        is_connected: Arc<AtomicBool>,
        disconnect_error: Arc<StdMutex<Option<String>>>,
        state_change_handler: RpcTransportStateChangeHandler,
        dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
        write_queue: WriteQueue,
        keepalive_state: Arc<KeepaliveState>,
        config: KeepaliveConfig,
        monitor_signal: MonitorSignal,
    ) {
        let tick = config.tick_duration();
        std::thread::Builder::new()
            .name("muxio-sync-keepalive".to_string())
            .spawn(move || {
                // Monotonic next-tick deadline: spurious/early wakeups
                // wait only the REMAINING time until the deadline,
                // never a fresh full tick (which would drift the
                // watchdog later and later).
                let mut next_tick = std::time::Instant::now() + tick;
                loop {
                    if !is_connected.load(Ordering::Relaxed) || monitor_signal.is_terminated() {
                        break;
                    }
                    let remaining = next_tick.saturating_duration_since(std::time::Instant::now());
                    // Blocked wait (zero idle wakeups): wakes on teardown
                    // notification (latched — never lost) or at the deadline.
                    monitor_signal.wait(Some(remaining));
                    if !is_connected.load(Ordering::Relaxed) || monitor_signal.is_terminated() {
                        break;
                    }
                    if std::time::Instant::now() < next_tick {
                        continue;
                    }
                    next_tick = std::time::Instant::now() + tick;
                    match keepalive_state.tick(&config) {
                        KeepaliveTick::TimedOut { idle_for } => {
                            set_disconnect_error(
                                &disconnect_error,
                                &format!(
                                    "keepalive idle timeout: no frame from peer for {idle_for:?}"
                                ),
                            );
                            run_teardown(
                                &is_connected,
                                &disconnect_error,
                                &state_change_handler,
                                &dispatcher,
                                &write_queue,
                                &monitor_signal,
                                false,
                            );
                            break;
                        }
                        KeepaliveTick::SendPing(bytes) => {
                            write_queue.push_control(bytes);
                        }
                        KeepaliveTick::Idle => {}
                    }
                }
            })
            .expect("sync client monitor thread spawn failed");
    }

    fn spawn_reader(config: ReaderConfig) {
        let ReaderConfig {
            mut reader,
            dispatcher,
            endpoint,
            emit_tx,
            is_connected,
            disconnect_error,
            state_change_handler,
            keepalive_state,
            keepalive_config,
            monitor_signal,
        } = config;
        std::thread::Builder::new()
            .name("muxio-sync-read".to_string())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                let mut keepalive_filter = KeepaliveFrameFilter::new();
                // Clean EOF drains queued responses (half-close);
                // framing/read errors abort the queue instead.
                let mut graceful_eof = false;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            set_disconnect_error(
                                &disconnect_error,
                                "unexpected EOF (transport closed)",
                            );
                            graceful_eof = true;
                            break;
                        }
                        Ok(n) => {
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
                            // Three-stage dispatch (lock released while
                            // handlers run) so a wedged handler stalls
                            // pong generation here without deadlocking
                            // the monitor thread's teardown.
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
                run_teardown(
                    &is_connected,
                    &disconnect_error,
                    &state_change_handler,
                    &dispatcher,
                    &emit_tx,
                    &monitor_signal,
                    graceful_eof,
                );
            })
            .expect("sync reader thread spawn failed");
    }

    fn shutdown_sync(&self) {
        // try_lock, never blocking_lock: Drop may run on a runtime
        // thread, where blocking panics. A contended handler simply
        // misses this best-effort teardown signal.
        if self.is_connected.swap(false, Ordering::SeqCst)
            && let Ok(guard) = self.state_change_handler.try_lock()
            && let Some(handler) = guard.as_ref()
        {
            handler(RpcTransportState::Disconnected);
        }
    }

    pub fn get_endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }

    /// The shared application-progress probe, when configured. Stamp it
    /// once per application loop iteration via [`ProgressProbe::mark`].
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
impl RpcServiceCallerInterface for RpcSyncClient {
    fn get_dispatcher(&self) -> Arc<tokio::sync::Mutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }

    fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::Relaxed)
    }

    #[instrument(skip(self))]
    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        Arc::new({
            let queue = self.emit_tx.clone();
            let is_connected = Arc::clone(&self.is_connected);
            move |chunk: Vec<u8>| {
                if !is_connected.load(Ordering::Relaxed) {
                    tracing::warn!("RpcSyncClient is disconnected, dropping outgoing RPC data.");
                    return;
                }
                queue.push_data(chunk);
            }
        })
    }

    #[instrument(skip(self, handler))]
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
