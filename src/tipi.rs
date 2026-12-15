//! Port of daemon/src/tipi.c
//!
//! Sharing the AirPods with an Apple device, like a Mac (once they take this
//! computer for one, see apple_identity). The AirPods only keep two hosts
//! together when one of them listed both; when the primary pod changes they
//! keep the host playing and drop the other, which has to come back by
//! itself. So:
//! - another device connected: list this computer and it, the one playing
//!   first, again when that changes or when the AirPods forget it;
//! - playback starts here: tell the AirPods this computer plays;
//! - dropped when the primary pod came out, the other one still worn,
//!   while another device played: connect again shortly, as an iPhone does.
//!   Not when another device takes them otherwise: the user chose it;
//! - alone after connecting: back from their case, the AirPods forgot the
//!   pair and may come to this computer first; another device only comes in
//!   while they are free (sending the list does not bring it). Reconnect
//!   once, whether one is around or not (the user turned switching on), but
//!   not if something already plays here; not again until the AirPods leave
//!   by themselves or the other device is seen.
//!
//! Sending and connecting are left to the callbacks.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::info;

use crate::aap_protocol::{
    aap_build_control_cmd, aap_build_priority_list, AapHosts, AAP_CTRL_OWNS_CONNECTION,
};

pub const TIPI_RECONNECT_TRIES: i32 = 3;
/// The same list again only after `list_repeat_ms`, and so many per session
/// at most: the AirPods answer with the table, possibly before taking it
pub const TIPI_LISTS_MAX: i32 = 8;

/// In the hosts table
const HOST_CONNECTED: u8 = 0x02; // Status
const HOST_LISTED: u8 = 0x01; // Flags: kept with the other one
const HOST_PLAYS: u8 = 0x02; // Flags: the one they play from

/// Sends a packet to the AirPods; false when not connected
pub type TipiSendFn = Box<dyn Fn(&[u8]) -> bool>;

pub struct TipiCallbacks {
    /// Send a packet to the AirPods; false when not connected
    pub send: TipiSendFn,
    /// Connect the AirPods again
    pub reconnect: Box<dyn Fn()>,
    /// Connecting them again after a drop, until the link opens or the
    /// attempts give up (optional)
    pub reconnecting: Option<Box<dyn Fn(bool)>>,
    /// Disconnect and connect them, so that they read this computer's
    /// identity again
    pub relink: Box<dyn Fn()>,
}

/// Delays (C: compile-time `#define`s, shortened by meson.build for the tests)
#[derive(Debug, Clone, Copy)]
pub struct TipiTimings {
    /// Connection attempts after being dropped, from the drop: the AirPods
    /// finish switching pods first (an iPhone comes back after about 6 s)
    pub reconnect_first_ms: u64,
    pub reconnect_next_ms: u64,
    /// The primary pod came out this recently: the AirPods drop a host while
    /// switching pods, usually 0.2 s later, but seen up to 8.6 s
    pub swap_window_ms: u64,
    /// Dropped again this soon after coming back: let it be
    pub again_ms: u64,
    /// After the last attempt, before giving up: BlueZ answers by then
    pub reconnect_give_up_ms: u64,
    /// The same list again only after this (see [`TIPI_LISTS_MAX`])
    pub list_repeat_ms: u64,
    /// Alone this long after the link opened: the other device would be in the
    /// table by then (seen within 2 s in 27 sessions); early, the reconnection
    /// happens while the pods go in the ears
    pub alone_check_ms: u64,
}

impl Default for TipiTimings {
    fn default() -> Self {
        TipiTimings {
            reconnect_first_ms: 2000,
            reconnect_next_ms: 5000,
            swap_window_ms: 10000,
            again_ms: 10000,
            reconnect_give_up_ms: 10000,
            list_repeat_ms: 2000,
            alone_check_ms: 3000,
        }
    }
}

#[derive(Default)]
struct State {
    enabled: bool,

