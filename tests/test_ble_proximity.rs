//! Port of daemon/tests/test_ble_proximity.c: BLE proximity advertisement
//! and automatic connection tests

use rustpods::aes128::aes128_encrypt_block;
use rustpods::ble_proximity::*;

/// Advert captured from AirPods Pro 2 USB-C in both ears, playing music on an
/// iPhone (2026-09-28); the last 16 bytes are the encrypted payload
const ADVERT_MUSIC: [u8; 27] = [
    0x07, 0x19, 0x01, 0x24, 0x20, 0x0b, 0x43, 0x8f, 0x11, 0x00, 0x05, 0xad, 0x53, 0xf7, 0xc3, 0x70,
    0x5d, 0x6d, 0xba, 0xe4, 0xc4, 0x86, 0x5c, 0xb8, 0x48, 0x4f, 0x6d,
];

#[test]
fn parse() {
    let info = proximity_parse(&ADVERT_MUSIC).unwrap();
    assert_eq!(info.model, 0x2420);
    assert!(info.in_ear);
    assert!(!info.in_case);
    assert_eq!(info.connection_state, PROXIMITY_CONN_MUSIC);

    // One pod out (status 0x09, also captured): still in an ear
    let mut one_out = ADVERT_MUSIC;
    one_out[5] = 0x09;
    let info = proximity_parse(&one_out).unwrap();
    assert!(info.in_ear);
    assert!(!info.in_case);

    // Both in the case, opened and closed twice: status and lid bytes as
    // captured, from either pod
    let lids = [
        (0x35, 0x51, true),
        (0x34, 0x59, false),
        (0x34, 0x52, true),
        (0x55, 0x51, true),
        (0x35, 0x5a, false),
        (0x55, 0x59, false),
    ];
    for (status, lid, open) in lids {
        let mut in_case = ADVERT_MUSIC;
        in_case[5] = status;
        in_case[8] = lid;
        let info = proximity_parse(&in_case).unwrap();
        assert!(info.in_case);
        assert_eq!(info.lid_open, open);
    }

    // Not a proximity advert, pairing mode, too short
    let mut other_type = ADVERT_MUSIC;
    other_type[0] = 0x10;
    assert!(proximity_parse(&other_type).is_none());
    let mut pairing = ADVERT_MUSIC;
    pairing[2] = 0x00;
    assert!(proximity_parse(&pairing).is_none());
    assert!(proximity_parse(&ADVERT_MUSIC[..10]).is_none());
    assert!(proximity_parse(&[]).is_none());
}

#[test]
fn address_resolution() {
    // Bluetooth Core Spec Vol 3 Part H D.7: IRK ec0234a357c8ad05341010a60a397d9b,
    // prand 708194 -> hash 0dfbaa. The AirPods send the IRK reversed.
    let irk_msb: [u8; 16] = [
        0xec, 0x02, 0x34, 0xa3, 0x57, 0xc8, 0xad, 0x05, 0x34, 0x10, 0x10, 0xa6, 0x0a, 0x39, 0x7d,
        0x9b,
    ];
    let mut irk = [0u8; 16];
    for i in 0..16 {
        irk[i] = irk_msb[15 - i];
    }

    assert!(proximity_address_matches(&irk, "70:81:94:0D:FB:AA"));
    assert!(proximity_address_matches(&irk, "70:81:94:0d:fb:aa"));
    assert!(!proximity_address_matches(&irk, "70:81:94:0D:FB:AB"));
    // Not a resolvable private address (top bits must be 01)
    assert!(!proximity_address_matches(&irk, "30:81:94:0D:FB:AA"));
    assert!(!proximity_address_matches(&irk, "not an address"));
    // C: NULL IRK
    assert!(!proximity_address_matches(&[], "70:81:94:0D:FB:AA"));
}

#[test]
fn autoconnect_rules() {
    // (state, in_ear, ears_trigger, playback_trigger)
    let cases = [
        // Free AirPods: connect
        (PROXIMITY_CONN_DISCONNECTED, true, true, true),
        // Idle on another device: connecting takes them from it, so only
        // when playback starts here
        (PROXIMITY_CONN_IDLE, true, false, true),
        // In use elsewhere: never
        (PROXIMITY_CONN_MUSIC, true, false, false),
        (PROXIMITY_CONN_CALL, true, false, false),
        (PROXIMITY_CONN_RINGING, true, false, false),
        (PROXIMITY_CONN_HANGING_UP, true, false, false),
        (0x42, true, false, false),
        // Not worn: never
        (PROXIMITY_CONN_DISCONNECTED, false, false, false),
    ];

    for (state, in_ear, ears, playback) in cases {
        let info = ProximityInfo {
            model: 0x2420,
            in_ear,
            connection_state: state,
            ..Default::default()
        };
        assert_eq!(autoconnect_allowed(&info, AutoConnectTrigger::Ears), ears);
        assert_eq!(
            autoconnect_allowed(&info, AutoConnectTrigger::Playback),
            playback
        );
    }
}

