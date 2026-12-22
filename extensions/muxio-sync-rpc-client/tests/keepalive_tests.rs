//! Frame-level keepalive integration tests for the sync (std-thread)
//! transports: idle liveness, silent-peer watchdogs on both ends,
//! disabled-by-default, and server-initiated close.
use example_muxio_rpc_service_definition::{RpcMethodPrebuffered, prebuffered::Echo};
use muxio_core::keepalive::KeepaliveConfig;
use muxio_core::rpc::RpcRequest;
use muxio_rpc_service::rpc_method_id;
use muxio_rpc_service_caller::RpcServiceCallerInterface;
use muxio_rpc_service_caller::prebuffered::RpcCallPrebuffered;
use muxio_rpc_service_endpoint::RpcServiceEndpointInterface;
use muxio_sync_rpc_client::RpcSyncClient;
use muxio_sync_rpc_server::RpcSyncServer;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const WEDGE_METHOD_ID: u64 = rpc_method_id!("keepalive.sync.test.wedge");

struct DuplexReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buffer: Vec<u8>,
    position: usize,
}

struct DuplexWriter {
    tx: mpsc::Sender<Vec<u8>>,
}
type PipePair = (Box<dyn Read + Send>, Box<dyn Write + Send>);
type DuplexEnds = (PipePair, PipePair);

fn duplex_pair() -> DuplexEnds {
    let (a_to_b_tx, a_to_b_rx) = mpsc::channel::<Vec<u8>>();
    let (b_to_a_tx, b_to_a_rx) = mpsc::channel::<Vec<u8>>();
    (
        (
            Box::new(DuplexReader {
                rx: b_to_a_rx,
                buffer: Vec::new(),
                position: 0,
            }),
            Box::new(DuplexWriter { tx: a_to_b_tx }),
        ),
        (
            Box::new(DuplexReader {
                rx: a_to_b_rx,
                buffer: Vec::new(),
                position: 0,
            }),
            Box::new(DuplexWriter { tx: b_to_a_tx }),
        ),
    )
}

impl Read for DuplexReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.position < self.buffer.len() {
                let n = (self.buffer.len() - self.position).min(buf.len());
                buf[..n].copy_from_slice(&self.buffer[self.position..self.position + n]);
                self.position += n;
                if self.position == self.buffer.len() {
                    self.buffer.clear();
                    self.position = 0;
                }
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buffer = chunk;
                    self.position = 0;
                }
                Err(_) => return Ok(0),
            }
        }
    }
}

impl Write for DuplexWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tx
            .send(buf.to_vec())
            .map(|_| buf.len())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "duplex peer gone"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fast_config() -> KeepaliveConfig {
    KeepaliveConfig::new(Duration::from_millis(50), Duration::from_millis(400))
}

async fn echo_pair_keepalive() -> (Arc<RpcSyncClient>, Arc<RpcSyncServer>) {
    let ((client_read, client_write), (server_read, server_write)) = duplex_pair();
    let setup =
        RpcSyncServer::setup(server_read, server_write).with_keepalive_config(Some(fast_config()));
    setup
        .endpoint()
        .register_prebuffered(Echo::METHOD_ID, |request_bytes, _ctx| async move {
            let request_params = Echo::decode_request(&request_bytes)?;
            let response_bytes = Echo::encode_response(request_params)?;
            Ok(response_bytes)
        })
        .await
        .expect("register Echo");
    let server = setup.start();
    let client =
        RpcSyncClient::new_with_keepalive_config(client_read, client_write, Some(fast_config()));
    (client, server)
}

fn disconnected_flag() -> (
    Arc<Mutex<bool>>,
    impl Fn(muxio_rpc_service_caller::RpcTransportState) + Send + Sync + Clone,
) {
    let fired = Arc::new(Mutex::new(false));
    let clone = fired.clone();
    (fired, move |state| {
        if state == muxio_rpc_service_caller::RpcTransportState::Disconnected {
            *clone.lock().unwrap() = true;
        }
    })
}

async fn wait_until<F: Fn() -> bool>(what: &str, check: F) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn idle_but_alive_peer_stays_connected() {
    let (client, server) = echo_pair_keepalive().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(client.is_connected());
    assert!(server.is_connected());
    let response = Echo::call(&*client, b"still here".to_vec())
        .await
        .expect("echo after idle keepalive");
    assert_eq!(response, b"still here".to_vec());
}

