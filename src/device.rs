//! What the AirPods tell us, applied to the state and announced on D-Bus
//! (port of daemon/src/device.c): battery and remaining listening time, ear
//! detection (which drives media pause/resume), noise control, conversation
//! detection, settings, model. Knows nothing about the Bluetooth link, so a
//! packet sequence can be replayed in tests.
//!
//! Borrowing: the D-Bus service reads the shared state when it emits a
//! property change, so the state is never borrowed across an emit.

use std::cell::RefCell;
use std::rc::Rc;

use log::{debug, info};

use crate::aap_protocol::{
    aap_ca_speaking_from_level, AapAudioSourceType, AapBatteryData, AapPacket,
    AAP_STEM_PRESS_DOUBLE, AAP_STEM_PRESS_TRIPLE,
};
use crate::airpods_settings::airpods_setting_by_id;
use crate::airpods_state::{AirPodsModel, AirPodsState, BatteryStatus};
use crate::battery_estimator::{BatteryEstimator, BatteryPod};
use crate::ble_proximity::{
    ProximityBattery, ProximityInfo, PROXIMITY_CONN_CALL, PROXIMITY_CONN_DISCONNECTED,
    PROXIMITY_CONN_HANGING_UP, PROXIMITY_CONN_MUSIC, PROXIMITY_CONN_RINGING,
};
use crate::config::{
    config_load_device_profile, config_load_drain_rate, config_save_drain_rate, DeviceProfile,
};
use crate::dbus_service::DbusService;
use crate::media_control::MediaControl;

/// C `Device`
pub struct Device {
    pub state: Rc<RefCell<AirPodsState>>,
    pub dbus: DbusService,
    /// May be None
    pub media: Option<Rc<MediaControl>>,

    /// Conversation awareness lowered the volume
    pub ca_speaking: bool,
    /// Last reported
    pub audio_source_type: AapAudioSourceType,

    /// Remaining listening time, learned per device
    pub battery_estimator: BatteryEstimator,
}

/// Every value `AirPodsState::reset` changed, so clients do not keep the old
/// ones as live
const RESET_PROPERTIES: &[&str] = &[
    "Connected",
    "AudioSource",
    "Settings",
    "DeviceName",
    "DeviceAddress",
    "DisplayName",
    "DeviceModel",
    "IsHeadphones",
    "SupportsANC",
    "SupportsAdaptive",
    "BatteryLeft",
    "BatteryRight",
    "BatteryCase",
    "ChargingLeft",
    "ChargingRight",
    "ChargingCase",
    "LeftInEar",
    "RightInEar",
    "InCase",
    "ListeningTimeRemaining",
    "NoiseControlMode",
    "ConversationalAwareness",
    "AdaptiveNoiseLevel",
    "ListeningModeOff",
    "ListeningModeTransparency",
    "ListeningModeANC",
    "ListeningModeAdaptive",
];

const LISTENING_MODE_PROPERTIES: &[&str] = &[
    "ListeningModeOff",
    "ListeningModeTransparency",
    "ListeningModeANC",
    "ListeningModeAdaptive",
];

/// What the AirPods do with the device they are connected to
fn nearby_host(connection_state: u8) -> &'static str {
    match connection_state {
        PROXIMITY_CONN_DISCONNECTED => "none",
        PROXIMITY_CONN_MUSIC => "music",
        PROXIMITY_CONN_CALL | PROXIMITY_CONN_RINGING | PROXIMITY_CONN_HANGING_UP => "call",
        _ => "idle",
    }
}

impl Device {
    /// C `device_init`
    pub fn new(
        state: Rc<RefCell<AirPodsState>>,
        dbus: DbusService,
        media: Option<Rc<MediaControl>>,
    ) -> Device {
        Device {
            state,
            dbus,
            media,
            ca_speaking: false,
            audio_source_type: AapAudioSourceType::None,
            battery_estimator: BatteryEstimator::new(0.0),
        }
    }

    fn emit(&self, property: &str) {
        self.dbus.emit_properties_changed(property);
    }

    fn emit_all(&self, properties: &[&str]) {
        for property in properties {
            self.emit(property);
        }
    }

    fn address(&self) -> Option<String> {
        self.state.borrow().device_address.clone()
    }

    // ========================================================================
    // Remaining listening time
    // ========================================================================

