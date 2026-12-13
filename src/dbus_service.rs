//! Port of daemon/src/dbus_service.c: D-Bus service for the clients
//! (GNOME extension in EarPort; Waybar glue / earport-hypr.py here).
//!
//! The service exposes `io.github.anoryth.EarPort` on the session bus, object
//! `/io/github/anoryth/EarPort`, interface `io.github.anoryth.EarPort1`. The
//! introspection XML, property names and types, methods, signals and errors
//! are identical to the C daemon.
//!
//! Like the C version it depends on no other daemon module: it reads a shared
//! AirPods state and calls back into main.rs for commands.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gio::prelude::*;
use glib::{Variant, VariantTy};
use log::{info, warn};

// TODO(merge): use crate::airpods_state / crate::airpods_settings instead of
// this stand-in (it mirrors the C structs and helpers dbus_service.c uses).
pub use self::standin::*;

/* D-Bus service constants */
pub const DBUS_SERVICE_NAME: &str = "io.github.anoryth.EarPort";
pub const DBUS_OBJECT_PATH: &str = "/io/github/anoryth/EarPort";
pub const DBUS_INTERFACE_NAME: &str = "io.github.anoryth.EarPort1";

/// Version announced in the `Version` property (meson's project version in C).
/// Lets the extension, updated separately, spot an old service.
// TODO(merge): move to the crate root if other modules need it.
pub const EARPORT_VERSION: &str = "0.8.1";

/* D-Bus introspection XML */
const INTROSPECTION_XML: &str = concat!(
    "<node>",
    "  <interface name='io.github.anoryth.EarPort1'>",
    "    <property name='Version' type='s' access='read'/>",
    "    <property name='Connected' type='b' access='read'/>",
    "    <property name='DeviceName' type='s' access='read'/>",
    "    <property name='DeviceAddress' type='s' access='read'/>",
    "    <property name='DeviceModel' type='s' access='read'/>",
    "    <property name='DisplayName' type='s' access='read'/>",
    "    <property name='IsHeadphones' type='b' access='read'/>",
    "    <property name='SupportsANC' type='b' access='read'/>",
    "    <property name='SupportsAdaptive' type='b' access='read'/>",
    "    <property name='BatteryLeft' type='i' access='read'/>",
    "    <property name='BatteryRight' type='i' access='read'/>",
    "    <property name='BatteryCase' type='i' access='read'/>",
    "    <property name='ChargingLeft' type='b' access='read'/>",
    "    <property name='ChargingRight' type='b' access='read'/>",
    "    <property name='ChargingCase' type='b' access='read'/>",
    "    <property name='ListeningTimeRemaining' type='i' access='read'/>",
    "    <property name='NoiseControlMode' type='s' access='read'/>",
    "    <property name='ConversationalAwareness' type='b' access='read'/>",
    "    <property name='LeftInEar' type='b' access='read'/>",
    "    <property name='RightInEar' type='b' access='read'/>",
    "    <property name='InCase' type='b' access='read'/>",
    "    <property name='AdaptiveNoiseLevel' type='i' access='read'/>",
    "    <property name='EarPauseMode' type='i' access='read'/>",
    "    <property name='ListeningModeOff' type='b' access='read'/>",
    "    <property name='ListeningModeTransparency' type='b' access='read'/>",
    "    <property name='ListeningModeANC' type='b' access='read'/>",
    "    <property name='ListeningModeAdaptive' type='b' access='read'/>",
    "    <property name='Settings' type='a{sv}' access='read'/>",
    "    <property name='NearbyBattery' type='a{sv}' access='read'/>",
    "    <property name='AutoConnect' type='b' access='read'/>",
    "    <property name='StemTrackControls' type='b' access='read'/>",
    "    <property name='AppleHandoff' type='b' access='read'/>",
    "    <property name='HdMic' type='b' access='read'/>",
    "    <property name='HdMicAvailable' type='b' access='read'/>",
    "    <property name='AudioSource' type='s' access='read'/>",
    "    <property name='Reconnecting' type='b' access='read'/>",
    "    <method name='SetNoiseControlMode'>",
    "      <arg type='s' name='mode' direction='in'/>",
    "    </method>",
    "    <method name='SetConversationalAwareness'>",
    "      <arg type='b' name='enabled' direction='in'/>",
    "    </method>",
    "    <method name='SetAdaptiveNoiseLevel'>",
    "      <arg type='i' name='level' direction='in'/>",
    "    </method>",
    "    <method name='SetEarPauseMode'>",
    "      <arg type='i' name='mode' direction='in'/>",
    "    </method>",
    "    <method name='SetListeningModes'>",
    "      <arg type='b' name='off' direction='in'/>",
    "      <arg type='b' name='transparency' direction='in'/>",
    "      <arg type='b' name='anc' direction='in'/>",
    "      <arg type='b' name='adaptive' direction='in'/>",
    "    </method>",
    "    <method name='SetSetting'>",
    "      <arg type='s' name='key' direction='in'/>",
    "      <arg type='v' name='value' direction='in'/>",
    "    </method>",
    "    <method name='ClaimAudio'/>",
    "    <method name='Connect'/>",
    "    <method name='ResearchSend'>",
    "      <arg type='ay' name='packet' direction='in'/>",
    "    </method>",
    "    <method name='SetAppleHandoff'>",
    "      <arg type='b' name='enabled' direction='in'/>",
    "    </method>",
    "    <method name='SetHdMic'>",
    "      <arg type='b' name='enabled' direction='in'/>",
    "    </method>",
    "    <method name='SetRecording'>",
    "      <arg type='b' name='recording' direction='in'/>",
    "    </method>",
    "    <method name='SetStemTrackControls'>",
    "      <arg type='b' name='enabled' direction='in'/>",
    "    </method>",
    "    <method name='SetAutoConnect'>",
    "      <arg type='b' name='enabled' direction='in'/>",
    "    </method>",
    "    <method name='SetDisplayName'>",
    "      <arg type='s' name='name' direction='in'/>",
    "    </method>",
    "    <signal name='DeviceConnected'>",
    "      <arg type='s' name='address'/>",
    "      <arg type='s' name='name'/>",
    "    </signal>",
    "    <signal name='DeviceDisconnected'>",
    "      <arg type='s' name='address'/>",
    "      <arg type='s' name='name'/>",
    "    </signal>",
    "    <signal name='BatteryChanged'>",
    "      <arg type='i' name='left'/>",
    "      <arg type='i' name='right'/>",
    "      <arg type='i' name='case_battery'/>",
    "    </signal>",
    "    <signal name='NoiseControlModeChanged'>",
    "      <arg type='s' name='mode'/>",
    "    </signal>",
    "    <signal name='EarDetectionChanged'>",
    "      <arg type='b' name='leftInEar'/>",
    "      <arg type='b' name='rightInEar'/>",
    "    </signal>",
    "    <signal name='SpeakingChanged'>",
    "      <arg type='b' name='speaking'/>",
    "    </signal>",
    "    <signal name='PausedForSleep'/>",
    "    <signal name='MicrophoneMuted'>",
    "      <arg type='b' name='muted'/>",
    "    </signal>",
    "    <signal name='MuteMicrophone'/>",
    "  </interface>",
    "</node>",
);

