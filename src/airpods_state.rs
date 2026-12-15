//! Port of daemon/src/airpods_state.{c,h}: the complete state of the AirPods
//! (connection, batteries, features, ear detection, nearby adverts).

use log::info;

use crate::airpods_settings::{airpods_setting_by_id, AIRPODS_SETTING_COUNT};

/// AirPods model identifiers, as the two bytes appear in BLE adverts: Apple's
/// Bluetooth product ID, little-endian (product 0x2024 -> 0x2420).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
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

impl AirPodsModel {
    const ALL: [AirPodsModel; 14] = [
        AirPodsModel::AirPods1,
        AirPodsModel::AirPods2,
        AirPodsModel::AirPods3,
        AirPodsModel::AirPods4,
        AirPodsModel::AirPods4Anc,
        AirPodsModel::Pro,
        AirPodsModel::Pro2,
        AirPodsModel::Pro2Usbc,
        AirPodsModel::Pro3,
        AirPodsModel::Max,
        AirPodsModel::MaxUsbc,
        AirPodsModel::AirPods5WirelessCharging,
        AirPodsModel::AirPods5,
        AirPodsModel::Max2,
    ];

    /// The model for the two advert bytes (as a little-endian-read u16 value,
    /// i.e. the C enum value); `Unknown` for any other value.
    pub fn from_u16(value: u16) -> AirPodsModel {
        Self::ALL
            .iter()
            .copied()
            .find(|m| *m as u16 == value)
            .unwrap_or(AirPodsModel::Unknown)
    }

    /// C enum value
    pub fn as_u16(self) -> u16 {
        self as u16
    }