#[test]
fn worth_waiting() {
    let music = ProximityInfo {
        model: 0x2420,
        in_ear: true,
        connection_state: PROXIMITY_CONN_MUSIC,
        ..Default::default()
    };
    let call = ProximityInfo {
        model: 0x2420,
        in_ear: true,
        connection_state: PROXIMITY_CONN_CALL,
        ..Default::default()
    };
    let not_worn = ProximityInfo {
        model: 0x2420,
        in_ear: false,
        connection_state: PROXIMITY_CONN_MUSIC,
        ..Default::default()
    };

    // Music just paused on the iPhone still reads "music" for 2-3 s
    assert!(autoconnect_worth_waiting(&music));
    assert!(!autoconnect_worth_waiting(&call));
    assert!(!autoconnect_worth_waiting(&not_worn));
}

/// The advert carries Apple's product ID little-endian: the model enum must
/// use the bytes as they come (0x2027 is sent 27 20).
/// The AirPodsModel values are written as numbers here (AIRPODS_MODEL_PRO_2_USBC
/// = 0x2420, PRO_3 = 0x2720, 5 = 0x3620, 5_WIRELESS_CHARGING = 0x3020,
/// MAX_2 = 0x2D20); the airpods_model_has_ble_case / is_headphones checks of
/// the C test belong with airpods_state (ported in tests/test_aap_protocol.rs
/// or the airpods_state tests of the foundation group).
#[test]
fn model_ids() {
    let cases = [
        ([0x24, 0x20], 0x2420u16),
        ([0x27, 0x20], 0x2720),
        ([0x36, 0x20], 0x3620),
        ([0x30, 0x20], 0x3020),
        ([0x2D, 0x20], 0x2D20),
    ];
    for (bytes, model) in cases {
        let mut advert = ADVERT_MUSIC;
        advert[3] = bytes[0];
        advert[4] = bytes[1];
        let info = proximity_parse(&advert).unwrap();
        assert_eq!(info.model, model);
    }
}

const KEY: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

/// An advert encrypted here with a made-up key (the real ENC key is a
/// secret): right pod primary, so the pods arrive swapped
#[test]
fn decrypt_battery() {
    // [?] [primary = right: 64 %] [left: 70 %, charging] [case: unknown]
    let mut plain = [0u8; 16];
    plain[..4].copy_from_slice(&[0x00, 64, 0x80 | 70, 0x7F]);
    let mut advert = ADVERT_MUSIC;
    advert[5] &= !0x20; // Right pod primary
    let n = advert.len();
    let enc = aes128_encrypt_block(&KEY, &plain);
    advert[n - 16..].copy_from_slice(&enc);

    let info = proximity_parse(&advert).unwrap();
    assert!(!info.primary_left);
    let battery = proximity_decrypt_battery(&KEY, &advert, &info).unwrap();
    assert_eq!(battery.left, 70);
    assert!(battery.left_charging);
    assert_eq!(battery.right, 64);
    assert!(!battery.right_charging);
    assert_eq!(battery.case_level, -1);
    assert!(!battery.case_charging);

    // Too short to hold the encrypted block
    assert!(proximity_decrypt_battery(&KEY, &advert[..20], &info).is_none());
}

/// The case's advert, behind another entry, encrypted with a made-up key
#[test]
fn decrypt_case() {
    let other_key = [0u8; 16];
    // Case at 49 %, charging; pods unknown
    let mut plain = [0u8; 16];
    plain[..8].copy_from_slice(&[0x10, 0x20, 0x0E, 0x80 | 49, 0xFF, 0xFF, 0x50, 0x01]);
    let mut advert = [0u8; 23];
    advert[..7].copy_from_slice(&[0x12, 0x02, 0x64, 0x00, 0x07, 0x11, 0x06]);

    advert[7..].copy_from_slice(&aes128_encrypt_block(&KEY, &plain));
    assert_eq!(proximity_decrypt_case(&KEY, &advert), Some((49, true)));

    // Another case, or noise: rejected
    assert!(proximity_decrypt_case(&other_key, &advert).is_none());
    plain[9] = 0x0E; // Lid just moved
    advert[7..].copy_from_slice(&aes128_encrypt_block(&KEY, &plain));
    assert!(proximity_decrypt_case(&KEY, &advert).is_some());
    plain[10] = 0x01;
    advert[7..].copy_from_slice(&aes128_encrypt_block(&KEY, &plain));
    assert!(proximity_decrypt_case(&KEY, &advert).is_none());

    // Truncated, and the pods' advert
    assert!(proximity_decrypt_case(&KEY, &advert[..22]).is_none());
    assert!(proximity_decrypt_case(&KEY, &ADVERT_MUSIC).is_none());
}
