//! Real-runtime clock tests for `wasm32-unknown-unknown`.
//!
//! `std::time::Instant::now()` panics on this target, which is why
//! keepalive timing uses the internal `Performance.now()`-backed
//! clock. Host-run tests cannot prove that clock works — `cargo
//! check` only type-checks it — so this file runs under
//! `wasm-bindgen-test` on an actual WASM runtime (Node in CI; see the
//! `wasm_check` job in `.github/workflows/rust-tests.yml`). On every
//! other target the file compiles to an empty test crate.
#![cfg(all(target_arch = "wasm32", target_os = "unknown"))]

use muxio_core::keepalive::{KeepaliveConfig, KeepaliveState, KeepaliveTick};
use std::time::Duration;

#[wasm_bindgen_test::wasm_bindgen_test]
fn keepalive_tick_runs_on_the_performance_now_clock() {
    // Constructing state and ticking both call `Instant::now()`; on
    // `wasm32-unknown-unknown` the `std` clock would panic here.
    let state = KeepaliveState::new();
    let config = KeepaliveConfig::new(Duration::from_secs(5), Duration::from_secs(15));
    // Tick samples the clock (`last_seen_elapsed` inside `tick`) —
    // on a fresh connection it is Idle (no silence window elapsed).
    assert!(
        matches!(state.tick(&config), KeepaliveTick::Idle),
        "fresh-connection tick must run on the WASM clock"
    );
    assert!(!state.ping_outstanding());
    assert!(!state.is_timed_out(config.idle_timeout));
}
