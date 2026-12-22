// Frame-level keepalive integration tests for the tokio IPC transports
// (issue #141): silent-peer watchdog, idle/busy liveness, disabled-by-
// default, server-initiated close, wedged-handler stall, and the
// application-progress probe gate.
use example_muxio_rpc_service_definition::prebuffered::Echo;
use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName, tokio::prelude::*};
use muxio_core::keepalive::{KeepaliveConfig, ProgressProbe};
use muxio_core::rpc::RpcRequest;
use muxio_rpc_service::rpc_method_id;
use muxio_rpc_service_caller::RpcServiceCallerInterface;
use muxio_rpc_service_caller::prebuffered::RpcCallPrebuffered;
use muxio_rpc_service_endpoint::RpcServiceEndpointInterface;
use muxio_tokio_rpc_ipc_client::RpcIpcClient;
use muxio_tokio_rpc_ipc_server::{RpcIpcConnectionContextHandle, RpcIpcServer, RpcIpcServerEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

static COUNTER: AtomicU64 = AtomicU64::new(0);

const WEDGE_METHOD_ID: u64 = rpc_method_id!("keepalive.test.wedge");

fn fast_config() -> KeepaliveConfig {
    KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(400))
}

fn bind_listener(name: &str) -> interprocess::local_socket::tokio::Listener {
    let ns_name = name
        .to_ns_name::<GenericNamespaced>()
        .expect("valid IPC socket name");
    ListenerOptions::new()
        .name(ns_name)
        .try_overwrite(true)
        .create_tokio()
        .expect("bind IPC listener")
}

struct TestServer {
    events: mpsc::UnboundedReceiver<RpcIpcServerEvent>,
}

/// Starts a server and connects one real client, returning the server
/// handle for the connection. The ClientConnected event is consumed here.
async fn start_connected(
    config: Option<KeepaliveConfig>,
    client_config: Option<KeepaliveConfig>,
    wedge: bool,
) -> (TestServer, Arc<RpcIpcClient>, RpcIpcConnectionContextHandle) {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-{n}");
    let listener = bind_listener(&name);
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let server = RpcIpcServer::new(Some(event_tx)).with_keepalive_config(config);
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

    let client = RpcIpcClient::new_with_keepalive_config(&name, client_config)
        .await
        .expect("connect IPC client");
    let mut events = event_rx;
    let handle = loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(RpcIpcServerEvent::ClientConnected(handle))) => break handle,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("server event channel closed"),
            Err(_) => panic!("timed out waiting for ClientConnected"),
        }
    };
    (TestServer { events }, client, handle)
}

async fn next_disconnect(
    events: &mut mpsc::UnboundedReceiver<RpcIpcServerEvent>,
    within: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for ClientDisconnected"
        );
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(RpcIpcServerEvent::ClientDisconnected(conn_id))) => return conn_id,
            Ok(Some(RpcIpcServerEvent::ClientConnected(_))) => continue,
            Ok(None) => panic!("server event channel closed"),
            Err(_) => panic!("timed out waiting for ClientDisconnected"),
        }
    }
}

