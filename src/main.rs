//! rustpods daemon: AirPods integration for Linux.
//! Port of EarPort's daemon/src/main.c: wires every module together.
//!
//! Like the C daemon (a static `AppContext app`), the application state is
//! one per-thread `App` whose callbacks are free functions. Each field has
//! its own cell, and objects are kept as `Rc`s that the callbacks clone out
//! before calling them, so no `RefCell` borrow is ever held while calling
//! into a module that may call back (re-entrancy would panic at run time).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use glib::prelude::*;
use glib::{ControlFlow, SourceId};
use log::{error, info, warn};

use rustpods::aap_link::{AapLink, AapLinkCallbacks};
use rustpods::aap_protocol::*;
use rustpods::airpods_settings::{airpods_setting_by_key, AirPodsSettingDef};
use rustpods::airpods_state::{AirPodsModel, AirPodsState};
use rustpods::apple_identity::AppleIdentity;
use rustpods::audio_route::audio_route_restart;
use rustpods::autoconnect::AutoConnect;
use rustpods::battery_provider::BatteryProvider;
use rustpods::ble_proximity::{ProximityBattery, ProximityInfo};
use rustpods::bluez_monitor::{
    bluez_device_connect, bluez_device_path, BluezDeviceInfo, BluezMonitor,
};
use rustpods::config::{config_load, config_save, EarPortConfig};
use rustpods::controls::Controls;
use rustpods::dbus_service::{DbusService, DbusServiceCallbacks, EARPORT_VERSION};
use rustpods::device::Device;
use rustpods::handoff::{Handoff, HandoffCallbacks, HandoffRestart};
#[cfg(feature = "hd-mic")]
use rustpods::hd_mic::{HdMic, HdMicCallbacks};
use rustpods::idle::idle_ms;
use rustpods::link_trace::LinkTrace;
use rustpods::media_control::{EarPauseMode, MediaControl};
use rustpods::relink::{Relink, RelinkCallbacks};
use rustpods::research::research_set_enabled;
use rustpods::sleep_pause::{SleepPause, SleepPauseCallbacks};
use rustpods::tipi::{Tipi, TipiCallbacks};

/// Global application state (C `AppContext`)
struct App {
    main_loop: RefCell<Option<glib::MainLoop>>,
    state: Rc<RefCell<AirPodsState>>,
    link: RefCell<Option<Rc<AapLink>>>,
    bluez_monitor: RefCell<Option<BluezMonitor>>,
    dbus_service: RefCell<Option<DbusService>>,
    media_control: RefCell<Option<Rc<MediaControl>>>,
    config: RefCell<EarPortConfig>,
    device: RefCell<Option<Device>>,
    controls: RefCell<Option<Rc<Controls>>>,
    autoconnect: RefCell<Option<Rc<AutoConnect>>>,
    battery_provider: RefCell<Option<Rc<BatteryProvider>>>,
    apple_identity: RefCell<Option<Rc<AppleIdentity>>>,
    handoff: RefCell<Option<Rc<Handoff>>>,
    link_trace: RefCell<Option<Rc<LinkTrace>>>,
    tipi: RefCell<Option<Rc<Tipi>>>,
    relink: RefCell<Option<Rc<Relink>>>,
    /// Each announced as Reconnecting
    tipi_reconnecting: Cell<bool>,
    relink_reconnecting: Cell<bool>,
    /// AirPods' BlueZ object, kept after they left
    device_path: RefCell<Option<String>>,
    /// Adapter the AirPods are connected through
    adapter_path: RefCell<Option<String>>,
    sleep_pause: RefCell<Option<Rc<SleepPause>>>,
    #[cfg(feature = "hd-mic")]
    hd_mic: RefCell<Option<Rc<HdMic>>>,
    hd_mic_output_id: RefCell<Option<SourceId>>,
    /// An application records from the HD microphone
    mic_capturing: Cell<bool>,
    /// An application records, whatever the input (Shell)
    recording: Cell<bool>,
    mic_capture_end_us: Cell<i64>,
    /// The source is away after the AirPods dropped
    hd_mic_pause_id: RefCell<Option<SourceId>>,
    /// Packets queued now would not leave
    stopping: Cell<bool>,
    sleep_pause_announced: Cell<bool>,
}

impl App {
    fn new() -> App {
        App {
            main_loop: RefCell::new(None),
            state: Rc::new(RefCell::new(AirPodsState::new())),
            link: RefCell::new(None),
            bluez_monitor: RefCell::new(None),
            dbus_service: RefCell::new(None),
            media_control: RefCell::new(None),
            config: RefCell::new(EarPortConfig::default()),
            device: RefCell::new(None),
            controls: RefCell::new(None),
            autoconnect: RefCell::new(None),
            battery_provider: RefCell::new(None),
            apple_identity: RefCell::new(None),
            handoff: RefCell::new(None),
            link_trace: RefCell::new(None),
            tipi: RefCell::new(None),
            relink: RefCell::new(None),
            tipi_reconnecting: Cell::new(false),
            relink_reconnecting: Cell::new(false),
            device_path: RefCell::new(None),
            adapter_path: RefCell::new(None),
            sleep_pause: RefCell::new(None),
            #[cfg(feature = "hd-mic")]
            hd_mic: RefCell::new(None),
            hd_mic_output_id: RefCell::new(None),
            mic_capturing: Cell::new(false),
            recording: Cell::new(false),
            mic_capture_end_us: Cell::new(0),
            hd_mic_pause_id: RefCell::new(None),
            stopping: Cell::new(false),
            sleep_pause_announced: Cell::new(false),
        }
    }
}

