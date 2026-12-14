//! Port of daemon/tests/test_device.c: replay of a session with AirPods Pro
//! 2 USB-C (2026-09-30): the packets the parser handles, in the order they
//! arrived, applied to the state as the daemon does. Addresses, keys and
//! serial number are left out.

use std::cell::RefCell;
use std::rc::Rc;

use rustpods::aap_protocol::aap_parse_packet;
use rustpods::airpods_state::{AirPodsModel, AirPodsState, NoiseControlMode};
use rustpods::ble_proximity::{
    ProximityBattery, ProximityInfo, PROXIMITY_CONN_CALL, PROXIMITY_CONN_MUSIC,
};
use rustpods::config::{
    config_load_device_profile, config_save_device_profile, set_config_dir_override, DeviceProfile,
};
use rustpods::dbus_service::DbusService;
use rustpods::device::Device;

struct Fixture {
    state: Rc<RefCell<AirPodsState>>,
    device: Device,
    /// The device profile and learned discharge rate go to a temporary
    /// configuration directory (C G_TEST_OPTION_ISOLATE_DIRS)
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        set_config_dir_override(Some(dir.path().to_path_buf()));
        let state = Rc::new(RefCell::new(AirPodsState::new()));
        // Not on a bus: signals go nowhere
        let dbus = DbusService::new(state.clone()).unwrap();
        let device = Device::new(state.clone(), dbus, None);
        Fixture {
            state,
            device,
            _dir: dir,
        }
    }

    fn replay(&mut self, data: &[u8]) {
        let packet = aap_parse_packet(data).expect("packet parses");
        self.device.handle_packet(&packet);
    }

    fn replay_metadata(&mut self) {
        let mut pkt = vec![
            0x04, 0x00, 0x04, 0x00, 0x1D, 0x00, 0x02, 0xDD, 0x00, 0x04, 0x00,
        ];
        // C sizeof(strings) includes the final NUL
        pkt.extend_from_slice(b"AirPods Pro\0A3048\0Apple Inc.\0SERIAL0000\0");
        self.replay(&pkt);
    }

    /// What the AirPods send right after the handshake
    fn replay_connection(&mut self) {
        self.device
            .session_started("00:11:22:33:44:55", "AirPods Pro");

        self.replay_metadata();
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00,
        ]); // ANC
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x17, 0x00, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x25, 0x01, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x23, 0x00, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x28, 0x01, 0x00, 0x00, 0x00,
        ]); // CA on
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x26, 0x01, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1B, 0x02, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x35, 0x01, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x2E, 0x32, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00,
        ]);
        self.replay(&[
            0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 0x53, 0x02, 0x01, 0x02, 0x01,
            0x53, 0x02, 0x01, 0x08, 0x01, 0x00, 0x04, 0x01,
        ]);
        self.replay(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x00]); // Both in
    }

    fn s(&self) -> std::cell::Ref<'_, AirPodsState> {
        self.state.borrow()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        set_config_dir_override(None);
    }
}

#[test]
fn connection() {
    let mut f = Fixture::new();
    f.replay_connection();

    let s = f.s();
    assert!(s.connected);
    assert_eq!(s.device_address.as_deref(), Some("00:11:22:33:44:55"));
    assert_eq!(s.model, AirPodsModel::Pro2Usbc);
    assert_eq!(s.noise_control_mode, NoiseControlMode::Anc);
    assert!(s.conversational_awareness);
    assert_eq!(s.adaptive_noise_level, 50);

    assert_eq!(s.battery.left.level, 83);
    assert_eq!(s.battery.right.level, 83);
    assert!(s.ear_detection.left_in_ear);
    assert!(s.ear_detection.right_in_ear);

    // Settings announced on connection, booleans 1 = on, 2 = off
    assert_eq!(s.get_setting(0x1B), Some(0x02));
    assert_eq!(s.get_setting(0x35), Some(0x01));
    assert_eq!(s.get_setting(0x23), Some(0x00));
}

#[test]
fn battery_update() {
    let mut f = Fixture::new();
    f.replay_connection();
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x04, 0x01, 0x53, 0x02, 0x01, 0x02, 0x01, 0x52,
        0x02, 0x01, 0x08, 0x01, 0x00, 0x04, 0x01,
    ]);

    assert_eq!(f.s().battery.left.level, 83);
    assert_eq!(f.s().battery.right.level, 82);
}

#[test]
fn ear_removal() {
    let mut f = Fixture::new();
    f.replay_connection();
    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x01, 0x00]); // Primary out
    {
        let s = f.s();
        assert_eq!(
            s.ear_detection.left_in_ear as i32 + s.ear_detection.right_in_ear as i32,
            1
        );
    }

    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x00, 0x00]);
    assert!(f.s().ear_detection.left_in_ear);
    assert!(f.s().ear_detection.right_in_ear);
}

/// Ear detection reports the primary and the secondary pod; which side is
/// primary comes from the battery reports (listed first) and changes
#[test]
fn ear_sides() {
    let mut f = Fixture::new();
    f.replay_connection();
    // Right pod primary
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x02, 0x02, 0x01, 0x50, 0x02, 0x01, 0x04, 0x01, 0x50,
        0x02, 0x01,
    ]);
    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0x01, 0x00]); // Primary out
    assert!(!f.s().ear_detection.right_in_ear);
    assert!(f.s().ear_detection.left_in_ear);

    // The left one becomes primary: the same report now means the left
    // pod is out
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x02, 0x04, 0x01, 0x50, 0x02, 0x01, 0x02, 0x01, 0x50,
        0x02, 0x01,
    ]);
    assert!(!f.s().ear_detection.left_in_ear);
    assert!(f.s().ear_detection.right_in_ear);
}

