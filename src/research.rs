//! Port of daemon/src/research.{c,h}.
//!
//! Research log: when enabled (research_log=true in daemon.conf, not shown
//! in the preferences), every packet the parser doesn't know and every
//! setting we don't expose is logged with its raw bytes, so days of normal
//! use can be compared with what happened (sleep, calls, gestures...).

use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use log::info;

use crate::aap_protocol::{
    aap_has_valid_header, AapPacket, AapParseError, AapParseResult, AAP_HEADER_SIZE,
};
use crate::airpods_settings::airpods_setting_by_id;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Turn the research log on or off
pub fn research_set_enabled(value: bool) {
    ENABLED.store(value, Ordering::Relaxed);
    if value {
        info!("Research log enabled");
    }
}

/// Whether the research log is on
pub fn research_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The research line for a packet (after the header), C `log_packet`
pub fn research_format(what: &str, data: &[u8]) -> String {
    let mut hex = String::new();
    for (i, b) in data.iter().enumerate().skip(AAP_HEADER_SIZE) {
        let _ = write!(
            hex,
            "{}{:02X}",
            if i > AAP_HEADER_SIZE { " " } else { "" },
            b
        );
    }
    format!("Research: {}: {}", what, hex)
}

fn log_packet(what: &str, data: &[u8]) {
    info!("{}", research_format(what, data));
}

/// A packet received from the AirPods, with what the parser made of it
pub fn research_observe(data: &[u8], result: &AapParseResult<'_>) {
    if !research_enabled() || !aap_has_valid_header(data) || data.len() <= AAP_HEADER_SIZE {
        return;
    }
    match result {
        Err(AapParseError::UnknownOpcode) => log_packet("unknown packet", data),
        // Decoded, but some bytes are still not understood
        Ok(AapPacket::SleepDetection(_)) => log_packet("sleep packet", data),
        Ok(AapPacket::ControlSetting(setting)) if airpods_setting_by_id(setting.id).is_none() => {
            log_packet("unknown setting", data)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_skips_header() {
        let pkt = [0x04, 0x00, 0x04, 0x00, 0x2B, 0x00, 0x01];
        assert_eq!(
            research_format("unknown packet", &pkt),
            "Research: unknown packet: 2B 00 01"
        );
    }
}
