//! Frame-level keepalive tests for the WASM client, driven directly
//! (the JS glue is simulated by calling `read_bytes`/`keepalive_tick`
//! and capturing the emit callback).
//!
//! These drive the client through a host tokio runtime, so the whole
//! file is host-only: on `wasm32` targets it compiles to an empty
//! test crate (the tokio dev-dependency is likewise gated to
//! non-WASM targets in Cargo.toml, which is what allows
//! `cargo check --target wasm32-unknown-unknown --tests` to pass).
//! The WASM client itself is still exercised natively here in the
//! host matrix, and its clock path runs on the real WASM target via
//! `muxio-core`'s `wasm_clock` test.
#![cfg(not(target_arch = "wasm32"))]
use muxio_core::frame::{FrameCodec, FrameKind};
use muxio_core::keepalive::{
    KeepaliveConfig, ProgressProbe, encode_keepalive_ping, encode_keepalive_pong,
};
use muxio_rpc_service::rpc_method_id;
use muxio_rpc_service_endpoint::RpcServiceEndpointInterface;
use muxio_wasm_rpc_client::RpcWasmClient;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

type Captured = Arc<Mutex<Vec<Vec<u8>>>>;

fn harness(config: Option<KeepaliveConfig>) -> (Arc<RpcWasmClient>, Captured) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let client = Arc::new(RpcWasmClient::new_with_keepalive_config(
        move |bytes| sink.lock().unwrap().push(bytes),
        config,
    ));
    (client, captured)
}

fn frames(captured: &Captured) -> Vec<(FrameKind, Vec<u8>)> {
    captured
        .lock()
        .unwrap()
        .iter()
        .filter_map(|bytes| FrameCodec::decode(bytes).ok())
        .map(|decoded| (decoded.inner.kind, decoded.inner.payload))
        .collect()
}

fn fast_config() -> KeepaliveConfig {
    KeepaliveConfig::new(Duration::from_millis(10), Duration::from_millis(40))
}

#[tokio::test]
async fn ping_is_answered_with_pong() {
    let (client, captured) = harness(Some(fast_config()));
    client.handle_connect().await;
    client.read_bytes(&encode_keepalive_ping(3)).await;
    let emitted = frames(&captured);
    assert_eq!(
        emitted,
        vec![(FrameKind::Pong, 3u32.to_le_bytes().to_vec())]
    );
}

#[tokio::test]
async fn ping_is_answered_even_when_keepalive_disabled() {
    // A client with keepalive opted out still answers pings from a
    // keepalive-enabled peer, so calls keep working.
    let (client, captured) = harness(None);
    client.handle_connect().await;
    client.read_bytes(&encode_keepalive_ping(5)).await;
    assert_eq!(
        frames(&captured),
        vec![(FrameKind::Pong, 5u32.to_le_bytes().to_vec())]
    );
}

#[tokio::test]
async fn stale_probe_withholds_pong_and_resume_restores_it() {
    let probe = ProgressProbe::new();
    let config = KeepaliveConfig::new(Duration::from_millis(10), Duration::from_millis(30))
        .with_progress(probe.clone());
    let (client, captured) = harness(Some(config));
    client.handle_connect().await;

    // Let the probe go stale without marking.
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.read_bytes(&encode_keepalive_ping(1)).await;
    assert!(
        frames(&captured).is_empty(),
        "stale probe must withhold the pong"
    );

    // Resuming marks restores pong answers.
    probe.mark();
    client.read_bytes(&encode_keepalive_ping(2)).await;
    assert_eq!(
        frames(&captured),
        vec![(FrameKind::Pong, 2u32.to_le_bytes().to_vec())]
    );
}

fn ping_count(captured: &Captured) -> usize {
    frames(captured)
        .iter()
        .filter(|(kind, _)| *kind == FrameKind::Ping)
        .count()
}

