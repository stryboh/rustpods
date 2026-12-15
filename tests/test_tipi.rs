//! Port of daemon/tests/test_tipi.c: sharing the AirPods with an Apple
//! device, with made-up addresses and the delays shortened (reconnection:
//! 20 ms then 30 ms, giving up: 150 ms, same list again: 50 ms, pods
//! switching: 100 ms, alone check: 200 ms)

#[path = "support/wait.rs"]
mod wait;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use rustpods::aap_protocol::{AapHost, AapHosts};
use rustpods::tipi::{Tipi, TipiCallbacks, TipiTimings};
use wait::{run_for, wait_for};

const ME: &str = "11:22:33:44:55:66";
const PHONE: &str = "AA:BB:CC:DD:EE:01";

/// The tests share the default main context: one at a time
static LOCK: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Calls {
    sent: Cell<i32>,
    last: RefCell<Vec<u8>>,
    reconnects: Cell<i32>,
    reconnecting: Cell<i32>, // Times announced, and ended
    reconnected: Cell<i32>,
    relinks: Cell<i32>,
}

fn inc(c: &Cell<i32>) {
    c.set(c.get() + 1);
}

fn host(address: &str, status: u8, flags: u8) -> AapHost {
    AapHost {
        address: address.to_owned(),
        status,
        flags,
    }
}

fn table(my_status: u8, my_flags: u8, phone_status: u8, phone_flags: u8) -> AapHosts {
    AapHosts {
        hosts: vec![
            host(PHONE, phone_status, phone_flags),
            host(ME, my_status, my_flags),
        ],
        ..Default::default()
    }
}

fn alone_table() -> AapHosts {
    AapHosts {
        hosts: vec![host(ME, 2, 0x06)],
        ..Default::default()
    }
}

fn new_tipi(calls: &Rc<Calls>) -> Tipi {
    let (c1, c2, c3, c4) = (calls.clone(), calls.clone(), calls.clone(), calls.clone());
    Tipi::with_timings(
        TipiCallbacks {
            send: Box::new(move |data| {
                inc(&c1.sent);
                *c1.last.borrow_mut() = data.to_vec();
                true
            }),
            reconnect: Box::new(move || inc(&c2.reconnects)),
            reconnecting: Some(Box::new(move |on| {
                if on {
                    inc(&c3.reconnecting)
                } else {
                    inc(&c3.reconnected)
                }
            })),
            relink: Box::new(move || inc(&c4.relinks)),
        },
        TipiTimings {
            reconnect_first_ms: 20,
            reconnect_next_ms: 30,
            reconnect_give_up_ms: 150,
            list_repeat_ms: 50,
            swap_window_ms: 100,
            alone_check_ms: 200,
            ..Default::default()
        },
    )
}

fn new_session(calls: &Rc<Calls>) -> Tipi {
    let tipi = new_tipi(calls);
    tipi.set_enabled(true);
    tipi.link_opened();
    tipi
}

/// Another device connected: both listed, the one playing first, once
#[test]
fn test_list() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let phone_first: [u8; 19] = [
        0x04, 0x00, 0x04, 0x00, 0x14, 0x00, 0x02, 0x01, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0x66, 0x55,
        0x44, 0x33, 0x22, 0x11,
    ];

    // Alone: nothing to list
    let mut hosts = table(2, 0x04, 0, 0x01);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 0);

    hosts = table(2, 0x04, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 1);
    assert_eq!(calls.last.borrow()[..], phone_first[..]);

    // Not taken yet, or taken: not again
    tipi.hosts_changed(&hosts, ME);
    hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 1);

    // Playing here: this computer first
    hosts = table(2, 0x07, 2, 0x11);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 2);
    assert_eq!(calls.last.borrow()[7..13], phone_first[13..19]);

    // Forgotten by the pod taking over, the other device dropped: again
    let alone = alone_table();
    tipi.hosts_changed(&alone, ME);
    assert_eq!(calls.sent.get(), 2); // Just sent
    run_for(60);
    tipi.hosts_changed(&alone, ME);
    assert_eq!(calls.sent.get(), 3);
    assert_eq!(calls.last.borrow()[13..19], phone_first[7..13]);

    // New session, playing here from the start
    tipi.link_opened();
    hosts = table(2, 0x06, 2, 0x10);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 4);
    assert_eq!(calls.last.borrow()[7..13], phone_first[13..19]);

    // Own address unknown, or disabled: nothing
    tipi.link_opened();
    tipi.hosts_changed(&hosts, "");
    tipi.set_enabled(false);
    tipi.hosts_changed(&hosts, ME);
    assert_eq!(calls.sent.get(), 4);
}

