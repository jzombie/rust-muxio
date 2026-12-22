// Frame-level keepalive integration tests for the tokio IPC transports
// (issue #141): silent-peer watchdog, idle/busy liveness, disabled-by-
// default, server-initiated close, wedged-handler stall, and the
// application-progress probe gate.
use example_muxio_rpc_service_definition::RpcMethodPrebuffered;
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
            tokio::time::sleep(Duration::from_millis(40)).await;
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

    // Long pauses, each safely inside the 600ms idle window, with marks
    // resumed before the probe would go stale: connection stays up.
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(450)).await;
        probe.mark();
    }
    assert!(client.is_connected());
    assert!(handle.is_connected());
    let response = Echo::call(&*client, b"probe resumed".to_vec())
        .await
        .expect("echo after resumed probe marks");
    assert_eq!(response, b"probe resumed".to_vec());
}

// ---------------------------------------------------------------------------
// Previous-release peer simulation (skew test, issue #141 §4 test 6).
//
// `OldStylePeer` reproduces the pre-keepalive client read loop exactly:
// raw socket chunks go straight into `RpcServiceEndpoint` three-stage
// dispatch — no keepalive filter, no ping answering, no `note_data_frame`.
// If a keepalive-enabled server mishandles such a peer (stream errors,
// phantom requests, false teardown), this is where it shows.
// ---------------------------------------------------------------------------

