//! Port of daemon/tests/test_dbus.c: D-Bus integration tests. The service on
//! a private test bus, wired to the device, the controls and the AAP link as
//! in main.c, over the fake Bluetooth transport. Calls methods like the
//! extension does and checks the packets sent to the AirPods, the properties
//! and the signals.
//!
//! All cases run in sequence in one #[test]: they share the test bus, the
//! default main context and the (per-thread) fake transport. Each case gets
//! a fresh config dir, as G_TEST_OPTION_ISOLATE_DIRS does in C.

#[path = "support/fake_bluetooth.rs"]
mod fake_bt;
#[path = "support/wait.rs"]
mod wait;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gio::prelude::*;
use glib::Variant;

use rustpods::aap_link::{AapLink, AapLinkCallbacks, AapLinkTimings};
use rustpods::aap_protocol::AAP_PKT_SET_FEATURES;
use rustpods::airpods_state::{AirPodsModel, AirPodsState, ListeningModesConfig};
use rustpods::ble_proximity::{ProximityBattery, ProximityInfo};
use rustpods::config::{
    config_get_default_profile, config_load_device_profile, config_save_device_profile,
    set_config_dir_override, DeviceProfile,
};
use rustpods::controls::Controls;
use rustpods::dbus_service::{DbusService, DbusServiceCallbacks, EARPORT_VERSION};
use rustpods::device::Device;

const BUS_NAME: &str = "io.github.anoryth.EarPort";
const OBJECT_PATH: &str = "/io/github/anoryth/EarPort";
const INTERFACE: &str = "io.github.anoryth.EarPort1";
const ADDRESS: &str = "00:11:22:33:44:55";

/// Same value as passed by meson.build
const GAP_MS: u64 = 2;

fn link_timings() -> AapLinkTimings {
    /* meson.build: -DSEND_GAP_MS=2 -DHANDSHAKE_DELAY_MS=4 */
    AapLinkTimings {
        send_gap_ms: 2,
        handshake_delay_ms: 4,
        ..AapLinkTimings::default()
    }
}

struct Fixture {
    bus: String,
    dbus: Option<DbusService>,
    device: Rc<RefCell<Device>>,
    controls: Rc<RefCell<Option<Controls>>>,
    link: Option<Rc<AapLink>>,

    client: gio::DBusConnection,
    _signal_sub: Option<gio::SignalSubscription>,
    signals: Rc<RefCell<Vec<String>>>,
    speaking: Rc<Cell<bool>>,
    _config_dir: tempfile::TempDir,
}

// ============================================================================
// Helpers
// ============================================================================

/// C RUN_UNTIL: the condition must hold within 2 s, or the test fails
macro_rules! run_until {
    ($cond:expr) => {{
        let deadline = Instant::now() + Duration::from_secs(2);
        let ctx = glib::MainContext::default();
        while !($cond) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                stringify!($cond)
            );
            ctx.iteration(false);
            std::thread::sleep(Duration::from_micros(500));
        }
    }};
}

/// C run_for: iterate (blocking) until a timeout of `ms` fires
fn run_for(ms: u64) {
    let done = Rc::new(Cell::new(false));
    let d = done.clone();
    glib::timeout_add_local_once(Duration::from_millis(ms), move || d.set(true));
    let ctx = glib::MainContext::default();
    while !done.get() {
        ctx.iteration(true);
    }
}