/// Playback here with another device connected: this computer plays
#[test]
fn test_playback() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let plays: [u8; 11] = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x06, 0x01, 0x00, 0x00, 0x00,
    ];

    let mut hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    calls.sent.set(0); // The list, sent on each session
    tipi.playback_started();
    assert_eq!(calls.sent.get(), 1);
    assert_eq!(calls.last.borrow()[..], plays[..]);

    // Already the one playing, or alone: nothing to say
    hosts = table(2, 0x07, 2, 0x11);
    tipi.hosts_changed(&hosts, ME);
    let sent = calls.sent.get();
    tipi.playback_started();
    assert_eq!(calls.sent.get(), sent);
    hosts = table(2, 0x04, 0, 0x01);
    tipi.hosts_changed(&hosts, ME);
    let sent = calls.sent.get();
    tipi.playback_started();
    assert_eq!(calls.sent.get(), sent);
}

/// The primary pod comes out, the other one stays in
fn swap_pods(tipi: &Tipi) {
    tipi.ear_changed(true, true, false);
    tipi.ear_changed(false, true, false);
}

/// Dropped for the device playing as the pods switch: back, a few tries
/// until the link opens
#[test]
fn test_dropped() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);

    let mut hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    hosts = table(0, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    tipi.link_closed(true);
    run_for(10);
    assert_eq!(calls.reconnects.get(), 0);
    wait_for(|| calls.reconnects.get() >= 1);
    assert_eq!(calls.reconnects.get(), 1);
    wait_for(|| calls.reconnects.get() >= 3);
    assert_eq!(calls.reconnects.get(), 3);
    assert_eq!(calls.reconnecting.get(), 1);
    assert_eq!(calls.reconnected.get(), 0);
    wait_for(|| calls.reconnected.get() >= 1); // Gave up
    assert_eq!(calls.reconnected.get(), 1);

    // Back at the first try: no more
    hosts = table(2, 0x05, 2, 0x13);
    tipi.link_opened();
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.link_closed(true);
    wait_for(|| calls.reconnects.get() >= 4);
    tipi.link_opened();
    assert_eq!(calls.reconnected.get(), 2);
    run_for(100);
    assert_eq!(calls.reconnects.get(), 4);

    // Dropped again right after: let it be
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.link_closed(true);
    run_for(100);
    assert_eq!(calls.reconnects.get(), 4);
}

/// Left otherwise: stays disconnected
#[test]
fn test_not_dropped() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);

    // Taken by another device, pods in place: the user chose it
    let mut hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    tipi.ear_changed(true, true, false);
    tipi.link_closed(true);

    // The primary pod came out a while ago
    tipi.link_opened();
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    run_for(120);
    tipi.link_closed(true);

    // Playing here
    tipi.link_opened();
    hosts = table(2, 0x07, 2, 0x11);
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.link_closed(true);

    // Put away
    tipi.link_opened();
    hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    tipi.ear_changed(true, false, false);
    tipi.ear_changed(false, false, false);
    tipi.link_closed(true);

    // Disconnected from here
    tipi.link_opened();
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.link_closed(false);

    // Alone
    tipi.link_opened();
    hosts = table(2, 0x04, 0, 0x01);
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.link_closed(true);

    // Disabled
    tipi.link_opened();
    hosts = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&hosts, ME);
    swap_pods(&tipi);
    tipi.set_enabled(false);
    tipi.link_closed(true);

    run_for(150);
    assert_eq!(calls.reconnects.get(), 0);
    assert_eq!(calls.reconnecting.get(), 0);
}

/// A session: opened, its tables, then the alone check's time
fn session(tipi: &Tipi, hosts: &AapHosts) {
    tipi.link_closed(false);
    tipi.link_opened();
    tipi.hosts_changed(hosts, ME);
    run_for(250);
}

/// Alone after connecting: reconnected once, whether a phone is around or
/// not; again once the AirPods left by themselves (their case)
#[test]
fn test_alone() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let alone = alone_table();
    tipi.hosts_changed(&alone, ME);
    run_for(150);
    assert_eq!(calls.relinks.get(), 0);
    wait_for(|| calls.relinks.get() >= 1);
    assert_eq!(calls.relinks.get(), 1);

    // Back from that reconnection (closed here), still alone: not again
    session(&tipi, &alone);
    session(&tipi, &alone);
    assert_eq!(calls.relinks.get(), 1);

    // Put away, out again, alone: once more
    tipi.ear_changed(false, false, true);
    tipi.link_closed(true);
    tipi.link_opened();
    tipi.hosts_changed(&alone, ME);
    wait_for(|| calls.relinks.get() >= 2);
    assert_eq!(calls.relinks.get(), 2);
}

