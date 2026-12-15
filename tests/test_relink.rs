//! Port of daemon/tests/test_relink.c: reconnecting the AirPods on purpose,
//! with the delays shortened (settle: 20 ms, pause: 10 ms, step: 100 ms)

#[path = "support/wait.rs"]
mod wait;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use rustpods::relink::{Relink, RelinkCallbacks, RelinkTimings};
use wait::{run_for, wait_for};

/// The tests share the default main context: one at a time
static LOCK: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Calls {
    disconnects: Cell<i32>,
    connects: Cell<i32>,
    started: Cell<i32>,
    finished: Cell<i32>,
    /// Invariant breaks, checked by the test (a panic inside a GLib callback
    /// would abort the whole binary)
    violations: Cell<i32>,
}

impl Calls {
    fn check(&self, ok: bool) {
        if !ok {
            self.violations.set(self.violations.get() + 1);
        }
    }
}

fn new_relink(calls: &Rc<Calls>) -> Relink {
    let (c1, c2, c3) = (calls.clone(), calls.clone(), calls.clone());
    Relink::with_timings(
        RelinkCallbacks {
            // BlueZ is only asked while a reconnection is announced
            disconnect: Box::new(move || {
                c1.check(c1.started.get() == c1.finished.get() + 1);
                c1.disconnects.set(c1.disconnects.get() + 1);
            }),
            connect: Box::new(move || {
                c2.check(c2.started.get() == c2.finished.get() + 1);
                c2.connects.set(c2.connects.get() + 1);
            }),
            // Announced on, then off, never twice in a row
            reconnecting: Some(Box::new(move |on| {
                if on {
                    c3.started.set(c3.started.get() + 1);
                } else {
                    c3.finished.set(c3.finished.get() + 1);
                }
                let d = c3.started.get() - c3.finished.get();
                c3.check((0..=1).contains(&d));
            })),
        },
        RelinkTimings {
            settle_ms: 20,
            pause_ms: 10,
            step_ms: 100,
        },
    )
}

/// Twice: disconnect, connect, and again, announced as one reconnection
#[test]
fn test_twice() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    relink.start(2);
    assert_eq!(calls.started.get(), 1);
    wait_for(|| calls.disconnects.get() >= 1);
    assert_eq!(calls.disconnects.get(), 1);

    // BlueZ signals the disconnection before it is done: wait for its answer
    relink.link_closed();
    run_for(20);
    assert_eq!(calls.connects.get(), 0);
    relink.disconnect_done();
    wait_for(|| calls.connects.get() >= 1);
    assert_eq!(calls.connects.get(), 1);
    relink.connect_done(true);
    relink.link_opened();
    assert_eq!(calls.finished.get(), 0);

    wait_for(|| calls.disconnects.get() >= 2);
    assert_eq!(calls.disconnects.get(), 2);
    relink.disconnect_done();
    wait_for(|| calls.connects.get() >= 2);
    assert_eq!(calls.connects.get(), 2);
    relink.link_opened();
    assert_eq!(calls.finished.get(), 1);
    assert_eq!(calls.started.get(), 1);

    // Done: the next connections are ordinary ones
    relink.link_closed();
    relink.link_opened();
    relink.connect_done(false);
    run_for(50);
    assert_eq!(calls.disconnects.get(), 2);
    assert_eq!(calls.connects.get(), 2);
    drop(relink);
    assert_eq!(calls.violations.get(), 0);
}

/// Connecting fails, or the link closes again: a few more tries
#[test]
fn test_connect_again() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    relink.start(1);
    wait_for(|| calls.disconnects.get() >= 1);
    relink.disconnect_done();
    wait_for(|| calls.connects.get() >= 1);
    assert_eq!(calls.connects.get(), 1);
    relink.connect_done(false);
    wait_for(|| calls.connects.get() >= 2);
    assert_eq!(calls.connects.get(), 2);
    relink.link_closed();
    wait_for(|| calls.connects.get() >= 3);
    assert_eq!(calls.connects.get(), 3);

    // No more, and the reconnection ends right away
    relink.connect_done(false);
    assert_eq!(calls.finished.get(), 1);
    relink.link_closed();
    run_for(20);
    assert_eq!(calls.connects.get(), 3);
    relink.link_opened();
    assert_eq!(calls.finished.get(), 1);
    drop(relink);
    assert_eq!(calls.violations.get(), 0);
}

/// The AirPods don't answer: given up, not stuck
#[test]
fn test_give_up() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    relink.start(1);
    wait_for(|| calls.disconnects.get() >= 1);
    assert_eq!(calls.disconnects.get(), 1);
    wait_for(|| calls.finished.get() >= 1);
    assert_eq!(calls.finished.get(), 1);

    // Closing later changes nothing
    relink.link_closed();
    run_for(30);
    assert_eq!(calls.connects.get(), 0);
    drop(relink);
    assert_eq!(calls.violations.get(), 0);
}

/// At once: disconnected right away, then as usual
#[test]
fn test_now() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    relink.start_now(1);
    assert_eq!(calls.started.get(), 1);
    assert_eq!(calls.disconnects.get(), 1);
    relink.disconnect_done();
    wait_for(|| calls.connects.get() >= 1);
    assert_eq!(calls.connects.get(), 1);
    relink.link_opened();
    assert_eq!(calls.finished.get(), 1);
    drop(relink);
    assert_eq!(calls.violations.get(), 0);
}

/// Gone before being disconnected: connected back all the same
#[test]
fn test_gone_meanwhile() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    relink.start(1);
    relink.link_closed();
    wait_for(|| calls.connects.get() >= 1);
    assert_eq!(calls.disconnects.get(), 0);
    assert_eq!(calls.connects.get(), 1);
    relink.link_opened();
    assert_eq!(calls.finished.get(), 1);
    drop(relink);
    assert_eq!(calls.violations.get(), 0);
}

/// Small deterministic PRNG standing in for g_test_rand_*
struct Rand(u64);
impl Rand {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// In [begin, end)
    fn range(&mut self, begin: i32, end: i32) -> i32 {
        begin + (self.next() % (end - begin) as u64) as i32
    }
    fn bit(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

/// Events in any order, at any time: the invariants above hold, and once
/// nothing happens for longer than a step, the reconnection is over.
/// Replay a failure with the seed it prints: RELINK_SEED=<n>
#[test]
fn test_storm() {
    let _s = serial();
    let seed = std::env::var("RELINK_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| glib::monotonic_time() as u64 | 1);
    eprintln!("storm seed: RELINK_SEED={seed}");
    let mut rand = Rand(seed);
    let calls = Rc::new(Calls::default());
    let relink = new_relink(&calls);

    for i in 1..=600 {
        match rand.range(0, 6) {
            0 => relink.start(rand.range(1, 3)),
            1 => relink.disconnect_done(),
            2 => relink.connect_done(rand.bit()),
            3 => relink.link_opened(),
            4 => relink.link_closed(),
            _ => {}
        }
        run_for(rand.range(0, 12) as u64);

        if i % 100 == 0 {
            // Settle, then disconnect or connect without answer, then give up
            // (within 180 ms, given 2 s on a loaded machine)
            wait_for(|| calls.started.get() == calls.finished.get());
            assert_eq!(calls.started.get(), calls.finished.get(), "seed {seed}");
        }
        assert_eq!(calls.violations.get(), 0, "seed {seed}");
    }
    assert!(calls.started.get() > 0);
    drop(relink);
}
