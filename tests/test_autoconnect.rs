//! Port of daemon/tests/test_autoconnect.c: automatic connection from BLE
//! adverts, against a fake org.bluez (support/fake_bluez.rs), with the
//! delays shortened as in meson.build (scan every 300 ms for 100 ms, every
//! 150 ms while in use, playback window 150 ms, cooldown 250 ms, case refresh
//! 500 ms). The keys are the Bluetooth spec's sample IRK and a made-up
//! encryption key (the real one is a secret).

#[path = "support/fake_bluez.rs"]
mod fake_bluez;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/wait.rs"]
mod wait;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use fake_bluez::FAKE_ADAPTER_PATH;
use glib::prelude::*;
use glib::{Variant, VariantTy};
use rustpods::aes128::aes128_encrypt_block;
use rustpods::airpods_state::AirPodsModel;
use rustpods::autoconnect::{AutoConnect, AutoConnectTimings};
use rustpods::ble_proximity::{
    ProximityBattery, APPLE_COMPANY_ID, PROXIMITY_CONN_CALL, PROXIMITY_CONN_DISCONNECTED,
    PROXIMITY_CONN_IDLE, PROXIMITY_CONN_MUSIC,
};
use rustpods::config::set_config_dir_override;
use wait::wait_for;

const AIRPODS: &str = "00:00:00:00:00:0A";
/// Resolves with the IRK below (Core Spec Vol 3 Part H D.7)
const AIRPODS_RPA: &str = "70:81:94:0D:FB:AA";
const SCAN_INTERVAL: u64 = 300;
const SCAN_BURST: u64 = 100;
const PLAYBACK_WINDOW: u64 = 150;
const COOLDOWN: u64 = 250;
const CASE_REFRESH: u64 = 500;
/// Not seen for 2.2 refresh periods: gone (CASE_TIMEOUT_MS)
const CASE_TIMEOUT: u64 = 2 * CASE_REFRESH + CASE_REFRESH * 6 / 5;
const CASE_ADDRESS: &str = "00:00:00:00:00:0C";
const OTHER_CASE_ADDRESS: &str = "00:00:00:00:00:0D";

const TIMINGS: AutoConnectTimings = AutoConnectTimings {
    scan_interval_ms: SCAN_INTERVAL as u32,
    scan_burst_ms: SCAN_BURST as u32,
    in_use_scan_interval_ms: 150,
    playback_window_ms: PLAYBACK_WINDOW as u32,
    cooldown_ms: COOLDOWN as u32,
    case_refresh_ms: CASE_REFRESH as u32,
};

const IRK_MSB: [u8; 16] = [
    0xec, 0x02, 0x34, 0xa3, 0x57, 0xc8, 0xad, 0x05, 0x34, 0x10, 0x10, 0xa6, 0x0a, 0x39, 0x7d, 0x9b,
];
const ENC_KEY: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

/* Proximity advert of AirPods Pro 2 USB-C (layout of a captured one,
 * test_ble_proximity.c), with its status and connection state */
const STATUS_IN_EAR: u8 = 0x22;
const STATUS_IN_CASE: u8 = 0x24;

fn manufacturer_data(data: &[u8]) -> Variant {
    let bytes = Variant::array_from_fixed_array(data);
    Variant::array_from_iter_with_type(
        VariantTy::new("{qv}").unwrap(),
        [Variant::from_dict_entry(
            &APPLE_COMPANY_ID.to_variant(),
            &bytes.to_variant(),
        )],
    )
}

/// The last 16 bytes: the battery, encrypted when `battery` is given
fn advert_with_battery(status: u8, connection_state: u8, battery: Option<&[u8; 16]>) -> Variant {
    let mut data = [0u8; 27];
    data[..11].copy_from_slice(&[
        0x07, 0x19, 0x01, 0x24, 0x20, 0x00, 0x43, 0x8f, 0x11, 0x00, 0x00,
    ]);
    data[5] = status;
    data[10] = connection_state;
    if let Some(battery) = battery {
        let enc = aes128_encrypt_block(&ENC_KEY, battery);
        data[27 - 16..].copy_from_slice(&enc);
    }
    manufacturer_data(&data)
}

fn advert(status: u8, connection_state: u8) -> Variant {
    advert_with_battery(status, connection_state, None)
}

