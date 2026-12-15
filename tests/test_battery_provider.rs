//! Port of daemon/tests/test_battery_provider.c: battery published to BlueZ,
//! against a fake org.bluez (support/fake_bluez.rs)

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::cell::RefCell;
use std::rc::Rc;

use fake_bluez::FAKE_ADAPTER_PATH;
use glib::{Variant, VariantTy};
use rustpods::battery_provider::BatteryProvider;

const PROVIDER_ROOT: &str = "/io/github/anoryth/EarPort/BatteryProvider";
const ADDRESS_A: &str = "00:00:00:00:00:0A";
const ADDRESS_B: &str = "00:00:00:00:00:0B";

fn lookup(dict: &Variant, key: &str) -> Option<Variant> {
    dict.iter().find_map(|entry| {
        (entry.child_value(0).str() == Some(key)).then(|| {
            let value = entry.child_value(1);
            if value.is_type(glib::VariantTy::VARIANT) {
                value.as_variant().unwrap()
            } else {
                value
            }
        })
    })
}

/* What BlueZ would read from the provider: the battery of `address`, None
 * if none. Asked like BlueZ does, over the bus, while the main context
 * runs to answer. */
fn exported_battery(address: &str) -> Option<Variant> {
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).unwrap();
    let reply: Rc<RefCell<Option<Variant>>> = Rc::new(RefCell::new(None));
    let r = reply.clone();
    bus.call(
        bus.unique_name().as_deref(),
        PROVIDER_ROOT,
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
        Some(VariantTy::new("(a{oa{sa{sv}}})").unwrap()),
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
        move |result| *r.borrow_mut() = Some(result.expect("GetManagedObjects")),
    );
    let ctx = glib::MainContext::default();
    while reply.borrow().is_none() {
        ctx.iteration(true);
    }

    let path = format!("{}/dev_{}", PROVIDER_ROOT, address.replace(':', "_"));
    let objects = reply.borrow().as_ref().unwrap().child_value(0);
    let interfaces = lookup(&objects, &path)?;
    lookup(&interfaces, "org.bluez.BatteryProvider1")
}

fn exported_percentage(address: &str) -> i32 {
    exported_battery(address)
        .and_then(|battery| lookup(&battery, "Percentage"))
        .and_then(|p| p.get::<u8>())
        .map_or(-1, i32::from)
}

fn provider_new() -> BatteryProvider {
    /* Calls of the previous test still in flight come from the same
     * connection: let them in before forgetting them */
    fake_bluez::run(50);
    fake_bluez::reset();
    BatteryProvider::new().expect("provider")
}

/* Exported for the AirPods' device, registered once */
fn test_publish() {
    let bp = provider_new();

    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 80);
    assert_eq!(fake_bluez::wait_registered("BatteryProvider", 1), 1);
    let params = fake_bluez::last_call("RegisterBatteryProvider").unwrap();
    assert_eq!(params.child_value(0).str(), Some(PROVIDER_ROOT));

    let battery = exported_battery(ADDRESS_A).expect("battery");
    let device = lookup(&battery, "Device").unwrap();
    assert_eq!(device.str(), Some("/org/bluez/hci0/dev_00_00_00_00_00_0A"));
    let source = lookup(&battery, "Source").unwrap();
    assert_eq!(source.str(), Some("EarPort"));
    assert_eq!(exported_percentage(ADDRESS_A), 80);

    /* Not registered again with each level */
    assert_eq!(fake_bluez::wait_registered("BatteryProvider", 1), 1);
    fake_bluez::run(30);
    let registrations = fake_bluez::calls("RegisterBatteryProvider");
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 75);
    assert_eq!(exported_percentage(ADDRESS_A), 75);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("RegisterBatteryProvider"), registrations);
}

/* No level (link closed): removed, until the next one */
fn test_remove() {
    let bp = provider_new();

    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 80);
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), -1);
    assert_eq!(exported_percentage(ADDRESS_A), -1);
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 60);
    assert_eq!(exported_percentage(ADDRESS_A), 60);
}

/* Other AirPods: the previous battery goes */
fn test_other_airpods() {
    let bp = provider_new();

    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 80);
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_B), 50);
    assert_eq!(exported_percentage(ADDRESS_A), -1);
    assert_eq!(exported_percentage(ADDRESS_B), 50);
}

/* Refused (older BlueZ): tried again with the next level */
fn test_register_fails() {
    let bp = provider_new();
    fake_bluez::fail("RegisterBatteryProvider", true);

    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 80);
    assert!(fake_bluez::wait_calls("RegisterBatteryProvider", 1) >= 1);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::registered("BatteryProvider"), 0);
    fake_bluez::fail("RegisterBatteryProvider", false);
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 79);
    assert_eq!(fake_bluez::wait_registered("BatteryProvider", 1), 1);
}

/* bluetoothd restarted: it forgot the provider, registered again */
fn test_bluez_restart() {
    let bp = provider_new();

    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), 80);
    assert_eq!(fake_bluez::wait_registered("BatteryProvider", 1), 1);
    /* bluetoothd's first appearance may come late, with a second
     * registration (AlreadyExists): let it arrive first */
    fake_bluez::run(100);
    fake_bluez::restart();
    assert_eq!(fake_bluez::registered("BatteryProvider"), 0);
    assert_eq!(fake_bluez::wait_registered("BatteryProvider", 1), 1);
    assert_eq!(exported_percentage(ADDRESS_A), 80);

    /* Not after the battery went away (once the calls in flight are in) */
    fake_bluez::run(100);
    bp.update(Some(FAKE_ADAPTER_PATH), Some(ADDRESS_A), -1);
    fake_bluez::restart();
    fake_bluez::run(100);
    assert_eq!(fake_bluez::registered("BatteryProvider"), 0);
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn battery_provider() {
    log_capture::init();
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/battery-provider/publish", test_publish),
        ("/battery-provider/remove", test_remove),
        ("/battery-provider/other-airpods", test_other_airpods),
        ("/battery-provider/register-fails", test_register_fails),
        ("/battery-provider/bluez-restart", test_bluez_restart),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
}