thread_local! {
    static APP: App = App::new();
}

/* Accessors: each clones the object out and releases the borrow at once,
 * so that what is called with it may call back into this file freely. */

fn app<R>(f: impl FnOnce(&App) -> R) -> R {
    APP.with(f)
}

macro_rules! getter {
    ($name:ident, $field:ident, $ty:ty) => {
        fn $name() -> Option<$ty> {
            app(|a| a.$field.borrow().clone())
        }
    };
}

getter!(link, link, Rc<AapLink>);
getter!(dbus, dbus_service, DbusService);
getter!(media, media_control, Rc<MediaControl>);
getter!(controls, controls, Rc<Controls>);
getter!(autoconnect, autoconnect, Rc<AutoConnect>);
getter!(battery_provider, battery_provider, Rc<BatteryProvider>);
getter!(apple_identity, apple_identity, Rc<AppleIdentity>);
getter!(handoff, handoff, Rc<Handoff>);
getter!(link_trace, link_trace, Rc<LinkTrace>);
getter!(tipi, tipi, Rc<Tipi>);
getter!(relink, relink, Rc<Relink>);
getter!(sleep_pause, sleep_pause, Rc<SleepPause>);

fn state() -> Rc<RefCell<AirPodsState>> {
    app(|a| a.state.clone())
}

fn config() -> EarPortConfig {
    app(|a| *a.config.borrow())
}

fn update_config(f: impl FnOnce(&mut EarPortConfig)) {
    let config = app(|a| {
        let mut config = a.config.borrow_mut();
        f(&mut config);
        *config
    });
    config_save(&config);
}

/// The Device is the only object used by `&mut`: it calls nothing back here
/// (it only emits D-Bus signals and asks the players to pause or resume)
fn with_device<R>(f: impl FnOnce(&mut Device) -> R) -> Option<R> {
    app(|a| a.device.borrow_mut().as_mut().map(f))
}

fn link_connected() -> bool {
    link().is_some_and(|l| l.is_connected())
}

fn link_send_data(data: &[u8]) -> bool {
    link().is_some_and(|l| l.send(data))
}

fn device_address() -> Option<String> {
    state().borrow().device_address.clone()
}

fn emit_properties_changed(name: &str) {
    if let Some(d) = dbus() {
        d.emit_properties_changed(name);
    }
}

fn take_source(cell: &RefCell<Option<SourceId>>) {
    if let Some(id) = cell.borrow_mut().take() {
        id.remove();
    }
}

/* HD microphone (C: hd_mic.c compiles to stubs without -Dhd_mic) */

#[cfg(feature = "hd-mic")]
fn hd_mic() -> Option<Rc<HdMic>> {
    app(|a| a.hd_mic.borrow().clone())
}

fn hd_mic_present() -> bool {
    #[cfg(feature = "hd-mic")]
    {
        hd_mic().is_some()
    }
    #[cfg(not(feature = "hd-mic"))]
    {
        false
    }
}

fn hd_mic_set_enabled(_enabled: bool) {
    #[cfg(feature = "hd-mic")]
    if let Some(m) = hd_mic() {
        m.set_enabled(_enabled);
    }
}

fn hd_mic_set_connected(_connected: bool) {
    #[cfg(feature = "hd-mic")]
    if let Some(m) = hd_mic() {
        m.set_connected(_connected);
    }
}

fn hd_mic_set_ready() {
    #[cfg(feature = "hd-mic")]
    if let Some(m) = hd_mic() {
        m.set_ready();
    }
}

fn hd_mic_audio(_mic: &AapMicAudio<'_>) {
    #[cfg(feature = "hd-mic")]
    if let Some(m) = hd_mic() {
        let mut offset = 0;
        m.audio(std::iter::from_fn(|| _mic.next_frame(&mut offset)));
    }
}

/// Some(muted) when the HD microphone records and was muted or unmuted
fn hd_mic_toggle_mute() -> Option<bool> {
    #[cfg(feature = "hd-mic")]
    {
        hd_mic().and_then(|m| m.toggle_mute())
    }
    #[cfg(not(feature = "hd-mic"))]
    {
        None
    }
}

/* ============================================================================
 * Automatic connection
 * ========================================================================== */

fn on_proximity_keys(keys: &AapProximityKeys) {
    let (Some(ac), Some(address)) = (autoconnect(), device_address()) else {
        return;
    };
    if keys.has_irk {
        ac.set_irk(&address, &keys.irk);
    }
    if keys.has_irk && keys.has_enc {
        ac.set_enc(&address, &keys.enc);
    }
}

/// Bluetooth name of the AirPods, when they have no custom one
fn on_alias_ready(result: Result<glib::Variant, glib::Error>) {
    let Ok(result) = result else {
        return;
    };
    let value = result.child_value(0).as_variant();
    let Some(name) = value.as_ref().and_then(|v| v.str()).map(str::to_owned) else {
        return;
    };
    /* Still nearby, and still not renamed */
    let changed = {
        let st = state();
        let mut st = st.borrow_mut();
        if !name.is_empty() && st.nearby_valid {
            st.nearby_name = Some(name);
            true
        } else {
            false
        }
    };
    if changed {
        emit_properties_changed("NearbyBattery");
    }
}

