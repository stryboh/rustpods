//! Port of daemon/src/aap_protocol.{c,h}: Apple AirPods Protocol (AAP)
//! packet parsing and building. Based on the reverse-engineered protocol from
//! the LibrePods project.
//!
//! Parsing: [`aap_parse_packet`] returns `Ok(AapPacket)` (C `AAP_PARSE_OK` with
//! the union filled) or `Err(AapParseError)` (the other `AapParseResult`s).
//! Builders return fixed-size arrays (C fills a caller buffer).

use log::{debug, info};

use crate::airpods_state::{BatteryStatus, NoiseControlMode};

// AAP packet header
pub const AAP_HEADER_SIZE: usize = 4;
pub const AAP_HEADER_BYTE0: u8 = 0x04;
pub const AAP_HEADER_BYTE1: u8 = 0x00;
pub const AAP_HEADER_BYTE2: u8 = 0x04;
pub const AAP_HEADER_BYTE3: u8 = 0x00;

// Handshake header (different from standard)
pub const AAP_HANDSHAKE_HEADER_BYTE0: u8 = 0x00;
pub const AAP_HANDSHAKE_HEADER_BYTE1: u8 = 0x00;

// Opcodes
pub const AAP_OPCODE_BATTERY: u8 = 0x04;
pub const AAP_OPCODE_EAR_DETECTION: u8 = 0x06;
pub const AAP_OPCODE_CONTROL: u8 = 0x09;
pub const AAP_OPCODE_AUDIO_SOURCE: u8 = 0x0E;
pub const AAP_OPCODE_HOSTS: u8 = 0x2E;
pub const AAP_OPCODE_PRIORITY_LIST: u8 = 0x14;
pub const AAP_OPCODE_SMART_ROUTING: u8 = 0x44;
pub const AAP_OPCODE_NOTIFICATIONS: u8 = 0x0F;
pub const AAP_OPCODE_HEAD_TRACKING: u8 = 0x17;
pub const AAP_OPCODE_STEM_PRESS: u8 = 0x19;
pub const AAP_OPCODE_METADATA: u8 = 0x1D;
pub const AAP_OPCODE_CA_DETECTION: u8 = 0x4B;
pub const AAP_OPCODE_SET_FEATURES: u8 = 0x4D;
pub const AAP_OPCODE_PROXIMITY_KEYS_REQ: u8 = 0x30;
pub const AAP_OPCODE_PROXIMITY_KEYS_RSP: u8 = 0x31;
pub const AAP_OPCODE_SLEEP_DETECTION: u8 = 0x57;
pub const AAP_OPCODE_MIC_STREAM: u8 = 0x58;

// Proximity key types (opcode 0x31)
/// Resolves the BLE random address
pub const AAP_PROXIMITY_KEY_IRK: u8 = 0x01;
/// Decrypts BLE battery data
pub const AAP_PROXIMITY_KEY_ENC: u8 = 0x04;
pub const AAP_PROXIMITY_KEY_SIZE: usize = 16;

// Control command identifiers (byte after opcode 0x09)
pub const AAP_CTRL_NOISE_CONTROL: u8 = 0x0D;
pub const AAP_CTRL_LISTENING_MODES: u8 = 0x1A;
pub const AAP_CTRL_ONE_BUD_ANC: u8 = 0x1B;
pub const AAP_CTRL_CONV_AWARENESS: u8 = 0x28;
pub const AAP_CTRL_ADAPTIVE_LEVEL: u8 = 0x2E;
pub const AAP_CTRL_ALLOW_OFF_OPTION: u8 = 0x34;
/// Presses reported (0x19) instead of acted on
pub const AAP_CTRL_STEM_PRESSES: u8 = 0x39;
/// Control setting asking the AirPods to play from this host (1) or to let
/// the others have them (0), when they switch between hosts
pub const AAP_CTRL_OWNS_CONNECTION: u8 = 0x06;

// 0x39 mask: the presses the AirPods report instead of acting on them
pub const AAP_STEM_MASK_SINGLE: u8 = 0x01;
pub const AAP_STEM_MASK_DOUBLE: u8 = 0x02;
pub const AAP_STEM_MASK_TRIPLE: u8 = 0x04;

// Stem press reported (04 00 04 00 19 00 [type] [bud])
pub const AAP_STEM_PRESS_SINGLE: u8 = 0x05;
pub const AAP_STEM_PRESS_DOUBLE: u8 = 0x06;
pub const AAP_STEM_PRESS_TRIPLE: u8 = 0x07;

// Listening modes bitmask values (for 0x1A ListeningModeConfigs)
pub const AAP_LISTENING_MODE_OFF: u8 = 0x01;
pub const AAP_LISTENING_MODE_ANC: u8 = 0x02;
pub const AAP_LISTENING_MODE_TRANSPARENCY: u8 = 0x04;
pub const AAP_LISTENING_MODE_ADAPTIVE: u8 = 0x08;

