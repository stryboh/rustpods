#!/bin/bash
#
# rustpods: user-local install (no sudo). Builds the release binary and
# installs it with its systemd user unit and D-Bus activation file.
# Nothing is enabled or started: do that yourself once you are ready
# (see the end of the install output).
#
#   ./install.sh              build and install
#   ./install.sh --uninstall  stop nothing, remove the installed files
#
# The HD microphone's AAC decoder comes from a minimal FFmpeg built by
# scripts/ffmpeg-static.sh and linked statically, so system FFmpeg upgrades
# don't affect the binary. RUSTPODS_SYSTEM_FFMPEG=1 links the system's
# libavcodec instead (needs libavcodec-dev). In a release archive the binary
# is already built (bin/rustpods) and nothing is compiled.
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$HOME/.local/bin"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
DBUS_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/dbus-1/services"
UNIT=rustpods.service
DBUS_SERVICE=io.github.anoryth.EarPort.service

if [ "$(id -u)" -eq 0 ]; then
    echo "Run this script as your regular user, without sudo." >&2
    exit 1
fi

do_uninstall() {
    rm -fv "$BIN_DIR/rustpods" "$UNIT_DIR/$UNIT" "$DBUS_DIR/$DBUS_SERVICE"
    if systemctl --user is-active --quiet "$UNIT" 2>/dev/null; then
        echo "Note: $UNIT is still running; stop it with: systemctl --user disable --now $UNIT"
    fi
    systemctl --user daemon-reload 2>/dev/null || true
    echo "Removed. Your settings stay in ${XDG_CONFIG_HOME:-$HOME/.config}/earport/."
}

# Not named "install": that would shadow install(1) used below and recurse forever
do_install() {
    local bin="$SCRIPT_DIR/bin/rustpods"
    if [ ! -x "$bin" ]; then
        command -v cargo >/dev/null || { echo "cargo is needed (Rust toolchain)" >&2; exit 1; }
        if [ "${RUSTPODS_SYSTEM_FFMPEG:-0}" = 1 ]; then
            (cd "$SCRIPT_DIR" && cargo build --release)
        else
            local ffmpeg
            ffmpeg="$("$SCRIPT_DIR/scripts/ffmpeg-static.sh" | tail -n1)"
            (cd "$SCRIPT_DIR" && FFMPEG_DIR="$ffmpeg" cargo build --release --features static-ffmpeg)
        fi
        bin="$SCRIPT_DIR/target/release/rustpods"
    fi

    mkdir -p "$BIN_DIR" "$UNIT_DIR" "$DBUS_DIR"
    install -m 0755 "$bin" "$BIN_DIR/rustpods"
    install -m 0644 "$SCRIPT_DIR/data/$UNIT" "$UNIT_DIR/$UNIT"
    # D-Bus activation: Exec must be absolute, it only matters without systemd
    sed "s|^Exec=.*|Exec=$BIN_DIR/rustpods|" "$SCRIPT_DIR/data/$DBUS_SERVICE" > "$DBUS_DIR/$DBUS_SERVICE"
    chmod 0644 "$DBUS_DIR/$DBUS_SERVICE"
    systemctl --user daemon-reload 2>/dev/null || true

    echo
    echo "Installed (nothing started):"
    echo "  $BIN_DIR/rustpods"
    echo "  $UNIT_DIR/$UNIT"
    echo "  $DBUS_DIR/$DBUS_SERVICE"
    echo
    echo "rustpods and librepods (or earport-daemon) can't run at the same time. When ready:"
    echo "  systemctl --user disable --now librepods.service"
    echo "  systemctl --user enable --now $UNIT"
    echo "Logs: journalctl --user -u $UNIT -f"
}

case "${1:-}" in
    --uninstall) do_uninstall ;;
    ""|--install) do_install ;;
    -h|--help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//' ;;
    *) echo "Unknown option: $1 (try --help)" >&2; exit 1 ;;
esac
