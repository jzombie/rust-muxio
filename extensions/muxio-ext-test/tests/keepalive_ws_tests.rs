// Frame-level keepalive integration tests for the tokio WebSocket
// transports: silent-peer watchdog (both directions), idle liveness,
// disabled-by-default, server-initiated close, wedged handler, and the
// application-progress probe gate.
use example_muxio_rpc_service_definition::prebuffered::Echo;
use muxio_core::keepalive::{KeepaliveConfig, ProgressProbe};
use muxio_core::rpc::RpcRequest;
use muxio_rpc_service::rpc_method_id;
use muxio_rpc_service_caller::RpcServiceCallerInterface;
use muxio_rpc_service_caller::prebuffered::RpcCallPrebuffered;
use muxio_rpc_service_endpoint::RpcServiceEndpointInterface;
use muxio_tokio_rpc_client::RpcClient;
use muxio_tokio_rpc_server::{ConnectionContextHandle, RpcServer, RpcServerEvent};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const WEDGE_METHOD_ID: u64 = rpc_method_id!("keepalive.ws.test.wedge");

fn fast_config() -> KeepaliveConfig {
    KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(400))
}

struct TestServer {
    host: String,
    port: u16,
    events: mpsc::UnboundedReceiver<RpcServerEvent>,
}

async fn start_server(config: Option<KeepaliveConfig>, wedge: bool) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let server = RpcServer::new(Some(event_tx)).with_keepalive_config(config);
    muxio_ext_test::endpoint_helpers::register_standard_handlers(&*server.endpoint()).await;
    if wedge {
        server
            .endpoint()
            .register_prebuffered(WEDGE_METHOD_ID, |_bytes, _ctx| async move {
                std::future::pending::<Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>>>()
                    .await
            })
            .await
            .expect("register wedge handler");
    }
    let server = Arc::new(server);
    tokio::spawn(async move {
        let _ = server.serve_with_listener(listener).await;
    });
    TestServer {
        host: addr.ip().to_string(),
        port: addr.port(),
        events: event_rx,
    }
}

async fn connect_client(server: &TestServer, config: Option<KeepaliveConfig>) -> Arc<RpcClient> {
    RpcClient::new_with_keepalive_config(&server.host, server.port, config)
        .await
        .expect("connect WS client")
}

async fn next_connected(
    events: &mut mpsc::UnboundedReceiver<RpcServerEvent>,
) -> ConnectionContextHandle {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(RpcServerEvent::ClientConnected(handle))) => return handle,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("server event channel closed"),
            Err(_) => panic!("timed out waiting for ClientConnected"),
        }
    }
}

async fn next_disconnect(events: &mut mpsc::UnboundedReceiver<RpcServerEvent>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for ClientDisconnected"
        );
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(RpcServerEvent::ClientDisconnected(_))) => return,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("server event channel closed"),
            Err(_) => panic!("timed out waiting for ClientDisconnected"),
        }
    }
}

async fn pending_wedge_call(
    client: Arc<RpcClient>,
) -> Result<Vec<u8>, muxio_rpc_service::error::RpcServiceError> {
    let (_, decoded) = client
        .call_rpc_buffered::<Vec<u8>, _>(
            RpcRequest {
                rpc_method_id: WEDGE_METHOD_ID,
                rpc_param_bytes: None,
                rpc_prebuffered_payload_bytes: Some(vec![1]),
                is_finalized: true,
            },
            |bytes| bytes.to_vec(),
        )
        .await?;
    decoded
}

#[tokio::test]
async fn idle_but_alive_peer_stays_connected() {
    let mut server = start_server(Some(fast_config()), false).await;
    let client = connect_client(&server, Some(fast_config())).await;
    let handle = next_connected(&mut server.events).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"still here".to_vec())
        .await
        .expect("echo after idle keepalive");
    assert_eq!(response, b"still here".to_vec());
}

