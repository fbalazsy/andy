#!/usr/bin/env bash
# andy session entry point, started by andy-supervisor inside the session mount
# namespace (CLONE_NEWNS + pivot_root; no systemd as PID 1).
#
# The desktop is chosen in `~/.config/andy/session.conf` (or `/etc/andy/session.conf`):
#   ANDY_SESSION=auto | hyprland | sway | plasma-mobile | kde | phosh | niri | weston | i3 | openbox | xfce4 | custom
#   ANDY_CUSTOM_CMD="..."      # when ANDY_SESSION=custom
#   ANDY_PROFILE=generic       # or optional adapter profile (e.g. `/etc/andy/profiles/<name>/profile.sh`)
set -euo pipefail

DRY_RUN=0
if [[ "${1:-}" == "--dry-run" ]]; then
    DRY_RUN=1
fi

# Load user or system session choice (if present) before applying defaults.
for cfg in "${XDG_CONFIG_HOME:-$HOME/.config}/andy/session.conf" /etc/andy/session.conf; do
    if [[ -r "$cfg" ]]; then
        set +eu
        # shellcheck disable=SC1090
        source "$cfg"
        set -eu
        break
    fi
done

export PATH="$HOME/.local/bin:/usr/local/bin:${PATH:-/usr/bin}"
export USER="${USER:-andy}"
export LOGNAME="${LOGNAME:-$USER}"
export ANDY_SESSION="${ANDY_SESSION:-auto}"
export ANDY_PROFILE="${ANDY_PROFILE:-generic}"
export ANDY_RUNTIME_DIR="${ANDY_RUNTIME_DIR:-/run/andy}"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
export XDG_SESSION_TYPE="wayland"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"

# Limit glibc per-thread malloc arenas and trim freed heap sooner on multi-core ARM64.
export MALLOC_ARENA_MAX="${MALLOC_ARENA_MAX:-2}"
export MALLOC_TRIM_THRESHOLD_="${MALLOC_TRIM_THRESHOLD_:-65536}"
# Keep Mesa's shader cache in a single file and stop Qt Quick from running synthetic
# frame-synchronous hover hit-tests on touch drags (preserves real pointer hover).
export MESA_DISK_CACHE_SINGLE_FILE="${MESA_DISK_CACHE_SINGLE_FILE:-1}"
export QT_QUICK_FRAME_SYNCHRONOUS_HOVER_INTERVAL="${QT_QUICK_FRAME_SYNCHRONOUS_HOVER_INTERVAL:--1}"

# Linux Wayland clients use native Wayland text-input (Android apps on VirtualDisplays use Android's native IME).
export INPUT_METHOD="${INPUT_METHOD:-none}"
export QT_IM_MODULE="${QT_IM_MODULE:-wayland}"
export GTK_IM_MODULE="${GTK_IM_MODULE:-wayland}"
export XMODIFIERS="${XMODIFIERS:-@im=none}"
export SDL_IM_MODULE="${SDL_IM_MODULE:-none}"
export GTK_USE_PORTAL="${GTK_USE_PORTAL:-1}"
export GDK_DEBUG="${GDK_DEBUG:-portals}"
# gdk-pixbuf2 2.44+ decodes SVGs via glycin/bwrap; disable nested bwrap inside Android container.
export GLYCIN_DISABLE_SANDBOX="${GLYCIN_DISABLE_SANDBOX:-1}"
export MOZ_ENABLE_WAYLAND="${MOZ_ENABLE_WAYLAND:-1}"
export MOZ_USE_XINPUT2="${MOZ_USE_XINPUT2:-1}"

# Universal nested Wayland + hardware Vulkan/Turnip env for ALL compositors & toolkits:
export LANG="${LANG:-C.UTF-8}"
export WLR_BACKENDS="${WLR_BACKENDS:-wayland}"
export AQ_BACKENDS="${AQ_BACKENDS:-wayland}"
export AQ_DMABUF_HEAP="${AQ_DMABUF_HEAP:-/dev/dma_heap/system}"
export AQ_WL_REFRESH_MHZ="${AQ_WL_REFRESH_MHZ:-120000}"
export GDK_BACKEND="${GDK_BACKEND:-wayland,x11}"
export QT_QPA_PLATFORM="${QT_QPA_PLATFORM:-wayland}"
if [[ -e /dev/dri/renderD128 ]]; then
    export GSK_RENDERER="${ANDY_GSK_RENDERER:-vulkan}"
    export QSG_RHI_BACKEND="${ANDY_QSG_RHI_BACKEND:-vulkan}"
