#!/usr/bin/env bash
# Verification suite for the `andy` substrate (Rust workspace crates,
# PipeWire C++ bridge, `libandy_thp_preload.so` + Kernel UAPI CTest, bash -n).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_BASE="${TMPDIR:-/tmp}/andy-ext-build"
mkdir -p "$BUILD_BASE"

echo "=== [1/4] Rust workspace tests ==="
cargo test --manifest-path "$ROOT/Cargo.toml" --workspace --all-features

echo "=== [2/4] C++ PipeWire andy-cam CMake + CTest ==="
cmake -S "$ROOT/andy-cam/cpp" -B "$BUILD_BASE/andy-cam" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$BUILD_BASE/andy-cam" -j"$(nproc)"
ctest --test-dir "$BUILD_BASE/andy-cam" --output-on-failure

echo "=== [3/4] C/C++ andy-kernel (libandy_thp_preload.so + UAPI CTest + LD_PRELOAD check) ==="
cmake -S "$ROOT/andy-kernel/cpp" -B "$BUILD_BASE/andy-kernel" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$BUILD_BASE/andy-kernel" -j"$(nproc)"
ctest --test-dir "$BUILD_BASE/andy-kernel" --output-on-failure
LD_PRELOAD="$BUILD_BASE/andy-kernel/libandy_thp_preload.so" /bin/true

echo "=== [4/4] Shell script syntax checks ==="
bash -n "$ROOT/run-all-tests.sh"
bash -n "$ROOT/install-andy.sh"
bash -n "$ROOT/andy-activity/bin/andy-activity-watch"

echo "ALL andy substrate suites PASSED."