fn connect_client(bus: &str) -> gio::DBusConnection {
    gio::DBusConnection::for_address_sync(
        bus,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .expect("client connection")
}

fn name_has_owner(client: &gio::DBusConnection) -> bool {
    let reply = client
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            Some(&(BUS_NAME,).to_variant()),
            Some(glib::VariantTy::new("(b)").unwrap()),
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .unwrap();
    reply.child_value(0).get::<bool>().unwrap()
}

/// Calls run asynchronously while we iterate: the service answers from this
/// same main loop
fn call_on(
    client: &gio::DBusConnection,
    interface: &str,
    method: &str,
    parameters: Option<Variant>,
) -> Result<Variant, glib::Error> {
    let result: Rc<RefCell<Option<Result<Variant, glib::Error>>>> = Rc::new(RefCell::new(None));
    let r = result.clone();
    client.call(
        Some(BUS_NAME),
        OBJECT_PATH,
        interface,
        method,
        parameters.as_ref(),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
        move |res| *r.borrow_mut() = Some(res),
    );
    run_until!(result.borrow().is_some());
    let out = result.borrow_mut().take().unwrap();
    out
}

fn dbus_error_is(error: &glib::Error, code: gio::DBusError) -> bool {
    error.matches(code)
}

impl Fixture {
    fn call_full(
        &self,
        interface: &str,
        method: &str,
        parameters: Option<Variant>,
    ) -> Result<Variant, glib::Error> {
        call_on(&self.client, interface, method, parameters)
    }

    /// Call a method the way the extension does
    fn call(&self, method: &str, parameters: Variant) -> Result<Variant, glib::Error> {
        self.call_full(INTERFACE, method, Some(parameters))
    }

    fn call_ok(&self, method: &str, parameters: Variant) {
        if let Err(e) = self.call(method, parameters) {
            panic!("{method} failed: {e}");
        }
    }

    fn call_fails(&self, method: &str, parameters: Variant, code: gio::DBusError) {
        match self.call(method, parameters) {
            Ok(_) => panic!("{method} succeeded, expected {code:?}"),
            Err(e) => assert!(
                dbus_error_is(&e, code),
                "{method}: expected {code:?}, got {e}"
            ),
        }
    }

    /// Current value of a property
    fn get_property(&self, name: &str) -> Variant {
        let reply = self
            .call_full(
                "org.freedesktop.DBus.Properties",
                "Get",
                Some((INTERFACE, name).to_variant()),
            )
            .unwrap_or_else(|e| panic!("Get {name}: {e}"));
        reply.child_value(0).as_variant().unwrap()
    }

    fn get_bool(&self, name: &str) -> bool {
        self.get_property(name).get::<bool>().unwrap()
    }

    fn get_int(&self, name: &str) -> i32 {
        self.get_property(name).get::<i32>().unwrap()
    }

    fn get_string(&self, name: &str) -> String {
        self.get_property(name).str().unwrap().to_string()
    }

    /// A key of the Settings dictionary, None if absent
    fn get_setting(&self, key: &str) -> Option<Variant> {
        let settings = self.get_property("Settings");
        glib::VariantDict::new(Some(&settings)).lookup_value(key, None)
    }

    fn received(&self, signal: &str) -> bool {
        self.signals.borrow().iter().any(|s| s == signal)
    }

    fn link(&self) -> &AapLink {
        self.link.as_ref().unwrap()
    }

    fn dbus(&self) -> &DbusService {
        self.dbus.as_ref().unwrap()
    }

    fn controls(&self) -> std::cell::Ref<'_, Controls> {
        std::cell::Ref::map(self.controls.borrow(), |c| c.as_ref().unwrap())
    }
}

fn assert_sent(packet: &[u8]) {
    run_until!(fake_bt::count_sent(packet) > 0);
}

fn receive(packet: &[u8]) {
    fake_bt::receive(packet);
}

// ============================================================================
// Fixture: wiring as in main.c
// ============================================================================

fn fixture_setup(bus: &str) -> Fixture {
    fake_bt::reset();
    let config_dir = tempfile::tempdir().unwrap();
    set_config_dir_override(Some(config_dir.path().to_path_buf()));

    let state = Rc::new(RefCell::new(AirPodsState::new()));
    let dbus = DbusService::new(state.clone()).expect("dbus service");
    dbus.set_exit_on_name_lost(false);
    let device = Rc::new(RefCell::new(Device::new(state, dbus.clone(), None)));
    let controls: Rc<RefCell<Option<Controls>>> = Rc::new(RefCell::new(None));

    let (d1, d2, d3) = (
        Rc::downgrade(&device),
        Rc::downgrade(&device),
        Rc::downgrade(&device),
    );
    let c1 = Rc::downgrade(&controls);
    let callbacks = AapLinkCallbacks {
        connected: Box::new(move |address, name| {
            if let Some(device) = d1.upgrade() {
                device.borrow_mut().session_started(address, name);
            }
            if let Some(controls) = c1.upgrade() {
                if let Some(controls) = controls.borrow().as_ref() {
                    controls.send_saved_settings(address);
                    controls.restore_ca();
                }
            }
        }),
        disconnected: Box::new(move || {
            if let Some(device) = d2.upgrade() {
                device.borrow_mut().session_ended();
            }
        }),
        packet: Box::new(move |packet| {
            if let Some(device) = d3.upgrade() {
                device.borrow_mut().handle_packet(packet);
            }
        }),
    };
    let link = Rc::new(AapLink::with_transport(
        callbacks,
        fake_bt::factory(),
        link_timings(),
    ));
    *controls.borrow_mut() = Some(Controls::new(&device.borrow(), link.clone(), &dbus));

    let client = connect_client(bus);
    let signals: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let speaking = Rc::new(Cell::new(false));
    let (s, sp) = (signals.clone(), speaking.clone());
    let sub = client.subscribe_to_signal(
        None,
        Some(INTERFACE),
        None,
        Some(OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            s.borrow_mut().push(signal.signal_name.to_string());
            if signal.signal_name == "SpeakingChanged" {
                sp.set(signal.parameters.child_value(0).get::<bool>().unwrap());
            }
        },
    );

    assert!(dbus.start());
    run_until!(name_has_owner(&client));

    Fixture {
        bus: bus.to_string(),
        dbus: Some(dbus),
        device,
        controls,
        link: Some(link),
        client,
        _signal_sub: Some(sub),
        signals,
        speaking,
        _config_dir: config_dir,
    }
}