// Battery component types
/// AirPods Max (headphones)
pub const AAP_BATTERY_SINGLE: u8 = 0x01;
pub const AAP_BATTERY_RIGHT: u8 = 0x02;
pub const AAP_BATTERY_LEFT: u8 = 0x04;
pub const AAP_BATTERY_CASE: u8 = 0x08;

// Ear detection status
pub const AAP_EAR_IN_EAR: u8 = 0x00;
pub const AAP_EAR_OUT: u8 = 0x01;
pub const AAP_EAR_IN_CASE: u8 = 0x02;

// Packet sizes
pub const AAP_HANDSHAKE_SIZE: usize = 16;
pub const AAP_REQUEST_NOTIF_SIZE: usize = 10;
pub const AAP_SET_FEATURES_SIZE: usize = 14;
pub const AAP_CONTROL_CMD_SIZE: usize = 11;
pub const AAP_MIN_BATTERY_SIZE: usize = 12;

// Sleep detection ("Pause Media When Falling Asleep"): the AirPods detect
// it, the host decides and pauses
/// Received: sleep status
pub const AAP_SLEEP_MSG_STATUS: u8 = 0x02;
/// Sent: confidence threshold
pub const AAP_SLEEP_MSG_THRESHOLD: u8 = 0x03;
/// Sent: detection reset, with a reason
pub const AAP_SLEEP_MSG_RESET: u8 = 0x04;
pub const AAP_SLEEP_STATUS_ASLEEP: u8 = 0x01;
pub const AAP_SLEEP_RESET_USER_ACTIVE: u8 = 0x01;
/// Header, opcode, length, type, value
pub const AAP_SLEEP_MSG_SIZE: usize = 10;

/// The hosts the AirPods are connected to (TiPi table): at most this many kept
pub const AAP_MAX_HOSTS: usize = 4;

/// Proximity keys request: 04 00 04 00 30 00 05 00
pub const AAP_PROXIMITY_KEYS_REQ_SIZE: usize = 8;

/// HD microphone stream (LibrePods PR #655): AAC-ELD mono, 64 kHz, 480
/// samples per frame, sent alongside A2DP playback
pub const AAP_MIC_START_SIZE: usize = 19;
pub const AAP_MIC_STOP_SIZE: usize = 12;

/// Smart Routing information, what Apple hosts tell the AirPods about
/// themselves: without it, AirPods taking this computer for an Apple device
/// drop it (e.g. when the primary pod goes in the case). Sent like a Mac on
/// connection: the audio score, then the state with the current time.
pub const AAP_SMART_ROUTING_SCORE_SIZE: usize = 12;
pub const AAP_SMART_ROUTING_STATE_SIZE: usize = 22;

/// The hosts the AirPods must keep together, the one playing first.
pub const AAP_PRIORITY_LIST_MAX_HOSTS: usize = 2;
pub const AAP_PRIORITY_LIST_MAX_SIZE: usize = 7 + 6 * AAP_PRIORITY_LIST_MAX_HOSTS;

// Pre-built packets
pub const AAP_PKT_HANDSHAKE: [u8; AAP_HANDSHAKE_SIZE] = [
    0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub const AAP_PKT_REQUEST_NOTIFICATIONS: [u8; AAP_REQUEST_NOTIF_SIZE] =
    [0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF];

pub const AAP_PKT_SET_FEATURES: [u8; AAP_SET_FEATURES_SIZE] = [
    0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub const AAP_PKT_REQUEST_PROXIMITY_KEYS: [u8; AAP_PROXIMITY_KEYS_REQ_SIZE] = [
    0x04,
    0x00,
    0x04,
    0x00,
    AAP_OPCODE_PROXIMITY_KEYS_REQ,
    0x00,
    0x05,
    0x00,
];

pub const AAP_PKT_MIC_START: [u8; AAP_MIC_START_SIZE] = [
    0x04,
    0x00,
    0x04,
    0x00,
    AAP_OPCODE_MIC_STREAM,
    0x00,
    0x00,
    0x00,
    0x09,
    0x00,
    0x00,
    0x01,
    0x82,
    0x00,
    0x00,
    0x00,
    0x04,
    0x96,
    0x00,
];

pub const AAP_PKT_MIC_STOP: [u8; AAP_MIC_STOP_SIZE] = [
    0x04,
    0x00,
    0x04,
    0x00,
    AAP_OPCODE_MIC_STREAM,
    0x00,
    0x00,
    0x00,
    0x02,
    0x00,
    0x03,
    0x01,
];

const MIC_AUDIO_HEADER_SIZE: usize = 22;
/// Timestamp (4), length (1)
const MIC_FRAME_HEADER_SIZE: usize = 5;

/// Why a packet did not parse (C `AapParseResult` other than `AAP_PARSE_OK`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AapParseError {
    Incomplete,
    InvalidHeader,
    UnknownOpcode,
    Malformed,
}

/// Result of [`aap_parse_packet`] (C `AapParseResult` + `AapParsedPacket`)
pub type AapParseResult<'a> = Result<AapPacket<'a>, AapParseError>;

/// Packet type after parsing (C `AapPacketType`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AapPacketType {
    Unknown,
    Battery,
    EarDetection,
    NoiseControl,
    ConvAwareness,
    CaDetection,
    Metadata,
    ListeningModes,
    AdaptiveLevel,
    ControlSetting,
    ProximityKeys,
    SleepDetection,
    AudioSource,
    Hosts,
    MicAudio,
    StemPress,
}

