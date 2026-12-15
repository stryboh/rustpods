//! Port of daemon/src/bluez_monitor.{c,h}: BlueZ D-Bus monitoring for AirPods detection.
//!
//! Follows Device1 PropertiesChanged and ObjectManager InterfacesAdded/Removed on the
//! system bus and reports the AirPods (devices with the AAP UUID) connecting and
//! disconnecting. Only one pair is followed at a time.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use gio::prelude::*;
use glib::{Variant, VariantTy};
use log::{info, warn};

/* BlueZ D-Bus constants */
pub const BLUEZ_SERVICE: &str = "org.bluez";
pub const BLUEZ_ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
pub const BLUEZ_DEVICE_INTERFACE: &str = "org.bluez.Device1";
pub const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
pub const DBUS_OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";

// TODO(merge): use crate::bluetooth::AIRPODS_UUID (bluetooth.h, link group)
/// The AirPods' AAP service UUID (bluetooth.h AIRPODS_UUID)
pub const AIRPODS_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";

/* These calls are synchronous: if bluetoothd stops answering, give up
 * after a few seconds instead of the default 25 s */
const BLUEZ_CALL_TIMEOUT_MS: i32 = 5000;

/// A connection under way is done by then (C: BLUEZ_BUSY_SETTLE_MS, 3000; the tests
/// shorten it to 100 ms, as meson.build does with -DBLUEZ_BUSY_SETTLE_MS=100)
pub static BLUEZ_BUSY_SETTLE_MS: AtomicU32 = AtomicU32::new(3000);
const BLUEZ_CONNECT_TIMEOUT_MS: i32 = 30000;

/// Device info from BlueZ
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BluezDeviceInfo {
    pub address: Option<String>,
    pub name: Option<String>,
    pub object_path: String,
    pub connected: bool,
    pub paired: bool,
}

type DeviceCallback = Rc<dyn Fn(&BluezDeviceInfo)>;

struct Inner {
    connection: gio::DBusConnection,
    properties_signal_id: RefCell<Option<gio::SignalSubscription>>,
    interfaces_added_id: RefCell<Option<gio::SignalSubscription>>,
    interfaces_removed_id: RefCell<Option<gio::SignalSubscription>>,

    connected_callback: RefCell<Option<DeviceCallback>>,
    disconnected_callback: RefCell<Option<DeviceCallback>>,

    /* Track known devices: path -> info */
    known_devices: RefCell<HashMap<String, BluezDeviceInfo>>,

    /* The AirPods reported to the callbacks, kept after they left: with
     * several pairs paired, the others are ignored while these are here */
    followed_path: RefCell<Option<String>>,
}

/// BlueZ monitor context
pub struct BluezMonitor {
    inner: Rc<Inner>,
}

/// g_variant_lookup_value for any dictionary keyed by strings or object paths
/// (a{s*}, a{o*}): the value of `key`, unboxed when it is a variant
pub(crate) fn variant_lookup(dict: &Variant, key: &str) -> Option<Variant> {
    if !dict.type_().is_array() {
        return None;
    }
    for entry in dict.iter() {
        if entry.n_children() == 2 && entry.child_value(0).str() == Some(key) {
            let value = entry.child_value(1);
            return Some(if value.is_type(glib::VariantTy::VARIANT) {
                value.as_variant().unwrap()
            } else {
                value
            });
        }
    }
    None
}

fn display(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("Unknown")
}

impl Inner {
    fn report_connected(&self, info: &BluezDeviceInfo) {
        {
            let followed = self.followed_path.borrow();
            if let Some(followed) = followed.as_deref() {
                if info.object_path != followed
                    && self.known_devices.borrow().contains_key(followed)
                {
                    info!("Other AirPods connected, ignored: {}", display(&info.name));
                    return;
                }
            }
        }
        *self.followed_path.borrow_mut() = Some(info.object_path.clone());
        let callback = self.connected_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(info);
        }
    }

    fn report_disconnected(&self, info: &BluezDeviceInfo) {
        if self.followed_path.borrow().as_deref() != Some(info.object_path.as_str()) {
            return;
        }
        let callback = self.disconnected_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(info);
        }
    }

    fn stop(&self) {
        for id in [
            &self.properties_signal_id,
            &self.interfaces_added_id,
            &self.interfaces_removed_id,
        ] {
            /* Dropping the subscription unsubscribes */
            id.borrow_mut().take();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.stop();
    }
}

