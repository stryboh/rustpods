//! Port of daemon/tests/test_idle.c.
//!
//! Idle time: GNOME's idle monitor first, logind's session hint when Mutter
//! isn't there, unknown when neither answers. One private bus stands in
//! for both the session and the system bus; the fakes answer from their own
//! thread, as idle_ms() calls synchronously.

use std::sync::{Condvar, Mutex};

use gio::prelude::*;
use glib::Variant;
use rustpods::idle::{idle_from_logind, idle_ms};

const SESSION_PATH: &str = "/org/freedesktop/login1/session/_31";

const FAKE_XML: &str = "<node>\
  <interface name='org.gnome.Mutter.IdleMonitor'>\
    <method name='GetIdletime'><arg type='t' direction='out'/></method>\
  </interface>\
  <interface name='org.freedesktop.login1.User'>\
    <property name='Display' type='(so)' access='read'/>\
  </interface>\
  <interface name='org.freedesktop.login1.Session'>\
    <property name='IdleHint' type='b' access='read'/>\
    <property name='IdleSinceHintMonotonic' type='t' access='read'/>\
  </interface>\
</node>";

/* What the fakes answer */
#[derive(Clone, Copy)]
struct Answers {
    mutter_idle: i64,              /* -1: Mutter absent */
    display: Option<&'static str>, /* None: logind absent */
    idle_hint: bool,
    idle_since_us: u64,
}

static ANSWERS: Mutex<Answers> = Mutex::new(Answers {
    mutter_idle: -1,
    display: None,
    idle_hint: false,
    idle_since_us: 0,
});
static NAMES_OWNED: Mutex<i32> = Mutex::new(0);
static READY: Condvar = Condvar::new();

fn answers() -> Answers {
    *ANSWERS.lock().unwrap()
}

/* Properties.Get is routed here too (no get_property closure) */
fn on_method(
    interface: Option<&str>,
    method: &str,
    params: &Variant,
    invocation: gio::DBusMethodInvocation,
) {
    let a = answers();
    if interface == Some("org.freedesktop.DBus.Properties") {
        if a.display.is_none() {
            invocation.return_dbus_error("org.freedesktop.DBus.Error.ServiceUnknown", "No logind");
            return;
        }
        if method != "Get" {
            invocation.return_dbus_error("org.freedesktop.DBus.Error.NotSupported", "Get only");
            return;
        }
        let property = params.child_value(1).str().unwrap_or_default().to_string();
        let value = match property.as_str() {
            "Display" => Variant::tuple_from_iter([
                "1".to_variant(),
                glib::variant::ObjectPath::try_from(a.display.unwrap().to_string())
                    .unwrap()
                    .to_variant(),
            ]),
            "IdleHint" => a.idle_hint.to_variant(),
            _ => a.idle_since_us.to_variant(),
        };
        invocation.return_value(Some(&(value,).to_variant()));
        return;
    }
    if a.mutter_idle < 0 {
        invocation.return_dbus_error("org.freedesktop.DBus.Error.ServiceUnknown", "No Mutter");
    } else {
        invocation.return_value(Some(&(a.mutter_idle as u64,).to_variant()));
    }
}

fn fake_main(address: String, context: glib::MainContext, main_loop: glib::MainLoop) {
    context
        .with_thread_default(|| {
            let connection = gio::DBusConnection::for_address_sync(
                &address,
                gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                gio::Cancellable::NONE,
            )
            .expect("fake connection");

            let info = gio::DBusNodeInfo::for_xml(FAKE_XML).unwrap();
            let mut registrations = Vec::new();
            for (path, iface) in [
                (
                    "/org/gnome/Mutter/IdleMonitor/Core",
                    "org.gnome.Mutter.IdleMonitor",
                ),
                (
                    "/org/freedesktop/login1/user/self",
                    "org.freedesktop.login1.User",
                ),
                (SESSION_PATH, "org.freedesktop.login1.Session"),
            ] {
                let iface = info.lookup_interface(iface).unwrap();
                registrations.push(
                    connection
                        .register_object(path, &iface)
                        .method_call(|_c, _s, _p, interface, method, params, invocation| {
                            on_method(interface, method, &params, invocation)
                        })
                        .build()
                        .unwrap(),
                );
            }
            let owned = |_c: gio::DBusConnection, _n: &str| {
                *NAMES_OWNED.lock().unwrap() += 1;
                READY.notify_all();
            };
            let mutter = gio::bus_own_name_on_connection(
                &connection,
                "org.gnome.Mutter.IdleMonitor",
                gio::BusNameOwnerFlags::NONE,
                owned,
                |_, _| {},
            );
            let logind = gio::bus_own_name_on_connection(
                &connection,
                "org.freedesktop.login1",
                gio::BusNameOwnerFlags::NONE,
                owned,
                |_, _| {},
            );
            main_loop.run();

            gio::bus_unown_name(mutter);
            gio::bus_unown_name(logind);
            for registration in registrations {
                let _ = connection.unregister_object(registration);
            }
        })
        .unwrap();
}

fn fakes_answer(mutter: i64, session: Option<&'static str>, hint: bool, since: u64) {
    *ANSWERS.lock().unwrap() = Answers {
        mutter_idle: mutter,
        display: session,
        idle_hint: hint,
        idle_since_us: since,
    };
}

fn test_logind_hint() {
    assert_eq!(idle_from_logind(false, 0, 5000000), -1);
    assert_eq!(idle_from_logind(false, 1000000, 5000000), 0);
    assert_eq!(idle_from_logind(true, 1000000, 5000000), 4000);
    /* The clock read before the hint was set */
    assert_eq!(idle_from_logind(true, 5000000, 1000000), 0);
}

fn test_mutter_first() {
    fakes_answer(1234, Some(SESSION_PATH), true, 1);
    assert_eq!(idle_ms(), 1234);
}

fn test_logind_without_mutter() {
    /* Idle for 3 s, by logind's monotonic clock (the same as GLib's) */
    let now = glib::monotonic_time() as u64;
    fakes_answer(-1, Some(SESSION_PATH), true, now - 3_000_000);
    let idle = idle_ms();
    assert!(idle >= 3000, "{}", idle);
    assert!(idle < 13000, "{}", idle);

    fakes_answer(-1, Some(SESSION_PATH), false, now);
    assert_eq!(idle_ms(), 0);
}

fn test_no_graphical_session() {
    fakes_answer(-1, Some("/"), true, 1);
    assert_eq!(idle_ms(), -1);
}

fn test_nobody_answers() {
    fakes_answer(-1, None, false, 0);
    assert_eq!(idle_ms(), -1);
}

#[test]
fn idle() {
    let test_bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    test_bus.up();
    let address = test_bus.bus_address().unwrap().to_string();
    std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &address);

    let context = glib::MainContext::new();
    let main_loop = glib::MainLoop::new(Some(&context), false);
    let (c, l) = (context.clone(), main_loop.clone());
    let fake_thread = std::thread::spawn(move || fake_main(address, c, l));
    {
        let mut owned = NAMES_OWNED.lock().unwrap();
        while *owned < 2 {
            owned = READY.wait(owned).unwrap();
        }
    }

    let cases: &[(&str, fn())] = &[
        ("/idle/logind-hint", test_logind_hint),
        ("/idle/mutter-first", test_mutter_first),
        ("/idle/logind-without-mutter", test_logind_without_mutter),
        ("/idle/no-graphical-session", test_no_graphical_session),
        ("/idle/nobody-answers", test_nobody_answers),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        case();
    }

    main_loop.quit();
    fake_thread.join().unwrap();
    test_bus.down();
}
