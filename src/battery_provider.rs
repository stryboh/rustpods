//! Port of daemon/src/battery_provider.{c,h}.
//!
//! Publishes the AirPods' battery to BlueZ (BatteryProviderManager1), so
//! that GNOME shows it natively (Settings > Power, Bluetooth panel) like
//! for any other Bluetooth device.
//!
//! The C version exports a gdbus-codegen skeleton of
//! data/org.bluez.BatteryProvider1.xml through a GDBusObjectManagerServer.
//! Here both are written out: an org.freedesktop.DBus.ObjectManager at
//! PROVIDER_ROOT (GetManagedObjects, InterfacesAdded/Removed) and the battery
//! object with its read-only properties (Properties.Get/GetAll routed to the
//! method handler, PropertiesChanged on a new percentage).

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gio::prelude::*;
use glib::{Variant, VariantTy};
use log::info;

use crate::bluez_monitor::bluez_device_path;

const PROVIDER_ROOT: &str = "/io/github/anoryth/EarPort/BatteryProvider";
const BATTERY_INTERFACE: &str = "org.bluez.BatteryProvider1";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";

/* data/org.bluez.BatteryProvider1.xml: BlueZ battery provider
 * (doc/battery-api.txt): BlueZ shows the percentage as org.bluez.Battery1 on
 * the device, UPower and GNOME pick it up from there */
const BATTERY_XML: &str = "<node>\
  <interface name='org.bluez.BatteryProvider1'>\
    <property name='Device' type='o' access='read'/>\
    <property name='Percentage' type='y' access='read'/>\
    <property name='Source' type='s' access='read'/>\
  </interface>\
</node>";

const OBJECT_MANAGER_XML: &str = "<node>\
  <interface name='org.freedesktop.DBus.ObjectManager'>\
    <method name='GetManagedObjects'>\
      <arg name='objects' type='a{oa{sa{sv}}}' direction='out'/>\
    </method>\
    <signal name='InterfacesAdded'><arg type='o'/><arg type='a{sa{sv}}'/></signal>\
    <signal name='InterfacesRemoved'><arg type='o'/><arg type='as'/></signal>\
  </interface>\
</node>";

/* The exported battery (C: BluezBatteryProvider1 skeleton) */
struct Battery {
    object_path: String,
    device: String,
    percentage: u8,
    source: &'static str,
    registration: Option<gio::RegistrationId>,
}

impl Battery {
    fn properties(&self) -> Variant {
        let dict = glib::VariantDict::new(None);
        dict.insert_value("Device", &object_path_variant(&self.device));
        dict.insert_value("Percentage", &self.percentage.to_variant());
        dict.insert_value("Source", &self.source.to_variant());
        dict.end()
    }
}

struct Inner {
    bus: gio::DBusConnection,
    cancellable: gio::Cancellable,
    bluez_watch_id: RefCell<Option<gio::WatcherId>>,
    manager_registration: RefCell<Option<gio::RegistrationId>>,
    battery_info: gio::DBusInterfaceInfo,
    adapter_path: RefCell<Option<String>>, /* Adapter to register with */
    registering: Cell<bool>,               /* Registered, or the call is pending */
    battery: RefCell<Option<Battery>>,     /* Exported battery, None if none */
}

/// Publishes the AirPods' battery to BlueZ
pub struct BatteryProvider {
    inner: Rc<Inner>,
}

fn object_path_variant(path: &str) -> Variant {
    glib::variant::ObjectPath::try_from(path.to_string())
        .expect("valid object path")
        .to_variant()
}

impl Inner {
    fn managed_objects(&self) -> Variant {
        let entries: Vec<Variant> = self
            .battery
            .borrow()
            .iter()
            .map(|battery| {
                let interfaces = Variant::array_from_iter_with_type(
                    VariantTy::new("{sa{sv}}").unwrap(),
                    [Variant::from_dict_entry(
                        &BATTERY_INTERFACE.to_variant(),
                        &battery.properties(),
                    )],
                );
                Variant::from_dict_entry(&object_path_variant(&battery.object_path), &interfaces)
            })
            .collect();
        Variant::tuple_from_iter([Variant::array_from_iter_with_type(
            VariantTy::new("{oa{sa{sv}}}").unwrap(),
            entries,
        )])
    }

