//! Native supervisor for the andy Linux-on-Android substrate Arch Linux ARM subsystem.
//!
//! Designed strictly for unmodified stock Android GKI kernels (such as `refphone` 5.10.246)
//! where `CONFIG_NAMESPACES`, `CONFIG_CGROUPS`, `CONFIG_CGROUP_FREEZER`, `CONFIG_CPUSETS`,
//! `CONFIG_UCLAMP_TASK`, and `CONFIG_DMABUF_HEAPS` are built-in, while `CONFIG_PID_NS`
//! and `CONFIG_SYSVIPC` are disabled to preserve vendor KMI compatibility.

#![allow(
    missing_docs,
    clippy::undocumented_unsafe_blocks,
    clippy::write_with_newline,
    clippy::unnecessary_cast,
    clippy::suspicious_open_options
)]

pub mod cgroup;
pub mod control;
pub mod mount_ns;
pub mod net_creds;
pub mod supervisor;

use std::path::PathBuf;

/// Runtime configuration for `andy-linuxd`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Native F2FS Arch Linux ARM rootfs directory (zero loopback image).
    pub rootfs: PathBuf,
    /// Root of the cgroup v2 hierarchy (overridable for offline tests).
    pub cgroup_root: PathBuf,
    /// Relative path under `cgroup_root` for Android's `top-app` cgroup.
    pub top_app_cgroup: PathBuf,
    /// AF_UNIX control socket path.
    pub control_sock: PathBuf,
    /// Host runtime directory bind-mounted to `<rootfs>/run/omandy`.
    pub run_dir: PathBuf,
    /// Host Android shared storage directory bind-mounted to `<rootfs>/home/omarchy/Phone`.
    pub phone_media_dir: PathBuf,
    /// Host Mesa shader cache directory bind-mounted to `<rootfs>/var/cache/mesa_shader_cache`.
    pub mesa_cache_dir: PathBuf,
    /// Credentials applied to spawned Arch Linux processes.
    pub creds: net_creds::NetCredentials,
    /// When true, skips privileged namespace/pivot_root and UID/GID drops for offline testing.
    pub dry_run: bool,
    /// Whether to perform `pivot_root` after setting up `CLONE_NEWNS` (ignored when `dry_run`).
    pub enable_pivot_root: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            rootfs: PathBuf::from("/data/andy/arch"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            top_app_cgroup: PathBuf::from("top-app"),
            control_sock: PathBuf::from("/run/andy/linuxd.sock"),
            run_dir: PathBuf::from("/data/andy/run"),
            phone_media_dir: PathBuf::from("/data/media/0"),
            mesa_cache_dir: PathBuf::from("/data/andy/cache/mesa"),
            creds: net_creds::NetCredentials::default(),
            dry_run: false,
            enable_pivot_root: true,
        }
    }
}