    /// Model name (C `airpods_model_to_string`)
    pub fn to_str(self) -> &'static str {
        match self {
            AirPodsModel::AirPods1 => "AirPods 1st Gen",
            AirPodsModel::AirPods2 => "AirPods 2nd Gen",
            AirPodsModel::AirPods3 => "AirPods 3rd Gen",
            AirPodsModel::AirPods4 => "AirPods 4th Gen",
            AirPodsModel::AirPods4Anc => "AirPods 4th Gen (ANC)",
            AirPodsModel::AirPods5 => "AirPods 5",
            AirPodsModel::AirPods5WirelessCharging => "AirPods 5 (Wireless Charging)",
            AirPodsModel::Pro => "AirPods Pro",
            AirPodsModel::Pro2 => "AirPods Pro 2",
            AirPodsModel::Pro2Usbc => "AirPods Pro 2 (USB-C)",
            AirPodsModel::Pro3 => "AirPods Pro 3",
            AirPodsModel::Max => "AirPods Max",
            AirPodsModel::MaxUsbc => "AirPods Max (USB-C)",
            AirPodsModel::Max2 => "AirPods Max 2",
            AirPodsModel::Unknown => "Unknown AirPods",
        }
    }

    /// Whether the model supports ANC (C `airpods_model_supports_anc`)
    pub fn supports_anc(self) -> bool {
        matches!(
            self,
            AirPodsModel::Pro
                | AirPodsModel::Pro2
                | AirPodsModel::Pro2Usbc
                | AirPodsModel::Pro3
                | AirPodsModel::Max
                | AirPodsModel::MaxUsbc
                | AirPodsModel::Max2
                | AirPodsModel::AirPods4Anc
                | AirPodsModel::AirPods5
                | AirPodsModel::AirPods5WirelessCharging
        )
    }

    /// Whether the model supports adaptive transparency
    /// (C `airpods_model_supports_adaptive`)
    pub fn supports_adaptive(self) -> bool {
        matches!(
            self,
            AirPodsModel::Pro2
                | AirPodsModel::Pro2Usbc
                | AirPodsModel::Pro3
                | AirPodsModel::AirPods4Anc
                | AirPodsModel::AirPods5
                | AirPodsModel::AirPods5WirelessCharging
        )
    }

    /// Whether the charging case advertises its own battery
    /// (C `airpods_model_has_ble_case`).
    /// Find My cases, with their own radio, whose adverts decrypt with the
    /// encryption key. Not the AirPods 5 with Wireless Charging Case (#17).
    pub fn has_ble_case(self) -> bool {
        matches!(
            self,
            AirPodsModel::Pro2
                | AirPodsModel::Pro2Usbc
                | AirPodsModel::Pro3
                | AirPodsModel::AirPods4Anc
        )
    }

    /// Headphones (AirPods Max) vs earbuds (C `airpods_model_is_headphones`)
    pub fn is_headphones(self) -> bool {
        matches!(
            self,
            AirPodsModel::Max | AirPodsModel::MaxUsbc | AirPodsModel::Max2
        )
    }

    /// Model from its model number, e.g. "A2699" -> Pro2
    /// (C `airpods_model_from_number`). Empty or unknown: `Unknown`.
    pub fn from_number(model_number: &str) -> AirPodsModel {
        // Model numbers from https://support.apple.com/en-us/109525
        const MODEL_MAP: &[(&str, AirPodsModel)] = &[
            // AirPods 1st Gen
            ("A1523", AirPodsModel::AirPods1),
            ("A1722", AirPodsModel::AirPods1),
            // AirPods 2nd Gen
            ("A2032", AirPodsModel::AirPods2),
            ("A2031", AirPodsModel::AirPods2),
            // AirPods 3rd Gen
            ("A2565", AirPodsModel::AirPods3),
            ("A2564", AirPodsModel::AirPods3),
            // AirPods 4th Gen
            ("A3053", AirPodsModel::AirPods4),
            ("A3050", AirPodsModel::AirPods4),
            ("A3054", AirPodsModel::AirPods4),
            // AirPods 4th Gen (ANC)
            ("A3056", AirPodsModel::AirPods4Anc),
            ("A3055", AirPodsModel::AirPods4Anc),
            ("A3057", AirPodsModel::AirPods4Anc),
            // AirPods 5
            ("A3531", AirPodsModel::AirPods5),
            ("A3532", AirPodsModel::AirPods5),
            ("A3533", AirPodsModel::AirPods5),
            // AirPods 5 with Wireless Charging Case
            ("A3439", AirPodsModel::AirPods5WirelessCharging),
            ("A3440", AirPodsModel::AirPods5WirelessCharging),
            ("A3441", AirPodsModel::AirPods5WirelessCharging),
            // AirPods Pro
            ("A2084", AirPodsModel::Pro),
            ("A2083", AirPodsModel::Pro),
            // AirPods Pro 2 (Lightning)
            ("A2931", AirPodsModel::Pro2),
            ("A2699", AirPodsModel::Pro2),
            ("A2698", AirPodsModel::Pro2),
            // AirPods Pro 2 (USB-C)
            ("A3047", AirPodsModel::Pro2Usbc),
            ("A3048", AirPodsModel::Pro2Usbc),
            ("A3049", AirPodsModel::Pro2Usbc),
            // AirPods Pro 3
            ("A3064", AirPodsModel::Pro3),
            ("A3065", AirPodsModel::Pro3),
            ("A3063", AirPodsModel::Pro3),
            // AirPods Max (Lightning)
            ("A2096", AirPodsModel::Max),
            // AirPods Max (USB-C)
            ("A3184", AirPodsModel::MaxUsbc),
            // AirPods Max 2
            ("A3454", AirPodsModel::Max2),
        ];
        if model_number.is_empty() {
            return AirPodsModel::Unknown;
        }
        MODEL_MAP
            .iter()
            .find(|(n, _)| *n == model_number)
            .map(|(_, m)| *m)
            .unwrap_or(AirPodsModel::Unknown)
    }
}

/// Noise control modes, numbered as on the wire.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NoiseControlMode {
    #[default]
    Off = 1,
    Anc = 2,
    Transparency = 3,
    Adaptive = 4,
}

impl NoiseControlMode {
    /// Mode for its wire value (1-4)
    pub fn from_u8(value: u8) -> Option<NoiseControlMode> {
        match value {
            1 => Some(NoiseControlMode::Off),
            2 => Some(NoiseControlMode::Anc),
            3 => Some(NoiseControlMode::Transparency),
            4 => Some(NoiseControlMode::Adaptive),
            _ => None,
        }
    }

    /// Name on D-Bus (C `noise_control_mode_to_string`)
    pub fn as_str(self) -> &'static str {
        match self {
            NoiseControlMode::Off => "off",
            NoiseControlMode::Anc => "anc",
            NoiseControlMode::Transparency => "transparency",
            NoiseControlMode::Adaptive => "adaptive",
        }
    }

    /// Parse a mode name, case-insensitively; `None` if unknown
    /// (C `noise_control_mode_from_string`)
    pub fn from_name(s: &str) -> Option<NoiseControlMode> {
        let eq = |n: &str| s.eq_ignore_ascii_case(n);
        if eq("off") {
            Some(NoiseControlMode::Off)
        } else if eq("anc") || eq("noise_cancellation") || eq("cancellation") {
            Some(NoiseControlMode::Anc)
        } else if eq("transparency") || eq("transparent") {
            Some(NoiseControlMode::Transparency)
        } else if eq("adaptive") {
            Some(NoiseControlMode::Adaptive)
        } else {
            None
        }
    }
}

