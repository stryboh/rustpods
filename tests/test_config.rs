//! Port of daemon/tests/test_config.c: configuration tests, each in its own
//! temporary configuration directory (C: G_TEST_OPTION_ISOLATE_DIRS; here a
//! tempdir set with `config::set_config_dir_override` for the test's thread).

#[path = "support/log_capture.rs"]
mod log_capture;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use log::Level;
use rustpods::config::*;

const ADDRESS: &str = "00:11:22:33:44:55";
const OTHER_ADDRESS: &str = "66:77:88:99:AA:BB";

/// An isolated config directory for this test's thread, removed at the end
struct Isolated(tempfile::TempDir);

impl Isolated {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        set_config_dir_override(Some(dir.path().to_path_buf()));
        log_capture::init();
        Isolated(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.path().join("earport").join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).expect("config file readable")
    }

    fn write(&self, name: &str, contents: &str) {
        let dir = self.0.path().join("earport");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), contents).unwrap();
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        set_config_dir_override(None);
    }
}

// ============================================================================
// Daemon settings
// ============================================================================

#[test]
fn test_defaults() {
    let dir = Isolated::new();
    let config = config_load();
    assert_eq!(config.ear_pause_mode, 1);
    assert!(!config.auto_connect);
    assert!(!config.hd_mic);
    assert!(config.apple_handoff);
    assert!(config.stem_track_controls);
    assert!(!config.research_log);

    // Written on first start, without the hidden option
    let contents = dir.read("daemon.conf");
    assert!(contents.contains("auto_connect=false"));
    assert!(contents.contains("apple_handoff=true"));
    assert!(!contents.contains("research_log"));
}

#[test]
fn test_save_load() {
    let _dir = Isolated::new();
    // C zero-initializes the other fields
    let config = EarPortConfig {
        ear_pause_mode: 2,
        auto_connect: true,
        hd_mic: true,
        apple_handoff: false,
        stem_track_controls: false,
        stem_mutes_mic: true,
        research_log: false,
    };
    assert!(config_save(&config));
    let loaded = config_load();
    assert_eq!(loaded.ear_pause_mode, 2);
    assert!(loaded.auto_connect);
    assert!(loaded.hd_mic);
    assert_eq!(loaded, config);
}

/// Set by hand, it must survive the preferences saving the file
#[test]
fn test_research_log_kept() {
    let dir = Isolated::new();
    dir.write(
        "daemon.conf",
        "[Settings]\near_pause_mode=1\nresearch_log=true\n",
    );
    let mut config = config_load();
    assert!(config.research_log);

    config.auto_connect = true;
    assert!(config_save(&config));
    assert!(dir.read("daemon.conf").contains("research_log=true"));
}

// ============================================================================
// Device profiles
// ============================================================================

#[test]
fn test_profile() {
    let dir = Isolated::new();
    let mut loaded = DeviceProfile::default();

    // Unknown device: defaults, nothing to send back
    assert!(!config_load_device_profile(ADDRESS, &mut loaded));
    assert!(!loaded.has_saved_settings);
    assert!(loaded.listening_modes.anc_enabled);

    let mut profile = config_get_default_profile();
    profile.display_name = "Mes AirPods".into();
    profile.listening_modes.off_enabled = true;
    profile.conversational_awareness = true;
    profile.adaptive_noise_level = 30;
    profile.listening_modes_set = true;
    assert!(config_save_device_profile(ADDRESS, &profile));

    assert!(config_load_device_profile(ADDRESS, &mut loaded));
    assert!(loaded.has_saved_settings);
    assert_eq!(loaded.display_name, "Mes AirPods");
    assert!(loaded.listening_modes.off_enabled);
    assert!(loaded.conversational_awareness);
    assert_eq!(loaded.adaptive_noise_level, 30);
    assert!(loaded.listening_modes_set);
    assert!(!loaded.ca_off_for_mic);

    // Turned off by the HD microphone: kept until turned back on, then gone
    // from the file
    loaded.ca_off_for_mic = true;
    assert!(config_save_device_profile(ADDRESS, &loaded));
    assert!(config_load_device_profile(ADDRESS, &mut loaded));
    assert!(loaded.ca_off_for_mic);
    loaded.ca_off_for_mic = false;
    assert!(config_save_device_profile(ADDRESS, &loaded));
    assert!(!dir.read("devices.conf").contains("ca_off_for_mic"));

    // Other AirPods keep their own profile
    assert!(!config_load_device_profile(OTHER_ADDRESS, &mut loaded));
    assert!(!config_load_device_profile("", &mut loaded));
}

