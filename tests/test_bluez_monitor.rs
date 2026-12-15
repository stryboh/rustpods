//! Port of daemon/tests/test_bluez_monitor.c: BlueZ monitoring against a fake
//! org.bluez (support/fake_bluez.rs)

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use glib::prelude::*;
use rustpods::bluez_monitor::{
    bluez_device_connect, BluezDeviceInfo, BluezMonitor, AIRPODS_UUID, BLUEZ_BUSY_SETTLE_MS,
    BLUEZ_DEVICE_INTERFACE,
};

const ADDRESS_A: &str = "00:00:00:00:00:0A";
const ADDRESS_B: &str = "00:00:00:00:00:0B";

struct Paths {
    a: String,
    b: String,
    headset: String,
}

/* Two pairs of AirPods and a headset, none connected */
fn add_devices() -> Paths {
    fake_bluez::reset();
    Paths {
        a: fake_bluez::add_device(ADDRESS_A, "AirPods A", true, false, false),
        b: fake_bluez::add_device(ADDRESS_B, "AirPods B", true, false, false),
        headset: fake_bluez::add_device("00:00:00:00:00:0C", "Headset", false, false, false),
    }
}

fn set_connected(path: &str, connected: bool) {
    fake_bluez::set(path, "Connected", connected.to_variant(), true);
}

/* ============================================================================
 * The monitor under test
 * ========================================================================== */

#[derive(Default)]
struct Counts {
    connected: i32,
    disconnected: i32,
    last_path: Option<String>,
}

struct Events {
    monitor: BluezMonitor,
    counts: Rc<RefCell<Counts>>,
}

fn events_start() -> (Events, Paths) {
    let paths = add_devices();
    let counts = Rc::new(RefCell::new(Counts::default()));
    let monitor = BluezMonitor::new().expect("monitor");
    let c = counts.clone();
    monitor.set_connected_callback(move |device: &BluezDeviceInfo| {
        let mut c = c.borrow_mut();
        c.connected += 1;
        c.last_path = Some(device.object_path.clone());
    });
    let c = counts.clone();
    monitor.set_disconnected_callback(move |device: &BluezDeviceInfo| {
        let mut c = c.borrow_mut();
        c.disconnected += 1;
        c.last_path = Some(device.object_path.clone());
    });
    assert!(monitor.start());
    fake_bluez::sync();
    (Events { monitor, counts }, paths)
}

fn wait_for(ev: &Events, connected: i32, disconnected: i32) {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    loop {
        let (c, d) = {
            let counts = ev.counts.borrow();
            (counts.connected, counts.disconnected)
        };
        if (c >= connected && d >= disconnected) || Instant::now() >= end {
            break;
        }
        ctx.iteration(false);
    }
    /* Then nothing more than expected */
    fake_bluez::run(50);
    assert_eq!(ev.counts.borrow().connected, connected);
    assert_eq!(ev.counts.borrow().disconnected, disconnected);
}

fn last_path(ev: &Events) -> Option<String> {
    ev.counts.borrow().last_path.clone()
}

/* ============================================================================
 * Tests
 * ========================================================================== */

/* AirPods already connected at start are found, other devices are not */
fn test_existing() {
    let (ev, p) = events_start();
    fake_bluez::set(&p.a, "Connected", true.to_variant(), false);
    fake_bluez::set(&p.headset, "Connected", true.to_variant(), false);

    ev.monitor.check_existing_devices();
    assert_eq!(ev.counts.borrow().connected, 1);
    assert_eq!(last_path(&ev).as_deref(), Some(p.a.as_str()));
}

fn test_connect_disconnect() {
    let (ev, p) = events_start();

    set_connected(&p.headset, true);
    set_connected(&p.a, true);
    wait_for(&ev, 1, 0);
    assert_eq!(last_path(&ev).as_deref(), Some(p.a.as_str()));

    set_connected(&p.headset, false);
    set_connected(&p.a, false);
    wait_for(&ev, 1, 1);
    assert_eq!(last_path(&ev).as_deref(), Some(p.a.as_str()));
}

/* First pairing: connected before BlueZ knows the services, the AirPods
 * are recognised when the UUIDs come (issue #12), once */
fn test_uuids_late() {
    let (ev, p) = events_start();
    let uuids = vec!["0000110b-0000-1000-8000-00805f9b34fb", AIRPODS_UUID];
    fake_bluez::set(&p.a, "UUIDs", Vec::<String>::new().to_variant(), false);

    set_connected(&p.a, true);
    wait_for(&ev, 0, 0);
    fake_bluez::set(&p.a, "UUIDs", uuids.to_variant(), true);
    wait_for(&ev, 1, 0);
    assert_eq!(last_path(&ev).as_deref(), Some(p.a.as_str()));
    fake_bluez::set(&p.a, "UUIDs", uuids.to_variant(), true);
    wait_for(&ev, 1, 0);

    /* Services resolved while not connected: nothing */
    fake_bluez::set(&p.b, "UUIDs", uuids.to_variant(), true);
    wait_for(&ev, 1, 0);
}

/* Our battery provider dropping Battery1 when the link closes is no
 * departure: the AirPods are still connected to BlueZ */
