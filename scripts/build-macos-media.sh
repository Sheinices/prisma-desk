#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
# Build FFmpeg and FFprobe against the macOS SDK and the pinned static libx264.
set -euo pipefail

target=$1
export MACOSX_DEPLOYMENT_TARGET=$2
output=$3
ffmpeg_source=$4
x264_source=$5

case "$target" in
  aarch64-apple-darwin) arch=arm64 ;;
  x86_64-apple-darwin) arch=x86_64 ;;
  *)
    echo "Unsupported macOS target: $target" >&2
    exit 1
    ;;
esac

export SDKROOT
SDKROOT=$(xcrun --sdk macosx --show-sdk-path)
export CC="/usr/bin/clang -arch $arch"
export CXX="/usr/bin/clang++ -arch $arch"
jobs=$(sysctl -n hw.logicalcpu)

# FFmpeg's makefiles and pkg-config flags need a build path without spaces.
work=$(mktemp -d /tmp/prisma-ffmpeg.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/ffmpeg" "$work/x264" "$output"
tar -xf "$ffmpeg_source" -C "$work/ffmpeg" --strip-components 1
tar -xf "$x264_source" -C "$work/x264" --strip-components 1
prefix="$work/prefix"
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
unset PKG_CONFIG_PATH CPPFLAGS CFLAGS CXXFLAGS LDFLAGS

cd "$work/x264"
./configure --prefix="$prefix" --host="$target" \
  --enable-static --enable-pic --disable-cli --disable-opencl
make -j"$jobs" install-lib-static

cd "$work/ffmpeg"
./configure --prefix="$prefix" --arch="$arch" --target-os=darwin --enable-cross-compile \
  --cc="$CC" --cxx="$CXX" --pkg-config=pkg-config --pkg-config-flags=--static \
  --extra-libs=-liconv --extra-ldflags=-Wl,-dead_strip_dylibs \
  --disable-autodetect --disable-shared --enable-static --disable-doc --disable-debug \
  --disable-ffplay --disable-devices --enable-indev=lavfi \
  --enable-gpl --enable-version3 --enable-libx264 --enable-securetransport \
  --enable-zlib --enable-bzlib --enable-iconv
grep -qx '#define CONFIG_HTTPS_PROTOCOL 1' config_components.h
make -j"$jobs" ffmpeg ffprobe
for tool in ffmpeg ffprobe; do
  lipo "$tool" -verify_arch "$arch"
  if otool -L "$tool" | tail -n +2 | grep -Ev '^[[:space:]]*(/System/Library/|/usr/lib/)'; then
    echo "$tool links to a library outside the macOS SDK" >&2
    exit 1
  fi
  install -m 755 "$tool" "$output/$tool"
done
install -m 644 COPYING.GPLv3 "$output/FFmpeg-LICENSE.txt"
install -m 644 README.md "$output/FFmpeg-README.txt"
install -m 644 "$work/x264/COPYING" "$output/x264-COPYING.txt"