fn fixture_teardown(mut f: Fixture) {
    if let Some(controls) = f.controls.borrow_mut().take() {
        controls.cleanup();
    }
    f.link = None;
    /* Every handle on the service goes: the device holds one */
    let dbus = f.dbus.take().unwrap();
    dbus.stop();
    drop(dbus);
    run_until!(!name_has_owner(&f.client));

    f._signal_sub = None;
    let _ = f.client.close_sync(gio::Cancellable::NONE);
    set_config_dir_override(None);
    drop(f);
}

// ============================================================================
// Tests
// ============================================================================

/// What AirPods Pro 2 USB-C send after the handshake (see test_device.c)
fn connect_airpods(f: &Fixture) {
    let header: [u8; 11] = [
        0x04, 0x00, 0x04, 0x00, 0x1D, 0x00, 0x02, 0xDD, 0x00, 0x04, 0x00,
    ];
    /* C sizeof(strings) includes the final NUL */
    let strings: &[u8] = b"AirPods Pro\0A3048\0Apple Inc.\0SERIAL0000\0";

    f.link().device_connected(ADDRESS, "AirPods Pro");

    let mut metadata = header.to_vec();
    metadata.extend_from_slice(strings);
    receive(&metadata);

    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00,
    ]); /* ANC */
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x17, 0x00, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x25, 0x01, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x23, 0x00, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x01, 0x00, 0x00, 0x00,
    ]); /* CA on */
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x26, 0x01, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1B, 0x02, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x35, 0x01, 0x00, 0x00, 0x00,
    ]);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0x32, 0x00, 0x00, 0x00,
    ]); /* Level 50 */
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 0x53, 0x02, 0x01, 0x02, 0x01, 0x53,
        0x02, 0x01, 0x08, 0x01, 0x00, 0x04, 0x01,
    ]);
    receive(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x00]); /* Both in */
}

fn test_disconnected(f: &Fixture) {
    assert!(!f.get_bool("Connected"));
    assert_eq!(f.get_int("BatteryLeft"), -1);

    /* Not seen nearby: nothing to show */
    let nearby = f.get_property("NearbyBattery");
    assert_eq!(nearby.n_children(), 0);

    /* The extension compares it with its own version */
    assert_eq!(f.get_string("Version"), EARPORT_VERSION);

    /* Nothing announced: no setting can be changed */
    f.call_fails(
        "SetSetting",
        ("OneBudANC", true.to_variant()).to_variant(),
        gio::DBusError::NotSupported,
    );
}