elif [[ -c /dev/kgsl-3d0 ]]; then
    if [[ -r /usr/share/vulkan/icd.d/freedreno_icd.json ]]; then
        export VK_ICD_FILENAMES="${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/freedreno_icd.json}"
        export NODEVICE_SELECT=1
        export VK_LOADER_LAYERS_DISABLE="~implicit~"
        export MESA_LOADER_DRIVER_OVERRIDE="${MESA_LOADER_DRIVER_OVERRIDE:-zink}"
        # Avoid Mesa Vulkan WSI wp_commit_timer_v1 0.5 ms lead-time drift on nested
        # compositors: pace FIFO-requesting Vulkan clients cleanly via wl_surface.frame().
        export MESA_VK_WSI_PRESENT_MODE="${MESA_VK_WSI_PRESENT_MODE:-mailbox}"
        unset LIBGL_ALWAYS_SOFTWARE
        unset GALLIUM_DRIVER
        if [[ -f /usr/local/lib/libandy_kgsl_egl.so ]]; then
            export LD_PRELOAD="/usr/local/lib/libandy_kgsl_egl.so"
        fi
        if [[ -f /usr/lib/dri/andy_drv_video.so ]]; then
            export LIBVA_DRIVER_NAME="${LIBVA_DRIVER_NAME:-andy}"
            export LIBVA_DRIVERS_PATH="${LIBVA_DRIVERS_PATH:-/usr/lib/dri}"
        fi
        export GSK_RENDERER="${ANDY_GSK_RENDERER:-vulkan}"
        export QSG_RHI_BACKEND="${ANDY_QSG_RHI_BACKEND:-vulkan}"
        export QSG_RENDER_LOOP="${ANDY_QSG_RENDER_LOOP:-threaded}"
        export QV4_FORCE_INTERPRETER="${QV4_FORCE_INTERPRETER:-1}"
    else
        export GSK_RENDERER="${ANDY_GSK_RENDERER:-gl}"
        export QSG_RHI_BACKEND="${ANDY_QSG_RHI_BACKEND:-opengl}"
        export GALLIUM_DRIVER="${GALLIUM_DRIVER:-llvmpipe}"
        export LP_NUM_THREADS="${LP_NUM_THREADS:-6}"
    fi
else
    export GSK_RENDERER="${ANDY_GSK_RENDERER:-gl}"
    export QSG_RHI_BACKEND="${ANDY_QSG_RHI_BACKEND:-opengl}"
    export GALLIUM_DRIVER="${GALLIUM_DRIVER:-llvmpipe}"
    export LP_NUM_THREADS="${LP_NUM_THREADS:-4}"
fi
export MESA_SHADER_CACHE_DIR="${MESA_SHADER_CACHE_DIR:-/var/cache/mesa_shader_cache}"

