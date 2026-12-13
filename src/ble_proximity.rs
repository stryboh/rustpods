//! Port of daemon/src/ble_proximity.c
//!
//! Apple "proximity pairing" BLE advertisements (manufacturer 0x004C, type
//! 0x07), broadcast by AirPods even when they are not connected to us. Their
//! plaintext part tells whether the pods are in the ears and what the AirPods
//! are doing with their current host, which drives automatic connection.

use crate::aes128::{aes128_decrypt_block, aes128_encrypt_block};
use log::debug;

pub const APPLE_COMPANY_ID: u16 = 0x004C;

// Connection state with the current host (byte 10), checked with an iPhone.
// Kept as plain u8 constants: unknown values occur and must be kept as is.
pub const PROXIMITY_CONN_DISCONNECTED: u8 = 0x00;
pub const PROXIMITY_CONN_IDLE: u8 = 0x04;
pub const PROXIMITY_CONN_MUSIC: u8 = 0x05;
pub const PROXIMITY_CONN_CALL: u8 = 0x06;
pub const PROXIMITY_CONN_RINGING: u8 = 0x07;
pub const PROXIMITY_CONN_HANGING_UP: u8 = 0x09;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProximityInfo {
    /// Same IDs as AirPodsModel (e.g. 0x2420)
    pub model: u16,
    /// At least one pod in an ear
    pub in_ear: bool,
    /// This pod, or both, in the case
    pub in_case: bool,
    /// One of the PROXIMITY_CONN_* values (or unknown)
    pub connection_state: u8,
    /// Pod pairs below are primary first
    pub primary_left: bool,
    /// The case is open; stale unless in_case
    pub lid_open: bool,
}

/// Precise battery from the encrypted part of the advert, -1 if unknown
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProximityBattery {
    pub left: i32,
    pub right: i32,
    pub case_level: i32,
    pub left_charging: bool,
    pub right_charging: bool,
    pub case_charging: bool,
}

impl Default for ProximityBattery {
    fn default() -> Self {
        Self {
            left: -1,
            right: -1,
            case_level: -1,
            left_charging: false,
            right_charging: false,
            case_charging: false,
        }
    }
}

pub const PROXIMITY_ENC_KEY_SIZE: usize = 16;

const PROXIMITY_TYPE: u8 = 0x07;
const PROXIMITY_MIN_SIZE: usize = 11;

// Status byte (5)
const STATUS_POD_IN_EAR_1: u8 = 0x02;
const STATUS_BOTH_IN_CASE: u8 = 0x04;
const STATUS_POD_IN_EAR_2: u8 = 0x08;
const STATUS_PRIMARY_LEFT: u8 = 0x20;
const STATUS_THIS_IN_CASE: u8 = 0x40;

/// Lid byte (8): set while the case is closed; the low bits count openings.
/// Only a pod in the case knows.
const LID_CLOSED: u8 = 0x08;

/// Encrypted block at the end of the advert: [?] [primary pod] [other pod]
/// [case], each level & 0x7F (0x7F unknown), bit 7 = charging
const ENCRYPTED_SIZE: usize = 16;
const LEVEL_UNKNOWN: u8 = 0x7F;

/// Parse Apple manufacturer data; None if it is not a paired AirPods advert
pub fn proximity_parse(data: &[u8]) -> Option<ProximityInfo> {
    // 07 [length] [01 = paired] [model:2] [status] [batteries:2] [lid]
    // [color] [connection state] [encrypted payload...]
    if data.len() < PROXIMITY_MIN_SIZE || data[0] != PROXIMITY_TYPE {
        return None;
    }

    // Pairing mode adverts use another layout
    if data[2] != 0x01 {
        return None;
    }

    let status = data[5];
    Some(ProximityInfo {
        model: ((data[3] as u16) << 8) | data[4] as u16,
        in_ear: status & (STATUS_POD_IN_EAR_1 | STATUS_POD_IN_EAR_2) != 0,
        in_case: status & (STATUS_THIS_IN_CASE | STATUS_BOTH_IN_CASE) != 0,
        connection_state: data[10],
        primary_left: status & STATUS_PRIMARY_LEFT != 0,
        lid_open: data[8] & LID_CLOSED == 0,
    })
}

/// (level or -1, charging)
fn read_level(byte: u8) -> (i32, bool) {
    let level = if byte & 0x7F == LEVEL_UNKNOWN {
        -1
    } else {
        (byte & 0x7F) as i32
    };
    (level, level >= 0 && byte & 0x80 != 0)
}

fn key16(key: &[u8]) -> Option<&[u8; 16]> {
    key.get(..16)?.try_into().ok()
}

/// Decrypt the battery levels with the ENC key the AirPods give over AAP
/// (used as sent). None if the advert is too short or the key is missing
/// (an empty or short slice stands for C's NULL).
pub fn proximity_decrypt_battery(
    enc_key: &[u8],
    data: &[u8],
    info: &ProximityInfo,
) -> Option<ProximityBattery> {
    let key = key16(enc_key)?;
    if data.len() < PROXIMITY_MIN_SIZE + ENCRYPTED_SIZE {
        return None;
    }

    let block: &[u8; 16] = data[data.len() - ENCRYPTED_SIZE..].try_into().ok()?;
    let plain = aes128_decrypt_block(key, block);

    // Primary pod first: swapped when the right one is primary
    let (left_index, right_index) = if info.primary_left { (1, 2) } else { (2, 1) };
    let (left, left_charging) = read_level(plain[left_index]);
    let (right, right_charging) = read_level(plain[right_index]);
    let (case_level, case_charging) = read_level(plain[3]);
    Some(ProximityBattery {
        left,
        right,
        case_level,
        left_charging,
        right_charging,
        case_charging,
    })
}

