#!/usr/bin/env bash
# Arch Linux ARM (aarch64) root file system bootstrap for andy.
# Populates /data/andy/arch as a plain directory with Mesa Turnip/Zink, fakeroot-tcp
# (no CONFIG_SYSVIPC), pacman configuration and the PipeWire AAudio and makepkg files.
set -euo pipefail

ROOTFS="/data/andy/arch"
TARBALL_URL="${ANDY_ALARM_TARBALL_URL:-http://os.archlinuxarm.org/os/ArchLinuxARM-aarch64-latest.tar.gz}"
TARBALL_CACHE="${ANDY_ALARM_TARBALL_CACHE:-/data/andy/cache/ArchLinuxARM-aarch64-latest.tar.gz}"
CONFIG_DIR="${ANDY_CONFIG_DIR:-/system_ext/etc/andy}"
ARCH_UID="${ANDY_ARCH_UID:-10500}"
ARCH_GID="${ANDY_ARCH_GID:-10500}"
PROFILE="${ANDY_PROFILE:-generic}"
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: bootstrap-arch.sh [OPTIONS]

Options:
  --rootfs <PATH>       Target F2FS rootfs directory [default: /data/andy/arch]
  --config-dir <PATH>   Directory containing makepkg-andy.conf and pipewire-aaudio.conf
                        [default: /system_ext/etc/andy]
  --tarball <PATH>      Use a local ArchLinuxARM-aarch64 tarball instead of downloading
  --uid <UID>           Primary Arch user UID [default: 10500]
  --gid <GID>           Primary Arch user GID [default: 10500]
  --dry-run             Print planned bootstrap operations without mutating disk
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --rootfs)
            ROOTFS="$2"
            shift 2
            ;;
        --config-dir)
            CONFIG_DIR="$2"
            shift 2
            ;;
        --tarball)
            TARBALL_CACHE="$2"
            shift 2
            ;;
        --uid)
            ARCH_UID="$2"
            shift 2
            ;;
        --gid)
            ARCH_GID="$2"
            shift 2
            ;;
        --profile)
            PROFILE="$2"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "bootstrap-arch.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

