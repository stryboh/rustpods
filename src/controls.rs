//! Commands sent to the AirPods (port of daemon/src/controls.c): D-Bus
//! methods (noise control, conversation awareness, adaptive level,
//! long-press modes, settings, display name) and the long-press modes set
//! here, sent back on connection (the AirPods don't announce them). The
//! AirPods don't echo most changes, so the state is updated right away.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use glib::{ControlFlow, SourceId};
use log::{info, warn};

use crate::aap_link::AapLink;
use crate::aap_protocol::{
    aap_build_adaptive_level_cmd, aap_build_control_cmd, aap_build_conv_awareness_cmd,
    aap_build_listening_modes_cmd, aap_build_noise_control_cmd, AAP_LISTENING_MODE_ADAPTIVE,
    AAP_LISTENING_MODE_ANC, AAP_LISTENING_MODE_OFF, AAP_LISTENING_MODE_TRANSPARENCY,
    AAP_PKT_SET_FEATURES,
};
use crate::airpods_settings::AirPodsSettingDef;
use crate::airpods_state::{AirPodsState, NoiseControlMode};
use crate::config::{config_load_device_profile, config_save_device_profile, DeviceProfile};
use crate::dbus_service::{DbusDeviceCallbacks, DbusService};
use crate::device::Device;

/// Adaptive needs SET_FEATURES: AirPods that missed it switch but report
/// another mode or nothing (seen on AirPods Pro 2, reply 0x01). The replies
/// came within 1 s.
pub const ADAPTIVE_CHECK_MS: u64 = 1500;

/// Delay before sending the saved long-press modes, after the connection
/// stabilizes
pub const SAVED_SETTINGS_DELAY_MS: u64 = 500;

/// Maximum display name length in bytes (C `char display_name[64]`)
const DISPLAY_NAME_MAX: usize = 63;

/// A setting was sent to the AirPods (they don't echo it): (id, value)
pub type SettingSentCallback = Box<dyn Fn(u8, u8)>;
/// The display name was changed
pub type DisplayNameChangedCallback = Box<dyn Fn()>;

struct Inner {
    state: Rc<RefCell<AirPodsState>>,
    dbus: DbusService,
    link: Rc<AapLink>,
    /// Pending send of the long-press modes
    saved_settings_id: RefCell<Option<SourceId>>,
    /// Pending check that Adaptive took effect
    adaptive_check_id: RefCell<Option<SourceId>>,
    /// Features and request sent again once
    adaptive_resent: Cell<bool>,
    setting_sent: RefCell<Option<Rc<SettingSentCallback>>>,
    display_name_changed: RefCell<Option<Rc<DisplayNameChangedCallback>>>,
}

/// C `Controls`. Dropping it is C `controls_cleanup` (pending sends cancelled).
pub struct Controls {
    inner: Rc<Inner>,
}

fn remove_source(slot: &RefCell<Option<SourceId>>) {
    let id = slot.borrow_mut().take();
    if let Some(id) = id {
        id.remove();
    }
}

fn modes_mask(off: bool, transparency: bool, anc: bool, adaptive: bool) -> u8 {
    let mut modes = 0;
    if off {
        modes |= AAP_LISTENING_MODE_OFF;
    }
    if transparency {
        modes |= AAP_LISTENING_MODE_TRANSPARENCY;
    }
    if anc {
        modes |= AAP_LISTENING_MODE_ANC;
    }
    if adaptive {
        modes |= AAP_LISTENING_MODE_ADAPTIVE;
    }
    modes
}