fn test_battery_removed() {
    let (ev, p) = events_start();
    set_connected(&p.a, true);
    wait_for(&ev, 1, 0);

    fake_bluez::remove_interfaces(&p.a, &["org.bluez.Battery1"]);
    wait_for(&ev, 1, 0);

    /* Unpaired: the device object goes away */
    fake_bluez::remove_interfaces(
        &p.a,
        &[
            "org.bluez.Battery1",
            BLUEZ_DEVICE_INTERFACE,
            "org.freedesktop.DBus.Properties",
        ],
    );
    wait_for(&ev, 1, 1);
}

/* Two pairs paired: the one followed is kept while it is connected */
fn test_other_pair() {
    let (ev, p) = events_start();
    set_connected(&p.a, true);
    wait_for(&ev, 1, 0);

    set_connected(&p.b, true);
    wait_for(&ev, 1, 0);
    set_connected(&p.b, false);
    wait_for(&ev, 1, 0);

    /* A leaves: B is followed from its next connection */
    set_connected(&p.a, false);
    wait_for(&ev, 1, 1);
    set_connected(&p.b, true);
    wait_for(&ev, 2, 1);
    assert_eq!(last_path(&ev).as_deref(), Some(p.b.as_str()));

    /* Now A is the other one, even removed */
    set_connected(&p.a, true);
    wait_for(&ev, 2, 1);
    fake_bluez::remove_interfaces(&p.a, &[BLUEZ_DEVICE_INTERFACE]);
    wait_for(&ev, 2, 1);
    set_connected(&p.b, false);
    wait_for(&ev, 2, 2);
    assert_eq!(last_path(&ev).as_deref(), Some(p.b.as_str()));
}

/* Both connected at start: one of them, only */
fn test_existing_two_pairs() {
    let (ev, p) = events_start();
    fake_bluez::set(&p.a, "Connected", true.to_variant(), false);
    fake_bluez::set(&p.b, "Connected", true.to_variant(), false);

    ev.monitor.check_existing_devices();
    assert_eq!(ev.counts.borrow().connected, 1);
}

/* ============================================================================
 * Connecting, with BlueZ stuck "busy" (wait shortened to 100 ms, as in
 * meson.build)
 * ========================================================================== */

#[derive(Default, Clone)]
struct Connected {
    done: bool,
    connected: bool,
    error: Option<String>,
}

fn connect_start(path: &str) -> Rc<RefCell<Connected>> {
    let result = Rc::new(RefCell::new(Connected::default()));
    let r = result.clone();
    bluez_device_connect(path, move |connected, error| {
        *r.borrow_mut() = Connected {
            done: true,
            connected,
            error: error.map(str::to_string),
        };
    });
    result
}

fn wait_done(result: &Rc<RefCell<Connected>>) -> Connected {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    while !result.borrow().done && Instant::now() < end {
        ctx.iteration(false);
    }
    result.borrow().clone()
}

fn connect_and_wait(path: &str) -> Connected {
    let result = wait_done(&connect_start(path));
    assert!(result.done);
    result
}

const BUSY: &str = "org.bluez.Error.InProgress";

fn test_connect() {
    let p = add_devices();

    let result = connect_and_wait(&p.a);
    assert!(result.connected);
    assert!(result.error.is_none());

    /* Refused: said so, nothing more */
    fake_bluez::fail("Connect", true);
    let result = connect_and_wait(&p.a);
    assert!(!result.connected);
    assert!(result.error.unwrap().contains("Failed (fake)"));
    fake_bluez::settle();
    assert_eq!(fake_bluez::calls("Connect"), 2);
    assert_eq!(fake_bluez::calls("Disconnect"), 0);
}

/* Busy because the AirPods were connecting by themselves: left alone */
fn test_connect_busy() {
    let p = add_devices();
    fake_bluez::fail_with("Connect", BUSY, 1);
    let result = connect_start(&p.a);
    fake_bluez::wait_calls("Connect", 1);
    fake_bluez::set(&p.a, "Connected", true.to_variant(), false);

    let result = wait_done(&result);
    assert!(result.connected);
    assert_eq!(fake_bluez::calls("Disconnect"), 0);
    assert_eq!(fake_bluez::calls("Connect"), 1);
}

/* Stuck: cancelled, then once more; stuck again, given up */
fn test_connect_stuck() {
    let p = add_devices();
    fake_bluez::fail_with("Connect", BUSY, 1);
    let result = connect_and_wait(&p.a);
    assert!(result.connected);
    assert_eq!(fake_bluez::calls("Disconnect"), 1);
    assert_eq!(fake_bluez::calls("Connect"), 2);

    let p = add_devices();
    fake_bluez::fail_with("Connect", BUSY, -1);
    let result = connect_and_wait(&p.a);
    assert!(!result.connected);
    fake_bluez::settle();
    assert_eq!(fake_bluez::calls("Disconnect"), 1);
    assert_eq!(fake_bluez::calls("Connect"), 2);
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn bluez_monitor() {
    log_capture::init();
    BLUEZ_BUSY_SETTLE_MS.store(100, Ordering::Relaxed);
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/bluez-monitor/existing", test_existing),
        ("/bluez-monitor/existing-two-pairs", test_existing_two_pairs),
        ("/bluez-monitor/connect-disconnect", test_connect_disconnect),
        ("/bluez-monitor/uuids-late", test_uuids_late),
        ("/bluez-monitor/battery-removed", test_battery_removed),
        ("/bluez-monitor/other-pair", test_other_pair),
        ("/bluez-connect/connect", test_connect),
        ("/bluez-connect/busy", test_connect_busy),
        ("/bluez-connect/stuck", test_connect_stuck),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
}