/// The case's own advert (layout of test_ble_proximity.c), at `level` %
fn case_advert(key: &[u8; 16], level: u8, charging: bool) -> Variant {
    let mut plain = [0u8; 16];
    plain[..8].copy_from_slice(&[
        0x10,
        0x20,
        0x0E,
        (if charging { 0x80 } else { 0 }) | level,
        0xFF,
        0xFF,
        0x50,
        0x01,
    ]);
    let mut data = [0u8; 23];
    data[..7].copy_from_slice(&[0x12, 0x02, 0x64, 0x00, 0x07, 0x11, 0x06]);
    data[7..].copy_from_slice(&aes128_encrypt_block(key, &plain));
    manufacturer_data(&data)
}

/// What the callbacks reported
#[derive(Default)]
struct Seen {
    nearby_calls: i32,
    nearby_gone: bool,
    battery: ProximityBattery,
    case_calls: i32,
    case_level: i32,
    case_charging: bool,
}

thread_local! {
    static RPA_PATH: RefCell<String> = const { RefCell::new(String::new()) };
    static IN_USE_ANSWER: Cell<bool> = const { Cell::new(false) };
}

fn rpa_path() -> String {
    RPA_PATH.with(|p| p.borrow().clone())
}

fn send_advert(status: u8, connection_state: u8) {
    fake_bluez::set(
        &rpa_path(),
        "ManufacturerData",
        advert(status, connection_state),
        true,
    );
    fake_bluez::run(20);
}

fn autoconnect_ready_seen(enabled: bool, seen: Option<&Rc<RefCell<Seen>>>) -> AutoConnect {
    fake_bluez::reset();
    fake_bluez::add_device(AIRPODS, "AirPods", true, false, false);
    let path = fake_bluez::add_device(AIRPODS_RPA, "", false, false, false);
    RPA_PATH.with(|p| *p.borrow_mut() = path);

    let mut irk = [0u8; 16];
    for i in 0..16 {
        irk[i] = IRK_MSB[15 - i];
    }
    let (nearby, case): (
        Option<rustpods::autoconnect::AutoConnectNearbyCallback>,
        Option<rustpods::autoconnect::AutoConnectCaseCallback>,
    ) = match seen {
        Some(seen) => {
            let (s1, s2) = (seen.clone(), seen.clone());
            (
                Some(Box::new(
                    move |battery: Option<&ProximityBattery>, _info| {
                        let mut seen = s1.borrow_mut();
                        seen.nearby_calls += 1;
                        seen.nearby_gone = battery.is_none();
                        if let Some(b) = battery {
                            seen.battery = *b;
                        }
                    },
                )),
                Some(Box::new(move |level, charging| {
                    let mut seen = s2.borrow_mut();
                    seen.case_calls += 1;
                    seen.case_level = level;
                    seen.case_charging = charging;
                })),
            )
        }
        None => (None, None),
    };
    let ac = AutoConnect::with_timings(enabled, nearby, case, TIMINGS);
    ac.set_irk(AIRPODS, &irk);
    ac.start();
    fake_bluez::sync();
    assert_eq!(fake_bluez::wait_calls("StartDiscovery", 1), 1);
    ac
}

fn autoconnect_ready(enabled: bool) -> AutoConnect {
    autoconnect_ready_seen(enabled, None)
}

fn computer_in_use() -> Option<rustpods::autoconnect::AutoConnectInUseCallback> {
    Some(Box::new(|| IN_USE_ANSWER.with(|a| a.get())))
}

fn set_in_use(answer: bool) {
    IN_USE_ANSWER.with(|a| a.set(answer));
}

/* No advert: short scans, at intervals */
fn test_scan_cycle() {
    let ac = autoconnect_ready(true);

    fake_bluez::run(SCAN_BURST / 2);
    assert_eq!(fake_bluez::calls("StopDiscovery"), 0);
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 1), 1);
    fake_bluez::run(SCAN_INTERVAL - SCAN_BURST - 50);
    assert_eq!(fake_bluez::calls("StartDiscovery"), 1);
    assert_eq!(fake_bluez::wait_calls("StartDiscovery", 2), 2);
    assert_eq!(ac.get_address().as_deref(), Some(AIRPODS));
}

/* Seen: the scan ends at once */
fn test_scan_ends_early() {
    let _ac = autoconnect_ready(true);

    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_DISCONNECTED);
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 1), 1);
    assert_eq!(fake_bluez::calls("Connect"), 0);
}

/* Just opened, the case still reads closed at first: the scan goes on
 * until it reads open */