fn nearby_device_path(address: &str) -> String {
    let adapter = app(|a| a.adapter_path.borrow().clone());
    bluez_device_path(adapter.as_deref().unwrap_or("/org/bluez/hci0"), address)
}

/// Their Bluetooth name, while the model's is shown
fn request_nearby_alias(address: &str) {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return;
    };
    let path = nearby_device_path(address);
    bus.call(
        Some("org.bluez"),
        &path,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&("org.bluez.Device1", "Alias").to_variant()),
        Some(glib::VariantTy::new("(v)").unwrap()),
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
        on_alias_ready,
    );
}

fn on_nearby_battery(battery: Option<&ProximityBattery>, info: Option<&ProximityInfo>) {
    let address = autoconnect().and_then(|ac| ac.get_address());
    if with_device(|d| d.nearby_battery(address.as_deref(), battery, info)) == Some(true) {
        if let Some(address) = address {
            request_nearby_alias(&address);
        }
    }
}

/// Whether the AirPods connected here are the ones watched over BLE (the
/// last that gave their keys)
fn connected_are_watched() -> bool {
    let watched = autoconnect().and_then(|ac| ac.get_address());
    match (watched, device_address()) {
        (Some(watched), Some(address)) => watched.eq_ignore_ascii_case(&address),
        _ => false,
    }
}

fn on_case_battery(mut level: i32, mut charging: bool) {
    /* Other AirPods connected, until they give their keys */
    let connected = state().borrow().connected;
    if connected && !connected_are_watched() {
        level = -1;
        charging = false;
    }
    with_device(|d| d.case_battery(level, charging));
}

fn on_playback_started() {
    if let Some(ac) = autoconnect() {
        ac.on_playback_started();
    }
    /* A call on another device keeps the AirPods: telling them this computer
     * plays would take them from the call (handoff logs it) */
    if handoff().is_some_and(|h| h.in_call()) {
        if let Some(h) = handoff() {
            h.playback_started();
        }
        return;
    }
    if let Some(t) = tipi() {
        t.playback_started();
    }
    if let Some(h) = handoff() {
        h.playback_started();
    }
}

/* ============================================================================
 * Battery in GNOME (through BlueZ)
 * ========================================================================== */

fn publish_battery() {
    let Some(provider) = battery_provider() else {
        return;
    };
    let adapter = app(|a| a.adapter_path.borrow().clone());
    let address = device_address();
    let level = with_device(|d| d.battery_level()).unwrap_or(-1);
    provider.update(adapter.as_deref(), address.as_deref(), level);
}

/* ============================================================================
 * Pause when falling asleep
 * ========================================================================== */

fn sleep_setting() -> &'static AirPodsSettingDef {
    airpods_setting_by_key("SleepDetection").expect("SleepDetection is in the settings table")
}

/// Changed from the preferences: the AirPods won't announce it
fn on_setting_sent(id: u8, value: u8) {
    if id == sleep_setting().id {
        if let Some(s) = sleep_pause() {
            s.setting_changed(value == 0x01);
        }
    }
}

fn link_send(data: &[u8]) {
    link_send_data(data);
}

fn hd_mic_restart_output() {
    app(|a| a.hd_mic_output_id.borrow_mut().take());
    audio_route_restart(device_address().as_deref(), "output");
}

fn hd_mic_name_changed() {
    #[cfg(feature = "hd-mic")]
    if let Some(m) = hd_mic() {
        let name = state().borrow().get_display_name().to_owned();
        m.set_name(Some(&name));
    }
}

fn hd_mic_capture_changed(capturing: bool) {
    app(|a| {
        a.mic_capturing.set(capturing);
        if !capturing {
            a.mic_capture_end_us.set(glib::monotonic_time());
        }
    });
    if let Some(t) = tipi() {
        t.set_recording(capturing);
    }
    if !state().borrow().connected || app(|a| a.stopping.get()) {
        return; /* The profile remembers, for the next connection */
    }

    if let Some(c) = controls() {
        c.mic_capture_changed(capturing);
    }
    send_stem_presses();
    if capturing {
        /* Recording again right after stopping: no restart in the middle */
        app(|a| take_source(&a.hd_mic_output_id));
        return;
    }
    /* The stream's stop sometimes leaves A2DP playing in one ear; suspending
     * and resuming the output fixes it without pausing the players (turning
     * the profile off removes the output, and browsers pause) */
    app(|a| take_source(&a.hd_mic_output_id));
    let id = glib::timeout_add_local_once(Duration::from_millis(800), hd_mic_restart_output);
    app(|a| *a.hd_mic_output_id.borrow_mut() = Some(id));
}

fn sleep_is_enabled() -> bool {
    state().borrow().get_setting(sleep_setting().id) == Some(0x01)
}

fn sleep_idle_ms() -> i64 {
    idle_ms()
}

/// Something plays here, or input in the last minute: the user is at this
/// computer, AirPods put in come to it
const IN_USE_IDLE_MS: i64 = 60000;

fn computer_in_use() -> bool {
    if media().is_some_and(|m| m.is_playing()) {
        return true;
    }
    let idle = idle_ms();
    (0..IN_USE_IDLE_MS).contains(&idle)
}

fn sleep_pause_media(rewind_seconds: i32) {
    app(|a| a.sleep_pause_announced.set(false));
    if let Some(m) = media() {
        m.pause_for_sleep(rewind_seconds);
    }
}

