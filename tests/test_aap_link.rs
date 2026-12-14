//! Port of daemon/tests/test_aap_link.c: AAP link tests over a fake
//! Bluetooth transport (support/fake_bluetooth.rs), with delays shortened
//! (as meson.build does with -D flags): handshake, send queue, notification
//! retries, silent re-open, reconnection backoff.

#[path = "support/fake_bluetooth.rs"]
mod fake_bt;
#[path = "support/wait.rs"]
mod wait;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use glib::ControlFlow;
use rustpods::aap_link::{AapLink, AapLinkCallbacks, AapLinkTimings};
use rustpods::aap_protocol::{
    AapPacket, AAP_PKT_HANDSHAKE, AAP_PKT_REQUEST_NOTIFICATIONS, AAP_PKT_REQUEST_PROXIMITY_KEYS,
    AAP_PKT_SET_FEATURES,
};
use wait::wait_for;

// Same values as passed by meson.build
const GAP_MS: u64 = 2;
const RETRY_MS: u64 = 20;
const RECONNECT_MS: u64 = 10;
const SILENT_MS: u64 = 30;
const WATCHDOG_MS: u64 = 600;

const ADDRESS: &str = "00:11:22:33:44:55";

fn test_timings() -> AapLinkTimings {
    AapLinkTimings {
        send_gap_ms: 2,
        handshake_delay_ms: 4,
        notif_retry_interval_ms: 20,
        reconnect_base_delay_ms: 10,
        silent_reconnect_delay_ms: 30,
        proximity_keys_delay_ms: 30,
        watchdog_silence_ms: 600,
        watchdog_probe_timeout_ms: 50,
        watchdog_check_ms: 10,
    }
}

/// Battery packet from AirPods Pro 2 USB-C, both pods in the ears
const BATTERY: [u8; 22] = [
    0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 0x53, 0x02, 0x01, 0x02, 0x01, 0x53, 0x02,
    0x01, 0x08, 0x01, 0x00, 0x04, 0x01,
];

const FEATURES_ACK: [u8; 9] = [0x04, 0x00, 0x04, 0x00, 0x2B, 0x00, 0x01, 0x22, 0x00];

/// The default main context and the fake are shared: one test at a time
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Counts {
    connected: Cell<i32>,
    disconnected: Cell<i32>,
    batteries: Cell<i32>,
}

struct Fixture {
    counts: Rc<Counts>,
    link: Option<AapLink>,
    _guard: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Fixture {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_bt::reset();
        let counts = Rc::new(Counts::default());
        let (c1, c2, c3) = (counts.clone(), counts.clone(), counts.clone());
        let callbacks = AapLinkCallbacks {
            connected: Box::new(move |address, name| {
                assert_eq!(address, ADDRESS);
                assert_eq!(name, "AirPods Pro");
                c1.connected.set(c1.connected.get() + 1);
            }),
            disconnected: Box::new(move || c2.disconnected.set(c2.disconnected.get() + 1)),
            packet: Box::new(move |packet| {
                if matches!(packet, AapPacket::Battery(_)) {
                    c3.batteries.set(c3.batteries.get() + 1);
                }
            }),
        };
        let link = AapLink::with_transport(callbacks, fake_bt::factory(), test_timings());
        Fixture {
            counts,
            link: Some(link),
            _guard: guard,
        }
    }

    fn link(&self) -> &AapLink {
        self.link.as_ref().unwrap()
    }

    fn connected(&self) -> i32 {
        self.counts.connected.get()
    }
    fn disconnected(&self) -> i32 {
        self.counts.disconnected.get()
    }
    fn batteries(&self) -> i32 {
        self.counts.batteries.get()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.link = None;
        // Leave nothing pending for the next test
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
    }
}

/// Run the main loop until the condition holds (or fail after a second)
fn run_until(mut cond: impl FnMut() -> bool) {
    let ctx = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !cond() {
        assert!(Instant::now() < deadline, "condition not reached in time");
        ctx.iteration(false);
        std::thread::sleep(Duration::from_micros(500));
    }
}

/// Let the link's timers run for a while
fn run_for(ms: u64) {
    let done = Rc::new(Cell::new(false));
    let d = done.clone();
    glib::timeout_add_local(Duration::from_millis(ms), move || {
        d.set(true);
        ControlFlow::Break
    });
    let ctx = glib::MainContext::default();
    while !done.get() {
        ctx.iteration(true);
    }
}

fn handshakes() -> usize {
    fake_bt::count_sent(&AAP_PKT_HANDSHAKE)
}
fn set_features() -> usize {
    fake_bt::count_sent(&AAP_PKT_SET_FEATURES)
}

