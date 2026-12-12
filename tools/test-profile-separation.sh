#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Regression test enforcing strict WM/DE-agnostic isolation in `andy` core.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# 1. Core `andy` driver files must never hardcode desktop-profile or QML shell hooks
for core_file in \
    "$REPO_ROOT/supervisor/src/supervisor.rs" \
    "$REPO_ROOT/session/andy-session.sh" \
    "$REPO_ROOT/supervisor/gpu/kgsl_egl_shim.c"; do
    if grep -n -iE "omamobile|omandy|omarchy-shell|omarchy-lock-password|omarchy-brightness|Launcher\.qml|LockView\.qml|squeekboard" "$core_file"; then
        echo "FAIL: profile-specific coupling leaked into andy core file: $core_file" >&2
        exit 1
    fi
done

# 2. Ensure no desktop profile directory exists inside the `andy` driver repository
if [[ -d "$REPO_ROOT/profiles" ]]; then
    echo "FAIL: desktop profiles belong in their own repo (e.g. omandy), not in andy core" >&2
    exit 1
fi

bash -n "$REPO_ROOT/session/andy-session.sh"

TMP_HOME="$(mktemp -d)"
trap 'rm -rf "$TMP_HOME"' EXIT

# 3. Generic upstream Wayland compositors launch cleanly without any external profile
for pair in \
    "sway:exec sway (WLR_BACKENDS=wayland, profile=generic)" \
    "phosh:exec phosh (WLR_BACKENDS=wayland, profile=generic)" \
    "plasma-mobile:exec kwin_wayland .* (profile=generic)" \
    "niri:exec niri (profile=generic)" \
    "hyprland:exec Hyprland (AQ_BACKENDS=wayland, profile=generic)"; do
    wm="${pair%%:*}"
    pat="${pair#*:}"
    out="$(HOME="$TMP_HOME" XDG_RUNTIME_DIR="$TMP_HOME/run" ANDY_RUNTIME_DIR="$TMP_HOME/andy" ANDY_PROFILE=generic ANDY_SESSION="$wm" bash "$REPO_ROOT/session/andy-session.sh" --dry-run)"
    grep -q "$pat" <<<"$out"
done

echo "PASS: andy driver substrate is 100% WM/DE-agnostic"
