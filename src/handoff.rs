//! Port of daemon/src/handoff.c
//!
//! What this computer does when the AirPods switch between it and an Apple
//! device (once they take it for one, see apple_identity), like a Mac:
//! - another device keeps them: pause the players here, the user moved on;
//!   if it lets them go soon after (an iPhone announcing a notification),
//!   or after a call however long, resume them;
//! - another device only had them for a moment (an iPhone sound, say): get
//!   the sound playing here back;
//! - playback starts here after another device had them: get the sound back
//!   too, the stream stays silent otherwise.
//!
//! Getting the sound back and pausing are left to the callbacks.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::info;

/// How to restart the sound playing to the AirPods
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffRestart {
    /// Restart what plays to them
    Streams,
    /// Restart their output (second try)
    Output,
    /// The streams, or the output if none plays
    Any,
}

pub struct HandoffCallbacks {
    /// Pause the players playing here
    pub pause_players: Box<dyn Fn()>,
    /// Resume the ones pause_players paused
    pub resume_players: Box<dyn Fn()>,
    /// Restart what plays here to the AirPods, so that they switch back
    pub restart_audio: Box<dyn Fn(HandoffRestart)>,
}

/// Delays (C: compile-time `#define`s, shortened by meson.build for the tests)
#[derive(Debug, Clone, Copy)]
pub struct HandoffTimings {
    /// Longer than an iPhone sound or notification taking the AirPods
    pub keep_ms: u64,
    /// Leaves the player time to send its sound again
    pub play_delay_ms: u64,
    /// Leaves the other device time to let the AirPods go: restarting too early
    /// leaves PipeWire's output stuck, and an iPhone starting to play lets them
    /// go for a second before taking them again
    pub settle_ms: u64,
    /// Another device letting the AirPods go within this time only borrowed them
    /// (a notification read aloud): what was paused here plays again
    pub resume_window_ms: u64,
    /// The AirPods should be back by then, otherwise try once more
    pub check_ms: u64,
    /// A call is over once the other device has let the AirPods go this long:
    /// a ringing iPhone lets them go for a second or two. Not in C.
    pub call_end_ms: u64,
}

impl Default for HandoffTimings {
    fn default() -> Self {
        HandoffTimings {
            keep_ms: 3000,
            play_delay_ms: 500,
            settle_ms: 1500,
            resume_window_ms: 20000,
            check_ms: 2500,
            call_end_ms: 5000,
        }
    }
}

#[derive(Default)]
struct State {
    enabled: bool,
    taken: bool,                   // Another device had them since this one
    here: bool,                    // They play from this computer
    source: Option<String>,        // Last one reported
    taken_us: i64,                 // When another device took them
    call: bool,                    // For a call, at some point
    paused: bool,                  // Players paused since
    keep_id: Option<SourceId>,     // Another device has them: kept?
    restart_id: Option<SourceId>,  // Sound back shortly
    resume_id: Option<SourceId>,   // Players paused here resume shortly
    check_id: Option<SourceId>,    // Back after the restart?
    call_end_id: Option<SourceId>, // Let go during a call: over for good?
    tried_again: bool,
    how: Option<HandoffRestart>, // For the pending restart
}

struct Shared {
    callbacks: HandoffCallbacks,
    timings: HandoffTimings,
    state: RefCell<State>,
}

pub struct Handoff {
    shared: Rc<Shared>,
}

fn cancel(id: &mut Option<SourceId>) {
    if let Some(id) = id.take() {
        id.remove();
    }
}

fn timeout(shared: &Rc<Shared>, ms: u64, f: fn(&Rc<Shared>)) -> SourceId {
    let weak: Weak<Shared> = Rc::downgrade(shared);
    glib::timeout_add_local(Duration::from_millis(ms), move || {
        if let Some(shared) = weak.upgrade() {
            f(&shared);
        }
        ControlFlow::Break
    })
}

fn keep_done_cb(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.keep_id = None;
        // Already paused for this taking: pausing again would forget what to
        // resume
        if st.paused {
            return;
        }
        info!("Handoff: another device kept the AirPods, pausing here");
        st.paused = true;
    }
    (shared.callbacks.pause_players)();
}

fn check_cb(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.check_id = None;
        if st.here || st.tried_again {
            return;
        }
        info!("Handoff: the AirPods didn't come back, trying again");
        st.tried_again = true;
    }
    (shared.callbacks.restart_audio)(HandoffRestart::Output);
    let id = timeout(shared, shared.timings.check_ms, check_cb);
    shared.state.borrow_mut().check_id = Some(id);
}

fn restart_cb(shared: &Rc<Shared>) {
    let how = {
        let mut st = shared.state.borrow_mut();
        st.restart_id = None;
        st.tried_again = false;
        st.how.unwrap_or(HandoffRestart::Streams)
    };
    (shared.callbacks.restart_audio)(how);
    let mut st = shared.state.borrow_mut();
    cancel(&mut st.check_id);
    st.check_id = Some(timeout(shared, shared.timings.check_ms, check_cb));
}

/// A new restart replaces the pending one and its check: a check firing
/// meanwhile would cut the AirPods coming back
fn restart_in(shared: &Rc<Shared>, st: &mut State, ms: u64) {
    cancel(&mut st.restart_id);
    cancel(&mut st.check_id);
    st.how = Some(HandoffRestart::Streams);
    st.restart_id = Some(timeout(shared, ms, restart_cb));
}

fn resume_cb(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.resume_id = None;
        st.paused = false;
        if st.call {
            info!("Handoff: the call is over, resuming here");
        } else {
            info!("Handoff: another device only borrowed the AirPods, resuming here");
        }
    }
    (shared.callbacks.resume_players)();
    let mut st = shared.state.borrow_mut();
    restart_in(shared, &mut st, shared.timings.play_delay_ms);
}