#[tokio::test]
async fn silent_raw_peer_watchdog_disconnects() {
    let mut server = start_server(Some(fast_config()), false).await;
    // Raw WebSocket peer that connects and then never polls its socket:
    // no frames, no protocol pongs, socket stays open.
    let url = format!("ws://{}:{}/ws", server.host, server.port);
    let (raw_peer, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect raw peer");
    let handle = next_connected(&mut server.events).await;
    assert!(handle.is_connected());
    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
    drop(raw_peer);
}

#[tokio::test]
async fn silent_raw_server_watchdog_disconnects_client() {
    // Raw WebSocket server that accepts and then never sends anything.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((socket, _)) = listener.accept().await
            && let Ok(ws_stream) = tokio_tungstenite::accept_async(socket).await
        {
            // Hold the stream without ever polling it: total silence
            // with the socket open (half-open).
            let _held = ws_stream;
            std::future::pending::<()>().await;
        }
    });
    let client_config = Some(fast_config());
    let client =
        RpcClient::new_with_keepalive_config(&addr.ip().to_string(), addr.port(), client_config)
            .await
            .expect("connect to raw server");
    assert!(client.is_connected());
    tokio::time::timeout(Duration::from_secs(3), async {
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client watchdog must disconnect a silent raw server");
}

#[tokio::test]
async fn opted_out_silent_peer_stays_connected() {
    // Keepalive explicitly opted out (None): no liveness mechanism at
    // all runs, so a silent peer stays connected indefinitely.
    let mut server = start_server(None, false).await;
    let url = format!("ws://{}:{}/ws", server.host, server.port);
    let (_raw_peer, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect raw peer");
    let handle = next_connected(&mut server.events).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(handle.is_connected());
}

#[tokio::test]
async fn server_initiated_close_disconnects_exactly_once() {
    let mut server = start_server(None, true).await;
    let client = connect_client(&server, None).await;
    let handle = next_connected(&mut server.events).await;

    let pending = tokio::spawn(pending_wedge_call(client.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    handle.close();

    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("pending call timed out")
        .expect("pending task panicked");
    assert!(result.is_err());
    next_disconnect(&mut server.events).await;
    match tokio::time::timeout(Duration::from_millis(300), server.events.recv()).await {
        Err(_) => {}
        Ok(Some(RpcServerEvent::ClientDisconnected(_))) => {
            panic!("duplicate ClientDisconnected")
        }
        Ok(Some(_)) => {}
        Ok(None) => panic!("event channel closed"),
    }
}

#[tokio::test]
async fn wedged_handler_watchdog_disconnects() {
    let mut server = start_server(Some(fast_config()), true).await;
    let client = connect_client(&server, Some(fast_config())).await;
    let handle = next_connected(&mut server.events).await;

    let pending = tokio::spawn(pending_wedge_call(client.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("pending wedged call timed out")
        .expect("pending task panicked");
    assert!(result.is_err());
}

#[tokio::test]
async fn stale_progress_probe_withholds_pongs_and_server_disconnects() {
    let probe = ProgressProbe::new();
    let client_config = Some(fast_config().with_progress(probe.clone()));
    let mut server = start_server(Some(fast_config()), false).await;
    let client = connect_client(&server, client_config).await;
    let handle = next_connected(&mut server.events).await;

    // Healthy phase: regular marks keep pongs flowing.
    let marking = probe.clone();
    let marker = tokio::spawn(async move {
        loop {
            marking.mark();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());

    marker.abort();
    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
}

#[tokio::test]
async fn stale_probe_disconnects_at_slow_cadence() {
    // Regression test for protocol-heartbeat masking: at production
    // ratios (idle_timeout well above any protocol ping interval) a
    // stale client progress probe must still be detected. Frame
    // keepalive is the only liveness signal now, so 1.2s works.
    let slow = KeepaliveConfig::new(Duration::from_millis(200), Duration::from_millis(1200));
    let probe = ProgressProbe::new();
    let client_config = Some(slow.clone().with_progress(probe.clone()));
    let mut server = start_server(Some(slow), false).await;
    let client = connect_client(&server, client_config).await;
    let handle = next_connected(&mut server.events).await;

    let marking = probe.clone();
    let marker = tokio::spawn(async move {
        loop {
            marking.mark();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());

    marker.abort();
    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
}