fn device_is_airpods(connection: &gio::DBusConnection, object_path: &str) -> bool {
    let result = connection.call_sync(
        Some(BLUEZ_SERVICE),
        object_path,
        DBUS_PROPERTIES_INTERFACE,
        "Get",
        Some(&(BLUEZ_DEVICE_INTERFACE, "UUIDs").to_variant()),
        Some(VariantTy::new("(v)").unwrap()),
        gio::DBusCallFlags::NONE,
        BLUEZ_CALL_TIMEOUT_MS,
        gio::Cancellable::NONE,
    );
    let Ok(result) = result else {
        return false;
    };

    let variant = result.child_value(0).as_variant().unwrap();
    if let Some(uuids) = variant.get::<Vec<String>>() {
        return uuids
            .iter()
            .any(|uuid| uuid.eq_ignore_ascii_case(AIRPODS_UUID));
    }
    false
}

fn get_device_info(connection: &gio::DBusConnection, object_path: &str) -> Option<BluezDeviceInfo> {
    let result = connection.call_sync(
        Some(BLUEZ_SERVICE),
        object_path,
        DBUS_PROPERTIES_INTERFACE,
        "GetAll",
        Some(&(BLUEZ_DEVICE_INTERFACE,).to_variant()),
        Some(VariantTy::new("(a{sv})").unwrap()),
        gio::DBusCallFlags::NONE,
        BLUEZ_CALL_TIMEOUT_MS,
        gio::Cancellable::NONE,
    );
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            warn!("Failed to get device properties: {}", error.message());
            return None;
        }
    };

    let props = result.child_value(0);
    let dict = glib::VariantDict::new(Some(&props));
    Some(BluezDeviceInfo {
        object_path: object_path.to_string(),
        address: dict.lookup::<String>("Address").ok().flatten(),
        name: dict.lookup::<String>("Name").ok().flatten(),
        connected: dict
            .lookup::<bool>("Connected")
            .ok()
            .flatten()
            .unwrap_or(false),
        paired: dict
            .lookup::<bool>("Paired")
            .ok()
            .flatten()
            .unwrap_or(false),
    })
}

fn on_properties_changed(
    monitor: &Inner,
    connection: &gio::DBusConnection,
    object_path: &str,
    parameters: &Variant,
) {
    if !parameters.is_type(VariantTy::new("(sa{sv}as)").unwrap()) {
        return;
    }
    let iface = parameters.child_value(0);
    /* Only care about Device1 interface */
    if iface.str() != Some(BLUEZ_DEVICE_INTERFACE) {
        return;
    }
    let changed_props = glib::VariantDict::new(Some(&parameters.child_value(1)));

    let connected_var = changed_props.lookup::<bool>("Connected").ok().flatten();
    /* On a first pairing, BlueZ reports the connection before the services:
     * the AirPods are only recognised when their UUIDs come */
    let uuids_changed = changed_props
        .lookup_value("UUIDs", Some(VariantTy::STRING_ARRAY))
        .is_some();
    if connected_var.is_none()
        && (!uuids_changed || monitor.known_devices.borrow().contains_key(object_path))
    {
        return;
    }

    let connected = connected_var.unwrap_or(true);

    /* Check if this is an AirPods device */
    if !device_is_airpods(connection, object_path) {
        return;
    }

    let Some(info) = get_device_info(connection, object_path) else {
        return;
    };
    if connected_var.is_none() && !info.connected {
        return;
    }

    info!(
        "AirPods {}: {} ({})",
        if connected {
            "connected"
        } else {
            "disconnected"
        },
        display(&info.name),
        display(&info.address)
    );

    if connected {
        /* Store in known devices */
        monitor
            .known_devices
            .borrow_mut()
            .insert(object_path.to_string(), info.clone());
        monitor.report_connected(&info);
    } else {
        /* Remove from known devices */
        monitor.known_devices.borrow_mut().remove(object_path);
        monitor.report_disconnected(&info);
    }
}

fn on_interfaces_added(monitor: &Inner, connection: &gio::DBusConnection, parameters: &Variant) {
    /* New device appeared - check if it's connected AirPods */
    if !parameters.is_type(VariantTy::new("(oa{sa{sv}})").unwrap()) {
        return;
    }
    let obj_path = parameters
        .child_value(0)
        .str()
        .unwrap_or_default()
        .to_string();
    let interfaces = parameters.child_value(1);

    /* Check if Device1 interface is present */
    if variant_lookup(&interfaces, BLUEZ_DEVICE_INTERFACE).is_none() {
        return;
    }

    /* Check if AirPods and connected */
    if device_is_airpods(connection, &obj_path) {
        if let Some(info) = get_device_info(connection, &obj_path) {
            if info.connected {
                info!(
                    "New connected AirPods discovered: {}",
                    info.name.as_deref().unwrap_or("(null)")
                );
                monitor
                    .known_devices
                    .borrow_mut()
                    .insert(obj_path.clone(), info.clone());
                monitor.report_connected(&info);
            }
        }
    }
}

