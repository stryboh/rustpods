//! Port of daemon/src/autoconnect.c
//!
//! Automatic connection: watch the AirPods' BLE adverts while they are not
//! connected to this computer, and connect them when they are put in or when
//! playback starts here, unless another device is using them.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use glib::{ControlFlow, SourceId};
use log::info;

use crate::aap_protocol::AAP_PROXIMITY_KEY_SIZE;
use crate::airpods_state::AirPodsModel;
use crate::ble_proximity::{
    autoconnect_allowed, autoconnect_worth_waiting, proximity_address_matches,
    proximity_decrypt_battery, proximity_decrypt_case, proximity_parse, AutoConnectTrigger,
    ProximityBattery, ProximityInfo, PROXIMITY_CONN_IDLE,
};
use crate::ble_scanner::BleScanner;
use crate::bluez_monitor::{bluez_device_connect, bluez_device_path};
use crate::config::{
    config_load_proximity_enc, config_load_proximity_irk, config_save_proximity_enc,
    config_save_proximity_irk,
};

const DEFAULT_ADAPTER_PATH: &str = "/org/bluez/hci0";

/// Delays of the automatic connection. `Default` = production values; tests
/// shorten them (C: meson `-D` defines).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoConnectTimings {
    /// Scanning keeps bluetoothd, the system bus and the shell's Bluetooth
    /// code busy (measured: ~4% CPU for bluetoothd when continuous), but
    /// AirPods nearby answer within 0.5 s. So scan in short bursts that end
    /// at their first advert, and scan right away when playback starts.
    /// Don't insist when a connection attempt fails.
    pub scan_interval_ms: u32,
    pub scan_burst_ms: u32,
    /// While the computer is in use, AirPods put in should come quickly
    pub in_use_scan_interval_ms: u32,
    /// Long enough for AirPods paused on another device to report it (2-3 s)
    pub playback_window_ms: u32,
    pub cooldown_ms: u32,
    /// The case advertises every 2-16 s, less often than the pods: refresh
    /// it with a longer scan every minute, also while the AirPods are
    /// connected here (they don't know it once out of it). Less often when
    /// it was not found (left somewhere else). Every other scan cycle.
    pub case_refresh_ms: u32,
}

impl Default for AutoConnectTimings {
    fn default() -> Self {
        AutoConnectTimings {
            scan_interval_ms: 30000,
            scan_burst_ms: 3000,
            in_use_scan_interval_ms: 10000,
            playback_window_ms: 8000,
            cooldown_ms: 30000,
            case_refresh_ms: 50000,
        }
    }
}

impl AutoConnectTimings {
    /// Not seen for this long: away, or the keys changed
    fn nearby_timeout_ms(&self) -> i64 {
        let s = self.scan_interval_ms as i64;
        2 * s + s / 2
    }
    fn case_absent_retry_ms(&self) -> i64 {
        6 * self.case_refresh_ms as i64
    }
    fn case_burst_ms(&self) -> u32 {
        self.case_refresh_ms * 2 / 5
    }
    fn case_timeout_ms(&self) -> i64 {
        let c = self.case_refresh_ms as i64;
        2 * c + c * 6 / 5
    }
}

/// Battery of the AirPods while they are not connected to this computer (on
/// another device, or idle), with their model and what they do with their
/// current host; `None` when not seen for a while.
pub type AutoConnectNearbyCallback = Box<dyn Fn(Option<&ProximityBattery>, Option<&ProximityInfo>)>;

/// Battery of their charging case, from its own adverts, connected here or
/// not; level -1 when not seen for a while.
pub type AutoConnectCaseCallback = Box<dyn Fn(i32, bool)>;

/// Whether this computer is in use (something plays, or used just now):
/// AirPods put in then go to it even from an idle iPhone, like on a Mac, and
/// they are looked for more often. Never in use without it.
pub type AutoConnectInUseCallback = Box<dyn Fn() -> bool>;

#[derive(Default)]
struct State {
    enabled: bool,
    /// Connected to this computer
    airpods_connected: bool,

    adapter_path: String,
    /// AirPods the IRK belongs to
    irk_address: Option<String>,
    irk: [u8; AAP_PROXIMITY_KEY_SIZE],
    has_irk: bool,
    /// Decrypts the battery
    enc: [u8; AAP_PROXIMITY_KEY_SIZE],
    has_enc: bool,
    /// AirPodsModel, 0 until known
    model: u16,

