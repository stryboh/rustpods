//! Port of daemon/src/media_control.c: media control via the MPRIS D-Bus
//! interface. Handles pause/play when the AirPods are removed from the ears,
//! track changes from the stem, pausing for sleep and for another device.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gio::prelude::*;
use glib::Variant;
use log::{debug, info, warn};

const MPRIS_DBUS_NAME_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_DBUS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/* Players are called asynchronously, and a frozen one (e.g. a stuck
 * browser) must not hold the others back for long */
const PLAYER_CALL_TIMEOUT_MS: i32 = 2000;

const USEC_PER_SEC: i64 = 1_000_000;

/// Called for each player paused because the user fell asleep
pub type PausedForSleepCallback = Box<dyn Fn(&str)>;
/// Called when any MPRIS player starts playing
pub type PlaybackStartedCallback = Box<dyn Fn()>;

/// Ear detection mode for auto-pause behavior
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum EarPauseMode {
    /// Don't pause on ear removal
    Disabled = 0,
    /// Pause when one pod is removed
    #[default]
    OneOut = 1,
    /// Pause when both pods are removed
    BothOut = 2,
}

impl EarPauseMode {
    /// From the D-Bus / config integer (0-2); anything else is Disabled-like
    /// in C (no pause), mapped to Disabled here.
    pub fn from_i32(mode: i32) -> EarPauseMode {
        match mode {
            1 => EarPauseMode::OneOut,
            2 => EarPauseMode::BothOut,
            _ => EarPauseMode::Disabled,
        }
    }
}

struct Inner {
    connection: gio::DBusConnection,
    ear_pause_mode: Cell<EarPauseMode>,
    /// The AirPods play from another device (a call on the iPhone, say): the
    /// buds going in and out don't touch the players here. Not in C.
    elsewhere: Cell<bool>,

    /* Track which players we paused, by unique bus name: another instance
     * of the same app may take the well-known name meanwhile */
    paused_players: RefCell<Vec<String>>,
    /// Paused because another device took the AirPods
    handoff_players: RefCell<Vec<String>>,
    /// Resumes so far, to spot pauses that land after one
    resume_count: Cell<u32>,
    /// The same for the other device's borrows
    handoff_resumes: Cell<u32>,
    /// Pending player calls, cancelled on drop
    cancellable: gio::Cancellable,

    /* Previous ear state for edge detection */
    prev_left_in_ear: Cell<bool>,
    prev_right_in_ear: Cell<bool>,
    prev_state_valid: Cell<bool>,

    /* Any MPRIS player starting to play */
    playback_subscription: RefCell<Option<gio::SignalSubscription>>,
    /* Sender -> last PlaybackStatus, so that a repeated "Playing" is not a
     * start, and to know whether something plays here. Players that quit
     * are dropped (NameOwnerChanged). */
    player_status: RefCell<HashMap<String, String>>,
    /// Last one whose status changed: skipped when none plays
    last_player: RefCell<Option<String>>,
    name_owner_subscription: RefCell<Option<gio::SignalSubscription>>,
    playback_started_callback: RefCell<Option<Rc<PlaybackStartedCallback>>>,
    paused_for_sleep_callback: RefCell<Option<Rc<PausedForSleepCallback>>>,
}

/// Media control instance. Dropping it cancels the calls in flight.
pub struct MediaControl {
    inner: Rc<Inner>,
}

/// A pause in progress on one player
struct PauseOp {
    mc: Weak<Inner>,
    player: String,
    /// Unique name of the player's connection
    owner: String,
    /// mc.resume_count when the pause started
    resume_count: u32,
    /// Not resumed with the ears; rewound
    for_sleep: bool,
    /// Not resumed with the ears either
    for_handoff: bool,
    /// mc.handoff_resumes when the handoff pause started
    handoff_resumes: u32,
    rewind_seconds: i32,
}

/// What to do with the players found playing
#[derive(Clone, Copy, Default)]
struct PauseRequest {
    for_sleep: bool,
    for_handoff: bool,
    handoff_resumes: u32,
    rewind_seconds: i32,
}

/* Whether a call failed because the MediaControl is gone (op/mc unusable) */
fn call_cancelled(error: &glib::Error) -> bool {
    error.matches(gio::IOErrorEnum::Cancelled)
}