/// The other device let the AirPods go for call_end_ms after a call: the call
/// is over, the players paused for it resume, the sound comes back
fn call_end_cb(shared: &Rc<Shared>) {
    let paused = {
        let mut st = shared.state.borrow_mut();
        st.call_end_id = None;
        cancel(&mut st.keep_id);
        st.paused
    };
    if paused {
        resume_cb(shared); // "the call is over, resuming here"
        shared.state.borrow_mut().call = false;
    } else {
        shared.state.borrow_mut().call = false;
        info!("Handoff: the call is over, getting the sound back");
        let mut st = shared.state.borrow_mut();
        restart_in(shared, &mut st, shared.timings.play_delay_ms);
    }
}

fn cancel_all(st: &mut State) {
    cancel(&mut st.call_end_id);
    cancel(&mut st.keep_id);
    cancel(&mut st.restart_id);
    cancel(&mut st.resume_id);
    cancel(&mut st.check_id);
}

impl Handoff {
    pub fn new(callbacks: HandoffCallbacks) -> Handoff {
        Handoff::with_timings(callbacks, HandoffTimings::default())
    }

    /// Same, with other delays (the tests shorten them)
    pub fn with_timings(callbacks: HandoffCallbacks, timings: HandoffTimings) -> Handoff {
        Handoff {
            shared: Rc::new(Shared {
                callbacks,
                timings,
                state: RefCell::new(State::default()),
            }),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut st = self.shared.state.borrow_mut();
        st.enabled = enabled;
        if !enabled {
            cancel_all(&mut st);
            st.taken = false;
            st.paused = false;
        }
    }

    /// The device the AirPods play from: "computer", "other", "none", or None
    /// once disconnected; `call`: it plays a call
    pub fn source_changed(&self, source: Option<&str>, call: bool) {
        let shared = &self.shared;
        let t = shared.timings;
        let mut st = shared.state.borrow_mut();

        // A ringing iPhone may start as media: once a call, a call until they
        // are let go
        if call && source == Some("other") && !st.call {
            st.call = true;
            info!("Handoff: another device took the AirPods for a call");
        }

        // The AirPods repeat the same source: only changes count
        if source == st.source.as_deref() {
            return;
        }
        st.source = source.map(str::to_owned);
        st.here = source == Some("computer");
        if !st.enabled {
            return;
        }

        match source {
            Some("other") => {
                // Taken (again): getting the sound back here would take them from it
                cancel(&mut st.restart_id);
                cancel(&mut st.resume_id);
                cancel(&mut st.check_id);
                cancel(&mut st.call_end_id); // Still in the call
                st.taken = true;
                // Taken again within the wait: the same taking, players still paused
                if st.paused {
                    st.call = st.call || call;
                } else {
                    st.taken_us = glib::monotonic_time();
                    st.call = call;
                }
                if st.keep_id.is_none() {
                    st.keep_id = Some(timeout(shared, t.keep_ms, keep_done_cb));
                }
            }
            Some("none") if st.call => {
                // A ringing iPhone lets the AirPods go for a second: wait
                // before calling the call over (taking them back would cut it)
                if st.call_end_id.is_none() {
                    st.call_end_id = Some(timeout(shared, t.call_end_ms, call_end_cb));
                }
            }
            Some("none") => {
                // Only for a moment: what was playing here plays again
                if st.keep_id.is_some() {
                    cancel(&mut st.keep_id);
                    info!("Handoff: another device only had the AirPods for a moment");
                    restart_in(shared, &mut st, t.settle_ms);
                } else if st.paused
                    && (st.call
                        || glib::monotonic_time() - st.taken_us
                            < (t.resume_window_ms as i64) * 1000)
                {
                    // Borrowed, unless the other device takes them again at once
                    // (an iPhone starting to play lets them go for a moment)
                    cancel(&mut st.resume_id);
                    st.resume_id = Some(timeout(shared, t.settle_ms, resume_cb));
                }
            }
            _ => {
                // Back here, or disconnected
                cancel_all(&mut st);
                st.taken = false;
                st.call = false;
                st.paused = false;
            }
        }
    }

    /// The user asks for the AirPods here: resume what was paused for another
    /// device and get the sound back
    pub fn use_here(&self) {
        info!("Handoff: the AirPods are wanted here");
        let was_paused = {
            let mut st = self.shared.state.borrow_mut();
            cancel(&mut st.resume_id);
            let p = st.paused;
            st.paused = false;
            p
        };
        if was_paused {
            (self.shared.callbacks.resume_players)();
        }
        // Even with nothing playing here: the user wants them here
        let mut st = self.shared.state.borrow_mut();
        restart_in(&self.shared, &mut st, self.shared.timings.play_delay_ms);
        st.how = Some(HandoffRestart::Any);
    }

    /// Another device has the AirPods for a call (until it has let them go
    /// for call_end_ms): nothing here should take them back
    pub fn in_call(&self) -> bool {
        let st = self.shared.state.borrow();
        st.enabled && st.call
    }

    /// A player started playing here
    pub fn playback_started(&self) {
        let mut st = self.shared.state.borrow_mut();
        if !st.enabled || !st.taken {
            return;
        }
        if st.call {
            info!("Handoff: playback started here during a call on another device: leaving the AirPods to it");
            return;
        }
        info!("Handoff: playback started here, getting the AirPods back");
        restart_in(&self.shared, &mut st, self.shared.timings.play_delay_ms);
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        cancel_all(&mut self.shared.state.borrow_mut());
    }
}
