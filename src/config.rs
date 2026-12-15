//! Port of daemon/src/config.{c,h}: configuration file management.
//!
//! Files in `$XDG_CONFIG_HOME/earport/` (same as C):
//! - `daemon.conf`: daemon settings ([`EarPortConfig`])
//! - `devices.conf`: per-device profiles ([`DeviceProfile`]) and learned drain rates
//! - `keys.conf` (mode 0600, directory 0700): the AirPods' proximity keys
//!
//! The directory is `glib::user_config_dir()/earport`, like C's
//! `g_get_user_config_dir()`; tests redirect it per thread with
//! [`set_config_dir_override`].

use std::cell::RefCell;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use glib::{KeyFile, KeyFileFlags};
use log::{info, warn};

use crate::airpods_state::{
    ListeningModesConfig, AIRPODS_DEFAULT_ADAPTIVE_LEVEL, AIRPODS_DEFAULT_LISTENING_MODES,
};

const CONFIG_DIR_NAME: &str = "earport";
const CONFIG_FILE_NAME: &str = "daemon.conf";
const CONFIG_GROUP: &str = "Settings";
const DEVICES_FILE_NAME: &str = "devices.conf";
const KEYS_FILE_NAME: &str = "keys.conf";
const KEYS_GENERAL_GROUP: &str = "General";

/// Size of a proximity key (IRK or encryption key)
pub const PROXIMITY_KEY_SIZE: usize = 16;

/// Maximum display name length in bytes (C `char display_name[64]`)
const DISPLAY_NAME_MAX: usize = 63;

thread_local! {
    static DIR_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Test hook: use `dir` as the user config directory (the `earport`
/// subdirectory is added) for the calling thread; `None` goes back to
/// `glib::user_config_dir()`. Stands in for C's G_TEST_OPTION_ISOLATE_DIRS.
pub fn set_config_dir_override(dir: Option<PathBuf>) {
    DIR_OVERRIDE.with(|d| *d.borrow_mut() = dir);
}

/// `$XDG_CONFIG_HOME/earport` (or the override)
pub fn config_dir() -> PathBuf {
    let base = DIR_OVERRIDE
        .with(|d| d.borrow().clone())
        .unwrap_or_else(glib::user_config_dir);
    base.join(CONFIG_DIR_NAME)
}

fn config_path() -> PathBuf {
    config_dir().join(CONFIG_FILE_NAME)
}

fn devices_config_path() -> PathBuf {
    config_dir().join(DEVICES_FILE_NAME)
}

fn keys_path() -> PathBuf {
    config_dir().join(KEYS_FILE_NAME)
}

fn ensure_config_dir() -> bool {
    let dir = config_dir();
    // It holds the AirPods' keys: for this user only, also when created
    // earlier with wider permissions
    match DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        Ok(()) => {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            true
        }
        Err(e) => {
            warn!("Failed to create config directory: {}", e);
            false
        }
    }
}

fn is_noent(error: &glib::Error) -> bool {
    error.matches(glib::FileError::Noent)
}

fn get_bool(kf: &KeyFile, group: &str, key: &str) -> Option<bool> {
    // C: g_key_file_get_boolean on a bad value returns FALSE
    kf.has_key(group, key)
        .unwrap_or(false)
        .then(|| kf.boolean(group, key).unwrap_or(false))
}

fn get_int(kf: &KeyFile, group: &str, key: &str) -> Option<i32> {
    kf.has_key(group, key)
        .unwrap_or(false)
        .then(|| kf.integer(group, key).unwrap_or(0))
}

/// Convert MAC address to group name (replace : with _)
fn address_to_group(address: &str) -> String {
    address.replace(':', "_")
}

/// Loads a file to change some keys in it: false when it exists but does not
/// load (a typo), as writing it back would lose all its other keys
fn load_for_update(kf: &KeyFile, path: &Path, flags: KeyFileFlags) -> bool {
    match kf.load_from_file(path, flags) {
        Ok(()) => true,
        Err(e) => {
            let missing = is_noent(&e);
            if !missing {
                warn!(
                    "Not writing {}, it does not load: {}",
                    path.display(),
                    e.message()
                );
            }
            missing
        }
    }
}

// ============================================================================
// Daemon settings
// ============================================================================

/// Daemon settings (`daemon.conf`). `Default` = C `config_get_defaults`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EarPortConfig {
    /// 0=disabled, 1=one_out, 2=both_out
    pub ear_pause_mode: i32,
    /// Connect when the AirPods are put in or playback starts
    pub auto_connect: bool,
    /// Present this computer as an Apple device to the AirPods
    pub apple_handoff: bool,
    /// PipeWire source for the AirPods' HD microphone
    pub hd_mic: bool,
    /// Double/triple press: next/previous track
    pub stem_track_controls: bool,
    /// Single press mutes the microphone while an application records
    /// (hidden, set by hand). Off: a single press is always play/pause.
    pub stem_mutes_mic: bool,
    /// Log unknown packets (hidden, set by hand)
    pub research_log: bool,
}