/// The other device seen since: worth one again (BlueZ before 5.73 does not
/// tell who closed the link)
#[test]
fn test_alone_after_phone() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let alone = alone_table();
    let with_phone = table(2, 0x05, 2, 0x13);
    tipi.hosts_changed(&alone, ME);
    wait_for(|| calls.relinks.get() >= 1);
    session(&tipi, &with_phone);
    session(&tipi, &alone);
    wait_for(|| calls.relinks.get() >= 2);
    assert_eq!(calls.relinks.get(), 2);
}

/// Left alone: the phone in the table, coming within the check, the option
/// off, or the link closing first
#[test]
fn test_alone_left_alone() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let with_phone = table(2, 0x05, 2, 0x13);
    let connecting = table(2, 0x06, 1, 0x00);
    let alone = alone_table();

    tipi.hosts_changed(&with_phone, ME);
    run_for(250);
    tipi.link_closed(false);
    tipi.link_opened();
    tipi.hosts_changed(&connecting, ME);
    run_for(100);
    tipi.hosts_changed(&with_phone, ME);
    run_for(150);
    assert_eq!(calls.relinks.get(), 0);

    tipi.set_enabled(false);
    session(&tipi, &alone);
    tipi.set_enabled(true);
    tipi.link_closed(false);
    tipi.link_opened();
    tipi.hosts_changed(&alone, ME);
    run_for(100);
    tipi.link_closed(true);
    run_for(150);
    assert_eq!(calls.relinks.get(), 0);
}

/// Playing here: not in the middle of it, nor once it stops (a pause), but
/// again in the next session
#[test]
fn test_alone_playing() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let with_phone = table(2, 0x05, 2, 0x13);
    let alone = alone_table();
    tipi.hosts_changed(&with_phone, ME);

    tipi.link_closed(false);
    tipi.link_opened();
    tipi.hosts_changed(&alone, ME);
    tipi.source_changed(Some("computer"));
    run_for(450);
    assert_eq!(calls.relinks.get(), 0);
    tipi.source_changed(Some("none"));
    run_for(450);
    assert_eq!(calls.relinks.get(), 0);

    // Put away, out again, alone and nothing playing
    tipi.ear_changed(false, false, true);
    tipi.link_closed(true);
    session(&tipi, &alone);
    assert_eq!(calls.relinks.get(), 1);
}

/// Dropped while worn (a radio timeout, the AirPods hesitating with another
/// device), or recording from the HD microphone: not reconnected, which
/// would drop them again
#[test]
fn test_alone_dropped_or_recording() {
    let _s = serial();
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    let alone = alone_table();
    tipi.hosts_changed(&alone, ME);
    wait_for(|| calls.relinks.get() >= 1);

    tipi.ear_changed(true, true, false);
    tipi.link_closed(true);
    tipi.link_opened();
    tipi.hosts_changed(&alone, ME);
    run_for(250);
    assert_eq!(calls.relinks.get(), 1);

    tipi.ear_changed(false, false, true);
    tipi.link_closed(true);
    tipi.set_recording(true);
    session(&tipi, &alone);
    assert_eq!(calls.relinks.get(), 1);

    tipi.set_recording(false);
    session(&tipi, &alone);
    assert_eq!(calls.relinks.get(), 2);
    drop(tipi);

    // Back with the pods in the case: only once one is worn
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    tipi.ear_changed(false, false, true);
    tipi.hosts_changed(&alone, ME);
    run_for(250);
    assert_eq!(calls.relinks.get(), 0);
    tipi.ear_changed(true, false, true);
    wait_for(|| calls.relinks.get() >= 1);
    assert_eq!(calls.relinks.get(), 1);
    drop(tipi);

    // Dropped while worn before any reconnection: not the first one either
    let calls = Rc::new(Calls::default());
    let tipi = new_session(&calls);
    tipi.ear_changed(true, true, false);
    tipi.link_closed(true);
    tipi.link_opened();
    tipi.hosts_changed(&alone, ME);
    run_for(250);
    assert_eq!(calls.relinks.get(), 0);
}