impl Inner {
    fn on_player_properties_changed(&self, sender_name: &str, parameters: &Variant) {
        let changed = parameters.child_value(1);
        let dict = glib::VariantDict::new(Some(&changed));
        let Some(status) = dict
            .lookup_value("PlaybackStatus", Some(glib::VariantTy::STRING))
            .and_then(|v| v.str().map(str::to_owned))
        else {
            return;
        };

        /* Players say "Playing" again when the audio route changes: only a
         * change to it is a start (a sender never seen counts as one) */
        let started = {
            let mut table = self.player_status.borrow_mut();
            let prev = table.get(sender_name).map(String::as_str);
            let started = prev != Some("Playing") && status == "Playing";
            table.insert(sender_name.to_owned(), status);
            started
        };
        *self.last_player.borrow_mut() = Some(sender_name.to_owned());
        if started {
            let callback = self.playback_started_callback.borrow().clone();
            if let Some(callback) = callback {
                callback();
            }
        }
    }

    /* A player quit (its unique name lost its owner): it no longer plays */
    fn on_name_owner_changed(&self, parameters: &Variant) {
        let Some((name, _old, new_owner)) = parameters.get::<(String, String, String)>() else {
            return;
        };
        if new_owner.is_empty() {
            self.player_status.borrow_mut().remove(&name);
            let mut last = self.last_player.borrow_mut();
            if last.as_deref() == Some(name.as_str()) {
                *last = None;
            }
        }
    }

    fn player_call(
        &self,
        player: &str,
        method: &str,
        callback: impl FnOnce(Result<Variant, glib::Error>) + 'static,
    ) {
        self.connection.call(
            Some(player),
            MPRIS_DBUS_PATH,
            MPRIS_PLAYER_INTERFACE,
            method,
            None,
            None,
            gio::DBusCallFlags::NONE,
            PLAYER_CALL_TIMEOUT_MS,
            Some(&self.cancellable),
            callback,
        );
    }

    fn player_play(&self, player: &str) {
        let player_name = player.to_owned();
        self.player_call(player, "Play", move |result| match result {
            Ok(_) => info!("Resumed media player: {player_name}"),
            Err(error) => {
                if !call_cancelled(&error) {
                    debug!("Failed to play {}: {}", player_name, error.message());
                }
            }
        });
    }

    fn on_pause_done(op: PauseOp, result: Result<Variant, glib::Error>) {
        if let Err(error) = result {
            if !call_cancelled(&error) {
                debug!("Failed to pause {}: {}", op.player, error.message());
            }
            return;
        }
        let Some(mc) = op.mc.upgrade() else { return };

        info!("Paused media player: {} ({})", op.player, op.owner);

        if op.for_handoff {
            /* The other device let go while the player was being paused */
            if mc.handoff_resumes.get() != op.handoff_resumes {
                mc.player_play(&op.owner);
            } else {
                let mut list = mc.handoff_players.borrow_mut();
                if !list.contains(&op.owner) {
                    list.push(op.owner.clone());
                }
            }
            return;
        }

        if op.for_sleep {
            /* Replay what was missed while falling asleep (offset in µs) */
            if op.rewind_seconds > 0 {
                let player = op.player.clone();
                mc.connection.call(
                    Some(&op.owner),
                    MPRIS_DBUS_PATH,
                    MPRIS_PLAYER_INTERFACE,
                    "Seek",
                    Some(&(-(op.rewind_seconds as i64) * USEC_PER_SEC,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    PLAYER_CALL_TIMEOUT_MS,
                    Some(&mc.cancellable),
                    move |result| match result {
                        Ok(_) => info!("Rewound media player: {player}"),
                        Err(error) => {
                            if !call_cancelled(&error) {
                                info!("Could not rewind {}: {}", player, error.message());
                            }
                        }
                    },
                );
            }
            let callback = mc.paused_for_sleep_callback.borrow().clone();
            if let Some(callback) = callback {
                callback(&op.player);
            }
            return;
        }

        if mc.resume_count.get() != op.resume_count {
            /* The pods went back in while the player was being paused */
            mc.player_play(&op.owner);
        } else {
            let mut list = mc.paused_players.borrow_mut();
            if !list.contains(&op.owner) {
                list.push(op.owner.clone());
            }
        }
    }

    fn on_status_done(op: PauseOp, result: Result<Variant, glib::Error>) {
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                if !call_cancelled(&error) {
                    debug!(
                        "Failed to get playback status from {}: {}",
                        op.player,
                        error.message()
                    );
                }
                return;
            }
        };
        let Some(mc) = op.mc.upgrade() else { return };

        let status = reply.child_value(0).as_variant();
        let playing = status.as_ref().and_then(|s| s.str()) == Some("Playing");

        /* Only the players actually playing are paused, and later resumed */
        if playing
            && (op.for_sleep
                || (op.for_handoff && mc.handoff_resumes.get() == op.handoff_resumes)
                || (!op.for_handoff && mc.resume_count.get() == op.resume_count))
        {
            let owner = op.owner.clone();
            mc.player_call(&owner, "Pause", move |result| {
                Inner::on_pause_done(op, result)
            });
        }
    }

