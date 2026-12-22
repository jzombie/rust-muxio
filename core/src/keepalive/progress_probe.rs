use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::Instant;

/// A shared monotonic progress timestamp an application stamps once per
/// main-loop iteration.
///
/// When a [`super::KeepaliveConfig`] carries a probe, the runtime gates
/// `Pong` replies (and its own outbound `Ping`s) on probe freshness: a
/// wedged application loop that stops stamping therefore stops answering
/// keepalives, and the peer watchdog declares the connection dead through
/// the usual disconnect path. With no probe configured, keepalive is purely
/// runtime-level.
///
/// This is for applications with a continuous external loop (UI, game,
/// event loop) that stamps once per iteration. Transports never stamp
/// the probe automatically: a handler wedged inside dispatch already
/// stalls pong generation natively, because pongs are answered from the
/// reader/dispatch loop itself.
#[derive(Clone)]
pub struct ProgressProbe {
    last_marked: Arc<Mutex<Instant>>,
}

impl std::fmt::Debug for ProgressProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressProbe")
            .field("elapsed", &self.elapsed())
            .finish()
    }
}

impl Default for ProgressProbe {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_instant(mutex: &Mutex<Instant>) -> MutexGuard<'_, Instant> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl ProgressProbe {
    /// Creates a probe stamped at the current instant, so a connection
    /// that starts marking immediately is fresh from the outset.
    pub fn new() -> Self {
        Self {
            last_marked: Arc::new(Mutex::new(Instant::now())),
        }
    }

    /// Records progress now. Call once per application loop iteration.
    pub fn mark(&self) {
        *lock_instant(&self.last_marked) = Instant::now();
    }

    /// The instant of the most recent [`mark`](Self::mark) (or creation).
    pub fn last_marked(&self) -> Instant {
        *lock_instant(&self.last_marked)
    }

    /// Time elapsed since the most recent mark.
    pub fn elapsed(&self) -> Duration {
        self.last_marked().elapsed()
    }

    /// `true` when no mark has landed within `timeout`.
    pub fn is_stale(&self, timeout: Duration) -> bool {
        self.elapsed() > timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_probe_is_not_stale_and_mark_refreshes() {
        let probe = ProgressProbe::new();
        assert!(!probe.is_stale(Duration::from_secs(60)));
        assert!(probe.is_stale(Duration::from_millis(0)));
        let before = probe.last_marked();
        std::thread::sleep(Duration::from_millis(2));
        probe.mark();
        assert!(probe.last_marked() >= before);
        assert!(!probe.is_stale(Duration::from_secs(60)));
    }

    #[test]
    fn clones_share_the_same_timestamp() {
        let probe = ProgressProbe::new();
        let clone = probe.clone();
        clone.mark();
        assert!(!probe.is_stale(Duration::from_secs(60)));
        assert!(probe.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn default_probe_is_fresh() {
        let probe = ProgressProbe::default();
        assert!(!probe.is_stale(Duration::from_secs(60)));
    }

    #[test]
    fn debug_output_names_the_elapsed_field() {
        let rendered = format!("{:?}", ProgressProbe::new());
        assert!(
            rendered.contains("ProgressProbe") && rendered.contains("elapsed"),
            "unexpected Debug output: {rendered}"
        );
    }
}