/// The introspection XML (for tests and clients that want to compare).
pub fn introspection_xml() -> &'static str {
    INTROSPECTION_XML
}

/// Commands sent to the AirPods (controls.c): false if they could not be
/// sent (AirPods not connected), and the method then fails. A missing
/// callback makes the method fail like a refused command.
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct DbusDeviceCallbacks {
    pub noise_control: Option<Box<dyn Fn(NoiseControlMode) -> bool>>,
    pub conv_awareness: Option<Box<dyn Fn(bool) -> bool>>,
    /// 0-100, checked
    pub adaptive_level: Option<Box<dyn Fn(i32) -> bool>>,
    /// At least two enabled, checked: (off, transparency, anc, adaptive)
    pub listening_modes: Option<Box<dyn Fn(bool, bool, bool, bool) -> bool>>,
    /// SetSetting: byte is the validated value to send
    pub setting: Option<Box<dyn Fn(&'static AirPodsSettingDef, u8) -> bool>>,
    pub display_name: Option<Box<dyn Fn(&str)>>,
}

/// Options of the service itself and actions on the link (main.c).
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct DbusServiceCallbacks {
    /// 0-2, checked
    pub ear_pause_mode: Option<Box<dyn Fn(i32)>>,
    pub auto_connect: Option<Box<dyn Fn(bool)>>,
    pub stem_track_controls: Option<Box<dyn Fn(bool)>>,
    pub apple_handoff: Option<Box<dyn Fn(bool)>>,
    /// Only called when available, see [`DbusService::set_hd_mic`]
    pub hd_mic: Option<Box<dyn Fn(bool)>>,
    /// SetRecording: an application records (the client sees it); false
    /// again when that client leaves the bus without saying so
    pub recording: Option<Box<dyn Fn(bool)>>,
    /// ClaimAudio: have the AirPods play from this computer; false if not
    /// connected
    pub claim_audio: Option<Box<dyn Fn() -> bool>>,
    /// Connect: connect the AirPods used last (the proximity card); false if
    /// none yet or already connected
    pub connect: Option<Box<dyn Fn() -> bool>>,
    /// ResearchSend: a raw packet to the AirPods, only in research mode
    /// (research_log=true); false if refused or not connected
    pub research_send: Option<Box<dyn Fn(&[u8]) -> bool>>,
}

struct Inner {
    connection: RefCell<Option<gio::DBusConnection>>,
    introspection_data: gio::DBusNodeInfo,
    registration_id: RefCell<Option<gio::RegistrationId>>,
    bus_name_id: RefCell<Option<gio::OwnerId>>,

    state: Rc<RefCell<AirPodsState>>,

    /* Rc so that a callback can replace the callbacks while it runs */
    device: RefCell<Rc<DbusDeviceCallbacks>>,
    options: RefCell<Rc<DbusServiceCallbacks>>,

    auto_connect: Cell<bool>,
    stem_track_controls: Cell<bool>,
    apple_handoff: Cell<bool>,
    hd_mic: Cell<bool>,
    hd_mic_available: Cell<bool>,
    /// The client that said an application records
    recording_watch: RefCell<Option<gio::WatcherId>>,
    reconnecting: Cell<bool>,
    /// Exit the process when the name is lost (C behaviour); tests turn it off
    exit_on_name_lost: Cell<bool>,
}

/// The D-Bus service. Cheap to clone (shared handle).
#[derive(Clone)]
pub struct DbusService {
    inner: Rc<Inner>,
}

/* Settings announced by the AirPods, as {key: b|i} */
fn build_settings_variant(state: &AirPodsState) -> Variant {
    let mut entries = Vec::new();
    for i in 0..AIRPODS_SETTING_COUNT {
        let def = airpods_setting_at(i).expect("index in range");
        if !state.setting_announced[i] {
            continue;
        }

        let value = airpods_setting_decode(def, state.setting_values[i]);
        if value < 0 {
            continue; /* Unexpected byte: better hidden than wrong */
        }

        let v = if def.kind == AirPodsSettingKind::Bool {
            (value != 0).to_variant()
        } else {
            value.to_variant()
        };
        entries.push((def.key, v));
    }
    build_asv(entries)
}

/// An `a{sv}` keeping the order of the entries (like GVariantBuilder).
fn build_asv<'a>(entries: impl IntoIterator<Item = (&'a str, Variant)>) -> Variant {
    let items: Vec<Variant> = entries
        .into_iter()
        .map(|(k, v)| Variant::from_dict_entry(&k.to_variant(), &Variant::from_variant(&v)))
        .collect();
    Variant::array_from_iter_with_type(VariantTy::new("{sv}").unwrap(), items)
}

