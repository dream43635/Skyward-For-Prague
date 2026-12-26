#!/usr/bin/env bash
# Package a built recovery image as the single asset of a GitHub Release.
# Skyward's self-update downloads the asset named skyward-<tag>-prague-*.zip,
# so the tag and PORT_VERSION in crates/skyward-info/src/lib.rs must both be
# vX.Y (e.g. v0.2), and the zip must hold the .img alone.
#
# Usage: scripts/make-release.sh <image.img> <vX.Y> [stock version]
#   e.g. scripts/make-release.sh out/skyward-v0.2-prague-OS4.0.6.0.img v0.2
set -euo pipefail

IMG="${1:?usage: make-release.sh <image.img> <vX.Y> [stock version]}"
VER="${2:?usage: make-release.sh <image.img> <vX.Y> [stock version]}"
STOCK="${3:-OS4.0.6.0.XAACNXM}"
case "$VER" in
  v*) ;;
  *) echo "version must look like v0.2 (release tags are vX.Y)" >&2; exit 1 ;;
esac

NAME="skyward-${VER}-prague-${STOCK}.img"
OUT="skyward-${VER}-prague-${STOCK}.zip"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
cp "$IMG" "$TMP/$NAME"
rm -f "$OUT"
(cd "$TMP" && zip -q -j "$TMP/$OUT" "$NAME")
mv "$TMP/$OUT" "$OUT"
echo "wrote $OUT"
command -v sha256sum >/dev/null && sha256sum "$OUT" || shasum -a 256 "$OUT"
