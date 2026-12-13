//! Basic tests of the D-Bus service on a private session bus (gio::TestDBus):
//! properties, method calls reaching their callbacks, errors, signals.
//! (test_dbus.c, which drives the whole link, is ported in wave 2.)

#[path = "support/wait.rs"]
mod wait;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gio::prelude::*;
use glib::Variant;
use rustpods::dbus_service::*;
use wait::{run_for, wait_for};

const PROPS: &str = "org.freedesktop.DBus.Properties";

/* An async call, waited for on the default main context */
fn call(
    client: &gio::DBusConnection,
    iface: &str,
    method: &str,
    params: Option<Variant>,
) -> Result<Variant, glib::Error> {
    let result: Rc<RefCell<Option<Result<Variant, glib::Error>>>> = Rc::new(RefCell::new(None));
    let r = result.clone();
    client.call(
        Some(DBUS_SERVICE_NAME),
        DBUS_OBJECT_PATH,
        iface,
        method,
        params.as_ref(),
        None,
        gio::DBusCallFlags::NONE,
        2000,
        gio::Cancellable::NONE,
        move |res| *r.borrow_mut() = Some(res),
    );
    assert!(
        wait_for(|| result.borrow().is_some()),
        "{method}: no answer"
    );
    result.take().unwrap()
}

fn method(
    client: &gio::DBusConnection,
    name: &str,
    params: Option<Variant>,
) -> Result<Variant, glib::Error> {
    call(client, DBUS_INTERFACE_NAME, name, params)
}

fn get(client: &gio::DBusConnection, prop: &str) -> Variant {
    call(
        client,
        PROPS,
        "Get",
        Some((DBUS_INTERFACE_NAME, prop).to_variant()),
    )
    .unwrap_or_else(|e| panic!("Get {prop}: {e}"))
    .child_value(0)
    .as_variant()
    .unwrap()
}

