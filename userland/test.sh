#!/usr/bin/env bash
# Verification suite for the `andy` substrate (Rust workspace crates,
# PipeWire C++ bridge, `libandy_thp_preload.so` + Kernel UAPI CTest, bash -n).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_BASE="${TMPDIR:-/tmp}/andy-userland-build"
mkdir -p "$BUILD_BASE"

echo "=== [1/5] Rust workspace tests ==="
cargo test --manifest-path "$ROOT/Cargo.toml" --workspace --all-features

echo "=== [2/5] C++ PipeWire camera bridge CMake + CTest ==="
cmake -S "$ROOT/camera/cpp" -B "$BUILD_BASE/camera" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$BUILD_BASE/camera" -j"$(nproc)"
ctest --test-dir "$BUILD_BASE/camera" --output-on-failure

echo "=== [3/5] C/C++ runtime (libandy_thp_preload.so + UAPI CTest + LD_PRELOAD check) ==="
cmake -S "$ROOT/runtime/cpp" -B "$BUILD_BASE/runtime" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$BUILD_BASE/runtime" -j"$(nproc)"
ctest --test-dir "$BUILD_BASE/runtime" --output-on-failure
LD_PRELOAD="$BUILD_BASE/runtime/libandy_thp_preload.so" /bin/true

echo "=== [4/5] C VA-API hardware decode driver build & unit test ==="
mkdir -p "$BUILD_BASE/vaapi"
"$ROOT/vaapi/build.sh" "$BUILD_BASE/vaapi/andy_drv_video.so"
cc -O2 -Wall -Wextra -o "$BUILD_BASE/vaapi/test_vaapi" "$ROOT/vaapi/test_vaapi.c" -ldl -lpthread
"$BUILD_BASE/vaapi/test_vaapi" "$BUILD_BASE/vaapi/andy_drv_video.so"

echo "=== [5/5] Shell script syntax checks ==="
bash -n "$ROOT/test.sh"
bash -n "$ROOT/install.sh"
bash -n "$ROOT/app-window/build.sh"
bash -n "$ROOT/vaapi/build.sh"

echo "ALL andy userland suites PASSED."