use muxio_core::rpc::RpcDispatcher;
use muxio_core::rpc::rpc_internals::RpcStreamEvent;
use muxio_rpc_service_caller::dynamic_channel::DynamicChannelType;
use muxio_rpc_service_endpoint::RpcServiceEndpoint;
use muxio_tokio_mpsc_adapter::ChannelEndpointExt;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct OldStylePeer {
    dispatcher: Arc<tokio::sync::Mutex<RpcDispatcher<'static>>>,
    emit_tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl OldStylePeer {
    async fn connect(name: &str) -> (Self, mpsc::UnboundedReceiver<Vec<u8>>) {
        let ns_name = name.to_ns_name::<GenericNamespaced>().unwrap();
        let stream = LocalSocketStream::connect(ns_name)
            .await
            .expect("old-style peer connect");
        let (mut read_half, mut write_half) = tokio::io::split(stream);
        let (emit_tx, mut emit_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(bytes) = emit_rx.recv().await {
                if write_half.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });

        let dispatcher = Arc::new(tokio::sync::Mutex::new(RpcDispatcher::new()));
        let endpoint = Arc::new(RpcServiceEndpoint::<()>::new());
        muxio_ext_test::endpoint_helpers::register_echo_handler(&*endpoint).await;
        let (channel_tx, channel_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        endpoint
            .register_channel_handler(
                muxio_ext_test::endpoint_helpers::MPSC_CHANNEL_METHOD_ID,
                channel_tx,
            )
            .await
            .expect("register channel handler on old peer");

        // Pre-change read loop: no filter — ping frames reach the
        // dispatcher exactly as they did before keepalive existed.
        let reader_dispatcher = dispatcher.clone();
        let reader_endpoint = endpoint.clone();
        let reader_emit = emit_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match read_half.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let tx_clone = reader_emit.clone();
                        let on_emit = move |chunk: &[u8]| {
                            let _ = tx_clone.send(chunk.to_vec());
                        };
                        let requests = {
                            let mut d = reader_dispatcher.lock().await;
                            reader_endpoint
                                .decode_bytes(&mut d, (), &buf[..n], on_emit.clone())
                                .await
                                .unwrap_or_default()
                        };
                        let responses = reader_endpoint.run_handlers((), requests).await;
                        if !responses.is_empty() {
                            let mut d = reader_dispatcher.lock().await;
                            let _ = reader_endpoint.send_responses(&mut d, responses, on_emit);
                        }
                    }
                }
            }
        });

        (
            Self {
                dispatcher,
                emit_tx,
            },
            channel_rx,
        )
    }

    /// Client-initiated prebuffered Echo call, captured via a raw
    /// response handler (the pre-change caller-interface path).
    async fn call_echo(&self, payload: &[u8]) -> Vec<u8> {
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let cap = captured.clone();
        let done_clone = done.clone();
        let tx = self.emit_tx.clone();
        {
            let mut dispatcher = self.dispatcher.lock().await;
            let _encoder = dispatcher
                .call(
                    RpcRequest {
                        rpc_method_id: Echo::METHOD_ID,
                        rpc_param_bytes: None,
                        rpc_prebuffered_payload_bytes: Some(payload.to_vec()),
                        is_finalized: true,
                    },
                    64 * 1024,
                    move |chunk: &[u8]| {
                        let _ = tx.send(chunk.to_vec());
                    },
                    Some(move |event: RpcStreamEvent| match event {
                        RpcStreamEvent::PayloadChunk { bytes, .. } => {
                            cap.lock().unwrap().extend_from_slice(&bytes);
                        }
                        RpcStreamEvent::End { .. } | RpcStreamEvent::Error { .. } => {
                            done_clone.store(true, Ordering::SeqCst);
                        }
                        _ => {}
                    }),
                    false,
                )
                .expect("old peer call");
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !done.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "old peer echo timed out"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        captured.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn previous_release_style_peer_completes_calls_and_streams() {
    // Keepalive-enabled server (default cadence shortened for the test)
    // against a faithful pre-change client.
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = format!("muxio-ipc-keepalive-oldpeer-{n}");
    let listener = bind_listener(&name);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let server = RpcIpcServer::new(Some(event_tx)).with_keepalive_config(Some(fast_config()));
    muxio_ext_test::endpoint_helpers::register_standard_handlers(&*server.endpoint()).await;
    let server = Arc::new(server);
    tokio::spawn(async move {
        let _ = server.serve_with_listener(listener).await;
    });

    let (old_peer, mut channel_rx) = OldStylePeer::connect(&name).await;
    let handle = loop {
        match event_rx.recv().await {
            Some(RpcIpcServerEvent::ClientConnected(h)) => break h,
            _ => continue,
        }
    };

    // 1. Client-initiated call completes (old -> new).
    assert_eq!(
        old_peer.call_echo(b"old hello").await,
        b"old hello".to_vec()
    );
    // 2. Server-initiated call completes (new -> old handler).
    assert_eq!(
        Echo::call(&handle, b"server hello".to_vec())
            .await
            .expect("server-initiated echo to old peer"),
        b"server hello".to_vec()
    );

    // Keep the old peer demonstrably busy with data for over a full
    // idle window while it never answers a single ping: the server
    // must recognize a pre-keepalive peer and degrade (suppress the
    // watchdog) instead of tearing down a healthy connection.
    let started = tokio::time::Instant::now();
    while started.elapsed() < Duration::from_millis(700) {
        assert_eq!(old_peer.call_echo(b"busy".as_ref()).await, b"busy".to_vec());
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // 3. Open a server->old streaming channel and deliver a chunk.
    let (mut encoder, _receiver) = handle
        .call_rpc_streaming(
            RpcRequest {
                rpc_method_id: muxio_ext_test::endpoint_helpers::MPSC_CHANNEL_METHOD_ID,
                rpc_param_bytes: None,
                rpc_prebuffered_payload_bytes: None,
                is_finalized: false,
            },
            DynamicChannelType::Unbounded,
        )
        .await
        .expect("open stream to old peer");
    encoder.write_bytes(b"chunk-1").expect("write chunk-1");
    encoder.flush().expect("flush chunk-1");
    let first = tokio::time::timeout(Duration::from_secs(3), channel_rx.recv())
        .await
        .expect("chunk-1 timed out")
        .expect("channel closed");
    assert_eq!(first, b"chunk-1".to_vec());

    // 4. Go completely silent for over two idle windows with the
    //    stream still open. A non-degrading server would tear this
    //    healthy legacy connection down here.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        handle.is_connected(),
        "legacy peer connection must survive idle after data-proven degradation"
    );
    match tokio::time::timeout(Duration::from_millis(50), event_rx.recv()).await {
        Err(_) => {}
        Ok(Some(RpcIpcServerEvent::ClientDisconnected(_))) => {
            panic!("legacy peer was torn down during idle stream")
        }
        Ok(Some(_)) => {}
        Ok(None) => panic!("event channel closed"),
    }

    // 5. The same open stream still delivers after the idle gap.
    encoder.write_bytes(b"chunk-2").expect("write chunk-2");
    encoder.flush().expect("flush chunk-2");
    let second = tokio::time::timeout(Duration::from_secs(3), channel_rx.recv())
        .await
        .expect("chunk-2 timed out")
        .expect("channel closed");
    assert_eq!(second, b"chunk-2".to_vec());
    encoder.end_stream().expect("end stream");
    drop(encoder);

    // 6. Calls still complete in both directions afterwards.
    assert_eq!(
        old_peer.call_echo(b"old again").await,
        b"old again".to_vec()
    );
    assert_eq!(
        Echo::call(&handle, b"server again".to_vec())
            .await
            .expect("echo after idle legacy stream"),
        b"server again".to_vec()
    );
}