/// Parsed battery data
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AapBatteryData {
    /// 0-100 or -1
    pub left_level: i8,
    pub right_level: i8,
    pub case_level: i8,
    pub left_status: BatteryStatus,
    pub right_status: BatteryStatus,
    pub case_status: BatteryStatus,
    /// A pod is listed: the first one is the primary
    pub primary_known: bool,
    pub primary_left: bool,
}

/// Parsed ear detection data: by role, see [`AapBatteryData`] for the sides
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AapEarDetectionData {
    pub primary_in_ear: bool,
    pub secondary_in_ear: bool,
    pub primary_in_case: bool,
    pub secondary_in_case: bool,
}

/// Parsed metadata (C limits kept: 63, 15 and 31 bytes)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AapMetadata {
    pub device_name: String,
    pub model_number: String,
    pub manufacturer: String,
}

/// Listening modes configuration (bitmask)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AapListeningModes {
    pub off_enabled: bool,
    pub transparency_enabled: bool,
    pub anc_enabled: bool,
    pub adaptive_enabled: bool,
    /// Raw bitmask for debugging
    pub raw_value: u8,
}

/// Any other control command: identifier and its (up to 4) value bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AapControlSetting {
    pub id: u8,
    pub value: [u8; 4],
}

/// Keys used to recognize the AirPods' BLE advertisements
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AapProximityKeys {
    pub has_irk: bool,
    pub has_enc: bool,
    /// As sent: little-endian
    pub irk: [u8; AAP_PROXIMITY_KEY_SIZE],
    pub enc: [u8; AAP_PROXIMITY_KEY_SIZE],
}

/// Sleep detection update
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AapSleepDetection {
    /// AAP_SLEEP_MSG_STATUS for the status
    pub msg_type: u8,
    /// AAP_SLEEP_STATUS_ASLEEP when asleep
    pub status: u8,
    /// Playback to replay after the pause
    pub rewind_seconds: i32,
    /// Compared to the threshold
    pub confidence: u8,
}

/// Device the AirPods currently play from, among the hosts they are
/// connected to: several only when they take this computer for an Apple device
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AapAudioSourceType {
    #[default]
    None = 0x00,
    Call = 0x01,
    Media = 0x02,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AapAudioSource {
    /// "AA:BB:CC:DD:EE:FF", empty when none
    pub address: String,
    pub source_type: AapAudioSourceType,
}

/// One host in the TiPi table
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AapHost {
    pub address: String,
    pub status: u8,
    /// 0x02: the one they play from
    pub flags: u8,
}

/// The hosts the AirPods are connected to (at most [`AAP_MAX_HOSTS`] kept)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AapHosts {
    pub state: u8,
    pub hosts: Vec<AapHost>,
}

impl AapHosts {
    /// Number of hosts kept (C `count`)
    pub fn count(&self) -> usize {
        self.hosts.len()
    }
}

/// HD microphone audio (opcode 0x58, subtype 0x0001): AAC-ELD frames, each
/// [timestamp u32 LE][length u8][frame], after a 22-byte header. Borrows the
/// received packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AapMicAudio<'a> {
    pub frames: &'a [u8],
}

impl<'a> AapMicAudio<'a> {
    /// Next AAC-ELD frame (C `aap_mic_audio_next_frame`): `offset` is where to
    /// read, 0 for the first frame, advanced past it. `None` when there is no
    /// complete frame left.
    pub fn next_frame(&self, offset: &mut usize) -> Option<&'a [u8]> {
        aap_mic_audio_next_frame(self, offset)
    }
}

