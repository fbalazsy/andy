#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Build and run the headless Wayland idle-inhibit protocol regression test for `andy-app-window`.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WP_DIR="${WAYLAND_PROTOCOLS_DIR:-/usr/share/wayland-protocols}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

"$HERE/build.sh" "$TMP_DIR/andy-app-window"

for proto in \
    "$WP_DIR/stable/xdg-shell/xdg-shell.xml:xdg-shell" \
    "$WP_DIR/unstable/idle-inhibit/idle-inhibit-unstable-v1.xml:idle-inhibit-unstable-v1"; do
    xml="${proto%%:*}"
    base="${proto##*:}"
    wayland-scanner server-header "$xml" "$TMP_DIR/${base}-server-protocol.h"
    wayland-scanner private-code  "$xml" "$TMP_DIR/${base}-protocol.c"
done

${CC:-cc} -O2 -Wall -Wextra -Wno-unused-parameter \
    -I"$TMP_DIR" \
    "$HERE/test_idle_inhibit.c" \
    "$TMP_DIR/xdg-shell-protocol.c" \
    "$TMP_DIR/idle-inhibit-unstable-v1-protocol.c" \
    -lwayland-server \
    -o "$TMP_DIR/test_idle_inhibit"

"$TMP_DIR/test_idle_inhibit" "$TMP_DIR/andy-app-window"
