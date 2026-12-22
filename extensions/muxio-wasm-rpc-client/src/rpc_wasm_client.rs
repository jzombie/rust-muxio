use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{
    KeepaliveFrame, KeepaliveFrameFilter, KeepaliveState, KeepaliveTick, encode_keepalive_pong,
};

pub use muxio_core::keepalive::{KeepaliveConfig, ProgressProbe};
use muxio_core::rpc::RpcDispatcher;
use muxio_rpc_service_caller::{RpcServiceCallerInterface, RpcTransportState};
use muxio_rpc_service_endpoint::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::{Mutex, watch};

// The handler is stored as a clonable `Arc` so lifecycle transitions
// can snapshot it, drop every lock, and only then invoke it — a
// callback that re-entrantly awaits `handle_connect` must not deadlock
// on `state_change_handler` (or any other lock we hold).
type RpcTransportStateChangeHandler =
    Arc<Mutex<Option<Arc<dyn Fn(RpcTransportState) + Send + Sync>>>>;

/// A WASM-compatible RPC client.
pub struct RpcWasmClient {
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    /// The endpoint for handling incoming RPC calls from the host.
    endpoint: Arc<RpcServiceEndpoint<()>>,
    emit_callback: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    pub(crate) state_change_handler: RpcTransportStateChangeHandler,
    is_connected: Arc<AtomicBool>,
    keepalive_config: Option<KeepaliveConfig>,
    keepalive_state: Arc<KeepaliveState>,
    keepalive_filter: std::sync::Mutex<KeepaliveFrameFilter>,
    /// Serializes `read_bytes` calls WITHOUT holding the dispatcher:
    /// a wedged handler stalls the next `read_bytes` (and therefore
    /// pong emission) at this gate, while `handle_disconnect` and
    /// re-entrant outbound calls remain free to take the dispatcher.
    /// The gate is also *cancellable*: `handle_disconnect` /
    /// `handle_connect` bump `generation`, which races in-flight
    /// handler execution and drops its future, releasing the gate for
    /// the next connection — WASM has no task handle to abort, so
    /// generation + watch is the cancellation mechanism.
    read_gate: Arc<Mutex<()>>,
    /// Monotonic connection generation: bumped on every connect and
    /// disconnect. In-flight `read_bytes` work stamped with an older
    /// generation must not mark progress or emit frames onto the new
    /// connection.
    generation: Arc<AtomicU64>,
    generation_tx: watch::Sender<u64>,
    /// Serializes `handle_connect`/`handle_disconnect` transitions so
    /// a late disconnect from connection #1 can never fail/reset the
    /// dispatcher of connection #2. Generation bumps happen
    /// synchronously BEFORE awaiting this gate in both methods, so a
    /// wedged `read_bytes` is cancelled immediately either way, and a
    /// superseded transition returns at the gate without touching
    /// shared state.
    lifecycle_gate: Arc<Mutex<()>>,
}

impl RpcWasmClient {
    pub fn new(emit_callback: impl Fn(Vec<u8>) + Send + Sync + 'static) -> RpcWasmClient {
        Self::new_with_keepalive_config(emit_callback, Some(KeepaliveConfig::default()))
    }

    /// Creates the client with an explicit keepalive configuration.
    /// `new` uses `KeepaliveConfig::default()` (enabled); pass `None`
    /// to opt out.
    ///
    /// WASM has no background timer task to own: the host glue must call
    /// [`keepalive_tick`](Self::keepalive_tick) periodically (e.g. from
    /// a `setInterval`) for pings to be sent and timeouts to fire.
    /// Answering pings happens inline in
    /// [`read_bytes`](Self::read_bytes) regardless.
    pub fn new_with_keepalive_config(
        emit_callback: impl Fn(Vec<u8>) + Send + Sync + 'static,
        keepalive_config: Option<KeepaliveConfig>,
    ) -> RpcWasmClient {
        RpcWasmClient {
            dispatcher: Arc::new(Mutex::new(RpcDispatcher::new())),
            endpoint: Arc::new(RpcServiceEndpoint::new()),
            emit_callback: Arc::new(emit_callback),
            state_change_handler: Arc::new(Mutex::new(None)),
            is_connected: Arc::new(AtomicBool::new(false)),
            keepalive_config,
            keepalive_state: Arc::new(KeepaliveState::new()),
            keepalive_filter: std::sync::Mutex::new(KeepaliveFrameFilter::new()),
            read_gate: Arc::new(Mutex::new(())),
            generation: Arc::new(AtomicU64::new(0)),
            generation_tx: watch::channel(0).0,
            lifecycle_gate: Arc::new(Mutex::new(())),
        }
    }

    fn bump_generation(&self) {
        let next = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        self.generation_tx.send_modify(|current| *current = next);
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        generation == self.current_generation() && self.is_connected()
    }