fn on_interfaces_removed(monitor: &Inner, parameters: &Variant) {
    if !parameters.is_type(VariantTy::new("(oas)").unwrap()) {
        return;
    }
    let obj_path = parameters
        .child_value(0)
        .str()
        .unwrap_or_default()
        .to_string();
    let interfaces = parameters
        .child_value(1)
        .get::<Vec<String>>()
        .unwrap_or_default();

    /* Battery1 goes away when our battery provider drops it: not a departure */
    if !interfaces.iter().any(|i| i == "org.bluez.Device1") {
        return;
    }

    /* Check if we were tracking this device */
    let info = monitor.known_devices.borrow().get(&obj_path).cloned();
    if let Some(info) = info {
        info!(
            "AirPods device removed: {}",
            info.name.as_deref().unwrap_or("(null)")
        );
        monitor.report_disconnected(&info);
        monitor.known_devices.borrow_mut().remove(&obj_path);
    }
}

impl BluezMonitor {
    /// Create a new BlueZ monitor (None without a system bus)
    pub fn new() -> Option<Self> {
        let connection = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            Ok(connection) => connection,
            Err(error) => {
                warn!("Failed to connect to system bus: {}", error.message());
                return None;
            }
        };
        Some(BluezMonitor {
            inner: Rc::new(Inner {
                connection,
                properties_signal_id: RefCell::new(None),
                interfaces_added_id: RefCell::new(None),
                interfaces_removed_id: RefCell::new(None),
                connected_callback: RefCell::new(None),
                disconnected_callback: RefCell::new(None),
                known_devices: RefCell::new(HashMap::new()),
                followed_path: RefCell::new(None),
            }),
        })
    }

    /// Start monitoring for AirPods devices
    pub fn start(&self) -> bool {
        let inner = &self.inner;
        let weak = Rc::downgrade(inner);
        /* Subscribe to PropertiesChanged signal */
        let id = inner.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(DBUS_PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            None, /* Match all object paths */
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(monitor) = weak.upgrade() {
                    on_properties_changed(
                        &monitor,
                        signal.connection,
                        signal.object_path,
                        signal.parameters,
                    );
                }
            },
        );
        *inner.properties_signal_id.borrow_mut() = Some(id);

        /* Subscribe to InterfacesAdded signal */
        let weak = Rc::downgrade(inner);
        let id = inner.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(DBUS_OBJECT_MANAGER_INTERFACE),
            Some("InterfacesAdded"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(monitor) = weak.upgrade() {
                    on_interfaces_added(&monitor, signal.connection, signal.parameters);
                }
            },
        );
        *inner.interfaces_added_id.borrow_mut() = Some(id);

        /* Subscribe to InterfacesRemoved signal */
        let weak = Rc::downgrade(inner);
        let id = inner.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(DBUS_OBJECT_MANAGER_INTERFACE),
            Some("InterfacesRemoved"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(monitor) = weak.upgrade() {
                    on_interfaces_removed(&monitor, signal.parameters);
                }
            },
        );
        *inner.interfaces_removed_id.borrow_mut() = Some(id);

        info!("BlueZ monitor started");
        true
    }

    /// Stop monitoring
    pub fn stop(&self) {
        self.inner.stop();
    }

    /// Set callback for device connected events.
    ///
    /// Only one pair is followed: other AirPods connecting while it is
    /// connected, and their disconnections, are not reported
    pub fn set_connected_callback(&self, callback: impl Fn(&BluezDeviceInfo) + 'static) {
        *self.inner.connected_callback.borrow_mut() = Some(Rc::new(callback));
    }

    /// Set callback for device disconnected events
    pub fn set_disconnected_callback(&self, callback: impl Fn(&BluezDeviceInfo) + 'static) {
        *self.inner.disconnected_callback.borrow_mut() = Some(Rc::new(callback));
    }

    /// Check for already connected AirPods devices.
    /// Will trigger connected callback for each found device
    pub fn check_existing_devices(&self) {
        let inner = &self.inner;
        /* Call GetManagedObjects to enumerate all devices */
        let result = inner.connection.call_sync(
            Some(BLUEZ_SERVICE),
            "/",
            DBUS_OBJECT_MANAGER_INTERFACE,
            "GetManagedObjects",
            None,
            Some(VariantTy::new("(a{oa{sa{sv}}})").unwrap()),
            gio::DBusCallFlags::NONE,
            BLUEZ_CALL_TIMEOUT_MS,
            gio::Cancellable::NONE,
        );
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                warn!("Failed to get managed objects: {}", error.message());
                return;
            }
        };

        let objects = result.child_value(0);
        for entry in objects.iter() {
            let object_path = entry.child_value(0).str().unwrap_or_default().to_string();
            let interfaces = entry.child_value(1);
            /* Check if this object has Device1 interface */
            if variant_lookup(&interfaces, BLUEZ_DEVICE_INTERFACE).is_none() {
                continue;
            }
            /* Check if it's AirPods */
            if !device_is_airpods(&inner.connection, &object_path) {
                continue;
            }
            if let Some(info) = get_device_info(&inner.connection, &object_path) {
                if info.connected {
                    info!(
                        "Found already connected AirPods: {} ({})",
                        display(&info.name),
                        display(&info.address)
                    );
                    inner
                        .known_devices
                        .borrow_mut()
                        .insert(object_path.clone(), info.clone());
                    inner.report_connected(&info);
                }
            }
        }
    }
}

