//! andy-supervisor: Android init service that owns the Linux root file system.
//!
//! Builds the private mount namespace (`CLONE_NEWNS` + `pivot_root`), the private
//! `/dev`, starts session processes with the session credentials, places them in
//! cgroups and reaps them. Its control interface is the Varlink service
//! `org.andy.Supervisor` (spec/interfaces/org.andy.Supervisor.yaml).
//!
//! Targets stock Android GKI kernels where `CONFIG_NAMESPACES`, `CONFIG_CGROUPS`,
//! `CONFIG_CGROUP_FREEZER`, `CONFIG_CPUSETS`, `CONFIG_UCLAMP_TASK` and
//! `CONFIG_DMABUF_HEAPS` are built in, while `CONFIG_PID_NS` and `CONFIG_SYSVIPC`
//! may be disabled.

#![allow(
    missing_docs,
    clippy::undocumented_unsafe_blocks,
    clippy::write_with_newline,
    clippy::unnecessary_cast,
    clippy::suspicious_open_options
)]

pub mod cgroup;
pub mod control;
pub mod interface;
pub mod mount_ns;
pub mod net_creds;
pub mod supervisor;
pub mod varlink;

use std::path::PathBuf;

/// Runtime configuration of the supervisor.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Native F2FS Arch Linux ARM rootfs directory (zero loopback image).
    pub rootfs: PathBuf,
    /// Root of the cgroup v2 hierarchy (overridable for offline tests).
    pub cgroup_root: PathBuf,
    /// Relative path under `cgroup_root` for Android's `top-app` cgroup.
    pub top_app_cgroup: PathBuf,
    /// Varlink socket serving `org.andy.Supervisor`.
    pub control_sock: PathBuf,
    /// Runtime directory, bind mounted at `/run/andy` in the session namespace.
    pub run_dir: PathBuf,
    /// Host Android shared storage directory bind mounted at `<rootfs>/home/andy/Phone`.
    pub phone_media_dir: PathBuf,
    /// Host Mesa shader cache directory bind-mounted to `<rootfs>/var/cache/mesa_shader_cache`.
    pub mesa_cache_dir: PathBuf,
    /// Credentials applied to spawned Arch Linux processes.
    pub creds: net_creds::NetCredentials,
    /// Android packages whose uid may call the control interface besides uid 0 and
    /// the session uid.
    pub peer_packages: Vec<String>,
    /// Package database mapping package names to uids (`packages.list`).
    pub packages_list: PathBuf,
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
            control_sock: PathBuf::from("/data/andy/run/org.andy.Supervisor"),
            run_dir: PathBuf::from("/data/andy/run"),
            phone_media_dir: PathBuf::from("/data/media/0"),
            mesa_cache_dir: PathBuf::from("/data/andy/cache/mesa"),
            creds: net_creds::NetCredentials::default(),
            peer_packages: Vec::new(),
            packages_list: PathBuf::from("/data/system/packages.list"),
            dry_run: false,
            enable_pivot_root: true,
        }
    }
}
