//! Blocking-IO primitives shared by the sync transports
//! (`muxio-sync-rpc-client`, `muxio-sync-rpc-server`): a priority
//! write queue drained by a writer thread, and a monitor signal the
//! keepalive/close monitor thread parks on. Kept here — in the
//! runtime-agnostic caller crate both sync transports already depend
//! on — so the condvar synchronization exists in exactly one place.

use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex as StdMutex},
};

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Priority write queue shared by every emit path of one connection.
///
/// Two FIFO deques behind one mutex+condvar: control frames
/// (keepalive `Ping`/`Pong`) always drain ahead of bulk data chunks,
/// so a multi-megabyte streaming backlog cannot delay a pong past the
/// peer's idle timeout (the head-of-line deadlock the async transports
/// solve with a biased priority channel). The writer thread blocks in
/// [`pop`](WriteQueue::pop) with zero idle wakeups.
///
/// Shutdown is split in two, because "peer half-closed its write side"
/// and "connection is dead" must not be conflated:
///
/// - [`finish`](WriteQueue::finish) — clean EOF: stop accepting new
///   items, but drain everything already queued (an RPC response
///   pushed just before the peer's EOF must still reach the pipe)
///   before `pop` returns `None` and the writer drops its half.
/// - [`abort`](WriteQueue::abort) — timeout / framing error / local
///   close / drop: discard pending items and wake the writer to exit
///   immediately.
#[derive(Clone)]
pub struct WriteQueue {
    inner: Arc<(StdMutex<WriteQueueState>, Condvar)>,
}

struct WriteQueueState {
    control: VecDeque<Vec<u8>>,
    data: VecDeque<Vec<u8>>,
    accepting: bool,
    aborted: bool,
}