    /// Last advert while not connected here
    nearby_seen_us: i64,
    /// Last advert of the case
    case_seen_us: i64,
    /// Last scan long enough for the case
    case_burst_us: i64,
    /// The current scan waits for the case
    case_burst_active: bool,
    /// The last one did not see it
    case_missed: bool,

    /// Periodic short scans
    scan_timer: Option<SourceId>,
    /// Last periodic scan for the pods
    pods_burst_us: i64,
    /// End of the current short scan
    burst_timer: Option<SourceId>,
    /// Waiting for an advert after playback started
    playback_window: Option<SourceId>,
    playback_pending: bool,
    /// Saw them in use while waiting
    playback_seen_busy: bool,
    prev_in_ear_known: bool,
    prev_in_ear: bool,
    /// Last advert of the pods, or when they left here
    pods_seen_us: i64,
    last_attempt_us: i64,
}

struct Inner {
    state: RefCell<State>,
    scanner: RefCell<Option<BleScanner>>,
    nearby_callback: Option<AutoConnectNearbyCallback>,
    case_callback: Option<AutoConnectCaseCallback>,
    in_use_callback: RefCell<Option<AutoConnectInUseCallback>>,
    timings: AutoConnectTimings,
}

/// Automatic connection (C `AutoConnect`). Dropping it stops everything.
pub struct AutoConnect {
    inner: Rc<Inner>,
}

fn now_us() -> i64 {
    glib::monotonic_time()
}

/// Whole seconds let GLib group the wakeups; tests shorten the delays
fn add_timeout(ms: u32, f: impl FnMut() -> ControlFlow + 'static) -> SourceId {
    if ms.is_multiple_of(1000) {
        glib::timeout_add_seconds_local(ms / 1000, f)
    } else {
        glib::timeout_add_local(std::time::Duration::from_millis(ms as u64), f)
    }
}

fn scanner_start(inner: &Inner) {
    if let Some(scanner) = inner.scanner.borrow().as_ref() {
        scanner.start();
    }
}

fn scanner_stop(inner: &Inner) {
    if let Some(scanner) = inner.scanner.borrow().as_ref() {
        scanner.stop();
    }
}

fn scanner_reset_filter(inner: &Inner) {
    if let Some(scanner) = inner.scanner.borrow().as_ref() {
        scanner.reset_filter();
    }
}

fn try_connect(inner: &Inner, reason: &str) {
    let now = now_us();
    let path = {
        let mut st = inner.state.borrow_mut();
        if st.last_attempt_us > 0
            && now - st.last_attempt_us < inner.timings.cooldown_ms as i64 * 1000
        {
            return;
        }
        st.last_attempt_us = now;
        bluez_device_path(&st.adapter_path, st.irk_address.as_deref().unwrap_or(""))
    };

    info!("Connecting to the AirPods automatically ({})", reason);
    bluez_device_connect(&path, |connected, error| {
        if !connected {
            info!("Automatic connection failed: {}", error.unwrap_or("(null)"));
        }
    });
}

fn in_use(inner: &Inner) -> bool {
    inner
        .in_use_callback
        .borrow()
        .as_ref()
        .is_some_and(|cb| cb())
}

fn case_wanted_st(st: &State) -> bool {
    st.has_enc && AirPodsModel::from_u16(st.model).has_ble_case()
}

fn case_wanted(inner: &Inner) -> bool {
    case_wanted_st(&inner.state.borrow())
}

fn ble_address_is_ours(inner: &Inner, address: &str, data: &[u8]) -> bool {
    let st = inner.state.borrow();
    (st.has_irk && proximity_address_matches(&st.irk, address))
        || (case_wanted_st(&st) && proximity_decrypt_case(&st.enc, data).is_some())
}

fn case_fresh(inner: &Inner) -> bool {
    let st = inner.state.borrow();
    st.case_seen_us > 0 && now_us() - st.case_seen_us < inner.timings.case_refresh_ms as i64 * 1000
}