    fn on_owner_done(mut op: PauseOp, result: Result<Variant, glib::Error>) {
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                if !call_cancelled(&error) {
                    debug!(
                        "Failed to get the owner of {}: {}",
                        op.player,
                        error.message()
                    );
                }
                return;
            }
        };
        let Some(mc) = op.mc.upgrade() else { return };
        let Some((owner,)) = reply.get::<(String,)>() else {
            return;
        };
        op.owner = owner;

        /* From now on, only this connection: the one paused is the one resumed */
        let owner = op.owner.clone();
        mc.connection.call(
            Some(&owner),
            MPRIS_DBUS_PATH,
            DBUS_PROPERTIES_INTERFACE,
            "Get",
            Some(&(MPRIS_PLAYER_INTERFACE, "PlaybackStatus").to_variant()),
            Some(glib::VariantTy::new("(v)").unwrap()),
            gio::DBusCallFlags::NONE,
            PLAYER_CALL_TIMEOUT_MS,
            Some(&mc.cancellable),
            move |result| Inner::on_status_done(op, result),
        );
    }

    fn on_list_names_done(
        weak: Weak<Inner>,
        request: PauseRequest,
        result: Result<Variant, glib::Error>,
    ) {
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                if !call_cancelled(&error) {
                    warn!("Failed to list D-Bus names: {}", error.message());
                }
                return;
            }
        };
        let Some(mc) = weak.upgrade() else { return };

        let Some((names,)) = reply.get::<(Vec<String>,)>() else {
            return;
        };
        for name in names {
            if !name.starts_with(MPRIS_DBUS_NAME_PREFIX) {
                continue;
            }

            let op = PauseOp {
                mc: weak.clone(),
                player: name.clone(),
                owner: String::new(),
                resume_count: mc.resume_count.get(),
                for_sleep: request.for_sleep,
                for_handoff: request.for_handoff,
                handoff_resumes: request.handoff_resumes,
                rewind_seconds: request.rewind_seconds,
            };
            mc.connection.call(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                Some(&(name.as_str(),).to_variant()),
                Some(glib::VariantTy::new("(s)").unwrap()),
                gio::DBusCallFlags::NONE,
                PLAYER_CALL_TIMEOUT_MS,
                Some(&mc.cancellable),
                move |result| Inner::on_owner_done(op, result),
            );
        }
    }

    fn list_names_then_pause(self: &Rc<Self>, request: PauseRequest) {
        let weak = Rc::downgrade(self);
        /* For each player: playing? -> pause */
        self.connection.call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ListNames",
            None,
            Some(glib::VariantTy::new("(as)").unwrap()),
            gio::DBusCallFlags::NONE,
            PLAYER_CALL_TIMEOUT_MS,
            Some(&self.cancellable),
            move |result| Inner::on_list_names_done(weak, request, result),
        );
    }

    fn pause_playing(self: &Rc<Self>, for_sleep: bool, rewind_seconds: i32) {
        self.list_names_then_pause(PauseRequest {
            for_sleep,
            rewind_seconds,
            ..Default::default()
        });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        /* Pending calls must not reach the freed MediaControl */
        self.cancellable.cancel();
        /* Signal subscriptions unsubscribe when dropped */
        self.playback_subscription.borrow_mut().take();
        self.name_owner_subscription.borrow_mut().take();
    }
}