/// LidOpen only when a pod is in the case: the proximity card tells AirPods
/// being put away from the case being opened by it
fn test_nearby_lid(f: &Fixture) {
    let mut info = ProximityInfo {
        model: AirPodsModel::Pro2Usbc as u16,
        lid_open: true,
        ..Default::default()
    };
    let battery = ProximityBattery {
        left: 80,
        right: 70,
        case_level: 50,
        ..Default::default()
    };

    f.device
        .borrow_mut()
        .nearby_battery(Some(ADDRESS), Some(&battery), Some(&info));
    let out = f.get_property("NearbyBattery");
    assert!(glib::VariantDict::new(Some(&out))
        .lookup_value("LidOpen", Some(glib::VariantTy::BOOLEAN))
        .is_none());

    info.in_case = true;
    f.device
        .borrow_mut()
        .nearby_battery(Some(ADDRESS), Some(&battery), Some(&info));
    let inside = f.get_property("NearbyBattery");
    let open = glib::VariantDict::new(Some(&inside))
        .lookup_value("LidOpen", Some(glib::VariantTy::BOOLEAN))
        .expect("LidOpen");
    assert!(open.get::<bool>().unwrap());
}

/// Both pods in the case, still connected: the lid is open
fn test_in_case(f: &Fixture) {
    connect_airpods(f);
    run_until!(f.received("EarDetectionChanged"));
    assert!(!f.get_bool("InCase"));
    receive(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x02, 0x01]);
    assert!(!f.get_bool("InCase"));
    receive(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x02, 0x02]);
    run_until!(f.get_bool("InCase"));

    f.link().device_disconnected();
    assert!(!f.get_bool("InCase"));
}

fn test_connection(f: &Fixture) {
    connect_airpods(f);
    run_until!(f.received("DeviceConnected"));
    run_until!(f.received("BatteryChanged"));
    run_until!(f.received("EarDetectionChanged"));

    assert!(f.get_bool("Connected"));
    assert_eq!(f.get_string("DeviceModel"), "AirPods Pro 2 (USB-C)");
    assert_eq!(f.get_string("NoiseControlMode"), "anc");
    assert_eq!(f.get_int("BatteryLeft"), 83);
    assert!(f.get_bool("ConversationalAwareness"));

    /* Settings the AirPods announced, booleans as b, choices as i */
    let one_bud = f.get_setting("OneBudANC").expect("OneBudANC");
    assert!(!one_bud.get::<bool>().unwrap());
    let press_speed = f.get_setting("PressSpeed").expect("PressSpeed");
    assert_eq!(press_speed.get::<i32>().unwrap(), 0);
}

fn test_noise_control(f: &Fixture) {
    connect_airpods(f);
    f.call_ok("SetNoiseControlMode", ("transparency",).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x03, 0x00, 0x00, 0x00,
    ]);

    /* The AirPods confirm the change */
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x03, 0x00, 0x00, 0x00,
    ]);
    run_until!(f.received("NoiseControlModeChanged"));
    assert_eq!(f.get_string("NoiseControlMode"), "transparency");
}

/// Out of the case and not worn, the AirPods repeat their mode every few
/// seconds: only a change is announced (each signal is a notification)
fn test_noise_control_repeat_quiet(f: &Fixture) {
    connect_airpods(f);
    let transparency = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x03, 0x00, 0x00, 0x00,
    ];
    receive(&transparency);
    run_until!(f.received("NoiseControlModeChanged"));
    run_for(100);

    f.signals.borrow_mut().clear();
    receive(&transparency);
    receive(&transparency);
    run_for(100);
    assert!(
        !f.received("NoiseControlModeChanged"),
        "{:?}",
        f.signals.borrow()
    );
    assert_eq!(f.get_string("NoiseControlMode"), "transparency");

    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x01, 0x00, 0x00, 0x00,
    ]);
    run_until!(f.received("NoiseControlModeChanged"));
    assert_eq!(f.get_string("NoiseControlMode"), "off");
}

/// AirPods that missed SET_FEATURES switch to Adaptive but report another
/// mode (real AirPods Pro 2: 0x01): send the features and the request again,
/// once
fn test_adaptive_resent_when_refused(f: &Fixture) {
    let adaptive: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x04];

    connect_airpods(f);
    run_for(10 * GAP_MS);
    let features = fake_bt::count_sent(&AAP_PKT_SET_FEATURES);

    f.call_ok("SetNoiseControlMode", ("adaptive",).to_variant());
    assert_sent(&adaptive);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x01, 0x00, 0x00, 0x00,
    ]);
    run_until!(fake_bt::count_sent(&adaptive) == 2);
    assert_eq!(fake_bt::count_sent(&AAP_PKT_SET_FEATURES), features + 1);

    /* Once only */
    run_for(4000);
    assert_eq!(fake_bt::count_sent(&adaptive), 2);
}