fn return_command_result(invocation: gio::DBusMethodInvocation, sent: bool) {
    if sent {
        invocation.return_value(None);
    } else {
        invocation.return_error(gio::DBusError::Failed, "AirPods not connected");
    }
}

fn return_invalid(invocation: gio::DBusMethodInvocation, message: &str) {
    invocation.return_error(gio::DBusError::InvalidArgs, message);
}

fn tf(b: bool) -> &'static str {
    if b {
        "true"
    } else {
        "false"
    }
}

impl Inner {
    fn get_property(&self, property_name: &str) -> Option<Variant> {
        let state = self.state.borrow();
        let state = &*state;

        let result = match property_name {
            /* Lets the extension, updated separately, spot an old service */
            "Version" => EARPORT_VERSION.to_variant(),
            "Connected" => state.connected.to_variant(),
            "DeviceName" => state.device_name.as_deref().unwrap_or("").to_variant(),
            "DeviceAddress" => state.device_address.as_deref().unwrap_or("").to_variant(),
            "DeviceModel" => airpods_model_to_string(state.model).to_variant(),
            "DisplayName" => airpods_state_get_display_name(state).to_variant(),
            "IsHeadphones" => airpods_model_is_headphones(state.model).to_variant(),
            "SupportsANC" => airpods_model_supports_anc(state.model).to_variant(),
            "SupportsAdaptive" => airpods_model_supports_adaptive(state.model).to_variant(),
            "BatteryLeft" => (state.battery.left.level as i32).to_variant(),
            "BatteryRight" => (state.battery.right.level as i32).to_variant(),
            "BatteryCase" => airpods_state_case_level(state).0.to_variant(),
            "ChargingLeft" => (state.battery.left.status == BatteryStatus::Charging).to_variant(),
            "ChargingRight" => (state.battery.right.status == BatteryStatus::Charging).to_variant(),
            "ChargingCase" => airpods_state_case_level(state).1.to_variant(),
            "ListeningTimeRemaining" => state.listening_minutes_left.to_variant(),
            "NoiseControlMode" => {
                noise_control_mode_to_string(state.noise_control_mode).to_variant()
            }
            "ConversationalAwareness" => state.conversational_awareness.to_variant(),
            "LeftInEar" => state.ear_detection.left_in_ear.to_variant(),
            "RightInEar" => state.ear_detection.right_in_ear.to_variant(),
            /* Both pods in the case and still connected: the lid is open */
            "InCase" => state.ear_detection.both_in_case.to_variant(),
            "AdaptiveNoiseLevel" => state.adaptive_noise_level.to_variant(),
            "EarPauseMode" => state.ear_pause_mode.to_variant(),
            "ListeningModeOff" => state.listening_modes.off_enabled.to_variant(),
            "ListeningModeTransparency" => state.listening_modes.transparency_enabled.to_variant(),
            "ListeningModeANC" => state.listening_modes.anc_enabled.to_variant(),
            "ListeningModeAdaptive" => state.listening_modes.adaptive_enabled.to_variant(),
            "AutoConnect" => self.auto_connect.get().to_variant(),
            "StemTrackControls" => self.stem_track_controls.get().to_variant(),
            "AppleHandoff" => self.apple_handoff.get().to_variant(),
            "HdMic" => self.hd_mic.get().to_variant(),
            "HdMicAvailable" => self.hd_mic_available.get().to_variant(),
            "Reconnecting" => self.reconnecting.get().to_variant(),
            "AudioSource" => state.audio_source.as_deref().unwrap_or("").to_variant(),
            "NearbyBattery" => {
                /* Empty unless the AirPods are seen nearby but not connected here */
                let mut entries: Vec<(&str, Variant)> = Vec::new();
                if state.nearby_valid {
                    entries.push(("Left", state.nearby_left.to_variant()));
                    entries.push(("Right", state.nearby_right.to_variant()));
                    let (case_level, case_charging) = airpods_state_nearby_case_level(state);
                    entries.push(("Case", case_level.to_variant()));
                    entries.push(("LeftCharging", state.nearby_left_charging.to_variant()));
                    entries.push(("RightCharging", state.nearby_right_charging.to_variant()));
                    entries.push(("CaseCharging", case_charging.to_variant()));
                    entries.push((
                        "Host",
                        state.nearby_host.as_deref().unwrap_or("").to_variant(),
                    ));
                    entries.push((
                        "Name",
                        state
                            .nearby_name
                            .as_deref()
                            .unwrap_or("AirPods")
                            .to_variant(),
                    ));
                    entries.push(("Headphones", state.nearby_headphones.to_variant()));
                    /* Left out when no pod is in the case: unknown */
                    if state.nearby_in_case {
                        entries.push(("LidOpen", state.nearby_lid_open.to_variant()));
                    }
                }
                build_asv(entries)
            }
            "Settings" => build_settings_variant(state),
            _ => return None,
        };
        Some(result)
    }