#[tokio::test]
async fn tick_emits_ping_after_interval_and_timeout_disconnects() {
    let (client, captured) = harness(Some(fast_config()));
    client.handle_connect().await;
    assert!(client.is_connected());

    // Fresh connection: no ping until the peer has been silent for at
    // least `ping_interval`.
    client.keepalive_tick().await;
    assert_eq!(ping_count(&captured), 0);
    tokio::time::sleep(Duration::from_millis(15)).await;
    client.keepalive_tick().await;
    assert_eq!(
        ping_count(&captured),
        1,
        "first tick after `ping_interval` of silence must emit exactly one Ping"
    );
    // An immediate second tick emits nothing: the ping is outstanding
    // and `ping_interval` has not elapsed.
    client.keepalive_tick().await;
    assert_eq!(ping_count(&captured), 1);

    // Peer stays silent (no inbound frames) past the idle timeout:
    // the timeout wins over any re-probe and disconnects.
    tokio::time::sleep(Duration::from_millis(70)).await;
    client.keepalive_tick().await;
    assert!(
        !client.is_connected(),
        "tick past idle_timeout must run the disconnect path"
    );
    assert_eq!(ping_count(&captured), 1);
}

#[tokio::test]
async fn pong_clears_outstanding_ping() {
    let (client, captured) = harness(Some(fast_config()));
    client.handle_connect().await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    client.keepalive_tick().await;
    // Outstanding ping suppresses a second ping on the next tick.
    client.keepalive_tick().await;
    let pings = frames(&captured)
        .into_iter()
        .filter(|(kind, _)| *kind == FrameKind::Ping)
        .count();
    assert_eq!(pings, 1);

    client
        .read_bytes(&encode_keepalive_pong(0, &0u32.to_le_bytes()))
        .await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    client.keepalive_tick().await;
    let pings = frames(&captured)
        .into_iter()
        .filter(|(kind, _)| *kind == FrameKind::Ping)
        .count();
    assert_eq!(pings, 2, "matching pong must allow the next ping");
}

#[tokio::test]
async fn data_frames_still_route_to_handlers_with_ping_stripped() {
    let (client, captured) = harness(Some(fast_config()));
    let called = Arc::new(AtomicBool::new(false));
    let called_clone = called.clone();
    client
        .get_endpoint()
        .register_prebuffered(
            rpc_method_id!("keepalive.wasm.test.echo"),
            move |request_bytes, _ctx| {
                let called = called_clone.clone();
                async move {
                    called.store(true, Ordering::SeqCst);
                    Ok(request_bytes)
                }
            },
        )
        .await
        .expect("register handler");
    client.handle_connect().await;

    // Build one real RPC request with a scratch dispatcher (client side).
    use muxio_core::rpc::{RpcDispatcher, RpcRequest};
    let mut scratch = RpcDispatcher::new();
    let mut wire = Vec::new();
    let encoder = scratch
        .call(
            RpcRequest {
                rpc_method_id: rpc_method_id!("keepalive.wasm.test.echo"),
                rpc_param_bytes: None,
                rpc_prebuffered_payload_bytes: Some(b"hello".to_vec()),
                is_finalized: true,
            },
            1024,
            |bytes: &[u8]| wire.extend_from_slice(bytes),
            None::<Box<dyn FnMut(muxio_core::rpc::rpc_internals::RpcStreamEvent) + Send>>,
            true,
        )
        .expect("scratch call");
    drop(encoder);

    // Ping frame interleaved in the same chunk must be stripped, data routed.
    wire.splice(0..0, encode_keepalive_ping(9));
    client.read_bytes(&wire).await;
    assert!(called.load(Ordering::SeqCst), "handler must be invoked");
    let emitted = frames(&captured);
    assert!(
        emitted.iter().any(|(kind, _)| *kind == FrameKind::Pong),
        "ping in the chunk must still be answered"
    );
    assert!(
        emitted
            .iter()
            .any(|(kind, _)| matches!(kind, FrameKind::Open | FrameKind::Data | FrameKind::End)),
        "RPC response frames must be emitted"
    );
}