#[test]
fn conversation() {
    let mut f = Fixture::new();
    f.replay_connection();
    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x01]);
    assert!(f.device.ca_speaking);

    // Intermediate levels keep the volume as is
    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x03]);
    assert!(f.device.ca_speaking);

    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x08]);
    assert!(!f.device.ca_speaking);
}

#[test]
fn disconnection() {
    let mut f = Fixture::new();
    f.replay_connection();
    f.replay(&[0x04, 0x00, 0x04, 0x00, 0x4B, 0x00, 0x02, 0x00, 0x01, 0x01]);

    f.device.session_ended();

    let s = f.s();
    assert!(!s.connected);
    // Clients get the volume back even if the conversation never ended
    assert!(!f.device.ca_speaking);
    // Settings of the next AirPods are not known yet
    assert_eq!(s.get_setting(0x1B), None);
    assert!(s.listening_modes.anc_enabled);
    assert!(!s.listening_modes.adaptive_enabled);
}

/// Which device the AirPods play from, as they report it once they take
/// this computer for an Apple device (made-up addresses, sent least
/// significant byte first)
#[test]
fn audio_source() {
    let mut f = Fixture::new();
    f.replay_connection();
    f.state.borrow_mut().host_address = "00:11:22:33:44:55".to_owned();

    // This computer plays
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x02,
    ]);
    assert_eq!(f.s().audio_source, Some("computer"));

    // Nothing, then another device
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    assert_eq!(f.s().audio_source, Some("none"));
    f.replay(&[
        0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x02,
    ]);
    assert_eq!(f.s().audio_source, Some("other"));

    // Unknown again once disconnected
    f.device.session_ended();
    assert_eq!(f.s().audio_source, None);
}

/// AirPods seen nearby: the model's name until BlueZ gives theirs, the one
/// given in the preferences when there is one
#[test]
fn nearby() {
    let mut f = Fixture::new();
    let address = "00:11:22:33:44:55";
    let mut info = ProximityInfo {
        model: AirPodsModel::Pro2Usbc as u16,
        connection_state: PROXIMITY_CONN_MUSIC,
        ..Default::default()
    };
    let battery = ProximityBattery {
        left: 80,
        right: 70,
        case_level: 50,
        ..Default::default()
    };

    assert!(f
        .device
        .nearby_battery(Some(address), Some(&battery), Some(&info)));
    {
        let s = f.s();
        assert!(s.nearby_valid);
        assert_eq!(s.nearby_name.as_deref(), Some("AirPods Pro 2 (USB-C)"));
        assert_eq!(s.nearby_host, Some("music"));
        assert_eq!(s.nearby_right, 70);
    }

    // Still there: the name, maybe from BlueZ by now, stays
    f.state.borrow_mut().nearby_name = Some("Kitchen".to_owned());
    info.connection_state = PROXIMITY_CONN_CALL;
    assert!(!f
        .device
        .nearby_battery(Some(address), Some(&battery), Some(&info)));
    assert_eq!(f.s().nearby_name.as_deref(), Some("Kitchen"));
    assert_eq!(f.s().nearby_host, Some("call"));

    assert!(!f.device.nearby_battery(Some(address), None, None));
    assert!(!f.s().nearby_valid);

    // Back, renamed in the preferences meanwhile
    let mut profile = DeviceProfile::default();
    config_load_device_profile(address, &mut profile);
    profile.display_name = "Desk".to_owned();
    config_save_device_profile(address, &profile);
    assert!(!f
        .device
        .nearby_battery(Some(address), Some(&battery), Some(&info)));
    assert_eq!(f.s().nearby_name.as_deref(), Some("Desk"));

    // Address not known yet: nothing to ask BlueZ
    f.device.nearby_battery(Some(address), None, None);
    assert!(!f.device.nearby_battery(None, Some(&battery), Some(&info)));
    assert_eq!(f.s().nearby_name.as_deref(), Some("AirPods"));
}

#[test]
fn case_battery() {
    let mut f = Fixture::new();

    f.device.case_battery(40, true);
    assert_eq!(f.s().case_advert_level, 40);
    assert!(f.s().case_advert_charging);
    f.device.case_battery(-1, false);
    assert_eq!(f.s().case_advert_level, -1);
    assert!(!f.s().case_advert_charging);
}

/// GNOME shows the lowest pod
#[test]
fn battery_level() {
    let mut f = Fixture::new();

    assert_eq!(f.device.battery_level(), -1);
    f.replay_connection();
    assert_eq!(f.device.battery_level(), 83);

    f.state.borrow_mut().battery.right.level = 82;
    assert_eq!(f.device.battery_level(), 82);
    f.state.borrow_mut().battery.left.level = -1;
    assert_eq!(f.device.battery_level(), 82);
    f.state.borrow_mut().battery.left.level = 60;
    f.state.borrow_mut().battery.right.level = -1;
    assert_eq!(f.device.battery_level(), 60);

    // Headphones: one battery, reported as the left one
    f.state.borrow_mut().model = AirPodsModel::Max;
    f.state.borrow_mut().battery.right.level = 10;
    assert_eq!(f.device.battery_level(), 60);

    f.device.session_ended();
    assert_eq!(f.device.battery_level(), -1);
}