/// Battery charging status
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BatteryStatus {
    #[default]
    Unknown = 0,
    Charging = 1,
    Discharging = 2,
    Disconnected = 4,
}

/// Battery information for a single component
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryInfo {
    /// 0-100, -1 if unavailable
    pub level: i8,
    pub status: BatteryStatus,
    pub available: bool,
}

impl Default for BatteryInfo {
    fn default() -> Self {
        BatteryInfo {
            level: -1,
            status: BatteryStatus::Unknown,
            available: false,
        }
    }
}

/// Complete battery state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatteryState {
    pub left: BatteryInfo,
    pub right: BatteryInfo,
    pub case_battery: BatteryInfo,
}

/// Ear detection state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EarDetectionState {
    pub left_in_ear: bool,
    pub right_in_ear: bool,
    /// As the AirPods report it
    pub primary_in_ear: bool,
    pub secondary_in_ear: bool,
    /// Which pod is primary: listed first in battery reports
    pub primary_left: bool,
    pub both_in_case: bool,
}

impl Default for EarDetectionState {
    fn default() -> Self {
        EarDetectionState {
            left_in_ear: false,
            right_in_ear: false,
            primary_in_ear: false,
            secondary_in_ear: false,
            primary_left: true,
            both_in_case: false,
        }
    }
}

/// Long-press listening modes configuration
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListeningModesConfig {
    /// Off mode available on long press
    pub off_enabled: bool,
    /// Transparency mode available
    pub transparency_enabled: bool,
    /// ANC mode available
    pub anc_enabled: bool,
    /// Adaptive mode available
    pub adaptive_enabled: bool,
}

/// Defaults, shared by the state and the device profiles: Apple's
/// long-press modes (Noise Cancellation and Transparency)
pub const AIRPODS_DEFAULT_LISTENING_MODES: ListeningModesConfig = ListeningModesConfig {
    off_enabled: false,
    transparency_enabled: true,
    anc_enabled: true,
    adaptive_enabled: false,
};

/// The middle of the adaptive scale
pub const AIRPODS_DEFAULT_ADAPTIVE_LEVEL: i32 = 50;

impl Default for ListeningModesConfig {
    fn default() -> Self {
        AIRPODS_DEFAULT_LISTENING_MODES
    }
}

/// Complete AirPods state (C `AirPodsState`). `AirPodsState::new()` /
/// `Default` = C `airpods_state_init`.
#[derive(Debug, Clone, PartialEq)]
pub struct AirPodsState {
    // Connection info
    pub connected: bool,
    pub device_name: Option<String>,
    pub device_address: Option<String>,
    /// Custom display name (None = use model name)
    pub display_name: Option<String>,
    pub model: AirPodsModel,

    // Battery
    pub battery: BatteryState,
    /// Estimated listening time, -1 if unknown
    pub listening_minutes_left: i32,

    // Features
    pub noise_control_mode: NoiseControlMode,
    pub conversational_awareness: bool,
    /// 0-100
    pub adaptive_noise_level: i32,
    /// Long-press modes config
    pub listening_modes: ListeningModesConfig,

    /// Generic settings, indexed like the airpods_settings table
    pub setting_values: [u8; AIRPODS_SETTING_COUNT],
    /// Sent by the AirPods
    pub setting_announced: [bool; AIRPODS_SETTING_COUNT],

    // Ear detection
    pub ear_detection: EarDetectionState,

    // Battery of the AirPods while not connected here (BLE adverts)
    pub nearby_valid: bool,
    /// -1 if unknown
    pub nearby_left: i32,
    pub nearby_right: i32,
    pub nearby_case: i32,
    pub nearby_left_charging: bool,
    pub nearby_right_charging: bool,
    pub nearby_case_charging: bool,
    /// "none", "idle", "music", "call"
    pub nearby_host: Option<&'static str>,
    /// AirPods Max: one battery
    pub nearby_headphones: bool,
    /// A pod is in the case: the lid is known
    pub nearby_in_case: bool,
    pub nearby_lid_open: bool,
    /// Custom or Bluetooth name
    pub nearby_name: Option<String>,