    /// Future resolving when `generation` is superseded (disconnect
    /// or reconnect). Subscribing at creation and comparing the
    /// borrowed value first means a bump that already happened is
    /// still observed immediately.
    fn generation_cancelled(&self, generation: u64) -> impl std::future::Future<Output = ()> + '_ {
        let mut rx = self.generation_tx.subscribe();
        async move {
            if *rx.borrow() != generation {
                return;
            }
            let _ = rx.changed().await;
        }
    }

    async fn state_change_handler_snapshot(
        &self,
    ) -> Option<Arc<dyn Fn(RpcTransportState) + Send + Sync>> {
        self.state_change_handler.lock().await.clone()
    }

    /// Call this from your JavaScript glue code when the WebSocket `onopen` event fires.
    pub async fn handle_connect(&self) {
        // Invalidate any in-flight read from a previous connection
        // FIRST (synchronously, before any await): its handler future
        // is raced against this generation and dropped, releasing
        // `read_gate` for the new connection instead of deadlocking
        // the reconnect behind a wedged handler.
        self.bump_generation();
        let generation = self.current_generation();
        let lifecycle = self.lifecycle_gate.lock().await;
        if generation != self.current_generation() {
            return; // superseded by a newer transition while queued
        }
        // Reset the dispatcher wholesale: any mux/session state left
        // by a cancelled connection must not collide with the new
        // peer's fresh stream ids.
        {
            let mut dispatcher = self.dispatcher.lock().await;
            dispatcher.fail_all_pending_requests(FrameDecodeError::ReadAfterCancel);
            *dispatcher = RpcDispatcher::new();
        }
        // Fresh keepalive window and filter for the new connection: any
        // partial frame buffered from a previous socket must not leak in,
        // and no outstanding ping may carry across reconnects.
        self.keepalive_state.reset();
        if let Ok(mut filter) = self.keepalive_filter.lock() {
            *filter = KeepaliveFrameFilter::new();
        }
        self.is_connected.store(true, Ordering::SeqCst);
        // Snapshot + invoke BEFORE dropping the lifecycle gate (the
        // handler mutex itself is already dropped by the snapshot):
        // a concurrent transition parks on the gate until this
        // callback returns, so Connected/Disconnected notifications
        // are always delivered in lifecycle order and can never
        // overtake each other. The callback is a synchronous `Fn`
        // and cannot await the gate from inside the invocation.
        if let Some(handler) = self.state_change_handler_snapshot().await {
            handler(RpcTransportState::Connected);
        }
        drop(lifecycle);
    }

    /// Call this from your JavaScript glue code when the WebSocket receives a message.
    /// Delegates to the endpoint's `read_bytes` which handles both prebuffered and
    /// streaming handler routing.
    pub async fn read_bytes(&self, bytes: &[u8]) {
        if !self.is_connected() {
            return;
        }
        let generation = self.current_generation();
        // Serialize dispatch at the read gate, never at the dispatcher:
        // handlers run WITHOUT the dispatcher lock (three-stage
        // decode / run / send, as on every other transport), so a
        // wedged handler stalls the next `read_bytes` call — and pong
        // emission — at the gate, while `handle_disconnect` and
        // re-entrant outbound RPC calls can still take the dispatcher.
        // Gate acquisition races disconnect/reconnect: a generation
        // bump drops this future instead of parking forever behind a
        // wedged handler from a dead connection.
        let _gate = match futures::future::select(
            Box::pin(self.read_gate.lock()),
            Box::pin(self.generation_cancelled(generation)),
        )
        .await
        {
            futures::future::Either::Left((guard, _)) => guard,
            futures::future::Either::Right(_) => return,
        };
        if !self.is_current_generation(generation) {
            return;
        }
        self.keepalive_state.touch();
        let feed_result = {
            let mut filter = self
                .keepalive_filter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            filter.feed(bytes)
        };
        let (data, controls) = match feed_result {
            Ok(result) => result,
            Err(error) => {
                tracing::error!("WASM RPC client: framing error ({error:?}); disconnecting");
                // Only the current generation may tear the client
                // down: a stale read must never disconnect a newer
                // reconnect that superseded it.
                if self.is_current_generation(generation) {
                    drop(_gate);
                    self.handle_disconnect().await;
                }
                return;
            }
        };
        for control in controls {
            match control {
                KeepaliveFrame::Ping { seq_id, payload } => {
                    let should_answer = self
                        .keepalive_config
                        .as_ref()
                        .map(|c| c.should_answer_ping())
                        .unwrap_or(true);
                    if should_answer {
                        (self.emit_callback)(encode_keepalive_pong(seq_id, &payload));
                    }
                }
                KeepaliveFrame::Pong { payload } => {
                    self.keepalive_state.on_pong(&payload);
                }
            }
        }
        if data.is_empty() {
            return;
        }
        let emit = self.emit_callback.clone();
        let on_emit = move |chunk: &[u8]| {
            emit(chunk.to_vec());
        };
        let requests = {
            let mut dispatcher = self.dispatcher.lock().await;
            self.endpoint
                .decode_bytes(&mut dispatcher, (), &data, on_emit.clone())
                .await
                .unwrap_or_default()
        };
        // Race handler execution against disconnect/reconnect: on a
        // generation bump the handler future is dropped (WASM has no
        // task to abort), releasing `_gate` immediately so a reconnect
        // can proceed, and this connection's stale responses are never
        // stamped/emitted onto the next connection.
        let responses = match futures::future::select(
            Box::pin(self.endpoint.run_handlers((), requests)),
            Box::pin(self.generation_cancelled(generation)),
        )
        .await
        {
            futures::future::Either::Left((responses, _)) => responses,
            futures::future::Either::Right(_) => return,
        };
        if !self.is_current_generation(generation) {
            return;
        }
        if !responses.is_empty() {
            let mut dispatcher = self.dispatcher.lock().await;
            if !self.is_current_generation(generation) {
                return;
            }
            let _ = self
                .endpoint
                .send_responses(&mut dispatcher, responses, on_emit);
        }
    }

    /// Call this from your JavaScript glue code when the WebSocket's `onclose` or `onerror` event fires.
    pub async fn handle_disconnect(&self) {
        // Bump FIRST (synchronously): cancels any wedged handler
        // holding `read_gate` and invalidates its generation, even
        // though this future then awaits locks below.
        self.bump_generation();
        let generation = self.current_generation();
        // Serialize against handle_connect: a disconnect that was
        // superseded by a reconnect while queued here must not touch
        // the new connection's dispatcher/is_connected at all.
        let lifecycle = self.lifecycle_gate.lock().await;
        if generation != self.current_generation() {
            return;
        }
        if !self.is_connected.swap(false, Ordering::SeqCst) {
            return; // already disconnected; a prior transition reset state
        }
        // Fail pending requests and reset the dispatcher wholesale so
        // no orphaned mux/session state survives into a reconnect.
        {
            let mut dispatcher = self.dispatcher.lock().await;
            dispatcher.fail_all_pending_requests(FrameDecodeError::ReadAfterCancel);
            *dispatcher = RpcDispatcher::new();
        }
        // Snapshot + invoke before dropping the gate (see
        // `handle_connect`): keeps callback order strictly lifecycle
        // order even if this future suspends on the snapshot lock.
        if let Some(handler) = self.state_change_handler_snapshot().await {
            handler(RpcTransportState::Disconnected);
        }
        drop(lifecycle);
    }

    /// A helper method to check the connection status.
    pub fn is_connected(&self) -> bool {
        self.is_connected.load(Ordering::SeqCst)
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

    /// Drives the keepalive watchdog one tick. Call periodically from
    /// the host glue (e.g. a `setInterval` at
    /// [`KeepaliveConfig::tick_duration`]) when keepalive is configured:
    /// emits a `Ping` when due (and no ping is outstanding), and on idle
    /// timeout runs the usual disconnect path
    /// ([`handle_disconnect`](Self::handle_disconnect)).
    pub async fn keepalive_tick(&self) {
        if !self.is_connected() {
            return;
        }
        let Some(config) = &self.keepalive_config else {
            return;
        };
        match self.keepalive_state.tick(config) {
            KeepaliveTick::SendPing(bytes) => {
                (self.emit_callback)(bytes);
            }
            KeepaliveTick::TimedOut { idle_for } => {
                tracing::warn!(
                    "WASM RPC client: keepalive idle timeout after {:?} of silence",
                    idle_for
                );
                self.handle_disconnect().await;
            }
            KeepaliveTick::Idle => {}
        }
    }

    pub fn get_endpoint(&self) -> Arc<RpcServiceEndpoint<()>> {
        self.endpoint.clone()
    }

    fn dispatcher(&self) -> Arc<Mutex<RpcDispatcher<'static>>> {
        self.dispatcher.clone()
    }

    fn emit(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        self.emit_callback.clone()
    }
}

#[async_trait::async_trait]
impl RpcServiceCallerInterface for RpcWasmClient {
    fn get_dispatcher(&self) -> Arc<tokio::sync::Mutex<RpcDispatcher<'static>>> {
        self.dispatcher()
    }

    fn get_emit_fn(&self) -> Arc<dyn Fn(Vec<u8>) + Send + Sync> {
        self.emit()
    }

    fn is_connected(&self) -> bool {
        self.is_connected()
    }

    async fn set_state_change_handler(
        &self,
        handler: impl Fn(RpcTransportState) + Send + Sync + 'static,
    ) {
        // Hold the lifecycle gate across register + the initial
        // Connected notification: `is_connected` is only consulted
        // after the handler is installed, under the same gate the
        // connect/disconnect transitions serialize on, so a
        // concurrent disconnect cannot race the initial callback.
        let _lifecycle = self.lifecycle_gate.lock().await;
        {
            let mut state_handler = self.state_change_handler.lock().await;
            *state_handler = Some(Arc::new(handler));
        }
        if self.is_connected()
            && let Some(h) = self.state_change_handler_snapshot().await
        {
            h(RpcTransportState::Connected);
        }
    }
}