/// A successfully parsed packet (C `AapParsedPacket` with `AAP_PARSE_OK`)
#[derive(Debug, Clone, PartialEq)]
pub enum AapPacket<'a> {
    Battery(AapBatteryData),
    EarDetection(AapEarDetectionData),
    NoiseControl(NoiseControlMode),
    ConvAwareness(bool),
    CaDetection(i32),
    Metadata(AapMetadata),
    ListeningModes(AapListeningModes),
    /// 0-100
    AdaptiveLevel(i32),
    ControlSetting(AapControlSetting),
    ProximityKeys(AapProximityKeys),
    SleepDetection(AapSleepDetection),
    AudioSource(AapAudioSource),
    Hosts(AapHosts),
    MicAudio(AapMicAudio<'a>),
    /// AAP_STEM_PRESS_*
    StemPress(u8),
}

impl AapPacket<'_> {
    /// C `pkt->type`
    pub fn packet_type(&self) -> AapPacketType {
        match self {
            AapPacket::Battery(_) => AapPacketType::Battery,
            AapPacket::EarDetection(_) => AapPacketType::EarDetection,
            AapPacket::NoiseControl(_) => AapPacketType::NoiseControl,
            AapPacket::ConvAwareness(_) => AapPacketType::ConvAwareness,
            AapPacket::CaDetection(_) => AapPacketType::CaDetection,
            AapPacket::Metadata(_) => AapPacketType::Metadata,
            AapPacket::ListeningModes(_) => AapPacketType::ListeningModes,
            AapPacket::AdaptiveLevel(_) => AapPacketType::AdaptiveLevel,
            AapPacket::ControlSetting(_) => AapPacketType::ControlSetting,
            AapPacket::ProximityKeys(_) => AapPacketType::ProximityKeys,
            AapPacket::SleepDetection(_) => AapPacketType::SleepDetection,
            AapPacket::AudioSource(_) => AapPacketType::AudioSource,
            AapPacket::Hosts(_) => AapPacketType::Hosts,
            AapPacket::MicAudio(_) => AapPacketType::MicAudio,
            AapPacket::StemPress(_) => AapPacketType::StemPress,
        }
    }
}

/// Next AAC-ELD frame of a microphone audio packet; see [`AapMicAudio::next_frame`]
pub fn aap_mic_audio_next_frame<'a>(
    audio: &AapMicAudio<'a>,
    offset: &mut usize,
) -> Option<&'a [u8]> {
    let frames = audio.frames;
    if *offset + MIC_FRAME_HEADER_SIZE > frames.len() {
        return None;
    }
    let len = frames[*offset + 4] as usize;
    let start = *offset + MIC_FRAME_HEADER_SIZE;
    if len == 0 || start + len > frames.len() {
        return None;
    }
    *offset = start + len;
    Some(&frames[start..start + len])
}

/// Whether the buffer starts with a valid AAP header
pub fn aap_has_valid_header(data: &[u8]) -> bool {
    data.len() >= AAP_HEADER_SIZE
        && data[0] == AAP_HEADER_BYTE0
        && data[1] == AAP_HEADER_BYTE1
        && data[2] == AAP_HEADER_BYTE2
        && data[3] == AAP_HEADER_BYTE3
}

/// Opcode of a packet (assumes a valid header), 0 if too short
pub fn aap_get_opcode(data: &[u8]) -> u8 {
    if data.len() < 5 {
        0
    } else {
        data[4]
    }
}

fn battery_level(level: u8) -> i8 {
    if level <= 100 {
        level as i8
    } else {
        -1
    }
}

/// Parse a battery packet
pub fn aap_parse_battery(data: &[u8]) -> Result<AapBatteryData, AapParseError> {
    let len = data.len();
    if len < AAP_MIN_BATTERY_SIZE {
        return Err(AapParseError::Incomplete);
    }

    // Header: 04 00 04 00 04 00 [count] ...
    if data[4] != AAP_OPCODE_BATTERY || data[5] != 0x00 {
        return Err(AapParseError::Malformed);
    }

    let count = data[6] as usize;
    if count == 0 || count > 3 {
        return Err(AapParseError::Malformed);
    }

    // Verify we have enough data: header (7) + count * 5 bytes per component
    if len < 7 + count * 5 {
        return Err(AapParseError::Incomplete);
    }

    // Initialize to unavailable
    let mut battery = AapBatteryData {
        left_level: -1,
        right_level: -1,
        case_level: -1,
        left_status: BatteryStatus::Unknown,
        right_status: BatteryStatus::Unknown,
        case_status: BatteryStatus::Unknown,
        primary_known: false,
        primary_left: true,
    };

    // Parse each component (5 bytes: component, spacer, level, status, end_marker)
    for i in 0..count {
        let offset = 7 + i * 5;
        let component = data[offset];
        let mut level = data[offset + 2];
        let status = data[offset + 3];

        let bat_status = match status {
            0x01 => BatteryStatus::Charging,
            0x02 => BatteryStatus::Discharging,
            0x04 => BatteryStatus::Disconnected,
            _ => BatteryStatus::Unknown,
        };

        // A disconnected component (e.g. the case once both pods are out)
        // reports level 0: treat it as unavailable rather than empty.
        if bat_status == BatteryStatus::Disconnected {
            level = 0xFF;
        }

        // The primary pod is listed first
        if !battery.primary_known
            && (component == AAP_BATTERY_LEFT || component == AAP_BATTERY_RIGHT)
        {
            battery.primary_known = true;
            battery.primary_left = component == AAP_BATTERY_LEFT;
        }

        match component {
            // AirPods Max: single battery, stored in left_level
            AAP_BATTERY_SINGLE | AAP_BATTERY_LEFT => {
                battery.left_level = battery_level(level);
                battery.left_status = bat_status;
            }
            AAP_BATTERY_RIGHT => {
                battery.right_level = battery_level(level);
                battery.right_status = bat_status;
            }
            AAP_BATTERY_CASE => {
                battery.case_level = battery_level(level);
                battery.case_status = bat_status;
            }
            _ => {}
        }
    }

    Ok(battery)
}

