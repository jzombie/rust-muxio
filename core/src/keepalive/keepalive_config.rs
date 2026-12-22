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
/// - sends a `Ping` frame through the connection's existing write path
///   once the peer has been silent for `ping_interval` (busy connections
///   therefore emit no pings), at most one ping per `ping_interval`,
/// - answers inbound `Ping` frames with `Pong` from the reader/dispatch
///   loop itself — never from a detached task — so a handler wedged inside
///   dispatch stalls pong generation and the peer watchdog fires,
/// - tears the connection down through the exact same path as EOF when no
///   frame has arrived for `idle_timeout` (pending requests fail and the
///   transport's usual disconnect event fires, e.g. `ClientDisconnected`).
///
/// `idle_timeout` should be generous — tens of seconds minimum in
/// production. A laptop that suspends mid-session can reconnect at the
/// application layer; a false transport teardown is recoverable, a
/// permanent ghost connection is not. All timing uses a monotonic
/// instant (`Performance.now()` on WASM, `std` elsewhere), so
/// wall-clock adjustments never trigger or suppress a timeout.
///
/// Skew with previous releases: frame `seq_id` is constant `0` (the
/// varying token rides in the payload), so a pre-keepalive peer absorbs
/// ping frames into bounded slack in its frame mux — no error, no
/// phantom RPC request, calls and streams unaffected. If such a peer
/// keeps sending data frames for a full `idle_timeout` without ever
/// answering a ping, the endpoint recognizes it as a non-keepalive
/// peer and degrades gracefully (watchdog suppressed, periodic
/// re-probe; any later `Pong` restores full keepalive), so active
/// legacy connections survive idle periods too. A legacy peer that is
/// silent from the moment it connects is indistinguishable from a dead
/// one and is eventually declared dead — upgrade both ends, which
/// versioned endpoints/generations already enforce in practice.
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
    /// When `true` and a progress probe is configured, the dispatch loop
    /// stamps the probe after each handler completion, so server
    /// applications whose work happens in handlers get progress marks for
    /// free. Client applications with an external main loop stamp the
    /// probe manually instead.
    pub mark_progress_on_handler_completion: bool,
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
    /// Panics if either duration is zero or if `idle_timeout` is not
    /// greater than `ping_interval` — such a configuration would ping
    /// faster than the watchdog can observe a reply.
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
        Self {
            ping_interval,
            idle_timeout,
            progress: None,
            mark_progress_on_handler_completion: false,
        }
    }

    /// Attaches an application-progress probe (see [`ProgressProbe`]).
    pub fn with_progress(mut self, probe: ProgressProbe) -> Self {
        self.progress = Some(probe);
        self
    }

    /// Opts in to stamping the progress probe after handler completion in
    /// the dispatch loop.
    pub fn with_mark_progress_on_handler_completion(mut self, mark: bool) -> Self {
        self.mark_progress_on_handler_completion = mark;
        self
    }

    /// How often a transport should run its keepalive tick: no slower than
    /// `ping_interval` (so pings go out on schedule) and never more than
    /// half the idle timeout between checks (so teardown is timely).
    pub fn tick_duration(&self) -> Duration {
        let half_timeout = self.idle_timeout / 2;
        std::cmp::min(self.ping_interval, half_timeout).max(Duration::from_millis(1))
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
        assert!(!config.mark_progress_on_handler_completion);
        assert!(config.should_answer_ping());
    }

    #[test]
    fn tick_duration_bounds() {
        let config = KeepaliveConfig::new(Duration::from_secs(5), Duration::from_secs(15));
        assert_eq!(config.tick_duration(), Duration::from_secs(5));
        let config = KeepaliveConfig::new(Duration::from_secs(10), Duration::from_secs(15));
        assert_eq!(
            config.tick_duration(),
            Duration::from_millis(7500),
            "half the idle timeout bounds the tick when ping_interval is larger"
        );
    }

    #[test]
    #[should_panic(expected = "must exceed ping_interval")]
    fn rejects_timeout_not_exceeding_ping() {
        let _ = KeepaliveConfig::new(Duration::from_secs(15), Duration::from_secs(15));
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
