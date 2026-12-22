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
            tokio::time::sleep(Duration::from_millis(15)).await;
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

#[test]
fn server_keepalive_builder_and_setter() {
    let opted_out = RpcServer::new(None).without_keepalive();
    assert!(opted_out.keepalive_config().is_none());

    let mut server = RpcServer::new(None);
    assert!(
        server.keepalive_config().is_some(),
        "keepalive must default to enabled"
    );
    server.set_keepalive_config(Some(fast_config()));
    assert_eq!(
        server.keepalive_config().expect("config set").ping_interval,
        Duration::from_millis(50)
    );
    server.set_keepalive_config(None);
    assert!(server.keepalive_config().is_none());
}

#[tokio::test]
async fn client_and_handle_progress_accessors() {
    let client_probe = ProgressProbe::new();
    let server_probe = ProgressProbe::new();
    let mut server = start_server(
        Some(fast_config().with_progress(server_probe.clone())),
        false,
    )
    .await;
    let client = connect_client(
        &server,
        Some(fast_config().with_progress(client_probe.clone())),
    )
    .await;
    let handle = next_connected(&mut server.events).await;

    assert!(client.progress().is_some());
    let before = client_probe.last_marked();
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.mark_progress();
    assert!(
        client_probe.last_marked() >= before,
        "mark_progress must stamp the shared probe"
    );
    assert!(client.keepalive_config().is_some());
    let rendered = format!("{client:?}");
    assert!(
        rendered.contains("keepalive_ping_outstanding"),
        "Debug output must report outstanding pings: {rendered}"
    );

    assert!(handle.progress().is_some());
    assert!(handle.0.progress().is_some());
    let before = server_probe.last_marked();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle.0.mark_progress();
    assert!(
        server_probe.last_marked() >= before,
        "context mark_progress must stamp the shared probe"
    );
    assert!(handle.is_connected());
}

#[tokio::test]
async fn raw_peer_protocol_frames_and_bad_kind_do_not_disconnect() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::protocol::Message;

    let mut server = start_server(Some(fast_config()), false).await;
    let url = format!("ws://{}:{}/ws", server.host, server.port);
    let (mut raw_peer, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect raw peer");
    let handle = next_connected(&mut server.events).await;

    // Protocol-level frames are not liveness signals and must not
    // tear the connection down; neither must a frame whose kind byte
    // the mux decoder rejects (the reader logs and continues).
    raw_peer
        .send(Message::Ping(vec![1].into()))
        .await
        .expect("send protocol ping");
    raw_peer
        .send(Message::Pong(vec![2].into()))
        .await
        .expect("send protocol pong");
    raw_peer
        .send(Message::Text("hello".into()))
        .await
        .expect("send text");
    let mut bogus_kind = Vec::new();
    bogus_kind.extend_from_slice(&0u32.to_le_bytes());
    bogus_kind.extend_from_slice(&3u32.to_le_bytes());
    bogus_kind.extend_from_slice(&0u32.to_le_bytes());
    bogus_kind.push(0xFF);
    raw_peer
        .send(Message::Binary(bogus_kind.into()))
        .await
        .expect("send bogus-kind frame");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(handle.is_connected());

    raw_peer
        .send(Message::Close(None))
        .await
        .expect("send close");
    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
}

#[tokio::test]
async fn raw_server_garbage_disconnects_client() {
    use futures_util::SinkExt;
    use muxio_core::frame::FrameKind;
    use tokio_tungstenite::tungstenite::protocol::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((socket, _)) = listener.accept().await
            && let Ok(mut ws_stream) = tokio_tungstenite::accept_async(socket).await
        {
            // Protocol noise the client must skip over, then a frame
            // header claiming ~4 GiB that the keepalive filter
            // rejects: the framing-error path disconnects the client.
            let _ = ws_stream.send(Message::Pong(vec![9].into())).await;
            let _ = ws_stream.send(Message::Text("noise".into())).await;
            let mut garbage = Vec::new();
            garbage.extend_from_slice(&u32::MAX.to_le_bytes());
            garbage.extend_from_slice(&3u32.to_le_bytes());
            garbage.extend_from_slice(&0u32.to_le_bytes());
            garbage.push(FrameKind::Data as u8);
            let _ = ws_stream.send(Message::Binary(garbage.into())).await;
            std::future::pending::<()>().await;
        }
    });
    let client = RpcClient::new_with_keepalive_config(
        &addr.ip().to_string(),
        addr.port(),
        Some(fast_config()),
    )
    .await
    .expect("connect to raw server");
    tokio::time::timeout(Duration::from_secs(3), async {
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client must disconnect on the framing error");
}

#[tokio::test]
async fn raw_peer_garbage_framing_disconnects_server_side() {
    use futures_util::SinkExt;
    use muxio_core::frame::FrameKind;
    use tokio_tungstenite::tungstenite::protocol::Message;

    let mut server = start_server(Some(fast_config()), false).await;
    let url = format!("ws://{}:{}/ws", server.host, server.port);
    let (mut raw_peer, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect raw peer");
    let handle = next_connected(&mut server.events).await;

    // A header claiming ~4 GiB is rejected by the server's keepalive
    // filter: the framing-error path closes the connection.
    let mut garbage = Vec::new();
    garbage.extend_from_slice(&u32::MAX.to_le_bytes());
    garbage.extend_from_slice(&3u32.to_le_bytes());
    garbage.extend_from_slice(&0u32.to_le_bytes());
    garbage.push(FrameKind::Data as u8);
    raw_peer
        .send(Message::Binary(garbage.into()))
        .await
        .expect("send garbage framing");
    next_disconnect(&mut server.events).await;
    assert!(!handle.is_connected());
}

#[tokio::test]
async fn dropping_client_without_shutdown_stays_quiet() {
    // The watchdog task holds only a Weak reference: dropping the
    // client (no explicit shutdown) must let it observe the dead
    // client at its next deadline and exit, not panic or hang.
    let server = start_server(Some(fast_config()), false).await;
    let client = connect_client(&server, Some(fast_config())).await;
    assert!(client.is_connected());
    drop(client);
    tokio::time::sleep(Duration::from_millis(600)).await;
}