/// Parse an ear detection packet: 04 00 04 00 06 00 [primary] [secondary]
pub fn aap_parse_ear_detection(data: &[u8]) -> Result<AapEarDetectionData, AapParseError> {
    if data.len() < 8 {
        return Err(AapParseError::Incomplete);
    }
    if data[4] != AAP_OPCODE_EAR_DETECTION || data[5] != 0x00 {
        return Err(AapParseError::Malformed);
    }
    let primary = data[6];
    let secondary = data[7];
    Ok(AapEarDetectionData {
        primary_in_ear: primary == AAP_EAR_IN_EAR,
        secondary_in_ear: secondary == AAP_EAR_IN_EAR,
        primary_in_case: primary == AAP_EAR_IN_CASE,
        secondary_in_case: secondary == AAP_EAR_IN_CASE,
    })
}

/// Parse a noise control response: 04 00 04 00 09 00 0D [mode] ...
pub fn aap_parse_noise_control(data: &[u8]) -> Result<NoiseControlMode, AapParseError> {
    if data.len() < 8 {
        return Err(AapParseError::Incomplete);
    }
    if data[4] != AAP_OPCODE_CONTROL || data[6] != AAP_CTRL_NOISE_CONTROL {
        return Err(AapParseError::Malformed);
    }
    let mode_byte = data[7];
    Ok(match NoiseControlMode::from_u8(mode_byte) {
        Some(mode) => mode,
        None => {
            // Not seen so far: shown as off, but logged to find out
            info!("Unknown noise control mode byte 0x{:02X}", mode_byte);
            NoiseControlMode::Off
        }
    })
}

/// Reads a NUL-terminated string at `*pos`, at most `max` bytes kept (the C
/// buffer size minus the terminator); stops at NUL without consuming it.
fn read_cstr(data: &[u8], pos: &mut usize, max: usize) -> String {
    let start = *pos;
    while *pos < data.len() && data[*pos] != 0 && *pos - start < max {
        *pos += 1;
    }
    String::from_utf8_lossy(&data[start..*pos]).into_owned()
}

/// Metadata packet: 04 00 04 00 1D 00 [5 bytes] [device_name\0]
/// [model_number\0] [manufacturer\0]
fn aap_parse_metadata(data: &[u8]) -> Result<AapMetadata, AapParseError> {
    let len = data.len();
    if len < 11 {
        return Err(AapParseError::Incomplete);
    }
    // Skip header (4) + opcode (1) + 00 (1) + 5 unknown bytes = position 11
    let mut pos = 11;
    let device_name = read_cstr(data, &mut pos, 63);
    if pos < len && data[pos] == 0 {
        pos += 1; // Skip null terminator
    }
    let model_number = read_cstr(data, &mut pos, 15);
    if pos < len && data[pos] == 0 {
        pos += 1;
    }
    let manufacturer = read_cstr(data, &mut pos, 31);
    Ok(AapMetadata {
        device_name,
        model_number,
        manufacturer,
    })
}

/// 04 00 04 00 31 00 [count] then per key: [type] 00 [length] 00 [key]
fn aap_parse_proximity_keys(data: &[u8]) -> Result<AapProximityKeys, AapParseError> {
    let len = data.len();
    if len < 7 {
        return Err(AapParseError::Incomplete);
    }
    let mut keys = AapProximityKeys::default();
    let mut offset = 7;

    for _ in 0..data[6] {
        if offset + 4 > len {
            return Err(AapParseError::Incomplete);
        }
        let key_type = data[offset];
        let key_len = data[offset + 2] as usize;
        offset += 4;
        if offset + key_len > len {
            return Err(AapParseError::Incomplete);
        }
        let key = &data[offset..offset + key_len];
        if key_len == AAP_PROXIMITY_KEY_SIZE && key_type == AAP_PROXIMITY_KEY_IRK {
            keys.irk.copy_from_slice(key);
            keys.has_irk = true;
        } else if key_len == AAP_PROXIMITY_KEY_SIZE && key_type == AAP_PROXIMITY_KEY_ENC {
            keys.enc.copy_from_slice(key);
            keys.has_enc = true;
        }
        offset += key_len;
    }
    Ok(keys)
}

