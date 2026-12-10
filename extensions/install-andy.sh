#!/usr/bin/env bash
# Lean WM/DE- & phone-agnostic installer for the `andy` substrate.
# Installs the unified fat-LTO `andy` multicall binary + symlinks,
# `libandy_thp_preload.so`, pre-pacman snapshot hook, and XDG opener.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$ROOT_DIR/.." && pwd)"
TARGET_ROOT="/"
BUILD_DIR="${TMPDIR:-/tmp}/andy-ext-build"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root) TARGET_ROOT="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--root DIR]"
      exit 0
      ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

ANDY_BIN="$ROOT_DIR/target/release-andy/andy"
THP_LIB="$BUILD_DIR/andy-kernel/libandy_thp_preload.so"

if [[ ! -x "$ANDY_BIN" ]]; then
  echo "Building unified WM/DE-agnostic core binary 'andy' (--profile release-andy)..."
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --profile release-andy -p andy-cli --bin andy
fi
if [[ ! -f "$THP_LIB" ]]; then
  cmake -S "$ROOT_DIR/andy-kernel/cpp" -B "$BUILD_DIR/andy-kernel" -DCMAKE_BUILD_TYPE=Release >/dev/null
  cmake --build "$BUILD_DIR/andy-kernel" -j"$(nproc)" >/dev/null
fi

install -d \
  "$TARGET_ROOT/usr/local/bin" \
  "$TARGET_ROOT/usr/local/lib" \
  "$TARGET_ROOT/etc/pacman.d/hooks" \
  "$TARGET_ROOT/usr/share/applications"

# 1. Unified multicall binary + WM/DE-agnostic applet symlinks
install -m 0755 "$ANDY_BIN" "$TARGET_ROOT/usr/local/bin/andy"
install -m 0755 "$REPO_ROOT/shell/andy-session.sh" "$TARGET_ROOT/usr/local/bin/andy-session"
for applet in andyd brightnessctl andy-dsu andy-activate andy-doctor andy-kernel andy-open andy-display andy-theme; do
  ln -sfn andy "$TARGET_ROOT/usr/local/bin/$applet"
done
install -m 0755 "$ROOT_DIR/andy-activity/bin/andy-activity-watch" "$TARGET_ROOT/usr/local/bin/andy-activity-watch"

# 2. Automatic 2 MiB THP preload library
install -m 0755 "$THP_LIB" "$TARGET_ROOT/usr/local/lib/libandy_thp_preload.so"

# 3. Pre-pacman snapshot hook + XDG opener
install -m 0644 "$ROOT_DIR/andy-snap/hooks/00-andy-pre-snapshot.hook" "$TARGET_ROOT/etc/pacman.d/hooks/00-andy-pre-snapshot.hook"
install -m 0644 "$ROOT_DIR/andy-bridge/config/andy-open.desktop" "$TARGET_ROOT/usr/share/applications/andy-open.desktop"

echo "Installed andy substrate v0.5.0 into $TARGET_ROOT"