#[test]
fn test_profile_level_clamped() {
    let dir = Isolated::new();
    dir.write(
        "devices.conf",
        "[00_11_22_33_44_55]\nadaptive_noise_level=250\nhas_saved_settings=true\n",
    );
    let mut loaded = DeviceProfile::default();
    assert!(config_load_device_profile(ADDRESS, &mut loaded));
    assert_eq!(loaded.adaptive_noise_level, 100);
}

/// The learned discharge rate must not make the profile look saved: saved
/// settings are pushed to the AirPods on every connection
#[test]
fn test_drain_rate() {
    let _dir = Isolated::new();
    let mut profile = DeviceProfile::default();

    assert_eq!(config_load_drain_rate(ADDRESS), 0.0);
    assert!(config_save_drain_rate(ADDRESS, 19.8));
    assert!((config_load_drain_rate(ADDRESS) - 19.8).abs() < 1e-9);

    config_load_device_profile(ADDRESS, &mut profile);
    assert!(!profile.has_saved_settings);

    // And saving the profile keeps the rate
    let profile = config_get_default_profile();
    assert!(config_save_device_profile(ADDRESS, &profile));
    assert!((config_load_drain_rate(ADDRESS) - 19.8).abs() < 1e-9);
}

// ============================================================================
// Proximity keys
// ============================================================================

#[test]
fn test_irk() {
    let dir = Isolated::new();
    let irk: [u8; 16] = std::array::from_fn(|i| (i * 17) as u8);
    let other: [u8; 16] = std::array::from_fn(|i| (255 - i) as u8);

    assert_eq!(config_load_proximity_irk(), None);

    assert!(config_save_proximity_irk(ADDRESS, &irk));
    assert_eq!(
        config_load_proximity_irk(),
        Some((ADDRESS.to_string(), irk))
    );

    // The battery key lives next to it
    let enc = [0x5Au8; 16];
    assert_eq!(config_load_proximity_enc(ADDRESS), None);
    assert!(config_save_proximity_enc(ADDRESS, &enc));
    assert_eq!(config_load_proximity_enc(ADDRESS), Some(enc));
    assert_eq!(
        config_load_proximity_irk(),
        Some((ADDRESS.to_string(), irk))
    );

    // Keys are secrets: readable by the user only, in a private directory
    let path = dir.file("keys.conf");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // The AirPods used last are the ones to recognize
    assert!(config_save_proximity_irk(OTHER_ADDRESS, &other));
    assert_eq!(
        config_load_proximity_irk(),
        Some((OTHER_ADDRESS.to_string(), other))
    );
}

#[test]
fn test_irk_corrupt() {
    let dir = Isolated::new();
    dir.write(
        "keys.conf",
        "[General]\nlast_device=00:11:22:33:44:55\n[00_11_22_33_44_55]\nirk=00112233zz\n",
    );
    assert_eq!(config_load_proximity_irk(), None);
}

/// A settings file with a typo is not replaced by the defaults
#[test]
fn test_broken_config_kept() {
    let dir = Isolated::new();
    let broken = "[Settings]\nauto_connect=true\noops\n";
    dir.write("daemon.conf", broken);

    let config = config_load();
    let warnings = log_capture::take_level(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("Failed to load config file"),
        "{warnings:?}"
    );

    assert!(!config.auto_connect);
    assert_eq!(dir.read("daemon.conf"), broken);
}

/// A file with a typo is never written back with one key: all the others
/// would be lost
#[test]
fn test_broken_files_kept() {
    let dir = Isolated::new();
    let broken = "[00_11_22_33_44_55]\ndrain_rate=5\noops\n";
    dir.write("devices.conf", broken);
    dir.write("keys.conf", broken);
    let profile = config_get_default_profile();
    let key = [0u8; 16];

    assert!(!config_save_drain_rate(ADDRESS, 3.0));
    assert!(!config_save_device_profile(ADDRESS, &profile));
    assert!(!config_save_proximity_irk(ADDRESS, &key));

    let warnings = log_capture::take_level(Level::Warn);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(
        warnings.iter().all(|w| w.starts_with("Not writing ")),
        "{warnings:?}"
    );

    assert_eq!(dir.read("devices.conf"), broken);
    assert_eq!(dir.read("keys.conf"), broken);
}