#[tokio::test]
async fn silent_raw_peer_client_watchdog_disconnects() {
    // Server halves held raw: nothing ever reads or writes them.
    let ((client_read, client_write), (_server_read, _server_write)) = duplex_pair();
    let client =
        RpcSyncClient::new_with_keepalive_config(client_read, client_write, Some(fast_config()));
    let (fired, handler) = disconnected_flag();
    client.set_state_change_handler(handler).await;
    assert!(client.is_connected());
    wait_until("client keepalive disconnect", || {
        *fired.lock().unwrap() && !client.is_connected()
    })
    .await;
}

#[tokio::test]
async fn silent_raw_peer_server_watchdog_disconnects() {
    let ((_client_read, _client_write), (server_read, server_write)) = duplex_pair();
    let server = RpcSyncServer::setup(server_read, server_write)
        .with_keepalive_config(Some(fast_config()))
        .start();
    let (fired, handler) = disconnected_flag();
    server.set_state_change_handler(handler).await;
    assert!(server.is_connected());
    wait_until("server keepalive disconnect", || {
        *fired.lock().unwrap() && !server.is_connected()
    })
    .await;
}

#[tokio::test]
async fn opted_out_silent_peer_stays_connected() {
    let ((client_read, client_write), (_server_read, _server_write)) = duplex_pair();
    let client = RpcSyncClient::new_with_keepalive_config(client_read, client_write, None);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(client.is_connected());
}

#[tokio::test]
async fn server_initiated_close_disconnects_both_sides() {
    let ((client_read, client_write), (server_read, server_write)) = duplex_pair();
    let setup = RpcSyncServer::setup(server_read, server_write);
    setup
        .endpoint()
        .register_prebuffered(WEDGE_METHOD_ID, |_bytes, _ctx| async move {
            std::future::pending::<Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>>>()
                .await
        })
        .await
        .expect("register wedge handler");
    let server = setup.start();
    let client = RpcSyncClient::new(client_read, client_write);

    let client_clone = client.clone();
    let pending = tokio::spawn(async move {
        match client_clone
            .call_rpc_buffered::<Vec<u8>, _>(
                RpcRequest {
                    rpc_method_id: WEDGE_METHOD_ID,
                    rpc_param_bytes: None,
                    rpc_prebuffered_payload_bytes: Some(vec![1]),
                    is_finalized: true,
                },
                |bytes| bytes.to_vec(),
            )
            .await
        {
            Ok((_, decoded)) => decoded,
            Err(err) => Err(err),
        }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    server.close();

    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .expect("pending call timed out")
        .expect("pending task panicked");
    assert!(result.is_err(), "pending request must fail on server close");
    assert!(!server.is_connected());
    wait_until("client observes server close", || !client.is_connected()).await;
}

#[tokio::test]
async fn opted_out_server_close_does_not_deadlock() {
    // Regression test for the lost-wakeup race: with keepalive opted
    // out the monitor parks in an unbounded wait, so a `close()`
    // racing the park must still be observed (latched predicate) and
    // tear the server down promptly instead of deadlocking.
    let ((_client_read, _client_write), (server_read, server_write)) = duplex_pair();
    let server = RpcSyncServer::setup(server_read, server_write)
        .without_keepalive()
        .start();
    server.close();
    wait_until("opted-out server close", || !server.is_connected()).await;
}

#[tokio::test]
async fn half_close_eof_still_delivers_queued_response() {
    // Regression test: a peer that writes a request and immediately
    // half-closes (EOF on the server's reader) is still waiting for
    // the response on the other half. Clean-EOF teardown must DRAIN
    // the write queue, not discard it.
    use muxio_core::rpc::RpcDispatcher;
    use muxio_core::rpc::rpc_internals::RpcStreamEvent;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ((client_read, mut client_write), (server_read, server_write)) = duplex_pair();
    let setup = RpcSyncServer::setup(server_read, server_write).without_keepalive();
    setup
        .endpoint()
        .register_prebuffered(Echo::METHOD_ID, |request_bytes, _ctx| async move {
            // Slow enough that the response is queued only after the
            // client's write half is already gone.
            std::thread::sleep(Duration::from_millis(100));
            Ok(request_bytes)
        })
        .await
        .expect("register Echo");
    let _server = setup.start();

    // Build one raw Echo request with a scratch dispatcher.
    let payload: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(AtomicBool::new(false));
    let payload_for_event = payload.clone();
    let done_for_event = done.clone();
    let dispatcher = Arc::new(std::sync::Mutex::new(RpcDispatcher::new()));
    let mut wire = Vec::new();
    {
        let mut guard = dispatcher.lock().unwrap();
        let encoder = guard
            .call(
                RpcRequest {
                    rpc_method_id: Echo::METHOD_ID,
                    rpc_param_bytes: None,
                    rpc_prebuffered_payload_bytes: Some(b"half-close".to_vec()),
                    is_finalized: true,
                },
                1024,
                |bytes: &[u8]| wire.extend_from_slice(bytes),
                Some(move |event: RpcStreamEvent| match event {
                    RpcStreamEvent::PayloadChunk { bytes, .. } => {
                        payload_for_event.lock().unwrap().extend_from_slice(&bytes);
                    }
                    RpcStreamEvent::End { .. } | RpcStreamEvent::Error { .. } => {
                        done_for_event.store(true, Ordering::SeqCst);
                    }
                    _ => {}
                }),
                false,
            )
            .expect("scratch call");
        drop(encoder);
    }

    // Reader thread: feed everything the server writes back into the
    // scratch dispatcher until the server's write half closes.
    let reader_dispatcher = dispatcher.clone();
    let mut client_read = client_read;
    let read_thread = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match client_read.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = reader_dispatcher.lock().unwrap();
                    let _ = guard.read_bytes(&buf[..n]);
                }
            }
        }
    });

    // Write the request, then half-close IMMEDIATELY.
    client_write.write_all(&wire).expect("write request");
    drop(client_write);

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !done.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "response was discarded on half-close EOF"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(payload.lock().unwrap().as_slice(), b"half-close");
    let _ = read_thread.join();
}

