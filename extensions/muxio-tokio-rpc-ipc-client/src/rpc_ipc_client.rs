use interprocess::local_socket::{GenericNamespaced, ToNsName, tokio::prelude::*};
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
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex as TokioMutex, mpsc},
    task::{AbortHandle, JoinHandle},
};
use tracing::{self, instrument};

/// Warn threshold for the unbounded client write queue (see Phase 3.5:
/// backpressure is intentionally deferred, but depth is now visible).
const WRITE_QUEUE_WARN_THRESHOLD: usize = 1024;
static CLIENT_PENDING_WRITES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

type RpcTransportStateChangeHandler =
    Arc<StdMutex<Option<Box<dyn Fn(RpcTransportState) + Send + Sync>>>>;

/// One outbound IPC write, tagged by priority class. The tag matters
/// beyond ordering: `CLIENT_PENDING_WRITES` is incremented only for
/// RPC data chunks (in `get_emit_fn`), so the write loop must
/// decrement it only for `Data` — decrementing for control frames
/// (keepalive Ping/Pong, which never incremented) corrupted the
/// process-global counter on every ping/pong.
enum IpcOutbound {
    Data(Vec<u8>),
    Control(Vec<u8>),
}

pub struct RpcIpcClient {
    dispatcher: Arc<TokioMutex<RpcDispatcher<'static>>>,
    endpoint: Arc<RpcServiceEndpoint<()>>,
    tx: mpsc::UnboundedSender<IpcOutbound>,
    state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    task_handles: Vec<JoinHandle<()>>,
    /// Abort handles for the writer and reader tasks, kept separately
    /// from `task_handles` so `shutdown_async` can terminate the
    /// writer (dropping the write half so the peer sees EOF promptly)
    /// without aborting whichever task happens to be running it.
    writer_abort: AbortHandle,
    recv_abort: AbortHandle,
    disconnect_error: Arc<StdMutex<Option<String>>>,
    keepalive_config: Option<KeepaliveConfig>,
    keepalive_state: Arc<KeepaliveState>,
}

impl fmt::Debug for RpcIpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcIpcClient")
            .field("is_connected", &self.is_connected.load(Ordering::Relaxed))
            .field(
                "keepalive_ping_outstanding",
                &self.keepalive_state.ping_outstanding(),
            )
            .finish()
    }
}

impl Drop for RpcIpcClient {
    #[instrument(skip(self))]
    fn drop(&mut self) {
        tracing::debug!("RpcIpcClient is being dropped. Aborting tasks.");
        for handle in &self.task_handles {
            handle.abort();
        }
        self.shutdown_sync();
    }
}

impl RpcIpcClient {
    #[instrument(skip(self))]
    fn shutdown_sync(&self) {
        if self.is_connected.swap(false, Ordering::SeqCst)
            && let Ok(guard) = self.state_change_handler.lock()
            && let Some(handler) = guard.as_ref()
        {
            handler(RpcTransportState::Disconnected);
        }
    }

    #[instrument(skip(self))]
    async fn shutdown_async(&self) {
        // Flip the flag FIRST: `is_connected()` must never report
        // connected against an aborted writer. Then terminate the
        // writer task (idempotent): dropping the write half
        // delivers EOF to the peer promptly. Without this, `self.tx`
        // keeps the priority write loop — and the socket — open for
        // as long as the application retains this client, e.g.
        // after a framing error or EOF ended the read stream. The
        // reader task is NOT aborted here: shutdown is often
        // invoked BY the reader task, and aborting it would cancel
        // this very teardown mid-flight.
        let was_connected = self.is_connected.swap(false, Ordering::SeqCst);
        self.writer_abort.abort();
        // Fire `Disconnected` only for the caller that flipped the
        // flag: racing shutdowns (watchdog vs reader EOF vs `Drop`)
        // must notify exactly once. Pending streams are still failed
        // unconditionally below — a prior path may have flipped the
        // flag without reaching the dispatcher (e.g. `Drop`'s sync
        // path when `try_lock` was contended).
        if was_connected
            && let Ok(guard) = self.state_change_handler.lock()
            && let Some(handler) = guard.as_ref()
        {
            handler(RpcTransportState::Disconnected);
        }
        let err = {
            let guard = self
                .disconnect_error
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.clone() {
                Some(msg) => FrameDecodeError::Transport(msg),
                None => FrameDecodeError::ReadAfterCancel,
            }
        };
        let mut dispatcher = self.dispatcher.lock().await;
        dispatcher.fail_all_pending_requests(err);
    }

