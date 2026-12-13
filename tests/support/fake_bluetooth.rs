//! Port of daemon/tests/fake_bluetooth.{c,h}: a stand-in for the L2CAP
//! transport. Same API and same state transitions as the real one (connect
//! is synchronous: CONNECTING then CONNECTED, or ERROR then back to
//! DISCONNECTED), no socket. The test decides whether connections succeed,
//! feeds received packets and reads back what was sent.
//!
//! In C it replaces bluetooth.c at link time; here [`factory`] is passed to
//! `AapLink::with_transport`. The state (C `fake_bt`) is per thread.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use rustpods::aap_link::TransportFactory;
use rustpods::bluetooth::{BluetoothState, BtDataCallback, BtStateCallback, BtTransport};

/// C `FakeBluetooth`
#[derive(Default)]
pub struct FakeBluetooth {
    /// Last connection created
    pub conn: Option<Weak<FakeConnection>>,
    /// L2CAP connection attempts
    pub connect_count: i32,
    /// Refuse this many next attempts
    pub refuse_connects: i32,
    /// Packets, in sending order
    pub sent: Vec<Vec<u8>>,
}

thread_local! {
    static FAKE_BT: RefCell<FakeBluetooth> = RefCell::new(FakeBluetooth::default());
}

/// C `fake_bt_reset`
pub fn reset() {
    FAKE_BT.with(|f| *f.borrow_mut() = FakeBluetooth::default());
}

/// Access the fake's state (C `fake_bt.`...)
pub fn with<R>(f: impl FnOnce(&mut FakeBluetooth) -> R) -> R {
    FAKE_BT.with(|fake| f(&mut fake.borrow_mut()))
}

pub fn connect_count() -> i32 {
    with(|f| f.connect_count)
}

pub fn set_refuse_connects(count: i32) {
    with(|f| f.refuse_connects = count);
}

/// Number of packets sent (C `fake_bt.sent->len`)
pub fn sent_len() -> usize {
    with(|f| f.sent.len())
}

/// Packet sent at `index`
pub fn sent_at(index: usize) -> Option<Vec<u8>> {
    with(|f| f.sent.get(index).cloned())
}

/// All packets sent, in order
pub fn sent() -> Vec<Vec<u8>> {
    with(|f| f.sent.clone())
}

/// Creates fake connections (C `bt_connection_new` of the fake)
pub fn factory() -> TransportFactory {
    Box::new(|| {
        let conn = Rc::new(FakeConnection {
            state: Cell::new(BluetoothState::Disconnected),
            data_callback: RefCell::new(None),
            state_callback: RefCell::new(None),
        });
        with(|f| f.conn = Some(Rc::downgrade(&conn)));
        conn as Rc<dyn BtTransport>
    })
}

fn current() -> Rc<FakeConnection> {
    with(|f| f.conn.as_ref().and_then(Weak::upgrade)).expect("no fake connection")
}

/// The AirPods send a packet (C `fake_bt_receive`)
pub fn receive(data: &[u8]) {
    let conn = current();
    assert_eq!(conn.state.get(), BluetoothState::Connected);
    let callback = conn.data_callback.borrow().clone();
    if let Some(callback) = callback {
        callback(data);
    }
}

/// The AirPods close the L2CAP channel (C `fake_bt_peer_closes`)
pub fn peer_closes() {
    current().disconnect();
}

/// Packets sent that start with these bytes (C `fake_bt_count_sent`)
pub fn count_sent(prefix: &[u8]) -> usize {
    with(|f| f.sent.iter().filter(|p| p.starts_with(prefix)).count())
}

/// One fake L2CAP connection
pub struct FakeConnection {
    state: Cell<BluetoothState>,
    data_callback: RefCell<Option<BtDataCallback>>,
    state_callback: RefCell<Option<BtStateCallback>>,
}

impl FakeConnection {
    fn set_state(&self, state: BluetoothState, error: Option<&str>) {
        self.state.set(state);
        let callback = self.state_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(state, error);
        }
    }
}

impl BtTransport for FakeConnection {
    fn set_data_callback(&self, callback: Option<BtDataCallback>) {
        *self.data_callback.borrow_mut() = callback;
    }

    fn set_state_callback(&self, callback: Option<BtStateCallback>) {
        *self.state_callback.borrow_mut() = callback;
    }

    fn connect(&self, _address: &str) -> bool {
        if self.state.get() != BluetoothState::Disconnected {
            return false;
        }

        let refuse = with(|f| {
            f.connect_count += 1;
            if f.refuse_connects > 0 {
                f.refuse_connects -= 1;
                true
            } else {
                false
            }
        });
        if refuse {
            self.set_state(BluetoothState::Error, Some("Connection refused"));
            self.state.set(BluetoothState::Disconnected);
            return false;
        }

        self.set_state(BluetoothState::Connecting, None);
        self.set_state(BluetoothState::Connected, None);
        true
    }

    fn disconnect(&self) {
        if self.state.get() != BluetoothState::Disconnected {
            self.set_state(BluetoothState::Disconnected, None);
        }
    }

    fn is_connected(&self) -> bool {
        self.state.get() == BluetoothState::Connected
    }

    fn send(&self, data: &[u8]) -> isize {
        if self.state.get() != BluetoothState::Connected {
            return -1;
        }
        with(|f| f.sent.push(data.to_vec()));
        data.len() as isize
    }

    fn attach_to_mainloop(&self, _context: Option<&glib::MainContext>) -> bool {
        true
    }
}