fn assert_sent(index: usize, packet: &[u8]) {
    assert!(index < fake_bt::sent_len(), "packet {index} not sent");
    assert_eq!(fake_bt::sent_at(index).unwrap(), packet);
}

// ============================================================================
// Session start
// ============================================================================

#[test]
fn handshake() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    assert!(f.link().is_connected());
    assert_eq!(f.connected(), 1);

    // The AirPods get a moment before the handshake
    assert_eq!(fake_bt::sent_len(), 0);

    run_for(10 * GAP_MS);
    assert_sent(0, &AAP_PKT_HANDSHAKE);
    assert_sent(1, &AAP_PKT_SET_FEATURES);
    assert_sent(2, &AAP_PKT_REQUEST_NOTIFICATIONS);
}

#[test]
fn battery_stops_retries() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    assert_eq!(f.batteries(), 1);

    run_for(8 * RETRY_MS);
    assert_eq!(set_features(), 1);
    assert_eq!(fake_bt::connect_count(), 1);
}

/// Notification requests not sent right after SET_FEATURES: retries send
/// the pair, the reaction to the acknowledgement sends a request alone
fn lone_notif_requests() -> usize {
    let sent = fake_bt::sent();
    let mut count = 0;
    for i in 0..sent.len() {
        let is_request = sent[i] == AAP_PKT_REQUEST_NOTIFICATIONS;
        let after_features = i > 0 && sent[i - 1] == AAP_PKT_SET_FEATURES;
        if is_request && !after_features {
            count += 1;
        }
    }
    count
}

#[test]
fn features_ack_requests_again() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    run_for(5 * GAP_MS);
    assert_eq!(lone_notif_requests(), 0);

    // The request may have arrived before SET_FEATURES was processed
    fake_bt::receive(&FEATURES_ACK);
    run_for(5 * GAP_MS);
    assert_eq!(lone_notif_requests(), 1);

    // Not needed any more once notifications flow
    fake_bt::receive(&BATTERY);
    fake_bt::receive(&FEATURES_ACK);
    run_for(5 * GAP_MS);
    assert_eq!(lone_notif_requests(), 1);
}

#[test]
fn proximity_keys_requested() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    run_for(60);
    assert_eq!(fake_bt::count_sent(&AAP_PKT_REQUEST_PROXIMITY_KEYS), 1);
}

// ============================================================================
// Keeping the link useful
// ============================================================================

/// No battery: retries, then one silent re-open, hidden from clients
#[test]
fn silent_reopen() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    run_until(|| fake_bt::connect_count() == 2);
    run_for(10 * GAP_MS);

    assert_eq!(f.connected(), 1);
    assert_eq!(f.disconnected(), 0);
    assert_eq!(handshakes(), 2);
    // Handshake, 5 retries, handshake of the new link
    assert!(set_features() >= 7);

    // Only once per BlueZ connection
    run_for(12 * RETRY_MS);
    wait_for(|| fake_bt::connect_count() >= 2);
    assert_eq!(fake_bt::connect_count(), 2);
    assert_eq!(f.disconnected(), 0);
}

#[test]
fn silent_reopen_restores_battery() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    run_until(|| fake_bt::connect_count() == 2);

    fake_bt::receive(&BATTERY);
    run_for(10 * GAP_MS); // Handshake of the new link still queued
    let features = set_features();
    run_for(8 * RETRY_MS);
    assert_eq!(set_features(), features);
    assert_eq!(f.batteries(), 1);
}

// ============================================================================
// Reconnection
// ============================================================================

#[test]
fn refused_then_backoff() {
    let f = Fixture::new();

    fake_bt::set_refuse_connects(2);
    f.link().device_connected(ADDRESS, "AirPods Pro");
    assert_eq!(fake_bt::connect_count(), 1);
    assert!(!f.link().is_connected());

    // Retried after 10 ms, then 20 ms
    run_for(RECONNECT_MS + 5);
    wait_for(|| fake_bt::connect_count() >= 2);
    assert_eq!(fake_bt::connect_count(), 2);
    run_for(2 * RECONNECT_MS + 5);
    wait_for(|| fake_bt::connect_count() >= 3);
    assert_eq!(fake_bt::connect_count(), 3);

    assert!(f.link().is_connected());
    assert_eq!(f.connected(), 1);
}

#[test]
fn gives_up() {
    let f = Fixture::new();

    fake_bt::set_refuse_connects(100);
    f.link().device_connected(ADDRESS, "AirPods Pro");

    // 10 + 20 + 40 + 80 + 160 ms
    run_for(31 * RECONNECT_MS + 50);
    wait_for(|| fake_bt::connect_count() >= 6);
    assert_eq!(fake_bt::connect_count(), 6);
    run_for(20 * RECONNECT_MS);
    assert_eq!(fake_bt::connect_count(), 6);
    assert_eq!(f.connected(), 0);
}

