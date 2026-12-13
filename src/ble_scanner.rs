//! Port of daemon/src/ble_scanner.{c,h}.
//!
//! BLE discovery through BlueZ, reporting Apple manufacturer data.
//! Standard BlueZ API only: no experimental features, no VendorID change.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gio::prelude::*;
use glib::{Variant, VariantTy};
use log::{debug, warn};

// TODO(merge): use crate::ble_proximity::APPLE_COMPANY_ID (ble_proximity.h, ble group)
/// Apple's Bluetooth SIG company identifier (ble_proximity.h)
const APPLE_COMPANY_ID: u16 = 0x004C;

const BLUEZ_SERVICE: &str = "org.bluez";
const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
const DEVICE_INTERFACE: &str = "org.bluez.Device1";

/* Far away devices are not ours to connect to */
const DISCOVERY_RSSI_THRESHOLD: i16 = -80;

const MATCH_CACHE_MAX: usize = 1024;

/* Cached for devices that advertise no Apple data (most of those around):
 * their RSSI changes are not worth a Get, an Apple advert is still decided */
const NO_APPLE_DATA: i32 = 2;

/// Whether an address is worth reporting (e.g. resolves with our IRK), given
/// its first Apple manufacturer data. Called once per address and cached.
pub type BleAddressFilter = Box<dyn Fn(&str, &[u8]) -> bool>;

/// Apple manufacturer data (company 0x004C) seen for a matching address
pub type BleAdvertCallback = Box<dyn Fn(&str, &[u8])>;

struct Inner {
    bus: gio::DBusConnection,
    adapter_path: String,
    added: RefCell<Option<gio::SignalSubscription>>,
    changed: RefCell<Option<gio::SignalSubscription>>,
    running: Cell<bool>,

    filter: BleAddressFilter,
    callback: BleAdvertCallback,

    /* address -> matches filter (0/1), or NO_APPLE_DATA */
    matches: RefCell<HashMap<String, i32>>,
    cancellable: gio::Cancellable,
}

/// LE discovery reporting Apple manufacturer data
pub struct BleScanner {
    inner: Rc<Inner>,
}

/* "/org/bluez/hci0/dev_70_7A_EC_AE_5F_F8" -> "70:7A:EC:AE:5F:F8" */
fn address_from_path(path: &str) -> Option<String> {
    let dev = &path[path.rfind('/')?..];
    let address = dev.strip_prefix("/dev_")?;
    if address.len() != 17 {
        return None;
    }
    Some(address.replace('_', ":"))
}

impl Inner {
    /* Cached decision for an address: -1 when it was not seen yet */
    fn cached_match(&self, address: &str) -> i32 {
        self.matches.borrow().get(address).copied().unwrap_or(-1)
    }

    fn cache_match(&self, address: &str, matched: i32) {
        let mut matches = self.matches.borrow_mut();
        /* Nearby phones change address every ~15 min: don't keep them all,
         * deciding again costs one AES block */
        if matches.len() >= MATCH_CACHE_MAX {
            matches.clear();
        }
        matches.insert(address.to_string(), matched);
    }

    /* Report the Apple entry of a ManufacturerData (a{qv}) value, if the
     * address is one to report */
    fn report_manufacturer_data(&self, address: &str, data: &Variant) {
        let mut apple = false;
        if data.is_type(VariantTy::new("a{qv}").unwrap()) {
            for entry in data.iter() {
                let company = entry.child_value(0).get::<u16>().unwrap_or(0);
                let Some(value) = entry.child_value(1).as_variant() else {
                    continue;
                };
                if company != APPLE_COMPANY_ID || !value.is_type(VariantTy::BYTE_STRING) {
                    continue;
                }
                apple = true;
                let bytes = value.fixed_array::<u8>().unwrap_or(&[]);
                let mut matched = self.cached_match(address);
                if matched < 0 || matched == NO_APPLE_DATA {
                    matched = (self.filter)(address, bytes) as i32;
                    self.cache_match(address, matched);
                }
                if matched != 0 {
                    (self.callback)(address, bytes);
                }
            }
        }
        if !apple && self.cached_match(address) < 0 {
            self.cache_match(address, NO_APPLE_DATA);
        }
    }
}

