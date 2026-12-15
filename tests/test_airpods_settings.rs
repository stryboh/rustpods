//! Port of daemon/tests/test_airpods_settings.c: AirPods settings table and
//! state storage tests.

use rustpods::airpods_settings::*;
use rustpods::airpods_state::AirPodsState;

// ============================================================================
// Settings table
// ============================================================================

#[test]
fn test_lookup() {
    let def = airpods_setting_by_key("OneBudANC").expect("OneBudANC");
    assert_eq!(def.id, 0x1B);
    assert!(std::ptr::eq(airpods_setting_by_id(0x1B).unwrap(), def));

    for key in [
        "PersonalizedVolume",
        "SleepDetection",
        "PressSpeed",
        "PressHoldDuration",
        "VolumeSwipe",
        "VolumeSwipeSpeed",
    ] {
        assert!(airpods_setting_by_key(key).is_some(), "{key}");
    }

    // Features with a dedicated D-Bus API are not generic settings
    assert!(airpods_setting_by_id(0x0D).is_none());
    assert!(airpods_setting_by_id(0x28).is_none());
    assert!(airpods_setting_by_key("NoSuchSetting").is_none());
    // C also checks a NULL key; the closest Rust case is an empty one
    assert!(airpods_setting_by_key("").is_none());

    // Table access by index, as the D-Bus Settings property iterates it
    assert_eq!(airpods_setting_at(0).map(|d| d.key), Some("OneBudANC"));
    assert!(airpods_setting_at(AIRPODS_SETTING_COUNT).is_none());
    assert_eq!(airpods_setting_index(def), Some(0));
}

#[test]
fn test_bool_encoding() {
    let def = airpods_setting_by_key("VolumeSwipe").unwrap();
    assert_eq!(def.kind, AirPodsSettingKind::Bool);

    // Same convention as conversational awareness: 01 = on, 02 = off
    assert_eq!(def.encode(1), Some(0x01));
    assert_eq!(def.encode(0), Some(0x02));
    assert_eq!(def.encode(2), None);

    assert_eq!(def.decode(0x01), 1);
    assert_eq!(def.decode(0x02), 0);
    assert_eq!(def.decode(0x00), -1);
}

#[test]
fn test_choice_encoding() {
    // Press speed: 0 = default, 1 = slower, 2 = slowest
    let def = airpods_setting_by_key("PressSpeed").unwrap();
    assert_eq!(def.kind, AirPodsSettingKind::Choice);

    assert_eq!(def.encode(2), Some(0x02));
    assert_eq!(def.encode(3), None);
    assert_eq!(def.encode(-1), None);

    assert_eq!(def.decode(0x00), 0);
    assert_eq!(def.decode(0x07), -1);
}

// ============================================================================
// State storage
// ============================================================================

#[test]
fn test_state_settings() {
    let mut state = AirPodsState::new();

    // Nothing announced yet
    assert_eq!(state.get_setting(0x26), None);

    assert!(state.set_setting(0x26, 0x01));
    assert_eq!(state.get_setting(0x26), Some(0x01));

    // Same value again: no change to report
    assert!(!state.set_setting(0x26, 0x01));
    assert!(state.set_setting(0x26, 0x02));

    // Unknown IDs are ignored
    assert!(!state.set_setting(0x3E, 0x02));
    assert_eq!(state.get_setting(0x3E), None);

    // A disconnect forgets what the AirPods announced
    state.reset();
    assert_eq!(state.get_setting(0x26), None);

    state.cleanup();
}
