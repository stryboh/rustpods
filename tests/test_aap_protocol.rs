//! Port of daemon/tests/test_aap_protocol.c: AAP parser tests, using packets
//! captured from real AirPods.

#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/mic_audio_fixture.rs"]
mod mic_audio_fixture;

use log::Level;
use mic_audio_fixture::*;
use rustpods::aap_protocol::*;
use rustpods::airpods_state::{AirPodsModel, BatteryStatus, NoiseControlMode};

fn parse(pkt: &[u8]) -> AapPacket<'_> {
    aap_parse_packet(pkt).expect("packet should parse")
}

fn battery(pkt: &[u8]) -> AapBatteryData {
    match parse(pkt) {
        AapPacket::Battery(b) => b,
        other => panic!("not a battery packet: {:?}", other),
    }
}

fn ears(pkt: &[u8]) -> AapEarDetectionData {
    match parse(pkt) {
        AapPacket::EarDetection(e) => e,
        other => panic!("not an ear detection packet: {:?}", other),
    }
}

// ============================================================================
// Battery
// ============================================================================

#[test]
fn test_battery_in_ears() {
    // Both pods in ears, case disconnected (level 0, status 0x04)
    let pkt = [
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x0D, 0x02, 0x01, 0x04, 0x01, 0x10,
        0x02, 0x01, 0x08, 0x01, 0x00, 0x04, 0x01,
    ];
    assert_eq!(parse(&pkt).packet_type(), AapPacketType::Battery);
    let b = battery(&pkt);
    assert_eq!(b.left_level, 16);
    assert_eq!(b.right_level, 13);
    assert_eq!(b.left_status, BatteryStatus::Discharging);
    assert_eq!(b.right_status, BatteryStatus::Discharging);
    // A disconnected case must be unavailable, not 0%
    assert_eq!(b.case_level, -1);
    assert_eq!(b.case_status, BatteryStatus::Disconnected);
    // The right pod is listed first: it is the primary one
    assert!(b.primary_known);
    assert!(!b.primary_left);
}

#[test]
fn test_battery_in_case() {
    // Pods charging in the case, components in a different order
    let pkt = [
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 0x10, 0x01, 0x01, 0x02, 0x01, 0x0D,
        0x01, 0x01, 0x08, 0x01, 0x1F, 0x02, 0x01,
    ];
    let b = battery(&pkt);
    assert_eq!(b.left_level, 16);
    assert_eq!(b.right_level, 13);
    assert_eq!(b.case_level, 31);
    assert_eq!(b.left_status, BatteryStatus::Charging);
    assert_eq!(b.right_status, BatteryStatus::Charging);
    assert_eq!(b.case_status, BatteryStatus::Discharging);
    assert!(b.primary_left);
}

#[test]
fn test_battery_unknown_level() {
    // Case level 0xFF right after a pod is put back in the case
    let pkt = [
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x3D, 0x01, 0x01, 0x04, 0x01, 0x3F,
        0x02, 0x01, 0x08, 0x01, 0xFF, 0x04, 0x01,
    ];
    let b = battery(&pkt);
    assert_eq!(b.right_level, 61);
    assert_eq!(b.left_level, 63);
    assert_eq!(b.case_level, -1);
}