    // Session
    known: bool, // This computer is in the table
    my_flags: u8,
    other: String, // Other host, connected or connecting
    other_connected: bool,
    partner: String,     // Other host seen connected, kept
    listed_with: String, // Last list sent
    listed_first: bool,  // With this computer first
    listed_us: i64,
    lists: i32,
    primary_in: bool,
    secondary_in: bool,
    primary_out_us: i64,        // When the primary pod came out, 0 if in
    back_us: i64,               // When reconnected after a drop
    playing_here: bool,         // The AirPods play from this computer
    alone_id: Option<SourceId>, // Checking that the other device came

    relinked: bool, // Reconnected for being alone: not again
    // until the AirPods leave by themselves
    in_case: bool,       // A pod is in the case
    alone_waiting: bool, // Alone, the pods still in the case
    recording: bool,     // An application records from them

    reconnect_id: Option<SourceId>,
    tries: i32,
    reconnecting: bool,
    freed: bool, // Nobody to tell any more (tipi_free)
}

struct Shared {
    callbacks: TipiCallbacks,
    timings: TipiTimings,
    state: RefCell<State>,
}

pub struct Tipi {
    shared: Rc<Shared>,
}

fn timeout(shared: &Rc<Shared>, ms: u64, f: fn(&Rc<Shared>)) -> SourceId {
    let weak: Weak<Shared> = Rc::downgrade(shared);
    glib::timeout_add_local(Duration::from_millis(ms), move || {
        if let Some(shared) = weak.upgrade() {
            f(&shared);
        }
        ControlFlow::Break
    })
}

fn set_reconnecting(shared: &Shared, reconnecting: bool) {
    {
        let mut st = shared.state.borrow_mut();
        if st.reconnecting == reconnecting {
            return;
        }
        st.reconnecting = reconnecting;
        if st.freed {
            return;
        }
    }
    if let Some(cb) = &shared.callbacks.reconnecting {
        cb(reconnecting);
    }
}

fn cancel_reconnect(shared: &Shared) {
    {
        let mut st = shared.state.borrow_mut();
        if let Some(id) = st.reconnect_id.take() {
            id.remove();
        }
        st.tries = 0;
    }
    set_reconnecting(shared, false);
}

fn cancel_alone_check(st: &mut State) {
    if let Some(id) = st.alone_id.take() {
        id.remove();
    }
}

fn reset_session(st: &mut State) {
    cancel_alone_check(st);
    st.playing_here = false;
    st.known = false;
    st.my_flags = 0;
    st.other.clear();
    st.other_connected = false;
    st.partner.clear();
    st.listed_with.clear();
    st.listed_first = false;
    st.listed_us = 0;
    st.lists = 0;
    st.primary_in = false;
    st.secondary_in = false;
    st.primary_out_us = 0;
    st.in_case = false;
    st.alone_waiting = false;
}

fn on_alone_check(shared: &Rc<Shared>) {
    {
        let mut st = shared.state.borrow_mut();
        st.alone_id = None;
        // Playing here: the user chose this computer. Not once it stops either:
        // a pause or a gap between videos would cut the AirPods mid-session
        // Recording (the HD microphone): a reconnection would cut it, and the
        // AirPods may have dropped for it
        if !st.enabled || !st.partner.is_empty() || st.relinked || st.playing_here || st.recording {
            return;
        }
        // Still in the case: once a pod is worn, not to cut them for nothing
        if st.in_case && !st.primary_in && !st.secondary_in {
            st.alone_waiting = true;
            return;
        }

        st.relinked = true;
    }
    info!(
        "The AirPods keep this computer alone: reconnecting once so that another \
         Apple device can join"
    );
    (shared.callbacks.relink)();
}