#[tokio::test]
async fn progress_and_config_accessors() {
    use muxio_core::keepalive::ProgressProbe;
    use muxio_sync_rpc_server::RpcSyncServerHandle;

    let client_probe = ProgressProbe::new();
    let server_probe = ProgressProbe::new();
    let ((client_read, client_write), (server_read, server_write)) = duplex_pair();
    let setup = RpcSyncServer::setup(server_read, server_write);
    assert!(
        setup.keepalive_config().is_some(),
        "setup must default to keepalive enabled"
    );
    let server = setup
        .with_keepalive_config(Some(fast_config().with_progress(server_probe.clone())))
        .start();
    let client = RpcSyncClient::new_with_keepalive_config(
        client_read,
        client_write,
        Some(fast_config().with_progress(client_probe.clone())),
    );

    assert!(client.progress().is_some());
    let before = client_probe.last_marked();
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.mark_progress();
    assert!(
        client_probe.last_marked() >= before,
        "mark_progress must stamp the shared probe"
    );
    assert_eq!(
        client
            .keepalive_config()
            .expect("client config")
            .ping_interval,
        Duration::from_millis(50)
    );

    assert!(server.progress().is_some());
    assert!(server.keepalive_config().is_some());
    let handle = RpcSyncServerHandle(server.clone());
    assert!(handle.progress().is_some());
    handle.close();
    wait_until("handle close tears the connection down", || {
        !server.is_connected()
    })
    .await;
}

#[tokio::test]
async fn raw_garbage_from_peer_disconnects_client() {
    use muxio_core::frame::FrameKind;

    let ((client_read, client_write), (_server_read, mut server_write)) = duplex_pair();
    let client =
        RpcSyncClient::new_with_keepalive_config(client_read, client_write, Some(fast_config()));
    assert!(client.is_connected());

    // A header claiming ~4 GiB is rejected by the keepalive filter:
    // the client framing-error path tears the connection down.
    let mut garbage = Vec::new();
    garbage.extend_from_slice(&u32::MAX.to_le_bytes());
    garbage.extend_from_slice(&3u32.to_le_bytes());
    garbage.extend_from_slice(&0u32.to_le_bytes());
    garbage.push(FrameKind::Data as u8);
    server_write
        .write_all(&garbage)
        .expect("write garbage framing");
    server_write.flush().expect("flush garbage framing");

    wait_until("client framing-error disconnect", || !client.is_connected()).await;
}
