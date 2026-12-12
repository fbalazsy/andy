//! `andy-kernel` — Phone-agnostic, ricing-agnostic top-to-bottom Linux/ARM64 kernel
//! optimization layer, Pocket-PC docking engine, and N-device mesh fabric.
//!
//! `andy` is the clean substrate beneath ANY Linux ricing or desktop environment
//! (Omarchy/`omandy`, vanilla Hyprland, Sway, Niri, KDE, GNOME, or headless CLI).

pub mod hardware;
pub mod kernel_cred;
pub mod kernel_fs;
pub mod kernel_gpu;
pub mod kernel_mm;
pub mod kernel_netlink;
pub mod kernel_power;
pub mod kernel_sched;
pub mod kernel_zerocopy;
pub mod mesh_fabric;
pub mod mesh_transport;
pub mod reactor;
pub mod theme_contract;
