mod keepalive_config;
mod keepalive_frame_filter;
mod keepalive_state;
mod progress_probe;

/// Monotonic instant used by all keepalive timing. `std::time::Instant`
/// panics on `wasm32-unknown-unknown`, so WASM targets use the small
/// internal `Performance.now()`-backed clock below; other targets use
/// `std` directly.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type Instant = std::time::Instant;

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm_instant::Instant;

#[cfg(target_arch = "wasm32")]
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
        if millis <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(millis / 1000.0)
        }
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
