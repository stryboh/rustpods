//! Port of daemon/tests/fake_bluez.{c,h}.
//!
//! Fake org.bluez on a private bus standing in for the system bus. It
//! answers from its own thread, as the daemon calls BlueZ synchronously in
//! places. Its behaviour follows BlueZ's sources, not a capture.
//!
//! Use from a test file with:
//! `#[path = "support/fake_bluez.rs"] mod fake_bluez;`
//!
//! Like the C fake, it is process-global: start it once (`start()`), run the
//! cases in sequence from one thread (the one iterating the default main
//! context), `stop()` at the end.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gio::prelude::*;
use glib::{Variant, VariantTy};

pub const FAKE_ADAPTER_PATH: &str = "/org/bluez/hci0";

const DEVICE_INTERFACE: &str = "org.bluez.Device1";
const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// bluetooth.h AIRPODS_UUID
const AIRPODS_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";

const BLUEZ_XML: &str = "<node>\
  <interface name='org.freedesktop.DBus.ObjectManager'>\
    <method name='GetManagedObjects'>\
      <arg name='objects' type='a{oa{sa{sv}}}' direction='out'/>\
    </method>\
    <signal name='InterfacesAdded'><arg type='o'/><arg type='a{sa{sv}}'/></signal>\
    <signal name='InterfacesRemoved'><arg type='o'/><arg type='as'/></signal>\
  </interface>\
  <interface name='org.bluez.Adapter1'>\
    <method name='SetDiscoveryFilter'><arg type='a{sv}' direction='in'/></method>\
    <method name='StartDiscovery'/>\
    <method name='StopDiscovery'/>\
    <property name='Address' type='s' access='read'/>\
  </interface>\
  <interface name='org.bluez.ProfileManager1'>\
    <method name='RegisterProfile'>\
      <arg type='o' direction='in'/><arg type='s' direction='in'/>\
      <arg type='a{sv}' direction='in'/>\
    </method>\
    <method name='UnregisterProfile'><arg type='o' direction='in'/></method>\
  </interface>\
  <interface name='org.bluez.BatteryProviderManager1'>\
    <method name='RegisterBatteryProvider'><arg type='o' direction='in'/></method>\
    <method name='UnregisterBatteryProvider'><arg type='o' direction='in'/></method>\
  </interface>\
  <interface name='org.bluez.Device1'>\
    <method name='Connect'/>\
    <method name='Disconnect'/>\
    <property name='Address' type='s' access='read'/>\
    <property name='Name' type='s' access='read'/>\
    <property name='Connected' type='b' access='read'/>\
    <property name='Paired' type='b' access='read'/>\
    <property name='UUIDs' type='as' access='read'/>\
    <property name='RSSI' type='n' access='read'/>\
    <property name='ManufacturerData' type='a{qv}' access='read'/>\
  </interface>\
</node>";

struct FakeObject {
    /* Device1 or Adapter1 property -> value */
    props: BTreeMap<String, Variant>,
    registration_id: Option<u32>,
}

struct Failure {
    error: String, /* D-Bus error name */
    times: i32,    /* Calls left to fail, -1: all */
}

#[derive(Default)]
struct Shared {
    ready: bool,
    objects: HashMap<String, FakeObject>,
    calls: Vec<(String, Variant)>,
    failing: HashMap<String, Failure>,
    /* "kind sender path": battery providers, profiles */
    registrations: HashSet<String>,
    /* Properties.Get answered this late */
    get_delay_ms: u32,
}

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(|| Mutex::new(Shared::default()));
static READY: Condvar = Condvar::new();

struct Runtime {
    thread: Option<JoinHandle<()>>,
    context: glib::MainContext,
    main_loop: glib::MainLoop,
    connection: gio::DBusConnection,
}

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

thread_local! {
    /* Test side: the private bus */
    static TEST_BUS: RefCell<Option<gio::TestDBus>> = const { RefCell::new(None) };
    /* Fake side (its thread): registrations by id, name owner, node info */
    static FAKE_SIDE: RefCell<Option<FakeSide>> = const { RefCell::new(None) };
}

struct FakeSide {
    connection: gio::DBusConnection,
    info: gio::DBusNodeInfo,
    registrations: HashMap<u32, gio::RegistrationId>,
    next_id: u32,
    owner_id: Option<gio::OwnerId>,
}

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn runtime_connection() -> gio::DBusConnection {
    RUNTIME
        .lock()
        .unwrap()
        .as_ref()
        .expect("fake_bluez not started")
        .connection
        .clone()
}

