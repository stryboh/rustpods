//! Port of daemon/src/apple_identity.{c,h}.
//!
//! Presents this computer as an Apple device to the AirPods: an Apple "PnP
//! Information" (Device ID) SDP record, published through BlueZ by the
//! service itself while enabled. The AirPods read it on each connection and
//! then switch on their own between this computer and the user's Apple
//! devices. No root and no change to the system Bluetooth configuration: the
//! record goes away when the option is turned off or the service stops.

use std::cell::{Cell, RefCell};
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::{Rc, Weak};

use gio::prelude::*;
use glib::Variant;
use log::{info, warn};

const PROFILE_PATH: &str = "/io/github/anoryth/EarPort/AppleIdentity";
const PNP_INFORMATION_UUID: &str = "00001200-0000-1000-8000-00805f9b34fb";

/* Device ID record of an Apple device: vendor 0x004C (Bluetooth SIG
 * assigned), product and version 0. The AirPods read the vendor; BlueZ's own
 * record stays, the AirPods accept the Apple one next to it. */
const SERVICE_RECORD: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>",
    "<record>",
    "<attribute id=\"0x0001\"><sequence><uuid value=\"0x1200\"/></sequence></attribute>",
    "<attribute id=\"0x0200\"><uint16 value=\"0x0103\"/></attribute>",
    "<attribute id=\"0x0201\"><uint16 value=\"0x004c\"/></attribute>",
    "<attribute id=\"0x0202\"><uint16 value=\"0x0000\"/></attribute>",
    "<attribute id=\"0x0203\"><uint16 value=\"0x0000\"/></attribute>",
    "<attribute id=\"0x0204\"><boolean value=\"true\"/></attribute>",
    "<attribute id=\"0x0205\"><uint16 value=\"0x0001\"/></attribute>",
    "</record>"
);

const PROFILE_XML: &str = "<node>\
  <interface name='org.bluez.Profile1'>\
    <method name='Release'/>\
    <method name='NewConnection'>\
      <arg type='o' direction='in'/>\
      <arg type='h' direction='in'/>\
      <arg type='a{sv}' direction='in'/>\
    </method>\
    <method name='RequestDisconnection'>\
      <arg type='o' direction='in'/>\
    </method>\
  </interface>\
</node>";

struct Inner {
    bus: gio::DBusConnection,
    object_id: RefCell<Option<gio::RegistrationId>>,
    bluez_watch_id: RefCell<Option<gio::WatcherId>>,
    cancellable: gio::Cancellable,
    enabled: Cell<bool>,
    registered: Cell<bool>, /* Registered, or the call is pending */
}

/// The Apple identity published to BlueZ
pub struct AppleIdentity {
    inner: Rc<Inner>,
}

/* The record carries no service: nothing ever connects to it, but BlueZ
 * hands over any connection it gets */
