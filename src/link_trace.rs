//! Port of daemon/src/link_trace.{c,h}.
//!
//! Logs what BlueZ says about the AirPods' links, to understand cuts: why
//! they disconnected (BlueZ's reason) and the state of this computer's audio
//! stream to them (playing, idle...). Tells who closed the link.

use std::cell::RefCell;
use std::rc::Rc;

use glib::{Variant, VariantTy};
use log::info;

/// The link to the AirPods closed; left: they closed it or stopped
/// answering (they do both when another device takes them), rather than
/// this computer closing it; timeout: they stopped answering
pub type LinkTraceClosedCallback = Rc<dyn Fn(bool, bool)>;

struct Inner {
    device_path: RefCell<Option<String>>,
    closed_callback: RefCell<Option<LinkTraceClosedCallback>>,
}

/// BlueZ's view of the AirPods' links
pub struct LinkTrace {
    inner: Rc<Inner>,
    _disconnected: gio::SignalSubscription,
    _transport: gio::SignalSubscription,
}

/* org.bluez.Device1.Disconnected(name, message), BlueZ 5.73 and later */
fn on_disconnected(trace: &Inner, path: &str, parameters: &Variant) {
    if trace.device_path.borrow().as_deref() != Some(path) {
        return;
    }
    if !parameters.is_type(VariantTy::new("(ss)").unwrap()) {
        return;
    }
    let name = parameters
        .child_value(0)
        .str()
        .unwrap_or_default()
        .to_string();
    let message = parameters
        .child_value(1)
        .str()
        .unwrap_or_default()
        .to_string();
    if name == "org.bluez.Reason.Local" {
        /* Not in C: rustpods logs its own disconnections just before (a
         * reconnection, a stuck connection); without one, something else
         * on this computer asked BlueZ (the Waybar module logs as
         * earport-waybar, else bluetoothctl or a Bluetooth settings app) */
        info!(
            "BlueZ: AirPods link closed: {} ({}); if rustpods logged no reason just before, \
             another program on this computer disconnected them",
            message, name
        );
    } else {
        info!("BlueZ: AirPods link closed: {} ({})", message, name);
    }
    let timeout = name == "org.bluez.Reason.Timeout";
    let callback = trace.closed_callback.borrow().clone();
    if let Some(callback) = callback {
        callback(timeout || name == "org.bluez.Reason.Remote", timeout);
    }
}

/* The audio stream to the AirPods, under their path (".../sep2/fd0") */
fn on_transport_changed(trace: &Inner, path: &str, parameters: &Variant) {
    match trace.device_path.borrow().as_deref() {
        Some(device_path) if path.starts_with(device_path) => {}
        _ => return,
    }
    if !parameters.is_type(VariantTy::new("(sa{sv}as)").unwrap()) {
        return;
    }
    let iface = parameters.child_value(0);
    if iface.str() != Some("org.bluez.MediaTransport1") {
        return;
    }
    let changed = glib::VariantDict::new(Some(&parameters.child_value(1)));
    if let Ok(Some(state)) = changed.lookup::<String>("State") {
        info!("Audio stream to the AirPods: {}", state);
    }
}

impl LinkTrace {
    /// None without a system bus
    pub fn new() -> Option<Self> {
        let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;

        let inner = Rc::new(Inner {
            device_path: RefCell::new(None),
            closed_callback: RefCell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        let disconnected = bus.subscribe_to_signal(
            Some("org.bluez"),
            Some("org.bluez.Device1"),
            Some("Disconnected"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(trace) = weak.upgrade() {
                    on_disconnected(&trace, signal.object_path, signal.parameters);
                }
            },
        );
        let weak = Rc::downgrade(&inner);
        let transport = bus.subscribe_to_signal(
            Some("org.bluez"),
            Some("org.freedesktop.DBus.Properties"),
            Some("PropertiesChanged"),
            None,
            Some("org.bluez.MediaTransport1"),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(trace) = weak.upgrade() {
                    on_transport_changed(&trace, signal.object_path, signal.parameters);
                }
            },
        );
        Some(LinkTrace {
            inner,
            _disconnected: disconnected,
            _transport: transport,
        })
    }

    /// The AirPods followed: their BlueZ object path, None for none
    pub fn set_device(&self, device_path: Option<&str>) {
        *self.inner.device_path.borrow_mut() = device_path.map(str::to_string);
    }

    /// Needs BlueZ 5.73 or later, which tells why a link closed
    pub fn set_closed_callback(&self, callback: impl Fn(bool, bool) + 'static) {
        *self.inner.closed_callback.borrow_mut() = Some(Rc::new(callback));
    }
}