#[test]
fn test_battery_malformed() {
    let zero_count = [
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let truncated = [
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x0D, 0x02, 0x01,
    ];
    let too_short = [0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01];

    assert_eq!(aap_parse_packet(&zero_count), Err(AapParseError::Malformed));
    assert_eq!(aap_parse_packet(&truncated), Err(AapParseError::Incomplete));
    assert_eq!(aap_parse_packet(&too_short), Err(AapParseError::Incomplete));
}

// ============================================================================
// Ear detection
// ============================================================================

#[test]
fn test_ear_detection() {
    let both_in = [0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x00];
    let primary_out = [0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x01, 0x00];
    let both_in_case = [0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x02, 0x02];

    assert_eq!(parse(&both_in).packet_type(), AapPacketType::EarDetection);
    let e = ears(&both_in);
    assert!(e.primary_in_ear);
    assert!(e.secondary_in_ear);
    assert!(!e.primary_in_case);

    let e = ears(&primary_out);
    assert!(!e.primary_in_ear);
    assert!(e.secondary_in_ear);
    assert!(!e.primary_in_case);

    let e = ears(&both_in_case);
    assert!(!e.primary_in_ear);
    assert!(!e.secondary_in_ear);
    assert!(e.primary_in_case);
    assert!(e.secondary_in_case);
}

// ============================================================================
// Control commands
// ============================================================================

#[test]
fn test_noise_control() {
    let cases = [
        (0x01, NoiseControlMode::Off),
        (0x02, NoiseControlMode::Anc),
        (0x03, NoiseControlMode::Transparency),
        (0x04, NoiseControlMode::Adaptive),
    ];
    for (byte, mode) in cases {
        let pkt = [
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, byte, 0x00, 0x00, 0x00,
        ];
        assert_eq!(parse(&pkt), AapPacket::NoiseControl(mode));
        assert_eq!(parse(&pkt).packet_type(), AapPacketType::NoiseControl);
    }
}

#[test]
fn test_conversational_awareness() {
    let enabled = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x01, 0x00, 0x00, 0x00,
    ];
    let disabled = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x02, 0x00, 0x00, 0x00,
    ];

    assert_eq!(parse(&enabled).packet_type(), AapPacketType::ConvAwareness);
    assert_eq!(parse(&enabled), AapPacket::ConvAwareness(true));
    assert_eq!(parse(&disabled), AapPacket::ConvAwareness(false));
}

/// Announced on connection (level 50, and 0 after moving the slider to the
/// end on an iPhone, captured 2026-09-30)
#[test]
fn test_adaptive_level() {
    let fifty = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0x32, 0x00, 0x00, 0x00,
    ];
    let zero = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0x00, 0x00, 0x00, 0x00,
    ];
    let too_high = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0xC8, 0x00, 0x00, 0x00,
    ];

    assert_eq!(parse(&fifty).packet_type(), AapPacketType::AdaptiveLevel);
    assert_eq!(parse(&fifty), AapPacket::AdaptiveLevel(50));
    assert_eq!(parse(&zero), AapPacket::AdaptiveLevel(0));
    assert_eq!(parse(&too_high), AapPacket::AdaptiveLevel(100));
}

/// HD microphone audio: the frames after the header, a truncated one left
/// out; the stream's other subtypes are not audio
#[test]
fn test_mic_audio() {
    let p = parse(&MIC_FIXTURE_PACKET);
    assert_eq!(p.packet_type(), AapPacketType::MicAudio);
    let AapPacket::MicAudio(audio) = p else {
        unreachable!()
    };

    let mut offset = 0;
    for expected in MIC_FIXTURE_FRAME_LEN {
        let frame = aap_mic_audio_next_frame(&audio, &mut offset).expect("frame");
        assert_eq!(frame.len(), expected);
    }
    assert!(audio.next_frame(&mut offset).is_none());

    let shorter = AapMicAudio {
        frames: &audio.frames[..audio.frames.len() - 10],
    };
    let mut offset = 0;
    let mut frames = 0;
    while shorter.next_frame(&mut offset).is_some() {
        frames += 1;
    }
    assert_eq!(frames, MIC_FIXTURE_FRAMES - 1);

    assert_eq!(
        aap_parse_packet(&AAP_PKT_MIC_STOP),
        Err(AapParseError::UnknownOpcode)
    );
}