/// Several players may be paused: one notification is enough
fn on_paused_for_sleep(_player: &str) {
    if !app(|a| a.sleep_pause_announced.replace(true)) {
        if let Some(d) = dbus() {
            d.emit_paused_for_sleep();
        }
    }
}

/// What a Mac tells the AirPods on connection, so that they treat this
/// computer as one of the user's Apple devices and keep it
fn send_smart_routing_info() {
    if !config().apple_handoff || !link_connected() {
        return;
    }
    let score = aap_build_smart_routing_score(0x07);
    let state = aap_build_smart_routing_state(0x00, (glib::real_time() / 1_000_000) as u32);
    link_send_data(&score);
    link_send_data(&state);
}

fn on_link_packet(pkt: &AapPacket<'_>) {
    match pkt {
        AapPacket::ProximityKeys(keys) => {
            on_proximity_keys(keys);
            return;
        }
        AapPacket::SleepDetection(msg) => {
            if let Some(s) = sleep_pause() {
                s.handle(msg);
            }
            return;
        }
        AapPacket::MicAudio(mic) => {
            hd_mic_audio(mic);
            return;
        }
        AapPacket::StemPress(press) if *press == AAP_STEM_PRESS_SINGLE => {
            if let Some(muted) = hd_mic_toggle_mute() {
                if let Some(d) = dbus() {
                    d.emit_microphone_muted(muted);
                }
            } else if app(|a| a.recording.get()) {
                if let Some(d) = dbus() {
                    d.emit_mute_microphone();
                }
            }
            return;
        }
        /* The AirPods announce the setting on connection */
        AapPacket::ControlSetting(setting) if setting.id == sleep_setting().id => {
            if let Some(s) = sleep_pause() {
                s.setting_changed(setting.value[0] == 0x01);
            }
        }
        _ => {}
    }

    with_device(|d| d.handle_packet(pkt));

    match pkt {
        AapPacket::Battery(_) => {
            publish_battery();
            hd_mic_set_ready();
        }
        AapPacket::Metadata(_) => {
            let model = state().borrow().model;
            if model != AirPodsModel::Unknown {
                if let Some(ac) = autoconnect() {
                    ac.set_model(model as u16);
                }
            }
            /* Without a name of its own, the display name is now the model's */
            hd_mic_name_changed();
            /* The AirPods answered: tell them about this computer, as a Mac */
            send_smart_routing_info();
        }
        AapPacket::Hosts(hosts) => {
            let host_address = state().borrow().host_address.clone();
            if let Some(t) = tipi() {
                t.hosts_changed(hosts, &host_address);
            }
        }
        AapPacket::EarDetection(ear) => {
            let (primary_in, secondary_in) = {
                let st = state();
                let st = st.borrow();
                (
                    st.ear_detection.primary_in_ear,
                    st.ear_detection.secondary_in_ear,
                )
            };
            if let Some(t) = tipi() {
                t.ear_changed(
                    primary_in,
                    secondary_in,
                    ear.primary_in_case || ear.secondary_in_case,
                );
            }
        }
        AapPacket::AudioSource(source) => {
            let audio_source = state().borrow().audio_source;
            if let Some(h) = handoff() {
                h.source_changed(audio_source, source.source_type == AapAudioSourceType::Call);
            }
            /* Elsewhere, or let go for a moment during a call there: the buds
             * going in and out leave the players here alone */
            if let Some(m) = media() {
                let in_call = handoff().is_some_and(|h| h.in_call());
                m.set_elsewhere(
                    audio_source == Some("other") || (audio_source == Some("none") && in_call),
                );
            }
            if let Some(t) = tipi() {
                t.source_changed(audio_source);
            }
        }
        _ => {}
    }
}

fn on_link_disconnected() {
    if let Some(p) = battery_provider() {
        p.update(None, None, -1);
    }
    if let Some(s) = sleep_pause() {
        s.session_ended();
    }
    hd_mic_set_connected(false);
    if let Some(m) = media() {
        m.session_ended();
        m.set_elsewhere(false);
    }
    if let Some(h) = handoff() {
        h.source_changed(None, false);
    }
    if let Some(t) = tipi() {
        t.source_changed(None);
    }
    with_device(|d| d.session_ended());
}

/// Have the AirPods report double and triple presses (turned into track
/// changes) instead of acting on them, and single presses while an
/// application records, from the HD microphone or any input, if
/// stem_mutes_mic is set (mute, as in a call on the iPhone). Otherwise the
/// AirPods keep single presses: play/pause. shortcut: always a single press, whatever the call setting
/// (0x24, press once or twice to mute); read it if someone asks.
fn send_stem_presses() {
    let mut mask = if config().stem_track_controls {
        AAP_STEM_MASK_DOUBLE | AAP_STEM_MASK_TRIPLE
    } else {
        0x00
    };
    if config().stem_mutes_mic && app(|a| a.mic_capturing.get() || a.recording.get()) {
        mask |= AAP_STEM_MASK_SINGLE;
    }
    let packet = aap_build_control_cmd(AAP_CTRL_STEM_PRESSES, &[mask]);
    link_send_data(&packet);
}