/// BlueZ object path of a device: "/org/bluez/hci0" + "AA:BB:..." ->
/// "/org/bluez/hci0/dev_AA_BB_..."
pub fn bluez_device_path(adapter_path: &str, address: &str) -> String {
    format!("{}/dev_{}", adapter_path, address.replace(':', "_"))
}

/// Done connecting: connected or not, with BlueZ's error (None if connected)
pub type BluezConnectCallback = Box<dyn FnOnce(bool, Option<&str>)>;

struct ConnectRequest {
    bus: gio::DBusConnection,
    path: String,
    callback: Option<BluezConnectCallback>,
    retried: bool,
}

fn connect_finish(mut request: ConnectRequest, connected: bool, error: Option<&str>) {
    if let Some(callback) = request.callback.take() {
        callback(connected, error);
    }
}

fn on_stuck_disconnected(request: ConnectRequest) {
    /* Whatever it answers: try again */
    connect_call(request);
}

fn on_connected_read(mut request: ConnectRequest, reply: Result<Variant, glib::Error>) {
    let connected = match reply {
        Ok(reply) => reply
            .child_value(0)
            .as_variant()
            .and_then(|value| value.get::<bool>())
            .unwrap_or(false),
        Err(_) => false,
    };
    if connected {
        connect_finish(request, true, None);
        return;
    }

    info!("BlueZ is stuck connecting the AirPods: cancelling, then trying again");
    request.retried = true;
    let bus = request.bus.clone();
    let path = request.path.clone();
    bus.call(
        Some(BLUEZ_SERVICE),
        &path,
        BLUEZ_DEVICE_INTERFACE,
        "Disconnect",
        None,
        None,
        gio::DBusCallFlags::NONE,
        BLUEZ_CALL_TIMEOUT_MS,
        gio::Cancellable::NONE,
        move |_reply| on_stuck_disconnected(request),
    );
}

fn on_busy_settled(request: ConnectRequest) {
    let bus = request.bus.clone();
    let path = request.path.clone();
    bus.call(
        Some(BLUEZ_SERVICE),
        &path,
        DBUS_PROPERTIES_INTERFACE,
        "Get",
        Some(&(BLUEZ_DEVICE_INTERFACE, "Connected").to_variant()),
        Some(VariantTy::new("(v)").unwrap()),
        gio::DBusCallFlags::NONE,
        BLUEZ_CALL_TIMEOUT_MS,
        gio::Cancellable::NONE,
        move |reply| on_connected_read(request, reply),
    );
}

fn on_connect_done(request: ConnectRequest, reply: Result<Variant, glib::Error>) {
    let error = match reply {
        Ok(_) => {
            connect_finish(request, true, None);
            return;
        }
        Err(error) => error,
    };

    let remote = gio::DBusError::remote_error(&error);
    if !request.retried && remote.as_deref() == Some("org.bluez.Error.InProgress") {
        let settle = BLUEZ_BUSY_SETTLE_MS.load(Ordering::Relaxed);
        let mut request = Some(request);
        glib::timeout_add_local_once(Duration::from_millis(settle as u64), move || {
            if let Some(request) = request.take() {
                on_busy_settled(request);
            }
        });
        return;
    }
    connect_finish(request, false, Some(error.message()));
}

fn connect_call(request: ConnectRequest) {
    let bus = request.bus.clone();
    let path = request.path.clone();
    bus.call(
        Some(BLUEZ_SERVICE),
        &path,
        BLUEZ_DEVICE_INTERFACE,
        "Connect",
        None,
        None,
        gio::DBusCallFlags::NONE,
        BLUEZ_CONNECT_TIMEOUT_MS,
        gio::Cancellable::NONE,
        move |reply| on_connect_done(request, reply),
    );
}

/// Device1.Connect. BlueZ answers "busy" while a connection is under way,
/// and keeps answering it once one got stuck (after the AirPods bounced
/// between hosts): if the device is still not connected a little later,
/// Disconnect cancels the stuck one, then one more try.
pub fn bluez_device_connect(
    device_path: &str,
    callback: impl FnOnce(bool, Option<&str>) + 'static,
) {
    let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
        Ok(bus) => bus,
        Err(error) => {
            callback(false, Some(error.message()));
            return;
        }
    };
    connect_call(ConnectRequest {
        bus,
        path: device_path.to_string(),
        callback: Some(Box::new(callback)),
        retried: false,
    });
}
