//! Port of daemon/tests/test_link_trace.c: why the AirPods' link closed, from
//! BlueZ's signals, against a fake org.bluez (support/fake_bluez.rs)

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use fake_bluez::FAKE_ADAPTER_PATH;
use glib::prelude::*;
use glib::Variant;
use log::Level;
use rustpods::link_trace::LinkTrace;

fn airpods_path() -> String {
    format!("{}/dev_00_00_00_00_00_0A", FAKE_ADAPTER_PATH)
}

fn other_path() -> String {
    format!("{}/dev_00_00_00_00_00_0B", FAKE_ADAPTER_PATH)
}

#[derive(Default)]
struct Closed {
    closed: i32,
    left: bool,
    timeout: bool,
}

fn trace_new() -> (LinkTrace, Rc<RefCell<Closed>>) {
    let closed = Rc::new(RefCell::new(Closed::default()));
    let trace = LinkTrace::new().expect("trace");
    let c = closed.clone();
    trace.set_closed_callback(move |left, timeout| {
        let mut c = c.borrow_mut();
        c.closed += 1;
        c.left = left;
        c.timeout = timeout;
    });
    fake_bluez::sync();
    (trace, closed)
}

fn disconnected(path: &str, reason: &str) {
    fake_bluez::emit(
        path,
        "org.bluez.Device1",
        "Disconnected",
        (reason, "Connection terminated (fake)").to_variant(),
    );
}

fn wait_closed(closed: &Rc<RefCell<Closed>>, count: i32) {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    while closed.borrow().closed < count && Instant::now() < end {
        ctx.iteration(false);
    }
    fake_bluez::run(30);
    assert_eq!(closed.borrow().closed, count);
}

/* They closed it or stopped answering (taken by another device), or this
 * computer closed it */
fn test_reasons() {
    let (trace, closed) = trace_new();
    trace.set_device(Some(&airpods_path()));

    disconnected(&airpods_path(), "org.bluez.Reason.Remote");
    wait_closed(&closed, 1);
    assert!(closed.borrow().left);
    assert!(!closed.borrow().timeout);
    disconnected(&airpods_path(), "org.bluez.Reason.Timeout");
    wait_closed(&closed, 2);
    assert!(closed.borrow().left);
    assert!(closed.borrow().timeout);
    disconnected(&airpods_path(), "org.bluez.Reason.Local");
    wait_closed(&closed, 3);
    assert!(!closed.borrow().left);
    assert!(!closed.borrow().timeout);
    disconnected(&airpods_path(), "org.bluez.Reason.Unknown");
    wait_closed(&closed, 4);
    assert!(!closed.borrow().left);
}

/* Other devices, or no AirPods followed: not ours */
fn test_other_devices() {
    let (trace, closed) = trace_new();

    disconnected(&airpods_path(), "org.bluez.Reason.Remote");
    fake_bluez::run(50);
    trace.set_device(Some(&airpods_path()));
    disconnected(&other_path(), "org.bluez.Reason.Remote");
    fake_bluez::run(50);
    assert_eq!(closed.borrow().closed, 0);

    /* Followed elsewhere, then none */
    trace.set_device(Some(&other_path()));
    disconnected(&other_path(), "org.bluez.Reason.Remote");
    wait_closed(&closed, 1);
    trace.set_device(None);
    disconnected(&other_path(), "org.bluez.Reason.Remote");
    fake_bluez::run(50);
    assert_eq!(closed.borrow().closed, 1);
}

fn transport_state(path: &str, interface: &str, state: &str) {
    let changed = glib::VariantDict::new(None);
    changed.insert_value("State", &state.to_variant());
    let params = Variant::tuple_from_iter([
        interface.to_variant(),
        changed.end(),
        Vec::<String>::new().to_variant(),
    ]);
    fake_bluez::emit(
        path,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        params,
    );
}

/* The audio stream under the AirPods' path is logged, nothing else */
fn test_transport() {
    let (trace, _closed) = trace_new();
    trace.set_device(Some(&airpods_path()));

    /* Ignored ones first: logged, they would not match */
    log_capture::clear();
    transport_state(
        &format!("{}/sep2/fd0", other_path()),
        "org.bluez.MediaTransport1",
        "idle",
    );
    transport_state(&airpods_path(), "org.bluez.Device1", "idle");
    transport_state(
        &format!("{}/sep2/fd0", airpods_path()),
        "org.bluez.MediaTransport1",
        "active",
    );
    fake_bluez::run(50);
    log_capture::assert_exactly(&[(Level::Info, "Audio stream to the AirPods: active")]);
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn link_trace() {
    log_capture::init();
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/link-trace/reasons", test_reasons),
        ("/link-trace/other-devices", test_other_devices),
        ("/link-trace/transport", test_transport),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
}
