use std::time::Duration;

use super::ProgressProbe;

/// Default interval between keepalive `Ping` frames (mirrors the
/// long-standing WebSocket transport heartbeat cadence).
pub const DEFAULT_KEEPALIVE_PING_INTERVAL: Duration = Duration::from_secs(5);

/// Default silence window after which a keepalive-enabled peer is declared
/// dead. See the suspend/resume guidance on [`KeepaliveConfig`].
pub const DEFAULT_KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Transport keepalive configuration shared by every transport
/// runtime (tokio IPC, WebSocket, sync, and WASM clients). Every
/// transport constructor enables it by default
/// ([`KeepaliveConfig::default()`]); pass `None` to the
/// `*_with_keepalive_config` constructors (or `without_keepalive()` on
/// servers) to opt out.
///
/// Each connection endpoint:
///
/// - refreshes a per-connection `last_seen` timestamp on **any** inbound
///   frame (data frames count as liveness, so busy connections need no
///   pings),
/// - sends `Ping` frames through the connection's existing write path
///   only once the peer has been silent for `ping_interval` (busy
///   connections therefore emit no pings), at most one ping per
///   `ping_interval`,
/// - answers inbound `Ping` frames with `Pong` from the reader/dispatch
///   loop itself — never from a detached task — so a handler wedged inside
///   dispatch stalls pong generation and the peer watchdog fires,
/// - tears the connection down through the exact same path as EOF when no
///   frame has arrived for `idle_timeout`, or when an outstanding ping
///   has gone unanswered for `idle_timeout` even while data frames keep
///   arriving (pending requests fail and the transport's usual
///   disconnect event fires, e.g. `ClientDisconnected`).
///
/// `idle_timeout` should be generous — tens of seconds minimum in
/// production. A laptop that suspends mid-session can reconnect at the
/// application layer; a false transport teardown is recoverable, a
/// permanent ghost connection is not. All timing uses a monotonic
/// instant (`Performance.now()` on WASM, `std` elsewhere), so
/// wall-clock adjustments never trigger or suppress a timeout.
#[derive(Clone, Debug)]
pub struct KeepaliveConfig {
    /// How often a `Ping` frame is sent when no ping is outstanding.
    pub ping_interval: Duration,
    /// Silence window: no inbound frame for longer than this tears the
    /// connection down.
    pub idle_timeout: Duration,
    /// Optional application-progress probe. When set, `Pong` replies (and
    /// outbound pings) are gated on probe freshness; see
    /// [`ProgressProbe`].
    pub progress: Option<ProgressProbe>,
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_KEEPALIVE_PING_INTERVAL,
            DEFAULT_KEEPALIVE_IDLE_TIMEOUT,
        )
    }
}

impl KeepaliveConfig {
    /// Creates a runtime-level keepalive configuration (no progress probe).
    ///
    /// # Panics
    ///
    /// Panics if either duration is zero, if `idle_timeout` does not
    /// exceed `ping_interval`, or if the gap between them is under
    /// 2ms — a ping sent at `ping_interval` must leave at least 1ms
    /// of RTT headroom before the idle timeout (matching the 1ms
    /// floor in [`tick_duration`](Self::tick_duration)).
    pub fn new(ping_interval: Duration, idle_timeout: Duration) -> Self {
        assert!(
            !ping_interval.is_zero(),
            "keepalive ping_interval must be non-zero"
        );
        assert!(
            !idle_timeout.is_zero(),
            "keepalive idle_timeout must be non-zero"
        );
        assert!(
            idle_timeout > ping_interval,
            "keepalive idle_timeout ({idle_timeout:?}) must exceed ping_interval ({ping_interval:?})"
        );
        assert!(
            idle_timeout.saturating_sub(ping_interval) >= Duration::from_millis(2),
            "keepalive idle_timeout ({idle_timeout:?}) leaves too little room after ping_interval ({ping_interval:?}): need a gap of at least 2ms between them"
        );
        Self {
            ping_interval,
            idle_timeout,
            progress: None,
        }
    }