    /// Device the AirPods play from: None unknown, "none", "computer" (this
    /// one), "other" (an Apple device, when they take this computer for one too)
    pub audio_source: Option<&'static str>,
    /// This computer's Bluetooth address ("" if unknown)
    pub host_address: String,

    /// Battery of the charging case from its own adverts, connected here or
    /// not; -1 if unknown
    pub case_advert_level: i32,
    pub case_advert_charging: bool,

    /// Extension settings (stored in daemon): 0=disabled, 1=one_out, 2=both_out
    pub ear_pause_mode: i32,
}

impl Default for AirPodsState {
    fn default() -> Self {
        AirPodsState {
            connected: false,
            device_name: None,
            device_address: None,
            display_name: None,
            model: AirPodsModel::Unknown,
            battery: BatteryState::default(),
            listening_minutes_left: -1,
            noise_control_mode: NoiseControlMode::Off,
            conversational_awareness: false,
            adaptive_noise_level: AIRPODS_DEFAULT_ADAPTIVE_LEVEL,
            listening_modes: AIRPODS_DEFAULT_LISTENING_MODES,
            setting_values: [0; AIRPODS_SETTING_COUNT],
            setting_announced: [false; AIRPODS_SETTING_COUNT],
            ear_detection: EarDetectionState::default(),
            nearby_valid: false,
            // C memsets these to 0
            nearby_left: 0,
            nearby_right: 0,
            nearby_case: 0,
            nearby_left_charging: false,
            nearby_right_charging: false,
            nearby_case_charging: false,
            nearby_host: None,
            nearby_headphones: false,
            nearby_in_case: false,
            nearby_lid_open: false,
            nearby_name: None,
            audio_source: None,
            host_address: String::new(),
            case_advert_level: -1,
            case_advert_charging: false,
            ear_pause_mode: 0,
        }
    }
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

impl AirPodsState {
    /// Initialized state (C `airpods_state_init`)
    pub fn new() -> Self {
        Self::default()
    }

    /// Free the strings (C `airpods_state_cleanup`); Rust frees on drop, this
    /// only clears them for parity.
    pub fn cleanup(&mut self) {
        self.device_name = None;
        self.device_address = None;
        self.display_name = None;
        self.nearby_name = None;
    }

    /// Reset to disconnected (C `airpods_state_reset`). Nearby/advert data,
    /// host address and ear pause mode are kept, as in C.
    pub fn reset(&mut self) {
        self.connected = false;
        self.device_name = None;
        self.device_address = None;
        self.display_name = None;
        self.model = AirPodsModel::Unknown;
        self.audio_source = None;

        self.battery = BatteryState::default();
        self.listening_minutes_left = -1;

        self.noise_control_mode = NoiseControlMode::Off;
        self.conversational_awareness = false;
        self.adaptive_noise_level = AIRPODS_DEFAULT_ADAPTIVE_LEVEL;
        // Not announced: the next AirPods must not inherit these
        self.listening_modes = AIRPODS_DEFAULT_LISTENING_MODES;

        self.ear_detection.left_in_ear = false;
        self.ear_detection.right_in_ear = false;
        self.ear_detection.both_in_case = false;

        self.setting_values = [0; AIRPODS_SETTING_COUNT];
        self.setting_announced = [false; AIRPODS_SETTING_COUNT];
    }

    /// Set device info; marks the state connected (C `airpods_state_set_device`)
    pub fn set_device(&mut self, name: Option<&str>, address: Option<&str>, model: AirPodsModel) {
        self.device_name = name.map(str::to_owned);
        self.device_address = address.map(str::to_owned);
        self.model = model;
        self.connected = true;
    }

    /// Set custom display name; empty or None means no custom name (use model)
    pub fn set_display_name(&mut self, display_name: Option<&str>) {
        self.display_name = display_name.filter(|s| !s.is_empty()).map(str::to_owned);
    }

    /// Display name: custom name if set, otherwise the model name
    /// (C `airpods_state_get_display_name`)
    pub fn get_display_name(&self) -> &str {
        if let Some(name) = non_empty(&self.display_name) {
            return name;
        }
        // Fall back to BlueZ device name while the model is not yet detected
        // (metadata packet arrives shortly after connection).
        if self.model == AirPodsModel::Unknown {
            if let Some(name) = non_empty(&self.device_name) {
                return name;
            }
        }
        self.model.to_str()
    }