fn test_scan_waits_for_lid() {
    let mut data = [0u8; 27];
    data[..11].copy_from_slice(&[
        0x07,
        0x19,
        0x01,
        0x24,
        0x20,
        STATUS_IN_CASE,
        0x43,
        0x8f,
        0x19,
        0x00,
        0x00,
    ]);
    let start = glib::monotonic_time();
    let _ac = autoconnect_ready(true);

    fake_bluez::set(
        &rpa_path(),
        "ManufacturerData",
        manufacturer_data(&data),
        true,
    );
    fake_bluez::run(SCAN_BURST / 2);
    /* On a slow machine, the scan may be over by itself */
    let stops = fake_bluez::calls("StopDiscovery");
    if glib::monotonic_time() - start < SCAN_BURST as i64 * 1000 {
        assert_eq!(stops, 0);
    }
    data[8] = 0x12;
    fake_bluez::set(
        &rpa_path(),
        "ManufacturerData",
        manufacturer_data(&data),
        true,
    );
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 1), 1);
}

/* Each scan ends at the first advert, and adverts in between are not
 * looked at: one advert per scan */
fn wait_next_scan() {
    let starts = fake_bluez::calls("StartDiscovery");
    assert_eq!(
        fake_bluez::wait_calls("StartDiscovery", starts + 1),
        starts + 1
    );
}

/* Put in the ears while free: connected, then not again too soon */
fn test_ears() {
    let ac = autoconnect_ready(true);

    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_DISCONNECTED);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_DISCONNECTED);
    assert_eq!(fake_bluez::wait_calls("Connect", 1), 1);

    /* Failed (still free): playback starting here does not insist yet */
    /* Scanning from now on, or already */
    ac.on_playback_started();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_DISCONNECTED);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 1);

    /* After the cooldown it does */
    fake_bluez::run(COOLDOWN);
    /* Scanning from now on, or already */
    ac.on_playback_started();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_DISCONNECTED);
    assert_eq!(fake_bluez::wait_calls("Connect", 2), 2);
}

/* Already in the ears when first seen (disconnected by hand), or put in
 * while in use elsewhere, or with the option off: left alone */
fn test_ears_left_alone() {
    let ac = autoconnect_ready(true);
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_DISCONNECTED);
    wait_next_scan();
    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_DISCONNECTED);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_MUSIC);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 0);
    drop(ac);

    let _ac = autoconnect_ready(false);
    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_DISCONNECTED);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_DISCONNECTED);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 0);
}

/* Put in while connected to an idle iPhone: taken only if this computer
 * is in use (playing, or used just now), like on a Mac */
fn test_ears_in_use() {
    let ac = autoconnect_ready(true);
    ac.set_in_use_callback(computer_in_use());

    set_in_use(false);
    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_IDLE);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 0);

    set_in_use(true);
    wait_next_scan();
    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_IDLE);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    assert_eq!(fake_bluez::wait_calls("Connect", 1), 1);

    /* Never from a device playing or in a call */
    fake_bluez::run(COOLDOWN);
    wait_next_scan();
    send_advert(STATUS_IN_CASE, PROXIMITY_CONN_MUSIC);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_MUSIC);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 1);

    set_in_use(false);
}

/* Not seen while in their closed case, then first seen in the ears: put
 * in. Seen in the ears right after leaving here: disconnected by hand. */
fn test_back_after_away() {
    let ac = autoconnect_ready(true);
    ac.set_in_use_callback(computer_in_use());
    set_in_use(true);

    ac.set_airpods_connected(true, None);
    ac.set_airpods_connected(false, None);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 0);

    ac.set_airpods_connected(true, None);
    ac.set_airpods_connected(false, None);
    fake_bluez::run(2 * SCAN_INTERVAL + SCAN_INTERVAL / 2 + 100);
    wait_next_scan();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    assert_eq!(fake_bluez::wait_calls("Connect", 1), 1);

    set_in_use(false);
}

/* In use: looked for at every tick (IN_USE_SCAN_INTERVAL) instead of
 * every SCAN_INTERVAL */
fn test_scan_in_use() {
    let ac = autoconnect_ready(true);
    ac.set_in_use_callback(computer_in_use());

    set_in_use(true);
    let starts = fake_bluez::calls("StartDiscovery");
    fake_bluez::run(SCAN_INTERVAL - 50);
    assert!(fake_bluez::calls("StartDiscovery") > starts);

    set_in_use(false);
}

/* Playback starts here, AirPods in the ears and idle: connected */
fn test_playback() {
    let ac = autoconnect_ready(true);
    fake_bluez::wait_calls("StopDiscovery", 1);

    ac.on_playback_started();
    assert_eq!(fake_bluez::wait_calls("StartDiscovery", 2), 2);
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    assert_eq!(fake_bluez::wait_calls("Connect", 1), 1);
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 2), 2);
}