impl Default for EarPortConfig {
    fn default() -> Self {
        config_get_defaults()
    }
}

/// Default configuration values
pub fn config_get_defaults() -> EarPortConfig {
    EarPortConfig {
        ear_pause_mode: 1, // EAR_PAUSE_ONE_OUT
        auto_connect: false,
        // On: without it the AirPods drop this computer when the iPhone
        // connects, instead of keeping both
        apple_handoff: true,
        hd_mic: false,
        stem_track_controls: true,
        stem_mutes_mic: false,
        research_log: false,
    }
}

/// Load the configuration (defaults for what is missing). A missing file is
/// created with the defaults; one that does not load is left alone.
pub fn config_load() -> EarPortConfig {
    let mut config = config_get_defaults();
    let path = config_path();
    let kf = KeyFile::new();

    if let Err(e) = kf.load_from_file(&path, KeyFileFlags::NONE) {
        // Only a missing file is replaced: one with a typo keeps the
        // user's settings for them to fix
        if is_noent(&e) {
            config_save(&config);
        } else {
            warn!(
                "Failed to load config file, using defaults: {}",
                e.message()
            );
        }
        return config;
    }

    if let Some(mode) = get_int(&kf, CONFIG_GROUP, "ear_pause_mode") {
        // Validate range
        config.ear_pause_mode = if (0..=2).contains(&mode) { mode } else { 1 };
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "auto_connect") {
        config.auto_connect = v;
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "apple_handoff") {
        config.apple_handoff = v;
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "hd_mic") {
        config.hd_mic = v;
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "stem_track_controls") {
        config.stem_track_controls = v;
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "stem_mutes_mic") {
        config.stem_mutes_mic = v;
    }
    if let Some(v) = get_bool(&kf, CONFIG_GROUP, "research_log") {
        config.research_log = v;
    }

    info!(
        "Config loaded: ear_pause_mode={} auto_connect={} apple_handoff={} hd_mic={}",
        config.ear_pause_mode,
        config.auto_connect as i32,
        config.apple_handoff as i32,
        config.hd_mic as i32
    );
    config
}