/// 04 00 04 00 57 00 [length, 2 bytes LE] [type] [status] [?] [?] [?]
/// [rewind / 5 s] [confidence]
fn aap_parse_sleep_detection(data: &[u8]) -> Result<AapSleepDetection, AapParseError> {
    let len = data.len();
    if len < 9 {
        return Err(AapParseError::Incomplete);
    }
    let payload = data[6] as usize | ((data[7] as usize) << 8);
    if payload < 1 || len < 8 + payload {
        return Err(AapParseError::Incomplete);
    }
    let mut sleep = AapSleepDetection {
        msg_type: data[8],
        ..Default::default()
    };
    if sleep.msg_type != AAP_SLEEP_MSG_STATUS {
        return Ok(sleep);
    }
    if payload < 7 {
        return Err(AapParseError::Malformed);
    }
    sleep.status = data[9];
    sleep.rewind_seconds = 5 * data[13] as i32;
    sleep.confidence = data[14];
    Ok(sleep)
}

fn format_address(b: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    )
}

/// 04 00 04 00 0E 00 [address, least significant byte first] [type]; all
/// zero when nothing plays
fn aap_parse_audio_source(data: &[u8]) -> Result<AapAudioSource, AapParseError> {
    if data.len() < 13 {
        return Err(AapParseError::Incomplete);
    }
    let source_type = match data[12] {
        0x00 => AapAudioSourceType::None,
        0x01 => AapAudioSourceType::Call,
        0x02 => AapAudioSourceType::Media,
        _ => return Err(AapParseError::Malformed),
    };
    let address = if source_type != AapAudioSourceType::None {
        format_address([data[11], data[10], data[9], data[8], data[7], data[6]])
    } else {
        String::new()
    };
    Ok(AapAudioSource {
        address,
        source_type,
    })
}

/// 04 00 04 00 2E 00 01 [state] [count] ([address] [status] [flags])...
fn aap_parse_hosts(data: &[u8]) -> Result<AapHosts, AapParseError> {
    let len = data.len();
    if len < 9 {
        return Err(AapParseError::Incomplete);
    }
    let state = data[7];
    let count = data[8] as usize;
    if len < 9 + count * 8 {
        return Err(AapParseError::Incomplete);
    }
    let hosts = (0..count.min(AAP_MAX_HOSTS))
        .map(|i| {
            let e = &data[9 + i * 8..9 + i * 8 + 8];
            AapHost {
                address: format_address([e[0], e[1], e[2], e[3], e[4], e[5]]),
                status: e[6],
                flags: e[7],
            }
        })
        .collect();
    Ok(AapHosts { state, hosts })
}

fn parse_control_packet(data: &[u8]) -> AapParseResult<'static> {
    let len = data.len();
    if len < 8 {
        return Err(AapParseError::Incomplete);
    }
    let ctrl_id = data[6];
    match ctrl_id {
        AAP_CTRL_NOISE_CONTROL => aap_parse_noise_control(data).map(AapPacket::NoiseControl),
        AAP_CTRL_CONV_AWARENESS => Ok(AapPacket::ConvAwareness(data[7] == 0x01)),
        AAP_CTRL_LISTENING_MODES => {
            let modes = data[7];
            Ok(AapPacket::ListeningModes(AapListeningModes {
                raw_value: modes,
                off_enabled: modes & AAP_LISTENING_MODE_OFF != 0,
                transparency_enabled: modes & AAP_LISTENING_MODE_TRANSPARENCY != 0,
                anc_enabled: modes & AAP_LISTENING_MODE_ANC != 0,
                adaptive_enabled: modes & AAP_LISTENING_MODE_ADAPTIVE != 0,
            }))
        }
        // Announced on connection, like the settings
        AAP_CTRL_ADAPTIVE_LEVEL => Ok(AapPacket::AdaptiveLevel(data[7].min(100) as i32)),
        _ => {
            // Other settings: keep the raw value, missing bytes read as zero
            let mut setting = AapControlSetting {
                id: ctrl_id,
                value: [0; 4],
            };
            for i in 0..4 {
                if 7 + i < len {
                    setting.value[i] = data[7 + i];
                }
            }
            Ok(AapPacket::ControlSetting(setting))
        }
    }
}

