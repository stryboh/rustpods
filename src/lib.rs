//! rustpods: a Rust port of EarPort's earport-daemon.
//! One module per C file of daemon/src (same names), see PORTING.md.

pub mod aap_link;
pub mod aap_protocol;
pub mod aes128;
pub mod airpods_settings;
pub mod airpods_state;
pub mod apple_identity;
pub mod audio_route;
pub mod autoconnect;
pub mod battery_estimator;
pub mod battery_provider;
pub mod ble_proximity;
pub mod ble_scanner;
pub mod bluetooth;
pub mod bluez_monitor;
pub mod config;
pub mod controls;
pub mod dbus_service;
pub mod device;
pub mod handoff;
#[cfg(feature = "hd-mic")]
pub mod hd_mic;
pub mod idle;
pub mod link_trace;
pub mod media_control;
pub mod relink;
pub mod research;
pub mod sleep_pause;
pub mod tipi;