    /// Update battery state
    pub fn set_battery(
        &mut self,
        left: i8,
        left_status: BatteryStatus,
        right: i8,
        right_status: BatteryStatus,
        case_level: i8,
        case_status: BatteryStatus,
    ) {
        self.battery.left = BatteryInfo {
            level: left,
            status: left_status,
            available: left >= 0,
        };
        self.battery.right = BatteryInfo {
            level: right,
            status: right_status,
            available: right >= 0,
        };
        self.battery.case_battery = BatteryInfo {
            level: case_level,
            status: case_status,
            available: case_level >= 0,
        };
    }

    /// Case battery as the AirPods report it or, when they don't know it (pods
    /// out of the case), from the case's adverts: (level or -1, charging)
    /// (C `airpods_state_case_level`)
    pub fn case_level(&self) -> (i32, bool) {
        if self.battery.case_battery.level >= 0 {
            return (
                self.battery.case_battery.level as i32,
                self.battery.case_battery.status == BatteryStatus::Charging,
            );
        }
        (
            self.case_advert_level,
            self.case_advert_level >= 0 && self.case_advert_charging,
        )
    }

    /// Same for AirPods seen nearby but not connected here
    /// (C `airpods_state_nearby_case_level`)
    pub fn nearby_case_level(&self) -> (i32, bool) {
        if self.nearby_case >= 0 {
            return (self.nearby_case, self.nearby_case_charging);
        }
        (
            self.case_advert_level,
            self.case_advert_level >= 0 && self.case_advert_charging,
        )
    }

    /// Update the estimated listening time; returns true if it changed
    pub fn set_listening_minutes(&mut self, minutes: i32) -> bool {
        let changed = self.listening_minutes_left != minutes;
        self.listening_minutes_left = minutes;
        changed
    }

    /// Update noise control mode
    pub fn set_noise_control(&mut self, mode: NoiseControlMode) {
        self.noise_control_mode = mode;
    }

    fn update_left_right(&mut self) {
        let e = &mut self.ear_detection;
        e.left_in_ear = if e.primary_left {
            e.primary_in_ear
        } else {
            e.secondary_in_ear
        };
        e.right_in_ear = if e.primary_left {
            e.secondary_in_ear
        } else {
            e.primary_in_ear
        };
    }

    /// Update ear detection, as reported for the primary and secondary pods
    pub fn set_ear_detection(&mut self, primary_in_ear: bool, secondary_in_ear: bool) {
        self.ear_detection.primary_in_ear = primary_in_ear;
        self.ear_detection.secondary_in_ear = secondary_in_ear;
        self.update_left_right();
    }

    /// Which pod is primary (it changes, e.g. when it goes in the case); true
    /// if left and right changed with it
    pub fn set_primary_left(&mut self, primary_left: bool) -> bool {
        if self.ear_detection.primary_left == primary_left {
            return false;
        }
        let left = self.ear_detection.left_in_ear;
        let right = self.ear_detection.right_in_ear;
        info!(
            "Primary pod: {}",
            if primary_left { "left" } else { "right" }
        );
        self.ear_detection.primary_left = primary_left;
        self.update_left_right();
        left != self.ear_detection.left_in_ear || right != self.ear_detection.right_in_ear
    }

    /// Update conversational awareness
    pub fn set_conversational_awareness(&mut self, enabled: bool) {
        self.conversational_awareness = enabled;
    }

    /// Update adaptive noise level, clamped to 0-100
    pub fn set_adaptive_noise_level(&mut self, level: i32) {
        self.adaptive_noise_level = level.clamp(0, 100);
    }

    /// Update listening modes configuration
    pub fn set_listening_modes(
        &mut self,
        off_enabled: bool,
        transparency_enabled: bool,
        anc_enabled: bool,
        adaptive_enabled: bool,
    ) {
        self.listening_modes = ListeningModesConfig {
            off_enabled,
            transparency_enabled,
            anc_enabled,
            adaptive_enabled,
        };
    }

    /// Store a setting value received from (or sent to) the AirPods.
    /// Returns true if the stored value changed; unknown IDs are ignored.
    pub fn set_setting(&mut self, id: u8, value: u8) -> bool {
        let Some(index) = airpods_setting_by_id(id).and_then(|d| d.index()) else {
            return false;
        };
        let changed = !self.setting_announced[index] || self.setting_values[index] != value;
        self.setting_values[index] = value;
        self.setting_announced[index] = true;
        changed
    }

    /// A setting value, `None` if the AirPods have not announced it
    pub fn get_setting(&self, id: u8) -> Option<u8> {
        let index = airpods_setting_by_id(id).and_then(|d| d.index())?;
        self.setting_announced[index].then(|| self.setting_values[index])
    }
}