/// Stem presses, once reported in place of the AirPods' own action:
/// double then triple press on the right bud (AirPods Pro 2)
#[test]
fn test_stem_press() {
    let doubled = [0x04, 0x00, 0x04, 0x00, 0x19, 0x00, 0x06, 0x02];
    let tripled = [0x04, 0x00, 0x04, 0x00, 0x19, 0x00, 0x07, 0x02];

    assert_eq!(parse(&doubled).packet_type(), AapPacketType::StemPress);
    assert_eq!(parse(&doubled), AapPacket::StemPress(AAP_STEM_PRESS_DOUBLE));
    assert_eq!(parse(&tripled), AapPacket::StemPress(AAP_STEM_PRESS_TRIPLE));
    assert_eq!(
        aap_parse_packet(&doubled[..7]),
        Err(AapParseError::Incomplete)
    );
}

/// Captured from AirPods Pro 2 USB-C (2026-10-01): asleep at night, then a
/// false "asleep" while sitting still, then awake
#[test]
fn test_sleep_detection() {
    let night = [
        0x04, 0x00, 0x04, 0x00, 0x57, 0x00, 0x07, 0x00, 0x02, 0x01, 0x01, 0x27, 0x23, 0x00, 0x41,
    ];
    let still = [
        0x04, 0x00, 0x04, 0x00, 0x57, 0x00, 0x07, 0x00, 0x02, 0x01, 0x02, 0x5A, 0x5B, 0x0A, 0x41,
    ];
    let awake = [
        0x04, 0x00, 0x04, 0x00, 0x57, 0x00, 0x07, 0x00, 0x02, 0x02, 0x02, 0x55, 0x56, 0x02, 0x40,
    ];
    let truncated = [0x04, 0x00, 0x04, 0x00, 0x57, 0x00, 0x07, 0x00, 0x02, 0x01];

    let sleep = |pkt: &[u8]| match parse(pkt) {
        AapPacket::SleepDetection(s) => s,
        other => panic!("not sleep detection: {:?}", other),
    };

    assert_eq!(parse(&night).packet_type(), AapPacketType::SleepDetection);
    let s = sleep(&night);
    assert_eq!(s.msg_type, AAP_SLEEP_MSG_STATUS);
    assert_eq!(s.status, AAP_SLEEP_STATUS_ASLEEP);
    assert_eq!(s.confidence, 65);
    assert_eq!(s.rewind_seconds, 0);

    assert_eq!(sleep(&still).rewind_seconds, 50);
    assert_ne!(sleep(&awake).status, AAP_SLEEP_STATUS_ASLEEP);
    assert_eq!(aap_parse_packet(&truncated), Err(AapParseError::Incomplete));
}

#[test]
fn test_build_sleep_detection() {
    let threshold = [0x04, 0x00, 0x04, 0x00, 0x57, 0x00, 0x02, 0x00, 0x03, 0x41];
    assert_eq!(
        aap_build_sleep_detection_msg(AAP_SLEEP_MSG_THRESHOLD, 65),
        threshold
    );
}

#[test]
fn test_listening_modes() {
    // Transparency + ANC enabled, Off and Adaptive disabled
    let pkt = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A, 0x06, 0x00, 0x00, 0x00,
    ];
    let p = parse(&pkt);
    assert_eq!(p.packet_type(), AapPacketType::ListeningModes);
    let AapPacket::ListeningModes(m) = p else {
        unreachable!()
    };
    assert!(!m.off_enabled);
    assert!(m.anc_enabled);
    assert!(m.transparency_enabled);
    assert!(!m.adaptive_enabled);
}

