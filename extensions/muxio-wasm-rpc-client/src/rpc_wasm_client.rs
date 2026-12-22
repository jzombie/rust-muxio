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
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Mutex;

type RpcTransportStateChangeHandler =
    Arc<Mutex<Option<Box<dyn Fn(RpcTransportState) + Send + Sync>>>>;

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
    read_gate: Arc<Mutex<()>>,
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
        }
    }

    /// Call this from your JavaScript glue code when the WebSocket `onopen` event fires.
    pub async fn handle_connect(&self) {
        // Fresh keepalive window and filter for the new connection: any
        // partial frame buffered from a previous socket must not leak in,
        // and no outstanding ping / suppression / answered history may
        // carry across reconnects.
        self.keepalive_state.reset();
        if let Ok(mut filter) = self.keepalive_filter.lock() {
            *filter = KeepaliveFrameFilter::new();
        }
        self.is_connected.store(true, Ordering::SeqCst);
        let guard = self.state_change_handler.lock().await;
        if let Some(handler) = guard.as_ref() {
            handler(RpcTransportState::Connected);
        }
    }

    /// Call this from your JavaScript glue code when the WebSocket receives a message.
    /// Delegates to the endpoint's `read_bytes` which handles both prebuffered and
    /// streaming handler routing.
    pub async fn read_bytes(&self, bytes: &[u8]) {
        // Serialize dispatch at the read gate, never at the dispatcher:
        // handlers run WITHOUT the dispatcher lock (three-stage
        // decode / run / send, as on every other transport), so a
        // wedged handler stalls the next `read_bytes` call — and pong
        // emission — at the gate, while `handle_disconnect` and
        // re-entrant outbound RPC calls can still take the dispatcher.
        let _gate = self.read_gate.lock().await;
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
                drop(_gate);
                self.handle_disconnect().await;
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
        if !data.is_empty() {
            self.keepalive_state.note_data_frame();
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
        let responses = self.endpoint.run_handlers((), requests).await;
        if self
            .keepalive_config
            .as_ref()
            .is_some_and(|c| c.mark_progress_on_handler_completion)
            && let Some(probe) = self.progress()
        {
            probe.mark();
        }
        if !responses.is_empty() {
            let mut dispatcher = self.dispatcher.lock().await;
            let _ = self
                .endpoint
                .send_responses(&mut dispatcher, responses, on_emit);
        }
    }

    /// Call this from your JavaScript glue code when the WebSocket's `onclose` or `onerror` event fires.
    pub async fn handle_disconnect(&self) {
        if self.is_connected.swap(false, Ordering::SeqCst) {
            let guard = self.state_change_handler.lock().await;
            if let Some(handler) = guard.as_ref() {
                handler(RpcTransportState::Disconnected);
            }
            let mut dispatcher = self.dispatcher.lock().await;
            let error = FrameDecodeError::ReadAfterCancel; // Or an appropriate disconnection error
            dispatcher.fail_all_pending_requests(error);
        }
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
        let mut state_handler = self.state_change_handler.lock().await;
        *state_handler = Some(Box::new(handler));

        if self.is_connected()
            && let Some(h) = state_handler.as_ref()
        {
            h(RpcTransportState::Connected);
        }
    }
}