/// Save the configuration
pub fn config_save(config: &EarPortConfig) -> bool {
    if !ensure_config_dir() {
        return false;
    }
    let kf = KeyFile::new();
    kf.set_integer(CONFIG_GROUP, "ear_pause_mode", config.ear_pause_mode);
    kf.set_boolean(CONFIG_GROUP, "auto_connect", config.auto_connect);
    kf.set_boolean(CONFIG_GROUP, "apple_handoff", config.apple_handoff);
    kf.set_boolean(CONFIG_GROUP, "hd_mic", config.hd_mic);
    kf.set_boolean(
        CONFIG_GROUP,
        "stem_track_controls",
        config.stem_track_controls,
    );
    // Hidden options: only kept when set
    if config.stem_mutes_mic {
        kf.set_boolean(CONFIG_GROUP, "stem_mutes_mic", true);
    }
    if config.research_log {
        kf.set_boolean(CONFIG_GROUP, "research_log", true);
    }
    let _ = kf.set_comment(
        Some(CONFIG_GROUP),
        None,
        "EarPort daemon configuration\n\
         ear_pause_mode: 0=disabled, 1=pause when one removed, 2=pause when both removed\n\
         auto_connect: connect when the AirPods are put in or playback starts\n\
         apple_handoff: present this computer as an Apple device, so that the\n  \
         AirPods switch between it and your Apple devices\n\
         hd_mic: an \"AirPods (HD microphone)\" input, without leaving A2DP\n\
         stem_track_controls: double press for the next track, triple press\n  \
         for the previous one",
    );

    if let Err(e) = kf.save_to_file(config_path()) {
        warn!("Failed to save config file: {}", e.message());
        return false;
    }
    info!("Config saved: ear_pause_mode={}", config.ear_pause_mode);
    true
}

// ============================================================================
// Complete device profile management
// ============================================================================

/// Complete device profile (per-device settings). `Default` = C
/// `config_get_default_profile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProfile {
    /// Custom display name (empty = use model), at most 63 bytes
    pub display_name: String,
    pub listening_modes: ListeningModesConfig,
    /// CA enabled
    pub conversational_awareness: bool,
    /// 0-100
    pub adaptive_noise_level: i32,
    /// Whether profile has saved settings
    pub has_saved_settings: bool,
    /// Long-press modes set in EarPort: the AirPods don't announce them, so
    /// they are sent back on connection, but only then (not the defaults)
    pub listening_modes_set: bool,
    /// Conversation Awareness turned off by the HD microphone while
    /// recording: turned back on at the next connection if still set (the
    /// AirPods keep it, through a disconnection or a daemon restart)
    pub ca_off_for_mic: bool,
}

impl Default for DeviceProfile {
    fn default() -> Self {
        config_get_default_profile()
    }
}

/// Default device profile
pub fn config_get_default_profile() -> DeviceProfile {
    DeviceProfile {
        display_name: String::new(),
        listening_modes: AIRPODS_DEFAULT_LISTENING_MODES,
        conversational_awareness: false,
        adaptive_noise_level: AIRPODS_DEFAULT_ADAPTIVE_LEVEL,
        has_saved_settings: false,
        listening_modes_set: false,
        ca_off_for_mic: false,
    }
}

/// Truncate to at most `max` bytes on a char boundary (C strncpy into a buffer)
fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Load a complete device profile into `profile` (defaults first). Returns
/// true if found and loaded, false if not found (defaults used).
pub fn config_load_device_profile(device_address: &str, profile: &mut DeviceProfile) -> bool {
    *profile = config_get_default_profile();
    if device_address.is_empty() {
        return false;
    }

    let kf = KeyFile::new();
    if let Err(e) = kf.load_from_file(devices_config_path(), KeyFileFlags::NONE) {
        if !is_noent(&e) {
            warn!("Failed to load devices config: {}", e.message());
        }
        return false;
    }

    let group = address_to_group(device_address);
    if !kf.has_group(&group) {
        return false;
    }

    if kf.has_key(&group, "display_name").unwrap_or(false) {
        if let Ok(name) = kf.string(&group, "display_name") {
            profile.display_name = truncate_bytes(&name, DISPLAY_NAME_MAX);
        }
    }

    let lm = &mut profile.listening_modes;
    if let Some(v) = get_bool(&kf, &group, "listening_mode_off") {
        lm.off_enabled = v;
    }
    if let Some(v) = get_bool(&kf, &group, "listening_mode_transparency") {
        lm.transparency_enabled = v;
    }
    if let Some(v) = get_bool(&kf, &group, "listening_mode_anc") {
        lm.anc_enabled = v;
    }
    if let Some(v) = get_bool(&kf, &group, "listening_mode_adaptive") {
        lm.adaptive_enabled = v;
    }

    if let Some(v) = get_bool(&kf, &group, "conversational_awareness") {
        profile.conversational_awareness = v;
    }
    if let Some(v) = get_int(&kf, &group, "adaptive_noise_level") {
        // Validate range
        profile.adaptive_noise_level = v.clamp(0, 100);
    }
    if let Some(v) = get_bool(&kf, &group, "listening_modes_set") {
        profile.listening_modes_set = v;
    }
    if let Some(v) = get_bool(&kf, &group, "ca_off_for_mic") {
        profile.ca_off_for_mic = v;
    }
    // Check if this profile has been explicitly saved
    if let Some(v) = get_bool(&kf, &group, "has_saved_settings") {
        profile.has_saved_settings = v;
    }

    info!(
        "Loaded profile for {}: display_name='{}', ca={}, adaptive_level={}",
        device_address,
        profile.display_name,
        profile.conversational_awareness as i32,
        profile.adaptive_noise_level
    );
    true
}