/// Both listed, the one playing first. Again when that changes, and when
/// the AirPods forgot it: the pod taking over as primary may not know it.
fn update_list(shared: &Rc<Shared>, my_address: &str) {
    let (packet, mine_first, now) = {
        let st = shared.state.borrow();
        let mine_first = (st.my_flags & HOST_PLAYS) != 0;
        let same =
            st.listed_with.eq_ignore_ascii_case(&st.partner) && st.listed_first == mine_first;
        if same && (st.my_flags & HOST_LISTED) != 0 {
            return;
        }
        let now = glib::monotonic_time();
        if (same && now - st.listed_us < (shared.timings.list_repeat_ms as i64) * 1000)
            || st.lists >= TIPI_LISTS_MAX
        {
            return;
        }

        let addresses: [&str; 2] = if mine_first {
            [my_address, &st.partner]
        } else {
            [&st.partner, my_address]
        };
        let Some(packet) = aap_build_priority_list(&addresses) else {
            return;
        };
        (packet, mine_first, now)
    };

    info!(
        "Asking the AirPods to keep this computer with the other device ({} first)",
        if mine_first {
            "this computer"
        } else {
            "the other device"
        }
    );
    if !(shared.callbacks.send)(&packet) {
        return;
    }
    let mut st = shared.state.borrow_mut();
    st.listed_with = st.partner.clone();
    st.listed_first = mine_first;
    st.listed_us = now;
    st.lists += 1;
}

fn on_give_up(shared: &Rc<Shared>) {
    shared.state.borrow_mut().reconnect_id = None;
    info!("The AirPods stay with the other device");
    set_reconnecting(shared, false);
}

fn on_reconnect(shared: &Rc<Shared>) {
    let tries = {
        let mut st = shared.state.borrow_mut();
        st.reconnect_id = None;
        st.tries += 1;
        st.tries
    };
    info!("Connecting the AirPods again ({tries}/{TIPI_RECONNECT_TRIES})");
    (shared.callbacks.reconnect)();

    let mut st = shared.state.borrow_mut();
    let t = shared.timings;
    st.reconnect_id = Some(if st.tries >= TIPI_RECONNECT_TRIES {
        timeout(shared, t.reconnect_give_up_ms, on_give_up)
    } else {
        timeout(shared, t.reconnect_next_ms, on_reconnect)
    });
}

impl Tipi {
    pub fn new(callbacks: TipiCallbacks) -> Tipi {
        Tipi::with_timings(callbacks, TipiTimings::default())
    }