/* Playing on another device: waits for a pause until the window ends */
fn test_playback_busy() {
    let ac = autoconnect_ready(true);
    fake_bluez::wait_calls("StopDiscovery", 1);

    ac.on_playback_started();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_MUSIC);
    fake_bluez::run(PLAYBACK_WINDOW / 2);
    assert_eq!(fake_bluez::calls("StopDiscovery"), 1);
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 2), 2);
    assert_eq!(fake_bluez::calls("Connect"), 0);

    /* Paused within the window: connected */
    ac.on_playback_started();
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_MUSIC);
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    assert_eq!(fake_bluez::wait_calls("Connect", 1), 1);
}

/* The option turned off while waiting: nothing happens */
fn test_playback_disabled() {
    let ac = autoconnect_ready(true);

    ac.on_playback_started();
    ac.set_enabled(false);
    send_advert(STATUS_IN_EAR, PROXIMITY_CONN_IDLE);
    fake_bluez::run(30);
    assert_eq!(fake_bluez::calls("Connect"), 0);
}

/* Connected here: no scan, nothing to connect */
fn test_connected_here() {
    let ac = autoconnect_ready(true);

    ac.set_airpods_connected(true, Some(FAKE_ADAPTER_PATH));
    assert_eq!(fake_bluez::wait_calls("StopDiscovery", 1), 1);
    ac.on_playback_started();
    fake_bluez::run(SCAN_INTERVAL + 50);
    assert_eq!(fake_bluez::calls("StartDiscovery"), 1);
    assert_eq!(fake_bluez::calls("Connect"), 0);
}

/* Battery of the AirPods on another device, decrypted with their key; gone
 * once they stop advertising */
fn test_nearby_battery() {
    let seen = Rc::new(RefCell::new(Seen::default()));
    let ac = autoconnect_ready_seen(false, Some(&seen));
    ac.set_enc(AIRPODS, &ENC_KEY);

    /* Left pod primary: [?] [left 80 %] [right 70 %, charging] [case unknown] */
    let mut battery = [0u8; 16];
    battery[..4].copy_from_slice(&[0x00, 80, 0x80 | 70, 0x7F]);
    /* Sent again: on a slow machine, the scan may be over before the first */
    for _ in 0..100 {
        if seen.borrow().nearby_calls != 0 {
            break;
        }
        fake_bluez::set(
            &rpa_path(),
            "ManufacturerData",
            advert_with_battery(STATUS_IN_EAR, PROXIMITY_CONN_MUSIC, Some(&battery)),
            true,
        );
        fake_bluez::run(20);
    }
    {
        let s = seen.borrow();
        assert_eq!(s.nearby_calls, 1);
        assert!(!s.nearby_gone);
        assert_eq!(s.battery.left, 80);
        assert!(!s.battery.left_charging);
        assert_eq!(s.battery.right, 70);
        assert!(s.battery.right_charging);
        assert_eq!(s.battery.case_level, -1);
    }

    assert!(wait_for(|| seen.borrow().nearby_gone));
}

/* The case's battery from its own adverts, also while the AirPods are
 * connected here; another case is ignored, and silence means gone */
fn test_case() {
    let seen = Rc::new(RefCell::new(Seen::default()));
    let other_key = [0u8; 16];
    let ac = autoconnect_ready_seen(false, Some(&seen));
    let case_path = fake_bluez::add_device(CASE_ADDRESS, "", false, false, false);
    let other_path = fake_bluez::add_device(OTHER_CASE_ADDRESS, "", false, false, false);

    ac.set_airpods_connected(true, Some(FAKE_ADAPTER_PATH));
    ac.set_model(AirPodsModel::Pro2Usbc as u16);
    /* The key makes the case worth a scan */
    let starts = fake_bluez::calls("StartDiscovery");
    ac.set_enc(AIRPODS, &ENC_KEY);
    assert_eq!(
        fake_bluez::wait_calls("StartDiscovery", starts + 1),
        starts + 1
    );

    fake_bluez::set(
        &other_path,
        "ManufacturerData",
        case_advert(&other_key, 30, false),
        true,
    );
    fake_bluez::run(30);
    assert_eq!(seen.borrow().case_calls, 0);

    fake_bluez::set(
        &case_path,
        "ManufacturerData",
        case_advert(&ENC_KEY, 49, true),
        true,
    );
    wait_for(|| seen.borrow().case_calls >= 1);
    {
        let s = seen.borrow();
        assert_eq!(s.case_calls, 1);
        assert_eq!(s.case_level, 49);
        assert!(s.case_charging);
    }

    fake_bluez::run(CASE_TIMEOUT);
    wait_for(|| seen.borrow().case_level == -1);
    assert_eq!(seen.borrow().case_level, -1);
    assert_eq!(seen.borrow().case_calls, 2);
}

