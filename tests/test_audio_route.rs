//! Port of daemon/tests/test_audio_route.c: the sound restart script, run
//! for real against a fake pactl (canned sink and stream lists, actions
//! logged) and a sleep that doesn't wait, both first in PATH.
//!
//! The cases share global state (PATH, the "one at a time" flag, the log
//! capture), so they run in sequence from one #[test].

use rustpods::audio_route::audio_route_restart;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const AIRPODS: &str = "00:00:00:00:00:0A";

const FAKE_PACTL: &str = "#!/bin/sh\n\
case \"$1\" in\n\
list) case \"$2\" in\n  \
sinks) cat \"$FAKE_PACTL_DIR/sinks\";;\n  \
cards) cat \"$FAKE_PACTL_DIR/cards\" 2>/dev/null;;\n  \
*) cat \"$FAKE_PACTL_DIR/inputs\";;\n  \
esac;;\n\
load-module) echo \"$*\" >> \"$FAKE_PACTL_DIR/log\"\n  \
[ -e \"$FAKE_PACTL_DIR/fail-load\" ] && exit 1; echo 42;;\n\
*) echo \"$*\" >> \"$FAKE_PACTL_DIR/log\";;\n\
esac\n";

/// pactl list sinks short: the AirPods (7), another pair (8), speakers
const SINKS: &str =
    "1\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n\
7\tbluez_output.00_00_00_00_00_0A.1\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n\
8\tbluez_output.00_00_00_00_00_0B.1\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n";

/// pactl list sink-inputs: playing (20) and paused (21) on the AirPods,
/// playing on the speakers (22) and on a sink whose id starts the same (23)
const INPUTS: &str = "Sink Input #20\n\tDriver: PipeWire\n\tSink: 7\n\tCorked: no\n\n\
Sink Input #21\n\tDriver: PipeWire\n\tSink: 7\n\tCorked: yes\n\n\
Sink Input #22\n\tDriver: PipeWire\n\tSink: 1\n\tCorked: no\n\n\
Sink Input #23\n\tDriver: PipeWire\n\tSink: 77\n\tCorked: no\n";

const PAUSED_ONLY: &str = "Sink Input #21\n\tDriver: PipeWire\n\tSink: 7\n\tCorked: yes\n\n\
Sink Input #22\n\tDriver: PipeWire\n\tSink: 1\n\tCorked: no\n";

// Log capture (C: g_log_set_handler for messages and warnings)
static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;
impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{}: {}", r.level(), r.args());
            MESSAGES.lock().unwrap().push(r.args().to_string());
        }
    }
    fn flush(&self) {}
}
static CAPTURE: Capture = Capture;

fn messages_len() -> usize {
    MESSAGES.lock().unwrap().len()
}

fn logged(prefix: &str) -> bool {
    MESSAGES
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.starts_with(prefix))
}

struct Env {
    dir: PathBuf,
}

impl Env {
    fn write_file(&self, name: &str, contents: &str) {
        std::fs::write(self.dir.join(name), contents).unwrap();
    }

    fn setup(&self, sinks: &str, inputs: &str, fail_load: bool) {
        self.write_file("sinks", sinks);
        self.write_file("inputs", inputs);
        self.write_file("log", "");
        if fail_load {
            self.write_file("fail-load", "");
        } else {
            let _ = std::fs::remove_file(self.dir.join("fail-load"));
        }
        MESSAGES.lock().unwrap().clear();
    }

    /// Runs the restart to its end; returns the pactl actions
    fn restart(&self, mode: &str) -> String {
        audio_route_restart(Some(AIRPODS), mode);
        let ctx = glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(5);
        while !logged("Restarted")
            && !logged("Nothing playing")
            && !logged("Could not")
            && Instant::now() < end
        {
            ctx.iteration(false);
        }
        std::fs::read_to_string(self.dir.join("log")).unwrap()
    }
}

/// The streams playing to the AirPods go through a muted output and back,
/// the others stay
fn streams(env: &Env) {
    env.setup(SINKS, INPUTS, false);
    let actions = env.restart("streams");
    assert!(logged("Restarted the sound playing to the AirPods"));
    assert_eq!(
        actions,
        "load-module module-null-sink sink_name=earport_handoff \
         sink_properties=device.description=EarPort\n\
         move-sink-input 20 earport_handoff\n\
         move-sink-input 20 7\n\
         unload-module 42\n"
    );
}