    fn handle_set_setting(&self, parameters: &Variant, invocation: gio::DBusMethodInvocation) {
        let key_v = parameters.child_value(0);
        let key = key_v.str().unwrap_or("");
        let value = parameters
            .child_value(1)
            .as_variant()
            .expect("SetSetting value is a variant");

        let Some(def) = airpods_setting_by_key(key) else {
            invocation.return_error(
                gio::DBusError::InvalidArgs,
                &format!("Unknown setting: {key}"),
            );
            return;
        };

        let int_value = if def.kind == AirPodsSettingKind::Bool && value.is::<bool>() {
            if value.get::<bool>().unwrap() {
                1
            } else {
                0
            }
        } else if def.kind == AirPodsSettingKind::Choice && value.is::<i32>() {
            value.get::<i32>().unwrap()
        } else {
            invocation.return_error(
                gio::DBusError::InvalidArgs,
                &format!(
                    "Wrong value type for {}: expected {}, got {}",
                    key,
                    if def.kind == AirPodsSettingKind::Bool {
                        "b"
                    } else {
                        "i"
                    },
                    value.type_().as_str()
                ),
            );
            return;
        };

        let Some(byte) = airpods_setting_encode(def, int_value) else {
            invocation.return_error(
                gio::DBusError::InvalidArgs,
                &format!("Value out of range for {key}: {int_value}"),
            );
            return;
        };

        let available = airpods_state_get_setting(&self.state.borrow(), def.id).is_some();
        if !available {
            invocation.return_error(
                gio::DBusError::NotSupported,
                &format!("Setting not available on these AirPods: {key}"),
            );
            return;
        }

        info!("D-Bus: SetSetting({key}, {int_value})");

        let device = self.device.borrow().clone();
        let sent = device.setting.as_ref().is_some_and(|f| f(def, byte));
        if !sent {
            invocation.return_error(gio::DBusError::Failed, "AirPods not connected");
            return;
        }

        invocation.return_value(None);
    }

    /* A command for the AirPods was sent, or could not be */
    fn unwatch_recording(&self) {
        if let Some(id) = self.recording_watch.borrow_mut().take() {
            gio::bus_unwatch_name(id);
        }
    }

    fn handle_method_call(
        self: &Rc<Self>,
        sender: Option<&str>,
        method_name: &str,
        parameters: Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        let device = self.device.borrow().clone();
        let options = self.options.borrow().clone();

        match method_name {
            "SetNoiseControlMode" => {
                let (mode_str,) = parameters.get::<(String,)>().unwrap();

                let Some(mode) = noise_control_mode_from_string(&mode_str) else {
                    invocation.return_error(
                        gio::DBusError::InvalidArgs,
                        &format!("Unknown noise control mode: {mode_str}"),
                    );
                    return;
                };
                info!(
                    "D-Bus: SetNoiseControlMode({}) -> {}",
                    mode_str, mode as i32
                );

                return_command_result(
                    invocation,
                    device.noise_control.as_ref().is_some_and(|f| f(mode)),
                );
            }
            "SetConversationalAwareness" => {
                let (enabled,) = parameters.get::<(bool,)>().unwrap();

                info!("D-Bus: SetConversationalAwareness({})", tf(enabled));

                return_command_result(
                    invocation,
                    device.conv_awareness.as_ref().is_some_and(|f| f(enabled)),
                );
            }
            "SetAdaptiveNoiseLevel" => {
                let (level,) = parameters.get::<(i32,)>().unwrap();

                info!("D-Bus: SetAdaptiveNoiseLevel({level})");

                if !(0..=100).contains(&level) {
                    return_invalid(invocation, "The adaptive noise level goes from 0 to 100");
                    return;
                }
                return_command_result(
                    invocation,
                    device.adaptive_level.as_ref().is_some_and(|f| f(level)),
                );
            }
            "SetEarPauseMode" => {
                let (mode,) = parameters.get::<(i32,)>().unwrap();

                info!("D-Bus: SetEarPauseMode({mode})");

                if !(0..=2).contains(&mode) {
                    return_invalid(
                        invocation,
                        "Ear pause mode: 0 (off), 1 (one out) or 2 (both out)",
                    );
                    return;
                }
                if let Some(f) = &options.ear_pause_mode {
                    f(mode);
                }

                invocation.return_value(None);
            }
            "SetListeningModes" => {
                let (off, transparency, anc, adaptive) =
                    parameters.get::<(bool, bool, bool, bool)>().unwrap();

                info!(
                    "D-Bus: SetListeningModes(off={}, transparency={}, anc={}, adaptive={})",
                    tf(off),
                    tf(transparency),
                    tf(anc),
                    tf(adaptive)
                );

                /* The long press cycles through them: it needs two */
                if (off as u8 + transparency as u8 + anc as u8 + adaptive as u8) < 2 {
                    return_invalid(invocation, "At least two listening modes must be enabled");
                    return;
                }
                return_command_result(
                    invocation,
                    device
                        .listening_modes
                        .as_ref()
                        .is_some_and(|f| f(off, transparency, anc, adaptive)),
                );
            }
            "SetAutoConnect" => {
                let (enabled,) = parameters.get::<(bool,)>().unwrap();
                info!("D-Bus: SetAutoConnect({})", tf(enabled));

                if let Some(f) = &options.auto_connect {
                    f(enabled);
                }
                invocation.return_value(None);
            }
            "SetStemTrackControls" => {
                let (enabled,) = parameters.get::<(bool,)>().unwrap();
                info!("D-Bus: SetStemTrackControls({})", tf(enabled));

                if let Some(f) = &options.stem_track_controls {
                    f(enabled);
                }
                invocation.return_value(None);
            }
            "ResearchSend" => {
                let bytes = parameters.child_value(0);
                let data: &[u8] = bytes.fixed_array::<u8>().unwrap_or(&[]);
                if options.research_send.as_ref().is_some_and(|f| f(data)) {
                    invocation.return_value(None);
                } else {
                    invocation.return_error(
                        gio::DBusError::Failed,
                        "Research mode off or AirPods not connected",
                    );
                }
            }
            "Connect" => {
                info!("D-Bus: Connect()");
                if options.connect.as_ref().is_some_and(|f| f()) {
                    invocation.return_value(None);
                } else {
                    invocation.return_error(
                        gio::DBusError::Failed,
                        "AirPods unknown or already connected",
                    );
                }
            }
            "ClaimAudio" => {
                info!("D-Bus: ClaimAudio()");
                if options.claim_audio.as_ref().is_some_and(|f| f()) {
                    invocation.return_value(None);
                } else {
                    invocation.return_error(gio::DBusError::Failed, "AirPods not connected");
                }
            }
            "SetAppleHandoff" => {
                let (enabled,) = parameters.get::<(bool,)>().unwrap();
                info!("D-Bus: SetAppleHandoff({})", tf(enabled));

                if let Some(f) = &options.apple_handoff {
                    f(enabled);
                }
                invocation.return_value(None);
            }
            "SetHdMic" => {
                let (enabled,) = parameters.get::<(bool,)>().unwrap();
                info!("D-Bus: SetHdMic({})", tf(enabled));

                if !self.hd_mic_available.get() {
                    invocation.return_error(
                        gio::DBusError::NotSupported,
                        "Built without the HD microphone",
                    );
                } else {
                    if let Some(f) = &options.hd_mic {
                        f(enabled);
                    }
                    invocation.return_value(None);
                }
            }
            "SetRecording" => {
                let (recording,) = parameters.get::<(bool,)>().unwrap();
                info!("D-Bus: SetRecording({})", tf(recording));

                self.unwatch_recording();
                if recording {
                    let connection = self.connection.borrow().clone();
                    if let (Some(connection), Some(sender)) = (connection, sender) {
                        let weak = Rc::downgrade(self);
                        let id = gio::bus_watch_name_on_connection(
                            &connection,
                            sender,
                            gio::BusNameWatcherFlags::NONE,
                            |_, _, _| {},
                            move |_, name| {
                                if let Some(inner) = weak.upgrade() {
                                    inner.on_recording_client_gone(name);
                                }
                            },
                        );
                        *self.recording_watch.borrow_mut() = Some(id);
                    }
                }
                if let Some(f) = &options.recording {
                    f(recording);
                }
                invocation.return_value(None);
            }
            "SetSetting" => self.handle_set_setting(&parameters, invocation),
            "SetDisplayName" => {
                let (name,) = parameters.get::<(String,)>().unwrap();

                info!("D-Bus: SetDisplayName('{name}')");

                if let Some(f) = &device.display_name {
                    f(&name);
                }

                invocation.return_value(None);
            }
            _ => {
                invocation.return_error(
                    gio::DBusError::UnknownMethod,
                    &format!("Unknown method: {method_name}"),
                );
            }
        }
    }

