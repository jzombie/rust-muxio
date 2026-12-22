use futures_util::{SinkExt, StreamExt};
use muxio_tokio_rpc_server::RpcServer;
use muxio_wasm_rpc_client::RpcWasmClient;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message as WsMessage};

pub async fn setup_wasm_server() -> (Arc<RpcServer>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_url = format!("ws://{addr}/ws");
    let server = Arc::new(RpcServer::new(None));
    let server_clone = server.clone();
    tokio::spawn(async move {
        let _ = server_clone.serve_with_listener(listener).await;
    });
    sleep(Duration::from_millis(200)).await;
    (server, server_url)
}

/// Sets up a WASM client connected to the given server URL via a bidirectional WebSocket bridge.
pub async fn setup_wasm_client_bridge(
    server_url: &str,
) -> (Arc<RpcWasmClient>, JoinHandle<()>, JoinHandle<()>) {
    setup_wasm_client_bridge_with_keepalive(
        server_url,
        Some(muxio_core::keepalive::KeepaliveConfig::default()),
    )
    .await
}

/// Like [`setup_wasm_client_bridge`] with a keepalive configuration. The
/// bridge spawns the periodic `keepalive_tick` driver the JS glue would
/// provide in a browser (a `setInterval`), so frame keepalive runs end
/// to end exactly as on the tokio transports.
pub async fn setup_wasm_client_bridge_with_keepalive(
    server_url: &str,
    keepalive_config: Option<muxio_core::keepalive::KeepaliveConfig>,
) -> (Arc<RpcWasmClient>, JoinHandle<()>, JoinHandle<()>) {
    let (to_bridge_tx, mut to_bridge_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let client = Arc::new(RpcWasmClient::new_with_keepalive_config(
        move |bytes| {
            let _ = to_bridge_tx.send(bytes);
        },
        keepalive_config.clone(),
    ));

    if let Some(config) = &keepalive_config {
        let tick_client = client.clone();
        let tick_duration = config.tick_duration();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tick_duration);
            // The tick task is spawned before `handle_connect` runs;
            // only start honoring the disconnect exit once a connection
            // has actually been observed, or the task races the connect
            // handshake and exits before the watchdog ever starts.
            let mut seen_connected = false;
            loop {
                interval.tick().await;
                if tick_client.is_connected() {
                    seen_connected = true;
                    tick_client.keepalive_tick().await;
                } else if seen_connected {
                    break;
                }
            }
        });
    }

    let (ws_stream, _) = connect_async(server_url).await.unwrap();
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();

    client.handle_connect().await;

    let ws_send_handle = tokio::spawn(async move {
        while let Some(bytes) = to_bridge_rx.recv().await {
            if ws_sender
                .send(WsMessage::Binary(bytes.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let ws_recv_handle = tokio::spawn({
        let client = client.clone();
        async move {
            loop {
                match ws_receiver.next().await {
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        client.read_bytes(&bytes).await;
                    }
                    Some(Ok(_)) => {
                        // Protocol-level frames (Ping/Pong/Close) need no
                        // application handling; keep draining.
                    }
                    Some(Err(e)) => {
                        // A transport error (e.g. reset without close handshake
                        // when the peer goes away) IS the disconnect signal for
                        // a client: log it so it is never silent, then fall
                        // through to `handle_disconnect` below.
                        tracing::warn!("WASM bridge WebSocket error: {e:?}");
                        break;
                    }
                    None => break,
                }
            }
            client.handle_disconnect().await;
        }
    });

    (client, ws_send_handle, ws_recv_handle)
}