fn test_adaptive_not_resent_when_reported(f: &Fixture) {
    let adaptive: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x04];

    connect_airpods(f);
    run_for(10 * GAP_MS);
    let features = fake_bt::count_sent(&AAP_PKT_SET_FEATURES);

    f.call_ok("SetNoiseControlMode", ("adaptive",).to_variant());
    assert_sent(&adaptive);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x04, 0x00, 0x00, 0x00,
    ]);
    run_for(4000);
    assert_eq!(fake_bt::count_sent(&adaptive), 1);
    assert_eq!(fake_bt::count_sent(&AAP_PKT_SET_FEATURES), features);
}

/// A typo must not turn noise control off
fn test_noise_control_unknown(f: &Fixture) {
    let off: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x01];

    connect_airpods(f);
    f.call_fails(
        "SetNoiseControlMode",
        ("anx",).to_variant(),
        gio::DBusError::InvalidArgs,
    );
    run_for(10 * GAP_MS);
    assert_eq!(fake_bt::count_sent(&off), 0);
}

fn test_set_setting(f: &Fixture) {
    connect_airpods(f);

    f.call_ok("SetSetting", ("OneBudANC", true.to_variant()).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1B, 0x01, 0x00, 0x00, 0x00,
    ]);
    /* The AirPods don't echo settings: the state is updated right away */
    let one_bud = f.get_setting("OneBudANC").expect("OneBudANC");
    assert!(one_bud.get::<bool>().unwrap());

    f.call_ok("SetSetting", ("PressSpeed", 2i32.to_variant()).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x17, 0x02, 0x00, 0x00, 0x00,
    ]);
}

fn test_set_setting_errors(f: &Fixture) {
    connect_airpods(f);
    f.call_fails(
        "SetSetting",
        ("Nope", true.to_variant()).to_variant(),
        gio::DBusError::InvalidArgs,
    );
    f.call_fails(
        "SetSetting",
        ("OneBudANC", 1i32.to_variant()).to_variant(),
        gio::DBusError::InvalidArgs,
    );
    f.call_fails(
        "SetSetting",
        ("PressSpeed", 5i32.to_variant()).to_variant(),
        gio::DBusError::InvalidArgs,
    );

    /* Link down: the command can't be sent */
    fake_bt::set_refuse_connects(100);
    fake_bt::peer_closes();
    f.call_fails(
        "SetSetting",
        ("OneBudANC", true.to_variant()).to_variant(),
        gio::DBusError::NotSupported,
    );
}

fn test_conversation_awareness(f: &Fixture) {
    let mut profile = DeviceProfile::default();

    connect_airpods(f);
    f.call_ok("SetConversationalAwareness", (false,).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x02, 0x00, 0x00, 0x00,
    ]);
    assert!(!f.get_bool("ConversationalAwareness"));

    /* Sent back on the next connection */
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert!(!profile.conversational_awareness);
}

fn test_adaptive_level(f: &Fixture) {
    connect_airpods(f);
    f.call_ok("SetAdaptiveNoiseLevel", (30i32,).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0x1E, 0x00, 0x00, 0x00,
    ]);
    assert_eq!(f.get_int("AdaptiveNoiseLevel"), 30);

    f.call_fails(
        "SetAdaptiveNoiseLevel",
        (101i32,).to_variant(),
        gio::DBusError::InvalidArgs,
    );
    f.call_fails(
        "SetAdaptiveNoiseLevel",
        (-1i32,).to_variant(),
        gio::DBusError::InvalidArgs,
    );
}

/// Commands that can't reach the AirPods fail instead of pretending
fn test_commands_need_airpods(f: &Fixture) {
    f.call_fails(
        "SetNoiseControlMode",
        ("anc",).to_variant(),
        gio::DBusError::Failed,
    );
    f.call_fails(
        "SetConversationalAwareness",
        (true,).to_variant(),
        gio::DBusError::Failed,
    );
    f.call_fails(
        "SetAdaptiveNoiseLevel",
        (50i32,).to_variant(),
        gio::DBusError::Failed,
    );
    f.call_fails(
        "SetListeningModes",
        (false, true, true, false).to_variant(),
        gio::DBusError::Failed,
    );

    /* Local only: works without AirPods */
    f.call_ok("SetDisplayName", ("Mes AirPods",).to_variant());
}

