use crate::{RpcServiceEndpoint, RpcServiceEndpointInterface};
use bytes::Bytes;
use muxio_core::keepalive::ProgressProbe;
use muxio_core::rpc::RpcDispatcher;
use std::sync::{Arc, Weak};
use tokio::sync::Mutex;

/// Trait that a client transport must implement to use [`spawn_client_read_loop`].
#[async_trait::async_trait]
pub trait ClientReadTarget: Send + Sync + 'static {
    fn dispatcher(&self) -> Arc<Mutex<RpcDispatcher<'static>>>;
    fn endpoint(&self) -> Arc<RpcServiceEndpoint<()>>;
    async fn shutdown(&self);

    /// Optional application-progress probe from the transport's
    /// keepalive configuration. The read loop stamps it after handler
    /// completion when [`mark_progress_on_handler_completion`](Self::mark_progress_on_handler_completion)
    /// is set.
    fn progress_probe(&self) -> Option<ProgressProbe> {
        None
    }

    /// Whether handler completion in the read loop should stamp the
    /// progress probe. Defaults to `false` (pure runtime keepalive plus
    /// any manual application stamps).
    fn mark_progress_on_handler_completion(&self) -> bool {
        false
    }
}

/// Spawn a background task that reads bytes from `rx`, feeds them through
/// the endpoint, and calls [`ClientReadTarget::shutdown`] on EOF / error.
///
/// `rx` should yield only the payload bytes of incoming messages — any
/// transport-level filtering (ping/pong, close frames, etc.) must be handled
/// before passing to this function.
///
/// `emit` is called with response bytes that should be sent back over the
/// transport (e.g. `|bytes| tx.send(WsMessage::Binary(bytes.into()))`).
pub fn spawn_client_read_loop<C, S, E>(
    weak_client: Weak<C>,
    mut rx: S,
    emit: E,
) -> tokio::task::JoinHandle<()>
where
    C: ClientReadTarget,
    S: futures::Stream<Item = Bytes> + Unpin + Send + 'static,
    E: Fn(Vec<u8>) + Clone + Send + Sync + 'static,
{
    use futures::StreamExt;

    tokio::spawn(async move {
        while let Some(bytes) = rx.next().await {
            let Some(client) = weak_client.upgrade() else {
                break;
            };
            let dispatcher_arc = client.dispatcher();
            let endpoint = client.endpoint();
            let on_emit = emit.clone();
            let adapt = move |chunk: &[u8]| on_emit(chunk.to_vec());

            // Decode under the dispatcher lock, then run the
            // handlers WITHOUT the lock (a handler that needs
            // the dispatcher would deadlock the read loop if
            // the lock were held across execution), then send
            // responses under the lock again.
            let requests = {
                let mut dispatcher = dispatcher_arc.lock().await;
                endpoint
                    .decode_bytes(&mut dispatcher, (), &bytes, adapt.clone())
                    .await
                    .unwrap_or_default()
            };
            let responses = endpoint.run_handlers((), requests).await;
            if client.mark_progress_on_handler_completion()
                && let Some(probe) = client.progress_probe()
            {
                probe.mark();
            }
            if !responses.is_empty() {
                let mut dispatcher = dispatcher_arc.lock().await;
                let _ = endpoint.send_responses(&mut dispatcher, responses, adapt);
            }
        }

        if let Some(client) = weak_client.upgrade() {
            tokio::spawn(async move {
                client.shutdown().await;
            });
        }
    })
}