/// Done with this scan: what it was for has been seen
fn maybe_stop_scan(inner: &Inner, pods_seen: bool) {
    let (pending, connected, case_burst_active) = {
        let st = inner.state.borrow();
        (
            st.playback_pending,
            st.airpods_connected,
            st.case_burst_active,
        )
    };
    if !pending && (pods_seen || connected) && (case_fresh(inner) || !case_burst_active) {
        scanner_stop(inner);
    }
}

fn on_case_advert(inner: &Inner, level: i32, charging: bool) {
    {
        let mut st = inner.state.borrow_mut();
        st.case_seen_us = now_us();
        st.case_missed = false;
    }
    if let Some(cb) = &inner.case_callback {
        cb(level, charging);
    }
    maybe_stop_scan(inner, false);
}

fn case_gone(inner: &Inner) {
    {
        let mut st = inner.state.borrow_mut();
        if st.case_seen_us == 0 {
            return;
        }
        st.case_seen_us = 0;
    }
    if let Some(cb) = &inner.case_callback {
        cb(-1, false);
    }
}

fn end_playback_wait(inner: &Inner) {
    let window = {
        let mut st = inner.state.borrow_mut();
        st.playback_pending = false;
        st.playback_window.take()
    };
    if let Some(id) = window {
        id.remove();
    }
    scanner_stop(inner);
}

/// Decide on playback started here, now that we know what the AirPods do
fn evaluate_playback_trigger(inner: &Inner, info: &ProximityInfo) {
    if autoconnect_allowed(info, AutoConnectTrigger::Playback) {
        end_playback_wait(inner);
        try_connect(inner, "playback started");
    } else if autoconnect_worth_waiting(info) {
        /* Maybe just paused on the other device: keep watching until the
         * end of the window */
        inner.state.borrow_mut().playback_seen_busy = true;
    } else {
        end_playback_wait(inner);
        info!(
            "{}",
            if info.in_ear {
                "Not connecting: the AirPods are in use by another device"
            } else {
                "Not connecting: the AirPods are not in the ears"
            }
        );
    }
}

fn on_ble_advert(inner: &Rc<Inner>, _address: &str, data: &[u8]) {
    let (wanted, enc) = {
        let st = inner.state.borrow();
        (case_wanted_st(&st), st.enc)
    };
    if wanted {
        if let Some((level, charging)) = proximity_decrypt_case(&enc, data) {
            on_case_advert(inner, level, charging);
            return;
        }
    }

    let Some(info) = proximity_parse(data) else {
        return;
    };
    if inner.state.borrow().airpods_connected {
        return;
    }
    if info.model != inner.state.borrow().model {
        set_model(inner, info.model);
    }

    /* Battery of AirPods used by another device (or idle in their case) */
    let (has_enc, enc) = {
        let st = inner.state.borrow();
        (st.has_enc, st.enc)
    };
    if has_enc {
        if let Some(battery) = proximity_decrypt_battery(&enc, data, &info) {
            inner.state.borrow_mut().nearby_seen_us = now_us();
            if let Some(cb) = &inner.nearby_callback {
                cb(Some(&battery), Some(&info));
            }
        }
    }

    /* Away for a while (in their case, closed, or out of range): back in
     * the ears now is a put in */
    let now = now_us();
    let (put_in, enabled) = {
        let mut st = inner.state.borrow_mut();
        if now - st.pods_seen_us > inner.timings.nearby_timeout_ms() * 1000 {
            st.prev_in_ear = false;
            st.prev_in_ear_known = true;
        }
        st.pods_seen_us = now;
        (
            st.prev_in_ear_known && !st.prev_in_ear && info.in_ear,
            st.enabled,
        )
    };

    /* React to the pods being put in, not to them being in: after a manual
     * disconnection, AirPods still in the ears must stay disconnected. With
     * the computer in use, as explicit a choice as starting playback here. */
    if enabled && put_in {
        let here = in_use(inner);
        let trigger = if here {
            AutoConnectTrigger::Playback
        } else {
            AutoConnectTrigger::Ears
        };
        if autoconnect_allowed(&info, trigger) {
            try_connect(
                inner,
                if here {
                    "AirPods put in, computer in use"
                } else {
                    "AirPods put in"
                },
            );
        } else {
            info!(
                "{}",
                if info.connection_state == PROXIMITY_CONN_IDLE {
                    "Not connecting the AirPods put in: on another device, computer not in use"
                } else {
                    "Not connecting the AirPods put in: in use by another device"
                }
            );
        }
    }
    let pending = {
        let mut st = inner.state.borrow_mut();
        st.prev_in_ear = info.in_ear;
        st.prev_in_ear_known = true;
        st.playback_pending
    };

    if pending {
        evaluate_playback_trigger(inner, &info);
    } else {
        /* Just opened, the case still reads closed for half a second */
        maybe_stop_scan(inner, !info.in_case || info.lid_open);
    }
}

