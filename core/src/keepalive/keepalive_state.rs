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
/// The frame `seq_id` is deliberately constant `0` and the token lives
/// only in the payload. Peers from releases predating frame keepalive
/// feed ping frames into their RPC stream decoder: with a constant
/// `seq_id` their frame mux buffers at most one ping frame (keyed by
/// the already-consumed seq 0) and their RPC decoder absorbs a single
/// 4-byte partial header — bounded, surfaced nowhere, and the stream
/// stays fully usable. (With incrementing frame seq_ids their mux
/// would instead deliver every ping into a phantom RPC request whose
/// payload grows without bound.) A `Pong` echoes the payload token, so
/// outstanding-ping matching is unaffected.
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
    /// No frame has arrived within the idle timeout: tear the connection
    /// down through the transport's usual disconnect path.
    TimedOut { idle_for: Duration },
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// All mutable keepalive bookkeeping behind one mutex, so every state
/// transition (`tick`, `on_pong`, `touch`, `note_data_frame`) observes
/// and updates one consistent snapshot sampled at a single instant —
/// no torn reads across separate fields.
struct KeepaliveInner {
    /// Last frame of any kind received from the peer.
    last_seen: Instant,
    /// Token of the ping currently awaiting pong reply, if any.
    ping_outstanding: Option<u32>,
    /// When the current outstanding-ping streak began (first unanswered
    /// ping). Preserved across re-probes so degradation detection spans
    /// the whole streak.
    outstanding_since: Option<Instant>,
    /// When the most recent ping was sent (re-probe cadence).
    last_ping_sent_at: Option<Instant>,
    next_ping_token: u32,
    /// A non-control (data) frame arrived after the outstanding ping was
    /// sent: the peer is alive and speaking RPC, whatever it thinks of
    /// pings. Reset on every ping send.
    data_after_ping: bool,
    /// Any well-formed `Pong` ever received: the peer speaks keepalive.
    ping_answered: bool,
    /// Degraded compatibility mode: the peer proved liveness via data
    /// for a full idle window without ever answering a ping, so it is
    /// treated as a pre-keepalive peer — the watchdog is suppressed and
    /// only a periodic re-probe ping is sent. Any later `Pong` clears
    /// this and restores full keepalive.
    ping_suppressed: bool,
}

impl KeepaliveInner {
    fn new(now: Instant) -> Self {
        Self {
            last_seen: now,
            ping_outstanding: None,
            outstanding_since: None,
            last_ping_sent_at: None,
            next_ping_token: 0,
            data_after_ping: false,
            ping_answered: false,
            ping_suppressed: false,
        }
    }
}

