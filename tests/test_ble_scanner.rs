//! Port of daemon/tests/test_ble_scanner.c: LE discovery and advert filtering
//! against a fake org.bluez (support/fake_bluez.rs)

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use fake_bluez::FAKE_ADAPTER_PATH;
use glib::prelude::*;
use glib::{Variant, VariantTy};
use rustpods::ble_scanner::BleScanner;

use rustpods::ble_proximity::APPLE_COMPANY_ID;

const OURS: &str = "00:00:00:00:00:1A";
const OTHER_PHONE: &str = "00:00:00:00:00:1B";
const KEYBOARD: &str = "00:00:00:00:00:1C";
const SILENT: &str = "00:00:00:00:00:1D";

#[derive(Default)]
struct Seen {
    filtered: i32,
    adverts: i32,
    last_byte: u8,
}

fn manufacturer_data(company: u16, value: u8) -> Variant {
    let bytes = Variant::array_from_fixed_array(&[0x07u8, value]);
    Variant::array_from_iter_with_type(
        VariantTy::new("{qv}").unwrap(),
        [Variant::from_dict_entry(
            &company.to_variant(),
            &bytes.to_variant(),
        )],
    )
}

fn set_rssi(path: &str, rssi: i16) {
    fake_bluez::set(path, "RSSI", rssi.to_variant(), true);
}

fn wait_adverts(seen: &Rc<RefCell<Seen>>, count: i32) {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    while seen.borrow().adverts < count && Instant::now() < end {
        ctx.iteration(false);
    }
    fake_bluez::run(30);
    assert_eq!(seen.borrow().adverts, count);
}

fn scanner_new() -> (BleScanner, Rc<RefCell<Seen>>) {
    fake_bluez::reset();
    let seen = Rc::new(RefCell::new(Seen::default()));
    let (s1, s2) = (seen.clone(), seen.clone());
    let scanner = BleScanner::new(
        FAKE_ADAPTER_PATH,
        /* Only OURS is ours */
        move |address, _data| {
            s1.borrow_mut().filtered += 1;
            address == OURS
        },
        move |address, data| {
            assert_eq!(address, OURS);
            assert_eq!(data.len(), 2);
            let mut seen = s2.borrow_mut();
            seen.adverts += 1;
            seen.last_byte = data[1];
        },
    )
    .expect("scanner");
    fake_bluez::sync();
    (scanner, seen)
}

/* LE only, every advert, then stopped once */
fn test_discovery() {
    let (scanner, _seen) = scanner_new();

    scanner.start();
    scanner.start();
    assert_eq!(fake_bluez::wait_calls("StartDiscovery", 1), 1);
    let params = fake_bluez::last_call("SetDiscoveryFilter").unwrap();
    let filter = glib::VariantDict::new(Some(&params.child_value(0)));
    let transport: String = filter.lookup("Transport").unwrap().unwrap();
    assert_eq!(transport, "le");
    let duplicates: bool = filter.lookup("DuplicateData").unwrap().unwrap();
    assert!(duplicates);

    scanner.stop();
    scanner.stop();
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 1), 1);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("StartDiscovery"), 1);
    assert_eq!(fake_bluez::calls("StopDiscovery"), 1);
}

/* Each address decided once; RSSI-only changes fetch the data again for
 * ours, and for nobody else */