/// Small xorshift PRNG standing in for g_test_rand_* (seed: AUTOCONNECT_SEED)
struct Rand(u64);

impl Rand {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, begin: u64, end: u64) -> u64 {
        begin + self.next() % (end - begin)
    }
    fn bit(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

/* Events in any order: never a connection while connected here or with
 * the option off, never two within the cooldown, and no scan left running
 * once connected here. Replay with AUTOCONNECT_SEED. */
fn test_storm() {
    let seed = std::env::var("AUTOCONNECT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| (glib::real_time() as u64) | 1);
    eprintln!("# storm seed: AUTOCONNECT_SEED={}", seed);
    let mut rand = Rand(seed);

    let ac = autoconnect_ready(true);
    let (mut enabled, mut connected) = (true, false);
    let mut last_connect: i64 = 0;
    let mut connects = 0;
    let states = [
        PROXIMITY_CONN_DISCONNECTED,
        PROXIMITY_CONN_IDLE,
        PROXIMITY_CONN_MUSIC,
        PROXIMITY_CONN_CALL,
    ];

    for i in 1..=300 {
        /* Weighted so that adverts often come while a scan is running */
        match rand.range(0, 10) {
            0 | 9 => ac.on_playback_started(),
            1 | 8 => {
                enabled = rand.bit();
                ac.set_enabled(enabled);
            }
            2 => {
                connected = rand.range(0, 4) == 0;
                ac.set_airpods_connected(connected, Some(FAKE_ADAPTER_PATH));
            }
            _ => {
                let status = if rand.bit() {
                    STATUS_IN_EAR
                } else {
                    STATUS_IN_CASE
                };
                send_advert(status, states[rand.range(0, states.len() as u64) as usize]);
            }
        }
        fake_bluez::run(rand.range(0, 20));
        /* A Connect decided at this step has arrived */
        fake_bluez::sync();

        let now_connects = fake_bluez::calls("Connect");
        if now_connects > connects {
            assert_eq!(now_connects, connects + 1, "seed {}", seed);
            assert!(enabled, "seed {}", seed);
            assert!(!connected, "seed {}", seed);
            let now = glib::monotonic_time();
            /* The call arrived after it was decided: a little slack */
            assert!(
                last_connect == 0 || now - last_connect >= (COOLDOWN as i64 - 50) * 1000,
                "seed {}",
                seed
            );
            last_connect = now;
            connects = now_connects;
        }

        if i % 50 == 0 {
            connected = true;
            ac.set_airpods_connected(true, Some(FAKE_ADAPTER_PATH));
            fake_bluez::run(50);
            assert_eq!(
                fake_bluez::calls("StartDiscovery"),
                fake_bluez::calls("StopDiscovery"),
                "seed {}",
                seed
            );
        }
    }
}

/* The cases share the fake bus and the default main context: in sequence */
#[test]
fn autoconnect() {
    log_capture::init();
    fake_bluez::start();

    let cases: &[(&str, fn())] = &[
        ("/autoconnect/scan-cycle", test_scan_cycle),
        ("/autoconnect/scan-ends-early", test_scan_ends_early),
        ("/autoconnect/scan-waits-for-lid", test_scan_waits_for_lid),
        ("/autoconnect/ears", test_ears),
        ("/autoconnect/ears-left-alone", test_ears_left_alone),
        ("/autoconnect/ears-in-use", test_ears_in_use),
        ("/autoconnect/scan-in-use", test_scan_in_use),
        ("/autoconnect/back-after-away", test_back_after_away),
        ("/autoconnect/playback", test_playback),
        ("/autoconnect/playback-busy", test_playback_busy),
        ("/autoconnect/playback-disabled", test_playback_disabled),
        ("/autoconnect/connected-here", test_connected_here),
        ("/autoconnect/nearby-battery", test_nearby_battery),
        ("/autoconnect/case", test_case),
        ("/autoconnect/storm", test_storm),
    ];
    for (name, case) in cases {
        eprintln!("# {}", name);
        log_capture::clear();
        /* The keys are saved in the configuration: a fresh one per case
         * (G_TEST_OPTION_ISOLATE_DIRS) */
        let dir = tempfile::tempdir().unwrap();
        set_config_dir_override(Some(dir.path().to_path_buf()));
        case();
        log_capture::assert_no_warnings();
    }

    fake_bluez::stop();
    set_config_dir_override(None);
}
