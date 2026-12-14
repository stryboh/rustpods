//! The AAP link to the AirPods connected through BlueZ (port of
//! daemon/src/aap_link.c): L2CAP connection, handshake, and keeping the link
//! useful. The AirPods often refuse the first L2CAP connect, and sometimes
//! ignore our notification request while another Apple device is connected:
//! retry both, and re-open the link once without telling clients if that is
//! not enough.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::{debug, info, warn};

use crate::aap_protocol::{
    aap_get_opcode, aap_has_valid_header, aap_parse_packet, AapPacket, AapParseError,
    AAP_PKT_HANDSHAKE, AAP_PKT_REQUEST_NOTIFICATIONS, AAP_PKT_REQUEST_PROXIMITY_KEYS,
    AAP_PKT_SET_FEATURES,
};
use crate::bluetooth::{BluetoothConnection, BluetoothState, BtTransport};
use crate::research::research_observe;

/// L2CAP reconnection: AirPods frequently refuse the first L2CAP connect
/// right after the BlueZ link comes up, so retry with exponential backoff.
pub const RECONNECT_MAX_ATTEMPTS: i32 = 5;

/// When another Apple device (e.g. a nearby iPhone) is also connected to the
/// AirPods, they sometimes ignore our notification request: control commands
/// still flow, but battery and ear detection never arrive. Re-send the
/// request until the first battery packet shows up.
pub const NOTIF_RETRY_MAX_ATTEMPTS: i32 = 5;

/// Opcode of the AirPods' acknowledgement of our SET_FEATURES packet
const AAP_OPCODE_FEATURES_ACK: u8 = 0x2B;

/// Delays, in milliseconds. In C they can be overridden at build time so
/// that tests run the whole state machine in a fraction of a second; here
/// they are passed to [`AapLink::with_transport`]. `Default` gives the C
/// values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AapLinkTimings {
    /// First L2CAP reconnection delay, doubled at each attempt (2,4,8,16,32 s)
    pub reconnect_base_delay_ms: u32,
    /// Interval of the notification request retries
    pub notif_retry_interval_ms: u32,
    /// If retries are not enough, re-open the L2CAP link once: a fresh
    /// connection has been seen to restore battery updates.
    pub silent_reconnect_delay_ms: u32,
    /// Keys to recognize the AirPods' BLE adverts (automatic connection)
    pub proximity_keys_delay_ms: u32,
    /// The AirPods drop packets sent back to back: space them out...
    pub send_gap_ms: u32,
    /// ...and give them a moment after the L2CAP connection before the handshake
    pub handshake_delay_ms: u32,
    /// The AirPods only notify the last AAP link opened: when another one was
    /// opened meanwhile (another computer, a test), ours stays connected but
    /// deaf, even after the other one is closed. After a long silence, ask
    /// again: they always answer a notification request, so no answer means
    /// the link must be re-opened.
    pub watchdog_silence_ms: u32,
    pub watchdog_probe_timeout_ms: u32,
    pub watchdog_check_ms: u32,
}

impl Default for AapLinkTimings {
    fn default() -> Self {
        AapLinkTimings {
            reconnect_base_delay_ms: 2000,
            notif_retry_interval_ms: 2000,
            silent_reconnect_delay_ms: 500,
            proximity_keys_delay_ms: 2000,
            send_gap_ms: 50,
            handshake_delay_ms: 100,
            watchdog_silence_ms: 5 * 60 * 1000,
            watchdog_probe_timeout_ms: 10000,
            watchdog_check_ms: 30000,
        }
    }
}

/// A new session: (address, name) (C `AapLinkCallbacks.connected`)
pub type AapConnectedCallback = Box<dyn Fn(&str, &str)>;

