#!/usr/bin/env bash
#
# Build a minimal static FFmpeg for the HD microphone: only libavcodec's native
# AAC decoder (it handles the AirPods' AAC-ELD) and libavutil. LGPL-2.1+, no
# external libraries, so a rustpods binary linked with it can be distributed.
#
#   scripts/ffmpeg-static.sh [PREFIX]    default: target/ffmpeg-static
#
# Prints the prefix on the last line; build rustpods with
#   FFMPEG_DIR=<prefix> cargo build --release --features static-ffmpeg
# A finished prefix is reused (stamp file), so running it again is cheap.
set -euo pipefail

VERSION=8.1.4
# https://ffmpeg.org/releases/ffmpeg-8.1.4.tar.xz, signature checked against the
# FFmpeg release key FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8
SHA256=8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac
URL="https://ffmpeg.org/releases/ffmpeg-$VERSION.tar.xz"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="$(realpath -m "${1:-$ROOT/target/ffmpeg-static}")"
WORK="$ROOT/target/ffmpeg-build"
STAMP="$PREFIX/.built-$VERSION"

if [ -f "$STAMP" ]; then
    echo "$PREFIX"
    exit 0
fi

mkdir -p "$WORK"
TARBALL="$WORK/ffmpeg-$VERSION.tar.xz"
if ! echo "$SHA256  $TARBALL" | sha256sum -c --status 2>/dev/null; then
    echo "Downloading FFmpeg $VERSION" >&2
    curl -fL --retry 3 -o "$TARBALL.part" "$URL"
    echo "$SHA256  $TARBALL.part" | sha256sum -c --status ||
        { echo "FFmpeg tarball: sha256 mismatch" >&2; rm -f "$TARBALL.part"; exit 1; }
    mv "$TARBALL.part" "$TARBALL"
fi

SRC="$WORK/ffmpeg-$VERSION"
rm -rf "$SRC"
tar -xf "$TARBALL" -C "$WORK"

# x86 assembly needs nasm; the AAC decoder is cheap enough without it
ASM=--disable-x86asm
command -v nasm >/dev/null && ASM=

cd "$SRC"
./configure --prefix="$PREFIX" \
    --enable-static --disable-shared --enable-pic \
    --disable-everything --disable-autodetect --disable-programs --disable-doc \
    --disable-network --disable-avdevice --disable-avformat --disable-avfilter \
    --disable-swscale --disable-swresample \
    --enable-avcodec --enable-avutil --enable-decoder=aac $ASM >&2
make -j"$(nproc)" >&2
rm -rf "$PREFIX"
make install >&2
touch "$STAMP"
rm -rf "$SRC"
echo "$PREFIX"
