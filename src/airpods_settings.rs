//! Port of daemon/src/airpods_settings.{c,h}.
//!
//! AirPods settings exposed through the generic Settings D-Bus API.
//! Each one is a control command (04 00 04 00 09 00 [ID] [value] ...) that
//! the AirPods announce right after the handshake.

/// How a setting's value is encoded on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AirPodsSettingKind {
    /// 01 = on, 02 = off
    Bool,
    /// 0..max, 0 = default
    Choice,
}

/// One known setting (C `AirPodsSettingDef`).
#[derive(Debug, PartialEq, Eq)]
pub struct AirPodsSettingDef {
    /// D-Bus key in the Settings property
    pub key: &'static str,
    /// Control command identifier
    pub id: u8,
    pub kind: AirPodsSettingKind,
    /// Highest value for choices
    pub max: u8,
}

/// Number of known settings (size of the state storage)
pub const AIRPODS_SETTING_COUNT: usize = 7;

/// Values checked on AirPods Pro 2 USB-C against the iPhone settings screens:
/// every scale is 0 = default, 1 and 2 = the next steps.
pub static SETTINGS: [AirPodsSettingDef; AIRPODS_SETTING_COUNT] = [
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
    // default, slower, slowest
    AirPodsSettingDef {
        key: "PressSpeed",
        id: 0x17,
        kind: AirPodsSettingKind::Choice,
        max: 2,
    },
    // default, shorter, shortest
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
    // default, longer, longest
    AirPodsSettingDef {
        key: "VolumeSwipeSpeed",
        id: 0x23,
        kind: AirPodsSettingKind::Choice,
        max: 2,
    },
];

/// Setting at a given index (0..AIRPODS_SETTING_COUNT-1)
pub fn airpods_setting_at(index: usize) -> Option<&'static AirPodsSettingDef> {
    SETTINGS.get(index)
}

/// Index of a setting in the table, `None` if it is not one of the table's entries
pub fn airpods_setting_index(def: &AirPodsSettingDef) -> Option<usize> {
    SETTINGS.iter().position(|s| std::ptr::eq(s, def))
}

/// Look a setting up by D-Bus key, `None` if unknown
pub fn airpods_setting_by_key(key: &str) -> Option<&'static AirPodsSettingDef> {
    SETTINGS.iter().find(|s| s.key == key)
}

/// Look a setting up by control ID, `None` if unknown
pub fn airpods_setting_by_id(id: u8) -> Option<&'static AirPodsSettingDef> {
    SETTINGS.iter().find(|s| s.id == id)
}

impl AirPodsSettingDef {
    /// Convert a D-Bus value (0/1 for booleans) to the byte sent to the AirPods.
    /// `None` if the value is out of range (C `airpods_setting_encode`).
    pub fn encode(&self, value: i32) -> Option<u8> {
        match self.kind {
            AirPodsSettingKind::Bool => match value {
                1 => Some(0x01),
                0 => Some(0x02),
                _ => None,
            },
            AirPodsSettingKind::Choice => {
                if value < 0 || value > self.max as i32 {
                    None
                } else {
                    Some(value as u8)
                }
            }
        }
    }

    /// Convert a byte from the AirPods to a D-Bus value, -1 if unexpected
    /// (C `airpods_setting_decode`).
    pub fn decode(&self, byte: u8) -> i32 {
        match self.kind {
            AirPodsSettingKind::Bool => match byte {
                0x01 => 1,
                0x02 => 0,
                _ => -1,
            },
            AirPodsSettingKind::Choice => {
                if byte <= self.max {
                    byte as i32
                } else {
                    -1
                }
            }
        }
    }

    /// Index of this setting in [`SETTINGS`].
    pub fn index(&self) -> Option<usize> {
        airpods_setting_index(self)
    }
}
