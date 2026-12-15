//! Port of daemon/src/relink.c
//!
//! Reconnects the AirPods on purpose, a few times in a row: they only take
//! this computer for an Apple device once they read its new identity, at
//! the second connection after the change. Disconnecting and connecting
//! are left to the callbacks.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::info;

/// Connection attempts per reconnection
pub const RELINK_CONNECT_TRIES: i32 = 3;

pub struct RelinkCallbacks {
    /// Disconnect the AirPods from this computer
    pub disconnect: Box<dyn Fn()>,
    /// Connect them
    pub connect: Box<dyn Fn()>,
    /// Reconnecting them, until done or given up (optional)
    pub reconnecting: Option<Box<dyn Fn(bool)>>,
}

/// Delays (C: compile-time `#define`s, shortened by meson.build for the tests)
#[derive(Debug, Clone, Copy)]
pub struct RelinkTimings {
    /// Before disconnecting: the new identity is published by then, and the
    /// AirPods have settled since connecting
    pub settle_ms: u64,
    /// Disconnected: connecting again right away may find BlueZ busy
    pub pause_ms: u64,
    /// No answer from a step by then: give up
    pub step_ms: u64,
}

impl Default for RelinkTimings {
    fn default() -> Self {
        RelinkTimings {
            settle_ms: 2000,
            pause_ms: 1000,
            step_ms: 30000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RelinkStep {
    #[default]
    Idle,
    Settling, // Connected, disconnecting next
    Disconnecting,
    Pausing, // Disconnected, connecting next
    Connecting,
}

#[derive(Default)]
struct State {
    step: RelinkStep,
    remaining: i32,
    connect_tries: i32,
    timer_id: Option<SourceId>, // Next step, or giving up
    freed: bool,                // Nobody to tell any more (relink_free)
}

struct Shared {
    callbacks: RelinkCallbacks,
    timings: RelinkTimings,
    state: RefCell<State>,
}

pub struct Relink {
    shared: Rc<Shared>,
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

fn cancel_timer(st: &mut State) {
    if let Some(id) = st.timer_id.take() {
        id.remove();
    }
}

fn finish(shared: &Rc<Shared>, how: &str) {
    let tell = {
        let mut st = shared.state.borrow_mut();
        cancel_timer(&mut st);
        let was_running = st.step != RelinkStep::Idle;
        st.step = RelinkStep::Idle;
        st.remaining = 0;
        if was_running {
            info!("Reconnecting the AirPods: {how}");
        }
        was_running && !st.freed
    };
    if tell {
        if let Some(cb) = &shared.callbacks.reconnecting {
            cb(false);
        }
    }
}

fn on_give_up(shared: &Rc<Shared>) {
    shared.state.borrow_mut().timer_id = None;
    finish(shared, "no answer, giving up");
}

fn wait_for_step(shared: &Rc<Shared>, step: RelinkStep) {
    let mut st = shared.state.borrow_mut();
    cancel_timer(&mut st);
    st.step = step;
    st.timer_id = Some(timeout(shared, shared.timings.step_ms, on_give_up));
}

fn on_settled(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.timer_id = None;
        info!(
            "Reconnecting the AirPods so that they read this computer's identity ({} left)",
            st.remaining
        );
    }
    wait_for_step(shared, RelinkStep::Disconnecting);
    (shared.callbacks.disconnect)();
}

fn on_paused(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.timer_id = None;
        st.connect_tries += 1;
    }
    wait_for_step(shared, RelinkStep::Connecting);
    (shared.callbacks.connect)();
}

fn pause_then_connect(shared: &Rc<Shared>) {
    let mut st = shared.state.borrow_mut();
    cancel_timer(&mut st);
    st.step = RelinkStep::Pausing;
    st.timer_id = Some(timeout(shared, shared.timings.pause_ms, on_paused));
}

fn settle(shared: &Rc<Shared>) {
    let mut st = shared.state.borrow_mut();
    cancel_timer(&mut st);
    st.step = RelinkStep::Settling;
    st.connect_tries = 0;
    st.timer_id = Some(timeout(shared, shared.timings.settle_ms, on_settled));
}

impl Relink {
    pub fn new(callbacks: RelinkCallbacks) -> Relink {
        Relink::with_timings(callbacks, RelinkTimings::default())
    }

    /// Same, with other delays (the tests shorten them)
    pub fn with_timings(callbacks: RelinkCallbacks, timings: RelinkTimings) -> Relink {
        Relink {
            shared: Rc::new(Shared {
                callbacks,
                timings,
                state: RefCell::new(State::default()),
            }),
        }
    }

    /// Reconnect them this many times, starting shortly (call while connected)
    pub fn start(&self, times: i32) {
        if times <= 0 {
            return;
        }
        let was_running = {
            let mut st = self.shared.state.borrow_mut();
            let was = st.step != RelinkStep::Idle;
            st.remaining = times;
            was
        };
        settle(&self.shared);
        if !was_running {
            if let Some(cb) = &self.shared.callbacks.reconnecting {
                cb(true);
            }
        }
    }

    /// The same, disconnecting at once: they settled already
    pub fn start_now(&self, times: i32) {
        self.start(times);
        {
            let mut st = self.shared.state.borrow_mut();
            if st.step != RelinkStep::Settling {
                return;
            }
            cancel_timer(&mut st);
        }
        on_settled(&self.shared);
    }

    /// The link to the AirPods opened (once announced)
    pub fn link_opened(&self) {
        let done = {
            let mut st = self.shared.state.borrow_mut();
            if st.step != RelinkStep::Connecting {
                return;
            }
            st.remaining -= 1;
            st.remaining <= 0
        };
        if done {
            finish(&self.shared, "done");
        } else {
            settle(&self.shared);
        }
    }

    /// BlueZ answered the disconnect callback's request
    pub fn disconnect_done(&self) {
        // BlueZ answers once the link is down, its signals come earlier
        let step = self.shared.state.borrow().step;
        if step == RelinkStep::Disconnecting {
            pause_then_connect(&self.shared);
        }
    }

    /// BlueZ answered the connect callback's request
    pub fn connect_done(&self, connected: bool) {
        let (step, tries) = {
            let st = self.shared.state.borrow();
            (st.step, st.connect_tries)
        };
        if step != RelinkStep::Connecting || connected {
            return;
        }
        if tries < RELINK_CONNECT_TRIES {
            pause_then_connect(&self.shared);
        } else {
            finish(&self.shared, "could not connect, giving up");
        }
    }

    /// The link to the AirPods closed
    pub fn link_closed(&self) {
        // Gone before being disconnected, or again while connecting: connect
        // them back all the same
        let (step, tries) = {
            let st = self.shared.state.borrow();
            (st.step, st.connect_tries)
        };
        if step == RelinkStep::Settling
            || (step == RelinkStep::Connecting && tries < RELINK_CONNECT_TRIES)
        {
            pause_then_connect(&self.shared);
        }
    }
}

impl Drop for Relink {
    fn drop(&mut self) {
        self.shared.state.borrow_mut().freed = true; // Nobody to tell any more
        finish(&self.shared, "stopped");
    }
}