/// Cut at a character boundary, as long as the profile keeps it
fn truncate_display_name(name: &str) -> String {
    if name.len() <= DISPLAY_NAME_MAX {
        return name.to_owned();
    }
    let mut end = DISPLAY_NAME_MAX;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

impl Inner {
    /// The connected device's address, if any (non-empty)
    fn address(&self) -> Option<String> {
        self.state
            .borrow()
            .device_address
            .clone()
            .filter(|a| !a.is_empty())
    }

    /// Load the profile, change it, save it (when an address is known)
    fn update_profile(&self, change: impl FnOnce(&mut DeviceProfile)) {
        if let Some(address) = self.address() {
            let mut profile = DeviceProfile::default();
            config_load_device_profile(&address, &mut profile);
            change(&mut profile);
            config_save_device_profile(&address, &profile);
        }
    }

    fn send_noise_control(&self, mode: NoiseControlMode) {
        self.link.send(&aap_build_noise_control_cmd(mode));
    }

    fn set_ca_off_for_mic(&self, address: &str, off: bool) {
        let mut profile = DeviceProfile::default();
        config_load_device_profile(address, &mut profile);
        profile.ca_off_for_mic = off;
        config_save_device_profile(address, &profile);

        self.link.send(&aap_build_conv_awareness_cmd(!off));
        self.state.borrow_mut().set_conversational_awareness(!off);
        self.dbus.emit_properties_changed("ConversationalAwareness");
    }
}

fn adaptive_check_cb(inner: &Rc<Inner>) -> ControlFlow {
    *inner.adaptive_check_id.borrow_mut() = None;

    let reported = inner.state.borrow().noise_control_mode;
    if reported == NoiseControlMode::Adaptive
        || inner.adaptive_resent.get()
        || !inner.link.is_connected()
    {
        return ControlFlow::Break;
    }

    info!(
        "Asked for Adaptive, the AirPods report '{}': sending the features and the request again",
        reported.as_str()
    );
    inner.adaptive_resent.set(true);
    inner.link.send(&AAP_PKT_SET_FEATURES);
    inner.send_noise_control(NoiseControlMode::Adaptive);
    schedule_adaptive_check(inner);
    ControlFlow::Break
}

fn schedule_adaptive_check(inner: &Rc<Inner>) {
    let weak: Weak<Inner> = Rc::downgrade(inner);
    let id = glib::timeout_add_local(Duration::from_millis(ADAPTIVE_CHECK_MS), move || match weak
        .upgrade()
    {
        Some(inner) => adaptive_check_cb(&inner),
        None => ControlFlow::Break,
    });
    *inner.adaptive_check_id.borrow_mut() = Some(id);
}

// ============================================================================
// D-Bus methods
// ============================================================================

fn on_set_noise_control(inner: &Rc<Inner>, mode: NoiseControlMode) -> bool {
    if !inner.link.is_connected() {
        return false;
    }

    inner.send_noise_control(mode);

    remove_source(&inner.adaptive_check_id);
    if mode == NoiseControlMode::Adaptive {
        inner.adaptive_resent.set(false);
        schedule_adaptive_check(inner);
    }

    true
}

fn on_set_conv_awareness(inner: &Inner, enabled: bool) -> bool {
    if !inner.link.is_connected() {
        return false;
    }

    inner.link.send(&aap_build_conv_awareness_cmd(enabled));

    // The AirPods don't echo the change back
    inner
        .state
        .borrow_mut()
        .set_conversational_awareness(enabled);
    inner
        .dbus
        .emit_properties_changed("ConversationalAwareness");

    // Save to device profile
    inner.update_profile(|profile| profile.conversational_awareness = enabled);

    true
}

fn on_set_adaptive_level(inner: &Inner, level: i32) -> bool {
    if !inner.link.is_connected() {
        return false;
    }

    inner.link.send(&aap_build_adaptive_level_cmd(level));

    inner.state.borrow_mut().set_adaptive_noise_level(level);
    inner.dbus.emit_properties_changed("AdaptiveNoiseLevel");

    // Save to device profile
    inner.update_profile(|profile| profile.adaptive_noise_level = level);

    true
}

fn on_set_listening_modes(
    inner: &Inner,
    off: bool,
    transparency: bool,
    anc: bool,
    adaptive: bool,
) -> bool {
    if !inner.link.is_connected() {
        return false;
    }

    // Build the bitmask
    let modes = modes_mask(off, transparency, anc, adaptive);

    info!("Setting listening modes: 0x{:02X}", modes);

    inner.link.send(&aap_build_listening_modes_cmd(modes));

    // Update local state immediately
    inner
        .state
        .borrow_mut()
        .set_listening_modes(off, transparency, anc, adaptive);

    // Save to device profile
    inner.update_profile(|profile| {
        profile.listening_modes.off_enabled = off;
        profile.listening_modes.transparency_enabled = transparency;
        profile.listening_modes.anc_enabled = anc;
        profile.listening_modes.adaptive_enabled = adaptive;
        profile.listening_modes_set = true;
    });

    for property in [
        "ListeningModeOff",
        "ListeningModeTransparency",
        "ListeningModeANC",
        "ListeningModeAdaptive",
    ] {
        inner.dbus.emit_properties_changed(property);
    }

    true
}

fn on_set_setting(inner: &Inner, def: &AirPodsSettingDef, byte: u8) -> bool {
    if !inner.link.is_connected() {
        warn!("Cannot set {}: not connected", def.key);
        return false;
    }

    inner.link.send(&aap_build_control_cmd(def.id, &[byte]));

    // The AirPods don't echo settings back: update the state right away.
    // No need to save it in the profile, the AirPods remember it.
    let changed = inner.state.borrow_mut().set_setting(def.id, byte);
    if changed {
        inner.dbus.emit_properties_changed("Settings");
    }
    let callback = inner.setting_sent.borrow().clone();
    if let Some(callback) = callback {
        callback(def.id, byte);
    }

    true
}

fn on_set_display_name(inner: &Inner, name: &str) {
    // As long as the profile keeps it, cut between two characters: an
    // invalid UTF-8 name would not load back
    let display_name = truncate_display_name(name);

    info!("Setting display name to '{}'", display_name);

    // Update state
    inner
        .state
        .borrow_mut()
        .set_display_name(Some(&display_name));

    // Save to device profile
    inner.update_profile(|profile| profile.display_name = display_name.clone());

    // Notify property change
    inner.dbus.emit_properties_changed("DisplayName");
    let callback = inner.display_name_changed.borrow().clone();
    if let Some(callback) = callback {
        callback();
    }
}

// ============================================================================
// Public API
// ============================================================================

impl Controls {
    /// C `controls_init`: handle the D-Bus methods that change the AirPods
    pub fn new(device: &Device, link: Rc<AapLink>, dbus: &DbusService) -> Controls {
        let inner = Rc::new(Inner {
            state: device.state.clone(),
            dbus: device.dbus.clone(),
            link,
            saved_settings_id: RefCell::new(None),
            adaptive_check_id: RefCell::new(None),
            adaptive_resent: Cell::new(false),
            setting_sent: RefCell::new(None),
            display_name_changed: RefCell::new(None),
        });

        let (w1, w2, w3, w4, w5, w6) = (
            Rc::downgrade(&inner),
            Rc::downgrade(&inner),
            Rc::downgrade(&inner),
            Rc::downgrade(&inner),
            Rc::downgrade(&inner),
            Rc::downgrade(&inner),
        );
        dbus.set_device_callbacks(DbusDeviceCallbacks {
            noise_control: Some(Box::new(move |mode| {
                w1.upgrade()
                    .is_some_and(|inner| on_set_noise_control(&inner, mode))
            })),
            conv_awareness: Some(Box::new(move |enabled| {
                w2.upgrade()
                    .is_some_and(|inner| on_set_conv_awareness(&inner, enabled))
            })),
            adaptive_level: Some(Box::new(move |level| {
                w3.upgrade()
                    .is_some_and(|inner| on_set_adaptive_level(&inner, level))
            })),
            listening_modes: Some(Box::new(move |off, transparency, anc, adaptive| {
                w4.upgrade().is_some_and(|inner| {
                    on_set_listening_modes(&inner, off, transparency, anc, adaptive)
                })
            })),
            setting: Some(Box::new(move |def, byte| {
                w5.upgrade()
                    .is_some_and(|inner| on_set_setting(&inner, def, byte))
            })),
            display_name: Some(Box::new(move |name| {
                if let Some(inner) = w6.upgrade() {
                    on_set_display_name(&inner, name);
                }
            })),
        });

        Controls { inner }
    }

    /// A setting was sent to the AirPods (they don't echo it), optional
    pub fn set_setting_sent_callback(&self, callback: Option<SettingSentCallback>) {
        *self.inner.setting_sent.borrow_mut() = callback.map(Rc::new);
    }

    /// The display name was changed, optional
    pub fn set_display_name_changed_callback(&self, callback: Option<DisplayNameChangedCallback>) {
        *self.inner.display_name_changed.borrow_mut() = callback.map(Rc::new);
    }

    /// Send the long-press modes set in EarPort to the AirPods shortly
    pub fn send_saved_settings(&self, address: &str) {
        let inner = &self.inner;
        let address = address.to_owned();

        // After the connection stabilizes; a new session replaces the send
        // still pending for the previous one
        remove_source(&inner.saved_settings_id);
        let weak: Weak<Inner> = Rc::downgrade(inner);
        let id =
            glib::timeout_add_local(Duration::from_millis(SAVED_SETTINGS_DELAY_MS), move || {
                if let Some(inner) = weak.upgrade() {
                    send_saved_settings_cb(&inner, &address);
                }
                ControlFlow::Break
            });
        *inner.saved_settings_id.borrow_mut() = Some(id);
    }

    /// Conversation Awareness would lower the volume at each word said into
    /// the HD microphone: turned off while it records, back on when it stops.
    /// The AirPods keep it off through a disconnection or a daemon restart, so
    /// the profile remembers to turn it back on ([`Controls::restore_ca`] on
    /// connection).
    pub fn mic_capture_changed(&self, capturing: bool) {
        if !capturing {
            self.restore_ca();
            return;
        }
        let inner = &self.inner;
        let ca = inner.state.borrow().conversational_awareness;
        if let (true, Some(address)) = (ca, inner.address()) {
            inner.set_ca_off_for_mic(&address, true);
        }
    }

    /// Turn Conversation Awareness back on if the HD microphone turned it off
    pub fn restore_ca(&self) {
        let inner = &self.inner;
        if let Some(address) = inner.address() {
            let mut profile = DeviceProfile::default();
            if config_load_device_profile(&address, &mut profile) && profile.ca_off_for_mic {
                inner.set_ca_off_for_mic(&address, false);
            }
        }
    }

    /// Cancel what is still pending (C `controls_cleanup`)
    pub fn cleanup(&self) {
        remove_source(&self.inner.saved_settings_id);
        remove_source(&self.inner.adaptive_check_id);
    }

    // The D-Bus method handlers, also callable directly (C static functions)

    pub fn set_noise_control(&self, mode: NoiseControlMode) -> bool {
        on_set_noise_control(&self.inner, mode)
    }

    pub fn set_conv_awareness(&self, enabled: bool) -> bool {
        on_set_conv_awareness(&self.inner, enabled)
    }

    pub fn set_adaptive_level(&self, level: i32) -> bool {
        on_set_adaptive_level(&self.inner, level)
    }

    pub fn set_listening_modes(
        &self,
        off: bool,
        transparency: bool,
        anc: bool,
        adaptive: bool,
    ) -> bool {
        on_set_listening_modes(&self.inner, off, transparency, anc, adaptive)
    }

    pub fn set_setting(&self, def: &AirPodsSettingDef, byte: u8) -> bool {
        on_set_setting(&self.inner, def, byte)
    }

    pub fn set_display_name(&self, name: &str) {
        on_set_display_name(&self.inner, name)
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn send_saved_settings_cb(inner: &Rc<Inner>, address: &str) {
    *inner.saved_settings_id.borrow_mut() = None;

    if !inner.link.is_connected() {
        return;
    }

    // Only what the AirPods don't announce, and only if it was set here:
    // sending defaults or stale values would undo changes made on another
    // device (conversation awareness and the adaptive level are announced,
    // the AirPods keep them)
    let mut profile = DeviceProfile::default();
    if !config_load_device_profile(address, &mut profile) || !profile.listening_modes_set {
        return;
    }

    info!("Sending the long-press modes set in EarPort to the AirPods");

    let modes = modes_mask(
        profile.listening_modes.off_enabled,
        profile.listening_modes.transparency_enabled,
        profile.listening_modes.anc_enabled,
        profile.listening_modes.adaptive_enabled,
    );
    inner.link.send(&aap_build_listening_modes_cmd(modes));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_cut_between_characters() {
        assert_eq!(truncate_display_name("Desk"), "Desk");
        let long = "é".repeat(40); // 80 bytes
        let cut = truncate_display_name(&long);
        assert_eq!(cut.len(), 62);
        assert!(cut.chars().all(|c| c == 'é'));
        assert_eq!(truncate_display_name(&"a".repeat(70)).len(), 63);
    }

    #[test]
    fn modes_bitmask() {
        assert_eq!(modes_mask(true, false, true, false), 0x03);
        assert_eq!(modes_mask(false, true, false, true), 0x0C);
    }
}
