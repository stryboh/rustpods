//! Port of daemon/tests/test_handoff.c: handoff decisions, with the delays
//! shortened (keep: 100 ms, restart after playback: 20 ms, settle: 30 ms,
//! check: 80 ms, resume window: 150 ms, call end: 60 ms)

#[path = "support/wait.rs"]
mod wait;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use rustpods::handoff::{Handoff, HandoffCallbacks, HandoffRestart, HandoffTimings};
use wait::{run_for, wait_for};

/// The tests share the default main context: one at a time
static LOCK: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Calls {
    paused: Cell<i32>,
    resumed: Cell<i32>,
    restarted: Cell<i32>,
    tried_again: Cell<i32>,
}

fn inc(c: &Cell<i32>) {
    c.set(c.get() + 1);
}

fn new_handoff() -> (Handoff, Rc<Calls>) {
    let calls = Rc::new(Calls::default());
    let (c1, c2, c3) = (calls.clone(), calls.clone(), calls.clone());
    let handoff = Handoff::with_timings(
        HandoffCallbacks {
            pause_players: Box::new(move || inc(&c1.paused)),
            resume_players: Box::new(move || inc(&c2.resumed)),
            restart_audio: Box::new(move |how| {
                if how == HandoffRestart::Output {
                    inc(&c3.tried_again)
                } else {
                    inc(&c3.restarted)
                }
            }),
        },
        HandoffTimings {
            keep_ms: 100,
            play_delay_ms: 20,
            settle_ms: 30,
            check_ms: 80,
            resume_window_ms: 150,
            call_end_ms: 60,
        },
    );
    handoff.set_enabled(true);
    (handoff, calls)
}

/// An Apple device keeps the AirPods: pause here
#[test]
fn test_kept() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    run_for(200);
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);
    assert_eq!(calls.restarted.get(), 0);

    // The AirPods repeat it: still kept, not a new "moment"
    handoff.source_changed(Some("other"), false);

    // Paused by the user there, after a while: nothing more here
    handoff.source_changed(Some("none"), false);
    run_for(50);
    assert_eq!(calls.resumed.get(), 0);
    assert_eq!(calls.restarted.get(), 0);

    // Until playback starts here again; back at once, no second try
    handoff.playback_started();
    run_for(50);
    wait_for(|| calls.restarted.get() >= 1);
    assert_eq!(calls.restarted.get(), 1);
    handoff.source_changed(Some("computer"), false);
    run_for(200);
    assert_eq!(calls.tried_again.get(), 0);
}

/// Borrowed for a few seconds (a notification read aloud): paused, then
/// resumed here
#[test]
fn test_borrowed() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    run_for(120);
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);
    handoff.source_changed(Some("none"), false);
    run_for(100);
    wait_for(|| calls.resumed.get() >= 1);
    assert_eq!(calls.resumed.get(), 1);
    assert_eq!(calls.restarted.get(), 1);
}

/// Let go for a moment after the pause, then taken again (an iPhone starting
/// to play): stays paused here, and still knows what to resume
#[test]
fn test_borrowed_flap() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    run_for(120);
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);
    handoff.source_changed(Some("none"), false);
    run_for(10);
    handoff.source_changed(Some("other"), false);
    run_for(200);
    assert_eq!(calls.resumed.get(), 0);
    assert_eq!(calls.restarted.get(), 0);
    assert_eq!(calls.paused.get(), 1);
}

/// A call, however long: resumed when it ends; it may start as media
#[test]
fn test_call() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    handoff.source_changed(Some("other"), true);
    run_for(300); // Longer than the resume window
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);
    handoff.source_changed(Some("none"), false);
    run_for(100);
    wait_for(|| calls.resumed.get() >= 1);
    assert_eq!(calls.resumed.get(), 1);
    assert_eq!(calls.restarted.get(), 1);
}

/// 2026-12-15 08:23: a ringing iPhone let the AirPods go for a second, and a
/// bud put back in resumed the music here. Neither may take the AirPods back
/// from the call; once the iPhone has let them go long enough, the call is
/// over and what was paused plays again.
#[test]
fn test_call_ringing_blink() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), true); // Ringing
    assert!(handoff.in_call());
    run_for(20);
    handoff.source_changed(Some("none"), false); // The blink
    run_for(30); // Shorter than call_end_ms
    assert_eq!(
        calls.restarted.get(),
        0,
        "the blink must not get the sound back"
    );
    handoff.source_changed(Some("other"), true); // Ringing again
    handoff.playback_started(); // The music resumed here (ear detection)
    run_for(150);
    assert!(handoff.in_call());
    assert_eq!(
        calls.restarted.get(),
        0,
        "playback here must not take the AirPods from the call"
    );
    assert_eq!(calls.tried_again.get(), 0);
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);

    // Hung up: let go for good
    handoff.source_changed(Some("none"), false);
    run_for(40);
    assert_eq!(calls.resumed.get(), 0, "not over yet");
    run_for(80);
    wait_for(|| calls.resumed.get() >= 1);
    assert_eq!(calls.resumed.get(), 1);
    wait_for(|| calls.restarted.get() >= 1);
    assert_eq!(calls.restarted.get(), 1);
    assert!(!handoff.in_call());
}

/// Only for a moment: the sound here comes back, nothing paused
#[test]
fn test_moment() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    run_for(30);
    handoff.source_changed(Some("none"), false);
    run_for(60);
    assert_eq!(calls.paused.get(), 0);
    assert_eq!(calls.restarted.get(), 1);

    // Not back: one more try, then no more
    run_for(300);
    wait_for(|| calls.tried_again.get() >= 1);
    assert_eq!(calls.tried_again.get(), 1);
    assert_eq!(calls.restarted.get(), 1);
}

/// An iPhone starting to play lets the AirPods go for a second: the restart
/// planned meanwhile must not take them back from it
#[test]
fn test_starting_elsewhere() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("computer"), false);
    handoff.source_changed(Some("other"), false);
    run_for(30);
    handoff.source_changed(Some("none"), false);
    run_for(10);
    handoff.source_changed(Some("other"), false);
    run_for(300);
    assert_eq!(calls.restarted.get(), 0);
    assert_eq!(calls.tried_again.get(), 0);
    // Kept from then on
    assert_eq!(calls.paused.get(), 1);
}

/// Asked for here: what was paused plays again, the sound comes back
#[test]
fn test_use_here() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("other"), false);
    run_for(150);
    wait_for(|| calls.paused.get() >= 1);
    assert_eq!(calls.paused.get(), 1);
    handoff.use_here();
    run_for(50);
    wait_for(|| calls.resumed.get() >= 1);
    assert_eq!(calls.resumed.get(), 1);
    assert_eq!(calls.restarted.get(), 1);
}

/// Back here, playback starting needs nothing; and nothing at all when off
#[test]
fn test_back_and_disabled() {
    let _s = serial();
    let (handoff, calls) = new_handoff();

    handoff.source_changed(Some("other"), false);
    handoff.source_changed(Some("computer"), false);
    handoff.playback_started();
    run_for(200);
    assert_eq!(calls.paused.get(), 0);
    assert_eq!(calls.restarted.get(), 0);

    // Disconnected while another device had them: forgotten
    handoff.source_changed(Some("other"), false);
    handoff.source_changed(None, false);
    run_for(200);
    assert_eq!(calls.paused.get(), 0);

    handoff.set_enabled(false);
    handoff.source_changed(Some("other"), false);
    handoff.playback_started();
    run_for(200);
    assert_eq!(calls.paused.get(), 0);
    assert_eq!(calls.restarted.get(), 0);
}
