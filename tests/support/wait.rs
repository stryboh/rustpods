//! Port of daemon/tests/test_wait.h: wait up to 2 s for something that must
//! happen, iterating the default GLib main context. Fixed delays stay for
//! what must not happen (use `run_for`).
#![allow(dead_code)]

use std::time::{Duration, Instant};

/// Iterates the default main context until `cond` holds or 2 s pass.
/// Returns the final value of `cond`.
pub fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    let ctx = glib::MainContext::default();
    let end = Instant::now() + Duration::from_secs(2);
    while !cond() && Instant::now() < end {
        ctx.iteration(false);
    }
    cond()
}

/// Runs the default main context for `ms` milliseconds (for what must NOT happen).
pub fn run_for(ms: u64) {
    let ctx = glib::MainContext::default();
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        ctx.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}
