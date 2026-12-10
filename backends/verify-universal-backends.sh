#!/usr/bin/env bash
# End-to-end empirical verification of BOTH universal `andy` multi-device backends on an ARM64 Linux host:
#   1. Rust unit & protocol suite (`cargo test --manifest-path backends/Cargo.toml`)
#   2. Closed-GPU / ARM Mali Hardware Vulkan Proxy (`andy-universal venus-gate` + Mesa
#      `libvulkan_virtio.so` `VN_DEBUG=vtest` + `virglrenderer --venus` executing a real
#      SPIR-V compute shader on hardware GPU + verifying 0-idle-RAM lazy spawn & idle reaper)
#   3. Android AVF / pKVM Virtual Machine + `AF_VSOCK` + `SCM_RIGHTS` FD-virtualizing bridge
#      booted inside a REAL ARM64 `/dev/kvm` + `/dev/vhost-vsock` Linux VM (`qemu-system-aarch64`)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE_ROOT="${ANDY_UNIVERSAL_CACHE:-$HOME/.cache/agents/omandy/universal-e2e}"
SHORT_TMP="/tmp/andy-univ-$$"
mkdir -p "$CACHE_ROOT" "$SHORT_TMP"

PIDS=()
cleanup() {
    for p in "${PIDS[@]:-}"; do
        kill "$p" 2>/dev/null || true
        wait "$p" 2>/dev/null || true
    done
    rm -rf "$SHORT_TMP"
}
trap cleanup EXIT

echo "=== [1/3] Rust Unit & Protocol Tests (GPU Selector, SO_PEERCRED Venus Gate, Vsock Bridge) ==="
cargo test --manifest-path "$REPO_ROOT/backends/Cargo.toml"
cargo build --manifest-path "$REPO_ROOT/backends/Cargo.toml" --release --target aarch64-unknown-linux-musl
BIN="$REPO_ROOT/backends/target/aarch64-unknown-linux-musl/release/andy-universal"

echo "=== [2/3] Closed-GPU / Mali Hardware Vulkan Proxy E2E (Mesa libvulkan_virtio.so -> venus-gate -> Hardware GPU) ==="
VENUS_PKG_DIR="$HOME/.cache/agents/omandy/venus-pkg"
mkdir -p "$VENUS_PKG_DIR/root"
if [[ ! -f "$VENUS_PKG_DIR/root/usr/lib/libvulkan_virtio.so" ]]; then
    URL="$(pacman -Sp vulkan-virtio)"
    curl -fsSL "$URL" -o "$VENUS_PKG_DIR/pkg.tar.xz"
    tar -C "$VENUS_PKG_DIR/root" -xf "$VENUS_PKG_DIR/pkg.tar.xz"
fi

SPV_BIN="$CACHE_ROOT/compute_mul_add.spv"
COMPUTE_BIN="$CACHE_ROOT/test_vulkan_compute"
spirv-as --target-env vulkan1.1 "$REPO_ROOT/backends/tests/compute_mul_add.spvasm" -o "$SPV_BIN"
spirv-val --target-env vulkan1.1 "$SPV_BIN"
gcc -O2 -Wall -Wextra -Werror "$REPO_ROOT/backends/tests/test_vulkan_compute.c" -lvulkan -o "$COMPUTE_BIN"

VENUS_SOCK="$SHORT_TMP/venus.sock"
VENUS_PRIV="$SHORT_TMP/vpriv"
VIRTIO_ICD="$SHORT_TMP/virtio_icd.json"
cat > "$VIRTIO_ICD" <<EOF
{
    "ICD": {
        "api_version": "1.4.363",
        "library_path": "$VENUS_PKG_DIR/root/usr/lib/libvulkan_virtio.so"
    },
    "file_format_version": "1.0.1"
}
EOF

HOST_ICD="/usr/share/vulkan/icd.d/asahi_icd.aarch64.json"
HOST_ICD_ARGS=()
[[ -f "$HOST_ICD" ]] && HOST_ICD_ARGS=(--host-icd "$HOST_ICD")

"$BIN" venus-gate \
    --socket "$VENUS_SOCK" \
    --private-dir "$VENUS_PRIV" \
    --idle-ms 300 \
    "${HOST_ICD_ARGS[@]}" &
GATE_PID=$!
PIDS+=("$GATE_PID")

for _ in $(seq 1 50); do
    [[ -S "$VENUS_SOCK" ]] && break
    sleep 0.02
done

# Verify 0 idle virgl_test_server child processes before first Vulkan client connects!
if [[ -S "$VENUS_PRIV/vtest-internal.sock" ]]; then
    echo "FAIL: virgl_test_server spawned eagerly before client connection!" >&2
    exit 1
fi
echo "[VENUS-GATE] Verified lazy 0-idle-RAM state before first Vulkan client."

VK_ICD_FILENAMES="$VIRTIO_ICD" \
NODEVICE_SELECT=1 \
VK_LOADER_LAYERS_DISABLE="~implicit~" \
VN_DEBUG=vtest \
VTEST_SOCKET_NAME="$VENUS_SOCK" \
    "$COMPUTE_BIN" "$SPV_BIN"

