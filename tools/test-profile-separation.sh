#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Regression test enforcing strict WM/DE-agnostic isolation in `andy` core.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# 1. Core `andy` repository code/config files must never hardcode desktop-profile or QML shell hooks
FORBIDDEN_PATTERN='omamobile|omandy|omarchy-shell|omarchy-lock-password|omarchy-brightness|omacam|Launcher\.qml|LockView\.qml|squeekboard'
leaks=0
while IFS= read -r -d '' rel; do
    case "$rel" in
        README.md|spec/naming.yaml|docs/spec/naming.rst|tools/test-profile-separation.sh|assets/*|surface/protocols/*)
            continue
            ;;
    esac
    path="$REPO_ROOT/$rel"
    [[ -f "$path" ]] || continue
    if grep -n -I -iE "$FORBIDDEN_PATTERN" "$path"; then
        echo "FAIL: profile-specific coupling leaked into andy file: $rel" >&2
        leaks=1
    fi
done < <(git -C "$REPO_ROOT" ls-files -z)
if [[ "$leaks" -ne 0 ]]; then
    exit 1
fi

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