fn test_listening_modes(f: &Fixture) {
    let anc_only: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A, 0x02];

    connect_airpods(f);
    f.call_ok("SetListeningModes", (false, true, true, false).to_variant());
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A, 0x06, 0x00, 0x00, 0x00,
    ]);
    assert!(!f.get_bool("ListeningModeOff"));
    assert!(f.get_bool("ListeningModeANC"));

    /* The long press needs at least two modes to cycle through */
    f.call_fails(
        "SetListeningModes",
        (false, false, true, false).to_variant(),
        gio::DBusError::InvalidArgs,
    );
    run_for(10 * GAP_MS);
    assert_eq!(fake_bt::count_sent(&anc_only), 0);
    assert!(f.get_bool("ListeningModeTransparency"));
}

fn test_display_name(f: &Fixture) {
    connect_airpods(f);
    f.call_ok("SetDisplayName", ("Mes AirPods",).to_variant());
    assert_eq!(f.get_string("DisplayName"), "Mes AirPods");

    /* Empty: back to the model name */
    f.call_ok("SetDisplayName", ("",).to_variant());
    assert_eq!(f.get_string("DisplayName"), "AirPods Pro 2 (USB-C)");

    /* Too long: cut between two characters, the same now and once saved */
    let long_name = "é".repeat(40);
    f.call_ok("SetDisplayName", (long_name.as_str(),).to_variant());
    let cut = f.get_string("DisplayName");
    /* A Rust String is valid UTF-8 by construction (g_utf8_validate) */
    assert_eq!(cut.chars().count(), 31);
    let mut profile = DeviceProfile::default();
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert_eq!(profile.display_name, cut);
}

fn save_profile(listening_modes_set: bool) {
    let mut profile = config_get_default_profile();
    profile.listening_modes = ListeningModesConfig {
        off_enabled: true,
        transparency_enabled: true,
        anc_enabled: true,
        adaptive_enabled: false,
    };
    profile.listening_modes_set = listening_modes_set;
    profile.conversational_awareness = false;
    profile.adaptive_noise_level = 40;
    assert!(config_save_device_profile(ADDRESS, &profile));
}

/// The long-press modes set in EarPort are sent back: the AirPods don't
/// announce them. Conversation awareness and the adaptive level are not:
/// the AirPods keep what was set on another device and announce it.
fn test_saved_profile(f: &Fixture) {
    let ca_off: [u8; 7] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28];
    let level: [u8; 7] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E];

    save_profile(true);
    connect_airpods(f);
    assert_sent(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A, 0x07, 0x00, 0x00, 0x00,
    ]);
    assert!(f.get_bool("ListeningModeOff"));

    run_for(100);
    assert_eq!(fake_bt::count_sent(&ca_off), 0);
    assert_eq!(fake_bt::count_sent(&level), 0);
    assert!(f.get_bool("ConversationalAwareness"));
    assert_eq!(f.get_int("AdaptiveNoiseLevel"), 50);
}

/// Profile saved for another setting: the defaults are not pushed
fn test_defaults_not_pushed(f: &Fixture) {
    let modes: [u8; 7] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A];

    save_profile(false);
    connect_airpods(f);
    run_for(700);
    assert_eq!(fake_bt::count_sent(&modes), 0);
}

/// Setting the modes here marks them for the next connections
fn test_listening_modes_remembered(f: &Fixture) {
    let mut profile = DeviceProfile::default();

    connect_airpods(f);
    f.call_ok("SetListeningModes", (true, false, true, false).to_variant());
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert!(profile.listening_modes_set);
    assert!(profile.listening_modes.off_enabled);
}

fn test_conversation_signals(f: &Fixture) {
    connect_airpods(f);
    receive(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x01]);
    run_until!(f.speaking.get());

    receive(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x08]);
    run_until!(!f.speaking.get());
}

/// The HD microphone option: refused when the daemon can't provide it,
/// given to the daemon otherwise
fn test_hd_mic_option(f: &Fixture) {
    let asked = Rc::new(Cell::new(-1));
    let a = asked.clone();
    f.dbus().set_service_callbacks(DbusServiceCallbacks {
        hd_mic: Some(Box::new(move |enabled| a.set(if enabled { 1 } else { 0 }))),
        ..Default::default()
    });

    assert!(!f.get_bool("HdMicAvailable"));
    f.call_fails(
        "SetHdMic",
        (true,).to_variant(),
        gio::DBusError::NotSupported,
    );
    assert_eq!(asked.get(), -1);

    f.dbus().set_hd_mic(true, false);
    assert!(f.get_bool("HdMicAvailable"));
    assert!(!f.get_bool("HdMic"));
    f.call_ok("SetHdMic", (true,).to_variant());
    assert_eq!(asked.get(), 1);
}