    /// Same, with other delays (the tests shorten them)
    pub fn with_timings(callbacks: TipiCallbacks, timings: TipiTimings) -> Tipi {
        Tipi {
            shared: Rc::new(Shared {
                callbacks,
                timings,
                state: RefCell::new(State::default()),
            }),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.shared.state.borrow_mut().enabled = enabled;
        if !enabled {
            cancel_reconnect(&self.shared);
            cancel_alone_check(&mut self.shared.state.borrow_mut());
        }
    }

    /// The link to the AirPods opened: a new session; call once it is
    /// announced, the end of a reconnection follows
    pub fn link_opened(&self) {
        {
            let mut st = self.shared.state.borrow_mut();
            st.back_us = if st.reconnecting {
                glib::monotonic_time()
            } else {
                0
            };
        }
        cancel_reconnect(&self.shared);
        let mut st = self.shared.state.borrow_mut();
        reset_session(&mut st);
        if st.enabled {
            st.alone_id = Some(timeout(
                &self.shared,
                self.shared.timings.alone_check_ms,
                on_alone_check,
            ));
        }
    }

    /// The hosts table, with this computer's address (empty when unknown)
    pub fn hosts_changed(&self, hosts: &AapHosts, my_address: &str) {
        let list = {
            let mut st = self.shared.state.borrow_mut();
            st.known = false;
            st.other.clear();
            st.other_connected = false;
            for host in &hosts.hosts {
                if !my_address.is_empty() && host.address.eq_ignore_ascii_case(my_address) {
                    st.known = true;
                    st.my_flags = host.flags;
                } else if host.status != 0 && !st.other_connected {
                    // Rather the one connected
                    st.other = host.address.clone();
                    st.other_connected = host.status == HOST_CONNECTED;
                }
            }

            if st.other_connected {
                st.partner = st.other.clone();
                st.relinked = false;
            }
            st.enabled && st.known && !st.partner.is_empty()
        };
        if list {
            update_list(&self.shared, my_address);
        }
    }

    /// Ear detection, as the AirPods report it (primary and secondary pod)
    pub fn ear_changed(&self, primary_in: bool, secondary_in: bool, in_case: bool) {
        let mut st = self.shared.state.borrow_mut();
        st.in_case = in_case;
        if st.alone_waiting && (primary_in || secondary_in) && st.alone_id.is_none() {
            st.alone_waiting = false;
            st.alone_id = Some(timeout(
                &self.shared,
                self.shared.timings.alone_check_ms,
                on_alone_check,
            ));
        }
        if st.primary_in && !primary_in {
            st.primary_out_us = glib::monotonic_time();
        } else if primary_in {
            st.primary_out_us = 0;
        }
        st.primary_in = primary_in;
        st.secondary_in = secondary_in;
    }

    /// A player started playing here
    pub fn playback_started(&self) {
        {
            let st = self.shared.state.borrow();
            if !st.enabled || !st.known || st.other.is_empty() || (st.my_flags & HOST_PLAYS) != 0 {
                return;
            }
        }
        let plays: u8 = 0x01;
        let packet = aap_build_control_cmd(AAP_CTRL_OWNS_CONNECTION, &[plays]);
        info!("Telling the AirPods this computer plays");
        (self.shared.callbacks.send)(&packet);
    }

    /// The source the AirPods play from: "computer", "other" or "none" (None
    /// once the link closed)
    pub fn source_changed(&self, source: Option<&str>) {
        self.shared.state.borrow_mut().playing_here = source == Some("computer");
    }

    /// The link closed; `left`: by the AirPods (closed, or lost: they stop
    /// answering when a third device comes in), not by this computer
    pub fn link_closed(&self, left: bool) {
        let shared = &self.shared;
        let t = shared.timings;
        {
            let mut st = shared.state.borrow_mut();
            // Dropped for the device playing as the pods switched, still listening
            let now = glib::monotonic_time();
            let swapping = st.secondary_in
                && st.primary_out_us > 0
                && now - st.primary_out_us < (t.swap_window_ms as i64) * 1000;
            let again = st.back_us > 0 && now - st.back_us < (t.again_ms as i64) * 1000;
            let dropped = st.enabled
                && left
                && st.known
                && !st.other.is_empty()
                && (st.my_flags & HOST_PLAYS) == 0
                && swapping
                && !again;
            // Put away (they leave once a pod is in the case): the next time they
            // come alone is worth a reconnection again. Not after a drop while worn
            // (a radio timeout, the AirPods hesitating with another device): it
            // would cut them again each time they come back.
            if left {
                st.relinked = !st.in_case;
            }
            reset_session(&mut st);
            if !dropped || st.reconnect_id.is_some() {
                return;
            }

            info!("The AirPods left this computer for the other device: connecting again");
            st.tries = 0;
            st.reconnect_id = Some(timeout(shared, t.reconnect_first_ms, on_reconnect));
        }
        set_reconnecting(shared, true);
    }

    /// An application records from the AirPods (HD microphone): no reconnection
    /// for being alone meanwhile
    pub fn set_recording(&self, recording: bool) {
        self.shared.state.borrow_mut().recording = recording;
    }
}

impl Drop for Tipi {
    fn drop(&mut self) {
        self.shared.state.borrow_mut().freed = true; // Nobody to tell any more
        cancel_reconnect(&self.shared);
        cancel_alone_check(&mut self.shared.state.borrow_mut());
    }
}
