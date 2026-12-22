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