sleep 0.55
if [[ -S "$VENUS_PRIV/vtest-internal.sock" ]]; then
    echo "FAIL: idle virgl_test_server was not reaped after client disconnect!" >&2
    exit 1
fi
echo "[VENUS-GATE] Verified automatic idle reaper freed host virgl_test_server after disconnect."
kill "$GATE_PID" 2>/dev/null || true

echo "=== [3/3] Real ARM64 /dev/kvm + vhost-vsock Virtual Machine E2E (AF_VSOCK + SCM_RIGHTS) ==="
if [[ ! -c /dev/kvm ]]; then
    echo "FAIL: /dev/kvm missing on host" >&2
    exit 1
fi
if [[ ! -e /sys/module/vhost_vsock ]]; then
    sudo -n modprobe vhost_vsock
fi

KVER="$(uname -r)"
KERNEL_IMG="/boot/vmlinuz-linux-aurora"
INITRD_DIR="$CACHE_ROOT/initrd-root"
INITRD_IMG="$CACHE_ROOT/initramfs-kvm-e2e.cpio.gz"
rm -rf "$INITRD_DIR"
mkdir -p "$INITRD_DIR/modules" "$INITRD_DIR/proc" "$INITRD_DIR/sys" "$INITRD_DIR/dev" "$INITRD_DIR/run/andy"

cp "$BIN" "$INITRD_DIR/init"
chmod 0755 "$INITRD_DIR/init"

for rel_ko in \
    "kernel/drivers/virtio/virtio_pci_modern_dev.ko" \
    "kernel/drivers/virtio/virtio_pci_legacy_dev.ko" \
    "kernel/drivers/virtio/virtio_pci.ko" \
    "kernel/net/vmw_vsock/vsock.ko" \
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport_common.ko" \
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport.ko"; do
    SRC="/lib/modules/$KVER/$rel_ko"
    if [[ -f "$SRC" ]]; then
        cp "$SRC" "$INITRD_DIR/modules/$(basename "$rel_ko")"
    elif [[ -f "${SRC}.zst" ]]; then
        zstd -dq -c "${SRC}.zst" > "$INITRD_DIR/modules/$(basename "$rel_ko")"
    fi
done

# Wrap `/init` -> `andy-universal kvm-guest-e2e-init` via hardlink + argv[1] dispatch wrapper?
# Even simpler: tiny 2-line static wrapper not needed if `andy-universal` auto-runs `kvm-guest-e2e-init` when PID == 1!
(cd "$INITRD_DIR" && find . -mindepth 1 | cpio -o -H newc --quiet | gzip -1 > "$INITRD_IMG")

HOST_RUN="$SHORT_TMP/host-run"
READY_FILE="$SHORT_TMP/host.ready"
DONE_FILE="$SHORT_TMP/host.done"
VSOCK_PORT=$(( 17300 + ($$ % 1000) ))
GUEST_CID=$(( 100 + ($$ % 200) ))

python3 "$REPO_ROOT/backends/tests/host_kvm_harness.py" "$HOST_RUN" "$READY_FILE" "$DONE_FILE" &
HARNESS_PID=$!
PIDS+=("$HARNESS_PID")
for _ in $(seq 1 100); do
    [[ -f "$READY_FILE" ]] && break
    sleep 0.02
done

"$BIN" vsock-host --run-dir "$HOST_RUN" --port "$VSOCK_PORT" &
VHOST_PID=$!
PIDS+=("$VHOST_PID")
sleep 0.15

QEMU_LOG="$CACHE_ROOT/qemu-kvm-vsock.log"
timeout 20 qemu-system-aarch64 \
    -machine virt,accel=kvm,gic-version=3 \
    -cpu host \
    -smp 2 \
    -m 1024 \
    -kernel "$KERNEL_IMG" \
    -initrd "$INITRD_IMG" \
    -append "console=ttyAMA0 earlycon=pl011,0x09000000 panic=-1 rdinit=/init andy.vsock_port=$VSOCK_PORT" \
    -device "vhost-vsock-pci,guest-cid=$GUEST_CID" \
    -display none \
    -serial "file:$QEMU_LOG" \
    -no-reboot >/dev/null 2>&1 || true

grep -E '\[KVM-GUEST\]|ANDY_KVM_VSOCK_E2E_ALL_PASS' "$QEMU_LOG" || {
    echo "=== QEMU LOG TAIL ===" >&2
    tail -n 60 "$QEMU_LOG" >&2
    exit 1
}
grep -q "ANDY_KVM_VSOCK_E2E_ALL_PASS" "$QEMU_LOG"
wait "$HARNESS_PID"
grep -q "HOST_ALL_OK" "$DONE_FILE"

echo "=== ALL 3 UNIVERSAL BACKEND SUITES PASSED (UNIT + HARDWARE VENUS VULKAN + REAL /dev/kvm AF_VSOCK VM)! ==="