/// Save a complete device profile (marks it as having saved settings)
pub fn config_save_device_profile(device_address: &str, profile: &DeviceProfile) -> bool {
    if device_address.is_empty() {
        warn!("Cannot save profile: no device address");
        return false;
    }
    if !ensure_config_dir() {
        return false;
    }

    let path = devices_config_path();
    let kf = KeyFile::new();
    if !load_for_update(&kf, &path, KeyFileFlags::KEEP_COMMENTS) {
        return false;
    }

    let group = address_to_group(device_address);
    let g = group.as_str();
    kf.set_string(g, "display_name", &profile.display_name);
    kf.set_boolean(g, "listening_mode_off", profile.listening_modes.off_enabled);
    kf.set_boolean(
        g,
        "listening_mode_transparency",
        profile.listening_modes.transparency_enabled,
    );
    kf.set_boolean(g, "listening_mode_anc", profile.listening_modes.anc_enabled);
    kf.set_boolean(
        g,
        "listening_mode_adaptive",
        profile.listening_modes.adaptive_enabled,
    );
    kf.set_boolean(
        g,
        "conversational_awareness",
        profile.conversational_awareness,
    );
    kf.set_integer(g, "adaptive_noise_level", profile.adaptive_noise_level);
    kf.set_boolean(g, "has_saved_settings", true);
    kf.set_boolean(g, "listening_modes_set", profile.listening_modes_set);
    if profile.ca_off_for_mic {
        kf.set_boolean(g, "ca_off_for_mic", true);
    } else {
        let _ = kf.remove_key(g, "ca_off_for_mic");
    }

    if let Err(e) = kf.save_to_file(&path) {
        warn!("Failed to save device profile: {}", e.message());
        return false;
    }
    info!(
        "Saved profile for {}: display_name='{}', ca={}, adaptive_level={}",
        device_address,
        profile.display_name,
        profile.conversational_awareness as i32,
        profile.adaptive_noise_level
    );
    true
}

/// Learned battery discharge rate of a device (%/h), 0 if none yet. Stored
/// apart from the profile's saved settings.
pub fn config_load_drain_rate(device_address: &str) -> f64 {
    if device_address.is_empty() {
        return 0.0;
    }
    let group = address_to_group(device_address);
    let kf = KeyFile::new();
    if kf
        .load_from_file(devices_config_path(), KeyFileFlags::NONE)
        .is_ok()
        && kf.has_key(&group, "drain_rate").unwrap_or(false)
    {
        let rate = kf.double(&group, "drain_rate").unwrap_or(0.0);
        return if rate < 0.0 { 0.0 } else { rate };
    }
    0.0
}

