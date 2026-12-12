//! Lightweight, zero-Python, zero-systemd, WM/DE-agnostic Fusion OS session bringup planner (`andy session`).
//!
//! Core `andy` (`BringupProfile::Generic`, the default) is 100% compositor- and ricing-agnostic:
//! 1. Private session/system `dbus-daemon`
//! 2. ONE merged `andyd` process (Freedesktop UPower/NM/BlueZ/Notifications + `org.andy.*` + Ed25519 mesh)
//! 3. ONE pure-Rust `andy activate` (`epoll` `sd_listen_fds` lazy activation for PipeWire — 0 idle RAM)
//! 4. User's chosen Linux desktop/WM via `andy-session` (KDE Plasma Mobile, Phosh, Sway, Niri, Weston, i3/Xwayland, Hyprland, or custom).

use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::theme_contract::ThemeTokens;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BringupProfile {
    /// Ricing- and WM/DE-agnostic core substrate (`andy` default).
    #[default]
    Generic,
    /// Optional Omarchy-styled profile (`omandy` ricing layer).
    Omandy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayPanelMetrics {
    pub width_px: u32,
    pub height_px: u32,
    pub refresh_hz: u32,
    pub scale: f32,
    pub cutout_top_px: u32,
}

impl Default for DisplayPanelMetrics {
    fn default() -> Self {
        Self {
            width_px: 1080,
            height_px: 2412,
            refresh_hz: 120,
            scale: 2.25,
            cutout_top_px: 96,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBringupConfig {
    pub profile: BringupProfile,
    pub runtime_dir: PathBuf,
    pub xdg_runtime_dir: PathBuf,
    pub config_dir: PathBuf,
    pub session_cmd: Vec<String>,
    pub mcp_socket: PathBuf,
    pub thp_preload_path: PathBuf,
    pub panel: DisplayPanelMetrics,
}

impl SessionBringupConfig {
    pub fn default_for(profile: BringupProfile) -> Self {
        let runtime_dir = PathBuf::from("/run/andy");
        let uid = unsafe { libc::geteuid() };
        let xdg_runtime_dir = PathBuf::from(format!("/run/user/{uid}"));
        let mcp_socket = runtime_dir.join("org.andy.Framework");
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/andy".into());
        let config_dir = match profile {
            BringupProfile::Generic => PathBuf::from(home).join(".config/andy"),
            BringupProfile::Omandy => PathBuf::from(home).join(".config/andy"),
        };
        let session_cmd = match profile {
            BringupProfile::Generic => vec!["/usr/local/bin/andy-session".into()],
            BringupProfile::Omandy => vec![
                "Hyprland".into(),
                "-c".into(),
                config_dir.join("hyprland.conf").display().to_string(),
            ],
        };
        Self {
            profile,
            runtime_dir,
            xdg_runtime_dir,
            config_dir,
            session_cmd,
            mcp_socket,
            thp_preload_path: PathBuf::from("/usr/local/lib/libandy_thp_preload.so"),
            panel: DisplayPanelMetrics::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BringupStep {
    pub step: u8,
    pub name: String,
    pub command: Vec<String>,
    pub background: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBringupPlan {
    pub profile: BringupProfile,
    pub env: BTreeMap<String, String>,
    pub config_dir: PathBuf,
    pub lazy_sockets: Vec<PathBuf>,
    pub steps: Vec<BringupStep>,
    pub python_required: bool,
    pub systemd_pid1_required: bool,
}

/// Builds the deterministic, zero-Python, WM/DE-agnostic session bringup plan.
pub fn build_session_plan(
    cfg: &SessionBringupConfig,
    caps: &HardwareCapabilities,
) -> SessionBringupPlan {
    let dbus_sock = cfg.xdg_runtime_dir.join("bus");
    let dbus_addr = format!("unix:path={}", dbus_sock.display());
    let pipewire_sock = cfg.xdg_runtime_dir.join("pipewire-0");
    let dma_heap = caps
        .dma_heap_node
        .clone()
        .unwrap_or_else(|| "/dev/dma_heap/system".into());

    let mut env = BTreeMap::new();
    env.insert("ANDY_RUNTIME_DIR".into(), cfg.runtime_dir.display().to_string());
    env.insert("XDG_RUNTIME_DIR".into(), cfg.xdg_runtime_dir.display().to_string());
    env.insert("DBUS_SESSION_BUS_ADDRESS".into(), dbus_addr.clone());
    env.insert("DBUS_SYSTEM_BUS_ADDRESS".into(), dbus_addr.clone());
    env.insert("WAYLAND_DISPLAY".into(), "wayland-0".into());
    env.insert("ANDY_MCP_SOCK".into(), cfg.mcp_socket.display().to_string());
    env.insert("WLR_BACKENDS".into(), "wayland".into());
    env.insert("AQ_BACKENDS".into(), "wayland".into());
    env.insert("AQ_DMABUF_HEAP".into(), dma_heap);
    env.insert("GDK_BACKEND".into(), "wayland,x11".into());
    env.insert("GSK_RENDERER".into(), "vulkan".into());
    env.insert("QT_QPA_PLATFORM".into(), "wayland".into());
    env.insert("QSG_RHI_BACKEND".into(), "vulkan".into());
    env.insert("QT_IM_MODULE".into(), "wayland".into());
    env.insert("GTK_IM_MODULE".into(), "wayland".into());
    env.insert("INPUT_METHOD".into(), "none".into());
    env.insert("XMODIFIERS".into(), "@im=none".into());
    env.insert("MESA_SHADER_CACHE_DIR".into(), "/var/cache/mesa_shader_cache".into());
    if cfg.thp_preload_path.exists() {
        env.insert("LD_PRELOAD".into(), cfg.thp_preload_path.display().to_string());
    }

    let steps = vec![
        BringupStep {
            step: 1,
            name: "session-dbus".into(),
            command: vec![
                "dbus-daemon".into(),
                "--session".into(),
                format!("--address={dbus_addr}"),
                "--nofork".into(),
                "--nopidfile".into(),
            ],
            background: true,
            note: "Private D-Bus shared across session & system bus addresses".into(),
        },
        BringupStep {
            step: 2,
            name: "andyd-merged".into(),
            command: vec!["andy".into(), "daemon".into()],
            background: true,
            note: "Single-process Freedesktop (UPower/NM/BlueZ/Notifications) + org.andy.* + Ed25519 mesh".into(),
        },
        BringupStep {
            step: 3,
            name: "andy-activate-lazy-sockets".into(),
            command: vec![
                "andy".into(),
                "activate".into(),
                "--socket".into(),
                pipewire_sock.display().to_string(),
                "--".into(),
                "pipewire".into(),
            ],
            background: true,
            note: "Pure-Rust epoll sd_listen_fds activator (0 Python3, 0 idle PipeWire RAM)".into(),
        },
        BringupStep {
            step: 4,
            name: "desktop-session".into(),
            command: cfg.session_cmd.clone(),
            background: false,
            note: "WM/DE-agnostic Linux session (KDE Plasma, Phosh, Sway, Niri, Weston, i3/Xwayland, or Hyprland)".into(),
        },
    ];

    SessionBringupPlan {
        profile: cfg.profile,
        env,
        config_dir: cfg.config_dir.clone(),
        lazy_sockets: vec![pipewire_sock],
        steps,
        python_required: false,
        systemd_pid1_required: false,
    }
}

/// Materializes session configuration files prior to session exec.
/// In core `Generic` mode, writes a clean WM/DE-agnostic `session.conf` template if absent.
pub fn prepare_bringup_configs(
    cfg: &SessionBringupConfig,
    caps: &HardwareCapabilities,
    tokens: &ThemeTokens,
) -> io::Result<Vec<PathBuf>> {
    let _ = (caps, tokens);
    std::fs::create_dir_all(&cfg.config_dir)?;
    let session_conf = cfg.config_dir.join("session.conf");
    if !session_conf.exists() {
        std::fs::write(
            &session_conf,
            "# andy WM/DE-agnostic session config\n# Options: auto | sway | plasma-mobile | kde | phosh | niri | weston | i3 | openbox | xfce4 | hyprland | custom\nANDY_SESSION=auto\nANDY_PROFILE=generic\n",
        )?;
    }
    Ok(vec![session_conf])
}
