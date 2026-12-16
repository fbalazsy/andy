#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Native ARM64 builder for `andy-app-window` (Wayland embedded Android VirtualDisplay host).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="${1:-$HERE/andy-app-window}"
WP_DIR="${WAYLAND_PROTOCOLS_DIR:-/usr/share/wayland-protocols}"
TMP_GEN="$(mktemp -d)"
trap 'rm -rf "$TMP_GEN"' EXIT

for proto in \
    "$WP_DIR/stable/xdg-shell/xdg-shell.xml:xdg-shell" \
    "$WP_DIR/stable/viewporter/viewporter.xml:viewporter" \
    "$WP_DIR/stable/linux-dmabuf/linux-dmabuf-v1.xml:linux-dmabuf-v1" \
    "$WP_DIR/staging/fractional-scale/fractional-scale-v1.xml:fractional-scale-v1" \
    "$WP_DIR/unstable/idle-inhibit/idle-inhibit-unstable-v1.xml:idle-inhibit-unstable-v1"; do
    xml="${proto%%:*}"
    base="${proto##*:}"
    wayland-scanner client-header "$xml" "$TMP_GEN/${base}-client-protocol.h"
    wayland-scanner private-code  "$xml" "$TMP_GEN/${base}-protocol.c"
done

${CC:-cc} -O2 -Wall -Wextra -Wno-unused-parameter \
    -I"$TMP_GEN" \
    "$HERE/andy_app_window.c" \
    "$TMP_GEN/xdg-shell-protocol.c" \
    "$TMP_GEN/viewporter-protocol.c" \
    "$TMP_GEN/linux-dmabuf-v1-protocol.c" \
    "$TMP_GEN/fractional-scale-v1-protocol.c" \
    "$TMP_GEN/idle-inhibit-unstable-v1-protocol.c" \
    -lwayland-client -lxkbcommon -lpthread \
    -o "$OUT"

strip "$OUT"
chmod 0755 "$OUT"
