//! rustpods: a Rust port of EarPort's earport-daemon.
//! One module per C file of daemon/src (same names), see PORTING.md.

pub mod aap_protocol;
pub mod airpods_state;
pub mod airpods_settings;
pub mod config;
pub mod research;
pub mod bluez_monitor;
pub mod battery_provider;
pub mod apple_identity;
pub mod idle;
pub mod link_trace;
pub mod ble_scanner;
pub mod dbus_service;
pub mod media_control;
pub mod aes128;
pub mod ble_proximity;
pub mod battery_estimator;
pub mod audio_route;
#[cfg(feature = "hd-mic")]
pub mod hd_mic;
pub mod handoff;
pub mod relink;
pub mod sleep_pause;
pub mod tipi;
pub mod bluetooth;
pub mod aap_link;
pub mod controls;
pub mod device;
pub mod autoconnect;