    /* GNOME Shell restarted, or the extension crashed, while an application
     * recorded: no more single presses taken from the AirPods */
    fn on_recording_client_gone(&self, name: &str) {
        info!("D-Bus: {name} left while recording");
        self.unwatch_recording();
        let options = self.options.borrow().clone();
        if let Some(f) = &options.recording {
            f(false);
        }
    }

    fn on_bus_acquired(self: &Rc<Self>, connection: gio::DBusConnection) {
        *self.connection.borrow_mut() = Some(connection.clone());

        let interface = &self.introspection_data.interfaces()[0];
        let weak_call: Weak<Inner> = Rc::downgrade(self);
        let weak_prop: Weak<Inner> = Rc::downgrade(self);
        let result = connection
            .register_object(DBUS_OBJECT_PATH, interface)
            .method_call(
                move |_conn, sender, _path, _iface, method, params, invocation| match weak_call
                    .upgrade()
                {
                    Some(inner) => inner.handle_method_call(sender, method, params, invocation),
                    None => invocation.return_error(gio::DBusError::Failed, "Service gone"),
                },
            )
            .property(move |_conn, _sender, _path, _iface, property| {
                weak_prop
                    .upgrade()
                    .and_then(|inner| inner.get_property(property))
                    /* Never reached: GDBus checks the name against the XML */
                    .unwrap_or_else(|| "".to_variant())
            })
            .build();

        match result {
            Ok(id) => {
                *self.registration_id.borrow_mut() = Some(id);
                info!("D-Bus object registered at {DBUS_OBJECT_PATH}");
            }
            Err(error) => warn!("Failed to register D-Bus object: {}", error.message()),
        }
    }

    fn emit_signal(&self, signal_name: &str, parameters: Option<&Variant>) {
        let Some(connection) = self.connection.borrow().clone() else {
            /* Nobody to send it to */
            return;
        };

        if let Err(error) = connection.emit_signal(
            None, /* Broadcast to all listeners */
            DBUS_OBJECT_PATH,
            DBUS_INTERFACE_NAME,
            signal_name,
            parameters,
        ) {
            warn!("Failed to emit signal {}: {}", signal_name, error.message());
        }
    }

    fn emit_properties_changed(&self, property_name: &str) {
        let Some(connection) = self.connection.borrow().clone() else {
            return;
        };

        let Some(prop_value) = self.get_property(property_name) else {
            return;
        };

        let changed = build_asv([(property_name, prop_value)]);
        let params = Variant::tuple_from_iter([
            DBUS_INTERFACE_NAME.to_variant(),
            changed,
            Vec::<String>::new().to_variant(),
        ]);

        if let Err(error) = connection.emit_signal(
            None,
            DBUS_OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            Some(&params),
        ) {
            warn!("Failed to emit PropertiesChanged: {}", error.message());
        }
    }

    fn stop(&self) {
        let connection = self.connection.borrow().clone();
        if let Some(connection) = &connection {
            if let Some(id) = self.registration_id.borrow_mut().take() {
                let _ = connection.unregister_object(id);
            }
        }

        if let Some(id) = self.bus_name_id.borrow_mut().take() {
            gio::bus_unown_name(id);
        }

        self.connection.borrow_mut().take();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.unwatch_recording();
        self.stop();
    }
}