    /// The learned discharge rate is kept per device
    fn save_learned_drain_rate(&self) {
        info!(
            "Learned discharge rate: {:.1} %/h",
            self.battery_estimator.drain_rate
        );
        config_save_drain_rate(
            self.address().as_deref().unwrap_or(""),
            self.battery_estimator.drain_rate,
        );
    }

    fn update_listening_time(&mut self, battery: &AapBatteryData) {
        let now = glib::monotonic_time() / 1_000_000;
        let left_in_use = battery.left_status == BatteryStatus::Discharging;
        let right_in_use = battery.right_status == BatteryStatus::Discharging;
        let mut learned = false;

        learned |= self.battery_estimator.update(
            BatteryPod::Left,
            now,
            battery.left_level as i32,
            left_in_use,
        );
        learned |= self.battery_estimator.update(
            BatteryPod::Right,
            now,
            battery.right_level as i32,
            right_in_use,
        );
        if learned {
            self.save_learned_drain_rate();
        }

        // The pod in use with the lowest level runs out first
        let mut level = -1;
        if left_in_use {
            level = battery.left_level as i32;
        }
        if right_in_use && (level < 0 || (battery.right_level as i32) < level) {
            level = battery.right_level as i32;
        }

        let minutes = self.battery_estimator.minutes_left(level);
        let changed = self.state.borrow_mut().set_listening_minutes(minutes);
        if changed {
            self.emit("ListeningTimeRemaining");
        }
    }

    // ========================================================================
    // Session
    // ========================================================================

    fn apply_device_profile(&mut self, address: &str) {
        if address.is_empty() {
            return;
        }

        let mut profile = DeviceProfile::default();
        let has_profile = config_load_device_profile(address, &mut profile);

        if !has_profile {
            info!("No saved profile for device {}, using defaults", address);
            return;
        }

        info!("Applying saved profile for device {}", address);

        let mut state = self.state.borrow_mut();

        // Local only, never sent to the AirPods
        state.set_display_name(Some(&profile.display_name));

        // Not announced by the AirPods: sent back by controls.rs
        if profile.listening_modes_set {
            state.set_listening_modes(
                profile.listening_modes.off_enabled,
                profile.listening_modes.transparency_enabled,
                profile.listening_modes.anc_enabled,
                profile.listening_modes.adaptive_enabled,
            );
        }

        // Last values set in EarPort, until the AirPods announce theirs (they
        // keep what was set on another device)
        if profile.has_saved_settings {
            state.conversational_awareness = profile.conversational_awareness;
            state.adaptive_noise_level = profile.adaptive_noise_level;
        }
    }

    /// A session with the AirPods started: apply their saved profile
    pub fn session_started(&mut self, address: &str, name: &str) {
        // Model detected later via metadata
        self.state
            .borrow_mut()
            .set_device(Some(name), Some(address), AirPodsModel::Unknown);

        // Load and apply saved device profile
        self.apply_device_profile(address);
        self.battery_estimator = BatteryEstimator::new(config_load_drain_rate(address));

        // Emit property changes BEFORE the DeviceConnected signal so the
        // extension's proxy cache is up-to-date when its handler reads
        // DisplayName for the connection notification.
        self.emit_all(&["Connected", "DeviceName", "DeviceAddress", "DisplayName"]);

        self.dbus.emit_device_connected(Some(address), Some(name));
    }

    /// The session ended: tell clients and forget the state
    pub fn session_ended(&mut self) {
        let (connected, address, name) = {
            let state = self.state.borrow();
            (
                state.connected,
                state.device_address.clone(),
                state.device_name.clone(),
            )
        };
        if connected {
            self.dbus
                .emit_device_disconnected(address.as_deref(), name.as_deref());
        }

        // Let clients restore the volume lowered for a conversation
        if self.ca_speaking {
            self.ca_speaking = false;
            self.dbus.emit_speaking_changed(false);
        }

        // Learn from the sessions cut short by the disconnection (needs the
        // device address, so before the state reset)
        if self.battery_estimator.finish() {
            self.save_learned_drain_rate();
        }

        self.state.borrow_mut().reset();
        self.emit_all(RESET_PROPERTIES);
    }

    // ========================================================================
    // Packets from the AirPods
    // ========================================================================