/// A parsed packet (C `AapLinkCallbacks.packet`)
pub type AapPacketCallback = Box<dyn Fn(&AapPacket<'_>)>;

/// C `AapLinkCallbacks`
pub struct AapLinkCallbacks {
    /// A new session started (not called when the link is silently re-opened):
    /// (address, name)
    pub connected: AapConnectedCallback,
    /// The session ended: clients must be told and the state forgotten
    pub disconnected: Box<dyn Fn()>,
    /// A packet the parser understood
    pub packet: AapPacketCallback,
}

/// Creates the transport (C `bt_connection_new`, or the fake in tests)
pub type TransportFactory = Box<dyn Fn() -> Rc<dyn BtTransport>>;

struct Inner {
    callbacks: AapLinkCallbacks,
    factory: TransportFactory,
    timings: AapLinkTimings,

    bt_conn: RefCell<Option<Rc<dyn BtTransport>>>,
    address: RefCell<Option<String>>,
    name: RefCell<Option<String>>,
    /// Device still connected at BlueZ level
    bluez_connected: Cell<bool>,

    reconnect_timeout_id: RefCell<Option<SourceId>>,
    reconnect_attempts: Cell<i32>,

    // Notification request retries (until the first battery packet)
    notif_retry_timeout_id: RefCell<Option<SourceId>>,
    notif_retry_attempts: Cell<i32>,
    battery_received: Cell<bool>,

    // Silent L2CAP reconnect when battery info never arrives
    /// Reconnect in progress, hidden from clients
    silent_reconnect: Cell<bool>,
    /// Already tried for this BlueZ connection
    silent_reconnect_done: Cell<bool>,
    silent_reconnect_id: RefCell<Option<SourceId>>,

    keys_request_id: RefCell<Option<SourceId>>,

    // Watchdog: last packet received, last probe sent
    watchdog_id: RefCell<Option<SourceId>>,
    last_rx_us: Cell<i64>,
    probe_sent_us: Cell<i64>,

    /// Outgoing packets, sent `send_gap_ms` apart
    send_queue: RefCell<VecDeque<Vec<u8>>>,
    /// Earliest time for the next packet
    next_send_us: Cell<i64>,
    send_timer_id: RefCell<Option<SourceId>>,
}

/// The AAP link (C `AapLink`). Dropping it is C `aap_link_free`: no
/// disconnection reported, no reconnection scheduled.
pub struct AapLink(Rc<Inner>);

fn now_us() -> i64 {
    glib::monotonic_time()
}

/// A one-shot or repeating timer on the link, holding it weakly
fn add_timeout(
    inner: &Rc<Inner>,
    ms: u32,
    f: impl Fn(&Rc<Inner>) -> ControlFlow + 'static,
) -> SourceId {
    let weak: Weak<Inner> = Rc::downgrade(inner);
    glib::timeout_add_local(Duration::from_millis(ms as u64), move || {
        match weak.upgrade() {
            Some(inner) => f(&inner),
            None => ControlFlow::Break,
        }
    })
}

fn remove_source(slot: &RefCell<Option<SourceId>>) {
    let id = slot.borrow_mut().take();
    if let Some(id) = id {
        id.remove();
    }
}

impl Inner {
    fn conn(&self) -> Option<Rc<dyn BtTransport>> {
        self.bt_conn.borrow().clone()
    }

    fn is_connected(&self) -> bool {
        self.conn().is_some_and(|c| c.is_connected())
    }

    fn address_str(&self) -> String {
        self.address
            .borrow()
            .clone()
            .unwrap_or_else(|| "(null)".to_owned())
    }

    fn name_str(&self) -> String {
        self.name
            .borrow()
            .clone()
            .unwrap_or_else(|| "(null)".to_owned())
    }
}

// ============================================================================
// Send queue
// ============================================================================

/// Send the next packet if its time has come, or wait for it
fn pump_send_queue(inner: &Rc<Inner>) {
    loop {
        if inner.send_timer_id.borrow().is_some() || inner.send_queue.borrow().is_empty() {
            return;
        }

        let now = now_us();
        let next = inner.next_send_us.get();
        if now < next {
            let delay_ms = ((next - now + 999) / 1000) as u32;
            let id = add_timeout(inner, delay_ms, |inner| {
                *inner.send_timer_id.borrow_mut() = None;
                pump_send_queue(inner);
                ControlFlow::Break
            });
            *inner.send_timer_id.borrow_mut() = Some(id);
            return;
        }

        let packet = inner.send_queue.borrow_mut().pop_front();
        if let (Some(packet), Some(conn)) = (packet, inner.conn()) {
            conn.send(&packet);
        }

        inner
            .next_send_us
            .set(now + inner.timings.send_gap_ms as i64 * 1000);
    }
}

fn clear_send_queue(inner: &Inner) {
    remove_source(&inner.send_timer_id);
    inner.send_queue.borrow_mut().clear();
}

/// Queue a packet (C `aap_link_send`)
fn link_send(inner: &Rc<Inner>, data: &[u8]) -> bool {
    if !inner.is_connected() {
        return false;
    }

    inner.send_queue.borrow_mut().push_back(data.to_vec());
    pump_send_queue(inner);
    true
}

// ============================================================================
// L2CAP reconnection with exponential backoff
// ============================================================================

fn reconnect_timeout_cb(inner: &Rc<Inner>) -> ControlFlow {
    *inner.reconnect_timeout_id.borrow_mut() = None;

    if !inner.bluez_connected.get() || inner.address.borrow().is_none() {
        return ControlFlow::Break;
    }

    if inner.is_connected() {
        return ControlFlow::Break;
    }

    info!(
        "L2CAP reconnect attempt {}/{} to {}",
        inner.reconnect_attempts.get(),
        RECONNECT_MAX_ATTEMPTS,
        inner.address_str()
    );

    // On failure, the BT_STATE_ERROR callback schedules the next attempt
    connect_link(inner);

    ControlFlow::Break
}

fn schedule_reconnect(inner: &Rc<Inner>) {
    if inner.reconnect_timeout_id.borrow().is_some() {
        return;
    }

    if !inner.bluez_connected.get() || inner.address.borrow().is_none() {
        return;
    }

    let attempts = inner.reconnect_attempts.get();
    if attempts >= RECONNECT_MAX_ATTEMPTS {
        warn!("Giving up L2CAP reconnection after {} attempts", attempts);
        return;
    }

    let delay_ms = inner.timings.reconnect_base_delay_ms << attempts; // 2,4,8,16,32s
    inner.reconnect_attempts.set(attempts + 1);

    info!(
        "Scheduling L2CAP reconnect attempt {}/{} in {}s",
        attempts + 1,
        RECONNECT_MAX_ATTEMPTS,
        delay_ms / 1000
    );

    let id = add_timeout(inner, delay_ms, reconnect_timeout_cb);
    *inner.reconnect_timeout_id.borrow_mut() = Some(id);
}

fn cancel_reconnect(inner: &Inner) {
    remove_source(&inner.reconnect_timeout_id);
    inner.reconnect_attempts.set(0);
}

// ============================================================================
// Notification request retries
// ============================================================================

fn notif_retry_timeout_cb(inner: &Rc<Inner>) -> ControlFlow {
    if inner.battery_received.get() || !inner.is_connected() {
        *inner.notif_retry_timeout_id.borrow_mut() = None;
        return ControlFlow::Break;
    }

    let attempts = inner.notif_retry_attempts.get();
    if attempts >= NOTIF_RETRY_MAX_ATTEMPTS {
        *inner.notif_retry_timeout_id.borrow_mut() = None;

        if !inner.silent_reconnect_done.get() {
            info!(
                "No battery info after {} notification requests, re-opening the AirPods link",
                attempts
            );
            inner.silent_reconnect.set(true);
            inner.silent_reconnect_done.set(true);
            if let Some(conn) = inner.conn() {
                conn.disconnect();
            }
        } else {
            warn!(
                "No battery info after {} notification requests \
                 (another Apple device may own the AirPods connection)",
                attempts
            );
        }
        return ControlFlow::Break;
    }

    inner.notif_retry_attempts.set(attempts + 1);
    info!(
        "No battery info yet, re-requesting notifications ({}/{})",
        attempts + 1,
        NOTIF_RETRY_MAX_ATTEMPTS
    );

    link_send(inner, &AAP_PKT_SET_FEATURES);
    link_send(inner, &AAP_PKT_REQUEST_NOTIFICATIONS);

    ControlFlow::Continue
}

fn cancel_notif_retry(inner: &Inner) {
    remove_source(&inner.notif_retry_timeout_id);
}

fn start_notif_retry(inner: &Rc<Inner>) {
    cancel_notif_retry(inner);
    inner.battery_received.set(false);
    inner.notif_retry_attempts.set(0);
    let id = add_timeout(
        inner,
        inner.timings.notif_retry_interval_ms,
        notif_retry_timeout_cb,
    );
    *inner.notif_retry_timeout_id.borrow_mut() = Some(id);
}

// ============================================================================
// Session end
// ============================================================================

/// Tell clients the AirPods are gone
fn report_disconnected(inner: &Rc<Inner>) {
    inner.silent_reconnect.set(false);
    cancel_notif_retry(inner);
    (inner.callbacks.disconnected)();
}

fn silent_reconnect_cb(inner: &Rc<Inner>) -> ControlFlow {
    *inner.silent_reconnect_id.borrow_mut() = None;

    if !inner.silent_reconnect.get() {
        return ControlFlow::Break;
    }

    if inner.bluez_connected.get() && inner.address.borrow().is_some() {
        connect_link(inner);
    } else {
        report_disconnected(inner);
    }

    ControlFlow::Break
}

// ============================================================================
// Watchdog
// ============================================================================

fn watchdog_cb(inner: &Rc<Inner>) -> ControlFlow {
    let now = now_us();

    // Only for a link that worked in this session: when another Apple
    // device keeps the notifications from the start, the retries and the
    // one silent re-open already tried, and fighting over them every few
    // minutes would not help
    if !inner.is_connected() || !inner.battery_received.get() || inner.silent_reconnect.get() {
        return ControlFlow::Continue;
    }

    let probe_sent = inner.probe_sent_us.get();
    let last_rx = inner.last_rx_us.get();
    if probe_sent > last_rx {
        if now - probe_sent >= inner.timings.watchdog_probe_timeout_ms as i64 * 1000 {
            info!("No answer from the AirPods, re-opening the link");
            inner.probe_sent_us.set(0);
            inner.silent_reconnect.set(true);
            if let Some(conn) = inner.conn() {
                conn.disconnect();
            }
        }
    } else if now - last_rx >= inner.timings.watchdog_silence_ms as i64 * 1000 {
        info!(
            "Nothing from the AirPods for {} s, requesting notifications",
            (now - last_rx) / 1_000_000
        );
        inner.probe_sent_us.set(now);
        link_send(inner, &AAP_PKT_SET_FEATURES);
        link_send(inner, &AAP_PKT_REQUEST_NOTIFICATIONS);
    }
    ControlFlow::Continue
}

fn start_watchdog(inner: &Rc<Inner>) {
    inner.last_rx_us.set(now_us());
    inner.probe_sent_us.set(0);
    if inner.watchdog_id.borrow().is_none() {
        let id = add_timeout(inner, inner.timings.watchdog_check_ms, watchdog_cb);
        *inner.watchdog_id.borrow_mut() = Some(id);
    }
}

fn stop_watchdog(inner: &Inner) {
    remove_source(&inner.watchdog_id);
}

// ============================================================================
// Bluetooth callbacks
// ============================================================================

fn on_bt_data_received(inner: &Rc<Inner>, data: &[u8]) {
    inner.last_rx_us.set(now_us());

    // Our notification request may have reached the AirPods before they
    // processed SET_FEATURES: request again once they acknowledge it.
    if aap_has_valid_header(data)
        && aap_get_opcode(data) == AAP_OPCODE_FEATURES_ACK
        && !inner.battery_received.get()
    {
        debug!("Features acknowledged, requesting notifications again");
        link_send(inner, &AAP_PKT_REQUEST_NOTIFICATIONS);
    }

    let result = aap_parse_packet(data);
    research_observe(data, &result);

    let packet = match result {
        Ok(packet) => packet,
        Err(err) => {
            if err != AapParseError::UnknownOpcode {
                debug!("Failed to parse packet: {:?}", err);
            }
            return;
        }
    };

    if matches!(packet, AapPacket::Battery(_)) {
        inner.battery_received.set(true);
        cancel_notif_retry(inner);
    }

    (inner.callbacks.packet)(&packet);
}

fn on_bt_state_changed(inner: &Rc<Inner>, state: BluetoothState, error: Option<&str>) {
    match state {
        BluetoothState::Connected => {
            info!("Bluetooth connected, sending handshake...");
            cancel_reconnect(inner);

            // Attach to main loop for data reception
            if let Some(conn) = inner.conn() {
                conn.attach_to_mainloop(None);
            }
            start_watchdog(inner);

            // Initialization sequence
            clear_send_queue(inner);
            inner
                .next_send_us
                .set(now_us() + inner.timings.handshake_delay_ms as i64 * 1000);
            link_send(inner, &AAP_PKT_HANDSHAKE);
            link_send(inner, &AAP_PKT_SET_FEATURES);
            link_send(inner, &AAP_PKT_REQUEST_NOTIFICATIONS);

            start_notif_retry(inner);

            remove_source(&inner.keys_request_id);
            let id = add_timeout(inner, inner.timings.proximity_keys_delay_ms, |inner| {
                *inner.keys_request_id.borrow_mut() = None;
                link_send(inner, &AAP_PKT_REQUEST_PROXIMITY_KEYS);
                ControlFlow::Break
            });
            *inner.keys_request_id.borrow_mut() = Some(id);

            if inner.silent_reconnect.get() {
                // Clients never saw the link go down: keep the current state
                // and don't announce a new connection.
                inner.silent_reconnect.set(false);
                info!("AirPods link re-opened");
                return;
            }

            let address = inner.address_str();
            let name = inner.name_str();
            (inner.callbacks.connected)(&address, &name);
        }

        BluetoothState::Disconnected => {
            info!("Bluetooth disconnected");
            clear_send_queue(inner);
            stop_watchdog(inner);

            if inner.silent_reconnect.get() {
                if inner.silent_reconnect_id.borrow().is_none() {
                    let id = add_timeout(
                        inner,
                        inner.timings.silent_reconnect_delay_ms,
                        silent_reconnect_cb,
                    );
                    *inner.silent_reconnect_id.borrow_mut() = Some(id);
                }
                return;
            }

            report_disconnected(inner);

            // L2CAP dropped but the device is still connected at BlueZ level
            // (e.g. AirPods went idle): try to re-establish the link.
            schedule_reconnect(inner);
        }

        BluetoothState::Error => {
            warn!("Bluetooth error: {}", error.unwrap_or("unknown"));
            clear_send_queue(inner);
            stop_watchdog(inner);

            // The silent reconnect failed: the link is really down now
            if inner.silent_reconnect.get() {
                report_disconnected(inner);
            }

            schedule_reconnect(inner);
        }

        BluetoothState::Connecting => {}
    }
}

// ============================================================================
// Public API
// ============================================================================

fn connect_link(inner: &Rc<Inner>) {
    if inner.is_connected() {
        info!("Already connected, ignoring connect request");
        return;
    }

    if inner.bt_conn.borrow().is_none() {
        let conn = (inner.factory)();
        let weak: Weak<Inner> = Rc::downgrade(inner);
        conn.set_data_callback(Some(Rc::new(move |data: &[u8]| {
            if let Some(inner) = weak.upgrade() {
                on_bt_data_received(&inner, data);
            }
        })));
        let weak: Weak<Inner> = Rc::downgrade(inner);
        conn.set_state_callback(Some(Rc::new(move |state, error: Option<&str>| {
            if let Some(inner) = weak.upgrade() {
                on_bt_state_changed(&inner, state, error);
            }
        })));
        *inner.bt_conn.borrow_mut() = Some(conn);
    }

    info!(
        "Connecting to AirPods: {} ({})",
        inner.name_str(),
        inner.address_str()
    );

    let conn = inner.conn().expect("transport just created");
    let address = inner.address.borrow().clone().unwrap_or_default();
    if !conn.connect(&address) {
        warn!("Failed to initiate connection");
    }
}

impl AapLink {
    /// C `aap_link_new`: the real L2CAP transport and the C delays
    pub fn new(callbacks: AapLinkCallbacks) -> AapLink {
        AapLink::with_transport(
            callbacks,
            Box::new(|| Rc::new(BluetoothConnection::new()) as Rc<dyn BtTransport>),
            AapLinkTimings::default(),
        )
    }

    /// A link over another transport and/or with other delays (tests)
    pub fn with_transport(
        callbacks: AapLinkCallbacks,
        factory: TransportFactory,
        timings: AapLinkTimings,
    ) -> AapLink {
        AapLink(Rc::new(Inner {
            callbacks,
            factory,
            timings,
            bt_conn: RefCell::new(None),
            address: RefCell::new(None),
            name: RefCell::new(None),
            bluez_connected: Cell::new(false),
            reconnect_timeout_id: RefCell::new(None),
            reconnect_attempts: Cell::new(0),
            notif_retry_timeout_id: RefCell::new(None),
            notif_retry_attempts: Cell::new(0),
            battery_received: Cell::new(false),
            silent_reconnect: Cell::new(false),
            silent_reconnect_done: Cell::new(false),
            silent_reconnect_id: RefCell::new(None),
            keys_request_id: RefCell::new(None),
            watchdog_id: RefCell::new(None),
            last_rx_us: Cell::new(0),
            probe_sent_us: Cell::new(0),
            send_queue: RefCell::new(VecDeque::new()),
            next_send_us: Cell::new(0),
            send_timer_id: RefCell::new(None),
        }))
    }

    /// BlueZ reports the AirPods connected: open the link
    pub fn device_connected(&self, address: &str, name: &str) {
        let inner = &self.0;
        inner.bluez_connected.set(true);
        inner.reconnect_attempts.set(0);
        inner.silent_reconnect_done.set(false);

        if inner.is_connected() {
            info!("Already connected, ignoring connect request");
            return;
        }

        *inner.address.borrow_mut() = Some(address.to_owned());
        *inner.name.borrow_mut() = Some(name.to_owned());

        connect_link(inner);
    }

    /// BlueZ reports the AirPods gone: close the link, stop retrying
    pub fn device_disconnected(&self) {
        let inner = &self.0;
        inner.bluez_connected.set(false);
        cancel_reconnect(inner);

        // The AirPods left during a silent reconnect: clients still think
        // they are connected, so report it now.
        if inner.silent_reconnect.get() {
            report_disconnected(inner);
        }

        if let Some(conn) = inner.conn() {
            conn.disconnect();
        }
    }

    pub fn is_connected(&self) -> bool {
        self.0.is_connected()
    }

    /// Queue a packet, sent after the previous ones with a short gap; false
    /// when the link is down
    pub fn send(&self, data: &[u8]) -> bool {
        link_send(&self.0, data)
    }

    /// The delays in use
    pub fn timings(&self) -> AapLinkTimings {
        self.0.timings
    }
}

impl Drop for AapLink {
    /// C `aap_link_free`
    fn drop(&mut self) {
        let inner = &self.0;
        cancel_reconnect(inner);
        cancel_notif_retry(inner);
        clear_send_queue(inner);
        stop_watchdog(inner);
        remove_source(&inner.silent_reconnect_id);
        remove_source(&inner.keys_request_id);

        // Stopping is not losing the AirPods: no disconnection to report,
        // no reconnection to schedule
        let conn = inner.bt_conn.borrow_mut().take();
        if let Some(conn) = conn {
            conn.set_state_callback(None);
            conn.set_data_callback(None);
            // C bt_connection_free: disconnect, then free
            conn.disconnect();
        }
    }
}
