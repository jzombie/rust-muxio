use tokio::sync::mpsc;

/// Spawn a background task that drains an unbounded mpsc channel,
/// calling `handler` for each received message.
///
/// The handler receives each message and returns a future.  When the
/// future returns `Err(())` the loop exits.
///
/// # Why unbounded?
///
/// A bounded channel would push backpressure into the emit closure, which
/// is called synchronously from `write_bytes` inside `FrameStreamEncoder`.
/// Making the emit closure async would stall the producer (e.g. a PTY
/// reader) whenever the I/O task falls behind — and because there's one
/// channel per **connection**, that stall blocks **all** streams on that
/// connection, not just the slow one.
///
/// # How to fix properly
///
/// Per-stream byte budgets in `FrameStreamEncoder`.  When a stream exceeds
/// its budget, `write_bytes` queues the frame locally instead of emitting
/// it — other streams' frames still pass through the unbounded channel
/// unaffected.  The framing layer already has `stream_id` on every frame;
/// the missing piece is:
///
/// 1. A per-stream credit counter in `RpcSession` or `FrameStreamEncoder`.
/// 2. A `WINDOW_UPDATE`-style message type so the receiver can grant more
///    credits when it has consumed data.
/// 3. A queue in the encoder for frames that couldn't be sent yet.
///
/// Simply switching this channel to bounded will cause latency spikes and
/// can hang the producer under load — do not do it without adding
/// per-stream budgets first.
pub fn spawn_write_loop<M, F, Fut>(
    handler: F,
) -> (mpsc::UnboundedSender<M>, tokio::task::JoinHandle<()>)
where
    M: Send + 'static,
    F: Fn(M) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), ()>> + Send,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<M>();

    let handle = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if handler(msg).await.is_err() {
                break;
            }
        }
    });

    (tx, handle)
}

/// Like [`spawn_write_loop`], but with two queues: bulk data and
/// priority control traffic (keepalive `Ping`/`Pong`, close frames).
/// The writer drains the control queue first (biased `select!`), so a
/// backlog of bulk streaming chunks in the data queue cannot delay a
/// 17-byte pong past the peer's idle timeout — the head-of-line
/// deadlock where each side waits on the other's queued control frame.
/// Returns `(data_tx, control_tx, handle)`; the loop exits when both
/// senders are dropped or the handler reports an error.
pub fn spawn_priority_write_loop<M, F, Fut>(
    handler: F,
) -> (
    mpsc::UnboundedSender<M>,
    mpsc::UnboundedSender<M>,
    tokio::task::JoinHandle<()>,
)
where
    M: Send + 'static,
    F: Fn(M) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), ()>> + Send,
{
    let (data_tx, mut data_rx) = mpsc::unbounded_channel::<M>();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<M>();

    let handle = tokio::spawn(async move {
        // Manual biased poll of both receivers (control first):
        // `tokio::select!` would require the `macros` feature, which
        // this runtime-agnostic crate deliberately does not enable.
        enum Next<M> {
            Item(M),
            Retry,
            Closed,
        }
        let mut data_open = true;
        let mut control_open = true;
        while data_open || control_open {
            let next = std::future::poll_fn(|cx| {
                use std::task::Poll;
                if control_open {
                    match control_rx.poll_recv(cx) {
                        Poll::Ready(Some(msg)) => return Poll::Ready(Next::Item(msg)),
                        Poll::Ready(None) => {
                            control_open = false;
                            if !data_open {
                                return Poll::Ready(Next::Closed);
                            }
                            // Fall through and poll data in this call;
                            // if data is also pending-empty the
                            // waker registration below keeps us parked.
                        }
                        Poll::Pending => {}
                    }
                }
                if data_open {
                    match data_rx.poll_recv(cx) {
                        Poll::Ready(Some(msg)) => return Poll::Ready(Next::Item(msg)),
                        Poll::Ready(None) => {
                            data_open = false;
                            return Poll::Ready(if control_open {
                                Next::Retry
                            } else {
                                Next::Closed
                            });
                        }
                        Poll::Pending => {}
                    }
                }
                if !control_open && !data_open {
                    Poll::Ready(Next::Closed)
                } else {
                    Poll::Pending
                }
            })
            .await;
            match next {
                Next::Item(msg) => {
                    if handler(msg).await.is_err() {
                        break;
                    }
                }
                Next::Retry | Next::Closed => {}
            }
        }
    });

    (data_tx, control_tx, handle)
}
