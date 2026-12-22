//! Frame-level keepalive tests for the WASM client, driven directly
//! (the JS glue is simulated by calling `read_bytes`/`keepalive_tick`
//! and capturing the emit callback).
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
    // Interop: a default-constructed client still answers pings from a
    // keepalive-enabled peer, so skew does not break calls.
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

#[tokio::test]
async fn tick_emits_ping_and_timeout_disconnects() {
    let (client, captured) = harness(Some(fast_config()));
    client.handle_connect().await;
    assert!(client.is_connected());

    // No ping until the peer has been silent for `ping_interval`.
    client.keepalive_tick().await;
    assert_eq!(
        frames(&captured)
            .iter()
            .filter(|(kind, _)| *kind == FrameKind::Ping)
            .count(),
        0,
        "a fresh connection must not ping immediately"
    );
    tokio::time::sleep(Duration::from_millis(15)).await;
    client.keepalive_tick().await;
    assert_eq!(
        frames(&captured)
            .iter()
            .filter(|(kind, _)| *kind == FrameKind::Ping)
            .count(),
        1,
        "first tick after `ping_interval` of silence must emit exactly one Ping"
    );

    // Peer stays silent (no inbound frames) past the idle timeout.
    tokio::time::sleep(Duration::from_millis(70)).await;
    client.keepalive_tick().await;
    assert!(
        !client.is_connected(),
        "tick past idle_timeout must run the disconnect path"
    );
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
