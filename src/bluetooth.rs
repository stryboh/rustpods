//! Bluetooth L2CAP connection management (port of daemon/src/bluetooth.c).
//!
//! In C, tests link `fake_bluetooth.c` in place of `bluetooth.c`. Here the
//! connection API is the [`BtTransport`] trait: [`BluetoothConnection`] is
//! the real L2CAP socket, and tests provide their own implementation
//! (`tests/support/fake_bluetooth.rs`) through the factory taken by
//! [`crate::aap_link::AapLink::with_transport`].
//!
//! Callbacks may be called synchronously from inside [`BtTransport::connect`]
//! (the state goes CONNECTING then CONNECTED or ERROR), and the callee may
//! call back into the transport (send, disconnect): implementations must
//! never hold a `RefCell` borrow while calling a callback.

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::rc::{Rc, Weak};

use glib::{ControlFlow, IOCondition, SourceId};
use log::{debug, info, warn};

use crate::aap_protocol::aap_debug_print_packet;

/// AirPods L2CAP PSM
pub const AIRPODS_L2CAP_PSM: u16 = 0x1001;

/// AirPods Service UUID
pub const AIRPODS_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";

/// Maximum packet size: the HD microphone's audio packets can pass 1 KB, and
/// a smaller buffer silently truncates them (SOCK_SEQPACKET)
pub const BT_MAX_PACKET_SIZE: usize = 4096;

/// The connection runs in the background (non-blocking socket watched from
/// the main loop): a slow or absent device must not freeze the service.
/// The kernel gives up on its own, but not always quickly.
pub const CONNECT_TIMEOUT_SEC: u32 = 20;

/// Connection states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BluetoothState {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

/// Data received (C `BtDataCallback`)
pub type BtDataCallback = Rc<dyn Fn(&[u8])>;
/// State change, with an error message for [`BluetoothState::Error`]
/// (C `BtStateCallback`)
pub type BtStateCallback = Rc<dyn Fn(BluetoothState, Option<&str>)>;

/// The API of bluetooth.h, so that the AAP link can run on a fake transport.
pub trait BtTransport {
    /// Set data received callback (`None` clears it)
    fn set_data_callback(&self, callback: Option<BtDataCallback>);
    /// Set state change callback (`None` clears it)
    fn set_state_callback(&self, callback: Option<BtStateCallback>);
    /// Connect to the AirPods ("XX:XX:XX:XX:XX:XX"): true if the connection
    /// was initiated (or made), false on error
    fn connect(&self, address: &str) -> bool;
    /// Disconnect from the device
    fn disconnect(&self);
    /// Check if connected
    fn is_connected(&self) -> bool;
    /// Send data: number of bytes sent, or -1 on error
    fn send(&self, data: &[u8]) -> isize;
    /// Watch the connection from the main loop for data reception (`None`:
    /// the default main context)
    fn attach_to_mainloop(&self, context: Option<&glib::MainContext>) -> bool;
}

// ---------------------------------------------------------------------------
// Kernel ABI (<bluetooth/bluetooth.h>, <bluetooth/l2cap.h>): not in libc
// ---------------------------------------------------------------------------

const BTPROTO_L2CAP: libc::c_int = 0;
const SOL_BLUETOOTH: libc::c_int = 274;
const SOL_L2CAP: libc::c_int = 6;
const BT_SECURITY: libc::c_int = 4;
const BT_SECURITY_MEDIUM: u8 = 2;
const L2CAP_OPTIONS: libc::c_int = 0x01;

/// `bdaddr_t`: 6 bytes, least significant first (packed, alignment 1)
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BdAddr {
    b: [u8; 6],
}

/// `struct sockaddr_l2`
#[repr(C)]
struct SockaddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: BdAddr,
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

/// `struct l2cap_options`
#[repr(C)]
#[derive(Default)]
struct L2capOptions {
    omtu: u16,
    imtu: u16,
    flush_to: u16,
    mode: u8,
    fcs: u8,
    max_tx: u8,
    txwin_size: u16,
}

/// `struct bt_security`
#[repr(C)]
struct BtSecurity {
    level: u8,
    key_size: u8,
}