async fn pending_wedge_call(
    client: Arc<RpcIpcClient>,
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
async fn silent_raw_peer_watchdog_disconnects() {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-silent-{n}");
    let listener = bind_listener(&name);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let server = RpcIpcServer::new(Some(event_tx)).with_keepalive_config(Some(fast_config()));
    let server = Arc::new(server);
    tokio::spawn(async move {
        let _ = server.serve_with_listener(listener).await;
    });

    // Raw peer: completes the connection, then goes completely silent
    // (half-open: socket open, no FIN, no frames, never reads pings).
    let ns_name = name.to_ns_name::<GenericNamespaced>().unwrap();
    let _raw_peer = LocalSocketStream::connect(ns_name)
        .await
        .expect("connect raw peer");
    let handle = match event_rx.recv().await {
        Some(RpcIpcServerEvent::ClientConnected(h)) => h,
        _ => panic!("expected ClientConnected"),
    };
    assert!(handle.is_connected());

    let conn_id = next_disconnect(&mut event_rx, Duration::from_secs(3)).await;
    assert_eq!(conn_id, handle.0.conn_id);
    assert!(
        !handle.is_connected(),
        "server handle must flip disconnected after watchdog teardown"
    );
}

#[tokio::test]
async fn constructors_enable_keepalive_by_default() {
    // Opt-out design: plain constructors carry the default cadence, so
    // connection state is reliable without any configuration.
    let server = RpcIpcServer::new(None);
    let config = server
        .keepalive_config()
        .expect("server keepalive must default to enabled");
    assert_eq!(config.ping_interval, Duration::from_secs(5));
    assert_eq!(config.idle_timeout, Duration::from_secs(15));
    let opted_out = RpcIpcServer::new(None).without_keepalive();
    assert!(opted_out.keepalive_config().is_none());
}

#[tokio::test]
async fn idle_but_alive_peer_stays_connected() {
    let (_server, client, handle) =
        start_connected(Some(fast_config()), Some(fast_config()), false).await;
    // No traffic except keepalive for well beyond one idle window.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"still here".to_vec())
        .await
        .expect("echo after idle keepalive");
    assert_eq!(response, b"still here".to_vec());
}

#[tokio::test]
async fn busy_peer_stays_connected_on_data_frames() {
    let (mut server, client, handle) = start_connected(Some(fast_config()), None, false).await;
    let started = tokio::time::Instant::now();
    // Continuous data frames for longer than the idle timeout.
    while started.elapsed() < Duration::from_millis(900) {
        let response = Echo::call(&*client, b"busy".to_vec())
            .await
            .expect("echo while busy");
        assert_eq!(response, b"busy".to_vec());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(client.is_connected());
    assert!(handle.is_connected());
    // No disconnect event may have fired.
    match tokio::time::timeout(Duration::from_millis(100), server.events.recv()).await {
        Err(_) => {}
        Ok(Some(event)) => panic!(
            "unexpected event while busy: {}",
            matches!(event, RpcIpcServerEvent::ClientDisconnected(_))
        ),
        Ok(None) => panic!("event channel closed"),
    }
}

#[tokio::test]
async fn opted_out_silent_peer_stays_connected() {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-disabled-{n}");
    let listener = bind_listener(&name);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let server = RpcIpcServer::new(Some(event_tx)).without_keepalive();
    let server = Arc::new(server);
    tokio::spawn(async move {
        let _ = server.serve_with_listener(listener).await;
    });
    let ns_name = name.to_ns_name::<GenericNamespaced>().unwrap();
    let _raw_peer = LocalSocketStream::connect(ns_name)
        .await
        .expect("connect raw peer");
    let handle = loop {
        match event_rx.recv().await {
            Some(RpcIpcServerEvent::ClientConnected(h)) => break h,
            _ => continue,
        }
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        handle.is_connected(),
        "opted-out keepalive must not tear down a silent peer"
    );
}

#[tokio::test]
async fn keepalive_server_with_opted_out_client_completes_calls() {
    // Skew/graceful-upgrade path: an opted-out (keepalive-disabled) client
    // against a keepalive-enabled server still completes calls and
    // stays connected, because pings are answered whenever received.
    let (_server, client, handle) = start_connected(Some(fast_config()), None, false).await;
    let response = Echo::call(&*client, b"skew".to_vec())
        .await
        .expect("echo with default client");
    assert_eq!(response, b"skew".to_vec());
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"skew again".to_vec())
        .await
        .expect("echo after idle with default client");
    assert_eq!(response, b"skew again".to_vec());
}

#[tokio::test]
async fn server_initiated_close_disconnects_exactly_once() {
    // Close must work even with keepalive fully disabled.
    let (mut server, client, handle) = start_connected(None, None, true).await;
    let pending = tokio::spawn(pending_wedge_call(client.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    handle.close();

    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("pending call timed out")
        .expect("pending task panicked");
    assert!(result.is_err(), "pending request must fail on server close");
    assert!(!client.is_connected());
    assert!(!handle.is_connected());

    let _ = next_disconnect(&mut server.events, Duration::from_secs(3)).await;
    // Exactly one ClientDisconnected: drain briefly and assert silence.
    match tokio::time::timeout(Duration::from_millis(300), server.events.recv()).await {
        Err(_) => {}
        Ok(Some(RpcIpcServerEvent::ClientDisconnected(_))) => {
            panic!("duplicate ClientDisconnected event")
        }
        Ok(Some(_)) => {}
        Ok(None) => panic!("event channel closed"),
    }
}

#[tokio::test]
async fn wedged_handler_stalls_pongs_and_watchdog_disconnects() {
    let (mut server, client, handle) =
        start_connected(Some(fast_config()), Some(fast_config()), true).await;
    let pending = tokio::spawn(pending_wedge_call(client.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let _ = next_disconnect(&mut server.events, Duration::from_secs(3)).await;
    assert!(!handle.is_connected());

    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("pending wedged call timed out")
        .expect("pending task panicked");
    assert!(
        result.is_err(),
        "wedged pending request must fail on teardown"
    );
    assert!(!client.is_connected());
}

#[tokio::test]
async fn stale_progress_probe_withholds_pongs_and_server_disconnects() {
    let probe = ProgressProbe::new();
    let client_config = Some(
        KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(500))
            .with_progress(probe.clone()),
    );
    let (mut server, client, handle) =
        start_connected(Some(fast_config()), client_config, false).await;

    // Application loop stamps regularly: connection stays up.
    let marking_probe = probe.clone();
    let marker = tokio::spawn(async move {
        loop {
            marking_probe.mark();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());

    // Application loop wedges outside muxio: marks stop, pongs stop,
    // server watchdog tears the connection down.
    marker.abort();
    let _ = next_disconnect(&mut server.events, Duration::from_secs(3)).await;
    assert!(!handle.is_connected());
}

#[tokio::test]
async fn resumed_progress_probe_before_timeout_keeps_alive() {
    let probe = ProgressProbe::new();
    let config = || KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(600));
    let client_config = Some(config().with_progress(probe.clone()));
    let (_server, client, handle) = start_connected(Some(config()), client_config, false).await;

    // Long pauses, each safely inside the peer's 600ms idle window. After
    // each pause, stamping resumes periodically for 120ms, longer than
    // the 50ms ping cadence, so at least two server pings land while the
    // probe is fresh and refresh the peer well inside its window. A
    // single point-in-time mark would leave a freshness window exactly
    // one ping wide and race the next ping's arrival jitter.
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(450)).await;
        for _ in 0..8 {
            probe.mark();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"probe resumed".to_vec())
        .await
        .expect("echo after resumed probe marks");
    assert_eq!(response, b"probe resumed".to_vec());
}

#[tokio::test]
async fn tight_ping_interval_config_stays_connected() {
    // Regression for fixed-period watchdog aliasing: with
    // `ping_interval (100ms) < idle_timeout (150ms) < 2 * ping_interval`,
    // a fixed tick at the old `tick_duration` (75ms) would observe
    // Idle at 75ms and TimedOut at 150ms having sent zero pings. The
    // deadline-driven watchdogs ping at 100ms instead, well inside
    // the 150ms window, on both ends.
    let config = || KeepaliveConfig::new(Duration::from_millis(100), Duration::from_millis(150));
    let (_server, client, handle) = start_connected(Some(config()), Some(config()), false).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"tight config".to_vec())
        .await
        .expect("echo after idle period under tight ping/idle config");
    assert_eq!(response, b"tight config".to_vec());
}

#[test]
fn server_set_keepalive_config_applies() {
    let mut server = RpcIpcServer::new(None);
    server.set_keepalive_config(Some(fast_config()));
    assert_eq!(
        server.keepalive_config().expect("config set").ping_interval,
        Duration::from_millis(50)
    );
    server.set_keepalive_config(None);
    assert!(server.keepalive_config().is_none());
}

#[test]
fn fabricated_connection_context_accessors() {
    use muxio_core::rpc::RpcDispatcher;
    use muxio_tokio_rpc_ipc_server::{RpcIpcConnectionContext, RpcIpcConnectionContextHandle};
    use std::sync::atomic::AtomicBool;

    let probe = ProgressProbe::new();
    let (write_tx, _write_rx) = mpsc::unbounded_channel();
    let context = RpcIpcConnectionContext::new(
        write_tx.clone(),
        7,
        Arc::new(AtomicBool::new(true)),
        Arc::new(tokio::sync::Mutex::new(RpcDispatcher::new())),
        Some(fast_config().with_progress(probe.clone())),
    );
    assert!(context.progress().is_some());
    let before = probe.last_marked();
    std::thread::sleep(Duration::from_millis(20));
    context.mark_progress();
    assert!(
        probe.last_marked() >= before,
        "mark_progress must stamp the shared probe"
    );
    context.close();

    let handle = RpcIpcConnectionContextHandle(Arc::new(context));
    assert!(handle.progress().is_some());
    handle.close();

    // Without a probe in the config, progress accessors are inert.
    let bare = RpcIpcConnectionContext::new(
        write_tx,
        8,
        Arc::new(AtomicBool::new(true)),
        Arc::new(tokio::sync::Mutex::new(RpcDispatcher::new())),
        None,
    );
    assert!(bare.progress().is_none());
    bare.mark_progress();
}

#[tokio::test]
async fn client_and_handle_progress_accessors() {
    let client_probe = ProgressProbe::new();
    let server_probe = ProgressProbe::new();
    let (_server, client, handle) = start_connected(
        Some(fast_config().with_progress(server_probe.clone())),
        Some(fast_config().with_progress(client_probe.clone())),
        false,
    )
    .await;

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

fn garbage_header() -> Vec<u8> {
    use muxio_core::frame::FrameKind;
    let mut garbage = Vec::new();
    garbage.extend_from_slice(&u32::MAX.to_le_bytes());
    garbage.extend_from_slice(&3u32.to_le_bytes());
    garbage.extend_from_slice(&0u32.to_le_bytes());
    garbage.push(FrameKind::Data as u8);
    garbage
}

#[tokio::test]
async fn raw_peer_garbage_framing_disconnects() {
    use tokio::io::AsyncWriteExt;

    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-garbage-{n}");
    let listener = bind_listener(&name);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let server = RpcIpcServer::new(Some(event_tx)).with_keepalive_config(Some(fast_config()));
    let server = Arc::new(server);
    tokio::spawn(async move {
        let _ = server.serve_with_listener(listener).await;
    });

    let ns_name = name.to_ns_name::<GenericNamespaced>().unwrap();
    let mut raw_peer = LocalSocketStream::connect(ns_name)
        .await
        .expect("connect raw peer");
    let _handle = match event_rx.recv().await {
        Some(RpcIpcServerEvent::ClientConnected(h)) => h,
        _ => panic!("expected ClientConnected"),
    };

    // A header claiming ~4 GiB is rejected by the keepalive filter:
    // the server framing-error path disconnects the peer.
    raw_peer
        .write_all(&garbage_header())
        .await
        .expect("write garbage framing");
    raw_peer.flush().await.expect("flush garbage framing");
    next_disconnect(&mut event_rx, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn silent_raw_server_watchdog_disconnects_client() {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-silent-srv-{n}");
    let listener = bind_listener(&name);
    tokio::spawn(async move {
        if let Ok(_stream) = listener.accept().await {
            // Hold the stream without ever reading or writing: total
            // silence with the socket open (half-open).
            std::future::pending::<()>().await;
        }
    });

    let client = RpcIpcClient::new_with_keepalive_config(&name, Some(fast_config()))
        .await
        .expect("connect to raw server");
    tokio::time::timeout(Duration::from_secs(3), async {
        while client.is_connected() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client watchdog must disconnect a silent raw server");
}

#[tokio::test]
async fn garbage_raw_server_framing_disconnects_client() {
    use tokio::io::AsyncWriteExt;

    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-garbage-srv-{n}");
    let listener = bind_listener(&name);
    tokio::spawn(async move {
        if let Ok(mut stream) = listener.accept().await {
            let _ = stream.write_all(&garbage_header()).await;
            let _ = stream.flush().await;
            std::future::pending::<()>().await;
        }
    });

    let client = RpcIpcClient::new_with_keepalive_config(&name, Some(fast_config()))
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
