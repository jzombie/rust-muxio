// Frame-level keepalive through the WASM client bridge: the bridge
// plays the JS glue role, including the periodic `keepalive_tick`
// driver a browser `setInterval` would provide.
use example_muxio_rpc_service_definition::prebuffered::Echo;
use muxio_core::keepalive::KeepaliveConfig;
use muxio_rpc_service_caller::prebuffered::RpcCallPrebuffered;
use muxio_tokio_rpc_server::RpcServer;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

fn fast_config() -> KeepaliveConfig {
    KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(400))
}

#[tokio::test]
async fn idle_but_alive_over_bridge_stays_connected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_url = format!("ws://{addr}/ws");
    let server = Arc::new(RpcServer::new(None).with_keepalive_config(Some(fast_config())));
    muxio_ext_test::endpoint_helpers::register_standard_handlers(&*server.endpoint()).await;
    let server_clone = server.clone();
    tokio::spawn(async move {
        let _ = server_clone.serve_with_listener(listener).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (client, _send, _recv) =
        muxio_ext_test::wasm_helpers::setup_wasm_client_bridge_with_keepalive(
            &server_url,
            Some(fast_config()),
        )
        .await;

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(client.is_connected());
    let response = Echo::call(&*client, b"wasm keepalive".to_vec())
        .await
        .expect("echo over wasm bridge after idle keepalive");
    assert_eq!(response, b"wasm keepalive".to_vec());
}

#[tokio::test]
async fn silent_raw_server_watchdog_disconnects_bridge_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_url = format!("ws://{addr}/ws");
    tokio::spawn(async move {
        if let Ok((socket, _)) = listener.accept().await
            && let Ok(ws_stream) = tokio_tungstenite::accept_async(socket).await
        {
            let _held = ws_stream;
            std::future::pending::<()>().await;
        }
    });

    let (client, _send, _recv) =
        muxio_ext_test::wasm_helpers::setup_wasm_client_bridge_with_keepalive(
            &server_url,
            Some(fast_config()),
        )
        .await;
    assert!(client.is_connected());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while client.is_connected() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "bridge client watchdog must disconnect a silent raw server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