    /// Attaches an application-progress probe (see [`ProgressProbe`]).
    pub fn with_progress(mut self, probe: ProgressProbe) -> Self {
        self.progress = Some(probe);
        self
    }

    /// How often a fixed-rate external driver should poll `tick`: the
    /// WASM host glue (`setInterval`) is the only such driver — the
    /// in-process transports sleep until
    /// [`KeepaliveState::next_deadline`](super::KeepaliveState::next_deadline)
    /// instead. The bound leaves half the ping-to-timeout gap after the
    /// latest possible ping for its pong to return, so a fixed poller
    /// always emits a ping before the idle timeout can fire.
    pub fn tick_duration(&self) -> Duration {
        let rtt_headroom = self.idle_timeout.saturating_sub(self.ping_interval) / 2;
        std::cmp::min(self.ping_interval, rtt_headroom).max(Duration::from_millis(1))
    }

    /// `true` when a progress probe is configured and has not been stamped
    /// within `idle_timeout`.
    pub fn progress_is_stale(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|probe| probe.is_stale(self.idle_timeout))
    }

    /// Whether an inbound `Ping` should be answered with a `Pong` right
    /// now. With no probe this is always `true`; with a probe it is `true`
    /// only while the application is demonstrably making progress.
    pub fn should_answer_ping(&self) -> bool {
        !self.progress_is_stale()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_documented_cadence() {
        let config = KeepaliveConfig::default();
        assert_eq!(config.ping_interval, Duration::from_secs(5));
        assert_eq!(config.idle_timeout, Duration::from_secs(15));
        assert!(config.progress.is_none());
        assert!(config.should_answer_ping());
    }

    #[test]
    fn tick_duration_bounds() {
        let config = KeepaliveConfig::new(Duration::from_secs(5), Duration::from_secs(15));
        assert_eq!(config.tick_duration(), Duration::from_secs(5));
        let config = KeepaliveConfig::new(Duration::from_secs(10), Duration::from_secs(15));
        assert_eq!(
            config.tick_duration(),
            Duration::from_millis(2500),
            "half the ping-to-timeout gap bounds the tick, so a ping is always emitted with RTT headroom before the timeout"
        );
        let config = KeepaliveConfig::new(Duration::from_millis(100), Duration::from_millis(150));
        assert_eq!(config.tick_duration(), Duration::from_millis(25));
    }

    #[test]
    #[should_panic(expected = "must exceed ping_interval")]
    fn rejects_timeout_not_exceeding_ping() {
        let _ = KeepaliveConfig::new(Duration::from_secs(15), Duration::from_secs(15));
    }

    #[test]
    #[should_panic(expected = "too little room")]
    fn rejects_gap_too_tight_for_a_reply() {
        // idle (11ms) - ping (10ms) = 1ms < 2ms, and idle < 2 * ping.
        let _ = KeepaliveConfig::new(Duration::from_millis(10), Duration::from_millis(11));
    }

    #[test]
    #[should_panic(expected = "too little room")]
    fn rejects_sub_millisecond_gap_despite_double_timeout() {
        // idle == 2 * ping passes a ratio check, but the 500µs gap
        // leaves < 1ms of RTT headroom — below tick_duration's floor.
        let _ = KeepaliveConfig::new(Duration::from_micros(500), Duration::from_millis(1));
    }

    #[test]
    #[should_panic(expected = "ping_interval must be non-zero")]
    fn rejects_zero_ping_interval() {
        let _ = KeepaliveConfig::new(Duration::ZERO, Duration::from_secs(15));
    }

    #[test]
    fn probe_gates_pong_answers() {
        let probe = ProgressProbe::new();
        let config = KeepaliveConfig::new(Duration::from_millis(10), Duration::from_millis(20))
            .with_progress(probe.clone());
        // Fresh probe (stamped at creation) answers.
        assert!(config.should_answer_ping());
        probe.mark();
        assert!(config.should_answer_ping());
    }
}