impl DbusService {
    /// Create a new D-Bus service reading the shared AirPods state.
    /// Returns None if the introspection XML does not parse (never, in practice).
    pub fn new(state: Rc<RefCell<AirPodsState>>) -> Option<DbusService> {
        let introspection_data = match gio::DBusNodeInfo::for_xml(INTROSPECTION_XML) {
            Ok(info) => info,
            Err(error) => {
                warn!("Failed to parse introspection XML: {}", error.message());
                return None;
            }
        };

        Some(DbusService {
            inner: Rc::new(Inner {
                connection: RefCell::new(None),
                introspection_data,
                registration_id: RefCell::new(None),
                bus_name_id: RefCell::new(None),
                state,
                device: RefCell::new(Rc::new(DbusDeviceCallbacks::default())),
                options: RefCell::new(Rc::new(DbusServiceCallbacks::default())),
                auto_connect: Cell::new(false),
                stem_track_controls: Cell::new(false),
                apple_handoff: Cell::new(false),
                hd_mic: Cell::new(false),
                hd_mic_available: Cell::new(false),
                recording_watch: RefCell::new(None),
                reconnecting: Cell::new(false),
                exit_on_name_lost: Cell::new(true),
            }),
        })
    }

    /// The shared state this service reads.
    pub fn state(&self) -> &Rc<RefCell<AirPodsState>> {
        &self.inner.state
    }

    /// Start the D-Bus service (acquire the bus name on the session bus).
    pub fn start(&self) -> bool {
        let weak_bus: Weak<Inner> = Rc::downgrade(&self.inner);
        let weak_lost: Weak<Inner> = Rc::downgrade(&self.inner);
        let id = gio::bus_own_name(
            gio::BusType::Session,
            DBUS_SERVICE_NAME,
            gio::BusNameOwnerFlags::NONE,
            move |connection, _name| {
                if let Some(inner) = weak_bus.upgrade() {
                    inner.on_bus_acquired(connection);
                }
            },
            |_connection, name| {
                info!("D-Bus name acquired: {name}");
            },
            move |_connection, name| {
                /* Another instance runs: two AAP links would steal the AirPods from
                 * each other (they only talk to the last one opened) */
                eprintln!("D-Bus name {name} not available (EarPort already running?), exiting");
                if weak_lost
                    .upgrade()
                    .is_none_or(|inner| inner.exit_on_name_lost.get())
                {
                    std::process::exit(1);
                }
            },
        );
        *self.inner.bus_name_id.borrow_mut() = Some(id);
        true
    }

    /// Stop the D-Bus service.
    pub fn stop(&self) {
        self.inner.stop();
    }

    /// Whether the object is registered on the bus (bus acquired).
    pub fn is_registered(&self) -> bool {
        self.inner.registration_id.borrow().is_some()
    }

    /// Tests only: don't exit the process when the bus name is lost.
    #[doc(hidden)]
    pub fn set_exit_on_name_lost(&self, exit: bool) {
        self.inner.exit_on_name_lost.set(exit);
    }

    /// Set before start(). A method whose callback is missing does nothing
    /// (commands to the AirPods fail).
    pub fn set_device_callbacks(&self, callbacks: DbusDeviceCallbacks) {
        *self.inner.device.borrow_mut() = Rc::new(callbacks);
    }

    pub fn set_service_callbacks(&self, callbacks: DbusServiceCallbacks) {
        *self.inner.options.borrow_mut() = Rc::new(callbacks);
    }

    /* Current value of the service's options, announced to clients */
    pub fn set_stem_track_controls(&self, enabled: bool) {
        self.inner.stem_track_controls.set(enabled);
        self.emit_properties_changed("StemTrackControls");
    }

    pub fn set_auto_connect(&self, enabled: bool) {
        self.inner.auto_connect.set(enabled);
        self.emit_properties_changed("AutoConnect");
    }

    /// Connecting the AirPods again after an Apple device took them: clients
    /// keep quiet about the disconnection meanwhile.
    pub fn set_reconnecting(&self, reconnecting: bool) {
        self.inner.reconnecting.set(reconnecting);
        self.emit_properties_changed("Reconnecting");
    }

    pub fn set_apple_handoff(&self, enabled: bool) {
        self.inner.apple_handoff.set(enabled);
        self.emit_properties_changed("AppleHandoff");
    }

    /// HD microphone option; available: built with it and the AAC-ELD decoder
    /// opens, SetHdMic fails otherwise.
    pub fn set_hd_mic(&self, available: bool, enabled: bool) {
        self.inner.hd_mic_available.set(available);
        self.inner.hd_mic.set(enabled);
        self.emit_properties_changed("HdMicAvailable");
        self.emit_properties_changed("HdMic");
    }

    pub fn emit_device_connected(&self, address: Option<&str>, name: Option<&str>) {
        self.inner.emit_signal(
            "DeviceConnected",
            Some(&(address.unwrap_or(""), name.unwrap_or("")).to_variant()),
        );
    }

    pub fn emit_device_disconnected(&self, address: Option<&str>, name: Option<&str>) {
        self.inner.emit_signal(
            "DeviceDisconnected",
            Some(&(address.unwrap_or(""), name.unwrap_or("")).to_variant()),
        );
    }

    pub fn emit_battery_changed(&self, left: i32, right: i32, case_battery: i32) {
        self.inner.emit_signal(
            "BatteryChanged",
            Some(&(left, right, case_battery).to_variant()),
        );
    }

    pub fn emit_noise_control_changed(&self, mode: NoiseControlMode) {
        self.inner.emit_signal(
            "NoiseControlModeChanged",
            Some(&(noise_control_mode_to_string(mode),).to_variant()),
        );
    }