#[test]
fn test_control_settings() {
    // Settings announced by AirPods Pro 2 USB-C right after the handshake
    let cases: [(u8, u8, u8); 9] = [
        (0x17, 0x00, 0x00), // DOUBLE_CLICK_INTERVAL
        (0x18, 0x00, 0x00), // CLICK_HOLD_INTERVAL
        (0x1B, 0x02, 0x00), // ONE_BUD_ANC_MODE
        (0x1F, 0x50, 0x50), // CHIME_VOLUME
        (0x23, 0x00, 0x00), // VOLUME_SWIPE_INTERVAL
        (0x24, 0x00, 0x03), // CALL_MANAGEMENT_CONFIG
        (0x25, 0x01, 0x00), // VOLUME_SWIPE_MODE
        (0x26, 0x01, 0x00), // ADAPTIVE_VOLUME_CONFIG
        (0x35, 0x01, 0x00), // SLEEP_DETECTION_CONFIG
    ];
    for (id, v0, v1) in cases {
        let pkt = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, id, v0, v1, 0x00, 0x00];
        let p = parse(&pkt);
        assert_eq!(p.packet_type(), AapPacketType::ControlSetting);
        let AapPacket::ControlSetting(s) = p else {
            unreachable!()
        };
        assert_eq!(s.id, id);
        assert_eq!(s.value[0], v0);
        assert_eq!(s.value[1], v1);
    }
}

#[test]
fn test_control_setting_short() {
    // Value bytes missing from a short packet read as zero
    let pkt = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x26, 0x02];
    let AapPacket::ControlSetting(s) = parse(&pkt) else {
        panic!("not a control setting")
    };
    assert_eq!(s.value[0], 0x02);
    assert_eq!(s.value[1], 0x00);
    assert_eq!(s.value[3], 0x00);
}

#[test]
fn test_conversation_events() {
    // Sequence captured while speaking then going quiet (level in byte 9)
    let cases = [
        (0x01, 1), // Voice detected
        (0x02, 1),
        (0x03, -1), // Intermediate steps: keep the volume as is
        (0x0B, -1),
        (0x04, -1),
        (0x08, 0), // Conversation over: restore the volume
        (0x09, 0),
    ];
    for (level, speaking) in cases {
        let pkt = [0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, level];
        let p = parse(&pkt);
        assert_eq!(p.packet_type(), AapPacketType::CaDetection);
        assert_eq!(p, AapPacket::CaDetection(level as i32));
        assert_eq!(aap_ca_speaking_from_level(level), speaking);
    }
    assert_eq!(aap_ca_speaking_from_level(0x06), 0);

    let truncated = [0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01];
    assert_eq!(aap_parse_packet(&truncated), Err(AapParseError::Incomplete));
}

// ============================================================================
// Proximity keys
// ============================================================================

#[test]
fn test_proximity_keys() {
    // Same layout as the AirPods' answer, with made-up keys
    let mut pkt = vec![0x04, 0x00, 0x04, 0x00, 0x31, 0x00, 0x02];
    pkt.extend([0x01, 0x00, 0x10, 0x00]);
    pkt.extend(0..16u8);
    pkt.extend([0x04, 0x00, 0x10, 0x00]);
    pkt.extend((0..16u8).map(|i| 0xF0 + i));

    let p = parse(&pkt);
    assert_eq!(p.packet_type(), AapPacketType::ProximityKeys);
    let AapPacket::ProximityKeys(k) = p else {
        unreachable!()
    };
    assert!(k.has_irk);
    assert!(k.has_enc);
    assert_eq!(k.irk[0], 0x00);
    assert_eq!(k.irk[15], 0x0F);
    assert_eq!(k.enc[15], 0xFF);

    // Truncated in the middle of the second key
    assert_eq!(
        aap_parse_packet(&pkt[..pkt.len() - 5]),
        Err(AapParseError::Incomplete)
    );

    let request = [0x04, 0x00, 0x04, 0x00, 0x30, 0x00, 0x05, 0x00];
    assert_eq!(AAP_PKT_REQUEST_PROXIMITY_KEYS, request);
}

// ============================================================================
// Metadata
// ============================================================================