fn on_link_connected(address: &str, name: &str) {
    with_device(|d| d.session_started(address, name));
    /* Once announced: clients tell a reconnection by it */
    if let Some(t) = tipi() {
        t.link_opened();
    }
    if let Some(r) = relink() {
        r.link_opened();
    }
    if let Some(c) = controls() {
        c.send_saved_settings(address);
    }
    if config().stem_track_controls || app(|a| a.recording.get()) {
        send_stem_presses();
    }
    /* Before the source is back: a recording going on turns it off again */
    if let Some(c) = controls() {
        c.restore_ca();
    }
    hd_mic_name_changed();
    hd_mic_set_connected(true);
    /* Not the case of these AirPods */
    if !connected_are_watched() {
        on_case_battery(-1, false);
    }
}

/* ============================================================================
 * BlueZ callbacks
 * ========================================================================== */

/// This computer's address, to tell its own audio source from another
/// device's
fn on_adapter_address_ready(result: Result<glib::Variant, glib::Error>) {
    let Ok(result) = result else {
        return;
    };
    if let Some(address) = result
        .child_value(0)
        .as_variant()
        .and_then(|v| v.str().map(str::to_owned))
    {
        state().borrow_mut().host_address = address;
    }
}

fn read_adapter_address(adapter_path: Option<&str>) {
    let Some(adapter_path) = adapter_path else {
        return;
    };
    let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return;
    };
    bus.call(
        Some("org.bluez"),
        adapter_path,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&("org.bluez.Adapter1", "Address").to_variant()),
        Some(glib::VariantTy::new("(v)").unwrap()),
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
        on_adapter_address_ready,
    );
}

/// g_path_get_dirname, for an object path
fn path_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    }
}

fn on_bluez_device_connected(device: &BluezDeviceInfo) {
    let name = device.name.as_deref().unwrap_or("(null)");
    let address = device.address.as_deref().unwrap_or("(null)");
    info!("BlueZ: AirPods connected - {} ({})", name, address);
    /* The adapter the AirPods use is the one to scan on */
    let adapter_path = (!device.object_path.is_empty()).then(|| path_dirname(&device.object_path));
    if let Some(ac) = autoconnect() {
        ac.set_airpods_connected(true, adapter_path.as_deref());
    }
    app(|a| *a.adapter_path.borrow_mut() = adapter_path.clone());
    read_adapter_address(adapter_path.as_deref());
    if let Some(t) = link_trace() {
        t.set_device(Some(&device.object_path));
    }
    app(|a| *a.device_path.borrow_mut() = Some(device.object_path.clone()));

    if let Some(l) = link() {
        l.device_connected(
            device.address.as_deref().unwrap_or(""),
            device.name.as_deref().unwrap_or(""),
        );
    }
}

fn on_bluez_device_disconnected(device: &BluezDeviceInfo) {
    info!(
        "BlueZ: AirPods disconnected - {} ({})",
        device.name.as_deref().unwrap_or("(null)"),
        device.address.as_deref().unwrap_or("(null)")
    );
    if let Some(l) = link() {
        l.device_disconnected();
    }
    if let Some(ac) = autoconnect() {
        ac.set_airpods_connected(false, None);
    }
    if let Some(r) = relink() {
        r.link_closed();
    }
}

/* ============================================================================
 * D-Bus methods about the service itself
 * ========================================================================== */

fn on_set_ear_pause_mode(mode: i32) {
    info!("Setting ear pause mode to {}", mode);

    /* Update state */
    state().borrow_mut().ear_pause_mode = mode;

    /* Update media control */
    if let Some(m) = media() {
        m.set_ear_pause_mode(EarPauseMode::from_i32(mode));
    }

    /* Save to config file */
    update_config(|c| c.ear_pause_mode = mode);

    /* Notify property change */
    emit_properties_changed("EarPauseMode");
}

fn on_set_auto_connect(enabled: bool) {
    update_config(|c| c.auto_connect = enabled);
    if let Some(d) = dbus() {
        d.set_auto_connect(enabled);
    }
    if let Some(ac) = autoconnect() {
        ac.set_enabled(enabled);
    }
}

fn on_set_stem_track_controls(enabled: bool) {
    update_config(|c| c.stem_track_controls = enabled);
    if let Some(d) = dbus() {
        d.set_stem_track_controls(enabled);
    }
    if link_connected() {
        send_stem_presses();
    }
}

/// Protocol experiments without stopping the service (research mode only)
fn research_send(data: &[u8]) -> bool {
    let research = config().research_log;
    let connected = link_connected();
    if !research || data.is_empty() || !connected {
        info!(
            "Research: not sending (research mode {}, {} bytes, connected {})",
            research as i32,
            data.len(),
            connected as i32
        );
        return false;
    }

    let hex: Vec<String> = data.iter().map(|b| format!("{:02X}", b)).collect();
    info!("Research: sending {}", hex.join(" "));
    link_send_data(data)
}

/// Like a Mac starting to play: have the AirPods switch to this computer
fn claim_audio() -> bool {
    if !link_connected() {
        return false;
    }

    let packet = aap_build_control_cmd(AAP_CTRL_OWNS_CONNECTION, &[0x01]);
    info!("Asking the AirPods to play from this computer");
    if !link_send_data(&packet) {
        return false;
    }
    /* The request alone doesn't move them: playing here does */
    if let Some(h) = handoff() {
        h.use_here();
    }
    true
}

fn tipi_send(data: &[u8]) -> bool {
    link_connected() && link_send_data(data)
}

fn tipi_relink() {
    /* Connected seconds ago: no need to let them settle */
    if let Some(r) = relink() {
        r.start_now(1);
    }
}