/// "AC:07:75:F0:31:02" -> bdaddr_t, least significant byte first. Done here
/// rather than with libbluetooth's str2ba(), the only function the daemon
/// used from it: the binary then needs nothing but GLib at runtime.
/// (Same acceptance as C's `sscanf("%2x:%2x:%2x:%2x:%2x:%2x%c")`: six groups of
/// one or two hex digits, nothing after.)
fn parse_bdaddr(address: &str) -> Option<BdAddr> {
    let parts: Vec<&str> = address.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut bdaddr = BdAddr::default();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 2 || !part.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        bdaddr.b[5 - i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(bdaddr)
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn strerror(err: i32) -> String {
    std::io::Error::from_raw_os_error(err)
        .to_string()
        .split(" (os error")
        .next()
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// Real L2CAP connection
// ---------------------------------------------------------------------------

struct Inner {
    socket_fd: Cell<RawFd>,
    state: Cell<BluetoothState>,
    address: RefCell<Option<String>>,

    data_callback: RefCell<Option<BtDataCallback>>,
    state_callback: RefCell<Option<BtStateCallback>>,

    /// Watch of the connected socket (C custom GSource)
    source: RefCell<Option<SourceId>>,

    /// Connection in progress
    connect_watch_id: RefCell<Option<SourceId>>,
    connect_timeout_id: RefCell<Option<SourceId>>,
}

/// Bluetooth connection context: the real L2CAP socket
/// (C `BluetoothConnection`). Cheap to clone (shared handle).
#[derive(Clone)]
pub struct BluetoothConnection(Rc<Inner>);

impl Default for BluetoothConnection {
    fn default() -> Self {
        Self::new()
    }
}

impl BluetoothConnection {
    /// Create a new Bluetooth connection context (C `bt_connection_new`)
    pub fn new() -> BluetoothConnection {
        BluetoothConnection(Rc::new(Inner {
            socket_fd: Cell::new(-1),
            state: Cell::new(BluetoothState::Disconnected),
            address: RefCell::new(None),
            data_callback: RefCell::new(None),
            state_callback: RefCell::new(None),
            source: RefCell::new(None),
            connect_watch_id: RefCell::new(None),
            connect_timeout_id: RefCell::new(None),
        }))
    }

    fn address(&self) -> String {
        self.0.address.borrow().clone().unwrap_or_default()
    }
}

impl Inner {
    fn set_state(&self, state: BluetoothState, error: Option<&str>) {
        self.state.set(state);
        let callback = self.state_callback.borrow().clone();
        if let Some(callback) = callback {
            callback(state, error);
        }
    }

    fn stop_connecting(&self) {
        if let Some(id) = self.connect_watch_id.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.connect_timeout_id.borrow_mut().take() {
            id.remove();
        }
    }

    fn close_socket(&self) {
        let fd = self.socket_fd.replace(-1);
        if fd >= 0 {
            // SAFETY: fd is a socket we opened and still own; it is closed once
            // (socket_fd is reset to -1 first).
            unsafe {
                libc::close(fd);
            }
        }
    }

    fn connect_failed(&self, error: &str) {
        self.stop_connecting();
        warn!(
            "Failed to connect to {}: {}",
            self.address.borrow().as_deref().unwrap_or("(null)"),
            error
        );
        self.close_socket();
        self.set_state(BluetoothState::Error, Some(error));
        // Leave the state machine ready for another attempt
        self.state.set(BluetoothState::Disconnected);
    }

    fn connect_succeeded(&self) {
        self.stop_connecting();
        info!(
            "Connected to {}",
            self.address.borrow().as_deref().unwrap_or("(null)")
        );
        self.set_state(BluetoothState::Connected, None);
    }

    fn disconnect(&self) {
        self.stop_connecting();

        if let Some(id) = self.source.borrow_mut().take() {
            id.remove();
        }

        self.close_socket();

        if self.state.get() != BluetoothState::Disconnected {
            self.set_state(BluetoothState::Disconnected, None);
        }
    }

    /// Writable once connected, or with SO_ERROR set if it failed
    fn on_connect_ready(&self, fd: RawFd) {
        *self.connect_watch_id.borrow_mut() = None;
        let mut err: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes into `err`, a c_int.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut err as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        if rc < 0 {
            err = errno();
        }

        if err == 0 {
            self.connect_succeeded();
        } else {
            self.connect_failed(&strerror(err));
        }
    }

    fn on_connect_timeout(&self) {
        *self.connect_timeout_id.borrow_mut() = None;
        self.connect_failed("Connection timed out");
    }

    /// The connected socket is readable, hung up or in error
    fn dispatch(&self, condition: IOCondition) -> ControlFlow {
        if condition.intersects(IOCondition::HUP | IOCondition::ERR | IOCondition::NVAL) {
            warn!("Socket error or hangup");
            // The source is being removed by returning Break
            *self.source.borrow_mut() = None;
            self.disconnect();
            return ControlFlow::Break;
        }

        if condition.contains(IOCondition::IN) {
            let mut buffer = [0u8; BT_MAX_PACKET_SIZE];
            // SAFETY: recv writes at most BT_MAX_PACKET_SIZE bytes into buffer.
            let len = unsafe {
                libc::recv(
                    self.socket_fd.get(),
                    buffer.as_mut_ptr() as *mut libc::c_void,
                    BT_MAX_PACKET_SIZE,
                    0,
                )
            };

            if len < 0 {
                let err = errno();
                if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                    warn!("Receive error: {}", strerror(err));
                    *self.source.borrow_mut() = None;
                    self.disconnect();
                    return ControlFlow::Break;
                }
            } else if len == 0 {
                info!("Connection closed by peer");
                *self.source.borrow_mut() = None;
                self.disconnect();
                return ControlFlow::Break;
            } else {
                let data = &buffer[..len as usize];
                aap_debug_print_packet("RX", data);
                let callback = self.data_callback.borrow().clone();
                if let Some(callback) = callback {
                    callback(data);
                }
            }
        }

        ControlFlow::Continue
    }
}

impl Drop for Inner {
    /// C `bt_connection_free`: disconnects
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl BtTransport for BluetoothConnection {
    fn set_data_callback(&self, callback: Option<BtDataCallback>) {
        *self.0.data_callback.borrow_mut() = callback;
    }

    fn set_state_callback(&self, callback: Option<BtStateCallback>) {
        *self.0.state_callback.borrow_mut() = callback;
    }

    fn connect(&self, address: &str) -> bool {
        let inner = &self.0;
        if inner.state.get() != BluetoothState::Disconnected {
            warn!("Cannot connect: already connected or connecting");
            return false;
        }

        let Some(bdaddr) = parse_bdaddr(address) else {
            warn!("Cannot connect: invalid address '{}'", address);
            return false;
        };

        *inner.address.borrow_mut() = Some(address.to_owned());

        // Create L2CAP socket, non-blocking from the start
        // SAFETY: plain socket(2) call; the fd is owned by `inner` from here.
        let fd = unsafe {
            libc::socket(
                libc::AF_BLUETOOTH,
                libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK,
                BTPROTO_L2CAP,
            )
        };
        inner.socket_fd.set(fd);
        if fd < 0 {
            let err = strerror(errno());
            warn!("Failed to create L2CAP socket: {}", err);
            inner.set_state(BluetoothState::Error, Some(&err));
            // Leave the state machine ready for another attempt
            inner.state.set(BluetoothState::Disconnected);
            return false;
        }

        // Set socket options
        let mut opts = L2capOptions::default();
        let mut optlen = std::mem::size_of::<L2capOptions>() as libc::socklen_t;
        // SAFETY: the kernel writes at most `optlen` bytes into `opts`, which
        // has the layout of struct l2cap_options; setsockopt reads it back.
        unsafe {
            if libc::getsockopt(
                fd,
                SOL_L2CAP,
                L2CAP_OPTIONS,
                &mut opts as *mut L2capOptions as *mut libc::c_void,
                &mut optlen,
            ) == 0
            {
                opts.imtu = BT_MAX_PACKET_SIZE as u16;
                opts.omtu = BT_MAX_PACKET_SIZE as u16;
                libc::setsockopt(
                    fd,
                    SOL_L2CAP,
                    L2CAP_OPTIONS,
                    &opts as *const L2capOptions as *const libc::c_void,
                    std::mem::size_of::<L2capOptions>() as libc::socklen_t,
                );
            }
        }

        // Wait for an encrypted link: some AirPods (seen with Pro 3) refuse the
        // channel on a link not encrypted yet ("Permission denied")
        let security = BtSecurity {
            level: BT_SECURITY_MEDIUM,
            key_size: 0,
        };
        // SAFETY: setsockopt reads size_of::<BtSecurity>() bytes from `security`.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                SOL_BLUETOOTH,
                BT_SECURITY,
                &security as *const BtSecurity as *const libc::c_void,
                std::mem::size_of::<BtSecurity>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            debug!("Could not ask for an encrypted link: {}", strerror(errno()));
        }

        // Prepare destination address
        let addr = SockaddrL2 {
            l2_family: libc::AF_BLUETOOTH as libc::sa_family_t,
            l2_psm: AIRPODS_L2CAP_PSM.to_le(), // htobs()
            l2_bdaddr: bdaddr,
            l2_cid: 0,
            l2_bdaddr_type: 0,
        };

        inner.set_state(BluetoothState::Connecting, None);

        info!(
            "Connecting to {} on PSM 0x{:04X}...",
            address, AIRPODS_L2CAP_PSM
        );

        // SAFETY: addr is a valid sockaddr_l2 of the size given.
        let rc = unsafe {
            libc::connect(
                fd,
                &addr as *const SockaddrL2 as *const libc::sockaddr,
                std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            inner.connect_succeeded();
            return true;
        }

        let err = errno();
        if err != libc::EINPROGRESS {
            inner.connect_failed(&strerror(err));
            return false;
        }

        // Writable once connected, or with SO_ERROR set if it failed
        let weak: Weak<Inner> = Rc::downgrade(inner);
        let watch = glib_unix::unix_fd_add_local(
            fd,
            IOCondition::OUT | IOCondition::ERR | IOCondition::HUP,
            move |fd, _condition| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_connect_ready(fd);
                }
                ControlFlow::Break
            },
        );
        *inner.connect_watch_id.borrow_mut() = Some(watch);

        let weak: Weak<Inner> = Rc::downgrade(inner);
        let timeout = glib::timeout_add_seconds_local(CONNECT_TIMEOUT_SEC, move || {
            if let Some(inner) = weak.upgrade() {
                inner.on_connect_timeout();
            }
            ControlFlow::Break
        });
        *inner.connect_timeout_id.borrow_mut() = Some(timeout);
        true
    }

    fn disconnect(&self) {
        self.0.disconnect();
    }

    fn is_connected(&self) -> bool {
        self.0.state.get() == BluetoothState::Connected
    }

    fn send(&self, data: &[u8]) -> isize {
        let inner = &self.0;
        if inner.socket_fd.get() < 0 || inner.state.get() != BluetoothState::Connected {
            warn!("Cannot send: not connected");
            return -1;
        }

        aap_debug_print_packet("TX", data);

        // SAFETY: send reads data.len() bytes from data.
        let sent = unsafe {
            libc::send(
                inner.socket_fd.get(),
                data.as_ptr() as *const libc::c_void,
                data.len(),
                0,
            )
        };
        if sent < 0 {
            let err = errno();
            warn!("Send failed: {}", strerror(err));
            if err == libc::ECONNRESET || err == libc::EPIPE || err == libc::ENOTCONN {
                inner.disconnect();
            }
        }

        sent
    }

    fn attach_to_mainloop(&self, _context: Option<&glib::MainContext>) -> bool {
        // Only the default context is used (aap_link passes NULL in C)
        let inner = &self.0;
        let fd = inner.socket_fd.get();
        if fd < 0 {
            warn!("Cannot attach: not connected");
            return false;
        }

        if inner.source.borrow().is_some() {
            warn!("Already attached to main loop");
            return false;
        }

        // A hangup or error alone is dispatched too (always reported by poll),
        // or poll() would spin
        let weak: Weak<Inner> = Rc::downgrade(inner);
        let id = glib_unix::unix_fd_add_local(
            fd,
            IOCondition::IN | IOCondition::HUP | IOCondition::ERR,
            move |_fd, condition| match weak.upgrade() {
                Some(inner) => inner.dispatch(condition),
                None => ControlFlow::Break,
            },
        );
        *inner.source.borrow_mut() = Some(id);

        true
    }
}

impl std::fmt::Debug for BluetoothConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BluetoothConnection")
            .field("address", &self.address())
            .field("state", &self.0.state.get())
            .field("socket_fd", &self.0.socket_fd.get())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bdaddr_reverses_bytes() {
        let a = parse_bdaddr("AC:07:75:F0:31:02").unwrap();
        assert_eq!(a.b, [0x02, 0x31, 0xF0, 0x75, 0x07, 0xAC]);
        assert!(parse_bdaddr("AC:07:75:F0:31").is_none());
        assert!(parse_bdaddr("AC:07:75:F0:31:02:").is_none());
        assert!(parse_bdaddr("AC:07:75:F0:31:0G").is_none());
        assert!(parse_bdaddr("AC:07:75:F0:31:002").is_none());
        assert_eq!(parse_bdaddr("1:2:3:4:5:6").unwrap().b, [6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn kernel_struct_layouts() {
        // Sizes of the kernel structs (x86-64 and others alike)
        assert_eq!(std::mem::size_of::<BdAddr>(), 6);
        assert_eq!(std::mem::size_of::<SockaddrL2>(), 14);
        assert_eq!(std::mem::size_of::<L2capOptions>(), 12);
        assert_eq!(std::mem::size_of::<BtSecurity>(), 2);
    }

    #[test]
    fn send_needs_connection() {
        let conn = BluetoothConnection::new();
        assert!(!conn.is_connected());
        assert_eq!(conn.send(&[1, 2, 3]), -1);
        assert!(!conn.attach_to_mainloop(None));
        // Invalid address: refused before any socket is opened
        assert!(!conn.connect("not an address"));
    }
}