fn playback_window_cb(inner: &Inner) {
    let busy = {
        let mut st = inner.state.borrow_mut();
        st.playback_window = None;
        st.playback_pending = false;
        st.playback_seen_busy
    };
    scanner_stop(inner);
    info!(
        "{}",
        if busy {
            "Not connecting: the AirPods are in use by another device"
        } else {
            "Not connecting: the AirPods were not seen nearby"
        }
    );
}

fn burst_end_cb(inner: &Inner) {
    let active = {
        let mut st = inner.state.borrow_mut();
        st.burst_timer = None;
        st.case_burst_active
    };
    if active {
        let missed = !case_fresh(inner);
        inner.state.borrow_mut().case_missed = missed;
    }
    let pending = {
        let mut st = inner.state.borrow_mut();
        st.case_burst_active = false;
        st.playback_pending
    };
    /* AirPods or case away: no advert came, stop anyway */
    if !pending {
        scanner_stop(inner);
    }
}

fn nearby_gone(inner: &Inner) {
    {
        let mut st = inner.state.borrow_mut();
        if st.nearby_seen_us == 0 {
            return;
        }
        st.nearby_seen_us = 0;
    }
    if let Some(cb) = &inner.nearby_callback {
        cb(None, None);
    }
}

/// Periodic short scan, to notice the pods being put in
fn scan_cycle_cb(inner: &Rc<Inner>) {
    let t = inner.timings;
    let now = now_us();

    let (nearby_seen, case_seen) = {
        let st = inner.state.borrow();
        (st.nearby_seen_us, st.case_seen_us)
    };
    if nearby_seen > 0 && now - nearby_seen > t.nearby_timeout_ms() * 1000 {
        nearby_gone(inner);
    }
    if case_seen > 0 && now - case_seen > t.case_timeout_ms() * 1000 {
        case_gone(inner);
    }

    /* Not more than one long scan per refresh period */
    let fresh = case_fresh(inner);
    let (case_burst, connected, pods_burst_us) = {
        let st = inner.state.borrow();
        let retry_ms = if st.case_missed {
            t.case_absent_retry_ms()
        } else {
            t.case_refresh_ms as i64
        };
        let case_burst = case_wanted_st(&st)
            && !fresh
            && (st.case_burst_us == 0 || now - st.case_burst_us >= retry_ms * 1000);
        (case_burst, st.airpods_connected, st.pods_burst_us)
    };

    /* Connected here: only the case is worth a scan. Otherwise the pods
     * every scan_interval (half a tick early: timer jitter), at every tick
     * while the computer is in use */
    let pods_due = !connected
        && (now - pods_burst_us
            >= (t.scan_interval_ms as i64 - t.in_use_scan_interval_ms as i64 / 2) * 1000
            || in_use(inner));
    if !pods_due && !case_burst {
        return;
    }

    let old_burst = {
        let mut st = inner.state.borrow_mut();
        if pods_due {
            st.pods_burst_us = now;
        }
        if case_burst {
            st.case_burst_us = now;
        }
        st.case_burst_active = case_burst;
        st.burst_timer.take()
    };
    scanner_start(inner);
    if let Some(id) = old_burst {
        id.remove();
    }
    let weak = Rc::downgrade(inner);
    let id = add_timeout(
        if case_burst {
            t.case_burst_ms()
        } else {
            t.scan_burst_ms
        },
        move || {
            if let Some(inner) = weak.upgrade() {
                burst_end_cb(&inner);
            }
            ControlFlow::Break
        },
    );
    inner.state.borrow_mut().burst_timer = Some(id);
}

