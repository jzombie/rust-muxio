mod keepalive_config;
mod keepalive_frame_filter;
mod keepalive_state;
mod progress_probe;

/// Monotonic instant used by all keepalive timing. `std::time::Instant`
/// panics on `wasm32-unknown-unknown`, so that target uses the small
/// internal `Performance.now()`-backed clock below; every other target
/// (including `wasm32-wasi*`, where `std` works natively) uses `std`
/// directly. The gate must include `target_os = "unknown"` so WASI
/// builds never pull in `wasm-bindgen` JS imports they cannot satisfy.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) type Instant = std::time::Instant;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) use wasm_instant::Instant;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod wasm_instant {
    use std::ops::Add;
    use std::time::Duration;

    /// Monotonic clock for `wasm32-unknown-unknown`, where
    /// `std::time::Instant::now()` panics. Backed by the browser's
    /// `Performance.now()` (milliseconds since the time origin),
    /// which is monotonic and unaffected by wall-clock adjustments.
    /// Deliberately minimal — only the operations keepalive timing
    /// uses — so `muxio-core` needs no clock crate beyond
    /// `wasm-bindgen` itself.
    #[wasm_bindgen::prelude::wasm_bindgen]
    extern "C" {
        #[wasm_bindgen::prelude::wasm_bindgen(
            js_namespace = ["performance"],
            js_name = "now"
        )]
        fn performance_now() -> f64;
    }
    #[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
    pub struct Instant {
        millis: f64,
    }

    fn duration_from_millis(millis: f64) -> Duration {
        // `try_from_secs_f64` rejects NaN, infinities, and negatives
        // instead of panicking: a non-finite `performance.now()` must
        // never crash keepalive timing.
        Duration::try_from_secs_f64(millis / 1000.0).unwrap_or(Duration::ZERO)
    }

    impl Instant {
        pub fn now() -> Self {
            Self {
                millis: performance_now(),
            }
        }

        pub fn elapsed(&self) -> Duration {
            Self::now().saturating_duration_since(*self)
        }

        pub fn saturating_duration_since(&self, earlier: Instant) -> Duration {
            duration_from_millis(self.millis - earlier.millis)
        }

        pub fn duration_since(&self, earlier: Instant) -> Duration {
            self.saturating_duration_since(earlier)
        }

        pub fn checked_duration_since(&self, earlier: Instant) -> Option<Duration> {
            Some(self.saturating_duration_since(earlier))
        }

        pub fn checked_add(&self, duration: Duration) -> Option<Self> {
            Some(Self {
                millis: self.millis + duration.as_secs_f64() * 1000.0,
            })
        }
    }

    impl Add<Duration> for Instant {
        type Output = Self;

        fn add(self, duration: Duration) -> Self {
            Self {
                millis: self.millis + duration.as_secs_f64() * 1000.0,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Runs on a real `wasm32-unknown-unknown` runtime via
        /// `wasm-bindgen-test` (see the `wasm_clock` integration test
        /// and the CI `wasm_check` job): proves the `Performance.now()`
        /// clock works where `std::time::Instant::now()` would panic.
        #[wasm_bindgen_test::wasm_bindgen_test]
        fn now_is_monotonic_and_finite_durations() {
            let first = Instant::now();
            let second = Instant::now();
            assert!(second >= first, "monotonic clock must not go backwards");
            assert_eq!(
                second.saturating_duration_since(first),
                duration_from_millis(second.millis - first.millis)
            );
            let later = first + Duration::from_secs(2);
            assert_eq!(
                later.saturating_duration_since(first),
                Duration::from_secs(2)
            );
        }

        #[wasm_bindgen_test::wasm_bindgen_test]
        fn non_finite_and_negative_durations_are_zero_not_panics() {
            assert_eq!(duration_from_millis(f64::NAN), Duration::ZERO);
            assert_eq!(duration_from_millis(f64::INFINITY), Duration::ZERO);
            assert_eq!(duration_from_millis(f64::NEG_INFINITY), Duration::ZERO);
            assert_eq!(duration_from_millis(-1.0), Duration::ZERO);
            assert_eq!(duration_from_millis(0.0), Duration::ZERO);
            assert_eq!(duration_from_millis(1500.0), Duration::from_millis(1500));
        }
    }
}

pub use keepalive_config::{
    DEFAULT_KEEPALIVE_IDLE_TIMEOUT, DEFAULT_KEEPALIVE_PING_INTERVAL, KeepaliveConfig,
};
pub use keepalive_frame_filter::{
    KeepaliveFrame, KeepaliveFrameFilter, MAX_FRAME_PAYLOAD_SIZE, MAX_KEEPALIVE_PAYLOAD_SIZE,
};
pub use keepalive_state::{
    KEEPALIVE_STREAM_ID, KeepaliveState, KeepaliveTick, encode_keepalive_ping,
    encode_keepalive_pong,
};
pub use progress_probe::ProgressProbe;