    fn register_with(self: &Rc<Self>, adapter_path: &str) {
        if self.registering.get() && self.adapter_path.borrow().as_deref() == Some(adapter_path) {
            return;
        }

        *self.adapter_path.borrow_mut() = Some(adapter_path.to_string());
        self.registering.set(true);
        let weak = Rc::downgrade(self);
        let cancellable = self.cancellable.clone();
        self.bus.call(
            Some("org.bluez"),
            adapter_path,
            "org.bluez.BatteryProviderManager1",
            "RegisterBatteryProvider",
            Some(&Variant::tuple_from_iter([object_path_variant(
                PROVIDER_ROOT,
            )])),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            Some(&self.cancellable),
            move |reply| on_register_done(&weak, &cancellable, reply),
        );
    }

    fn remove_battery(&self) {
        let Some(battery) = self.battery.borrow_mut().take() else {
            return;
        };
        if let Some(registration) = battery.registration {
            let _ = self.bus.unregister_object(registration);
        }
        let params = Variant::tuple_from_iter([
            object_path_variant(&battery.object_path),
            vec![BATTERY_INTERFACE].to_variant(),
        ]);
        let _ = self.bus.emit_signal(
            None,
            PROVIDER_ROOT,
            OBJECT_MANAGER_INTERFACE,
            "InterfacesRemoved",
            Some(&params),
        );
    }

    fn export_battery(self: &Rc<Self>, mut battery: Battery) {
        let weak = Rc::downgrade(self);
        let registration = self
            .bus
            .register_object(&battery.object_path, &self.battery_info)
            .method_call(
                move |_conn, _sender, _path, interface, method, params, invocation| {
                    let Some(bp) = weak.upgrade() else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownObject",
                            "No such object",
                        );
                        return;
                    };
                    bp.battery_property_call(interface, method, &params, invocation);
                },
            )
            .build();
        battery.registration = registration.ok();

        let interfaces = Variant::array_from_iter_with_type(
            VariantTy::new("{sa{sv}}").unwrap(),
            [Variant::from_dict_entry(
                &BATTERY_INTERFACE.to_variant(),
                &battery.properties(),
            )],
        );
        let params =
            Variant::tuple_from_iter([object_path_variant(&battery.object_path), interfaces]);
        *self.battery.borrow_mut() = Some(battery);
        let _ = self.bus.emit_signal(
            None,
            PROVIDER_ROOT,
            OBJECT_MANAGER_INTERFACE,
            "InterfacesAdded",
            Some(&params),
        );
    }

    /* Properties of the battery: no get_property closure, so GDBus routes
     * Properties.Get/GetAll/Set here */
    fn battery_property_call(
        &self,
        interface: Option<&str>,
        method: &str,
        params: &Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        if interface != Some(PROPERTIES_INTERFACE) {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("No such method '{}'", method),
            );
            return;
        }
        let properties = self.battery.borrow().as_ref().map(Battery::properties);
        let Some(properties) = properties else {
            invocation.return_dbus_error("org.freedesktop.DBus.Error.UnknownObject", "No battery");
            return;
        };
        match method {
            "Get" => {
                let name = params.child_value(1).str().unwrap_or_default().to_string();
                match crate::bluez_monitor::variant_lookup(&properties, &name) {
                    Some(value) => invocation.return_value(Some(&(value,).to_variant())),
                    None => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        &format!("No such property '{}'", name),
                    ),
                }
            }
            "GetAll" => invocation.return_value(Some(&Variant::tuple_from_iter([properties]))),
            _ => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.PropertyReadOnly",
                "Read-only properties",
            ),
        }
    }

    fn set_percentage(&self, percentage: u8) {
        let path = {
            let mut battery = self.battery.borrow_mut();
            let Some(battery) = battery.as_mut() else {
                return;
            };
            if battery.percentage == percentage {
                return;
            }
            battery.percentage = percentage;
            battery.object_path.clone()
        };
        let changed = glib::VariantDict::new(None);
        changed.insert_value("Percentage", &percentage.to_variant());
        let params = Variant::tuple_from_iter([
            BATTERY_INTERFACE.to_variant(),
            changed.end(),
            Vec::<String>::new().to_variant(),
        ]);
        let _ = self.bus.emit_signal(
            None,
            &path,
            PROPERTIES_INTERFACE,
            "PropertiesChanged",
            Some(&params),
        );
    }
}