fn new_scanner(inner: &Rc<Inner>) -> Option<BleScanner> {
    let adapter_path = inner.state.borrow().adapter_path.clone();
    let filter_ref: Weak<Inner> = Rc::downgrade(inner);
    let advert_ref: Weak<Inner> = Rc::downgrade(inner);
    BleScanner::new(
        &adapter_path,
        move |address, data| {
            filter_ref
                .upgrade()
                .is_some_and(|i| ble_address_is_ours(&i, address, data))
        },
        move |address, data| {
            if let Some(inner) = advert_ref.upgrade() {
                on_ble_advert(&inner, address, data);
            }
        },
    )
}

/// Scan only when it can lead somewhere: keys known, AirPods not connected
/// to this computer (for their battery, and to connect them if the option
/// is on), or the case's battery
fn update(inner: &Rc<Inner>) {
    let (watching_pods, wanted) = {
        let st = inner.state.borrow();
        let watching_pods = st.has_irk && !st.airpods_connected;
        (watching_pods, watching_pods || case_wanted_st(&st))
    };

    if wanted && inner.scanner.borrow().is_none() {
        let scanner = new_scanner(inner);
        *inner.scanner.borrow_mut() = scanner;
    }

    let has_timer = inner.state.borrow().scan_timer.is_some();
    if wanted && !has_timer && inner.scanner.borrow().is_some() {
        info!("Watching for the AirPods nearby");
        scan_cycle_cb(inner);
        let weak = Rc::downgrade(inner);
        let id = add_timeout(inner.timings.in_use_scan_interval_ms, move || {
            match weak.upgrade() {
                Some(inner) => {
                    scan_cycle_cb(&inner);
                    ControlFlow::Continue
                }
                None => ControlFlow::Break,
            }
        });
        inner.state.borrow_mut().scan_timer = Some(id);
    } else if !wanted && has_timer {
        let (scan, burst) = {
            let mut st = inner.state.borrow_mut();
            (st.scan_timer.take(), st.burst_timer.take())
        };
        if let Some(id) = scan {
            id.remove();
        }
        if let Some(id) = burst {
            id.remove();
        }
        scanner_stop(inner);
    }

    if !watching_pods {
        {
            let mut st = inner.state.borrow_mut();
            st.playback_pending = false;
            st.prev_in_ear_known = false;
        }
        nearby_gone(inner);
    }
    if !case_wanted(inner) {
        case_gone(inner);
    }
}

fn set_model(inner: &Rc<Inner>, model: u16) {
    if model == inner.state.borrow().model {
        return;
    }
    info!(
        "AirPods model: 0x{:04x} ({})",
        model,
        AirPodsModel::from_u16(model).to_str()
    );
    inner.state.borrow_mut().model = model;
    /* A case address may have been rejected for the previous model */
    scanner_reset_filter(inner);
    update(inner);
}

impl Drop for Inner {
    fn drop(&mut self) {
        let st = self.state.get_mut();
        for id in [
            st.scan_timer.take(),
            st.burst_timer.take(),
            st.playback_window.take(),
        ]
        .into_iter()
        .flatten()
        {
            id.remove();
        }
    }
}

impl AutoConnect {
    /// Loads the keys of the AirPods used last. Watching also reports their
    /// battery when they are nearby but not connected here, and their case's.
    pub fn new(
        enabled: bool,
        nearby_callback: Option<AutoConnectNearbyCallback>,
        case_callback: Option<AutoConnectCaseCallback>,
    ) -> Self {
        Self::with_timings(
            enabled,
            nearby_callback,
            case_callback,
            AutoConnectTimings::default(),
        )
    }

    /// `new` with other delays (tests)
    pub fn with_timings(
        enabled: bool,
        nearby_callback: Option<AutoConnectNearbyCallback>,
        case_callback: Option<AutoConnectCaseCallback>,
        timings: AutoConnectTimings,
    ) -> Self {
        let mut st = State {
            enabled,
            adapter_path: DEFAULT_ADAPTER_PATH.to_string(),
            ..Default::default()
        };
        if let Some((address, irk)) = config_load_proximity_irk() {
            st.irk = irk;
            st.has_irk = true;
            if let Some(enc) = config_load_proximity_enc(&address) {
                st.enc = enc;
                st.has_enc = true;
            }
            st.irk_address = Some(address);
        }
        AutoConnect {
            inner: Rc::new(Inner {
                state: RefCell::new(st),
                scanner: RefCell::new(None),
                nearby_callback,
                case_callback,
                in_use_callback: RefCell::new(None),
                timings,
            }),
        }
    }