/// An application records, as GNOME Shell tells; back to not recording when
/// that client leaves without saying so (the Shell restarted)
fn test_recording_client_gone(f: &Fixture) {
    let recording = Rc::new(Cell::new(-1));
    let r = recording.clone();
    f.dbus().set_service_callbacks(DbusServiceCallbacks {
        recording: Some(Box::new(move |rec| r.set(rec as i32))),
        ..Default::default()
    });

    f.call_ok("SetRecording", (true,).to_variant());
    assert_eq!(recording.get(), 1);
    f.call_ok("SetRecording", (false,).to_variant());
    assert_eq!(recording.get(), 0);

    let shell = connect_client(&f.bus);
    let result = call_on(
        &shell,
        INTERFACE,
        "SetRecording",
        Some((true,).to_variant()),
    );
    assert!(result.is_ok(), "SetRecording from the shell: {result:?}");
    assert_eq!(recording.get(), 1);

    shell.close_sync(gio::Cancellable::NONE).unwrap();
    drop(shell);
    run_until!(recording.get() == 0);
}

/// Lost while speaking: clients get the volume back
fn test_disconnection(f: &Fixture) {
    connect_airpods(f);
    receive(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x01]);
    run_until!(f.speaking.get());

    f.link().device_disconnected();
    run_until!(f.received("DeviceDisconnected"));
    run_until!(!f.speaking.get());
    assert!(!f.get_bool("Connected"));
    assert!(f.get_setting("OneBudANC").is_none());
}

/// A disconnect announces every value it resets, so clients other than the
/// extension do not keep the old battery or mode as live
fn test_disconnect_announces_reset(f: &Fixture) {
    let s = f.signals.clone();
    let sub = f.client.subscribe_to_signal(
        None,
        Some("org.freedesktop.DBus.Properties"),
        Some("PropertiesChanged"),
        Some(OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let changed = signal.parameters.child_value(1);
            for entry in changed.iter() {
                let name = entry.child_value(0).str().unwrap().to_string();
                s.borrow_mut().push(format!("changed:{name}"));
            }
        },
    );

    connect_airpods(f);
    run_until!(f.get_int("BatteryLeft") == 83);

    f.signals.borrow_mut().clear();
    f.link().device_disconnected();
    run_until!(f.received("DeviceDisconnected"));
    const RESET: &[&str] = &[
        "BatteryLeft",
        "BatteryRight",
        "BatteryCase",
        "ChargingLeft",
        "ChargingRight",
        "ChargingCase",
        "LeftInEar",
        "RightInEar",
        "ListeningTimeRemaining",
        "NoiseControlMode",
        "ConversationalAwareness",
        "AdaptiveNoiseLevel",
        "ListeningModeOff",
        "ListeningModeTransparency",
        "ListeningModeANC",
        "ListeningModeAdaptive",
        "DeviceModel",
        "IsHeadphones",
        "SupportsANC",
        "SupportsAdaptive",
        "DisplayName",
    ];
    for name in RESET {
        let name = format!("changed:{name}");
        run_until!(f.received(&name));
    }
    assert_eq!(f.get_int("BatteryLeft"), -1);

    drop(sub);
}

/// Conversation Awareness off while the HD microphone records, back on after
fn test_mic_turns_ca_off(f: &Fixture) {
    let ca_off: [u8; 11] = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x02, 0x00, 0x00, 0x00,
    ];
    let ca_on: [u8; 11] = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x01, 0x00, 0x00, 0x00,
    ];
    let mut profile = DeviceProfile::default();

    connect_airpods(f);
    run_until!(f.get_bool("ConversationalAwareness"));
    config_load_device_profile(ADDRESS, &mut profile);
    let chosen = profile.conversational_awareness;
    f.controls().mic_capture_changed(true);
    assert_sent(&ca_off);
    assert!(!f.get_bool("ConversationalAwareness"));
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert!(profile.ca_off_for_mic);
    /* The user's own choice is untouched */
    assert_eq!(profile.conversational_awareness, chosen);

    f.controls().mic_capture_changed(false);
    assert_sent(&ca_on);
    assert!(f.get_bool("ConversationalAwareness"));
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert!(!profile.ca_off_for_mic);

    /* Stopped again: nothing left to restore */
    f.controls().mic_capture_changed(false);
    run_for(50);
    assert_eq!(fake_bt::count_sent(&ca_on), 1);
}