    pub fn emit_ear_detection_changed(&self, left_in_ear: bool, right_in_ear: bool) {
        self.inner.emit_signal(
            "EarDetectionChanged",
            Some(&(left_in_ear, right_in_ear).to_variant()),
        );
    }

    /// Conversation awareness detected the user started (true) or stopped
    /// (false) speaking. Clients lower/restore the volume.
    pub fn emit_speaking_changed(&self, speaking: bool) {
        self.inner
            .emit_signal("SpeakingChanged", Some(&(speaking,).to_variant()));
    }

    /// Playback was paused because the user fell asleep (once per pause).
    pub fn emit_paused_for_sleep(&self) {
        self.inner.emit_signal("PausedForSleep", None);
    }

    /// The stem muted or unmuted the HD microphone during a recording.
    pub fn emit_microphone_muted(&self, muted: bool) {
        self.inner
            .emit_signal("MicrophoneMuted", Some(&(muted,).to_variant()));
    }

    /// The stem asks to mute or unmute the input an application records from,
    /// the HD microphone aside (the client does it).
    pub fn emit_mute_microphone(&self) {
        self.inner.emit_signal("MuteMicrophone", None);
    }

    /// Notify that a property has changed (emits PropertiesChanged).
    pub fn emit_properties_changed(&self, property_name: &str) {
        self.inner.emit_properties_changed(property_name);
    }
}