/// WirePlumber 0.5 names the output "bluez_output.<address with colons>"
/// (a filter in front of the Bluetooth node): still found
fn colon_naming(env: &Env) {
    env.setup(
        "1\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n\
7\tbluez_output.00:00:00:00:00:0A\tPipeWire\tfloat32le 2ch 48000Hz\tRUNNING\n\
8\tbluez_output.00:00:00:00:00:0B\tPipeWire\tfloat32le 2ch 48000Hz\tRUNNING\n",
        INPUTS,
        false,
    );
    let actions = env.restart("output");
    assert!(logged("Restarted the sound playing to the AirPods"));
    assert_eq!(actions, "suspend-sink 7 1\nsuspend-sink 7 0\n");
}

/// With an A2DP profile, the card goes off and back, its streams (playing
/// or paused) waiting on the muted output
fn profile_toggle(env: &Env) {
    env.setup(SINKS, INPUTS, false);
    env.write_file(
        "cards",
        "Card #3\n\tName: bluez_card.00_00_00_00_00_0B\n\tActive Profile: a2dp-sink\n\
Card #4\n\tName: bluez_card.00_00_00_00_00_0A\n\tActive Profile: a2dp-sink-aac\n",
    );
    let actions = env.restart("output");
    let _ = std::fs::remove_file(env.dir.join("cards"));
    assert!(logged("Restarted the sound playing to the AirPods"));
    assert_eq!(
        actions,
        "load-module module-null-sink sink_name=earport_handoff \
         sink_properties=device.description=EarPort\n\
         move-sink-input 20 earport_handoff\n\
         move-sink-input 21 earport_handoff\n\
         set-card-profile bluez_card.00_00_00_00_00_0A off\n\
         set-card-profile bluez_card.00_00_00_00_00_0A a2dp-sink-aac\n\
         move-sink-input 20 7\n\
         move-sink-input 21 7\n\
         unload-module 42\n"
    );
}

/// Nothing to restart: no AirPods output, or nothing playing to it
fn nothing_playing(env: &Env) {
    env.setup(
        "1\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n",
        INPUTS,
        false,
    );
    let no_output = env.restart("any");
    assert!(logged("Nothing playing to the AirPods"));
    assert_eq!(no_output, "");

    env.setup(SINKS, PAUSED_ONLY, false);
    let paused = env.restart("streams");
    assert!(logged("Nothing playing to the AirPods"));
    assert_eq!(paused, "");
}

/// The output itself: asked for, or when no stream plays ("any")
fn output(env: &Env) {
    env.setup(SINKS, INPUTS, false);
    let asked = env.restart("output");
    assert!(logged("Restarted"));
    assert_eq!(asked, "suspend-sink 7 1\nsuspend-sink 7 0\n");

    env.setup(SINKS, PAUSED_ONLY, false);
    let nothing_playing = env.restart("any");
    assert!(logged("Restarted"));
    assert_eq!(nothing_playing, "suspend-sink 7 1\nsuspend-sink 7 0\n");
}

/// No muted output to go through: given up, streams left alone
fn load_fails(env: &Env) {
    env.setup(SINKS, INPUTS, true);
    let actions = env.restart("streams");
    assert!(logged(
        "Could not restart the AirPods audio (pactl missing or failing)"
    ));
    assert!(!actions.contains("move-sink-input"));
}

/// One at a time; no address, nothing
fn one_at_a_time(env: &Env) {
    env.setup(SINKS, INPUTS, false);
    audio_route_restart(None, "streams");
    assert_eq!(messages_len(), 0);

    audio_route_restart(Some(AIRPODS), "streams");
    let actions = env.restart("output");
    assert!(!actions.contains("suspend-sink"));
    let starts = MESSAGES
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.starts_with("Restarting the sound"))
        .count();
    assert_eq!(starts, 1);
}

fn make_exec(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn audio_route() {
    log::set_logger(&CAPTURE).unwrap();
    log::set_max_level(log::LevelFilter::Info);

    let tmp = tempfile::Builder::new()
        .prefix("earport-audio-route-")
        .tempdir()
        .unwrap();
    let env = Env {
        dir: tmp.path().to_path_buf(),
    };
    env.write_file("pactl", FAKE_PACTL);
    env.write_file("sleep", "#!/bin/sh\n");
    make_exec(&env.dir.join("pactl"));
    make_exec(&env.dir.join("sleep"));
    let path = format!(
        "{}:{}",
        env.dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    std::env::set_var("PATH", path);
    std::env::set_var("FAKE_PACTL_DIR", &env.dir);

    streams(&env);
    colon_naming(&env);
    nothing_playing(&env);
    output(&env);
    profile_toggle(&env);
    load_fails(&env);
    one_at_a_time(&env);
}