run() {
    if [[ "$DRY_RUN" -eq 1 ]]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

PACKAGES=(
    base
    base-devel
    mesa
    vulkan-freedreno
    vulkan-icd-loader
    vulkan-tools
    wayland
    wayland-protocols
    pipewire
    pipewire-pulse
    wireplumber
    fakeroot-tcp
    dbus
    openssh
    git
    sudo
)

echo "andy Arch Linux ARM bootstrap"
echo "  rootfs:     $ROOTFS"
echo "  config-dir: $CONFIG_DIR"
echo "  uid/gid:    ${ARCH_UID}:${ARCH_GID}"
echo "  dry-run:    $DRY_RUN"

# 1. Create FHS mount points and host cache directories.
run mkdir -p \
    "$ROOTFS" \
    "$ROOTFS/dev" \
    "$ROOTFS/dev/pts" \
    "$ROOTFS/dev/shm" \
    "$ROOTFS/proc" \
    "$ROOTFS/sys" \
    "$ROOTFS/run/andy" \
    "$ROOTFS/etc/pacman.d" \
    "$ROOTFS/etc/pipewire/pipewire.conf.d" \
    "$ROOTFS/home/andy/Phone" \
    "$ROOTFS/var/cache/mesa_shader_cache"

# 2. Fetch and extract base Arch Linux ARM aarch64 tarball if rootfs is uninitialized.
if [[ ! -f "$ROOTFS/etc/arch-release" ]]; then
    if [[ ! -f "$TARBALL_CACHE" ]]; then
        run mkdir -p "$(dirname "$TARBALL_CACHE")"
        run curl -fL --retry 3 --output "$TARBALL_CACHE" "$TARBALL_URL"
    fi
    run bsdtar -xpf "$TARBALL_CACHE" -C "$ROOTFS"
else
    echo "  note: existing Arch Linux ARM rootfs detected at $ROOTFS; skipping base extraction"
fi

# 3. Configure pacman for Android host constraints (no SysV IPC, no sandboxed landlock failure on 5.10).
write_pacman_conf() {
    local dst="$ROOTFS/etc/pacman.conf"
    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "[dry-run] write $dst (ParallelDownloads=5, DisableSandbox, aarch64 mirrors)"
        return 0
    fi
    cat >"$dst" <<'EOF'
# Managed by andy bootstrap-arch.sh
[options]
HoldPkg      = pacman glibc
Architecture = aarch64
Color
CheckSpace
ParallelDownloads = 5
# Stock Android 5.10 GKI lacks Landlock/PID_NS sandboxing used by pacman 7.
DisableSandbox
SigLevel     = Required DatabaseOptional
LocalFileSigLevel = Optional

[core]
Include = /etc/pacman.d/mirrorlist

[extra]
Include = /etc/pacman.d/mirrorlist

[alarm]
Include = /etc/pacman.d/mirrorlist

[aur]
Include = /etc/pacman.d/mirrorlist
EOF
}
write_pacman_conf

# 4. Configure libattr to skip host Android SELinux xattrs so GNU patch/cp -p succeed on F2FS,
#    and install a tiny bwrap wrapper so glycin (gdk-pixbuf2 2.44+) falls back cleanly when
#    host Android SELinux denies /proc/sys/kernel/overflowuid.
if [[ -f "$ROOTFS/etc/xattr.conf" ]] && ! grep -q '^security\.selinux' "$ROOTFS/etc/xattr.conf"; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "[dry-run] append security.selinux skip to $ROOTFS/etc/xattr.conf"
    else
        printf 'security.selinux\t\tskip\t\t# managed by host SELinux\n' >>"$ROOTFS/etc/xattr.conf"
    fi
fi
if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "[dry-run] install /usr/local/bin/bwrap glycin fallback shim"
else
    mkdir -p "$ROOTFS/usr/local/bin"
    cat >"$ROOTFS/usr/local/bin/bwrap" <<'EOF'
#!/bin/sh
if [ ! -r /proc/sys/kernel/overflowuid ]; then
    echo "Creating new namespace failed: Operation not permitted" >&2
    exit 1
fi
exec /usr/bin/bwrap "$@"
EOF
    chmod 0755 "$ROOTFS/usr/local/bin/bwrap"
fi

# 5. Install makepkg-andy.conf (fakeroot-tcp without SysV IPC) and PipeWire AAudio bridge config.
if [[ -f "$CONFIG_DIR/makepkg-andy.conf" ]]; then
    run install -m 0644 "$CONFIG_DIR/makepkg-andy.conf" "$ROOTFS/etc/makepkg-andy.conf"
else
    echo "  note: $CONFIG_DIR/makepkg-andy.conf not found on host; skipping copy"
fi

if [[ -f "$CONFIG_DIR/pipewire-aaudio.conf" ]]; then
    run install -m 0644 \
        "$CONFIG_DIR/pipewire-aaudio.conf" \
        "$ROOTFS/etc/pipewire/pipewire.conf.d/10-andy-aaudio.conf"
else
    echo "  note: $CONFIG_DIR/pipewire-aaudio.conf not found on host; skipping copy"
fi

# 4b. Install WM/DE-agnostic `andy-session` entrypoint + static `andy` binary (`brightnessctl` shim).
BIN_DIR="${ANDY_BIN_DIR:-/system_ext/bin}"
if [[ -f "$BIN_DIR/andy-session" ]]; then
    run mkdir -p "$ROOTFS/usr/local/bin"
    run install -m 0755 "$BIN_DIR/andy-session" "$ROOTFS/usr/local/bin/andy-session"
elif [[ -f "$CONFIG_DIR/andy-session.sh" ]]; then
    run mkdir -p "$ROOTFS/usr/local/bin"
    run install -m 0755 "$CONFIG_DIR/andy-session.sh" "$ROOTFS/usr/local/bin/andy-session"
fi

if [[ -f "$BIN_DIR/andy" ]]; then
    run mkdir -p "$ROOTFS/usr/local/bin"
    run install -m 0755 "$BIN_DIR/andy" "$ROOTFS/usr/local/bin/andy"
    run ln -sf andy "$ROOTFS/usr/local/bin/andyd"
    run ln -sf andy "$ROOTFS/usr/local/bin/brightnessctl"
fi


# 5. Configure Android supplementary groups inside /etc/group so Arch tooling resolves names cleanly.
configure_identity() {
    local user="${ANDY_USER:-andy}"
    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "[dry-run] configure user ${user} (${ARCH_UID}:${ARCH_GID}) and Android groups (1003,1023,3003,3004)"
        return 0
    fi
    grep -q '^aid_graphics:' "$ROOTFS/etc/group" 2>/dev/null || echo "aid_graphics:x:1003:${user}" >>"$ROOTFS/etc/group"
    grep -q '^aid_media_rw:' "$ROOTFS/etc/group" 2>/dev/null || echo "aid_media_rw:x:1023:${user}" >>"$ROOTFS/etc/group"
    grep -q '^aid_inet:'     "$ROOTFS/etc/group" 2>/dev/null || echo "aid_inet:x:3003:${user}" >>"$ROOTFS/etc/group"
    grep -q '^aid_net_raw:'  "$ROOTFS/etc/group" 2>/dev/null || echo "aid_net_raw:x:3004:${user}" >>"$ROOTFS/etc/group"
    grep -q "^${user}:"      "$ROOTFS/etc/group" 2>/dev/null || echo "${user}:x:${ARCH_GID}:" >>"$ROOTFS/etc/group"
    grep -q "^${user}:"      "$ROOTFS/etc/passwd" 2>/dev/null || echo "${user}:x:${ARCH_UID}:${ARCH_GID}:Andy User:/home/${user}:/bin/bash" >>"$ROOTFS/etc/passwd"
    chown -R "${ARCH_UID}:${ARCH_GID}" "$ROOTFS/home/${user}" "$ROOTFS/var/cache/mesa_shader_cache"
}
configure_identity

# 6. Seed default resolv.conf until the framework calls org.andy.Supervisor.SetDns.
if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "[dry-run] seed $ROOTFS/etc/resolv.conf"
else
    if [[ ! -f "$ROOTFS/etc/resolv.conf" ]]; then
        printf '# Bootstrap seed; replaced by andy-supervisor\nnameserver 1.1.1.1\nnameserver 9.9.9.9\n' \
            >"$ROOTFS/etc/resolv.conf"
    fi
fi

# 7. Populate Arch keyring and install Mesa Turnip/Zink + fakeroot-tcp + PipeWire stack.
if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "[dry-run] chroot $ROOTFS pacman-key --init && pacman-key --populate archlinuxarm"
    echo "[dry-run] chroot $ROOTFS pacman -Syu --noconfirm ${PACKAGES[*]}"
    echo "[dry-run] ln -sf /usr/bin/fakeroot-tcp $ROOTFS/usr/local/bin/fakeroot"
else
    chroot "$ROOTFS" /usr/bin/pacman-key --init
    chroot "$ROOTFS" /usr/bin/pacman-key --populate archlinuxarm
    chroot "$ROOTFS" /usr/bin/pacman -Syu --noconfirm "${PACKAGES[@]}"
    mkdir -p "$ROOTFS/usr/local/bin"
    ln -sf /usr/bin/fakeroot-tcp "$ROOTFS/usr/local/bin/fakeroot"
fi

echo "Bootstrap complete."