/* Pending ManufacturerData read; the scanner may be freed before it ends */
fn on_manufacturer_data_ready(
    scanner: &Weak<Inner>,
    cancellable: &gio::Cancellable,
    address: &str,
    result: Result<Variant, glib::Error>,
) {
    /* A reply may still arrive after cancellation: check before use */
    if cancellable.is_cancelled() {
        return;
    }
    let Some(scanner) = scanner.upgrade() else {
        return;
    };
    if !scanner.running.get() {
        return;
    }
    match result {
        Ok(result) => {
            if let Some(value) = result.child_value(0).as_variant() {
                scanner.report_manufacturer_data(address, &value);
            }
        }
        Err(_) => {
            if scanner.cached_match(address) < 0 {
                /* No ManufacturerData at all */
                scanner.cache_match(address, NO_APPLE_DATA);
            }
        }
    }
}

fn on_interfaces_added(scanner: &Inner, parameters: &Variant) {
    if !scanner.running.get() {
        return;
    }
    if !parameters.is_type(VariantTy::new("(oa{sa{sv}})").unwrap()) {
        return;
    }
    let path = parameters.child_value(0);
    let interfaces = parameters.child_value(1);
    let device = crate::bluez_monitor::variant_lookup(&interfaces, DEVICE_INTERFACE);
    let address = address_from_path(path.str().unwrap_or_default());

    if let (Some(device), Some(address)) = (device, address) {
        if let Some(data) = crate::bluez_monitor::variant_lookup(&device, "ManufacturerData") {
            scanner.report_manufacturer_data(&address, &data);
        }
    }
}

fn on_properties_changed(
    scanner: &Rc<Inner>,
    bus: &gio::DBusConnection,
    object_path: &str,
    parameters: &Variant,
) {
    if !scanner.running.get() || !object_path.starts_with(&scanner.adapter_path) {
        return;
    }

    let Some(address) = address_from_path(object_path) else {
        return;
    };
    if scanner.cached_match(&address) == 0 {
        return;
    }
    if !parameters.is_type(VariantTy::new("(sa{sv}as)").unwrap()) {
        return;
    }

    let changed = parameters.child_value(1);
    let data = crate::bluez_monitor::variant_lookup(&changed, "ManufacturerData");
    let rssi_changed = crate::bluez_monitor::variant_lookup(&changed, "RSSI")
        .is_some_and(|rssi| rssi.is_type(VariantTy::INT16));

    if let Some(data) = data {
        scanner.report_manufacturer_data(&address, &data);
    } else if rssi_changed && scanner.cached_match(&address) != NO_APPLE_DATA {
        /* Same advert again (only the RSSI changed): its data is still
         * current, fetch it so that each advert gives a fresh state, or so
         * that an address not decided yet (first seen while not scanning,
         * or forgotten by a filter reset) gets decided */
        let weak = Rc::downgrade(scanner);
        let cancellable = scanner.cancellable.clone();
        bus.call(
            Some(BLUEZ_SERVICE),
            object_path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(DEVICE_INTERFACE, "ManufacturerData").to_variant()),
            Some(VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            -1,
            Some(&scanner.cancellable),
            move |result| on_manufacturer_data_ready(&weak, &cancellable, &address, result),
        );
    }
}

fn on_discovery_call_done(method: &str, result: Result<Variant, glib::Error>) {
    if let Err(error) = result {
        /* StopDiscovery fails harmlessly if BlueZ already stopped it */
        if !error.matches(gio::IOErrorEnum::Cancelled) {
            debug!("BLE scanner: {} failed: {}", method, error.message());
        }
    }
}

impl BleScanner {
    /// None without a system bus
    pub fn new(
        adapter_path: &str,
        filter: impl Fn(&str, &[u8]) -> bool + 'static,
        callback: impl Fn(&str, &[u8]) + 'static,
    ) -> Option<Self> {
        let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            Ok(bus) => bus,
            Err(error) => {
                warn!("BLE scanner: no system bus: {}", error.message());
                return None;
            }
        };