fn remote_error(e: &glib::Error) -> String {
    gio::DBusError::remote_error(e)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn assert_err(r: Result<Variant, glib::Error>, name: &str, message_part: &str) {
    let e = r.expect_err("the call must fail");
    assert_eq!(remote_error(&e), name, "{e}");
    assert!(e.message().contains(message_part), "{e}");
}

struct Fixture {
    service: DbusService,
    client: gio::DBusConnection,
}

fn setup(bus: &str, state: AirPodsState) -> Fixture {
    let service = DbusService::new(Rc::new(RefCell::new(state))).unwrap();
    service.set_exit_on_name_lost(false);
    assert!(service.start());
    assert!(wait_for(|| service.is_registered()), "service registered");
    let client = gio::DBusConnection::for_address_sync(
        bus,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap();
    /* The name is owned once the client can reach it */
    assert!(wait_for(|| method(
        &client,
        "SetAutoConnect",
        Some((false,).to_variant())
    )
    .is_ok()));
    Fixture { service, client }
}

fn teardown(f: Fixture) {
    let _ = f.client.close_sync(gio::Cancellable::NONE);
    f.service.stop();
    drop(f);
    run_for(50);
}

fn test_properties(bus: &str) {
    let mut state = AirPodsState {
        connected: true,
        device_name: Some("My AirPods".into()),
        device_address: Some("20:52:1D:DF:7F:47".into()),
        model: AirPodsModel::Pro3,
        noise_control_mode: NoiseControlMode::Anc,
        listening_minutes_left: 270,
        adaptive_noise_level: 50,
        ear_pause_mode: 1,
        case_advert_level: -1,
        nearby_case: -1,
        ..Default::default()
    };
    state.battery.left.level = 85;
    state.battery.left.status = BatteryStatus::Charging;
    state.battery.right.level = 82;
    state.battery.case_battery.level = -1;
    state.ear_detection.left_in_ear = true;
    state.setting_announced[0] = true; /* OneBudANC */
    state.setting_values[0] = 0x01;
    state.setting_announced[3] = true; /* PressSpeed */
    state.setting_values[3] = 2;
    state.setting_announced[5] = true; /* VolumeSwipe: unexpected byte, hidden */
    state.setting_values[5] = 0x07;
    let f = setup(bus, state);

    assert_eq!(get(&f.client, "Version").str(), Some(EARPORT_VERSION));
    assert_eq!(get(&f.client, "Connected").get::<bool>(), Some(true));
    assert_eq!(get(&f.client, "DeviceName").str(), Some("My AirPods"));
    assert_eq!(get(&f.client, "DeviceModel").str(), Some("AirPods Pro 3"));
    assert_eq!(get(&f.client, "DisplayName").str(), Some("AirPods Pro 3"));
    assert_eq!(get(&f.client, "SupportsANC").get::<bool>(), Some(true));
    assert_eq!(get(&f.client, "SupportsAdaptive").get::<bool>(), Some(true));
    assert_eq!(get(&f.client, "IsHeadphones").get::<bool>(), Some(false));
    assert_eq!(get(&f.client, "BatteryLeft").get::<i32>(), Some(85));
    assert_eq!(get(&f.client, "BatteryRight").get::<i32>(), Some(82));
    assert_eq!(get(&f.client, "BatteryCase").get::<i32>(), Some(-1));
    assert_eq!(get(&f.client, "ChargingLeft").get::<bool>(), Some(true));
    assert_eq!(get(&f.client, "ChargingRight").get::<bool>(), Some(false));
    assert_eq!(
        get(&f.client, "ListeningTimeRemaining").get::<i32>(),
        Some(270)
    );
    assert_eq!(get(&f.client, "NoiseControlMode").str(), Some("anc"));
    assert_eq!(get(&f.client, "LeftInEar").get::<bool>(), Some(true));
    assert_eq!(get(&f.client, "EarPauseMode").get::<i32>(), Some(1));
    assert_eq!(get(&f.client, "AudioSource").str(), Some(""));

    let settings = get(&f.client, "Settings");
    let dict = glib::VariantDict::new(Some(&settings));
    assert_eq!(settings.n_children(), 2);
    assert_eq!(dict.lookup::<bool>("OneBudANC").unwrap(), Some(true));
    assert_eq!(dict.lookup::<i32>("PressSpeed").unwrap(), Some(2));

    /* Not seen nearby: empty */
    assert_eq!(get(&f.client, "NearbyBattery").n_children(), 0);

    /* All properties of the XML, 36 */
    let all = call(
        &f.client,
        PROPS,
        "GetAll",
        Some((DBUS_INTERFACE_NAME,).to_variant()),
    )
    .unwrap();
    assert_eq!(all.child_value(0).n_children(), 36);

    teardown(f);
}

fn test_nearby_battery(bus: &str) {
    let state = AirPodsState {
        nearby_valid: true,
        nearby_left: 90,
        nearby_right: 88,
        nearby_case: -1,
        case_advert_level: 40,
        case_advert_charging: true,
        nearby_host: Some("none".into()),
        nearby_in_case: true,
        nearby_lid_open: true,
        ..Default::default()
    };
    let f = setup(bus, state);

    let nearby = get(&f.client, "NearbyBattery");
    let keys: Vec<String> = nearby
        .iter()
        .map(|e| e.child_value(0).str().unwrap().to_owned())
        .collect();
    assert_eq!(
        keys,
        [
            "Left",
            "Right",
            "Case",
            "LeftCharging",
            "RightCharging",
            "CaseCharging",
            "Host",
            "Name",
            "Headphones",
            "LidOpen"
        ]
    );
    let dict = glib::VariantDict::new(Some(&nearby));
    assert_eq!(dict.lookup::<i32>("Case").unwrap(), Some(40)); /* from the case's adverts */
    assert_eq!(dict.lookup::<bool>("CaseCharging").unwrap(), Some(true));
    assert_eq!(
        dict.lookup::<String>("Name").unwrap().as_deref(),
        Some("AirPods")
    );

    /* No pod in the case: the lid is unknown, left out */
    f.service.state().borrow_mut().nearby_in_case = false;
    let nearby = get(&f.client, "NearbyBattery");
    assert!(glib::VariantDict::new(Some(&nearby))
        .lookup_value("LidOpen", None)
        .is_none());

    teardown(f);
}

fn test_methods(bus: &str) {
    let mut state = AirPodsState::default();
    state.setting_announced[3] = true; /* PressSpeed */
    let f = setup(bus, state);

    let modes: Rc<RefCell<Vec<NoiseControlMode>>> = Rc::default();
    let sent = Rc::new(Cell::new(true));
    let settings: Rc<RefCell<Vec<(u8, u8)>>> = Rc::default();
    let name: Rc<RefCell<String>> = Rc::default();
    let (m, s, st, n) = (modes.clone(), sent.clone(), settings.clone(), name.clone());
    f.service.set_device_callbacks(DbusDeviceCallbacks {
        noise_control: Some(Box::new(move |mode| {
            m.borrow_mut().push(mode);
            s.get()
        })),
        setting: Some(Box::new(move |def, byte| {
            st.borrow_mut().push((def.id, byte));
            true
        })),
        display_name: Some(Box::new(move |v| *n.borrow_mut() = v.to_owned())),
        ..Default::default()
    });

    method(
        &f.client,
        "SetNoiseControlMode",
        Some(("ANC",).to_variant()),
    )
    .unwrap();
    method(
        &f.client,
        "SetNoiseControlMode",
        Some(("transparent",).to_variant()),
    )
    .unwrap();
    assert_eq!(
        *modes.borrow(),
        [NoiseControlMode::Anc, NoiseControlMode::Transparency]
    );

    sent.set(false);
    assert_err(
        method(
            &f.client,
            "SetNoiseControlMode",
            Some(("off",).to_variant()),
        ),
        "org.freedesktop.DBus.Error.Failed",
        "AirPods not connected",
    );
    assert_err(
        method(
            &f.client,
            "SetNoiseControlMode",
            Some(("loud",).to_variant()),
        ),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "Unknown noise control mode: loud",
    );

    /* No callback: the command fails */
    assert_err(
        method(
            &f.client,
            "SetConversationalAwareness",
            Some((true,).to_variant()),
        ),
        "org.freedesktop.DBus.Error.Failed",
        "AirPods not connected",
    );
    assert_err(
        method(
            &f.client,
            "SetAdaptiveNoiseLevel",
            Some((101,).to_variant()),
        ),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "from 0 to 100",
    );
    assert_err(
        method(&f.client, "SetEarPauseMode", Some((3,).to_variant())),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "Ear pause mode",
    );
    assert_err(
        method(
            &f.client,
            "SetListeningModes",
            Some((true, false, false, false).to_variant()),
        ),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "At least two",
    );

    /* SetSetting: unknown, wrong type, out of range, not announced, sent */
    let set = |k: &str, v: Variant| {
        method(
            &f.client,
            "SetSetting",
            Some(Variant::tuple_from_iter([
                k.to_variant(),
                Variant::from_variant(&v),
            ])),
        )
    };
    assert_err(
        set("Nope", true.to_variant()),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "Unknown setting: Nope",
    );
    assert_err(
        set("PressSpeed", true.to_variant()),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "Wrong value type for PressSpeed: expected i, got b",
    );
    assert_err(
        set("PressSpeed", 3i32.to_variant()),
        "org.freedesktop.DBus.Error.InvalidArgs",
        "Value out of range for PressSpeed: 3",
    );
    assert_err(
        set("OneBudANC", false.to_variant()),
        "org.freedesktop.DBus.Error.NotSupported",
        "Setting not available on these AirPods: OneBudANC",
    );
    set("PressSpeed", 1i32.to_variant()).unwrap();
    assert_eq!(*settings.borrow(), [(0x17, 1)]);

    method(&f.client, "SetDisplayName", Some(("Pods",).to_variant())).unwrap();
    assert_eq!(*name.borrow(), "Pods");

    /* Service options */
    let pause_mode = Rc::new(Cell::new(-1));
    let hd = Rc::new(Cell::new(false));
    let research: Rc<RefCell<Vec<u8>>> = Rc::default();
    let (p, h, r) = (pause_mode.clone(), hd.clone(), research.clone());
    f.service.set_service_callbacks(DbusServiceCallbacks {
        ear_pause_mode: Some(Box::new(move |m| p.set(m))),
        hd_mic: Some(Box::new(move |e| h.set(e))),
        research_send: Some(Box::new(move |d| {
            r.borrow_mut().extend_from_slice(d);
            true
        })),
        connect: Some(Box::new(|| false)),
        ..Default::default()
    });
    method(&f.client, "SetEarPauseMode", Some((2,).to_variant())).unwrap();
    assert_eq!(pause_mode.get(), 2);

    assert_err(
        method(&f.client, "SetHdMic", Some((true,).to_variant())),
        "org.freedesktop.DBus.Error.NotSupported",
        "Built without the HD microphone",
    );
    f.service.set_hd_mic(true, false);
    method(&f.client, "SetHdMic", Some((true,).to_variant())).unwrap();
    assert!(hd.get());
    assert_eq!(get(&f.client, "HdMicAvailable").get::<bool>(), Some(true));

    method(
        &f.client,
        "ResearchSend",
        Some((vec![1u8, 2, 3],).to_variant()),
    )
    .unwrap();
    assert_eq!(*research.borrow(), [1, 2, 3]);

    assert_err(
        method(&f.client, "Connect", None),
        "org.freedesktop.DBus.Error.Failed",
        "AirPods unknown or already connected",
    );
    assert_err(
        method(&f.client, "ClaimAudio", None),
        "org.freedesktop.DBus.Error.Failed",
        "AirPods not connected",
    );

    teardown(f);
}

/* SetRecording(true) from a client that then leaves: recording ends */
fn test_recording_client_gone(bus: &str) {
    let f = setup(bus, AirPodsState::default());
    let recording: Rc<RefCell<Vec<bool>>> = Rc::default();
    let r = recording.clone();
    f.service.set_service_callbacks(DbusServiceCallbacks {
        recording: Some(Box::new(move |v| r.borrow_mut().push(v))),
        ..Default::default()
    });

    let other = gio::DBusConnection::for_address_sync(
        bus,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap();
    method(&other, "SetRecording", Some((true,).to_variant())).unwrap();
    assert_eq!(*recording.borrow(), [true]);
    other.close_sync(gio::Cancellable::NONE).unwrap();
    assert!(wait_for(|| recording.borrow().len() == 2));
    assert_eq!(*recording.borrow(), [true, false]);

    /* Said false by itself: no watch left */
    method(&f.client, "SetRecording", Some((true,).to_variant())).unwrap();
    method(&f.client, "SetRecording", Some((false,).to_variant())).unwrap();
    assert_eq!(*recording.borrow(), [true, false, true, false]);

    teardown(f);
}

fn test_signals(bus: &str) {
    let f = setup(bus, AirPodsState::default());
    let received: Rc<RefCell<Vec<(String, Variant)>>> = Rc::default();
    let r = received.clone();
    let _sub = f.client.subscribe_to_signal(
        Some(DBUS_SERVICE_NAME),
        None,
        None,
        Some(DBUS_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |s| {
            r.borrow_mut()
                .push((s.signal_name.to_owned(), s.parameters.clone()))
        },
    );
    /* The match rule must reach the bus before the signals */
    method(&f.client, "SetAutoConnect", Some((false,).to_variant())).unwrap();

    f.service.emit_battery_changed(80, 70, -1);
    f.service
        .emit_noise_control_changed(NoiseControlMode::Adaptive);
    f.service.emit_device_connected(Some("AA:BB"), None);
    f.service.emit_paused_for_sleep();
    f.service.emit_mute_microphone();
    f.service.set_auto_connect(true);
    assert!(wait_for(|| received.borrow().len() >= 6));

    let got = received.borrow();
    assert_eq!(got[0].0, "BatteryChanged");
    assert_eq!(got[0].1.get::<(i32, i32, i32)>(), Some((80, 70, -1)));
    assert_eq!(got[1].0, "NoiseControlModeChanged");
    assert_eq!(got[1].1.get::<(String,)>().unwrap().0, "adaptive");
    assert_eq!(got[2].0, "DeviceConnected");
    assert_eq!(
        got[2].1.get::<(String, String)>(),
        Some(("AA:BB".into(), "".into()))
    );
    assert_eq!(got[3].0, "PausedForSleep");
    assert_eq!(got[4].0, "MuteMicrophone");
    assert_eq!(got[5].0, "PropertiesChanged");
    let (iface, changed, invalidated) = got[5]
        .1
        .get::<(String, glib::VariantDict, Vec<String>)>()
        .unwrap();
    assert_eq!(iface, DBUS_INTERFACE_NAME);
    assert_eq!(changed.lookup::<bool>("AutoConnect").unwrap(), Some(true));
    assert!(invalidated.is_empty());
    drop(got);

    teardown(f);
}

/* The XML is the C daemon's, as clients see it */
fn test_introspection(bus: &str) {
    let f = setup(bus, AirPodsState::default());
    let xml = call(
        &f.client,
        "org.freedesktop.DBus.Introspectable",
        "Introspect",
        None,
    )
    .unwrap()
    .child_value(0)
    .str()
    .unwrap()
    .to_owned();
    let remote = gio::DBusNodeInfo::for_xml(&xml).unwrap();
    let remote = remote.lookup_interface(DBUS_INTERFACE_NAME).unwrap();
    let local = gio::DBusNodeInfo::for_xml(introspection_xml()).unwrap();
    let local = local.lookup_interface(DBUS_INTERFACE_NAME).unwrap();
    for m in [
        "SetNoiseControlMode",
        "SetSetting",
        "ResearchSend",
        "SetRecording",
        "Connect",
        "ClaimAudio",
    ] {
        assert!(remote.lookup_method(m).is_some(), "{m}");
    }
    for s in [
        "DeviceConnected",
        "BatteryChanged",
        "MuteMicrophone",
        "MicrophoneMuted",
        "PausedForSleep",
    ] {
        assert!(remote.lookup_signal(s).is_some(), "{s}");
    }
    assert!(local.lookup_property("NearbyBattery").is_some());
    assert!(remote.lookup_property("Settings").is_some());
    assert!(
        xml.contains("<property type=\"a{sv}\" name=\"Settings\" access=\"read\">"),
        "{xml}"
    );
    teardown(f);
}

#[test]
fn dbus_service_basic() {
    let _ = env_logger::builder().is_test(true).try_init();
    let test_bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    test_bus.up();
    let bus = test_bus.bus_address().unwrap().to_string();

    #[allow(clippy::type_complexity)]
    let cases: &[(&str, fn(&str))] = &[
        ("/dbus-basic/properties", test_properties),
        ("/dbus-basic/nearby-battery", test_nearby_battery),
        ("/dbus-basic/methods", test_methods),
        (
            "/dbus-basic/recording-client-gone",
            test_recording_client_gone,
        ),
        ("/dbus-basic/signals", test_signals),
        ("/dbus-basic/introspection", test_introspection),
    ];
    for (name, case) in cases {
        eprintln!("{name}");
        case(&bus);
    }
    test_bus.down();
}