fn on_airpods_disconnected(result: Result<glib::Variant, glib::Error>) {
    if let Err(error) = result {
        info!("Disconnect the AirPods failed: {}", error.message());
    }
    if let Some(r) = relink() {
        r.disconnect_done();
    }
}

fn on_airpods_connected(connected: bool, error: Option<&str>) {
    if !connected {
        info!("Connect the AirPods failed: {}", error.unwrap_or("(null)"));
    }
    if let Some(r) = relink() {
        r.connect_done(connected);
    }
}

/// Device1.Connect or Disconnect on the AirPods used last
fn connect_airpods() {
    if let Some(path) = app(|a| a.device_path.borrow().clone()) {
        bluez_device_connect(&path, on_airpods_connected);
    }
}

fn on_connect_requested(connected: bool, error: Option<&str>) {
    if !connected {
        info!(
            "Connecting the AirPods on request failed: {}",
            error.unwrap_or("(null)")
        );
    }
}

/// Asked by the user (the proximity card)
fn connect_on_request() -> bool {
    /* The ones seen nearby: app.device_path is only known once AirPods have
     * connected since the service started */
    let address = autoconnect().and_then(|ac| ac.get_address());
    let Some(address) = address else {
        return false;
    };
    if state().borrow().connected {
        return false;
    }
    info!("Connecting the AirPods on request");
    let path = nearby_device_path(&address);
    bluez_device_connect(&path, on_connect_requested);
    true
}

fn disconnect_airpods() {
    let Some(path) = app(|a| a.device_path.borrow().clone()) else {
        return;
    };
    let Ok(bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return;
    };
    bus.call(
        Some("org.bluez"),
        &path,
        "org.bluez.Device1",
        "Disconnect",
        None,
        None,
        gio::DBusCallFlags::NONE,
        30000,
        gio::Cancellable::NONE,
        on_airpods_disconnected,
    );
}

fn update_reconnecting() {
    let reconnecting = app(|a| a.tipi_reconnecting.get() || a.relink_reconnecting.get());
    if let Some(d) = dbus() {
        d.set_reconnecting(reconnecting);
    }
}

fn tipi_reconnecting(reconnecting: bool) {
    app(|a| a.tipi_reconnecting.set(reconnecting));
    update_reconnecting();
}

fn relink_reconnecting(reconnecting: bool) {
    app(|a| a.relink_reconnecting.set(reconnecting));
    update_reconnecting();
}

/// The HD microphone's source stays away this long after the AirPods
/// dropped while it recorded
const HD_MIC_PAUSE_S: u32 = 5 * 60;

fn hd_mic_pause_over() {
    app(|a| a.hd_mic_pause_id.borrow_mut().take());
    info!("HD microphone: back after the pause");
    hd_mic_set_enabled(config().hd_mic);
}

fn on_link_closed(left: bool, timeout: bool) {
    if let Some(t) = tipi() {
        t.link_closed(left);
    }

    /* The AirPods sometimes stop answering while their microphone streams,
     * and again at each reconnection while the application still records:
     * the source goes away for a while, the application falls back to
     * another microphone. Recording until shortly before counts: BlueZ
     * declares them gone seconds after they stopped answering (6 s seen). */
    let recorded = app(|a| {
        a.mic_capturing.get()
            || glib::monotonic_time() - a.mic_capture_end_us.get() < 10 * 1_000_000
    });
    let paused = app(|a| a.hd_mic_pause_id.borrow().is_some());
    if timeout && recorded && hd_mic_present() && config().hd_mic && !paused {
        info!(
            "HD microphone: the AirPods stopped answering while it recorded, away for {} minutes",
            HD_MIC_PAUSE_S / 60
        );
        hd_mic_set_enabled(false);
        let id = glib::timeout_add_seconds_local_once(HD_MIC_PAUSE_S, hd_mic_pause_over);
        app(|a| *a.hd_mic_pause_id.borrow_mut() = Some(id));
    }
}

fn handoff_pause_players() {
    if let Some(m) = media() {
        m.pause_for_handoff();
    }
}

fn handoff_resume_players() {
    if let Some(m) = media() {
        m.resume_handoff();
    }
}

fn handoff_restart_audio(how: HandoffRestart) {
    let mode = match how {
        HandoffRestart::Streams => "streams",
        HandoffRestart::Output => "output",
        HandoffRestart::Any => "any",
    };
    audio_route_restart(device_address().as_deref(), mode);
}

fn on_set_recording(recording: bool) {
    app(|a| a.recording.set(recording));
    if state().borrow().connected {
        send_stem_presses();
    }
}

fn on_set_hd_mic(enabled: bool) {
    update_config(|c| c.hd_mic = enabled);
    app(|a| take_source(&a.hd_mic_pause_id));
    hd_mic_set_enabled(enabled);
    if let Some(d) = dbus() {
        d.set_hd_mic(hd_mic_present(), enabled);
    }
}

fn on_set_apple_handoff(enabled: bool) {
    let changed = enabled != config().apple_handoff;
    if let Some(h) = handoff() {
        h.set_enabled(enabled);
    }
    if let Some(t) = tipi() {
        t.set_enabled(enabled);
    }

    update_config(|c| c.apple_handoff = enabled);
    if let Some(d) = dbus() {
        d.set_apple_handoff(enabled);
    }
    if let Some(i) = apple_identity() {
        i.set_enabled(enabled);
    }
    send_smart_routing_info();

    /* The AirPods read the new identity at the second connection after
     * the change. Turned off, nothing to do: they keep this computer next
     * to the other device until they go back in their case, reconnecting
     * or not */
    if changed && enabled && link_connected() {
        if let Some(r) = relink() {
            r.start(2);
        }
    }
}

