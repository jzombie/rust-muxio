use std::sync::Mutex;
use std::time::Duration;

use crate::frame::{Frame, FrameCodec, FrameKind};

use super::{Instant, KeepaliveConfig};

/// Reserved stream id carrying keepalive `Ping`/`Pong` frames. Regular
/// RPC streams allocate ids from disjoint client/server halves of the
/// id space (see `IdSpace`); `u32::MAX` is outside both, so keepalive
/// frames can never collide with application streams.
pub const KEEPALIVE_STREAM_ID: u32 = u32::MAX;

/// Encodes a keepalive `Ping` frame for `token`.
///
/// The frame `seq_id` is constant `0` and the varying token rides in
/// the payload; a `Pong` echoes the payload token, so
/// outstanding-ping matching is unaffected by the constant seq.
pub fn encode_keepalive_ping(token: u32) -> Vec<u8> {
    FrameCodec::encode(&Frame {
        stream_id: KEEPALIVE_STREAM_ID,
        seq_id: 0,
        kind: FrameKind::Ping,
        payload: token.to_le_bytes().to_vec(),
    })
}

/// Encodes a keepalive `Pong` frame echoing a ping's payload token.
pub fn encode_keepalive_pong(seq_id: u32, payload: &[u8]) -> Vec<u8> {
    FrameCodec::encode(&Frame {
        stream_id: KEEPALIVE_STREAM_ID,
        seq_id,
        kind: FrameKind::Pong,
        payload: payload.to_vec(),
    })
}

/// Outcome of one [`KeepaliveState::tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepaliveTick {
    /// Nothing to do this tick (recently heard from the peer, a ping is
    /// already outstanding, or the progress probe is stale).
    Idle,
    /// Send these encoded `Ping` bytes through the connection write path.
    SendPing(Vec<u8>),
    /// The peer is declared dead: either no frame has arrived within
    /// the idle timeout, or an outstanding ping has gone unanswered
    /// for the idle timeout. Tear the connection down through the
    /// transport's usual disconnect path.
    TimedOut { idle_for: Duration },
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// All mutable keepalive bookkeeping behind one mutex, so every state
/// transition (`tick`, `on_pong`, `touch`) observes and updates one
/// consistent snapshot sampled at a single instant — no torn reads
/// across separate fields.
struct KeepaliveInner {
    /// Last frame of any kind received from the peer.
    last_seen: Instant,
    /// Token of the FIRST ping of the current unanswered streak, if any.
    /// Re-probes advance `next_ping_token` only; any `Pong` whose token
    /// falls in `[first_token, next_ping_token)` clears the streak (it
    /// can be delayed past one or more re-probes by a slow handler or a
    /// bulk-write backlog).
    outstanding_first_token: Option<u32>,
    /// When the current outstanding-ping streak began (first unanswered
    /// ping). Preserved across re-probes so the unanswered-ping timeout
    /// spans the whole streak.
    outstanding_since: Option<Instant>,
    /// When the most recent ping was sent (re-probe cadence).
    last_ping_sent_at: Option<Instant>,
    next_ping_token: u32,
}

impl KeepaliveInner {
    fn new(now: Instant) -> Self {
        Self {
            last_seen: now,
            outstanding_first_token: None,
            outstanding_since: None,
            last_ping_sent_at: None,
            next_ping_token: 0,
        }
    }
}

/// Per-connection keepalive bookkeeping, shared across transports.
/// Both ends of a connection run this same state machine.
///
/// Transports own the timer that drives [`tick`](Self::tick): the
/// in-process runtimes sleep until [`next_deadline`](Self::next_deadline)
/// (tokio `sleep`, a std monitor blocked in a timed wait), while the
/// WASM host glue polls at the fixed
/// [`KeepaliveConfig::tick_duration`] cadence; the state machine itself
/// is identical everywhere.
///
/// Both ends are expected to run the same version of Muxio.
/// Compatibility between different versions is not guaranteed or tested.
pub struct KeepaliveState {
    inner: Mutex<KeepaliveInner>,
}