/// Parse an incoming AAP packet
pub fn aap_parse_packet(data: &[u8]) -> AapParseResult<'_> {
    if !aap_has_valid_header(data) {
        return Err(AapParseError::InvalidHeader);
    }
    let len = data.len();
    if len < 5 {
        return Err(AapParseError::Incomplete);
    }

    match data[4] {
        AAP_OPCODE_BATTERY => aap_parse_battery(data).map(AapPacket::Battery),
        AAP_OPCODE_EAR_DETECTION => aap_parse_ear_detection(data).map(AapPacket::EarDetection),
        AAP_OPCODE_CONTROL => parse_control_packet(data),
        AAP_OPCODE_CA_DETECTION => {
            // Packet: 04 00 04 00 4B 00 02 00 01 [level]
            if len < 10 {
                return Err(AapParseError::Incomplete);
            }
            Ok(AapPacket::CaDetection(data[9] as i32))
        }
        AAP_OPCODE_STEM_PRESS => {
            if len < 8 {
                return Err(AapParseError::Incomplete);
            }
            Ok(AapPacket::StemPress(data[6]))
        }
        AAP_OPCODE_PROXIMITY_KEYS_RSP => {
            aap_parse_proximity_keys(data).map(AapPacket::ProximityKeys)
        }
        AAP_OPCODE_HOSTS => aap_parse_hosts(data).map(AapPacket::Hosts),
        AAP_OPCODE_AUDIO_SOURCE => aap_parse_audio_source(data).map(AapPacket::AudioSource),
        AAP_OPCODE_SLEEP_DETECTION => {
            aap_parse_sleep_detection(data).map(AapPacket::SleepDetection)
        }
        AAP_OPCODE_METADATA => aap_parse_metadata(data).map(AapPacket::Metadata),
        AAP_OPCODE_MIC_STREAM => {
            // 04 00 04 00 58 00 01 00 ...: audio; other subtypes not understood
            if len < MIC_AUDIO_HEADER_SIZE || data[6] != 0x01 || data[7] != 0x00 {
                return Err(AapParseError::UnknownOpcode);
            }
            Ok(AapPacket::MicAudio(AapMicAudio {
                frames: &data[MIC_AUDIO_HEADER_SIZE..],
            }))
        }
        _ => Err(AapParseError::UnknownOpcode),
    }
}

/// Interpret a conversation awareness event level (opcode 0x4B): 1 when the
/// user starts speaking (lower the volume), 0 when the conversation is over
/// (restore it), -1 for intermediate steps
pub fn aap_ca_speaking_from_level(level: u8) -> i32 {
    // Seen while speaking: 01 02, then 03 0B 04 08 09 once quiet.
    // Same interpretation as LibrePods Android.
    match level {
        0x01 | 0x02 => 1,
        0x06 | 0x08 | 0x09 => 0,
        _ => -1,
    }
}

/// Build a control command packet: 04 00 04 00 09 00 [id] [value...] padded
/// with zeros (at most 4 value bytes are used)
pub fn aap_build_control_cmd(id: u8, value: &[u8]) -> [u8; AAP_CONTROL_CMD_SIZE] {
    let mut buffer = [0u8; AAP_CONTROL_CMD_SIZE];
    buffer[0] = AAP_HEADER_BYTE0;
    buffer[1] = AAP_HEADER_BYTE1;
    buffer[2] = AAP_HEADER_BYTE2;
    buffer[3] = AAP_HEADER_BYTE3;
    buffer[4] = AAP_OPCODE_CONTROL;
    buffer[6] = id;
    let n = value.len().min(4);
    buffer[7..7 + n].copy_from_slice(&value[..n]);
    buffer
}

/// Build a noise control command packet
pub fn aap_build_noise_control_cmd(mode: NoiseControlMode) -> [u8; AAP_CONTROL_CMD_SIZE] {
    // The modes are numbered as on the wire
    aap_build_control_cmd(AAP_CTRL_NOISE_CONTROL, &[mode as u8])
}

/// Build an adaptive noise level command (level clamped to 0-100)
pub fn aap_build_adaptive_level_cmd(level: i32) -> [u8; AAP_CONTROL_CMD_SIZE] {
    aap_build_control_cmd(AAP_CTRL_ADAPTIVE_LEVEL, &[level.clamp(0, 100) as u8])
}

/// Build a sleep detection message for the AirPods (threshold or reset)
pub fn aap_build_sleep_detection_msg(msg_type: u8, value: u8) -> [u8; AAP_SLEEP_MSG_SIZE] {
    [
        0x04,
        0x00,
        0x04,
        0x00,
        AAP_OPCODE_SLEEP_DETECTION,
        0x00,
        0x02,
        0x00,
        msg_type,
        value,
    ]
}

