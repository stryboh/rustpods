//! Port of daemon/src/audio_route.c
//!
//! Gets this computer's sound back to the AirPods after another device had
//! them. While an Apple device plays, the AirPods stop this computer's
//! stream and PipeWire leaves the AirPods output in error; a stream still
//! playing stays silent until it is recreated. Moving the streams to a muted
//! output and straight back restarts it: the AirPods then switch back to
//! this computer, as when a Mac starts playing.
//!
//! Done with pactl (PipeWire's PulseAudio tools), so that the service needs
//! nothing more; without it, the sound just doesn't come back on its own.

use log::{info, warn};
use std::cell::Cell;
use std::ffi::OsStr;

/// $1: the address as in PipeWire's sink names ("AC_07_75_F0_31_02"),
/// $2: "streams", "output" or "any" (see audio_route_restart). Exit status: 0
/// restarted, 2 no AirPods output, 3 nothing playing to it, 4 no muted output.
/// The streams move to the muted output, so nothing plays on the speakers
/// meanwhile.
/// $3: the same address with colons: WirePlumber 0.5 names the AirPods output
/// "bluez_output.AC:07:75:F0:31:02" (a filter in front of the Bluetooth node),
/// older versions "bluez_output.AC_07_75_F0_31_02.1".
///
/// Restarting the output: with an A2DP profile active, the card goes to "off"
/// and back (WirePlumber 0.5's filter sink can be suspended while the
/// Bluetooth transport underneath stays idle, silent); the streams wait on
/// the muted output meanwhile. Otherwise the sink is suspended and resumed.
const RESTART_SCRIPT: &str = r#"name=$1 mode=$2 address=$3
find_sink() {
  pactl list sinks short | awk -v p="bluez_output.$name." -v q="bluez_output.$address" 'index($2, p) == 1 || $2 == q || index($2, q ".") == 1 { print $1; exit }'
}
sink=$(find_sink)
[ -n "$sink" ] || exit 2
restart_output() {
  card="bluez_card.$name"
  profile=$(pactl list cards | awk -v c="$card" '/^\tName: / { on = ($2 == c) } on && /^\tActive Profile: / { print $3; exit }')
  case "$profile" in
  a2dp*)
    inputs=$(pactl list sink-inputs | awk -v s="$sink" '/^Sink Input #/ { id = substr($3, 2) } /^\tSink: / { if ($2 == s) print id }')
    module=$(pactl load-module module-null-sink sink_name=earport_handoff sink_properties=device.description=EarPort) || exit 4
    for i in $inputs; do pactl move-sink-input "$i" earport_handoff; done
    pactl set-card-profile "$card" off && sleep 0.5 && pactl set-card-profile "$card" "$profile"
    ok=$?
    for n in 1 2 3 4 5 6 7 8 9 10; do
      sink=$(find_sink)
      [ -n "$sink" ] && break
      sleep 0.3
    done
    [ -n "$sink" ] && for i in $inputs; do pactl move-sink-input "$i" "$sink"; done
    sleep 0.3
    pactl unload-module "$module"
    [ $ok = 0 ] && [ -n "$sink" ] || exit 4
    ;;
  *)
    pactl suspend-sink "$sink" 1 && sleep 0.5 && pactl suspend-sink "$sink" 0 || exit 4
    ;;
  esac
  exit 0
}
[ "$2" = output ] && restart_output
inputs=$(pactl list sink-inputs | awk -v s="$sink" '/^Sink Input #/ { id = substr($3, 2) } /^\tSink: / { on = ($2 == s) } /^\tCorked: no/ { if (on) print id }')
if [ -z "$inputs" ]; then
  [ "$2" = any ] && restart_output
  exit 3
fi
module=$(pactl load-module module-null-sink sink_name=earport_handoff sink_properties=device.description=EarPort) || exit 4
sleep 0.3
for i in $inputs; do pactl move-sink-input "$i" earport_handoff; done
sleep 0.3
for i in $inputs; do pactl move-sink-input "$i" "$sink"; done
sleep 0.5
pactl unload-module "$module"
"#;

thread_local! {
    static RUNNING: Cell<bool> = const { Cell::new(false) };
}

fn on_restart_done(proc: &gio::Subprocess, res: Result<(), glib::Error>) {
    RUNNING.with(|r| r.set(false));
    if let Err(error) = res {
        warn!("Could not restart the AirPods audio: {}", error.message());
        return;
    }

    match proc.exit_status() {
        0 => info!("Restarted the sound playing to the AirPods"),
        2 | 3 => info!("Nothing playing to the AirPods to restart"),
        _ => info!("Could not restart the AirPods audio (pactl missing or failing)"),
    }
}

/// Restart the sound to the AirPods with this address (asynchronous, at most
/// one at a time). mode: "streams" restarts the streams playing to them, if
/// any; "output" restarts their output (card profile off and back, or a
/// suspend; after an early restart,
/// PipeWire may take it for playing while the AirPods still play from
/// elsewhere); "any": the streams, or the output when nothing plays.
/// `None` address (C NULL): nothing.
pub fn audio_route_restart(airpods_address: Option<&str>, mode: &str) {
    let Some(address) = airpods_address else {
        return;
    };
    if RUNNING.with(|r| r.get()) {
        return;
    }

    let name = address.replace(':', "_");

    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
    );
    // pactl output is parsed: untranslated
    launcher.setenv("LC_ALL", "C", true);
    let argv: [&OsStr; 7] = [
        OsStr::new("sh"),
        OsStr::new("-c"),
        OsStr::new(RESTART_SCRIPT),
        OsStr::new("earport-audio-route"),
        OsStr::new(&name),
        OsStr::new(mode),
        OsStr::new(address),
    ];
    let proc = match launcher.spawn(&argv) {
        Ok(proc) => proc,
        Err(error) => {
            warn!("Could not restart the AirPods audio: {}", error.message());
            return;
        }
    };

    RUNNING.with(|r| r.set(true));
    info!("Restarting the sound to the AirPods ({mode})");
    let p = proc.clone();
    proc.wait_async(None::<&gio::Cancellable>, move |res| {
        on_restart_done(&p, res)
    });
}