/// L2CAP dropped while the AirPods are still connected to BlueZ
#[test]
fn peer_closes() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    fake_bt::peer_closes();
    assert_eq!(f.disconnected(), 1);

    run_for(RECONNECT_MS + 5);
    wait_for(|| fake_bt::connect_count() >= 2);
    assert_eq!(fake_bt::connect_count(), 2);
    assert_eq!(f.connected(), 2);
}

#[test]
fn bluez_disconnect() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    f.link().device_disconnected();
    assert_eq!(f.disconnected(), 1);
    assert!(!f.link().is_connected());

    run_for(5 * RECONNECT_MS);
    wait_for(|| fake_bt::connect_count() >= 1);
    assert_eq!(fake_bt::connect_count(), 1);
}

/// The silent re-open is refused: now the link is really down
#[test]
fn silent_reopen_refused() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::set_refuse_connects(100);
    run_until(|| fake_bt::connect_count() == 2);
    assert_eq!(f.disconnected(), 1);

    // Reported once, not again when BlueZ loses them
    f.link().device_disconnected();
    assert_eq!(f.disconnected(), 1);
}

/// The AirPods leave while the link is closed for the silent re-open:
/// clients still think they are connected, so it must be reported
#[test]
fn bluez_disconnect_during_reopen() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    run_until(|| !f.link().is_connected());
    assert_eq!(f.disconnected(), 0);

    f.link().device_disconnected();
    assert_eq!(f.disconnected(), 1);

    run_for(2 * SILENT_MS);
    wait_for(|| fake_bt::connect_count() >= 1);
    assert_eq!(fake_bt::connect_count(), 1);
}

// ============================================================================
// Send queue
// ============================================================================

#[test]
fn send_needs_link() {
    let f = Fixture::new();
    let anc = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00,
    ];

    assert!(!f.link().send(&anc));

    f.link().device_connected(ADDRESS, "AirPods Pro");
    assert!(f.link().send(&anc));
    run_for(10 * GAP_MS);
    assert_eq!(fake_bt::count_sent(&anc), 1);
}

/// Packets queued for a link that went down are not sent on the next one
#[test]
fn queue_cleared() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::peer_closes();
    assert_eq!(fake_bt::sent_len(), 0);

    run_for(RECONNECT_MS + 10 * GAP_MS);
    wait_for(|| fake_bt::connect_count() >= 2);
    assert_eq!(fake_bt::connect_count(), 2);
    assert_eq!(handshakes(), 1);
}

/// Stopping the service is not losing the AirPods
#[test]
fn free_is_silent() {
    let mut f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    f.link = None;
    assert_eq!(f.disconnected(), 0);

    // No timer left behind on the freed link
    run_for(10 * RETRY_MS);
}

// ============================================================================
// Watchdog
// ============================================================================

/// After a long silence the AirPods are asked again; they answer
#[test]
fn watchdog_probe_answered() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    run_until(|| set_features() == 2);

    fake_bt::receive(&BATTERY);
    run_for(200);
    wait_for(|| fake_bt::connect_count() >= 1);
    assert_eq!(fake_bt::connect_count(), 1);
    assert_eq!(f.disconnected(), 0);
}

/// No answer: another link took the notifications, re-open ours silently
#[test]
fn watchdog_reopens_deaf_link() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    run_until(|| fake_bt::connect_count() == 2);
    run_for(10 * GAP_MS); // Handshake of the new link

    assert_eq!(f.connected(), 1);
    assert_eq!(f.disconnected(), 0);
    assert_eq!(handshakes(), 2);
}

#[test]
fn watchdog_quiet_while_packets() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    for _ in 0..10 {
        fake_bt::receive(&BATTERY);
        run_for(WATCHDOG_MS / 4);
    }
    assert_eq!(set_features(), 1);
}

/// The re-opened link gets nothing either (another device keeps the
/// notifications): the watchdog stops there instead of fighting
#[test]
fn watchdog_no_fight() {
    let f = Fixture::new();

    f.link().device_connected(ADDRESS, "AirPods Pro");
    fake_bt::receive(&BATTERY);
    run_until(|| fake_bt::connect_count() == 2);

    let attempts = fake_bt::connect_count();
    run_for(3 * WATCHDOG_MS);
    // At most the one silent re-open of the notification retries
    assert!(fake_bt::connect_count() <= attempts + 1);
    assert_eq!(f.disconnected(), 0);
}
