//! Port of daemon/src/sleep_pause.c
//!
//! "Pause Media When Falling Asleep": the AirPods report that the user fell
//! asleep, with a confidence; the host decides. Like on an iPhone, nothing
//! happens at once: after a cool-off period without the user touching the
//! computer, playback is paused and rewound a little.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::info;

use crate::aap_protocol::{
    aap_build_sleep_detection_msg, AapSleepDetection, AAP_SLEEP_MSG_RESET, AAP_SLEEP_MSG_STATUS,
    AAP_SLEEP_MSG_THRESHOLD, AAP_SLEEP_RESET_USER_ACTIVE, AAP_SLEEP_STATUS_ASLEEP,
};

/// Confidence the AirPods must reach, also sent to them
pub const SLEEP_CONFIDENCE_THRESHOLD: u8 = 65;

/// Time between the detection and the pause: the AirPods also report
/// sleep for a user sitting still, who will touch the computer meanwhile
/// (C `SLEEP_COOL_OFF_MS`, shortened to 1000 by meson.build for the tests)
pub const SLEEP_COOL_OFF_MS: u64 = 10 * 60 * 1000;

/// Sends a packet to the AirPods
pub type SendFn = Box<dyn Fn(&[u8])>;

pub struct SleepPauseCallbacks {
    /// Send a packet to the AirPods
    pub send: SendFn,
    /// Whether the setting is on, on the AirPods
    pub is_enabled: Box<dyn Fn() -> bool>,
    /// Milliseconds since the last keyboard or mouse input, -1 if unknown
    pub idle_ms: Box<dyn Fn() -> i64>,
    /// Pause what is playing and replay the last seconds
    pub pause_media: Box<dyn Fn(i32)>,
}

#[derive(Default)]
struct State {
    cool_off_id: Option<SourceId>,
    rewind_seconds: i32, // AirPods' estimate when sleep was detected
    detected_us: i64,    // When it was detected
}

struct Shared {
    callbacks: SleepPauseCallbacks,
    cool_off_ms: u64,
    state: RefCell<State>,
}

pub struct SleepPause {
    shared: Rc<Shared>,
}

fn send_msg(shared: &Shared, msg_type: u8, value: u8) {
    let msg = aap_build_sleep_detection_msg(msg_type, value);
    (shared.callbacks.send)(&msg);
}

fn cancel_cool_off(st: &mut State) {
    if let Some(id) = st.cool_off_id.take() {
        id.remove();
    }
}

fn cool_off_done_cb(shared: &Rc<Shared>) {
    shared.state.borrow_mut().cool_off_id = None;

    // Turned off meanwhile
    if !(shared.callbacks.is_enabled)() {
        return;
    }

    // Used the computer meanwhile: awake after all. Tell the AirPods, and
    // arm the detection again.
    let idle = (shared.callbacks.idle_ms)();
    if idle >= 0 && idle < shared.cool_off_ms as i64 {
        info!("Sleep detection: the computer was used meanwhile, not pausing");
        send_msg(shared, AAP_SLEEP_MSG_RESET, AAP_SLEEP_RESET_USER_ACTIVE);
        send_msg(shared, AAP_SLEEP_MSG_THRESHOLD, SLEEP_CONFIDENCE_THRESHOLD);
        return;
    }

    // Back to when the user fell asleep: the AirPods' estimate, plus the
    // time playback kept going since
    let rewind = {
        let st = shared.state.borrow();
        let elapsed_s = (glib::monotonic_time() - st.detected_us + 500_000) / 1_000_000;
        st.rewind_seconds + elapsed_s as i32
    };
    info!("Sleep detection: pausing playback, rewinding {rewind} s");
    (shared.callbacks.pause_media)(rewind);
}

impl SleepPause {
    pub fn new(callbacks: SleepPauseCallbacks) -> SleepPause {
        SleepPause::with_cool_off(callbacks, SLEEP_COOL_OFF_MS)
    }

    /// Same, with another cool-off period (the tests shorten it)
    pub fn with_cool_off(callbacks: SleepPauseCallbacks, cool_off_ms: u64) -> SleepPause {
        SleepPause {
            shared: Rc::new(Shared {
                callbacks,
                cool_off_ms,
                state: RefCell::new(State::default()),
            }),
        }
    }

    /// The AirPods reported the setting (on or off)
    pub fn setting_changed(&self, enabled: bool) {
        if enabled {
            send_msg(
                &self.shared,
                AAP_SLEEP_MSG_THRESHOLD,
                SLEEP_CONFIDENCE_THRESHOLD,
            );
        } else {
            cancel_cool_off(&mut self.shared.state.borrow_mut());
        }
    }

    /// A sleep detection message from the AirPods
    pub fn handle(&self, msg: &AapSleepDetection) {
        if msg.msg_type != AAP_SLEEP_MSG_STATUS {
            return;
        }

        info!(
            "Sleep detection: {}, confidence {}, rewind {} s",
            if msg.status == AAP_SLEEP_STATUS_ASLEEP {
                "asleep"
            } else {
                "awake"
            },
            msg.confidence,
            msg.rewind_seconds
        );

        if !(self.shared.callbacks.is_enabled)() {
            return;
        }

        let mut st = self.shared.state.borrow_mut();
        if msg.status != AAP_SLEEP_STATUS_ASLEEP {
            if st.cool_off_id.is_some() {
                info!("Sleep detection: awake again, not pausing");
            }
            cancel_cool_off(&mut st);
            return;
        }

        if msg.confidence < SLEEP_CONFIDENCE_THRESHOLD {
            return;
        }

        // The first report dates the sleep; later ones change nothing
        if st.cool_off_id.is_none() {
            st.rewind_seconds = msg.rewind_seconds;
            st.detected_us = glib::monotonic_time();
            info!(
                "Sleep detection: pausing in {} min unless the computer is used",
                self.shared.cool_off_ms / 60000
            );
            let weak: Weak<Shared> = Rc::downgrade(&self.shared);
            st.cool_off_id = Some(glib::timeout_add_local(
                Duration::from_millis(self.shared.cool_off_ms),
                move || {
                    if let Some(shared) = weak.upgrade() {
                        cool_off_done_cb(&shared);
                    }
                    ControlFlow::Break
                },
            ));
        }
    }

    /// The AirPods disconnected: forget a pending pause
    pub fn session_ended(&self) {
        cancel_cool_off(&mut self.shared.state.borrow_mut());
    }
}

impl Drop for SleepPause {
    fn drop(&mut self) {
        cancel_cool_off(&mut self.shared.state.borrow_mut());
    }
}