/// Stand-in for the parts of airpods_state.h / airpods_settings.h that
/// dbus_service.c uses, mirroring the C definitions.
// TODO(merge): use crate::airpods_state and crate::airpods_settings
pub mod standin {
    /* AirPods model identifiers, as the two bytes appear in BLE adverts */
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    #[repr(u16)]
    pub enum AirPodsModel {
        #[default]
        Unknown = 0,
        AirPods1 = 0x0220,
        AirPods2 = 0x0F20,
        AirPods3 = 0x1320,
        AirPods4 = 0x1920,
        AirPods4Anc = 0x1B20,
        Pro = 0x0E20,
        Pro2 = 0x1420,
        Pro2Usbc = 0x2420,
        Pro3 = 0x2720,
        Max = 0x0A20,
        MaxUsbc = 0x1F20,
        AirPods5WirelessCharging = 0x3020,
        AirPods5 = 0x3620,
        Max2 = 0x2D20,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    #[repr(i32)]
    pub enum NoiseControlMode {
        #[default]
        Off = 1,
        Anc = 2,
        Transparency = 3,
        Adaptive = 4,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum BatteryStatus {
        #[default]
        Unknown = 0,
        Charging = 1,
        Discharging = 2,
        Disconnected = 4,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct BatteryInfo {
        pub level: i8,
        pub status: BatteryStatus,
        pub available: bool,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct BatteryState {
        pub left: BatteryInfo,
        pub right: BatteryInfo,
        pub case_battery: BatteryInfo,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct EarDetectionState {
        pub left_in_ear: bool,
        pub right_in_ear: bool,
        pub primary_in_ear: bool,
        pub secondary_in_ear: bool,
        pub primary_left: bool,
        pub both_in_case: bool,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct ListeningModesConfig {
        pub off_enabled: bool,
        pub transparency_enabled: bool,
        pub anc_enabled: bool,
        pub adaptive_enabled: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AirPodsSettingKind {
        Bool,
        Choice,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct AirPodsSettingDef {
        pub key: &'static str,
        pub id: u8,
        pub kind: AirPodsSettingKind,
        pub max: u8,
    }

    pub const AIRPODS_SETTING_COUNT: usize = 7;

    static SETTINGS: [AirPodsSettingDef; AIRPODS_SETTING_COUNT] = [
        AirPodsSettingDef {
            key: "OneBudANC",
            id: 0x1B,
            kind: AirPodsSettingKind::Bool,
            max: 0,
        },
        AirPodsSettingDef {
            key: "PersonalizedVolume",
            id: 0x26,
            kind: AirPodsSettingKind::Bool,
            max: 0,
        },
        AirPodsSettingDef {
            key: "SleepDetection",
            id: 0x35,
            kind: AirPodsSettingKind::Bool,
            max: 0,
        },
        AirPodsSettingDef {
            key: "PressSpeed",
            id: 0x17,
            kind: AirPodsSettingKind::Choice,
            max: 2,
        },
        AirPodsSettingDef {
            key: "PressHoldDuration",
            id: 0x18,
            kind: AirPodsSettingKind::Choice,
            max: 2,
        },
        AirPodsSettingDef {
            key: "VolumeSwipe",
            id: 0x25,
            kind: AirPodsSettingKind::Bool,
            max: 0,
        },
        AirPodsSettingDef {
            key: "VolumeSwipeSpeed",
            id: 0x23,
            kind: AirPodsSettingKind::Choice,
            max: 2,
        },
    ];

    pub fn airpods_setting_at(index: usize) -> Option<&'static AirPodsSettingDef> {
        SETTINGS.get(index)
    }

    pub fn airpods_setting_index(def: &AirPodsSettingDef) -> Option<usize> {
        SETTINGS.iter().position(|d| std::ptr::eq(d, def))
    }

    pub fn airpods_setting_by_key(key: &str) -> Option<&'static AirPodsSettingDef> {
        SETTINGS.iter().find(|d| d.key == key)
    }

    pub fn airpods_setting_by_id(id: u8) -> Option<&'static AirPodsSettingDef> {
        SETTINGS.iter().find(|d| d.id == id)
    }

    pub fn airpods_setting_encode(def: &AirPodsSettingDef, value: i32) -> Option<u8> {
        match def.kind {
            AirPodsSettingKind::Bool => match value {
                0 => Some(0x02),
                1 => Some(0x01),
                _ => None,
            },
            AirPodsSettingKind::Choice => {
                (0..=def.max as i32).contains(&value).then_some(value as u8)
            }
        }
    }

    pub fn airpods_setting_decode(def: &AirPodsSettingDef, byte: u8) -> i32 {
        match def.kind {
            AirPodsSettingKind::Bool => match byte {
                0x01 => 1,
                0x02 => 0,
                _ => -1,
            },
            AirPodsSettingKind::Choice => {
                if byte <= def.max {
                    byte as i32
                } else {
                    -1
                }
            }
        }
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct AirPodsState {
        pub connected: bool,
        pub device_name: Option<String>,
        pub device_address: Option<String>,
        pub display_name: Option<String>,
        pub model: AirPodsModel,

        pub battery: BatteryState,
        pub listening_minutes_left: i32,

        pub noise_control_mode: NoiseControlMode,
        pub conversational_awareness: bool,
        pub adaptive_noise_level: i32,
        pub listening_modes: ListeningModesConfig,

        pub setting_values: [u8; AIRPODS_SETTING_COUNT],
        pub setting_announced: [bool; AIRPODS_SETTING_COUNT],

        pub ear_detection: EarDetectionState,

        pub nearby_valid: bool,
        pub nearby_left: i32,
        pub nearby_right: i32,
        pub nearby_case: i32,
        pub nearby_left_charging: bool,
        pub nearby_right_charging: bool,
        pub nearby_case_charging: bool,
        pub nearby_host: Option<String>,
        pub nearby_headphones: bool,
        pub nearby_in_case: bool,
        pub nearby_lid_open: bool,
        pub nearby_name: Option<String>,

        pub audio_source: Option<String>,
        pub host_address: String,

        pub case_advert_level: i32,
        pub case_advert_charging: bool,

        pub ear_pause_mode: i32,
    }

    pub fn airpods_model_to_string(model: AirPodsModel) -> &'static str {
        use AirPodsModel::*;
        match model {
            AirPods1 => "AirPods 1st Gen",
            AirPods2 => "AirPods 2nd Gen",
            AirPods3 => "AirPods 3rd Gen",
            AirPods4 => "AirPods 4th Gen",
            AirPods4Anc => "AirPods 4th Gen (ANC)",
            AirPods5 => "AirPods 5",
            AirPods5WirelessCharging => "AirPods 5 (Wireless Charging)",
            Pro => "AirPods Pro",
            Pro2 => "AirPods Pro 2",
            Pro2Usbc => "AirPods Pro 2 (USB-C)",
            Pro3 => "AirPods Pro 3",
            Max => "AirPods Max",
            MaxUsbc => "AirPods Max (USB-C)",
            Max2 => "AirPods Max 2",
            Unknown => "Unknown AirPods",
        }
    }

    pub fn airpods_state_get_display_name(state: &AirPodsState) -> &str {
        if let Some(name) = state.display_name.as_deref().filter(|n| !n.is_empty()) {
            return name;
        }
        /* Fall back to BlueZ device name while the model is not yet detected */
        if state.model == AirPodsModel::Unknown {
            if let Some(name) = state.device_name.as_deref().filter(|n| !n.is_empty()) {
                return name;
            }
        }
        airpods_model_to_string(state.model)
    }

    /// (level, charging); level -1 if unknown
    pub fn airpods_state_case_level(state: &AirPodsState) -> (i32, bool) {
        if state.battery.case_battery.level >= 0 {
            return (
                state.battery.case_battery.level as i32,
                state.battery.case_battery.status == BatteryStatus::Charging,
            );
        }
        (
            state.case_advert_level,
            state.case_advert_level >= 0 && state.case_advert_charging,
        )
    }

    pub fn airpods_state_nearby_case_level(state: &AirPodsState) -> (i32, bool) {
        if state.nearby_case >= 0 {
            return (state.nearby_case, state.nearby_case_charging);
        }
        (
            state.case_advert_level,
            state.case_advert_level >= 0 && state.case_advert_charging,
        )
    }

    /// The setting's value, None if the AirPods have not announced it
    pub fn airpods_state_get_setting(state: &AirPodsState, id: u8) -> Option<u8> {
        let index = airpods_setting_index(airpods_setting_by_id(id)?)?;
        state.setting_announced[index].then(|| state.setting_values[index])
    }

    pub fn noise_control_mode_to_string(mode: NoiseControlMode) -> &'static str {
        match mode {
            NoiseControlMode::Off => "off",
            NoiseControlMode::Anc => "anc",
            NoiseControlMode::Transparency => "transparency",
            NoiseControlMode::Adaptive => "adaptive",
        }
    }

    pub fn noise_control_mode_from_string(s: &str) -> Option<NoiseControlMode> {
        let s = s.to_ascii_lowercase();
        match s.as_str() {
            "off" => Some(NoiseControlMode::Off),
            "anc" | "noise_cancellation" | "cancellation" => Some(NoiseControlMode::Anc),
            "transparency" | "transparent" => Some(NoiseControlMode::Transparency),
            "adaptive" => Some(NoiseControlMode::Adaptive),
            _ => None,
        }
    }

    pub fn airpods_model_supports_anc(model: AirPodsModel) -> bool {
        use AirPodsModel::*;
        matches!(
            model,
            Pro | Pro2
                | Pro2Usbc
                | Pro3
                | Max
                | MaxUsbc
                | Max2
                | AirPods4Anc
                | AirPods5
                | AirPods5WirelessCharging
        )
    }

    pub fn airpods_model_supports_adaptive(model: AirPodsModel) -> bool {
        use AirPodsModel::*;
        matches!(
            model,
            Pro2 | Pro2Usbc | Pro3 | AirPods4Anc | AirPods5 | AirPods5WirelessCharging
        )
    }

    pub fn airpods_model_is_headphones(model: AirPodsModel) -> bool {
        use AirPodsModel::*;
        matches!(model, Max | MaxUsbc | Max2)
    }
}