    /// Connects with frame keepalive **enabled** by default
    /// (`KeepaliveConfig::default()`: 5s ping / 15s idle), so a peer
    /// that goes silent without closing its socket disconnects this
    /// client through the usual shutdown path. Opt out with
    /// `new_with_keepalive_config(socket_path, None)`; inbound pings
    /// are answered either way.
    #[instrument]
    pub async fn new(socket_path: &str) -> Result<Arc<Self>, io::Error> {
        Self::new_with_keepalive_config(socket_path, Some(KeepaliveConfig::default())).await
    }

    /// Connects with an explicit keepalive configuration (see
    /// [`KeepaliveConfig`]). With `Some(config)` the client sends pings,
    /// answers pings from its read/dispatch loop, and disconnects
    /// through the usual shutdown path when the peer is silent for
    /// longer than `idle_timeout`.
    #[instrument(skip(keepalive_config))]
    pub async fn new_with_keepalive_config(
        socket_path: &str,
        keepalive_config: Option<KeepaliveConfig>,
    ) -> Result<Arc<Self>, io::Error> {
        let name = socket_path
            .to_ns_name::<GenericNamespaced>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let stream = LocalSocketStream::connect(name)
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e))?;
        tracing::debug!("Connected to RPC-IPC server at {:?}", socket_path);

        let (read_half, write_half) = tokio::io::split(stream);
        let write_half = std::sync::Arc::new(tokio::sync::Mutex::new(write_half));
        let (app_tx, control_tx, send_handle) =
            muxio_rpc_service_caller::write_channel::spawn_priority_write_loop(
                move |msg: IpcOutbound| {
                    let w = write_half.clone();
                    async move {
                        use tokio::io::AsyncWriteExt;
                        let (bytes, is_data) = match msg {
                            IpcOutbound::Data(bytes) => (bytes, true),
                            IpcOutbound::Control(bytes) => (bytes, false),
                        };
                        let res = w.lock().await.write_all(&bytes).await.map_err(|_| ());
                        // Decrement the pending counter ONLY for data
                        // frames — the ones `get_emit_fn` incremented.
                        // Control frames never incremented it. Guarded
                        // against underflow if the counter was already
                        // zero (e.g. after a failed send that already
                        // undid its increment).
                        if is_data {
                            let _ = CLIENT_PENDING_WRITES.try_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |v| if v == 0 { None } else { Some(v - 1) },
                            );
                        }
                        res
                    }
                },
            );

        let client = Arc::new_cyclic(|weak_client: &Weak<RpcIpcClient>| {
            let state_change_handler: RpcTransportStateChangeHandler =
                Arc::new(StdMutex::new(None));
            let is_connected = Arc::new(AtomicBool::new(true));
            let dispatcher = Arc::new(TokioMutex::new(RpcDispatcher::new()));
            let endpoint = Arc::new(RpcServiceEndpoint::new());
            let disconnect_error = Arc::new(StdMutex::new(None::<String>));
            let keepalive_state = Arc::new(KeepaliveState::new());
            let mut task_handles = Vec::new();

            let writer_abort = send_handle.abort_handle();
            task_handles.push(send_handle);

            let weak_for_read = weak_client.clone();
            let disconnect_error_for_read = disconnect_error.clone();
            let keepalive_state_for_read = keepalive_state.clone();
            let keepalive_config_for_read = keepalive_config.clone();
            let pong_tx_for_read = control_tx.clone();
            let read_stream = futures_util::stream::unfold(
                (
                    read_half,
                    vec![0u8; 64 * 1024],
                    KeepaliveFrameFilter::new(),
                    keepalive_state_for_read,
                    keepalive_config_for_read,
                    pong_tx_for_read,
                ),
                move |(mut r, mut buf, mut filter, state, config, pong_tx)| {
                    let disconnect_error = disconnect_error_for_read.clone();
                    async move {
                        // Loop over pure keepalive chunks within one poll:
                        // pongs are generated here, in the stream the
                        // dispatch loop pulls item-by-item, so a handler
                        // wedged in dispatch stalls the next poll and
                        // therefore stalls pong generation.
                        loop {
                            let n = match r.read(&mut buf).await {
                                Ok(0) => {
                                    if let Ok(mut guard) = disconnect_error.lock()
                                        && guard.is_none()
                                    {
                                        *guard =
                                            Some("unexpected EOF (connection closed)".to_string());
                                    }
                                    tracing::debug!("RPC-IPC client read EOF");
                                    return None;
                                }
                                Ok(n) => n,
                                Err(e) => {
                                    tracing::warn!(error = ?e, "RPC-IPC client read failed");
                                    if let Ok(mut guard) = disconnect_error.lock() {
                                        *guard = Some(e.to_string());
                                    }
                                    return None;
                                }
                            };
                            state.touch();
                            let (data, controls) = match filter.feed(&buf[..n]) {
                                Ok(result) => result,
                                Err(error) => {
                                    tracing::warn!(
                                        "RPC-IPC client: framing error ({error:?}); disconnecting"
                                    );
                                    if let Ok(mut guard) = disconnect_error.lock()
                                        && guard.is_none()
                                    {
                                        *guard = Some(format!("framing error: {error:?}"));
                                    }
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
                                            let _ = pong_tx.send(IpcOutbound::Control(
                                                encode_keepalive_pong(seq_id, &payload),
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
                                (r, buf, filter, state, config, pong_tx),
                            ));
                        }
                    }
                },
            );
            let emit_tx = app_tx.clone();
            let recv_handle =
                muxio_rpc_service_endpoint::client_read_channel::spawn_client_read_loop(
                    weak_for_read,
                    Box::pin(read_stream),
                    move |bytes: Vec<u8>| {
                        let _ = emit_tx.send(IpcOutbound::Data(bytes));
                    },
                );
            let recv_abort = recv_handle.abort_handle();
            task_handles.push(recv_handle);

            if let Some(config) = keepalive_config.clone() {
                let control_for_watchdog = control_tx.clone();
                let weak_for_watchdog = weak_client.clone();
                let state_for_watchdog = keepalive_state.clone();
                let watchdog_handle = tokio::spawn(async move {
                    loop {
                        // Sleep until the state machine's exact next
                        // deadline (ping due / timeout) — a fixed
                        // period can alias past both for tight
                        // ping/idle configurations.
                        tokio::time::sleep(state_for_watchdog.next_deadline(&config)).await;
                        let Some(client) = weak_for_watchdog.upgrade() else {
                            break;
                        };
                        if !client.is_connected() {
                            break;
                        }
                        match state_for_watchdog.tick(&config) {
                            KeepaliveTick::TimedOut { idle_for } => {
                                tracing::warn!(
                                    "RPC-IPC client: keepalive idle timeout after {:?} of silence",
                                    idle_for
                                );
                                if let Ok(mut guard) = client.disconnect_error.lock()
                                    && guard.is_none()
                                {
                                    *guard = Some(format!(
                                        "keepalive idle timeout: no frame from peer for {idle_for:?}"
                                    ));
                                }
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
                                let _ = control_for_watchdog.send(IpcOutbound::Control(bytes));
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
                disconnect_error,
                keepalive_config,
                keepalive_state,
            }
        });

        Ok(client)
    }

    pub fn get_endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }

    /// The shared application-progress probe from this client's
    /// keepalive configuration, when configured. Stamp it once per
    /// application loop iteration via [`ProgressProbe::mark`]; when it
    /// goes stale the runtime withholds pongs and the server watchdog
    /// disconnects this client.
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
impl muxio_rpc_service_endpoint::client_read_channel::ClientReadTarget for RpcIpcClient {
    fn dispatcher(&self) -> Arc<TokioMutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }
    fn endpoint(&self) -> Arc<muxio_rpc_service_endpoint::RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }
    async fn shutdown(&self) {
        self.shutdown_async().await;
    }
}

#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcIpcClient {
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
                    tracing::warn!("RpcIpcClient is disconnected, dropping outgoing RPC data.");
                    return;
                }
                let chunk_len = chunk.len();
                let pending = CLIENT_PENDING_WRITES
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                if pending > WRITE_QUEUE_WARN_THRESHOLD {
                    tracing::warn!(
                        pending_writes = pending,
                        threshold = WRITE_QUEUE_WARN_THRESHOLD,
                        "Client write queue depth exceeded threshold"
                    );
                }
                let send_result = tx.send(IpcOutbound::Data(chunk));
                match send_result {
                    Ok(_) => {
                        tracing::debug!("Emitted binary chunk ({} bytes) via mpsc.", chunk_len)
                    }
                    Err(e) => {
                        // Decrement on failure to keep counter roughly accurate,
                        // guarding against underflow.
                        let _ = CLIENT_PENDING_WRITES.try_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |v| if v == 0 { None } else { Some(v - 1) },
                        );
                        tracing::debug!(
                            "Failed to send binary chunk ({} bytes) via mpsc: {}",
                            chunk_len,
                            e
                        )
                    }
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
        if self.is_connected.load(Ordering::Relaxed)
            && let Some(h) = state_handler.as_ref()
        {
            h(RpcTransportState::Connected);
        }
    }
}