impl MediaControl {
    /// Create a new media control instance on the session bus; None if the
    /// session bus is unavailable.
    pub fn new() -> Option<MediaControl> {
        let connection = match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
            Ok(connection) => connection,
            Err(error) => {
                warn!("Failed to connect to session bus: {}", error.message());
                return None;
            }
        };

        let inner = Rc::new(Inner {
            connection: connection.clone(),
            ear_pause_mode: Cell::new(EarPauseMode::OneOut), /* Default: pause when one pod is removed */
            elsewhere: Cell::new(false),
            paused_players: RefCell::new(Vec::new()),
            handoff_players: RefCell::new(Vec::new()),
            resume_count: Cell::new(0),
            handoff_resumes: Cell::new(0),
            cancellable: gio::Cancellable::new(),
            prev_left_in_ear: Cell::new(false),
            prev_right_in_ear: Cell::new(false),
            prev_state_valid: Cell::new(false),
            playback_subscription: RefCell::new(None),
            player_status: RefCell::new(HashMap::new()),
            last_player: RefCell::new(None),
            name_owner_subscription: RefCell::new(None),
            playback_started_callback: RefCell::new(None),
            paused_for_sleep_callback: RefCell::new(None),
        });

        let weak = Rc::downgrade(&inner);
        let playback = connection.subscribe_to_signal(
            None,
            Some(DBUS_PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            Some(MPRIS_DBUS_PATH),
            Some(MPRIS_PLAYER_INTERFACE),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_player_properties_changed(signal.sender_name, signal.parameters);
                }
            },
        );
        let weak = Rc::downgrade(&inner);
        let name_owner = connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_name_owner_changed(signal.parameters);
                }
            },
        );
        *inner.playback_subscription.borrow_mut() = Some(playback);
        *inner.name_owner_subscription.borrow_mut() = Some(name_owner);

        Some(MediaControl { inner })
    }

    /// Be told when a player starts playing (e.g. to connect the AirPods).
    pub fn set_playback_started_callback(&self, callback: Option<PlaybackStartedCallback>) {
        *self.inner.playback_started_callback.borrow_mut() = callback.map(Rc::new);
    }

    /// Called for each player paused because the user fell asleep.
    pub fn set_paused_for_sleep_callback(&self, callback: Option<PausedForSleepCallback>) {
        *self.inner.paused_for_sleep_callback.borrow_mut() = callback.map(Rc::new);
    }

    /// The AirPods play from another device (true) or not: while they do, ear
    /// detection leaves the players alone. A bud put back in during an iPhone
    /// call resumed the music here, which took the AirPods from the call.
    pub fn set_elsewhere(&self, elsewhere: bool) {
        if self.inner.elsewhere.replace(elsewhere) != elsewhere {
            info!(
                "Ear detection: the AirPods play {}",
                if elsewhere {
                    "from another device, players left alone"
                } else {
                    "here again"
                }
            );
        }
    }

    pub fn set_ear_pause_mode(&self, mode: EarPauseMode) {
        self.inner.ear_pause_mode.set(mode);
        info!("Ear pause mode set to: {}", mode as i32);
    }

    /// Whether a player plays here, from the changes seen since the start
    /// (needs the playback started callback in C; always tracked here).
    pub fn is_playing(&self) -> bool {
        self.inner
            .player_status
            .borrow()
            .values()
            .any(|status| status == "Playing")
    }

    /// Next (or previous) track on the player that plays, else the last one used.
    ///
    /// shortcut: a player paused since before the daemon started is unknown, so
    /// nothing skips until one plays or pauses; ask the players if it matters
    pub fn skip(&self, next: bool) {
        let mc = &self.inner;
        let player = {
            let table = mc.player_status.borrow();
            table
                .iter()
                .find(|(_, status)| status.as_str() == "Playing")
                .map(|(name, _)| name.clone())
                .or_else(|| mc.last_player.borrow().clone())
        };
        let Some(player) = player else {
            info!("Stem press: no media player to change the track of");
            return;
        };

        let method = if next { "Next" } else { "Previous" };
        info!("Stem press: {method} on {player}");
        let player_name = player.clone();
        mc.player_call(&player, method, move |result| {
            if let Err(error) = result {
                if !call_cancelled(&error) {
                    info!(
                        "Failed to change the track of {}: {}",
                        player_name,
                        error.message()
                    );
                }
            }
        });
    }

    /// Update ear detection state - will trigger pause/play as needed.
    pub fn on_ear_detection_changed(&self, left_in_ear: bool, right_in_ear: bool) {
        let mc = &self.inner;
        let mode = mc.ear_pause_mode.get();
        if mode == EarPauseMode::Disabled {
            return;
        }

        let mut should_pause = false;
        let mut should_resume = false;

        /* Calculate current state based on mode */
        let (pods_out, pods_in) = match mode {
            /* Pause if at least one pod is removed */
            EarPauseMode::OneOut => (!left_in_ear || !right_in_ear, left_in_ear && right_in_ear),
            /* Pause only if both pods are removed */
            EarPauseMode::BothOut => (!left_in_ear && !right_in_ear, left_in_ear || right_in_ear),
            EarPauseMode::Disabled => return,
        };

        /* Detect transitions (edge detection) */
        if mc.prev_state_valid.get() {
            let prev_left = mc.prev_left_in_ear.get();
            let prev_right = mc.prev_right_in_ear.get();
            let prev_pods_out = match mode {
                EarPauseMode::OneOut => !prev_left || !prev_right,
                EarPauseMode::BothOut => !prev_left && !prev_right,
                EarPauseMode::Disabled => false,
            };

            /* Transition from in-ear to out-of-ear: pause */
            if !prev_pods_out && pods_out {
                should_pause = true;
            }

            /* Transition from out-of-ear to in-ear: resume */
            if prev_pods_out && pods_in {
                should_resume = true;
            }
        }

        /* Update previous state */
        mc.prev_left_in_ear.set(left_in_ear);
        mc.prev_right_in_ear.set(right_in_ear);
        mc.prev_state_valid.set(true);

        /* Execute actions */
        if mc.elsewhere.get() && (should_pause || should_resume) {
            info!("Ear detection: the AirPods play from another device, not touching the players");
            return;
        }
        if should_pause {
            info!("Ear detection: pods removed, pausing media");
            self.pause_all();
        } else if should_resume {
            info!("Ear detection: pods inserted, resuming media");
            self.resume();
        }
    }

    /// Pause all playing media players (asynchronous: returns at once, the
    /// players answer from the main loop).
    pub fn pause_all(&self) {
        /* Forget the players paused last time: this is a new pause */
        self.inner.paused_players.borrow_mut().clear();

        /* Then pause the players playing, and remember them */
        self.inner.pause_playing(false, 0);
    }

    /// Pause the players playing because another device took the AirPods: not
    /// resumed when the AirPods go back in.
    pub fn pause_for_handoff(&self) {
        let mc = &self.inner;
        /* A new handoff: the players to resume are the ones paused now */
        mc.handoff_players.borrow_mut().clear();

        mc.list_names_then_pause(PauseRequest {
            for_handoff: true,
            handoff_resumes: mc.handoff_resumes.get(),
            ..Default::default()
        });
    }

    /// Resume the players paused by [`MediaControl::pause_for_handoff`].
    pub fn resume_handoff(&self) {
        let mc = &self.inner;
        /* Pauses still in flight will resume their player themselves */
        mc.handoff_resumes
            .set(mc.handoff_resumes.get().wrapping_add(1));
        let players = std::mem::take(&mut *mc.handoff_players.borrow_mut());
        for player in &players {
            info!("Resuming media player: {player}");
            mc.player_play(player);
        }
    }

    /// Pause the players playing because the user fell asleep: not resumed
    /// when the AirPods go back in, and rewound by this many seconds.
    pub fn pause_for_sleep(&self, rewind_seconds: i32) {
        self.inner.pause_playing(true, rewind_seconds);
    }

    /// Resume media players that were paused by us.
    pub fn resume(&self) {
        let mc = &self.inner;
        /* Pauses still in flight will resume their player themselves */
        mc.resume_count.set(mc.resume_count.get().wrapping_add(1));

        /* Resume only players that we paused, then clear the list */
        let players = std::mem::take(&mut *mc.paused_players.borrow_mut());
        for player in &players {
            mc.player_play(player);
        }
    }

    /// The AirPods left: the next session starts from scratch.
    pub fn session_ended(&self) {
        /* Otherwise the first ear state of the next session reads as a change */
        self.inner.prev_state_valid.set(false);
        self.inner.paused_players.borrow_mut().clear();
    }
}
