#!/usr/bin/env bash
# Build a Skyward recovery image for REDMI K90 Max (prague).
#
# Requirements: Rust toolchain from rust-toolchain.toml + aarch64-linux-android target,
# Android NDK r29 (set ANDROID_NDK_HOME), cargo-ndk, and lz4 on PATH.
#
# Usage:
#   ANDROID_NDK_HOME=/path/to/android-ndk-r29 ./scripts/build-prague.sh /path/to/stock-vendor_boot.img
set -euo pipefail

STOCK="${1:?usage: build-prague.sh <stock vendor_boot.img>}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to Android NDK r29}"

cargo ndk -t arm64-v8a --platform 30 build --release -p skyward
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo ndk -t arm64-v8a --platform 30 build --release -p skyward-system-init --target-dir target/system-init
cargo build --release -p skyward-pack
cargo build --release -p skyward-pack --bin patch_mtu3

target/release/patch_mtu3 "$STOCK" "$ROOT/vendor_boot-mtu3patched.img"

target/release/skyward-pack recovery \
  --stock "$ROOT/vendor_boot-mtu3patched.img" \
  --binary target/aarch64-linux-android/release/skyward \
  --system-init target/system-init/aarch64-linux-android/release/system-init \
  --config devices/prague.toml \
  --font resources/fonts/MiSansVF.ttf \
  --mono resources/fonts/KirkMono-Regular.ttf \
  --mono-license resources/fonts/KirkMono-OFL.txt \
  --out "$ROOT/skyward-v0.6.1-prague-OS4.0.6.0.img"

sha256sum "$ROOT/skyward-v0.6.1-prague-OS4.0.6.0.img" 2>/dev/null || \
  shasum -a 256 "$ROOT/skyward-v0.6.1-prague-OS4.0.6.0.img"