/// Save the learned discharge rate, only this key: saving the whole profile
/// would mark it as having saved settings, which are then pushed to the
/// AirPods on every connection
pub fn config_save_drain_rate(device_address: &str, drain_rate: f64) -> bool {
    if device_address.is_empty() || !ensure_config_dir() {
        return false;
    }
    let path = devices_config_path();
    let group = address_to_group(device_address);
    let kf = KeyFile::new();
    if !load_for_update(&kf, &path, KeyFileFlags::KEEP_COMMENTS) {
        return false;
    }
    kf.set_double(&group, "drain_rate", drain_rate);
    if let Err(e) = kf.save_to_file(&path) {
        warn!("Failed to save drain rate: {}", e.message());
        return false;
    }
    true
}

// ============================================================================
// Proximity keys (keys.conf, mode 0600)
// ============================================================================

fn key_to_hex(key: &[u8; PROXIMITY_KEY_SIZE]) -> String {
    key.iter().map(|b| format!("{:02x}", b)).collect()
}

fn hex_to_key(hex: &str) -> Option<[u8; PROXIMITY_KEY_SIZE]> {
    if hex.len() != 2 * PROXIMITY_KEY_SIZE || !hex.is_ascii() {
        return None;
    }
    let mut key = [0u8; PROXIMITY_KEY_SIZE];
    for (i, byte) in key.iter_mut().enumerate() {
        let pair = &hex[2 * i..2 * i + 2];
        if !pair.bytes().all(|b| b.is_ascii_hexdigit()) {
            // C sscanf("%2x") also accepts a single hex digit before garbage;
            // keys we write are always 2 lowercase digits per byte
            let first = pair.as_bytes()[0];
            if !first.is_ascii_hexdigit() {
                return None;
            }
            *byte = u8::from_str_radix(&pair[..1], 16).ok()?;
            continue;
        }
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(key)
}

/// Set one key of these AirPods in keys.conf
fn save_key(device_address: &str, name: &str, key: &[u8; PROXIMITY_KEY_SIZE]) -> bool {
    if device_address.is_empty() || !ensure_config_dir() {
        return false;
    }
    let path = keys_path();
    let group = address_to_group(device_address);
    let kf = KeyFile::new();
    if !load_for_update(&kf, &path, KeyFileFlags::NONE) {
        return false;
    }
    kf.set_string(&group, name, &key_to_hex(key));
    kf.set_string(KEYS_GENERAL_GROUP, "last_device", device_address);
    let data = kf.to_data();

    // Never readable by others, not even for a moment
    let result = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| {
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
            f.write_all(data.as_bytes())?;
            f.sync_all()
        });
    match result {
        Ok(()) => true,
        Err(e) => {
            warn!("Failed to save the AirPods keys: {}", e);
            false
        }
    }
}

/// Save the IRK of the AirPods used last, to recognize their BLE
/// advertisements (keys.conf, readable by the user only)
pub fn config_save_proximity_irk(device_address: &str, irk: &[u8; PROXIMITY_KEY_SIZE]) -> bool {
    save_key(device_address, "irk", irk)
}

/// Save the key decrypting the battery in the AirPods' adverts (same file)
pub fn config_save_proximity_enc(device_address: &str, enc: &[u8; PROXIMITY_KEY_SIZE]) -> bool {
    save_key(device_address, "enc", enc)
}

/// IRK of the AirPods used last: (their address, the IRK)
pub fn config_load_proximity_irk() -> Option<(String, [u8; PROXIMITY_KEY_SIZE])> {
    let kf = KeyFile::new();
    kf.load_from_file(keys_path(), KeyFileFlags::NONE).ok()?;
    let address = kf
        .string(KEYS_GENERAL_GROUP, "last_device")
        .ok()?
        .to_string();
    let hex = kf.string(&address_to_group(&address), "irk").ok()?;
    let irk = hex_to_key(&hex)?;
    Some((address, irk))
}

/// Encryption key of these AirPods
pub fn config_load_proximity_enc(device_address: &str) -> Option<[u8; PROXIMITY_KEY_SIZE]> {
    let kf = KeyFile::new();
    kf.load_from_file(keys_path(), KeyFileFlags::NONE).ok()?;
    let hex = kf.string(&address_to_group(device_address), "enc").ok()?;
    hex_to_key(&hex)
}