/* Runs fn in the fake's thread and waits for it: objects are registered
 * there, so that their calls are answered there */
fn invoke_sync<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    let context = RUNTIME
        .lock()
        .unwrap()
        .as_ref()
        .expect("fake_bluez not started")
        .context
        .clone();
    let (tx, rx) = mpsc::channel();
    context.invoke(move || {
        let _ = tx.send(f());
    });
    rx.recv().expect("fake_bluez thread gone")
}

/* ============================================================================
 * D-Bus side, in the fake's thread
 * ========================================================================== */

fn props_variant(obj: &FakeObject) -> Variant {
    let dict = glib::VariantDict::new(None);
    for (name, value) in &obj.props {
        dict.insert_value(name, value);
    }
    dict.end()
}

/* Properties.Get / GetAll: no get_property closure is given, so GDBus routes
 * them to the method handler (with the property validated against the
 * interface for Get) */
fn properties_call(
    object_path: &str,
    method: &str,
    parameters: &Variant,
    invocation: gio::DBusMethodInvocation,
) {
    match method {
        "Get" => {
            let property = parameters
                .child_value(1)
                .str()
                .unwrap_or_default()
                .to_string();
            let (value, delay_ms) = {
                let mut fake = shared();
                let value = fake
                    .objects
                    .get(object_path)
                    .and_then(|obj| obj.props.get(&property).cloned());
                /* Only Get passes an error: counted as "Get" */
                fake.calls
                    .push(("Get".into(), (object_path, property.as_str()).to_variant()));
                (value, fake.get_delay_ms)
            };
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms as u64));
            }
            match value {
                Some(value) => invocation.return_value(Some(&(value,).to_variant())),
                None => invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    &format!("No such property '{}'", property),
                ),
            }
        }
        "GetAll" => {
            /* GetAll skips the missing ones */
            let fake = shared();
            let props = match fake.objects.get(object_path) {
                Some(obj) => props_variant(obj),
                None => glib::VariantDict::new(None).end(),
            };
            drop(fake);
            invocation.return_value(Some(&Variant::tuple_from_iter([props])));
        }
        _ => invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.PropertyReadOnly",
            "Read-only (fake)",
        ),
    }
}

fn managed_objects() -> Variant {
    let fake = shared();
    let entries: Vec<Variant> = fake
        .objects
        .iter()
        .map(|(path, obj)| {
            let adapter = path == FAKE_ADAPTER_PATH;
            let iface = if adapter {
                ADAPTER_INTERFACE
            } else {
                DEVICE_INTERFACE
            };
            let interfaces = Variant::array_from_iter_with_type(
                VariantTy::new("{sa{sv}}").unwrap(),
                [Variant::from_dict_entry(
                    &iface.to_variant(),
                    &props_variant(obj),
                )],
            );
            Variant::from_dict_entry(
                &glib::variant::ObjectPath::try_from(path.clone())
                    .unwrap()
                    .to_variant(),
                &interfaces,
            )
        })
        .collect();
    let objects =
        Variant::array_from_iter_with_type(VariantTy::new("{oa{sa{sv}}}").unwrap(), entries);
    Variant::tuple_from_iter([objects])
}

fn method_call(
    sender: Option<&str>,
    object_path: &str,
    interface_name: Option<&str>,
    method_name: &str,
    parameters: Variant,
    invocation: gio::DBusMethodInvocation,
) {
    if interface_name == Some(PROPERTIES_INTERFACE) {
        properties_call(object_path, method_name, &parameters, invocation);
        return;
    }
    if method_name == "GetManagedObjects" {
        invocation.return_value(Some(&managed_objects()));
        return;
    }

    let mut fake = shared();
    fake.calls
        .push((method_name.to_string(), parameters.clone()));
    let mut error: Option<String> = None;
    let mut remove = false;
    if let Some(failure) = fake.failing.get_mut(method_name) {
        error = Some(failure.error.clone());
        if failure.times > 0 {
            failure.times -= 1;
            remove = failure.times == 0;
        }
    }
    if remove {
        fake.failing.remove(method_name);
    }
    /* One per kind, sender and path, as BlueZ does */
    let kind = if let Some(kind) = method_name.strip_prefix("Register") {
        Some((kind, true))
    } else {
        method_name
            .strip_prefix("Unregister")
            .map(|kind| (kind, false))
    };
    if error.is_none() {
        if let Some((kind, register)) = kind {
            let path = parameters
                .child_value(0)
                .str()
                .unwrap_or_default()
                .to_string();
            let key = format!("{} {} {}", kind, sender.unwrap_or("(null)"), path);
            if register {
                if !fake.registrations.insert(key) {
                    error = Some("org.bluez.Error.AlreadyExists".into());
                }
            } else if !fake.registrations.remove(&key) {
                error = Some("org.bluez.Error.DoesNotExist".into());
            }
        }
    }
    drop(fake);

    match error {
        Some(error) => invocation.return_dbus_error(&error, "Failed (fake)"),
        None => invocation.return_value(None),
    }
}