#[test]
fn test_metadata() {
    let mut pkt = vec![
        0x04, 0x00, 0x04, 0x00, 0x1D, 0x00, 0x02, 0xDD, 0x00, 0x04, 0x00,
    ];
    pkt.extend_from_slice(b"CrazyMole\0A3047\0Apple Inc.\0XXXXXXXXXX\0");

    let p = parse(&pkt);
    assert_eq!(p.packet_type(), AapPacketType::Metadata);
    let AapPacket::Metadata(m) = p else {
        unreachable!()
    };
    assert_eq!(m.device_name, "CrazyMole");
    assert_eq!(m.model_number, "A3047");
    assert_eq!(m.manufacturer, "Apple Inc.");
}

// ============================================================================
// Non-AAP and unhandled packets
// ============================================================================

/// Audio source (made-up addresses): address least significant byte first
#[test]
fn test_audio_source() {
    let media = [
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x02,
    ];
    let none = [
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let bad_type = [
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x07,
    ];

    let p = parse(&media);
    assert_eq!(p.packet_type(), AapPacketType::AudioSource);
    let AapPacket::AudioSource(s) = p else {
        unreachable!()
    };
    assert_eq!(s.source_type, AapAudioSourceType::Media);
    assert_eq!(s.address, "00:11:22:33:44:55");

    let AapPacket::AudioSource(s) = parse(&none) else {
        unreachable!()
    };
    assert_eq!(s.source_type, AapAudioSourceType::None);
    assert_eq!(s.address, "");

    assert_eq!(aap_parse_packet(&bad_type), Err(AapParseError::Malformed));
    assert_eq!(
        aap_parse_packet(&media[..10]),
        Err(AapParseError::Incomplete)
    );
}

/// What a Mac sends on connection (seen in its logs, the time apart)
#[test]
fn test_smart_routing() {
    let expected_score = [
        0x04, 0x00, 0x04, 0x00, 0x44, 0x00, 0x04, 0x00, 0x02, 0x00, 0x03, 0x07,
    ];
    let expected_state = [
        0x04, 0x00, 0x04, 0x00, 0x44, 0x00, 0x0E, 0x00, 0x03, 0x00, 0x00, 0x01, 0x00, 0x00, 0x23,
        0xB1, 0xC6, 0x6A, 0x00, 0x00, 0x00, 0x00,
    ];
    assert_eq!(aap_build_smart_routing_score(0x07), expected_score);
    assert_eq!(
        aap_build_smart_routing_state(0x00, 0x6AC6B123),
        expected_state
    );
}

/// The device playing first; addresses sent reversed (made-up ones)
#[test]
fn test_priority_list() {
    let addresses = ["11:22:33:44:55:66", "aa:bb:cc:dd:ee:01"];
    let expected = [
        0x04, 0x00, 0x04, 0x00, 0x14, 0x00, 0x02, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x01, 0xEE,
        0xDD, 0xCC, 0xBB, 0xAA,
    ];
    let packet = aap_build_priority_list(&addresses).expect("valid list");
    assert_eq!(packet, expected);
    assert!(packet.len() <= AAP_PRIORITY_LIST_MAX_SIZE);

    assert_eq!(
        aap_build_priority_list(&["11:22:33:44:55", "11:22:33:44:55:66"]),
        None
    );
    assert_eq!(aap_build_priority_list(&["11:22:33:44:55:66x"]), None);
    assert_eq!(
        aap_build_priority_list(&[addresses[0], addresses[1], addresses[0]]),
        None
    );
}

#[test]
fn test_unhandled_packets() {
    // Handshake acknowledgement uses a different header
    let handshake_ack = [
        0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];
    // SET_FEATURES acknowledgement (0x2B) is not parsed
    let features_ack = [0x04, 0x00, 0x04, 0x00, 0x2B, 0x00, 0x01, 0x22, 0x00];

    assert_eq!(
        aap_parse_packet(&handshake_ack),
        Err(AapParseError::InvalidHeader)
    );
    assert_eq!(
        aap_parse_packet(&features_ack),
        Err(AapParseError::UnknownOpcode)
    );
    assert_eq!(
        aap_parse_packet(&features_ack[..3]),
        Err(AapParseError::InvalidHeader)
    );
}

// ============================================================================
// Command builders
// ============================================================================

#[test]
fn test_build_commands() {
    let anc = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00,
    ];
    let modes = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1A, 0x06, 0x00, 0x00, 0x00,
    ];

    assert_eq!(aap_build_noise_control_cmd(NoiseControlMode::Anc), anc);
    assert_eq!(
        aap_build_listening_modes_cmd(AAP_LISTENING_MODE_ANC | AAP_LISTENING_MODE_TRANSPARENCY),
        modes
    );

    let buf = aap_build_adaptive_level_cmd(50);
    assert_eq!(buf[6], AAP_CTRL_ADAPTIVE_LEVEL);
    assert_eq!(buf[7], 50);

    // Out-of-range levels are clamped
    assert_eq!(aap_build_adaptive_level_cmd(150)[7], 100);
    assert_eq!(aap_build_adaptive_level_cmd(-5)[7], 0);
}