    /// Start watching, once we know whether the AirPods are already connected
    pub fn start(&self) {
        /* Maybe in the ears already, disconnected by hand: not a put in */
        self.inner.state.borrow_mut().pods_seen_us = now_us();
        update(&self.inner);
    }

    pub fn set_enabled(&self, enabled: bool) {
        let pending = {
            let mut st = self.inner.state.borrow_mut();
            st.enabled = enabled;
            st.playback_pending
        };
        /* Turned off while waiting for the AirPods after playback started */
        if !enabled && pending {
            end_playback_wait(&self.inner);
        }
        update(&self.inner);
    }

    /// The AirPods connected to this computer (through the adapter at
    /// `adapter_path`, the one to scan on) or left it (`adapter_path` unused)
    pub fn set_airpods_connected(&self, connected: bool, adapter_path: Option<&str>) {
        {
            let mut st = self.inner.state.borrow_mut();
            st.airpods_connected = connected;
            /* Just left: still in the ears if disconnected by hand */
            if !connected {
                st.pods_seen_us = now_us();
            }
            if connected {
                if let Some(path) = adapter_path {
                    st.adapter_path = path.to_string();
                }
            }
        }
        update(&self.inner);
    }

    /// Keys the connected AirPods gave to recognize their adverts; stored
    /// when they changed
    pub fn set_irk(&self, address: &str, irk: &[u8; AAP_PROXIMITY_KEY_SIZE]) {
        {
            let st = self.inner.state.borrow();
            let changed =
                !st.has_irk || st.irk_address.as_deref() != Some(address) || st.irk != *irk;
            if !changed {
                return;
            }
        }
        {
            let mut st = self.inner.state.borrow_mut();
            st.irk = *irk;
            st.has_irk = true;
            st.has_enc = false; /* Belonged to the previous AirPods, if any */
        }
        case_gone(&self.inner);
        {
            let mut st = self.inner.state.borrow_mut();
            st.case_burst_us = 0;
            st.case_missed = false;
            st.irk_address = Some(address.to_string());
        }
        config_save_proximity_irk(address, irk);
        scanner_reset_filter(&self.inner);
        info!("Stored the keys to recognize the AirPods nearby");
    }

    /// Address of the AirPods watched, `None` if none
    pub fn get_address(&self) -> Option<String> {
        let st = self.inner.state.borrow();
        if st.has_irk {
            st.irk_address.clone()
        } else {
            None
        }
    }

    /// A player started on this computer
    pub fn on_playback_started(&self) {
        let inner = &self.inner;
        let old = {
            let mut st = inner.state.borrow_mut();
            if !st.enabled || !st.has_irk || st.airpods_connected {
                return;
            }
            /* The AirPods' state may have changed since the last periodic
             * scan: look at them now, it takes about half a second */
            st.playback_pending = true;
            st.playback_seen_busy = false;
            st.playback_window.take()
        };
        if let Some(id) = old {
            id.remove();
        }
        let weak = Rc::downgrade(inner);
        let id = add_timeout(inner.timings.playback_window_ms, move || {
            if let Some(inner) = weak.upgrade() {
                playback_window_cb(&inner);
            }
            ControlFlow::Break
        });
        inner.state.borrow_mut().playback_window = Some(id);
        scanner_start(inner);
    }

    /// See [`AutoConnectInUseCallback`]
    pub fn set_in_use_callback(&self, callback: Option<AutoConnectInUseCallback>) {
        *self.inner.in_use_callback.borrow_mut() = callback;
    }

    /// Model of the connected AirPods (AirPodsModel), also learned from their
    /// adverts: the case is only looked for when it advertises
    pub fn set_model(&self, model: u16) {
        set_model(&self.inner, model);
    }

    /// Key decrypting the battery in their adverts; stored when it changed
    pub fn set_enc(&self, address: &str, enc: &[u8; AAP_PROXIMITY_KEY_SIZE]) {
        {
            let mut st = self.inner.state.borrow_mut();
            let changed = !st.has_enc || st.enc != *enc;
            if !changed {
                return;
            }
            st.enc = *enc;
            st.has_enc = true;
        }
        config_save_proximity_enc(address, enc);
        /* The case's address may have been rejected without the key */
        scanner_reset_filter(&self.inner);
        update(&self.inner);
    }
}