    /// C `device_handle_packet`
    pub fn handle_packet(&mut self, pkt: &AapPacket<'_>) {
        match pkt {
            AapPacket::Battery(battery) => {
                info!(
                    "Battery: L={}% (status={}) R={}% (status={}) Case={}% (status={})",
                    battery.left_level,
                    battery.left_status as i32,
                    battery.right_level,
                    battery.right_status as i32,
                    battery.case_level,
                    battery.case_status as i32
                );

                let case_level = {
                    let mut state = self.state.borrow_mut();
                    state.set_battery(
                        battery.left_level,
                        battery.left_status,
                        battery.right_level,
                        battery.right_status,
                        battery.case_level,
                        battery.case_status,
                    );
                    state.case_level().0
                };

                self.dbus.emit_battery_changed(
                    battery.left_level as i32,
                    battery.right_level as i32,
                    case_level,
                );
                self.emit_all(&[
                    "BatteryLeft",
                    "BatteryRight",
                    "BatteryCase",
                    "ChargingLeft",
                    "ChargingRight",
                    "ChargingCase",
                ]);

                self.update_listening_time(battery);

                // Left and right of the ear detection follow the primary pod
                if battery.primary_known {
                    let changed = self
                        .state
                        .borrow_mut()
                        .set_primary_left(battery.primary_left);
                    if changed {
                        self.emit_all(&["LeftInEar", "RightInEar"]);
                    }
                }
            }

            AapPacket::EarDetection(ear) => {
                let primary_in_ear = ear.primary_in_ear;
                let mut secondary_in_ear = ear.secondary_in_ear;

                info!(
                    "Ear detection: primary={} secondary={}",
                    if primary_in_ear {
                        "in"
                    } else if ear.primary_in_case {
                        "case"
                    } else {
                        "out"
                    },
                    if secondary_in_ear {
                        "in"
                    } else if ear.secondary_in_case {
                        "case"
                    } else {
                        "out"
                    }
                );

                let (in_case_changed, left, right) = {
                    let mut state = self.state.borrow_mut();

                    // AirPods Max have a single sensor: the secondary slot always
                    // reads "out", which would jam the one-out auto-pause logic.
                    // Mirror the primary status instead.
                    if state.model.is_headphones() {
                        secondary_in_ear = primary_in_ear;
                    }

                    state.set_ear_detection(primary_in_ear, secondary_in_ear);
                    let in_case = ear.primary_in_case && ear.secondary_in_case;
                    let changed = state.ear_detection.both_in_case != in_case;
                    if changed {
                        state.ear_detection.both_in_case = in_case;
                    }
                    (
                        changed,
                        state.ear_detection.left_in_ear,
                        state.ear_detection.right_in_ear,
                    )
                };
                if in_case_changed {
                    self.emit("InCase");
                }

                self.dbus.emit_ear_detection_changed(left, right);
                self.emit_all(&["LeftInEar", "RightInEar"]);

                // Trigger media pause/resume based on ear detection
                if let Some(media) = &self.media {
                    media.on_ear_detection_changed(left, right);
                }
            }

            AapPacket::NoiseControl(mode) => {
                /* Not in C: the AirPods repeat their mode every few seconds
                 * (out of the case, not worn: 122 times in 40 min, one change),
                 * and each signal was a notification. Only changes go out. */
                let changed = {
                    let mut st = self.state.borrow_mut();
                    let changed = st.noise_control_mode != *mode;
                    st.set_noise_control(*mode);
                    changed
                };
                if changed {
                    info!("Noise control mode: {}", mode.as_str());
                    self.dbus.emit_noise_control_changed(*mode);
                    self.emit("NoiseControlMode");
                } else {
                    debug!("Noise control mode: {} (repeated)", mode.as_str());
                }
            }

            AapPacket::ConvAwareness(enabled) => {
                info!(
                    "Conversational awareness: {}",
                    if *enabled { "enabled" } else { "disabled" }
                );

                self.state
                    .borrow_mut()
                    .set_conversational_awareness(*enabled);

                self.emit("ConversationalAwareness");
            }

            AapPacket::CaDetection(level) => {
                let speaking = aap_ca_speaking_from_level(*level as u8);
                debug!("CA detection event: level={}", level);

                if speaking >= 0 && (speaking != 0) != self.ca_speaking {
                    self.ca_speaking = speaking != 0;
                    info!(
                        "Conversation {}",
                        if self.ca_speaking { "started" } else { "ended" }
                    );
                    self.dbus.emit_speaking_changed(self.ca_speaking);
                }
            }

            AapPacket::ListeningModes(modes) => {
                let onoff = |b: bool| if b { "on" } else { "off" };
                info!(
                    "Listening modes: off={} transparency={} anc={} adaptive={} (raw=0x{:02X})",
                    onoff(modes.off_enabled),
                    onoff(modes.transparency_enabled),
                    onoff(modes.anc_enabled),
                    onoff(modes.adaptive_enabled),
                    modes.raw_value
                );

                self.state.borrow_mut().set_listening_modes(
                    modes.off_enabled,
                    modes.transparency_enabled,
                    modes.anc_enabled,
                    modes.adaptive_enabled,
                );

                self.emit_all(LISTENING_MODE_PROPERTIES);
            }

            AapPacket::AdaptiveLevel(level) => {
                info!("Adaptive noise level: {}", level);
                self.state.borrow_mut().set_adaptive_noise_level(*level);
                self.emit("AdaptiveNoiseLevel");
            }

            AapPacket::ControlSetting(setting) => {
                let Some(def) = airpods_setting_by_id(setting.id) else {
                    return; // Not exposed yet
                };

                let value = setting.value[0];
                info!("Setting {}: 0x{:02X}", def.key, value);

                let changed = self.state.borrow_mut().set_setting(def.id, value);
                if changed {
                    self.emit("Settings");
                }
            }

            AapPacket::StemPress(press) => {
                // Only sent once asked for (AAP_CTRL_STEM_PRESSES), in place of
                // the AirPods' own action, which does nothing useful here
                if *press == AAP_STEM_PRESS_DOUBLE {
                    if let Some(media) = &self.media {
                        media.skip(true);
                    }
                } else if *press == AAP_STEM_PRESS_TRIPLE {
                    if let Some(media) = &self.media {
                        media.skip(false);
                    }
                } else {
                    info!("Stem press 0x{:02X} ignored", press);
                }
            }

            AapPacket::Hosts(hosts) => {
                // Logged to understand how the AirPods see each host
                let host_address = self.state.borrow().host_address.clone();
                let line = hosts
                    .hosts
                    .iter()
                    .map(|host| {
                        let me = host.address.eq_ignore_ascii_case(&host_address);
                        format!(
                            "{} status {} flags 0x{:02x}",
                            if me { "this computer" } else { "other device" },
                            host.status,
                            host.flags
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                info!("AirPods hosts (state {}): {}", hosts.state, line);
            }

            AapPacket::AudioSource(source) => {
                let host_address = self.state.borrow().host_address.clone();
                let value: &'static str = if source.source_type == AapAudioSourceType::None {
                    "none"
                } else if source.address.eq_ignore_ascii_case(&host_address) {
                    "computer"
                } else {
                    "other"
                };
                if source.source_type != self.audio_source_type {
                    info!(
                        "Audio source type: {}",
                        match source.source_type {
                            AapAudioSourceType::Call => "call",
                            AapAudioSourceType::Media => "media",
                            AapAudioSourceType::None => "none",
                        }
                    );
                }
                self.audio_source_type = source.source_type;
                let changed = {
                    let mut state = self.state.borrow_mut();
                    if state.audio_source != Some(value) {
                        state.audio_source = Some(value);
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    info!("Audio source: {}", value);
                    self.emit("AudioSource");
                }
            }

            AapPacket::Metadata(metadata) => {
                info!(
                    "Metadata received: device='{}' model='{}' manufacturer='{}'",
                    metadata.device_name, metadata.model_number, metadata.manufacturer
                );

                // Update model from model number
                let detected_model = AirPodsModel::from_number(&metadata.model_number);
                if detected_model != AirPodsModel::Unknown {
                    self.state.borrow_mut().model = detected_model;

                    info!("Detected AirPods model: {}", detected_model.to_str());
                    self.emit_all(&[
                        "DeviceModel",
                        "IsHeadphones",
                        "SupportsANC",
                        "SupportsAdaptive",
                        // DisplayName falls back to the model name, refresh it too
                        "DisplayName",
                    ]);
                }
            }

            _ => {}
        }
    }

    /// Shutting down: keep what was learned during the current session
    pub fn finish(&mut self) {
        if self.battery_estimator.finish() {
            self.save_learned_drain_rate();
        }
    }

    /// AirPods seen nearby over BLE (battery None: gone). On appearance the
    /// name is the one given in the preferences, else the model's; returns
    /// true when none was given, for the caller to ask BlueZ for their
    /// Bluetooth name.
    pub fn nearby_battery(
        &mut self,
        address: Option<&str>,
        battery: Option<&ProximityBattery>,
        info: Option<&ProximityInfo>,
    ) -> bool {
        let mut ask_name = false;

        let (battery, info) = match (battery, info) {
            (Some(battery), Some(info)) => (battery, info),
            _ => {
                let was_valid = {
                    let mut s = self.state.borrow_mut();
                    let was_valid = s.nearby_valid;
                    s.nearby_valid = false;
                    was_valid
                };
                if was_valid {
                    self.emit("NearbyBattery");
                }
                return false;
            }
        };

        let host = nearby_host(info.connection_state);
        let headphones = AirPodsModel::from_u16(info.model).is_headphones();

        let changed = {
            let mut s = self.state.borrow_mut();
            let was_valid = s.nearby_valid;
            s.nearby_valid = true;

            let changed = !was_valid
                || s.nearby_left != battery.left
                || s.nearby_right != battery.right
                || s.nearby_case != battery.case_level
                || s.nearby_left_charging != battery.left_charging
                || s.nearby_right_charging != battery.right_charging
                || s.nearby_case_charging != battery.case_charging
                || s.nearby_headphones != headphones
                || s.nearby_host != Some(host)
                || s.nearby_in_case != info.in_case
                || (info.in_case && s.nearby_lid_open != info.lid_open);
            s.nearby_left = battery.left;
            s.nearby_right = battery.right;
            s.nearby_case = battery.case_level;
            s.nearby_left_charging = battery.left_charging;
            s.nearby_right_charging = battery.right_charging;
            s.nearby_case_charging = battery.case_charging;
            s.nearby_headphones = headphones;
            s.nearby_host = Some(host);
            s.nearby_in_case = info.in_case;
            s.nearby_lid_open = info.lid_open;

            // Once per appearance: the name may have changed in between
            if !was_valid {
                let mut profile = DeviceProfile::default();
                s.nearby_name = Some(match address {
                    None => "AirPods".to_owned(),
                    Some(address)
                        if config_load_device_profile(address, &mut profile)
                            && !profile.display_name.is_empty() =>
                    {
                        profile.display_name.clone()
                    }
                    Some(_) => {
                        ask_name = true;
                        if info.model != 0 {
                            AirPodsModel::from_u16(info.model).to_str().to_owned()
                        } else {
                            "AirPods".to_owned()
                        }
                    }
                });
            }
            changed
        };

        if changed {
            info!(
                "Nearby AirPods: L={}% R={}% Case={}% ({}, {})",
                battery.left,
                battery.right,
                battery.case_level,
                host,
                if !info.in_case {
                    "out of the case"
                } else if info.lid_open {
                    "lid open"
                } else {
                    "lid closed"
                }
            );
            self.emit("NearbyBattery");
        }
        ask_name
    }

    /// Case battery from the adverts, -1 if unknown
    pub fn case_battery(&mut self, level: i32, charging: bool) {
        let nearby_valid = {
            let mut s = self.state.borrow_mut();
            if s.case_advert_level == level && s.case_advert_charging == charging {
                return;
            }
            s.case_advert_level = level;
            s.case_advert_charging = charging;
            s.nearby_valid
        };
        info!(
            "Case: {}%{}",
            level,
            if charging { " (charging)" } else { "" }
        );

        self.emit_all(&["BatteryCase", "ChargingCase"]);
        if nearby_valid {
            self.emit("NearbyBattery");
        }
    }

    /// The level GNOME shows: the lowest pod, the only battery for
    /// headphones; -1 when disconnected or unknown
    pub fn battery_level(&self) -> i32 {
        let s = self.state.borrow();
        let left = s.battery.left.level as i32;
        let right = s.battery.right.level as i32;

        if !s.connected {
            return -1;
        }
        if !s.model.is_headphones() && (left < 0 || (right >= 0 && right < left)) {
            return right;
        }
        left
    }
}