#[test]
fn test_build_control_cmd() {
    let pv_off = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x26, 0x02, 0x00, 0x00, 0x00,
    ];
    let calls = [
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x24, 0x00, 0x03, 0x00, 0x00,
    ];

    assert_eq!(aap_build_control_cmd(0x26, &[0x02]), pv_off);
    assert_eq!(aap_build_control_cmd(0x24, &[0x00, 0x03]), calls);
}

// ============================================================================
// Model detection
// ============================================================================

#[test]
fn test_model_from_number() {
    assert_eq!(AirPodsModel::from_number("A3047"), AirPodsModel::Pro2Usbc);
    assert_eq!(AirPodsModel::from_number("A3048"), AirPodsModel::Pro2Usbc);
    assert_eq!(AirPodsModel::from_number("A3531"), AirPodsModel::AirPods5);
    assert_eq!(
        AirPodsModel::from_number("A3439"),
        AirPodsModel::AirPods5WirelessCharging
    );
    assert_eq!(AirPodsModel::from_number("A3454"), AirPodsModel::Max2);
    assert_eq!(AirPodsModel::from_number("A9999"), AirPodsModel::Unknown);
    assert_eq!(AirPodsModel::from_number(""), AirPodsModel::Unknown);

    assert!(AirPodsModel::Max2.is_headphones());
    assert!(!AirPodsModel::AirPods5.is_headphones());
    assert!(AirPodsModel::AirPods5.supports_adaptive());
    assert!(AirPodsModel::AirPods5WirelessCharging.supports_adaptive());
    assert!(AirPodsModel::AirPods5WirelessCharging.supports_anc());
    assert!(!AirPodsModel::Max2.supports_adaptive());
    assert!(!AirPodsModel::AirPods4.supports_anc());
}

/// The proximity keys never reach the debug logs, other packets do
#[test]
fn test_debug_hides_keys() {
    log_capture::init();
    // IRK (type 1) then ENC (type 4), 16 bytes each: only types and sizes shown
    let mut keys = [0u8; 7 + 2 * 20];
    keys[..7].copy_from_slice(&[0x04, 0x00, 0x04, 0x00, 0x31, 0x00, 0x02]);
    keys[7] = 0x01;
    keys[9] = 16;
    keys[11..27].fill(0xAB);
    keys[27] = 0x04;
    keys[29] = 16;
    keys[31..47].fill(0xCD);
    let other = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02];

    aap_debug_print_packet("RX", &keys);
    aap_debug_print_packet("TX", &other);
    assert_eq!(
        log_capture::take_level(Level::Debug),
        vec![
            "RX: proximity keys, not shown: 0x01(16) 0x04(16)".to_string(),
            "TX: 04 00 04 00 09 00 0D 02 ".to_string(),
        ]
    );
}