/* ============================================================================
 * Signal handlers
 * ========================================================================== */

fn quit_main_loop() {
    if let Some(main_loop) = app(|a| a.main_loop.borrow().clone()) {
        main_loop.quit();
    }
}

/* ============================================================================
 * Main
 * ========================================================================== */

/// Dropped in the order of C's cleanup(). Each object is taken out of its
/// cell first and dropped after the borrow is released, as its teardown may
/// call back here.
fn cleanup() {
    app(|a| a.stopping.set(true));
    info!("Cleaning up...");

    drop(app(|a| a.battery_provider.take()));
    drop(app(|a| a.apple_identity.take()));
    drop(app(|a| a.handoff.take()));
    drop(app(|a| a.link_trace.take()));
    drop(app(|a| a.tipi.take()));
    drop(app(|a| a.relink.take()));
    app(|a| a.device_path.take());
    app(|a| a.adapter_path.take());
    drop(app(|a| a.sleep_pause.take()));
    #[cfg(feature = "hd-mic")]
    drop(app(|a| a.hd_mic.take()));
    app(|a| take_source(&a.hd_mic_output_id));
    app(|a| take_source(&a.hd_mic_pause_id));
    drop(app(|a| a.autoconnect.take()));

    with_device(|d| d.finish());

    if let Some(c) = app(|a| a.controls.take()) {
        c.cleanup();
        drop(c);
    }
    drop(app(|a| a.link.take()));

    drop(app(|a| a.bluez_monitor.take()));

    /* The Device holds the D-Bus service and the media control too */
    drop(app(|a| a.device.take()));

    if let Some(d) = app(|a| a.dbus_service.take()) {
        d.stop();
    }

    drop(app(|a| a.media_control.take()));

    state().borrow_mut().cleanup();

    app(|a| a.main_loop.take());
}

