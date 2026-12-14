# rustpods

AirPods daemon for Linux: a Rust port of the daemon of
[EarPort](https://github.com/Anoryth/earport). It keeps EarPort's D-Bus interface
(`io.github.anoryth.EarPort`) and config files (`~/.config/earport/`), so EarPort's
clients work with it unchanged.

Features: battery, noise control modes, Conversation Awareness, ear-detection pause,
stem controls, iPhone <-> Linux handoff, and an "HD microphone". The HD microphone
takes the AirPods' AAC-ELD stream over Apple's channel, so music stays in A2DP
quality while an application records.

## Install

From a release archive (no build tools needed; Ubuntu 24.04 or newer, or any distro
with glibc 2.39+ and PipeWire):

    tar -xf rustpods-x86_64-linux.tar.gz && rustpods-x86_64-linux/install.sh

From source (Rust, a C compiler, `pkg-config`, and the development headers for glib,
dbus, PipeWire and libclang):

    ./install.sh

`install.sh` installs into `~/.local` and starts nothing; it prints the commands to
enable the service. To build the HD microphone's AAC decoder, `scripts/ffmpeg-static.sh`
builds a minimal FFmpeg from a pinned, checksummed source tarball, with only the AAC
decoder. The binary links it statically, so system FFmpeg upgrades don't affect it.

## Development

    FFMPEG_DIR=$(scripts/ffmpeg-static.sh | tail -n1) cargo test --features static-ffmpeg

Plain `cargo build` links the system's libavcodec instead (needs `libavcodec-dev`).
`PORTING.md` has the porting rules, and `TESTING.md` the live test checklist. CI
(`.github/workflows/build.yml`) builds every push; a `v*` tag publishes a release.

## License

GPL-3.0-or-later (see `LICENSE`), like EarPort, whose AirPods protocol work builds on
[LibrePods](https://github.com/kavishdevar/librepods). Release binaries include
FFmpeg's libavcodec/libavutil (LGPL-2.1-or-later, https://ffmpeg.org). Their source is
the tarball pinned in `scripts/ffmpeg-static.sh`.
