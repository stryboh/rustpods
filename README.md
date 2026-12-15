# rustpods

AirPods daemon for Linux (DEMO EDIT): a Rust port of the daemon of
[EarPort](https://github.com/Anoryth/earport). It keeps EarPort's D-Bus interface
(`io.github.anoryth.EarPort`) and config files (`~/.config/earport/`), so EarPort's
clients work with it unchanged.

Features: battery, noise control modes, Conversation Awareness, ear-detection pause,
stem controls, iPhone <-> Linux handoff, and an "HD microphone". The HD microphone
takes the AirPods' AAC-ELD stream over Apple's channel, so music stays in A2DP
quality while an application records.

## Install

Needs BlueZ, PipeWire (with its PulseAudio server) and `pactl`. `pactl` gets the sound
back after the iPhone had the AirPods.

### Release binary (any x86-64 distro, glibc 2.35+)

    curl -LO https://github.com/stryboh/rustpods/releases/latest/download/rustpods-x86_64-linux.tar.gz
    tar -xf rustpods-x86_64-linux.tar.gz
    rustpods-x86_64-linux/install.sh

Runtime packages, if missing:

- Ubuntu/Debian: `sudo apt install pipewire-pulse pulseaudio-utils bluez`
- Arch, CachyOS, EndeavourOS, Manjaro: `sudo pacman -S --needed pipewire-pulse libpulse bluez bluez-utils`

### From source

Build dependencies:

- Ubuntu/Debian: `sudo apt install cargo build-essential nasm curl xz-utils pkg-config libglib2.0-dev libdbus-1-dev libpipewire-0.3-dev libclang-dev`
- Arch and derivatives: `sudo pacman -S --needed rust base-devel nasm curl clang pkgconf glib2 dbus pipewire`

Ubuntu 24.04's `cargo` may be too old for the dependencies. If the build complains about the
Rust version, install Rust with [rustup](https://rustup.rs) instead. Then:

    ./install.sh

### Start it

`install.sh` installs into `~/.local` (binary, systemd user unit, D-Bus activation file) and
starts nothing. Only one AirPods daemon can use the AirPods at a time, so stop librepods or
EarPort's daemon first if you run one. Then:

    systemctl --user enable --now rustpods.service
    journalctl --user -u rustpods -f

Pair the AirPods once with your desktop's Bluetooth settings or `bluetoothctl`.

#### iPhone and this computer together

`apple_handoff` (on by default) presents this computer to the AirPods as an Apple device.
The AirPods then keep both the iPhone and this computer connected and switch between them.
With it off, they treat the computer as an ordinary Bluetooth device and drop it as soon as
the iPhone connects (`Socket error or hangup`, `Connection terminated by remote user` in
the log).

The setting lives in `~/.config/earport/daemon.conf`, which rustpods writes on first start.
A file written by an older release keeps `apple_handoff=false`, so turn it on by hand:

    sed -i 's/^apple_handoff=false/apple_handoff=true/' ~/.config/earport/daemon.conf
    systemctl --user restart rustpods

rustpods reconnects the AirPods once so they read the new identity. Connect the iPhone and
the log should list both hosts:

    AirPods hosts (state 0): other device status 2 ..., this computer status 2 ...

The HD microphone's AAC decoder comes from `scripts/ffmpeg-static.sh`. It builds a minimal
FFmpeg from a pinned, checksummed source tarball, with only the AAC decoder, and the
binary links it statically. System FFmpeg upgrades don't affect it.

On Arch, PipeWire already includes the AAC Bluetooth codec for music. Ubuntu's
PipeWire doesn't include it.

## Virtual mic for Chrome, Teams, Slack, Discord

The HD microphone ("AirPods Pro 3 (HD)") only exists while the AirPods are connected.
Chrome and Chrome-based apps (Teams, Meet, Slack, Discord) read their mic list once, so they
often don't see it, or lose it after a reconnection until the page or app restarts.

`rustpods-virtual-mic.service` adds **"VIRTUAL MIC - Airpods"**, a mic that always exists:

- AirPods connected: it records from their HD microphone.
- AirPods not connected: it records from the default mic. It switches to the AirPods by
  itself when they connect, also in the middle of a call.
- While no app records from it, the AirPods mic stays off.

Enable it once, then pick "VIRTUAL MIC - Airpods" in the app:

    systemctl --user enable --now rustpods-virtual-mic.service

It is a PipeWire loopback in its own process (`~/.local/share/rustpods/virtual-mic.conf`),
so enabling or updating it doesn't restart PipeWire.

If Chrome shows no devices or plays nothing after PipeWire itself restarted, restart Chrome's
audio process (tabs stay open), then reload the page:

    pkill -f 'utility-sub-type=audio[.]mojom'

## Development

    FFMPEG_DIR=$(scripts/ffmpeg-static.sh | tail -n1) cargo test --features static-ffmpeg

Plain `cargo build` links the system's libavcodec instead (needs `libavcodec-dev`).
`PORTING.md` has the porting rules, and `TESTING.md` the live test checklist. CI
(`.github/workflows/build.yml`) tests and builds every push. When a push to `master` passes,
CI tags it and publishes a release: the next patch version, or the version in `Cargo.toml` if
that is newer (bump it there for a minor or major release).

## License

GPL-3.0-or-later (see `LICENSE`), like EarPort, whose AirPods protocol work builds on
[LibrePods](https://github.com/kavishdevar/librepods). Release binaries include
FFmpeg's libavcodec/libavutil (LGPL-2.1-or-later, https://ffmpeg.org). Their source is
the tarball pinned in `scripts/ffmpeg-static.sh`.

<!-- DEMO: added line to test <leader>gD -->