/// Per-connection keepalive bookkeeping, shared across transports.
///
/// Transports own the timer that drives [`tick`](Self::tick) (a tokio
/// interval, a std thread sleep loop, or — for WASM — the host glue
/// calling a tick method periodically); the state machine itself is
/// identical everywhere.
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
    /// object (WASM reconnects): clears any outstanding ping, degradation
    /// latch, and answered history, and restarts the idle window. The
    /// ping token counter keeps advancing so a late pong from the
    /// previous connection can never match a fresh outstanding ping.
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

    /// Records that a **data** frame (as opposed to a keepalive control
    /// frame) arrived from the peer. Together with
    /// [`touch`](Self::touch), transports call this for every forwarded
    /// non-empty data chunk; it is what lets `tick` recognize a peer that
    /// is alive and speaking RPC but never answers pings (a
    /// pre-keepalive peer) and degrade gracefully instead of eventually
    /// tearing down a healthy connection.
    pub fn note_data_frame(&self) {
        lock(&self.inner).data_after_ping = true;
    }

    /// `true` while degraded compatibility mode is active for this
    /// connection (see `ping_suppressed` field docs).
    pub fn ping_suppressed(&self) -> bool {
        lock(&self.inner).ping_suppressed
    }

    /// `true` once any well-formed `Pong` has been received.
    pub fn ping_answered(&self) -> bool {
        lock(&self.inner).ping_answered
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
        lock(&self.inner).ping_outstanding.is_some()
    }

    /// Handles an inbound `Pong`: any well-formed pong proves the peer
    /// speaks keepalive (clears degraded mode), and a payload matching
    /// the outstanding token clears the outstanding ping. Malformed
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
        inner.ping_answered = true;
        inner.ping_suppressed = false;
        if inner.ping_outstanding == Some(token) {
            inner.ping_outstanding = None;
            inner.outstanding_since = None;
        }
    }

    /// Marks a ping outstanding and returns its encoded bytes. Caller
    /// must hold the inner lock. `now` is the tick's single sample.
    fn send_ping_locked(inner: &mut KeepaliveInner, now: Instant) -> KeepaliveTick {
        let token = inner.next_ping_token;
        inner.next_ping_token = inner.next_ping_token.wrapping_add(1);
        if inner.ping_outstanding.is_none() {
            inner.outstanding_since = Some(now);
        }
        inner.ping_outstanding = Some(token);
        inner.last_ping_sent_at = Some(now);
        inner.data_after_ping = false;
        KeepaliveTick::SendPing(encode_keepalive_ping(token))
    }

    /// Runs one watchdog tick under `config`:
    ///
    /// 1. Degraded compatibility mode (peer proved alive via data for a
    ///    full idle window without ever ponging — a pre-keepalive peer):
    ///    no timeout enforcement, but a re-probe ping every
    ///    `ping_interval` once idle past `idle_timeout`, in case the peer
    ///    upgrades mid-connection; any `Pong` restores full keepalive via
    ///    [`on_pong`](Self::on_pong).
    /// 2. Degradation check: ping outstanding unanswered for longer
    ///    than `idle_timeout` while data frames kept arriving →
    ///    enter degraded mode instead of tearing down a healthy
    ///    pre-keepalive peer.
    /// 3. Silence longer than `idle_timeout` → [`KeepaliveTick::TimedOut`]
    ///    (a stale progress probe can never mask a dead peer).
    /// 4. Stale progress probe → [`KeepaliveTick::Idle`] (outbound pings
    ///    stop; the peer watchdog declares this end dead).
    /// 5. Otherwise a ping is sent only once the peer has been silent
    ///    for at least `ping_interval` and at least `ping_interval` has
    ///    passed since the previous ping — busy connections emit no
    ///    pings, and ping cadence never exceeds `ping_interval` however
    ///    often `tick` is polled. While a ping is outstanding, a re-probe
    ///    (new token) is sent once the outstanding ping is older than
    ///    `ping_interval` instead of going silent until the timeout.
    pub fn tick(&self, config: &KeepaliveConfig) -> KeepaliveTick {
        let now = Instant::now();
        let mut inner = lock(&self.inner);
        let idle_for = now.saturating_duration_since(inner.last_seen);
        let since_last_ping = inner
            .last_ping_sent_at
            .map(|sent_at| now.saturating_duration_since(sent_at));

        if inner.ping_suppressed {
            if config.progress_is_stale() {
                return KeepaliveTick::Idle;
            }
            let ping_due = since_last_ping.is_none_or(|d| d >= config.ping_interval);
            if idle_for > config.idle_timeout && ping_due {
                return Self::send_ping_locked(&mut inner, now);
            }
            return KeepaliveTick::Idle;
        }

        let outstanding_for = inner
            .outstanding_since
            .filter(|_| inner.ping_outstanding.is_some())
            .map(|since| now.saturating_duration_since(since));
        if idle_for <= config.idle_timeout
            && !inner.ping_answered
            && inner.data_after_ping
            && outstanding_for.is_some_and(|d| d > config.idle_timeout)
        {
            tracing::warn!(
                "keepalive: peer sent data for {:?} without answering any ping; \
                 treating it as a pre-keepalive peer and suppressing the watchdog",
                config.idle_timeout
            );
            inner.ping_suppressed = true;
            return KeepaliveTick::Idle;
        }

        if idle_for > config.idle_timeout {
            return KeepaliveTick::TimedOut { idle_for };
        }
        if config.progress_is_stale() {
            return KeepaliveTick::Idle;
        }
        let ping_due = since_last_ping.is_none_or(|d| d >= config.ping_interval);
        if inner.ping_outstanding.is_some() {
            // Re-probe rather than staying silent: the earlier ping may
            // have been lost or delayed behind bulk writes.
            return if ping_due {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FrameCodec;

    fn test_config() -> KeepaliveConfig {
        KeepaliveConfig::new(Duration::from_millis(5), Duration::from_millis(30))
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
        std::thread::sleep(Duration::from_millis(6));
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
        let deadline = std::time::Instant::now() + Duration::from_millis(60);
        while std::time::Instant::now() < deadline {
            state.touch();
            state.note_data_frame();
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
    fn data_without_pong_for_idle_window_degrades_then_pong_restores() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        // Peer keeps sending data (alive) but never pongs, for longer
        // than the idle timeout: tick must degrade instead of timing out.
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        while std::time::Instant::now() < deadline && !state.ping_suppressed() {
            state.touch();
            state.note_data_frame();
            let _ = state.tick(&config);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            state.ping_suppressed(),
            "sustained data without pong must suppress the watchdog"
        );
        // Silence in degraded mode: no TimedOut, only a re-probe ping.
        std::thread::sleep(Duration::from_millis(45));
        match state.tick(&config) {
            KeepaliveTick::SendPing(bytes) => {
                let token = ping_token(&bytes);
                // A pong to the re-probe restores full keepalive.
                state.on_pong(&token.to_le_bytes());
                assert!(!state.ping_suppressed());
                assert!(state.ping_answered());
            }
            other => panic!("expected re-probe SendPing in degraded mode, got {other:?}"),
        }
        // Restored: silence past the idle timeout times out again.
        std::thread::sleep(Duration::from_millis(45));
        assert!(matches!(
            state.tick(&config),
            KeepaliveTick::TimedOut { .. }
        ));
    }

    #[test]
    fn peer_that_answered_once_never_degrades() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        let token = match state.tick(&config) {
            KeepaliveTick::SendPing(bytes) => ping_token(&bytes),
            other => panic!("expected SendPing, got {other:?}"),
        };
        state.on_pong(&token.to_le_bytes());
        assert!(state.ping_answered());
        // Data for longer than the idle window with a fresh ping
        // outstanding: an answered peer must never be suppressed.
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        let deadline = std::time::Instant::now() + Duration::from_millis(120);
        while std::time::Instant::now() < deadline {
            state.touch();
            state.note_data_frame();
            let _ = state.tick(&config);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!state.ping_suppressed());
    }

    #[test]
    fn pre_keepalive_peer_absorbs_pings_without_phantom_requests() {
        // Simulate a previous-release peer: it has no keepalive filter,
        // so ping frames go straight into its RpcDispatcher (exactly
        // what pre-change transports did with every inbound chunk).
        // With constant frame seq_id=0 the mux delivers only the first
        // ping (a 4-byte partial RPC header, no events) and buffers the
        // rest against the consumed seq — no error, no phantom request,
        // and real traffic afterwards is unaffected.
        use crate::rpc::{RpcDispatcher, RpcRequest};
        let mut peer = RpcDispatcher::new();
        let mut wire = Vec::new();
        for token in 0..10u32 {
            wire.extend_from_slice(&encode_keepalive_ping(token));
        }
        let active = peer
            .read_bytes(&wire)
            .expect("pre-change peer must not error on ping frames");
        assert!(
            active.is_empty(),
            "pings must not surface as RPC requests in a pre-change peer: {active:?}"
        );

        // A real request still flows through the same dispatcher.
        let mut client = RpcDispatcher::new();
        let mut call_bytes = Vec::new();
        let _encoder = client
            .call(
                RpcRequest {
                    rpc_method_id: 42,
                    rpc_param_bytes: None,
                    rpc_prebuffered_payload_bytes: Some(b"hi".to_vec()),
                    is_finalized: true,
                },
                1024,
                |bytes: &[u8]| call_bytes.extend_from_slice(bytes),
                None::<Box<dyn FnMut(crate::rpc::rpc_internals::RpcStreamEvent) + Send>>,
                false,
            )
            .expect("client call");
        let active = peer
            .read_bytes(&call_bytes)
            .expect("real request after pings must decode");
        assert_eq!(active.len(), 1);
        assert_eq!(
            peer.is_rpc_request_finalized(active[0]),
            Some(true),
            "real request must finalize normally after absorbed pings"
        );
        let request = peer.delete_rpc_request(active[0]).expect("request present");
        assert_eq!(
            request.rpc_prebuffered_payload_bytes.as_deref(),
            Some(b"hi".as_ref())
        );
    }

    #[test]
    fn silent_peer_without_data_never_degrades() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        std::thread::sleep(Duration::from_millis(45));
        assert!(!state.ping_suppressed());
        assert!(matches!(
            state.tick(&config),
            KeepaliveTick::TimedOut { .. }
        ));
    }

    #[test]
    fn tick_times_out_after_silence_and_touch_recovers() {
        let state = KeepaliveState::new();
        let config = test_config();
        std::thread::sleep(Duration::from_millis(45));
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
        let config = KeepaliveConfig::new(Duration::from_millis(1), Duration::from_millis(5))
            .with_progress(probe.clone());
        let state = KeepaliveState::new();
        std::thread::sleep(Duration::from_millis(10));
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
        std::thread::sleep(Duration::from_millis(2));
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
    }

    #[test]
    fn reset_clears_outstanding_and_suppression() {
        let state = KeepaliveState::new();
        let config = test_config();
        wait_ping_due();
        assert!(matches!(state.tick(&config), KeepaliveTick::SendPing(_)));
        assert!(state.ping_outstanding());
        state.reset();
        assert!(!state.ping_outstanding());
        assert!(!state.ping_suppressed());
        assert!(!state.ping_answered());
        // Fresh idle window: no immediate ping, no immediate timeout.
        assert_eq!(state.tick(&config), KeepaliveTick::Idle);
    }
}