fn register_interface(path: &str, interface: &str) -> u32 {
    FAKE_SIDE.with(|side| {
        let mut side = side.borrow_mut();
        let side = side.as_mut().unwrap();
        let info = side.info.lookup_interface(interface).unwrap();
        let registration = side
            .connection
            .register_object(path, &info)
            .method_call(
                |_conn, sender, object_path, interface, method, params, invocation| {
                    method_call(sender, object_path, interface, method, params, invocation);
                },
            )
            .build()
            .expect("fake_bluez: register_object");
        side.next_id += 1;
        let id = side.next_id;
        side.registrations.insert(id, registration);
        id
    })
}

fn unregister(id: u32) {
    FAKE_SIDE.with(|side| {
        let mut side = side.borrow_mut();
        let side = side.as_mut().unwrap();
        if let Some(registration) = side.registrations.remove(&id) {
            let _ = side.connection.unregister_object(registration);
        }
    });
}

fn own_name() {
    FAKE_SIDE.with(|side| {
        let mut side = side.borrow_mut();
        let side = side.as_mut().unwrap();
        side.owner_id = Some(gio::bus_own_name_on_connection(
            &side.connection,
            "org.bluez",
            gio::BusNameOwnerFlags::NONE,
            |_conn, _name| {
                let mut fake = shared();
                fake.ready = true;
                READY.notify_all();
            },
            |_conn, _name| {},
        ));
    });
}

fn unown_name() {
    FAKE_SIDE.with(|side| {
        if let Some(owner_id) = side.borrow_mut().as_mut().unwrap().owner_id.take() {
            gio::bus_unown_name(owner_id);
        }
    });
}

fn restart_in_fake() {
    unown_name();
    shared().registrations.clear();
    own_name();
}

/* ============================================================================
 * Test side
 * ========================================================================== */

/// Starts the bus, points DBUS_SYSTEM_BUS_ADDRESS to it and owns org.bluez
pub fn start() {
    let bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    bus.up();
    let address = bus.bus_address().expect("TestDBus address").to_string();
    std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &address);
    TEST_BUS.with(|b| *b.borrow_mut() = Some(bus));

    {
        let mut fake = shared();
        *fake = Shared::default();
        let mut props = BTreeMap::new();
        props.insert("Address".to_string(), "00:00:00:00:00:01".to_variant());
        fake.objects.insert(
            FAKE_ADAPTER_PATH.to_string(),
            FakeObject {
                props,
                registration_id: None,
            },
        );
    }

    let context = glib::MainContext::new();
    let main_loop = glib::MainLoop::new(Some(&context), false);
    let (tx, rx) = mpsc::channel();
    let thread_context = context.clone();
    let thread_loop = main_loop.clone();
    let thread = std::thread::Builder::new()
        .name("fake-bluez".into())
        .spawn(move || {
            thread_context
                .with_thread_default(|| {
                    let connection = gio::DBusConnection::for_address_sync(
                        &address,
                        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                        None,
                        gio::Cancellable::NONE,
                    )
                    .expect("fake_bluez: connection");
                    let info = gio::DBusNodeInfo::for_xml(BLUEZ_XML).unwrap();
                    FAKE_SIDE.with(|side| {
                        *side.borrow_mut() = Some(FakeSide {
                            connection: connection.clone(),
                            info,
                            registrations: HashMap::new(),
                            next_id: 0,
                            owner_id: None,
                        })
                    });
                    register_interface("/", "org.freedesktop.DBus.ObjectManager");
                    register_interface(FAKE_ADAPTER_PATH, ADAPTER_INTERFACE);
                    register_interface(FAKE_ADAPTER_PATH, "org.bluez.BatteryProviderManager1");
                    register_interface("/org/bluez", "org.bluez.ProfileManager1");
                    own_name();
                    tx.send(connection.clone()).unwrap();

                    thread_loop.run();

                    unown_name();
                    let _ = connection.flush_sync(gio::Cancellable::NONE);
                    FAKE_SIDE.with(|side| side.borrow_mut().take());
                })
                .unwrap();
        })
        .unwrap();
    let connection = rx.recv().unwrap();
    *RUNTIME.lock().unwrap() = Some(Runtime {
        thread: Some(thread),
        context,
        main_loop,
        connection,
    });

    let mut fake = shared();
    while !fake.ready {
        fake = READY.wait(fake).unwrap();
    }
}

