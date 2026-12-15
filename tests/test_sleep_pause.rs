//! Port of daemon/tests/test_sleep_pause.c: pause when falling asleep:
//! confidence threshold, cool-off period (made short, as meson.build does),
//! cancelled by waking up or by using the computer

#[path = "support/wait.rs"]
mod wait;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use rustpods::aap_protocol::{
    aap_build_sleep_detection_msg, AapSleepDetection, AAP_SLEEP_MSG_RESET, AAP_SLEEP_MSG_STATUS,
    AAP_SLEEP_MSG_THRESHOLD, AAP_SLEEP_RESET_USER_ACTIVE, AAP_SLEEP_STATUS_ASLEEP,
};
use rustpods::sleep_pause::{SleepPause, SleepPauseCallbacks};
use wait::{run_for, wait_for};

/// Same value as meson.build passes to the C test
const COOL_OFF_MS: u64 = 1000;

/// The tests share the default main context: one at a time
static LOCK: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct Data {
    enabled: Cell<bool>,
    idle_ms: Cell<i64>,
    pauses: Cell<i32>,
    rewind: Cell<i32>,
    sent: RefCell<Vec<Vec<u8>>>,
}

struct Fixture {
    sp: SleepPause,
    d: Rc<Data>,
    _serial: MutexGuard<'static, ()>,
}

fn fixture_setup() -> Fixture {
    let serial = serial();
    let d = Rc::new(Data {
        enabled: Cell::new(true),
        idle_ms: Cell::new(60 * 60 * 1000),
        pauses: Cell::new(0),
        rewind: Cell::new(0),
        sent: RefCell::new(Vec::new()),
    });
    let (d1, d2, d3, d4) = (d.clone(), d.clone(), d.clone(), d.clone());
    let sp = SleepPause::with_cool_off(
        SleepPauseCallbacks {
            send: Box::new(move |data| d1.sent.borrow_mut().push(data.to_vec())),
            is_enabled: Box::new(move || d2.enabled.get()),
            idle_ms: Box::new(move || d3.idle_ms.get()),
            pause_media: Box::new(move |rewind| {
                d4.pauses.set(d4.pauses.get() + 1);
                d4.rewind.set(rewind);
            }),
        },
        COOL_OFF_MS,
    );
    Fixture {
        sp,
        d,
        _serial: serial,
    }
}

fn status(f: &Fixture, state: u8, confidence: u8, rewind: i32) {
    let msg = AapSleepDetection {
        msg_type: AAP_SLEEP_MSG_STATUS,
        status: state,
        confidence,
        rewind_seconds: rewind,
    };
    f.sp.handle(&msg);
}

fn sent(f: &Fixture, msg_type: u8, value: u8) -> bool {
    let expected = aap_build_sleep_detection_msg(msg_type, value);
    f.d.sent.borrow().iter().any(|m| m[..] == expected[..])
}

#[test]
fn test_threshold_sent() {
    let f = fixture_setup();
    f.sp.setting_changed(true);
    assert!(sent(&f, AAP_SLEEP_MSG_THRESHOLD, 65));
}

/// Not at once: after the cool-off, rewound to when the user fell asleep:
/// the AirPods' estimate plus the cool-off
#[test]
fn test_pause_after_cool_off() {
    let f = fixture_setup();
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 50);
    assert_eq!(f.d.pauses.get(), 0);

    // A later report doesn't move the starting point
    run_for(COOL_OFF_MS / 2);
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 70, 5);

    run_for(COOL_OFF_MS / 2 + 300);
    wait_for(|| f.d.pauses.get() >= 1);
    assert_eq!(f.d.pauses.get(), 1);
    assert_eq!(f.d.rewind.get(), 50 + (COOL_OFF_MS / 1000) as i32);
}

#[test]
fn test_low_confidence() {
    let f = fixture_setup();
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 64, 0);
    run_for(COOL_OFF_MS + 300);
    assert_eq!(f.d.pauses.get(), 0);
}

#[test]
fn test_awake_again() {
    let f = fixture_setup();
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 0);
    run_for(COOL_OFF_MS / 2);
    status(&f, 0x02, 64, 0);
    run_for(COOL_OFF_MS + 300);
    assert_eq!(f.d.pauses.get(), 0);
}

/// Sitting still at the computer is not sleeping
#[test]
fn test_computer_used() {
    let f = fixture_setup();
    f.d.idle_ms.set(10); // Input during the cool-off
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 0);
    run_for(COOL_OFF_MS + 300);
    assert_eq!(f.d.pauses.get(), 0);
    assert!(sent(&f, AAP_SLEEP_MSG_RESET, AAP_SLEEP_RESET_USER_ACTIVE));
    assert!(sent(&f, AAP_SLEEP_MSG_THRESHOLD, 65));
}

/// Not on GNOME: no idle time, the AirPods decide. A desktop with no idle
/// reporting must not read as "in use", or the playback would never be
/// paused there
#[test]
fn test_idle_unknown() {
    let f = fixture_setup();
    f.d.idle_ms.set(-1);
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 0);
    run_for(COOL_OFF_MS + 300);
    wait_for(|| f.d.pauses.get() >= 1);
    assert_eq!(f.d.pauses.get(), 1);
}

#[test]
fn test_setting_off() {
    let f = fixture_setup();
    f.d.enabled.set(false);
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 0);
    run_for(COOL_OFF_MS + 300);
    assert_eq!(f.d.pauses.get(), 0);
}

#[test]
fn test_disconnected_meanwhile() {
    let f = fixture_setup();
    status(&f, AAP_SLEEP_STATUS_ASLEEP, 65, 0);
    f.sp.session_ended();
    run_for(COOL_OFF_MS + 300);
    assert_eq!(f.d.pauses.get(), 0);
}
