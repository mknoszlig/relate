#!/usr/bin/env bash
# Build relate-ffi's shared library for one Android target (ADR-0750) and
# print its path: the release legs and the android workflow run one per
# triple, mirroring build-xcframework.sh --build-target.
#
# usage: build-android.sh TRIPLE        aarch64-linux-android | x86_64-linux-android
#        build-android.sh --print-ndk-version | --print-cargo-ndk-version
#                                       the pins, for the CI install steps
#
# Env:
#   ANDROID_NDK_HOME   the NDK root (default: $ANDROID_HOME/ndk/$NDK_VERSION)
#   NDK_VERSION        the pinned NDK (default below; r28 or newer links
#                      16 KB-aligned by default, and CI asserts it)
#   ANDROID_API        minimum API level (default 26, ADR-0750 §6)
#
# Needs cargo-ndk (CI pins it) and the rustup target installed.
set -euo pipefail

NDK_VERSION="${NDK_VERSION:-28.2.13676358}"
# The cargo-ndk pin (ADR-0750 §5) lives in the dev-tools table (ADR-1052);
# `--print-cargo-ndk-version` stays the interface the CI install steps call.
CARGO_NDK_VERSION="$(python3 "$(dirname "${BASH_SOURCE[0]}")/dev_tools.py" get cargo-ndk)"
ANDROID_API="${ANDROID_API:-26}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

case "${1:-}" in
  --print-ndk-version) echo "$NDK_VERSION"; exit 0 ;;
  --print-cargo-ndk-version) echo "$CARGO_NDK_VERSION"; exit 0 ;;
esac

triple="${1:-}"
case "$triple" in
  aarch64-linux-android) abi=arm64-v8a ;;
  x86_64-linux-android)  abi=x86_64 ;;
  *) echo "usage: $0 aarch64-linux-android|x86_64-linux-android" >&2; exit 2 ;;
esac

if [ -z "${ANDROID_NDK_HOME:-}" ]; then
  ANDROID_NDK_HOME="${ANDROID_HOME:?set ANDROID_NDK_HOME or ANDROID_HOME}/ndk/$NDK_VERSION"
fi
[ -d "$ANDROID_NDK_HOME" ] || { echo "NDK not found at $ANDROID_NDK_HOME" >&2; exit 1; }
export ANDROID_NDK_HOME

cd "$REPO"
cargo ndk --target "$abi" --platform "$ANDROID_API" -o target/android-jni \
  build -p relate-ffi --release >&2

lib="target/$triple/release/librelate_ffi.so"
[ -f "$lib" ] || { echo "missing $lib" >&2; exit 1; }
strip="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -name llvm-strip | head -1)"
[ -x "$strip" ] || { echo "llvm-strip not found under $ANDROID_NDK_HOME/toolchains/llvm/prebuilt" >&2; exit 1; }
"$strip" --strip-unneeded "$lib"
python3 scripts/check_elf_alignment.py "$lib" >&2
echo "$REPO/$lib"