impl WriteQueue {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((
                StdMutex::new(WriteQueueState {
                    control: VecDeque::new(),
                    data: VecDeque::new(),
                    accepting: true,
                    aborted: false,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn push_data(&self, chunk: Vec<u8>) {
        let mut state = lock(&self.inner.0);
        if !state.accepting || state.aborted {
            return;
        }
        state.data.push_back(chunk);
        self.inner.1.notify_one();
    }

    pub fn push_control(&self, chunk: Vec<u8>) {
        let mut state = lock(&self.inner.0);
        if !state.accepting || state.aborted {
            return;
        }
        state.control.push_back(chunk);
        self.inner.1.notify_one();
    }

    /// Graceful drain: stop accepting new items and wake the writer,
    /// but queued control/data frames are still delivered before
    /// `pop` returns `None`. Used on clean reader EOF (peer
    /// half-closed while our response is in flight). Idempotent; a
    /// prior `abort` wins.
    pub fn finish(&self) {
        let mut state = lock(&self.inner.0);
        state.accepting = false;
        self.inner.1.notify_all();
    }

    /// Abortive close: discard pending items and wake the writer to
    /// exit promptly (dropping the write half so the peer sees EOF).
    /// Used on keepalive timeout, framing errors, server-initiated
    /// close, and client drop. Idempotent; later pushes are dropped.
    pub fn abort(&self) {
        let mut state = lock(&self.inner.0);
        state.accepting = false;
        state.aborted = true;
        state.control.clear();
        state.data.clear();
        self.inner.1.notify_all();
    }

    /// Blocks until an item is available; `None` once finished and
    /// drained, or immediately once aborted. Control items always pop
    /// ahead of data items (FIFO within each class).
    pub fn pop(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.inner.0);
        loop {
            if state.aborted {
                return None;
            }
            if let Some(chunk) = state.control.pop_front() {
                return Some(chunk);
            }
            if let Some(chunk) = state.data.pop_front() {
                return Some(chunk);
            }
            if !state.accepting {
                return None;
            }
            state = self
                .inner
                .1
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

impl Default for WriteQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Monitor-thread signaling: teardown/close notification with a
/// latched predicate under the condvar mutex.
///
/// The predicate (`terminated` / `close_requested`) is what makes
/// lost wakeups impossible: `wait` checks the predicate while holding
/// the lock before parking, and notifiers set the predicate under the
/// same lock — a notification landing between a caller's flag check
/// and `wait` is observed by `wait`'s own check instead of being
/// missed forever (which previously deadlocked `close()` and leaked
/// monitor threads whenever keepalive was disabled and the wait was
/// unbounded). Once latched, every later `wait` returns immediately,
/// which is correct for teardown signals: the monitor's job is over.
#[derive(Clone)]
pub struct MonitorSignal {
    inner: Arc<(StdMutex<SignalState>, Condvar)>,
}

#[derive(Default)]
struct SignalState {
    close_requested: bool,
    terminated: bool,
}

impl MonitorSignal {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((StdMutex::new(SignalState::default()), Condvar::new())),
        }
    }

    /// Latches a close request (and termination) and wakes the monitor
    /// immediately — close latency no longer depends on the keepalive
    /// tick cadence.
    pub fn request_close(&self) {
        let mut state = lock(&self.inner.0);
        state.close_requested = true;
        state.terminated = true;
        self.inner.1.notify_all();
    }

    pub fn close_requested(&self) -> bool {
        lock(&self.inner.0).close_requested
    }

    /// Latches termination and wakes the monitor. Called by teardown
    /// (reader EOF, keepalive timeout, client drop) so a parked
    /// monitor — including one blocked in an unbounded wait with
    /// keepalive disabled — always exits.
    pub fn notify(&self) {
        let mut state = lock(&self.inner.0);
        state.terminated = true;
        self.inner.1.notify_all();
    }

    pub fn is_terminated(&self) -> bool {
        lock(&self.inner.0).terminated
    }

    /// Blocks until notified or `timeout` elapses (`None` = until
    /// notified); returns `true` if termination/close is latched.
    /// The predicate is checked under the lock before parking, so a
    /// notification that raced ahead of this call is never lost.
    /// Spurious wakeups simply return `false` early — callers loop
    /// and recompute their remaining wait from their own deadline.
    pub fn wait(&self, timeout: Option<std::time::Duration>) -> bool {
        let mut state = lock(&self.inner.0);
        if state.terminated || state.close_requested {
            return true;
        }
        match timeout {
            Some(duration) => {
                if duration.is_zero() {
                    return false;
                }
                state = self
                    .inner
                    .1
                    .wait_timeout(state, duration)
                    .unwrap_or_else(|poison| poison.into_inner())
                    .0;
            }
            None => {
                state = self
                    .inner
                    .1
                    .wait(state)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        }
        state.terminated || state.close_requested
    }
}

impl Default for MonitorSignal {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn notify_before_wait_is_not_lost() {
        // The lost-wakeup regression: notify lands before wait parks;
        // wait must observe the latch and return immediately instead
        // of blocking forever (bounded here so a regression fails
        // rather than hangs the suite).
        let signal = MonitorSignal::new();
        signal.notify();
        assert!(signal.wait(None), "latched termination must be observed");
        assert!(signal.wait(Some(Duration::from_secs(60))));
    }

    #[test]
    fn request_close_before_wait_is_not_lost() {
        let signal = MonitorSignal::new();
        signal.request_close();
        assert!(signal.close_requested());
        assert!(signal.wait(None));
    }

    #[test]
    fn wait_times_out_without_notification() {
        let signal = MonitorSignal::new();
        assert!(!signal.wait(Some(Duration::from_millis(1))));
        assert!(!signal.is_terminated());
    }

    #[test]
    fn finish_drains_queued_items_before_none() {
        let queue = WriteQueue::new();
        queue.push_data(b"response".to_vec());
        queue.push_control(b"pong".to_vec());
        queue.finish();
        // Control still drains ahead of data, both delivered, then None.
        assert_eq!(queue.pop().as_deref(), Some(b"pong".as_ref()));
        assert_eq!(queue.pop().as_deref(), Some(b"response".as_ref()));
        assert_eq!(queue.pop(), None);
        // Pushes after finish are dropped.
        queue.push_data(b"late".to_vec());
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn abort_discards_queued_items_immediately() {
        let queue = WriteQueue::new();
        queue.push_data(b"response".to_vec());
        queue.abort();
        assert_eq!(queue.pop(), None);
        // finish after abort does not resurrect anything.
        queue.finish();
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn control_drains_ahead_of_data() {
        let queue = WriteQueue::new();
        queue.push_data(b"data-1".to_vec());
        queue.push_data(b"data-2".to_vec());
        queue.push_control(b"ctrl".to_vec());
        assert_eq!(queue.pop().as_deref(), Some(b"ctrl".as_ref()));
        assert_eq!(queue.pop().as_deref(), Some(b"data-1".as_ref()));
        assert_eq!(queue.pop().as_deref(), Some(b"data-2".as_ref()));
    }

    #[test]
    fn control_pushes_after_finish_or_abort_are_dropped() {
        let finished = WriteQueue::new();
        finished.finish();
        finished.push_control(b"late pong".to_vec());
        assert_eq!(finished.pop(), None);

        let aborted = WriteQueue::new();
        aborted.abort();
        aborted.push_control(b"late pong".to_vec());
        assert_eq!(aborted.pop(), None);
    }

    #[test]
    fn wait_with_zero_timeout_returns_immediately() {
        let signal = MonitorSignal::new();
        assert!(!signal.wait(Some(Duration::ZERO)));
        assert!(!signal.is_terminated());
    }

    #[test]
    fn default_queue_and_signal_behave_like_new() {
        let queue = WriteQueue::default();
        queue.push_data(b"data".to_vec());
        assert_eq!(queue.pop().as_deref(), Some(b"data".as_ref()));

        let signal = MonitorSignal::default();
        assert!(!signal.wait(Some(Duration::ZERO)));
        signal.notify();
        assert!(signal.wait(Some(Duration::ZERO)));
    }
}
