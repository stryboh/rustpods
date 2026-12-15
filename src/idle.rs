//! Port of daemon/src/idle.{c,h}.
//!
//! How long the user has left this computer alone: GNOME's idle monitor,
//! else the idle hint of the user's graphical session in logind (other
//! desktops).

use gio::prelude::*;
use glib::{Variant, VariantTy};

/// Idle time from logind's session idle hint (monotonic microseconds), -1
/// when no one ever set the hint
pub fn idle_from_logind(idle_hint: bool, idle_since_us: u64, now_us: u64) -> i64 {
    /* Zero until a desktop first sets the hint: no one reports input */
    if idle_since_us == 0 {
        return -1;
    }
    if !idle_hint || now_us < idle_since_us {
        return 0;
    }
    ((now_us - idle_since_us) / 1000) as i64
}

fn logind_property(
    bus: &gio::DBusConnection,
    path: &str,
    iface: &str,
    name: &str,
) -> Option<Variant> {
    let reply = bus
        .call_sync(
            Some("org.freedesktop.login1"),
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(iface, name).to_variant()),
            Some(VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        )
        .ok()?;
    reply.child_value(0).as_variant()
}

fn logind_idle_ms() -> i64 {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return -1;
    };

    let mut idle = -1;
    let mut session: Option<String> = None;
    if let Some(display) = logind_property(
        &bus,
        "/org/freedesktop/login1/user/self",
        "org.freedesktop.login1.User",
        "Display",
    ) {
        if display.is_type(VariantTy::new("(so)").unwrap()) {
            session = display.child_value(1).str().map(str::to_string);
        }
    }
    if let Some(session) = session.filter(|s| s != "/") {
        let hint = logind_property(&bus, &session, "org.freedesktop.login1.Session", "IdleHint");
        let since = logind_property(
            &bus,
            &session,
            "org.freedesktop.login1.Session",
            "IdleSinceHintMonotonic",
        );
        if let (Some(hint), Some(since)) = (
            hint.and_then(|h| h.get::<bool>()),
            since.and_then(|s| s.get::<u64>()),
        ) {
            idle = idle_from_logind(hint, since, glib::monotonic_time() as u64);
        }
    }
    idle
}

/// Milliseconds since the last keyboard or mouse input, -1 if unknown
pub fn idle_ms() -> i64 {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return logind_idle_ms();
    };

    let reply = bus.call_sync(
        Some("org.gnome.Mutter.IdleMonitor"),
        "/org/gnome/Mutter/IdleMonitor/Core",
        "org.gnome.Mutter.IdleMonitor",
        "GetIdletime",
        None,
        Some(VariantTy::new("(t)").unwrap()),
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    );
    match reply {
        Ok(reply) => reply.child_value(0).get::<u64>().unwrap_or(0) as i64,
        Err(_) => logind_idle_ms(),
    }
}