run() {
    if [[ "$DRY_RUN" -eq 1 ]]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

BG_PIDS=()
COMP_PID=""
CLEANUP_DONE=0
HYPR_DIAG_ON_EXIT=0

cleanup_session() {
    if [[ "$CLEANUP_DONE" -eq 1 ]]; then
        return
    fi
    CLEANUP_DONE=1
    if [[ "$HYPR_DIAG_ON_EXIT" -eq 1 ]]; then
        echo "=== COMPOSITOR EXIT DIAGNOSTICS ==="
        for f in "$HOME"/.cache/hyprland/hyprlandCrashReport*.txt "$XDG_RUNTIME_DIR"/hypr/*/hyprland.log "$HOME/.local/state/andy"/*.log; do
            if [[ -f "$f" ]]; then
                echo "--- $f ---"
                tail -n 120 "$f" || true
            fi
        done
    fi
    if [[ -n "$COMP_PID" ]]; then
        kill "$COMP_PID" 2>/dev/null || true
        wait "$COMP_PID" 2>/dev/null || true
        COMP_PID=""
    fi
    local pid
    for pid in "${BG_PIDS[@]}"; do
        kill "$pid" 2>/dev/null || true
    done
    for pid in "${BG_PIDS[@]}"; do
        wait "$pid" 2>/dev/null || true
    done
}

if [[ "$DRY_RUN" -eq 0 ]]; then
    trap 'cleanup_session' EXIT
    trap 'cleanup_session; exit 143' TERM
    trap 'cleanup_session; exit 130' INT
    trap 'cleanup_session; exit 129' HUP
fi

run_bg() {
    if [[ "$DRY_RUN" -eq 1 ]]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf ' &\n'
    else
        ( exec "$@" ) &
        BG_PIDS+=("$!")
    fi
}

# Lightweight crash-restarting supervisor for core session daemons (0% idle CPU;
# blocked in `wait` while the child is alive, capped backoff on unexpected exit).
supervise_bg() {
    if [[ "$DRY_RUN" -eq 1 ]]; then
        printf '[dry-run]'
        printf ' %q' "$@"
        printf ' &\n'
        return
    fi
    (
        _child=""
        trap '[ -n "$_child" ] && { kill "$_child" 2>/dev/null || true; wait "$_child" 2>/dev/null || true; }; exit 0' TERM INT HUP
        _delay=0.2
        while :; do
            _start=$(date +%s 2>/dev/null || echo 0)
            "$@" &
            _child=$!
            wait "$_child" || true
            _child=""
            _now=$(date +%s 2>/dev/null || echo 0)
            if (( _now - _start >= 10 )); then
                _delay=0.2
            fi
            sleep "$_delay" &
            _child=$!
            wait "$_child" || true
            _child=""
            case "$_delay" in
                0.2) _delay=1 ;;
                1)   _delay=5 ;;
            esac
        done
    ) &
    BG_PIDS+=("$!")
}

run mkdir -p "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME/applications" "$MESA_SHADER_CACHE_DIR" "$HOME/.local/bin"
run chmod 0700 "$XDG_RUNTIME_DIR" 2>/dev/null || true
if [[ -S "$ANDY_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]; then
    run ln -sfn "$ANDY_RUNTIME_DIR/$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
fi

# Source optional profile layer (`/etc/andy/profiles/<profile>/profile.sh` or `<profile>.sh`)
# so desktop-specific integrations stay separate from the generic `andy` runtime.
if [[ "$ANDY_PROFILE" != "generic" && "$ANDY_PROFILE" != "none" ]]; then
    for prof_hook in \
        "/etc/andy/profiles/${ANDY_PROFILE}/profile.sh" \
        "/etc/andy/profiles/${ANDY_PROFILE}.sh" \
        "${XDG_CONFIG_HOME:-$HOME/.config}/andy/profiles/${ANDY_PROFILE}.sh"; do
        if [[ -r "$prof_hook" ]]; then
            # shellcheck disable=SC1090
            source "$prof_hook"
        fi
    done
fi

ANDY_BIN="${ANDY_BIN:-$(command -v andy || echo /usr/local/bin/andy)}"
if [[ ! -x "$ANDY_BIN" && -x /system_ext/bin/andy ]]; then
    ANDY_BIN=/system_ext/bin/andy
fi

# 1. Private D-Bus shared across BOTH session and system bus addresses so
#    Freedesktop services exported by `andyd` (UPower, NetworkManager, BlueZ,
#    ModemManager1, login1.Session) work unmodified in any desktop shell (Quickshell, KDE Plasma, Phosh, Sway, Waybar).
#    Placed in `andy/background` via `org.andy.Supervisor.EnsureSession` so incoming calls,
#    SMS, and notifications keep flowing while `andy/gui` is frozen during screen-off deep sleep.
DBUS_SOCK="$XDG_RUNTIME_DIR/bus"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$DBUS_SOCK"
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
if [[ -S "$DBUS_SOCK" ]] && ! dbus-send --session --dest=org.freedesktop.DBus --type=method_call --print-reply /org/freedesktop/DBus org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1; then
    run rm -f "$DBUS_SOCK" "$XDG_RUNTIME_DIR/pipewire-0" "$XDG_RUNTIME_DIR/pulse/native" 2>/dev/null || true
fi
if [[ ! -S "$DBUS_SOCK" ]]; then
    run rm -f "$XDG_RUNTIME_DIR/pipewire-0" "$XDG_RUNTIME_DIR/pulse/native" 2>/dev/null || true
    _dbus_started_bg=0
    if [[ "$DRY_RUN" -eq 0 && -x "$ANDY_BIN" && -S "$ANDY_RUNTIME_DIR/org.andy.Supervisor" ]]; then
        _dbus_bin="$(command -v dbus-daemon || echo /usr/bin/dbus-daemon)"
        if "$ANDY_BIN" call --socket "$ANDY_RUNTIME_DIR/org.andy.Supervisor" \
            org.andy.Supervisor.EnsureSession \
            "{\"spec\":{\"program\":\"$_dbus_bin\",\"args\":[\"--session\",\"--address=$DBUS_SESSION_BUS_ADDRESS\",\"--nofork\",\"--nopidfile\"],\"class\":\"background\",\"name\":\"dbus-daemon\",\"env\":{\"HOME\":\"$HOME\",\"USER\":\"$USER\",\"XDG_RUNTIME_DIR\":\"$XDG_RUNTIME_DIR\"}}}" \
            >/dev/null 2>&1; then
            _dbus_started_bg=1
        fi
    fi
    if [[ "$_dbus_started_bg" -eq 0 ]]; then
        run_bg dbus-daemon --session --address="$DBUS_SESSION_BUS_ADDRESS" --nofork --nopidfile
    fi
    if [[ "$DRY_RUN" -eq 0 ]]; then
        for _ in $(seq 1 100); do
            [[ -S "$DBUS_SOCK" ]] && break
            sleep 0.02
        done
    fi
fi

# 2. PipeWire + WirePlumber + PipeWire-Pulse -> Android AAudio FIFO bridge.
#    Firefox and standard Linux apps use PulseAudio ($XDG_RUNTIME_DIR/pulse/native),
#    so starting pipewire + wireplumber + pipewire-pulse guarantees instant speaker audio.
#    On Qualcomm KGSL kernels, disable PipeWire client module-rt and unset LD_PRELOAD
#    for the audio daemons so direct-KGSL Vulkan clients never trigger a kernel SIGKILL.
if [[ -c /dev/kgsl-3d0 && "$DRY_RUN" -eq 0 ]]; then
    _pw_cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/pipewire/client.conf.d"
    if [[ ! -f "$_pw_cfg_dir/10-andy-no-rt.conf" ]]; then
        mkdir -p "$_pw_cfg_dir"
        cat > "$_pw_cfg_dir/10-andy-no-rt.conf" <<'PW_EOF'
context.properties = {
    module.rt = false
}
PW_EOF
    fi
fi
export PULSE_SERVER="unix:$XDG_RUNTIME_DIR/pulse/native"
if command -v pipewire >/dev/null 2>&1; then
    supervise_bg env -u LD_PRELOAD pipewire
    if [[ "$DRY_RUN" -eq 0 ]]; then
        for _ in $(seq 1 40); do
            [[ -S "$XDG_RUNTIME_DIR/pipewire-0" ]] && break
            sleep 0.01
        done
    fi
    if command -v wireplumber >/dev/null 2>&1; then
        supervise_bg env -u LD_PRELOAD wireplumber
    fi
    if command -v pipewire-pulse >/dev/null 2>&1; then
        supervise_bg env -u LD_PRELOAD pipewire-pulse
    fi
elif [[ -x "$ANDY_BIN" ]]; then
    run_bg "$ANDY_BIN" activate --socket "$XDG_RUNTIME_DIR/pipewire-0" -- pipewire
fi

# 3. andyd: consumes the org.andy Varlink interfaces (/run/andy/org.andy.Framework) and
#    projects them onto the freedesktop D-Bus interfaces (spec/projections).
#    Placed in `andy/background` so telephony, SMS, and notifications stay live during screen-off.
if [[ -x "$ANDY_BIN" ]]; then
    _andyd_started_bg=0
    if [[ "$DRY_RUN" -eq 0 && -S "$ANDY_RUNTIME_DIR/org.andy.Supervisor" ]]; then
        if "$ANDY_BIN" call --socket "$ANDY_RUNTIME_DIR/org.andy.Supervisor" \
            org.andy.Supervisor.EnsureSession \
            "{\"spec\":{\"program\":\"$ANDY_BIN\",\"args\":[\"daemon\",\"--bus\",\"$DBUS_SESSION_BUS_ADDRESS\",\"--applications-dir\",\"$XDG_DATA_HOME/applications\"],\"class\":\"background\",\"name\":\"andyd\",\"env\":{\"HOME\":\"$HOME\",\"USER\":\"$USER\",\"PATH\":\"$PATH\",\"LANG\":\"$LANG\",\"XDG_RUNTIME_DIR\":\"$XDG_RUNTIME_DIR\",\"XDG_DATA_HOME\":\"$XDG_DATA_HOME\",\"ANDY_RUNTIME_DIR\":\"$ANDY_RUNTIME_DIR\",\"DBUS_SESSION_BUS_ADDRESS\":\"$DBUS_SESSION_BUS_ADDRESS\",\"DBUS_SYSTEM_BUS_ADDRESS\":\"$DBUS_SYSTEM_BUS_ADDRESS\"}}}" \
            >/dev/null 2>&1; then
            _andyd_started_bg=1
        fi
    fi
    if [[ "$_andyd_started_bg" -eq 0 ]]; then
        supervise_bg "$ANDY_BIN" daemon \
            --bus "$DBUS_SESSION_BUS_ADDRESS" \
            --applications-dir "$XDG_DATA_HOME/applications"
    fi
fi

# 3a. Optional profile post-init hook once D-Bus and andyd are live (for profile-specific
#     background daemons that must stay unfrozen in `andy/background` across screen-off).
if declare -F andy_profile_post_init >/dev/null 2>&1; then
    andy_profile_post_init
fi

# 3b. Optional `virgl_test_server` fallback (only when explicitly requested via ANDY_ENABLE_VIRGL_GL=1;
#     Qualcomm KGSL hosts run Hyprland, Quickshell, and apps directly on Adreno Turnip Vulkan at 120 Hz).
if [[ "${ANDY_ENABLE_VIRGL_GL:-0}" == "1" && -c /dev/kgsl-3d0 && -x /usr/bin/virgl_test_server && -r /usr/share/vulkan/icd.d/freedreno_icd.json ]]; then
    export ANDY_VIRGL_GL_SOCK="${ANDY_VIRGL_GL_SOCK:-$XDG_RUNTIME_DIR/virgl-gl.sock}"
    if [[ "$DRY_RUN" -eq 0 ]]; then
        rm -f "$ANDY_VIRGL_GL_SOCK" 2>/dev/null || true
        env \
            LD_PRELOAD="${LD_PRELOAD:-/usr/local/lib/libandy_kgsl_egl.so}" \
            GALLIUM_DRIVER=zink \
            MESA_LOADER_DRIVER_OVERRIDE=zink \
            VK_ICD_FILENAMES="/usr/share/vulkan/icd.d/freedreno_icd.json" \
            NODEVICE_SELECT=1 \
            VK_LOADER_LAYERS_DISABLE="~implicit~" \
            /usr/bin/virgl_test_server --use-egl-surfaceless --socket-path "$ANDY_VIRGL_GL_SOCK" >/dev/null 2>&1 &
        BG_PIDS+=("$!")
        for _ in $(seq 1 100); do
            [[ -S "$ANDY_VIRGL_GL_SOCK" ]] && break
            sleep 0.02
        done
    fi
fi

# 4. Resolve and launch whichever Wayland DE/WM or X11 WM (via rootful Xwayland) the user configured.
resolve_auto_session() {
    for candidate in sway Hyprland kwin_wayland phosh niri weston i3; do
        if command -v "$candidate" >/dev/null 2>&1; then
            case "$candidate" in
                Hyprland) echo "hyprland" ;;
                kwin_wayland) echo "plasma-mobile" ;;
                *) echo "$candidate" ;;
            esac
            return 0
        fi
    done
    echo "hyprland"
}

SESSION="$ANDY_SESSION"
if [[ "$SESSION" == "auto" ]]; then
    SESSION="$(resolve_auto_session)"
fi

launch_x11_wm() {
    local wm_cmd="$1"
    export DISPLAY=":0"
    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "[dry-run] Xwayland :0 -fullscreen -noreset &"
        echo "[dry-run] exec $wm_cmd (X11 over Wayland, profile=$ANDY_PROFILE)"
        return 0
    fi
    rm -f /tmp/.X0-lock /tmp/.X11-unix/X0 2>/dev/null || true
    mkdir -p /tmp/.X11-unix 2>/dev/null || true
    Xwayland :0 -fullscreen -noreset &
    BG_PIDS+=("$!")
    for _ in $(seq 1 100); do
        [[ -S /tmp/.X11-unix/X0 ]] && break
        sleep 0.02
    done
    exec sh -c "$wm_cmd"
}

run_compositor() {
    "$@" &
    COMP_PID=$!
    wait "$COMP_PID" || true
}

case "$SESSION" in
    plasma-mobile|kde)
        export XDG_CURRENT_DESKTOP="KDE"
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec kwin_wayland --wayland-display $WAYLAND_DISPLAY --xwayland -- plasmashell (profile=$ANDY_PROFILE)"
        else
            run_compositor kwin_wayland --wayland-display "$WAYLAND_DISPLAY" --xwayland -- plasmashell
        fi
        ;;
    phosh)
        export XDG_CURRENT_DESKTOP="Phosh:GNOME"
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec phosh (WLR_BACKENDS=wayland, profile=$ANDY_PROFILE)"
        else
            run_compositor phosh
        fi
        ;;
    sway)
        export XDG_CURRENT_DESKTOP="sway"
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec sway (WLR_BACKENDS=wayland, profile=$ANDY_PROFILE)"
        else
            run_compositor sway
        fi
        ;;
    niri)
        export XDG_CURRENT_DESKTOP="niri"
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec niri (profile=$ANDY_PROFILE)"
        else
            run_compositor niri
        fi
        ;;
    weston)
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec weston --backend=wayland (profile=$ANDY_PROFILE)"
        else
            run_compositor weston --backend=wayland
        fi
        ;;
    i3)
        launch_x11_wm "i3"
        ;;
    openbox)
        launch_x11_wm "openbox-session"
        ;;
    xfce4)
        launch_x11_wm "startxfce4"
        ;;
    hyprland)
        export XDG_CURRENT_DESKTOP="Hyprland"
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec Hyprland (AQ_BACKENDS=wayland, profile=$ANDY_PROFILE)"
        else
            HYPR_DIAG_ON_EXIT=1
            if [[ ! -e /dev/dri/renderD128 && -f /usr/local/lib/libandy_kgsl_egl.so ]]; then
                local_zink="${ANDY_KGSL_ZINK:-1}"
                ANDY_KGSL_ZINK="$local_zink" LD_PRELOAD="/usr/local/lib/libandy_kgsl_egl.so" Hyprland &
            else
                Hyprland &
            fi
            COMP_PID=$!
            wait "$COMP_PID" || true
        fi
        ;;
    custom)
        if [[ -z "${ANDY_CUSTOM_CMD:-}" ]]; then
            echo "andy-session: ANDY_SESSION=custom requires ANDY_CUSTOM_CMD" >&2
            exit 2
        fi
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec $ANDY_CUSTOM_CMD (profile=$ANDY_PROFILE)"
        else
            run_compositor sh -c "$ANDY_CUSTOM_CMD"
        fi
        ;;
    *)
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "[dry-run] exec $SESSION (profile=$ANDY_PROFILE)"
        else
            run_compositor "$SESSION"
        fi
        ;;
esac