// Case advert: an entry of the Apple data, [07] [11] [06] [encrypted:16]
const CASE_ENTRY_SIZE: u8 = 0x11;
const CASE_ENTRY_KIND: u8 = 0x06;

fn level_byte_valid(byte: u8) -> bool {
    byte & 0x7F <= 100 || byte & 0x7F == LEVEL_UNKNOWN
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X} ")).collect()
}

/// The charging case has its own advert, under another address: recognized
/// by decrypting it with the same ENC key. Returns (level or -1, charging);
/// None if the advert is not from the case of these AirPods.
pub fn proximity_decrypt_case(enc_key: &[u8], data: &[u8]) -> Option<(i32, bool)> {
    let key = key16(enc_key)?;
    let len = data.len();

    // Apple data is a list of [type] [length] [value] entries
    let mut i = 0usize;
    while i + 2 <= len {
        let entry_len = data[i + 1] as usize;
        if data[i] != PROXIMITY_TYPE
            || data[i + 1] != CASE_ENTRY_SIZE
            || i + 2 + CASE_ENTRY_SIZE as usize > len
            || data[i + 2] != CASE_ENTRY_KIND
        {
            i += 2 + entry_len;
            continue;
        }

        let block: &[u8; 16] = data[i + 3..i + 3 + ENCRYPTED_SIZE].try_into().ok()?;
        let plain = aes128_decrypt_block(key, block);

        // With another key, the block decrypts to noise: these bytes are
        // zero, and the levels in range, only with the right one. Byte 9
        // changes when the lid moves.
        if plain[8] != 0
            || plain[10] != 0
            || plain[11] != 0
            || !level_byte_valid(plain[3])
            || !level_byte_valid(plain[4])
            || !level_byte_valid(plain[5])
        {
            // Debug for new models: the decrypted block holds only levels and
            // flags (noise for another device's case), never the key
            debug!("Case advert rejected: {}-> {}", hex(block), hex(&plain));
            return None;
        }

        return Some(read_level(plain[3]));
    }
    None
}

/// Like sscanf("%2x:%2x:%2x:%2x:%2x:%2x"): six fields of 1-2 hex digits
fn parse_address(address: &str) -> Option<[u8; 6]> {
    let bytes = address.as_bytes();
    let mut out = [0u8; 6];
    let mut pos = 0;
    for (n, slot) in out.iter_mut().enumerate() {
        if n > 0 {
            if bytes.get(pos) != Some(&b':') {
                return None;
            }
            pos += 1;
        }
        let start = pos;
        while pos < bytes.len() && pos - start < 2 && bytes[pos].is_ascii_hexdigit() {
            pos += 1;
        }
        if pos == start {
            return None;
        }
        *slot = u8::from_str_radix(&address[start..pos], 16).ok()?;
    }
    Some(out)
}

/// Whether a BLE resolvable private address ("70:7A:EC:AE:5F:F8") belongs to
/// the device owning this IRK (16 bytes, little-endian as sent by AirPods).
/// An empty/short `irk` stands for C's NULL.
pub fn proximity_address_matches(irk: &[u8], address: &str) -> bool {
    let (Some(irk), Some(b)) = (key16(irk), parse_address(address)) else {
        return false;
    };

    // Resolvable private addresses start with bits 01
    if b[0] & 0xC0 != 0x40 {
        return false;
    }

    // Bluetooth Core Spec Vol 3 Part H 2.2.2: hash = ah(IRK, prand) =
    // AES-128(IRK, 0^104 || prand) mod 2^24, everything most significant
    // byte first. AirPods send the IRK least significant byte first.
    let mut key = [0u8; 16];
    for (i, k) in key.iter_mut().enumerate() {
        *k = irk[15 - i];
    }
    let mut block = [0u8; 16];
    block[13] = b[0];
    block[14] = b[1];
    block[15] = b[2];

    let out = aes128_encrypt_block(&key, &block);

    out[13] == b[3] && out[14] == b[4] && out[15] == b[5]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoConnectTrigger {
    /// Pods just put in the ears
    Ears,
    /// Playback started on this computer
    Playback,
}

/// Whether the AirPods may soon be free for playback here: right after a
/// pause on the other device they still report music for 2-3 s
pub fn autoconnect_worth_waiting(info: &ProximityInfo) -> bool {
    // A call is not paused in a few seconds
    info.in_ear && info.connection_state == PROXIMITY_CONN_MUSIC
}

/// Whether connecting now would not take the AirPods away from another
/// device that is using them. Connecting takes them from an idle iPhone,
/// so that is only done when playback starts here (an explicit choice).
pub fn autoconnect_allowed(info: &ProximityInfo, trigger: AutoConnectTrigger) -> bool {
    // Audio must not jump to AirPods lying on the desk
    if !info.in_ear {
        return false;
    }

    match info.connection_state {
        PROXIMITY_CONN_DISCONNECTED => true,
        PROXIMITY_CONN_IDLE => trigger == AutoConnectTrigger::Playback,
        // Music, call, ringing on another device, or unknown: never
        _ => false,
    }
}