fn build_request(method_id: u64, payload: &[u8]) -> Vec<u8> {
    use muxio_core::rpc::{RpcDispatcher, RpcRequest};
    let mut scratch = RpcDispatcher::new();
    let mut wire = Vec::new();
    let encoder = scratch
        .call(
            RpcRequest {
                rpc_method_id: method_id,
                rpc_param_bytes: None,
                rpc_prebuffered_payload_bytes: Some(payload.to_vec()),
                is_finalized: true,
            },
            1024,
            |bytes: &[u8]| wire.extend_from_slice(bytes),
            None::<Box<dyn FnMut(muxio_core::rpc::rpc_internals::RpcStreamEvent) + Send>>,
            true,
        )
        .expect("scratch call");
    drop(encoder);
    wire
}

#[tokio::test]
async fn wedged_handler_disconnect_releases_gate_for_reconnect() {
    // Regression test: a handler wedged past disconnect must not hold
    // `read_gate` forever — `handle_disconnect`/`handle_connect` bump
    // the generation, the wedged future is dropped, and the SAME
    // client can serve the next connection.
    let (client, captured) = harness(Some(fast_config()));

    // Bytes arriving while disconnected are ignored entirely.
    client.read_bytes(&encode_keepalive_ping(1)).await;
    assert!(
        frames(&captured).is_empty(),
        "disconnected reads must be dropped"
    );

    client
        .get_endpoint()
        .register_prebuffered(
            rpc_method_id!("keepalive.wasm.test.wedge"),
            |_bytes, _ctx| async move {
                std::future::pending::<Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>>>()
                    .await
            },
        )
        .await
        .expect("register wedge handler");
    client
        .get_endpoint()
        .register_prebuffered(
            rpc_method_id!("keepalive.wasm.test.echo"),
            |request_bytes, _ctx| async move { Ok(request_bytes) },
        )
        .await
        .expect("register echo handler");
    client.handle_connect().await;

    let wire = build_request(rpc_method_id!("keepalive.wasm.test.wedge"), b"wedge");
    let wedged_client = client.clone();
    let wedged = tokio::spawn(async move {
        wedged_client.read_bytes(&wire).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !wedged.is_finished(),
        "wedged handler must still be in flight before disconnect"
    );

    // Disconnect must return promptly despite the wedged handler, and
    // the wedged read must be cancelled (gate released).
    client.handle_disconnect().await;
    tokio::time::timeout(Duration::from_secs(1), wedged)
        .await
        .expect("wedged read_bytes must be cancelled on disconnect")
        .expect("wedged read task panicked");
    assert!(!client.is_connected());

    // Reconnect on the same client: reads (and pong answers) work again
    // instead of deadlocking on the dead connection's gate.
    client.handle_connect().await;
    assert!(client.is_connected());
    client.read_bytes(&encode_keepalive_ping(7)).await;
    assert_eq!(
        frames(&captured),
        vec![(FrameKind::Pong, 7u32.to_le_bytes().to_vec())],
        "reconnected client must answer pings again"
    );

    // Full RPC roundtrip on connection #2 from a FRESH dispatcher
    // (new peer, stream ids from zero): the dispatcher was reset on
    // disconnect/connect, so connection #1's orphaned mux/session
    // state cannot collide with or corrupt this exchange. (The ping
    // above never reached the dispatcher — this request does.)
    captured.lock().unwrap().clear();
    let echo_wire = build_request(rpc_method_id!("keepalive.wasm.test.echo"), b"roundtrip");
    tokio::time::timeout(Duration::from_secs(1), client.read_bytes(&echo_wire))
        .await
        .expect("RPC roundtrip on reconnected client deadlocked");
    let emitted = frames(&captured);
    assert!(
        emitted
            .iter()
            .any(|(kind, _)| matches!(kind, FrameKind::Data | FrameKind::End)),
        "reconnected client must complete a full RPC roundtrip: {emitted:?}"
    );
}

#[tokio::test]
async fn stale_handler_completion_after_reconnect_emits_nothing() {
    // A slow handler from connection #1 finishing after reconnect
    // must not emit its response onto connection #2.
    let (client, captured) = harness(Some(fast_config()));
    client
        .get_endpoint()
        .register_prebuffered(
            rpc_method_id!("keepalive.wasm.test.slow"),
            |request_bytes, _ctx| async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                Ok(request_bytes)
            },
        )
        .await
        .expect("register slow handler");
    client.handle_connect().await;

    let wire = build_request(rpc_method_id!("keepalive.wasm.test.slow"), b"stale");
    let slow_client = client.clone();
    let slow_read = tokio::spawn(async move {
        slow_client.read_bytes(&wire).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;

    client.handle_disconnect().await;
    client.handle_connect().await;
    captured.lock().unwrap().clear();

    // Past the slow handler's would-be completion time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    tokio::time::timeout(Duration::from_secs(1), slow_read)
        .await
        .expect("stale read must finish (cancelled)")
        .expect("stale read task panicked");
    assert!(
        frames(&captured).is_empty(),
        "connection #1's stale response must not leak onto connection #2: {:?}",
        frames(&captured)
    );
    assert!(client.is_connected());
}

#[tokio::test]
async fn default_constructor_enables_keepalive_and_accessors() {
    // The plain constructor carries the default cadence (opt-out
    // design), and the progress/config accessors report it honestly.
    let client = RpcWasmClient::new(|_bytes| {});
    let config = client
        .keepalive_config()
        .expect("keepalive must default to enabled");
    assert_eq!(config.ping_interval, Duration::from_secs(5));
    assert_eq!(config.idle_timeout, Duration::from_secs(15));
    assert!(client.progress().is_none());
    client.mark_progress(); // inert without a probe: must not panic

    // With a probe configured, progress() surfaces it and
    // mark_progress() stamps the shared timestamp.
    let probe = ProgressProbe::new();
    let (client, _captured) = harness(Some(fast_config().with_progress(probe.clone())));
    assert!(client.progress().is_some());
    let before = probe.last_marked();
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.mark_progress();
    assert!(
        probe.last_marked() >= before,
        "mark_progress must stamp the shared probe"
    );
}

#[tokio::test]
async fn keepalive_tick_is_inert_when_disconnected_or_disabled() {
    // Never connected: tick returns without emitting or disconnecting.
    let (client, captured) = harness(Some(fast_config()));
    client.keepalive_tick().await;
    assert!(!client.is_connected());
    assert!(frames(&captured).is_empty());

    // Connected but opted out: tick emits nothing and stays connected.
    let (client, captured) = harness(None);
    client.handle_connect().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    client.keepalive_tick().await;
    assert!(client.is_connected());
    assert!(
        frames(&captured).is_empty(),
        "opted-out client must not emit keepalive traffic"
    );
}

#[tokio::test]
async fn framing_error_disconnects_and_double_disconnect_is_idempotent() {
    let (client, _captured) = harness(Some(fast_config()));
    client.handle_connect().await;

    // A header claiming ~4 GiB is rejected by the keepalive filter:
    // the framing-error path runs the disconnect teardown.
    let mut garbage = Vec::new();
    garbage.extend_from_slice(&u32::MAX.to_le_bytes());
    garbage.extend_from_slice(&3u32.to_le_bytes());
    garbage.extend_from_slice(&0u32.to_le_bytes());
    garbage.push(FrameKind::Data as u8);
    client.read_bytes(&garbage).await;
    assert!(!client.is_connected(), "framing error must disconnect");

    // A second disconnect is a no-op (already-disconnected guard).
    client.handle_disconnect().await;
    assert!(!client.is_connected());
}