/// Off already: recording leaves it off, stopping doesn't turn it on
fn test_mic_keeps_ca_off(f: &Fixture) {
    let ca: [u8; 7] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28];

    connect_airpods(f);
    receive(&[
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x02, 0x00, 0x00, 0x00,
    ]);
    run_until!(!f.get_bool("ConversationalAwareness"));

    f.controls().mic_capture_changed(true);
    f.controls().mic_capture_changed(false);
    run_for(50);
    assert_eq!(fake_bt::count_sent(&ca), 0);
    assert!(!f.get_bool("ConversationalAwareness"));
}

/// Disconnected while recording: turned back on at the next connection
fn test_mic_ca_restored_on_connection(f: &Fixture) {
    let ca_on: [u8; 11] = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x01, 0x00, 0x00, 0x00,
    ];
    let mut profile = DeviceProfile::default();

    connect_airpods(f);
    run_until!(f.get_bool("ConversationalAwareness"));
    f.controls().mic_capture_changed(true);
    f.link().device_disconnected();
    run_until!(f.received("DeviceDisconnected"));
    assert_eq!(fake_bt::count_sent(&ca_on), 0);

    connect_airpods(f);
    assert_sent(&ca_on);
    assert!(config_load_device_profile(ADDRESS, &mut profile));
    assert!(!profile.ca_off_for_mic);
}

#[test]
fn dbus() {
    let _ = env_logger::builder().is_test(true).try_init();
    let test_bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    test_bus.up();
    let bus = test_bus.bus_address().unwrap().to_string();

    #[allow(clippy::type_complexity)]
    let cases: &[(&str, fn(&Fixture))] = &[
        ("/dbus/disconnected", test_disconnected),
        ("/dbus/nearby-lid", test_nearby_lid),
        ("/dbus/in-case", test_in_case),
        ("/dbus/connection", test_connection),
        ("/dbus/noise-control", test_noise_control),
        (
            "/dbus/noise-control-repeat-quiet",
            test_noise_control_repeat_quiet,
        ),
        ("/dbus/noise-control-unknown", test_noise_control_unknown),
        ("/dbus/commands-need-airpods", test_commands_need_airpods),
        ("/dbus/set-setting", test_set_setting),
        ("/dbus/set-setting-errors", test_set_setting_errors),
        ("/dbus/conversation-awareness", test_conversation_awareness),
        ("/dbus/adaptive-level", test_adaptive_level),
        ("/dbus/listening-modes", test_listening_modes),
        ("/dbus/display-name", test_display_name),
        ("/dbus/saved-profile", test_saved_profile),
        ("/dbus/defaults-not-pushed", test_defaults_not_pushed),
        (
            "/dbus/listening-modes-remembered",
            test_listening_modes_remembered,
        ),
        ("/dbus/conversation-signals", test_conversation_signals),
        ("/dbus/disconnection", test_disconnection),
        (
            "/dbus/adaptive-resent-when-refused",
            test_adaptive_resent_when_refused,
        ),
        (
            "/dbus/adaptive-not-resent-when-reported",
            test_adaptive_not_resent_when_reported,
        ),
        ("/dbus/hd-mic-option", test_hd_mic_option),
        ("/dbus/recording-client-gone", test_recording_client_gone),
        (
            "/dbus/disconnect-announces-reset",
            test_disconnect_announces_reset,
        ),
        ("/dbus/mic-turns-ca-off", test_mic_turns_ca_off),
        ("/dbus/mic-keeps-ca-off", test_mic_keeps_ca_off),
        (
            "/dbus/mic-ca-restored-on-connection",
            test_mic_ca_restored_on_connection,
        ),
    ];
    for (name, case) in cases {
        eprintln!("# {name}");
        let f = fixture_setup(&bus);
        case(&f);
        fixture_teardown(f);
    }
    test_bus.down();
}