pub fn stop() {
    reset();
    let mut runtime = RUNTIME
        .lock()
        .unwrap()
        .take()
        .expect("fake_bluez not started");
    runtime.main_loop.quit();
    if let Some(thread) = runtime.thread.take() {
        thread.join().unwrap();
    }
    *shared() = Shared::default();
    TEST_BUS.with(|b| {
        if let Some(bus) = b.borrow_mut().take() {
            bus.down();
        }
    });
}

/// Forgets the devices, the calls and the failures, once the calls in
/// flight have arrived
pub fn reset() {
    /* Calls still in flight from the last test land before */
    sync();
    let ids: Vec<(String, u32)> = shared()
        .objects
        .iter()
        .filter_map(|(path, obj)| obj.registration_id.map(|id| (path.clone(), id)))
        .collect();
    for (path, id) in ids {
        invoke_sync(move || unregister(id));
        shared().objects.remove(&path);
    }
    let mut fake = shared();
    fake.calls.clear();
    fake.failing.clear();
    fake.registrations.clear();
    fake.get_delay_ms = 0;
}

/// A device under hci0, path "/org/bluez/hci0/dev_XX_XX_...". Announced with
/// InterfacesAdded when `announce`. Returns its path.
pub fn add_device(
    address: &str,
    name: &str,
    airpods: bool,
    connected: bool,
    announce: bool,
) -> String {
    let path = format!("{}/dev_{}", FAKE_ADAPTER_PATH, address.replace(':', "_"));
    let mut uuids = vec!["0000110b-0000-1000-8000-00805f9b34fb"];
    if airpods {
        uuids.push(AIRPODS_UUID);
    }
    let mut props = BTreeMap::new();
    props.insert("Address".to_string(), address.to_variant());
    props.insert("Name".to_string(), name.to_variant());
    props.insert("Connected".to_string(), connected.to_variant());
    props.insert("Paired".to_string(), true.to_variant());
    props.insert("UUIDs".to_string(), uuids.to_variant());

    shared().objects.insert(
        path.clone(),
        FakeObject {
            props,
            registration_id: None,
        },
    );
    let register_path = path.clone();
    let id = invoke_sync(move || register_interface(&register_path, DEVICE_INTERFACE));
    if let Some(obj) = shared().objects.get_mut(&path) {
        obj.registration_id = Some(id);
    }

    if announce {
        self::announce(&path);
    }
    path
}

/// InterfacesAdded for a device, with its current properties
pub fn announce(path: &str) {
    let props = {
        let fake = shared();
        let obj = fake.objects.get(path).expect("fake_bluez: no such device");
        props_variant(obj)
    };
    let interfaces = Variant::array_from_iter_with_type(
        VariantTy::new("{sa{sv}}").unwrap(),
        [Variant::from_dict_entry(
            &DEVICE_INTERFACE.to_variant(),
            &props,
        )],
    );
    let params = Variant::tuple_from_iter([object_path(path), interfaces]);
    runtime_connection()
        .emit_signal(
            None,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesAdded",
            Some(&params),
        )
        .unwrap();
}

fn object_path(path: &str) -> Variant {
    glib::variant::ObjectPath::try_from(path.to_string())
        .unwrap()
        .to_variant()
}

/// Sets a Device1 property, with PropertiesChanged when `emit`
pub fn set(path: &str, property: &str, value: Variant, emit: bool) {
    {
        let mut fake = shared();
        let obj = fake
            .objects
            .get_mut(path)
            .expect("fake_bluez: no such device");
        obj.props.insert(property.to_string(), value.clone());
    }
    if emit {
        let dict = glib::VariantDict::new(None);
        dict.insert_value(property, &value);
        let params = Variant::tuple_from_iter([
            DEVICE_INTERFACE.to_variant(),
            dict.end(),
            Vec::<String>::new().to_variant(),
        ]);
        runtime_connection()
            .emit_signal(
                None,
                path,
                PROPERTIES_INTERFACE,
                "PropertiesChanged",
                Some(&params),
            )
            .unwrap();
    }
}

