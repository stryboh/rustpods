//! Port of daemon/tests/test_apple_identity.c: Apple Device ID record published
//! to BlueZ, against a fake org.bluez (support/fake_bluez.rs)

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use fake_bluez::FAKE_ADAPTER_PATH;
use gio::prelude::*;
use glib::Variant;
use log::Level;
use rustpods::apple_identity::AppleIdentity;

const PROFILE_PATH: &str = "/io/github/anoryth/EarPort/AppleIdentity";
const PNP_INFORMATION_UUID: &str = "00001200-0000-1000-8000-00805f9b34fb";

fn identity_new() -> AppleIdentity {
    /* Calls of the previous test still in flight come from the same
     * connection: let them in before forgetting them */
    fake_bluez::run(50);
    fake_bluez::reset();
    AppleIdentity::new().expect("identity")
}

/* Published as an Apple device (vendor 0x004C), once, then withdrawn */
fn test_enable() {
    let ai = identity_new();
    fake_bluez::run(50);
    assert_eq!(fake_bluez::calls("RegisterProfile"), 0);

    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);
    let params = fake_bluez::last_call("RegisterProfile").unwrap();
    assert_eq!(params.child_value(0).str(), Some(PROFILE_PATH));
    assert_eq!(params.child_value(1).str(), Some(PNP_INFORMATION_UUID));
    let options = glib::VariantDict::new(Some(&params.child_value(2)));
    let record: String = options.lookup("ServiceRecord").unwrap().unwrap();
    assert!(record.contains("<attribute id=\"0x0201\"><uint16 value=\"0x004c\"/>"));
    let auto_connect: bool = options.lookup("AutoConnect").unwrap().unwrap();
    assert!(!auto_connect);

    ai.set_enabled(true);
    fake_bluez::run(50);
    assert_eq!(fake_bluez::calls("RegisterProfile"), 1);

    ai.set_enabled(false);
    assert_eq!(fake_bluez::wait_registered("Profile", 0), 0);
}

/* Enabled right away, as at startup: BlueZ's first appearance doesn't
 * register it a second time */
fn test_enabled_at_start() {
    let ai = identity_new();
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);
    fake_bluez::run(100);
    assert_eq!(fake_bluez::calls("RegisterProfile"), 1);
}

/* bluetoothd restarted: published again, unless turned off */
fn test_bluez_restart() {
    let ai = identity_new();
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);
    fake_bluez::run(50);

    fake_bluez::restart();
    assert_eq!(fake_bluez::registered("Profile"), 0);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);

    ai.set_enabled(false);
    assert_eq!(fake_bluez::wait_registered("Profile", 0), 0);
    fake_bluez::restart();
    fake_bluez::run(100);
    assert_eq!(fake_bluez::registered("Profile"), 0);
}

/* Refused: tried again when turned on again */
fn test_register_fails() {
    let ai = identity_new();
    fake_bluez::run(50);
    fake_bluez::fail("RegisterProfile", true);
    log_capture::clear();
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_calls("RegisterProfile", 1), 1);
    fake_bluez::run(50);
    log_capture::assert_exactly(&[(Level::Warn, "Could not publish the Apple identity*")]);

    fake_bluez::fail("RegisterProfile", false);
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);
}

/* The service stops: the record goes with it */
fn test_free() {
    let ai = identity_new();
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);
    drop(ai);
    assert_eq!(fake_bluez::wait_registered("Profile", 0), 0);
}

/* BlueZ hands over a connection to the record: closed at once */
fn test_new_connection() {
    let ai = identity_new();
    ai.set_enabled(true);
    assert_eq!(fake_bluez::wait_registered("Profile", 1), 1);

    let mut pipe_fds = [0; 2];
    // SAFETY: plain pipe(2) into a 2-element array
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: both descriptors were just created and are owned here
    let read_end = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let write_end = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    let fds = gio::UnixFDList::new();
    fds.append(&write_end).unwrap(); /* Duplicates it */
    drop(write_end);

    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).unwrap();
    let done = Rc::new(Cell::new(false));
    let d = done.clone();
    let params = Variant::tuple_from_iter([
        glib::variant::ObjectPath::try_from(format!("{}/dev_00_00_00_00_00_0A", FAKE_ADAPTER_PATH))
            .unwrap()
            .to_variant(),
        glib::variant::Handle(0).to_variant(),
        glib::VariantDict::new(None).end(),
    ]);
    bus.call_with_unix_fd_list(
        bus.unique_name().as_deref(),
        PROFILE_PATH,
        "org.bluez.Profile1",
        "NewConnection",
        Some(&params),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        Some(&fds),
        gio::Cancellable::NONE,
        move |result| {
            result.expect("NewConnection");
            d.set(true);
        },
    );
    drop(fds);
    let ctx = glib::MainContext::default();
    while !done.get() {
        ctx.iteration(true);
    }

    /* Every write end closed: end of file */
    let mut byte = 0u8;
    // SAFETY: fcntl/read on a descriptor owned by read_end
    unsafe {
        assert_eq!(
            libc::fcntl(read_end.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
            0
        );
        assert_eq!(
            libc::read(read_end.as_raw_fd(), &mut byte as *mut u8 as *mut _, 1),
            0
        );
    }
    drop(ai);
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn apple_identity() {
    log_capture::init();
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/apple-identity/enable", test_enable),
        ("/apple-identity/enabled-at-start", test_enabled_at_start),
        ("/apple-identity/bluez-restart", test_bluez_restart),
        ("/apple-identity/register-fails", test_register_fails),
        ("/apple-identity/free", test_free),
        ("/apple-identity/new-connection", test_new_connection),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
}