impl Default for KeepaliveState {
    fn default() -> Self {
        Self::new()
    }
}

impl KeepaliveState {
    /// Creates fresh state stamped at the current instant, so the idle
    /// window starts counting from connection setup.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(KeepaliveInner::new(Instant::now())),
        }
    }

    /// Resets all state for a new connection on a reused transport
    /// object (WASM reconnects) and restarts the idle window. The ping
    /// token counter keeps advancing so a late pong from the previous
    /// connection can never match a fresh outstanding ping.
    pub fn reset(&self) {
        let now = Instant::now();
        let mut inner = lock(&self.inner);
        let next_token = inner.next_ping_token;
        *inner = KeepaliveInner::new(now);
        inner.next_ping_token = next_token;
    }

    /// Records liveness: call on **any** inbound frame — data frames,
    /// control frames, or whole socket chunks — handled by this
    /// connection.
    pub fn touch(&self) {
        let now = Instant::now();
        lock(&self.inner).last_seen = now;
    }

    /// Time since the last inbound frame.
    pub fn last_seen_elapsed(&self) -> Duration {
        let now = Instant::now();
        now.saturating_duration_since(lock(&self.inner).last_seen)
    }

    /// `true` when no frame has arrived within `idle_timeout`.
    pub fn is_timed_out(&self, idle_timeout: Duration) -> bool {
        self.last_seen_elapsed() > idle_timeout
    }

    /// `true` while a sent ping awaits its pong.
    pub fn ping_outstanding(&self) -> bool {
        lock(&self.inner).outstanding_first_token.is_some()
    }

    /// Handles an inbound `Pong`: a payload whose token falls within
    /// the current unanswered streak `[first_token, next_ping_token)`
    /// clears the streak — a valid pong delayed past a re-probe (slow
    /// handler, bulk-write backlog) must still match. Malformed
    /// payloads are ignored.
    pub fn on_pong(&self, payload: &[u8]) {
        let Some(token) = payload
            .get(..4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
        else {
            return;
        };
        let mut inner = lock(&self.inner);
        if let Some(first) = inner.outstanding_first_token
            && token.wrapping_sub(first) < inner.next_ping_token.wrapping_sub(first)
        {
            inner.outstanding_first_token = None;
            inner.outstanding_since = None;
        }
    }

    /// Records a ping send and returns its encoded bytes. Caller must
    /// hold the inner lock. `now` is the tick's single sample. Starting
    /// a brand-new streak stamps `outstanding_since`/first token; a
    /// re-probe within an existing streak preserves both, so the
    /// unanswered-ping timeout and delayed-pong matching span the
    /// whole streak.
    fn send_ping_locked(inner: &mut KeepaliveInner, now: Instant) -> KeepaliveTick {
        let token = inner.next_ping_token;
        inner.next_ping_token = inner.next_ping_token.wrapping_add(1);
        if inner.outstanding_first_token.is_none() {
            inner.outstanding_first_token = Some(token);
            inner.outstanding_since = Some(now);
        }
        inner.last_ping_sent_at = Some(now);
        KeepaliveTick::SendPing(encode_keepalive_ping(token))
    }

    /// Runs one watchdog tick under `config`:
    ///
    /// 1. Silence longer than `idle_timeout` → [`KeepaliveTick::TimedOut`]
    ///    (a stale progress probe can never mask a dead peer).
    /// 2. A ping outstanding unanswered for longer than `idle_timeout`
    ///    → [`KeepaliveTick::TimedOut`], even if data frames keep
    ///    arriving: the peer's dispatch loop is wedged (its pongs are
    ///    generated there) or its progress probe is stale, while some
    ///    background task keeps producing data. Data proves the socket
    ///    is open; only a pong proves the peer's loop is alive.
    /// 3. Stale progress probe → [`KeepaliveTick::Idle`] (outbound pings
    ///    stop; the peer watchdog declares this end dead).
    /// 4. Otherwise a ping is sent only once the peer has been silent
    ///    for at least `ping_interval` and at least `ping_interval` has
    ///    passed since the previous ping — busy connections emit no
    ///    pings, and ping cadence never exceeds `ping_interval` however
    ///    often `tick` is polled. While a ping is outstanding, a
    ///    re-probe (new token, same streak) is sent only once the peer
    ///    has been silent for at least `ping_interval` instead of going
    ///    silent until the timeout; a `Pong` for any token in the
    ///    streak still clears it (see [`on_pong`](Self::on_pong)).
    pub fn tick(&self, config: &KeepaliveConfig) -> KeepaliveTick {
        let now = Instant::now();
        let mut inner = lock(&self.inner);
        let idle_for = now.saturating_duration_since(inner.last_seen);
        let since_last_ping = inner
            .last_ping_sent_at
            .map(|sent_at| now.saturating_duration_since(sent_at));

        if idle_for > config.idle_timeout {
            return KeepaliveTick::TimedOut { idle_for };
        }
        let outstanding_for = inner
            .outstanding_since
            .filter(|_| inner.outstanding_first_token.is_some())
            .map(|since| now.saturating_duration_since(since));
        if outstanding_for.is_some_and(|d| d > config.idle_timeout) {
            // Report the outstanding duration: it, not `idle_for`, is
            // what crossed the threshold.
            return KeepaliveTick::TimedOut {
                idle_for: outstanding_for.unwrap_or(idle_for),
            };
        }
        if config.progress_is_stale() {
            return KeepaliveTick::Idle;
        }
        let ping_due = since_last_ping.is_none_or(|d| d >= config.ping_interval);
        if inner.outstanding_first_token.is_some() {
            // Re-probe rather than staying silent: the earlier ping may
            // have been lost or delayed behind bulk writes. Gated on
            // `ping_interval` of silence like every other ping: a peer
            // actively sending data needs no re-probe (its pong is
            // already on its way or the streak timeout will fire).
            return if ping_due && idle_for >= config.ping_interval {
                Self::send_ping_locked(&mut inner, now)
            } else {
                KeepaliveTick::Idle
            };
        }
        if idle_for >= config.ping_interval && ping_due {
            return Self::send_ping_locked(&mut inner, now);
        }
        KeepaliveTick::Idle
    }

    /// How long the driver may sleep before the next `tick()` can
    /// change outcome: the earliest of the idle-silence timeout, the
    /// outstanding-ping timeout (while a ping is unanswered), and the
    /// next ping/re-probe emission time. Timeout candidates carry a
    /// 1ms epsilon because `tick` fires strictly *past* `idle_timeout`.
    ///
    /// Driving the watchdog from this deadline (instead of a fixed
    /// period) is what keeps configurations with
    /// `ping_interval < idle_timeout < 2 * ping_interval` correct: the
    /// driver wakes exactly when a ping comes due, never a full
    /// fixed tick after the last inbound frame. Inbound frames
    /// (`touch`, `on_pong`) only ever move these deadlines later, so
    /// they never need to wake a parked driver early — a wake at the
    /// stale earlier deadline simply ticks `Idle` and recomputes. The
    /// one mutation that can move a deadline *earlier* is
    /// `ProgressProbe::mark()` clearing staleness, which no parked
    /// timer can observe; the stale-probe branch below therefore
    /// bounds the sleep by `tick_duration()` so recovery is picked up
    /// within one fixed-poll interval, with RTT headroom to spare.
    pub fn next_deadline(&self, config: &KeepaliveConfig) -> Duration {
        const TIMEOUT_EPSILON: Duration = Duration::from_millis(1);
        let now = Instant::now();
        let inner = lock(&self.inner);
        let idle_for = now.saturating_duration_since(inner.last_seen);
        let since_last_ping = inner
            .last_ping_sent_at
            .map(|sent_at| now.saturating_duration_since(sent_at));

        // Silence timeout: fires once `idle_for > idle_timeout`.
        let mut earliest = config
            .idle_timeout
            .saturating_sub(idle_for)
            .saturating_add(TIMEOUT_EPSILON);
        // Outstanding-ping timeout, even while data keeps arriving.
        if inner.outstanding_first_token.is_some()
            && let Some(since) = inner.outstanding_since
        {
            let outstanding_for = now.saturating_duration_since(since);
            let remaining = config
                .idle_timeout
                .saturating_sub(outstanding_for)
                .saturating_add(TIMEOUT_EPSILON);
            earliest = earliest.min(remaining);
        }
        // Next ping emission: once the peer has been silent for
        // `ping_interval` AND `ping_interval` has passed since the
        // last ping. While the progress probe is stale `tick`
        // suppresses outbound pings, but `probe.mark()` recovery
        // cannot wake a parked driver — so clamp the wake to at
        // least `tick_duration()` (never a zero busy-spin) instead
        // of sleeping straight to the idle timeout past a recovery.
        let silence_remaining = config.ping_interval.saturating_sub(idle_for);
        let cadence_remaining = since_last_ping
            .map(|d| config.ping_interval.saturating_sub(d))
            .unwrap_or(Duration::ZERO);
        let ping_remaining = silence_remaining.max(cadence_remaining);
        let ping_remaining = if config.progress_is_stale() {
            ping_remaining.max(config.tick_duration())
        } else {
            ping_remaining
        };
        earliest = earliest.min(ping_remaining);
        earliest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FrameCodec;

    // Durations are deliberately generous (100ms / 1s): these tests
    // drive the state machine with real wall-clock sleeps, and on a
    // loaded CI runner a `sleep` can overshoot its target by tens of
    // milliseconds. Tight millisecond-scale configs made a routine
    // scheduler delay look like an idle timeout (observed on the
    // macOS CI runner, where `sleep(6ms)` regularly landed past a
    // 30ms idle window).
    fn test_config() -> KeepaliveConfig {
        KeepaliveConfig::new(Duration::from_millis(100), Duration::from_secs(1))
    }

    fn ping_token(bytes: &[u8]) -> u32 {
        let decoded = FrameCodec::decode(bytes).expect("decode ping");
        // Frame seq_id is constant 0 by design (see encode_keepalive_ping);
        // the varying token rides in the payload.
        assert_eq!(decoded.inner.seq_id, 0);
        u32::from_le_bytes(
            decoded.inner.payload[..4]
                .try_into()
                .expect("token payload"),
        )
    }

    /// Waits past `ping_interval` of silence so the next tick may ping.
    fn wait_ping_due() {
        std::thread::sleep(Duration::from_millis(110));
    }

    #[test]
    fn tick_sends_one_ping_until_matching_pong() {
        let state = KeepaliveState::new();
        let config = test_config();
        // Fresh connection: no ping until the peer has been silent for
        // at least `ping_interval`.
        assert_eq!(state.tick(&config), KeepaliveTick::Idle);
        wait_ping_due();
        let first = state.tick(&config);
        let token = match &first {
            KeepaliveTick::SendPing(bytes) => ping_token(bytes),
            other => panic!("expected SendPing, got {other:?}"),
        };
        assert!(state.ping_outstanding());
        // Second tick while outstanding and within `ping_interval` of
        // that ping: no further ping traffic.
        assert_eq!(state.tick(&config), KeepaliveTick::Idle);
        // Non-matching pong does not clear the outstanding ping.
        state.on_pong(&999u32.to_le_bytes());
        assert!(state.ping_outstanding());
        state.on_pong(&token.to_le_bytes());
        assert!(!state.ping_outstanding());
        // After `ping_interval` since the last ping (and of silence),
        // the next tick may ping again with the next token.
        wait_ping_due();
        match state.tick(&config) {
            KeepaliveTick::SendPing(bytes) => {
                assert_eq!(ping_token(&bytes), token.wrapping_add(1));
            }
            other => panic!("expected SendPing, got {other:?}"),
        }
    }

    #[test]
    fn busy_connection_emits_no_pings() {
        let state = KeepaliveState::new();
        let config = test_config();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            state.touch();
            assert_eq!(
                state.tick(&config),
                KeepaliveTick::Idle,
                "a peer sending data continuously must never be pinged"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!state.ping_outstanding());
    }

    #[test]
    fn delayed_pong_for_earlier_token_clears_streak_after_reprobes() {
        let state = KeepaliveState::new();
        let config = test_config();
        let mut tokens = Vec::new();
        // Three pings (initial + re-probes) once silence passes
        // `ping_interval`, simulating a pong delayed behind a slow
        // handler past several re-probe cadences.
        for _ in 0..3 {
            wait_ping_due();
            match state.tick(&config) {
                KeepaliveTick::SendPing(bytes) => tokens.push(ping_token(&bytes)),
                other => panic!("expected SendPing, got {other:?}"),
            }
        }
        assert_eq!(tokens, vec![0, 1, 2]);
        assert!(state.ping_outstanding());
        // The ORIGINAL pong arrives late: it must still clear the streak
        // even though the outstanding streak's newest token is 2.
        state.on_pong(&tokens[0].to_le_bytes());
        assert!(
            !state.ping_outstanding(),
            "delayed pong for an earlier streak token must clear the streak"
        );
    }

    #[test]
    fn unanswered_ping_times_out_even_while_data_keeps_arriving() {
        // The peer's dispatch loop wedges (pongs stop) while a
        // background task keeps sending data frames: `last_seen` stays
        // fresh, but the outstanding ping crossing `idle_timeout`
        // must still time the connection out.
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        let token = match state.tick(&config) {
            KeepaliveTick::SendPing(bytes) => ping_token(&bytes),
            other => panic!("expected SendPing, got {other:?}"),
        };
        // This peer answered once, so it demonstrably speaks keepalive.
        state.on_pong(&token.to_le_bytes());
        assert!(!state.ping_outstanding());
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        // Data keeps arriving (touch) but the new ping is never
        // answered: past `idle_timeout` of outstanding, tick times out
        // despite the fresh `last_seen`.
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        let mut timed_out = None;
        while std::time::Instant::now() < deadline {
            state.touch();
            if let KeepaliveTick::TimedOut { idle_for } = state.tick(&config) {
                timed_out = Some(idle_for);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let idle_for = timed_out
            .expect("an unanswered ping past idle_timeout must time out even while data arrives");
        assert!(
            idle_for > config.idle_timeout,
            "reported duration is the outstanding-ping age: {idle_for:?}"
        );
        assert!(
            !state.is_timed_out(config.idle_timeout),
            "last_seen is fresh — the timeout came from the outstanding ping"
        );
    }

    #[test]
    fn silent_peer_times_out() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        std::thread::sleep(Duration::from_millis(1100));
        assert!(matches!(
            state.tick(&config),
            KeepaliveTick::TimedOut { .. }
        ));
    }

    #[test]
    fn tick_times_out_after_silence_and_touch_recovers() {
        let state = KeepaliveState::new();
        let config = test_config();
        std::thread::sleep(Duration::from_millis(1100));
        match state.tick(&config) {
            KeepaliveTick::TimedOut { idle_for } => {
                assert!(idle_for > config.idle_timeout);
            }
            other => panic!("expected TimedOut, got {other:?}"),
        }
        state.touch();
        assert!(!state.is_timed_out(config.idle_timeout));
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
    }

    #[test]
    fn stale_probe_suppresses_outbound_pings_but_not_timeout() {
        use super::super::ProgressProbe;
        let probe = ProgressProbe::new();
        // Pin the staleness window to the idle timeout: this test covers
        // stale-probe tick/deadline mechanics, not the threshold value
        // (covered in keepalive_config tests).
        let config = KeepaliveConfig::new(Duration::from_millis(100), Duration::from_secs(1))
            .with_progress(probe.clone())
            .with_progress_timeout(Duration::from_secs(1));
        let state = KeepaliveState::new();
        std::thread::sleep(Duration::from_millis(1100));
        // Probe is stale AND the peer is silent: timeout wins.
        assert!(matches!(
            state.tick(&config),
            KeepaliveTick::TimedOut { .. }
        ));
        // Peer heard from (touch) but probe still stale: no outbound ping.
        state.touch();
        assert_eq!(state.tick(&config), KeepaliveTick::Idle);
        assert!(!state.ping_outstanding());
        // Marking the probe releases the next ping once the peer has
        // been silent for at least `ping_interval` again.
        probe.mark();
        std::thread::sleep(Duration::from_millis(110));
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
    }

    #[test]
    fn next_deadline_on_fresh_state_is_the_ping_time() {
        // Tight config (`ping < idle < 2 * ping`): a fixed-period
        // driver at the old `tick_duration` would tick at 7.5s (Idle,
        // ping not yet due) and 15s (TimedOut) without ever pinging.
        // The deadline driver wakes at the ping time itself.
        let config = KeepaliveConfig::new(Duration::from_secs(10), Duration::from_secs(15));
        let state = KeepaliveState::new();
        let deadline = state.next_deadline(&config);
        assert!(
            deadline <= Duration::from_secs(10) && deadline > Duration::from_secs(9),
            "fresh-state deadline is ~ping_interval away, got {deadline:?}"
        );
    }

    #[test]
    fn next_deadline_tracks_outstanding_timeout_despite_touch() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        // Prompt-deadline is the re-probe cadence, not the timeout.
        let deadline = state.next_deadline(&config);
        assert!(
            deadline <= config.ping_interval,
            "re-probe deadline after a ping: {deadline:?}"
        );
        // Data keeps arriving (touch) but the ping stays unanswered:
        // past `idle_timeout` since the ping, the outstanding
        // candidate (with its 1ms epsilon) is the earliest deadline.
        std::thread::sleep(Duration::from_millis(1100));
        state.touch();
        let deadline = state.next_deadline(&config);
        assert!(
            deadline <= Duration::from_millis(1),
            "outstanding-timeout deadline must be imminent despite fresh last_seen: {deadline:?}"
        );
    }

    #[test]
    fn stale_probe_deadline_wakes_within_tick_duration_for_recovery() {
        use super::super::ProgressProbe;
        let probe = ProgressProbe::new();
        // Pin the staleness window to the idle timeout: this test covers
        // stale-probe tick/deadline mechanics, not the threshold value
        // (covered in keepalive_config tests).
        let config = KeepaliveConfig::new(Duration::from_millis(100), Duration::from_secs(1))
            .with_progress(probe.clone())
            .with_progress_timeout(Duration::from_secs(1));
        // Let the probe go stale before sampling the deadline.
        std::thread::sleep(Duration::from_millis(1100));
        let state = KeepaliveState::new();
        assert!(config.progress_is_stale());
        let deadline = state.next_deadline(&config);
        assert!(
            deadline <= config.tick_duration(),
            "stale-probe deadline must wake within tick_duration for mark() recovery, got {deadline:?} (tick {} / idle {:?})",
            config.tick_duration().as_millis(),
            config.idle_timeout
        );
        assert!(!deadline.is_zero(), "must not busy-spin on a zero deadline");
        // Recovery: marking the probe makes the very next due tick
        // ping again instead of the driver sleeping to the timeout.
        probe.mark();
        std::thread::sleep(Duration::from_millis(120));
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
    }

    #[test]
    fn default_state_is_fresh_and_idle() {
        let state = KeepaliveState::default();
        assert!(!state.ping_outstanding());
        assert_eq!(state.tick(&test_config()), KeepaliveTick::Idle);
    }

    #[test]
    fn on_pong_ignores_malformed_payloads() {
        // Payloads shorter than a token cannot clear (or corrupt) any
        // outstanding streak: they are dropped before touching state.
        let state = KeepaliveState::new();
        state.on_pong(&[]);
        state.on_pong(&[1, 2, 3]);
        assert!(!state.ping_outstanding());
        // A well-formed token with nothing outstanding is likewise a no-op.
        state.on_pong(&7u32.to_le_bytes());
        assert!(!state.ping_outstanding());
    }

    #[test]
    fn reset_clears_outstanding_and_restarts_idle_window() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        assert!(state.ping_outstanding());
        state.reset();
        assert!(!state.ping_outstanding());
        // Fresh idle window: no immediate ping, no immediate timeout.
        assert_eq!(state.tick(&config), KeepaliveTick::Idle);
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
    }
}