fn test_adverts() {
    let (scanner, seen) = scanner_new();
    scanner.start();

    /* Found with its data */
    let ours = fake_bluez::add_device(OURS, "", false, false, false);
    fake_bluez::set(
        &ours,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 1),
        false,
    );
    fake_bluez::announce(&ours);
    wait_adverts(&seen, 1);
    assert_eq!(seen.borrow().filtered, 1);

    /* New data, then the same advert again */
    fake_bluez::set(
        &ours,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 2),
        true,
    );
    wait_adverts(&seen, 2);
    assert_eq!(seen.borrow().last_byte, 2);
    set_rssi(&ours, -50);
    assert_eq!(fake_bluez::wait_calls("Get", 1), 1);
    wait_adverts(&seen, 3);
    assert_eq!(seen.borrow().last_byte, 2);
    assert_eq!(seen.borrow().filtered, 1);

    /* Someone else's iPhone: decided once, then ignored */
    let phone = fake_bluez::add_device(OTHER_PHONE, "", false, false, false);
    fake_bluez::set(
        &phone,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 3),
        true,
    );
    fake_bluez::run(50);
    assert_eq!(seen.borrow().filtered, 2);
    fake_bluez::set(
        &phone,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 4),
        true,
    );
    set_rssi(&phone, -60);

    /* A keyboard with other data, a device with none: one Get at most */
    let keyboard = fake_bluez::add_device(KEYBOARD, "", false, false, false);
    fake_bluez::set(
        &keyboard,
        "ManufacturerData",
        manufacturer_data(0x0006, 5),
        true,
    );
    let silent = fake_bluez::add_device(SILENT, "", false, false, false);
    for i in 0..3 {
        set_rssi(&keyboard, -70 - i);
        set_rssi(&silent, -70 - i);
        /* Adverts come ~100 ms apart: the signals arrive, the first Get
         * has its answer */
        fake_bluez::run(5);
        fake_bluez::wait_calls("Get", 2);
        fake_bluez::settle();
    }
    assert_eq!(fake_bluez::calls("Get"), 2);
    assert_eq!(seen.borrow().filtered, 2);
    assert_eq!(seen.borrow().adverts, 3);

    /* Apple data showing up later is still decided */
    fake_bluez::set(
        &keyboard,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 6),
        true,
    );
    fake_bluez::run(50);
    assert_eq!(seen.borrow().filtered, 3);
}

/* Not scanning: adverts from other scans are not ours to report */
fn test_stopped() {
    let (scanner, seen) = scanner_new();

    let ours = fake_bluez::add_device(OURS, "", false, false, false);
    fake_bluez::set(
        &ours,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 1),
        true,
    );
    set_rssi(&ours, -50);
    fake_bluez::run(50);
    assert_eq!(seen.borrow().adverts, 0);
    assert_eq!(fake_bluez::calls("Get"), 0);

    /* Decided when scanning starts, with the next RSSI change */
    scanner.start();
    set_rssi(&ours, -51);
    wait_adverts(&seen, 1);
}

/* New keys: every address is decided again */
fn test_reset_filter() {
    let (scanner, seen) = scanner_new();
    scanner.start();

    let phone = fake_bluez::add_device(OTHER_PHONE, "", false, false, false);
    fake_bluez::set(
        &phone,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 1),
        true,
    );
    fake_bluez::run(50);
    assert_eq!(seen.borrow().filtered, 1);
    scanner.reset_filter();
    fake_bluez::set(
        &phone,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 2),
        true,
    );
    fake_bluez::run(50);
    assert_eq!(seen.borrow().filtered, 2);
}

/* Freed while a Get is in flight: its answer is dropped */
fn test_free_pending() {
    let (scanner, seen) = scanner_new();
    scanner.start();

    let ours = fake_bluez::add_device(OURS, "", false, false, false);
    fake_bluez::set(
        &ours,
        "ManufacturerData",
        manufacturer_data(APPLE_COMPANY_ID, 1),
        true,
    );
    wait_adverts(&seen, 1);
    fake_bluez::delay_get(100);
    set_rssi(&ours, -50);
    /* The signal arrives, the Get leaves, the scanner goes */
    assert_eq!(fake_bluez::wait_calls("Get", 1), 1);
    drop(scanner);
    fake_bluez::run(200);
    assert_eq!(seen.borrow().adverts, 1);
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn ble_scanner() {
    log_capture::init();
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/ble-scanner/discovery", test_discovery),
        ("/ble-scanner/adverts", test_adverts),
        ("/ble-scanner/stopped", test_stopped),
        ("/ble-scanner/reset-filter", test_reset_filter),
        ("/ble-scanner/free-pending", test_free_pending),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
}