fn init_logging() {
    /* journald adds the time */
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp(None)
        .init();
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        if args[1] == "--version" {
            println!(
                "rustpods {} (port of earport-daemon {})",
                env!("CARGO_PKG_VERSION"),
                EARPORT_VERSION
            );
            return 0;
        }
        println!(
            "Usage: {} [--version]\n\
             AirPods integration service, started by systemd or D-Bus.",
            args[0]
        );
        return if args[1] == "--help" { 0 } else { 1 };
    }

    init_logging();
    info!(
        "rustpods {} (EarPort Daemon {}) starting...",
        env!("CARGO_PKG_VERSION"),
        EARPORT_VERSION
    );

    /* Load configuration */
    let cfg = config_load();
    research_set_enabled(cfg.research_log);
    app(|a| *a.config.borrow_mut() = cfg);

    /* State: initialised with App */

    /* Create main loop */
    let main_loop = glib::MainLoop::new(None, false);
    app(|a| *a.main_loop.borrow_mut() = Some(main_loop.clone()));

    /* Set up signal handlers */
    glib_unix::unix_signal_add_local(libc::SIGINT, || {
        info!("Received SIGINT, shutting down...");
        quit_main_loop();
        ControlFlow::Break
    });
    glib_unix::unix_signal_add_local(libc::SIGTERM, || {
        info!("Received SIGTERM, shutting down...");
        quit_main_loop();
        ControlFlow::Break
    });

    /* Create D-Bus service */
    let Some(dbus_service) = DbusService::new(state()) else {
        error!("Failed to create D-Bus service");
        cleanup();
        return 1;
    };
    app(|a| *a.dbus_service.borrow_mut() = Some(dbus_service.clone()));

    dbus_service.set_service_callbacks(DbusServiceCallbacks {
        ear_pause_mode: Some(Box::new(on_set_ear_pause_mode)),
        auto_connect: Some(Box::new(on_set_auto_connect)),
        stem_track_controls: Some(Box::new(on_set_stem_track_controls)),
        apple_handoff: Some(Box::new(on_set_apple_handoff)),
        hd_mic: Some(Box::new(on_set_hd_mic)),
        recording: Some(Box::new(on_set_recording)),
        claim_audio: Some(Box::new(claim_audio)),
        connect: Some(Box::new(connect_on_request)),
        research_send: Some(Box::new(research_send)),
    });
    dbus_service.set_auto_connect(cfg.auto_connect);
    dbus_service.set_stem_track_controls(cfg.stem_track_controls);
    dbus_service.set_apple_handoff(cfg.apple_handoff);

    if !dbus_service.start() {
        error!("Failed to start D-Bus service");
        cleanup();
        return 1;
    }

    /* Create media control for MPRIS integration */
    let media_control = MediaControl::new().map(Rc::new);
    match &media_control {
        None => warn!("Failed to create media control (MPRIS pause/resume disabled)"),
        Some(m) => {
            /* Load ear pause mode from config */
            state().borrow_mut().ear_pause_mode = cfg.ear_pause_mode;
            m.set_ear_pause_mode(EarPauseMode::from_i32(cfg.ear_pause_mode));
            info!(
                "Media control enabled (ear_pause_mode={})",
                cfg.ear_pause_mode
            );
            m.set_playback_started_callback(Some(Box::new(on_playback_started)));
            m.set_paused_for_sleep_callback(Some(Box::new(on_paused_for_sleep)));
        }
    }
    app(|a| *a.media_control.borrow_mut() = media_control.clone());

    let device = Device::new(state(), dbus_service.clone(), media_control);
    app(|a| *a.device.borrow_mut() = Some(device));
    let autoconnect = Rc::new(AutoConnect::new(
        cfg.auto_connect,
        Some(Box::new(on_nearby_battery)),
        Some(Box::new(on_case_battery)),
    ));
    autoconnect.set_in_use_callback(Some(Box::new(computer_in_use)));
    app(|a| *a.autoconnect.borrow_mut() = Some(autoconnect.clone()));
    let battery_provider = BatteryProvider::new().map(Rc::new);
    app(|a| *a.battery_provider.borrow_mut() = battery_provider);
    let apple_identity = AppleIdentity::new().map(Rc::new);
    if let Some(i) = &apple_identity {
        i.set_enabled(cfg.apple_handoff);
    }
    app(|a| *a.apple_identity.borrow_mut() = apple_identity);
    let handoff = Rc::new(Handoff::new(HandoffCallbacks {
        pause_players: Box::new(handoff_pause_players),
        resume_players: Box::new(handoff_resume_players),
        restart_audio: Box::new(handoff_restart_audio),
    }));
    app(|a| *a.handoff.borrow_mut() = Some(handoff.clone()));
    let link_trace = LinkTrace::new().map(Rc::new);
    app(|a| *a.link_trace.borrow_mut() = link_trace.clone());
    let tipi = Rc::new(Tipi::new(TipiCallbacks {
        send: Box::new(tipi_send),
        reconnect: Box::new(connect_airpods),
        reconnecting: Some(Box::new(tipi_reconnecting)),
        relink: Box::new(tipi_relink),
    }));
    app(|a| *a.tipi.borrow_mut() = Some(tipi.clone()));
    tipi.set_enabled(cfg.apple_handoff);
    if let Some(t) = &link_trace {
        t.set_closed_callback(on_link_closed);
    }
    let relink = Rc::new(Relink::new(RelinkCallbacks {
        disconnect: Box::new(disconnect_airpods),
        connect: Box::new(connect_airpods),
        reconnecting: Some(Box::new(relink_reconnecting)),
    }));
    app(|a| *a.relink.borrow_mut() = Some(relink));
    handoff.set_enabled(cfg.apple_handoff);
    /* Known before the first audio source arrives; refreshed on connection */
    read_adapter_address(Some("/org/bluez/hci0"));

    let link = Rc::new(AapLink::new(AapLinkCallbacks {
        connected: Box::new(on_link_connected),
        disconnected: Box::new(on_link_disconnected),
        packet: Box::new(on_link_packet),
    }));
    app(|a| *a.link.borrow_mut() = Some(link.clone()));
    let controls = app(|a| {
        let device = a.device.borrow();
        Rc::new(Controls::new(device.as_ref().unwrap(), link, &dbus_service))
    });
    controls.set_setting_sent_callback(Some(Box::new(on_setting_sent)));
    controls.set_display_name_changed_callback(Some(Box::new(hd_mic_name_changed)));
    app(|a| *a.controls.borrow_mut() = Some(controls));

    let sleep_pause = Rc::new(SleepPause::new(SleepPauseCallbacks {
        send: Box::new(link_send),
        is_enabled: Box::new(sleep_is_enabled),
        idle_ms: Box::new(sleep_idle_ms),
        pause_media: Box::new(sleep_pause_media),
    }));
    app(|a| *a.sleep_pause.borrow_mut() = Some(sleep_pause));
    #[cfg(feature = "hd-mic")]
    {
        let hd_mic = HdMic::new(HdMicCallbacks {
            send: Box::new(link_send),
            capture_changed: Box::new(hd_mic_capture_changed),
        })
        .map(Rc::new);
        app(|a| *a.hd_mic.borrow_mut() = hd_mic);
    }
    #[cfg(not(feature = "hd-mic"))]
    let _ = hd_mic_capture_changed;
    hd_mic_set_enabled(cfg.hd_mic);
    dbus_service.set_hd_mic(hd_mic_present(), cfg.hd_mic);

    /* Create BlueZ monitor */
    let Some(bluez_monitor) = BluezMonitor::new() else {
        error!("Failed to create BlueZ monitor");
        cleanup();
        return 1;
    };

    bluez_monitor.set_connected_callback(on_bluez_device_connected);
    bluez_monitor.set_disconnected_callback(on_bluez_device_disconnected);

    if !bluez_monitor.start() {
        error!("Failed to start BlueZ monitor");
        app(|a| *a.bluez_monitor.borrow_mut() = Some(bluez_monitor));
        cleanup();
        return 1;
    }
    app(|a| *a.bluez_monitor.borrow_mut() = Some(bluez_monitor));

    /* Check for already connected devices. The monitor stays borrowed
     * (shared): its callback reaches every object but the monitor itself. */
    app(|a| {
        if let Some(m) = a.bluez_monitor.borrow().as_ref() {
            m.check_existing_devices();
        }
    });
    autoconnect.start();
    drop(autoconnect);
    drop(handoff);
    drop(tipi);
    drop(link_trace);

    info!("rustpods running. Press Ctrl+C to quit.");

    /* Run main loop */
    main_loop.run();

    /* Cleanup */
    cleanup();

    info!("rustpods stopped.");
    0
}