fn on_profile_method(method: &str, invocation: gio::DBusMethodInvocation) {
    if method == "NewConnection" {
        if let Some(fds) = invocation.message().unix_fd_list() {
            for fd in fds.steal_fds() {
                // SAFETY: steal_fds hands over ownership of these descriptors;
                // dropping the OwnedFd closes each one exactly once.
                drop(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }
    invocation.return_value(None);
}

fn on_register_done(
    weak: &Weak<Inner>,
    cancellable: &gio::Cancellable,
    reply: Result<Variant, glib::Error>,
) {
    let error = match reply {
        Ok(_) => {
            info!("Presenting this computer as an Apple device to the AirPods");
            return;
        }
        Err(error) => error,
    };

    /* The object may be gone: don't touch it */
    if cancellable.is_cancelled() || error.matches(gio::IOErrorEnum::Cancelled) {
        return;
    }

    /* Already there: fine */
    if gio::DBusError::remote_error(&error).as_deref() == Some("org.bluez.Error.AlreadyExists") {
        return;
    }

    let Some(ai) = weak.upgrade() else {
        return;
    };
    ai.registered.set(false);
    warn!(
        "Could not publish the Apple identity to BlueZ: {}",
        error.message()
    );
}

impl Inner {
    fn register_record(self: &Rc<Self>) {
        if self.registered.get() {
            return;
        }

        let options = glib::VariantDict::new(None);
        options.insert_value("Name", &"EarPort".to_variant());
        options.insert_value("ServiceRecord", &SERVICE_RECORD.to_variant());
        options.insert_value("AutoConnect", &false.to_variant());

        self.registered.set(true);
        let params = Variant::tuple_from_iter([
            glib::variant::ObjectPath::try_from(PROFILE_PATH.to_string())
                .unwrap()
                .to_variant(),
            PNP_INFORMATION_UUID.to_variant(),
            options.end(),
        ]);
        let weak = Rc::downgrade(self);
        let cancellable = self.cancellable.clone();
        self.bus.call(
            Some("org.bluez"),
            "/org/bluez",
            "org.bluez.ProfileManager1",
            "RegisterProfile",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            Some(&self.cancellable),
            move |reply| on_register_done(&weak, &cancellable, reply),
        );
    }

    fn unregister_record(&self) {
        if !self.registered.get() {
            return;
        }

        self.registered.set(false);
        let params = Variant::tuple_from_iter([glib::variant::ObjectPath::try_from(
            PROFILE_PATH.to_string(),
        )
        .unwrap()
        .to_variant()]);
        self.bus.call(
            Some("org.bluez"),
            "/org/bluez",
            "org.bluez.ProfileManager1",
            "UnregisterProfile",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            gio::Cancellable::NONE,
            |_| {},
        );
        info!("No longer presenting this computer as an Apple device");
    }
}

impl AppleIdentity {
    /// None without a system bus
    pub fn new() -> Option<Self> {
        let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            Ok(bus) => bus,
            Err(error) => {
                info!(
                    "No system bus, Apple device switching unavailable: {}",
                    error.message()
                );
                return None;
            }
        };

        let inner = Rc::new(Inner {
            bus: bus.clone(),
            object_id: RefCell::new(None),
            bluez_watch_id: RefCell::new(None),
            cancellable: gio::Cancellable::new(),
            enabled: Cell::new(false),
            registered: Cell::new(false),
        });

        let node_info = gio::DBusNodeInfo::for_xml(PROFILE_XML).unwrap();
        let interface = node_info.lookup_interface("org.bluez.Profile1").unwrap();
        let object_id = bus
            .register_object(PROFILE_PATH, &interface)
            .method_call(
                |_conn, _sender, _path, _iface, method, _params, invocation| {
                    on_profile_method(method, invocation);
                },
            )
            .build()
            .ok();
        *inner.object_id.borrow_mut() = object_id;

        /* bluetoothd started (or restarted, and forgot the record) */
        let appeared = Rc::downgrade(&inner);
        let vanished = Rc::downgrade(&inner);
        let watch = gio::bus_watch_name_on_connection(
            &bus,
            "org.bluez",
            gio::BusNameWatcherFlags::NONE,
            move |_bus, _name, _owner| {
                if let Some(ai) = appeared.upgrade() {
                    if ai.enabled.get() {
                        ai.register_record();
                    }
                }
            },
            move |_bus, _name| {
                if let Some(ai) = vanished.upgrade() {
                    ai.registered.set(false);
                }
            },
        );
        *inner.bluez_watch_id.borrow_mut() = Some(watch);

        Some(AppleIdentity { inner })
    }

    /// Publish or withdraw the record; the AirPods notice on their next
    /// connection
    pub fn set_enabled(&self, enabled: bool) {
        self.inner.enabled.set(enabled);
        if enabled {
            self.inner.register_record();
        } else {
            self.inner.unregister_record();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancellable.cancel();
        if let Some(watch) = self.bluez_watch_id.borrow_mut().take() {
            gio::bus_unwatch_name(watch);
        }
        self.unregister_record();
        /* Sent before the connection may close */
        let _ = self.bus.flush_sync(gio::Cancellable::NONE);
        if let Some(object_id) = self.object_id.borrow_mut().take() {
            let _ = self.bus.unregister_object(object_id);
        }
    }
}