/// 04 00 04 00 44 00 04 00 02 00 03 [score]
pub fn aap_build_smart_routing_score(score: u8) -> [u8; AAP_SMART_ROUTING_SCORE_SIZE] {
    [
        0x04,
        0x00,
        0x04,
        0x00,
        AAP_OPCODE_SMART_ROUTING,
        0x00,
        0x04,
        0x00,
        0x02,
        0x00,
        0x03,
        score,
    ]
}

/// 04 00 04 00 44 00 0E 00 03 00 [state] 01 00 00 [time, LE] 00 00 00 00
pub fn aap_build_smart_routing_state(
    state: u8,
    unix_time: u32,
) -> [u8; AAP_SMART_ROUTING_STATE_SIZE] {
    let t = unix_time.to_le_bytes();
    [
        0x04,
        0x00,
        0x04,
        0x00,
        AAP_OPCODE_SMART_ROUTING,
        0x00,
        0x0E,
        0x00,
        0x03,
        0x00,
        state,
        0x01,
        0x00,
        0x00,
        t[0],
        t[1],
        t[2],
        t[3],
        0x00,
        0x00,
        0x00,
        0x00,
    ]
}

/// Parses "AA:BB:CC:DD:EE:FF" (1-2 hex digits per byte, nothing after), as
/// C's `sscanf("%2x:%2x:%2x:%2x:%2x:%2x%c") == 6`.
pub fn parse_bt_address(address: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = address.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        out[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(out)
}

/// 04 00 04 00 14 00 [count] [address, reversed]...: the hosts the AirPods
/// must keep together, the one playing first, as a Mac tells them when it
/// shares them with an iPhone. `None` for a bad address or count (C returns 0).
pub fn aap_build_priority_list(addresses: &[&str]) -> Option<Vec<u8>> {
    let count = addresses.len();
    if count == 0 || count > AAP_PRIORITY_LIST_MAX_HOSTS {
        return None;
    }
    let mut buffer = vec![
        0x04,
        0x00,
        0x04,
        0x00,
        AAP_OPCODE_PRIORITY_LIST,
        0x00,
        count as u8,
    ];
    for address in addresses {
        let b = parse_bt_address(address)?;
        buffer.extend(b.iter().rev());
    }
    Some(buffer)
}

/// Build a conversational awareness command (01 on, 02 off)
pub fn aap_build_conv_awareness_cmd(enable: bool) -> [u8; AAP_CONTROL_CMD_SIZE] {
    aap_build_control_cmd(AAP_CTRL_CONV_AWARENESS, &[if enable { 0x01 } else { 0x02 }])
}

/// Build a listening modes configuration command (AAP_LISTENING_MODE_* bitmask)
pub fn aap_build_listening_modes_cmd(modes: u8) -> [u8; AAP_CONTROL_CMD_SIZE] {
    aap_build_control_cmd(AAP_CTRL_LISTENING_MODES, &[modes])
}

/// The debug line [`aap_debug_print_packet`] logs, `None` when nothing is
/// logged (microphone audio).
pub fn aap_debug_format_packet(prefix: &str, data: &[u8]) -> Option<String> {
    use std::fmt::Write;
    let len = data.len();
    if len > 7 && data[0] == 0x04 && data[4] == AAP_OPCODE_MIC_STREAM && data[6] == 0x01 {
        return None; // Microphone audio: 30 packets a second
    }
    if len > 4 && data[0] == 0x04 && data[4] == AAP_OPCODE_PROXIMITY_KEYS_RSP {
        // Debug logs get pasted in issues: never the IRK and encryption key.
        // Only their types and sizes: 04 00 04 00 31 00 [count] [type] 00 [size] 00 [key]...
        let mut types = String::new();
        let mut i = 7;
        while i + 4 <= len {
            let _ = write!(types, " 0x{:02X}({})", data[i], data[i + 2]);
            i += 4 + data[i + 2] as usize;
        }
        return Some(format!("{}: proximity keys, not shown:{}", prefix, types));
    }
    if len > 4 && data[0] == 0x04 && data[4] == AAP_OPCODE_METADATA {
        // Nor the serial numbers, after the name and model logged once parsed
        return Some(format!("{}: metadata ({} bytes, not shown)", prefix, len));
    }
    let mut hex = String::with_capacity(3 * 64 + 32);
    for b in data.iter().take(64) {
        let _ = write!(hex, "{:02X} ", b);
    }
    if len > 64 {
        let _ = write!(hex, "... ({} more bytes)", len - 64);
    }
    Some(format!("{}: {}", prefix, hex))
}

/// Debug: log a packet as hex (raw packet dumps are verbose: debug level only)
pub fn aap_debug_print_packet(prefix: &str, data: &[u8]) {
    if let Some(line) = aap_debug_format_packet(prefix, data) {
        debug!("{}", line);
    }
}