/// InterfacesRemoved; the device goes away when Device1 is in the list
pub fn remove_interfaces(path: &str, interfaces: &[&str]) {
    let params = Variant::tuple_from_iter([object_path(path), interfaces.to_variant()]);
    runtime_connection()
        .emit_signal(
            None,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
            Some(&params),
        )
        .unwrap();
    if !interfaces.contains(&DEVICE_INTERFACE) {
        return;
    }
    let id = shared()
        .objects
        .get(path)
        .and_then(|obj| obj.registration_id);
    let Some(id) = id else {
        return;
    };
    invoke_sync(move || unregister(id));
    shared().objects.remove(path);
}

/// Method calls received: Connect, StartDiscovery, RegisterBatteryProvider...
/// and "Get" for Properties.Get, with (object path, property)
pub fn calls(method: &str) -> i32 {
    shared().calls.iter().filter(|(m, _)| m == method).count() as i32
}

/// Parameters of the last one, None if none
pub fn last_call(method: &str) -> Option<Variant> {
    shared()
        .calls
        .iter()
        .rev()
        .find(|(m, _)| m == method)
        .map(|(_, params)| params.clone())
}

/// Waits up to 2 s for `count` calls; returns the number received
pub fn wait_calls(method: &str, count: i32) -> i32 {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    while calls(method) < count && Instant::now() < end {
        ctx.iteration(false);
    }
    calls(method)
}

/// The next `times` calls (-1: all, 0: none any more) fail with this error,
/// e.g. "org.bluez.Error.InProgress"
pub fn fail_with(method: &str, error: &str, times: i32) {
    let mut fake = shared();
    if times != 0 {
        fake.failing.insert(
            method.to_string(),
            Failure {
                error: error.to_string(),
                times,
            },
        );
    } else {
        fake.failing.remove(method);
    }
}

/// The next calls of this method fail with org.bluez.Error.Failed
pub fn fail(method: &str, fail: bool) {
    fail_with(method, "org.bluez.Error.Failed", if fail { -1 } else { 0 });
}

/// Registrations of a kind, "BatteryProvider" or "Profile": Register<kind>
/// answers AlreadyExists for the same sender and path, as BlueZ does
pub fn registered(kind: &str) -> i32 {
    let prefix = format!("{} ", kind);
    shared()
        .registrations
        .iter()
        .filter(|key| key.starts_with(&prefix))
        .count() as i32
}

/// Waits up to 2 s for exactly `count` of them; returns the number
pub fn wait_registered(kind: &str, count: i32) -> i32 {
    let end = Instant::now() + Duration::from_secs(2);
    let ctx = glib::MainContext::default();
    while registered(kind) != count && Instant::now() < end {
        ctx.iteration(false);
    }
    registered(kind)
}

/// Any other signal from BlueZ
pub fn emit(path: &str, interface: &str, signal: &str, parameters: Variant) {
    runtime_connection()
        .emit_signal(None, path, interface, signal, Some(&parameters))
        .unwrap();
}

/// bluetoothd restarts: the name goes away and comes back, the battery
/// providers are forgotten
pub fn restart() {
    invoke_sync(restart_in_fake);
}

/// Round trip to the fake: the signal subscriptions sent before apply, and
/// the calls sent before are counted
pub fn sync() {
    /* Through the bus daemon (match rules applied) to the fake's thread
     * (earlier calls dispatched): both in order */
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).unwrap();
    let _ = bus.call_sync(
        Some("org.bluez"),
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
    );
}

/// sync, then the answers it overtook are dispatched: what was
/// sent before has had its effect
pub fn settle() {
    /* The answers to the calls sent before are queued when this one
     * returns: dispatch them */
    sync();
    let ctx = glib::MainContext::default();
    while ctx.pending() {
        ctx.iteration(false);
    }
}

/// Properties.Get answered this late (0: at once), to catch an answer in flight
pub fn delay_get(ms: u32) {
    shared().get_delay_ms = ms;
}

/// Runs the default main context for a while
pub fn run(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    let ctx = glib::MainContext::default();
    while Instant::now() < end {
        ctx.iteration(false);
    }
}