fn on_register_done(
    weak: &Weak<Inner>,
    cancellable: &gio::Cancellable,
    reply: Result<Variant, glib::Error>,
) {
    let error = match reply {
        Ok(_) => {
            info!("Battery published to BlueZ");
            return;
        }
        Err(error) => error,
    };

    /* The provider may be gone: don't touch it */
    if cancellable.is_cancelled() || error.matches(gio::IOErrorEnum::Cancelled) {
        return;
    }

    /* Registered twice, the first one holds */
    if gio::DBusError::remote_error(&error).as_deref() == Some("org.bluez.Error.AlreadyExists") {
        return;
    }

    /* Older BlueZ without the API: GNOME just won't show it. Tried again
     * with the next battery level. */
    let Some(bp) = weak.upgrade() else {
        return;
    };
    bp.registering.set(false);
    info!(
        "Could not publish the battery to BlueZ: {}",
        error.message()
    );
}

/* bluetoothd restarted: it forgot the providers. Its first appearance
 * may also be reported after a registration: AlreadyExists then. */
fn on_bluez_appeared(bp: &Rc<Inner>) {
    bp.registering.set(false);
    let adapter_path = bp.adapter_path.borrow().clone();
    if bp.battery.borrow().is_some() {
        if let Some(adapter_path) = adapter_path {
            bp.register_with(&adapter_path);
        }
    }
}

impl BatteryProvider {
    /// None without a system bus
    pub fn new() -> Option<Self> {
        let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            Ok(bus) => bus,
            Err(error) => {
                info!(
                    "No system bus, the battery won't show in GNOME: {}",
                    error.message()
                );
                return None;
            }
        };

        let battery_info = gio::DBusNodeInfo::for_xml(BATTERY_XML)
            .unwrap()
            .lookup_interface(BATTERY_INTERFACE)
            .unwrap();
        let inner = Rc::new(Inner {
            bus: bus.clone(),
            cancellable: gio::Cancellable::new(),
            bluez_watch_id: RefCell::new(None),
            manager_registration: RefCell::new(None),
            battery_info,
            adapter_path: RefCell::new(None),
            registering: Cell::new(false),
            battery: RefCell::new(None),
        });

        /* C: g_dbus_object_manager_server_new(PROVIDER_ROOT) */
        let manager_info = gio::DBusNodeInfo::for_xml(OBJECT_MANAGER_XML)
            .unwrap()
            .lookup_interface(OBJECT_MANAGER_INTERFACE)
            .unwrap();
        let weak = Rc::downgrade(&inner);
        let registration = bus
            .register_object(PROVIDER_ROOT, &manager_info)
            .method_call(
                move |_conn, _sender, _path, _iface, method, _params, invocation| match (
                    weak.upgrade(),
                    method,
                ) {
                    (Some(bp), "GetManagedObjects") => {
                        invocation.return_value(Some(&bp.managed_objects()))
                    }
                    _ => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "No such method",
                    ),
                },
            )
            .build();
        *inner.manager_registration.borrow_mut() = registration.ok();

        let weak = Rc::downgrade(&inner);
        let watch = gio::bus_watch_name_on_connection(
            &bus,
            "org.bluez",
            gio::BusNameWatcherFlags::NONE,
            move |_bus, _name, _owner| {
                if let Some(bp) = weak.upgrade() {
                    on_bluez_appeared(&bp);
                }
            },
            |_bus, _name| {},
        );
        *inner.bluez_watch_id.borrow_mut() = Some(watch);

        Some(BatteryProvider { inner })
    }

    /// Battery of the AirPods at this address, on this adapter; a negative
    /// percentage removes it (disconnected, unknown)
    pub fn update(&self, adapter_path: Option<&str>, address: Option<&str>, percentage: i32) {
        let bp = &self.inner;
        let (Some(adapter_path), Some(address)) = (adapter_path, address) else {
            bp.remove_battery();
            return;
        };
        if percentage < 0 {
            bp.remove_battery();
            return;
        }

        let object_path = format!("{}/dev_{}", PROVIDER_ROOT, address.replace(':', "_"));
        let device_path = bluez_device_path(adapter_path, address);

        /* Other AirPods than last time */
        let same = bp
            .battery
            .borrow()
            .as_ref()
            .is_some_and(|battery| battery.object_path == object_path);
        if !same {
            bp.remove_battery();
        }

        let exported = bp.battery.borrow().is_some();
        if !exported {
            bp.export_battery(Battery {
                object_path,
                device: device_path,
                percentage: percentage as u8,
                source: "EarPort",
                registration: None,
            });
        } else {
            bp.set_percentage(percentage as u8);
        }

        bp.register_with(adapter_path);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancellable.cancel();
        if let Some(watch) = self.bluez_watch_id.borrow_mut().take() {
            gio::bus_unwatch_name(watch);
        }
        self.remove_battery();
        if let Some(registration) = self.manager_registration.borrow_mut().take() {
            let _ = self.bus.unregister_object(registration);
        }
    }
}