        let inner = Rc::new(Inner {
            bus: bus.clone(),
            adapter_path: adapter_path.to_string(),
            added: RefCell::new(None),
            changed: RefCell::new(None),
            running: Cell::new(false),
            filter: Box::new(filter),
            callback: Box::new(callback),
            matches: RefCell::new(HashMap::new()),
            cancellable: gio::Cancellable::new(),
        });

        let weak = Rc::downgrade(&inner);
        let added = bus.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some("org.freedesktop.DBus.ObjectManager"),
            Some("InterfacesAdded"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(scanner) = weak.upgrade() {
                    on_interfaces_added(&scanner, signal.parameters);
                }
            },
        );
        let weak = Rc::downgrade(&inner);
        let changed = bus.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some("org.freedesktop.DBus.Properties"),
            Some("PropertiesChanged"),
            None,
            Some(DEVICE_INTERFACE),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(scanner) = weak.upgrade() {
                    on_properties_changed(
                        &scanner,
                        signal.connection,
                        signal.object_path,
                        signal.parameters,
                    );
                }
            },
        );
        *inner.added.borrow_mut() = Some(added);
        *inner.changed.borrow_mut() = Some(changed);

        Some(BleScanner { inner })
    }

    /// Start LE discovery (asynchronous, errors are only logged)
    pub fn start(&self) {
        let scanner = &self.inner;
        if scanner.running.get() {
            return;
        }

        let filter = glib::VariantDict::new(None);
        filter.insert_value("Transport", &"le".to_variant());
        /* Report every advert: a state that did not change must still be seen
         * as fresh when playback starts */
        filter.insert_value("DuplicateData", &true.to_variant());
        filter.insert_value("RSSI", &DISCOVERY_RSSI_THRESHOLD.to_variant());

        /* Both calls go through the same connection in order */
        scanner.bus.call(
            Some(BLUEZ_SERVICE),
            &scanner.adapter_path,
            ADAPTER_INTERFACE,
            "SetDiscoveryFilter",
            Some(&Variant::tuple_from_iter([filter.end()])),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            Some(&scanner.cancellable),
            |result| on_discovery_call_done("SetDiscoveryFilter", result),
        );
        scanner.bus.call(
            Some(BLUEZ_SERVICE),
            &scanner.adapter_path,
            ADAPTER_INTERFACE,
            "StartDiscovery",
            None,
            None,
            gio::DBusCallFlags::NONE,
            -1,
            Some(&scanner.cancellable),
            |result| on_discovery_call_done("StartDiscovery", result),
        );
        scanner.running.set(true);
    }

    /// Stop LE discovery (asynchronous, errors are only logged)
    pub fn stop(&self) {
        self.inner.stop();
    }

    /// Forget which addresses matched (e.g. after the IRK changed)
    pub fn reset_filter(&self) {
        self.inner.matches.borrow_mut().clear();
    }
}

impl Inner {
    fn stop(&self) {
        if !self.running.get() {
            return;
        }
        self.running.set(false);
        self.bus.call(
            Some(BLUEZ_SERVICE),
            &self.adapter_path,
            ADAPTER_INTERFACE,
            "StopDiscovery",
            None,
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            |result| on_discovery_call_done("StopDiscovery", result),
        );
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.stop();
        self.cancellable.cancel();
        /* Dropping the subscriptions unsubscribes */
        self.added.borrow_mut().take();
        self.changed.borrow_mut().take();
    }
}

#[cfg(test)]
mod tests {
    use super::address_from_path;

    #[test]
    fn address_from_path_parses() {
        assert_eq!(
            address_from_path("/org/bluez/hci0/dev_70_7A_EC_AE_5F_F8").as_deref(),
            Some("70:7A:EC:AE:5F:F8")
        );
        assert_eq!(address_from_path("/org/bluez/hci0"), None);
        assert_eq!(address_from_path("/org/bluez/hci0/dev_70_7A"), None);
    }
}
