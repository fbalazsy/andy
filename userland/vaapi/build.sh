#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Builds `andy_drv_video.so` (Linux VA-API driver backed by Android MediaCodec) and runs unit test.
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="${1:-$DIR/andy_drv_video.so}"
CC="${CC:-cc}"

CFLAGS=(-O2 -Wall -Wextra -fPIC -fvisibility=hidden $(pkg-config --cflags libva))
"$CC" "${CFLAGS[@]}" -shared -o "$OUT" "$DIR/andy_vaapi.c" -lpthread

if [[ "${RUN_TESTS:-0}" == "1" ]]; then
    TEST_BIN="$(mktemp)"
    trap 'rm -f "$TEST_BIN"' EXIT
    "$CC" -O2 -Wall -Wextra $(pkg-config --cflags libva) "$DIR/test_vaapi.c" -o "$TEST_BIN" -ldl -lpthread
    "$TEST_BIN" "$OUT"
fi
