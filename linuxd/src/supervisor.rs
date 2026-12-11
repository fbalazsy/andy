//! Process supervision, lifecycle management, and zombie-free reaping for `andy-linuxd`.

use crate::cgroup::{CgroupConfig, CgroupManager, ProcessClass};
use crate::mount_ns::{self, MountConfig};
use crate::net_creds::{self, DnsConfig, NetCredentials};
use crate::DaemonConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Request parameters for spawning a managed process inside the Arch Linux subsystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_process_class")]
    pub class: ProcessClass,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_process_class() -> ProcessClass {
    ProcessClass::Background
}

/// Public snapshot of a supervised child process returned by `status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSummary {
    pub pid: u32,
    pub name: String,
    pub class: ProcessClass,
    pub program: String,
    pub alive: bool,
    pub exit_code: Option<i32>,
}

/// Public snapshot of the supervisor returned by the `status` control command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub dry_run: bool,
    pub rootfs: String,
    pub rootfs_ready: bool,
    pub cgroup_root: String,
    pub focused: bool,
    pub screen_off: bool,
    pub gui_frozen: bool,
    pub background_frozen: bool,
    pub uid: u32,
    pub gid: u32,
    pub supplementary_gids: Vec<u32>,
    pub dns_servers: Vec<String>,
    pub dns_search: Vec<String>,
    pub children: Vec<ChildSummary>,
}

/// Result returned when a child process is spawned via `launch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchResult {
    pub pid: u32,
    pub name: String,
    pub class: ProcessClass,
    pub cgroup: String,
}

struct ManagedChild {
    pid: u32,
    name: String,
    class: ProcessClass,
    program: String,
    child: Child,
    alive: bool,
    exit_code: Option<i32>,
}

/// Central runtime state of `andy-linuxd`.
pub struct Supervisor {
    cfg: DaemonConfig,
    cgroup: CgroupManager,
    dns: DnsConfig,
    children: Vec<ManagedChild>,
    container_mnt_ns_fd: Option<RawFd>,
    shutdown_requested: bool,
}

impl Supervisor {
    /// Construct and initialize the supervisor (validates credentials, sets up cgroups).
    pub fn new(cfg: DaemonConfig) -> io::Result<Self> {
        cfg.creds.validate()?;
        let cg_cfg = CgroupConfig {
            cgroup_root: cfg.cgroup_root.clone(),
            top_app_rel: cfg.top_app_cgroup.clone(),
            ..Default::default()
        };
        let cgroup = CgroupManager::init(cg_cfg)?;
        Ok(Self {
            cfg,
            cgroup,
            dns: DnsConfig::default(),
            children: Vec::new(),
            container_mnt_ns_fd: None,
            shutdown_requested: false,
        })
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.cfg
    }

    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    pub fn request_shutdown(&mut self) {
        self.shutdown_requested = true;
    }

    /// Reap any exited children without blocking (`WNOHANG` via `Child::try_wait`).
    pub fn reap_exited(&mut self) -> usize {
        let mut reaped = 0usize;
        for entry in &mut self.children {
            if !entry.alive {
                continue;
            }
            match entry.child.try_wait() {
                Ok(Some(status)) => {
                    entry.alive = false;
                    entry.exit_code = status.code();
                    self.cgroup.remove_dead_pid(entry.pid);
                    reaped += 1;
                }
                Ok(None) => {}
                Err(_) => {
                    entry.alive = false;
                    self.cgroup.remove_dead_pid(entry.pid);
                }
            }
        }
        reaped
    }

    /// Return all live PIDs registered under `ProcessClass::Gui`.
    pub fn live_gui_pids(&self) -> Vec<u32> {
        self.children
            .iter()
            .filter(|c| c.alive && c.class == ProcessClass::Gui)
            .map(|c| c.pid)
            .collect()
    }

    /// Foreground handoff into/out of Android `top-app`.
    pub fn set_focus(&mut self, focused: bool) -> io::Result<usize> {
        self.reap_exited();
        let gui_pids = self.live_gui_pids();
        self.cgroup.set_focus(focused, &gui_pids)
    }

    /// Screen-off deep-sleep freeze/unfreeze of the GUI cgroup.
    /// Before freezing on screen-off (and right after thawing on wake), run `/etc/andy/screen-hook.sh`
    /// if the active Linux profile installed one (e.g. `ext-session-lock-v1` lockscreen), keeping
    /// `andy-linuxd` 100% WM/DE/distro-agnostic.
    pub fn set_screen_off(&mut self, screen_off: bool) -> io::Result<()> {
        self.reap_exited();
        let gui_pids = self.live_gui_pids();
        if screen_off {
            if !self.cfg.dry_run && !gui_pids.is_empty() && self.container_mnt_ns_fd.is_some() {
                self.run_screen_hook("lock", Duration::from_millis(800));
            }
            self.cgroup.set_screen_off(true, &gui_pids)
        } else {
            let res = self.cgroup.set_screen_off(false, &gui_pids);
            if res.is_ok()
                && !self.cfg.dry_run
                && !gui_pids.is_empty()
                && self.container_mnt_ns_fd.is_some()
            {
                self.run_screen_hook("wake", Duration::from_millis(400));
            }
            res
        }
    }

    /// Invoke optional profile screen hook (`/etc/andy/screen-hook.sh {lock|wake}` or
    /// `~/.config/andy/screen-hook.sh {lock|wake}`) inside the container mount namespace
    /// with a strict timeout so screen-off/screen-on never blocks or leaves zombies.
    fn run_screen_hook(&self, event: &str, timeout: Duration) {
        let Some(mnt_ns_fd) = self.container_mnt_ns_fd else {
            return;
        };
        let uid = self.cfg.creds.uid;
        let script = format!(
            "export HOME=/home/andy USER=andy XDG_RUNTIME_DIR=/run/user/{uid} \
             ANDY_SCREEN_EVENT={event} PATH=/usr/local/bin:/usr/bin:/bin; \
             for h in \"$HOME/.config/andy/screen-hook.sh\" /etc/andy/screen-hook.sh; do \
               if [ -x \"$h\" ]; then exec \"$h\" {event}; fi; \
             done"
        );
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let uid_t = uid as libc::uid_t;
        let gid_t = self.cfg.creds.gid as libc::gid_t;
        let gids: Vec<libc::gid_t> = self
            .cfg
            .creds
            .supplementary_gids
            .iter()
            .map(|&g| g as libc::gid_t)
            .collect();
        unsafe {
            cmd.pre_exec(move || {
                let _ = libc::setpgid(0, 0);
                mount_ns::join_mount_namespace(mnt_ns_fd)?;
                NetCredentials::apply_in_child_noalloc(uid_t, gid_t, &gids)?;
                Ok(())
            });
        }
        run_bounded_child(cmd, timeout);
    }

    /// Run optional privileged profile sync (`/etc/andy/profiles/<profile>/rootfs-sync.sh / <uid> <gid>`)
    /// inside `mnt_ns_fd` before dropping privileges to the desktop user.
    fn run_profile_rootfs_sync(&self, mnt_ns_fd: RawFd, profile: &str) {
        if profile.is_empty() || profile == "generic" || profile == "none" {
            return;
        }
        if !profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return;
        }
        let script_rel = format!("etc/andy/profiles/{profile}/rootfs-sync.sh");
        if !self.cfg.rootfs.join(&script_rel).is_file() {
            return;
        }
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(format!("/{script_rel}"))
            .arg("/")
            .arg(self.cfg.creds.uid.to_string())
            .arg(self.cfg.creds.gid.to_string())
            .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                let _ = libc::setpgid(0, 0);
                mount_ns::join_mount_namespace(mnt_ns_fd)?;
                Ok(())
            });
        }
        run_bounded_child(cmd, Duration::from_secs(5));
    }

    /// Atomically update `<rootfs>/etc/resolv.conf` from Android network callbacks.
    pub fn update_dns(&mut self, dns: DnsConfig) -> io::Result<PathBuf> {
        let path = net_creds::write_resolv_conf_atomic(&self.cfg.rootfs, &dns)?;
        self.dns = dns;
        Ok(path)
    }

    /// Returns true if the Arch Linux ARM rootfs completed full extraction and contains `andy-session`.
    pub fn is_rootfs_ready(&self) -> bool {
        self.cfg.rootfs.join(".andy-bootstrapped").is_file()
            && self.cfg.rootfs.join("etc/arch-release").is_file()
            && self.cfg.rootfs.join("usr/local/bin/andy-session").is_file()
    }

    /// Zero-ADB, zero-bash native Arch Linux ARM rootfs bootstrap directly inside `andy-linuxd`.
    /// Extracts `ArchLinuxARM-aarch64-latest.tar.gz` via `tar -xzf`, installs `/system_ext/bin/{andy,andy-session}`
    /// and config assets, sets up `pacman.conf` (`DisableSandbox`), user `andy` (`10500:10500`),
    /// Android supplementary groups (`1003,1023,3003,3004`), and seeds `/etc/resolv.conf`.
    pub fn bootstrap_rootfs(&mut self, explicit_tarball: Option<&str>) -> io::Result<Value> {
        if self.is_rootfs_ready() {
            return Ok(json!({
                "bootstrapped": false,
                "already_ready": true,
                "rootfs": self.cfg.rootfs.display().to_string(),
            }));
        }

        let tarball_path = if let Some(raw) = explicit_tarball {
            let p = PathBuf::from(raw);
            if !p.is_absolute()
                || p.components().any(|c| matches!(c, Component::ParentDir))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tarball path must be an absolute path without '..'",
                ));
            }
            if !p.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("tarball not found: {}", p.display()),
                ));
            }
            p
        } else {
            let candidates = [
                self.cfg
                    .mesa_cache_dir
                    .parent()
                    .unwrap_or_else(|| Path::new("/data/andy/cache"))
                    .join("ArchLinuxARM-aarch64-latest.tar.gz"),
                self.cfg
                    .phone_media_dir
                    .join("Download/ArchLinuxARM-aarch64-latest.tar.gz"),
            ];
            candidates
                .into_iter()
                .find(|p| p.is_file())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Arch rootfs tarball not found in /data/andy/cache/ or /storage/emulated/0/Download/ArchLinuxARM-aarch64-latest.tar.gz",
                    )
                })?
        };

        let rootfs = &self.cfg.rootfs;
        // Ensure rootfs `/` and any pre-existing partial directory tree (e.g. from an interrupted
        // extraction) have owner/group rwx modes compatible with uid=0 + gid=10500 without CAP_DAC_OVERRIDE.
        if !rootfs.join(".andy-bootstrapped").is_file() {
            normalize_tree_modes_for_extraction(rootfs);
        } else {
            let _ = fs::set_permissions(rootfs, fs::Permissions::from_mode(0o755));
            let home_andy = rootfs.join("home/andy");
            if home_andy.is_dir() {
                let _ = fs::set_permissions(&home_andy, fs::Permissions::from_mode(0o770));
            }
        }
        let home_andy = rootfs.join("home/andy");

        for rel in [
            "dev",
            "dev/pts",
            "dev/shm",
            "proc",
            "sys",
            "tmp",
            "run/andy",
            "etc/pacman.d",
            "etc/pipewire/pipewire.conf.d",
            "usr/local/bin",
            "home/andy/Phone",
            "var/cache/mesa_shader_cache",
        ] {
            fs::create_dir_all(rootfs.join(rel)).map_err(|e| {
                io::Error::new(e.kind(), format!("mkdir {}: {e}", rootfs.join(rel).display()))
            })?;
        }

        if !rootfs.join(".andy-bootstrapped").is_file() {
            let tar_bin = if Path::new("/system/bin/tar").is_file() {
                "/system/bin/tar"
            } else {
                "tar"
            };
            let log_path = self
                .cfg
                .mesa_cache_dir
                .parent()
                .unwrap_or_else(|| Path::new("/tmp"))
                .join("bootstrap-tar.log");

            // Fast recovery if a full extraction just finished except for Android SELinux-blocked hardlinks.
            let mut extracted_ok = false;
            if rootfs.join("etc/arch-release").is_file()
                && rootfs.join("usr/bin/bash").is_file()
                && log_path.is_file()
            {
                if let Ok(prev_log) = fs::read_to_string(&log_path) {
                    if let Ok(repaired) = repair_tar_hardlinks_from_log(rootfs, &prev_log) {
                        if repaired > 0 {
                            extracted_ok = true;
                            let _ = fs::remove_file(&log_path);
                        }
                    }
                }
            }

            if !extracted_ok {
                let stderr_cfg = fs::File::create(&log_path)
                    .map(Stdio::from)
                    .unwrap_or_else(|_| Stdio::null());
                let status = Command::new(tar_bin)
                    .arg("-xzf")
                    .arg(&tarball_path)
                    .arg("-C")
                    .arg(rootfs)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(stderr_cfg)
                    .status()
                    .map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("spawn {tar_bin} on {}: {e}", tarball_path.display()),
                        )
                    })?;
                let _ = fs::set_permissions(rootfs, fs::Permissions::from_mode(0o755));
                if home_andy.is_dir() {
                    let _ = fs::set_permissions(&home_andy, fs::Permissions::from_mode(0o770));
                }
                if !status.success() {
                    let log_txt = fs::read_to_string(&log_path).unwrap_or_default();
                    let repaired_ok = rootfs.join("etc/arch-release").is_file()
                        && repair_tar_hardlinks_from_log(rootfs, &log_txt).is_ok();
                    if !repaired_ok {
                        let lines: Vec<&str> = log_txt.lines().rev().take(6).collect();
                        let tail = lines.into_iter().rev().collect::<Vec<_>>().join(" | ");
                        return Err(io::Error::other(format!(
                            "tar extraction failed ({status}): {tail}"
                        )));
                    }
                }
                let _ = fs::remove_file(&log_path);
            }
        }

        // Write Android-GKI-compatible pacman.conf (DisableSandbox for GKI 5.10 without Landlock)
        // only when the rootfs tarball hasn't already pre-configured DisableSandbox (e.g. custom rootfs profile).
        let pacman_conf = rootfs.join("etc/pacman.conf");
        let has_disable_sandbox = fs::read_to_string(&pacman_conf)
            .map(|s| s.contains("DisableSandbox"))
            .unwrap_or(false);
        if !has_disable_sandbox {
            fs::write(
                &pacman_conf,
                "[options]\nHoldPkg = pacman glibc\nArchitecture = aarch64\nColor\nParallelDownloads = 5\nDisableSandbox\nSigLevel = Required DatabaseOptional\nLocalFileSigLevel = Optional\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n\n[extra]\nInclude = /etc/pacman.d/mirrorlist\n\n[alarm]\nInclude = /etc/pacman.d/mirrorlist\n\n[aur]\nInclude = /etc/pacman.d/mirrorlist\n",
            )?;
        }

        // Copy core WM/DE-agnostic `andy` binary, `andy-session`, and configs from /system_ext when present.
        let copy_if_exists = |src: &Path, dst: &Path, mode: u32| -> io::Result<()> {
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        io::Error::new(e.kind(), format!("mkdir {}: {e}", parent.display()))
                    })?;
                }
                if dst.exists() {
                    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
                }
                fs::copy(src, dst).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("copy {} -> {}: {e}", src.display(), dst.display()),
                    )
                })?;
                let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
            }
            Ok(())
        };
        copy_if_exists(
            Path::new("/system_ext/bin/andy"),
            &rootfs.join("usr/local/bin/andy"),
            0o755,
        )?;
        if Path::new("/system_ext/bin/andy-session").is_file() {
            copy_if_exists(
                Path::new("/system_ext/bin/andy-session"),
                &rootfs.join("usr/local/bin/andy-session"),
                0o755,
            )?;
        } else {
            copy_if_exists(
                Path::new("/system_ext/etc/andy/andy-session.sh"),
                &rootfs.join("usr/local/bin/andy-session"),
                0o755,
            )?;
        }
        if rootfs.join("usr/local/bin/andy").is_file() {
            for link_name in ["andyd", "brightnessctl", "nmcli", "andy-pam-auth"] {
                let dst = rootfs.join("usr/local/bin").join(link_name);
                if dst.symlink_metadata().is_err() {
                    let _ = unix_fs::symlink("andy", dst);
                }
            }
        }
        copy_if_exists(
            Path::new("/system_ext/etc/andy/makepkg-andy.conf"),
            &rootfs.join("etc/makepkg-andy.conf"),
            0o644,
        )?;
        copy_if_exists(
            Path::new("/system_ext/etc/andy/pipewire-aaudio.conf"),
            &rootfs.join("etc/pipewire/pipewire.conf.d/10-andy-aaudio.conf"),
            0o644,
        )?;

        // Ensure user `andy` and Android supplementary groups exist inside rootfs /etc/{passwd,group}.
        let uid = self.cfg.creds.uid;
        let gid = self.cfg.creds.gid;
        let group_path = rootfs.join("etc/group");
        let mut group_txt = fs::read_to_string(&group_path).unwrap_or_default();
        for (name, id, members) in [
            ("aid_graphics", 1003u32, "andy"),
            ("aid_media_rw", 1023u32, "andy"),
            ("aid_inet", 3003u32, "andy"),
            ("aid_net_raw", 3004u32, "andy"),
            ("andy", gid, ""),
        ] {
            if !group_txt.lines().any(|l| l.starts_with(&format!("{name}:"))) {
                if !group_txt.is_empty() && !group_txt.ends_with('\n') {
                    group_txt.push('\n');
                }
                group_txt.push_str(&format!("{name}:x:{id}:{members}\n"));
            }
        }
        fs::write(&group_path, group_txt)
            .map_err(|e| io::Error::new(e.kind(), format!("write {}: {e}", group_path.display())))?;

        let passwd_path = rootfs.join("etc/passwd");
        let mut passwd_txt = fs::read_to_string(&passwd_path).unwrap_or_default();
        if !passwd_txt.lines().any(|l| l.starts_with("andy:")) {
            if !passwd_txt.is_empty() && !passwd_txt.ends_with('\n') {
                passwd_txt.push('\n');
            }
            passwd_txt.push_str(&format!(
                "andy:x:{uid}:{gid}:Andy User:/home/andy:/bin/bash\n"
            ));
            fs::write(&passwd_path, passwd_txt).map_err(|e| {
                io::Error::new(e.kind(), format!("write {}: {e}", passwd_path.display()))
            })?;
        }

        if !rootfs.join("etc/resolv.conf").exists() {
            let seed = DnsConfig {
                servers: vec!["1.1.1.1".into(), "9.9.9.9".into()],
                search: Vec::new(),
            };
            let _ = net_creds::write_resolv_conf_atomic(rootfs, &seed);
        }

        if !self.cfg.dry_run {
            let home_c = std::ffi::CString::new(
                rootfs.join("home/andy").to_string_lossy().as_bytes(),
            )
            .ok();
            if let Some(c) = home_c {
                unsafe {
                    let _ = libc::chown(c.as_ptr(), uid as libc::uid_t, gid as libc::gid_t);
                }
            }
        }

        fs::write(rootfs.join(".andy-bootstrapped"), "ok\n")?;

        Ok(json!({
            "bootstrapped": true,
            "tarball": tarball_path.display().to_string(),
            "rootfs": rootfs.display().to_string(),
            "rootfs_ready": self.is_rootfs_ready(),
        }))
    }

    /// Idempotent launch: if a live child with the same `name` (or program basename) is
    /// already running, return it without spawning a duplicate.
    pub fn ensure_session(&mut self, spec: LaunchSpec) -> io::Result<LaunchResult> {
        self.reap_exited();
        let target_name = spec.name.clone().unwrap_or_else(|| {
            PathBuf::from(&spec.program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("session")
                .to_string()
        });
        if let Some(existing) = self
            .children
            .iter()
            .find(|c| c.alive && c.name == target_name)
        {
            let cg = match existing.class {
                ProcessClass::Gui if self.cgroup.is_focused() && !self.cgroup.is_screen_off() => {
                    self.cgroup.top_app_dir()
                }
                ProcessClass::Gui => self.cgroup.gui_dir(),
                ProcessClass::Background => self.cgroup.background_dir(),
            };
            return Ok(LaunchResult {
                pid: existing.pid,
                name: existing.name.clone(),
                class: existing.class,
                cgroup: cg.display().to_string(),
            });
        }
        self.launch(spec)
    }

    /// Force-restart a session: cleanly terminates any existing live child (and its entire
    /// process group) matching `name`, clears stale container runtime bus sockets, and spawns
    /// a fresh instance connected to the current Wayland host socket.
    pub fn restart_session(&mut self, spec: LaunchSpec) -> io::Result<LaunchResult> {
        self.reap_exited();
        let target_name = spec.name.clone().unwrap_or_else(|| {
            PathBuf::from(&spec.program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("session")
                .to_string()
        });

        if self.cgroup.is_gui_frozen() {
            let _ = self.set_screen_off(false);
        }

        let mut target_pids: Vec<libc::pid_t> = Vec::new();
        for entry in &self.children {
            if entry.alive && entry.name == target_name {
                let pid = entry.pid as libc::pid_t;
                target_pids.push(pid);
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGTERM);
                    let _ = libc::kill(pid, libc::SIGTERM);
                }
            }
        }

        if !target_pids.is_empty() {
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                self.reap_exited();
                if !self
                    .children
                    .iter()
                    .any(|c| c.alive && c.name == target_name)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Always send SIGKILL to `-pgid` even if the top-level shell exited on SIGTERM, so
            // descendants holding `signalfd(SIGTERM)` (e.g. Hyprland/dbus-daemon) never survive as orphans.
            for &pid in &target_pids {
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
            }
            for entry in &mut self.children {
                if entry.alive && entry.name == target_name {
                    if let Ok(status) = entry.child.wait() {
                        entry.alive = false;
                        entry.exit_code = status.code();
                        self.cgroup.remove_dead_pid(entry.pid);
                    }
                }
            }
        }

        self.launch(spec)
    }

    /// Spawn a supervised Arch Linux child process in the appropriate cgroup.
    ///
    /// In production mode (`dry_run == false`), the child enters `CLONE_NEWNS` +
    /// private `/dev` tmpfs + `pivot_root` into `cfg.rootfs`, then drops to the
    /// configured `netd`-routable UID and Android supplementary GIDs before `exec`.
    ///
    /// In `--dry-run` mode, the child is spawned directly on the host without
    /// privileged mount/credential syscalls so offline E2E tests can exercise the
    /// full cgroup + reaping + shutdown pipeline unprivileged.
    pub fn launch(&mut self, spec: LaunchSpec) -> io::Result<LaunchResult> {
        self.reap_exited();
        if spec.program.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "launch requires a non-empty program path",
            ));
        }

        // If launching a GUI app while frozen, thaw the GUI cgroup so the process can run.
        if spec.class == ProcessClass::Gui && self.cgroup.is_gui_frozen() {
            self.set_screen_off(false)?;
        }

        let name = spec.name.clone().unwrap_or_else(|| {
            PathBuf::from(&spec.program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("child")
                .to_string()
        });

        let mut cmd = Command::new(&spec.program);
        let session_log_path = {
            let dl_dir = self.cfg.phone_media_dir.join("Download");
            if dl_dir.join(".andy-debug-log").is_file() {
                dl_dir.join(format!("andy-{name}.log"))
            } else {
                self.cfg
                    .mesa_cache_dir
                    .parent()
                    .unwrap_or_else(|| Path::new("/tmp"))
                    .join(format!("andy-{name}.log"))
            }
        };
        let (stdout_cfg, stderr_cfg) = match fs::File::create(&session_log_path) {
            Ok(f1) => match f1.try_clone() {
                Ok(f2) => (Stdio::from(f1), Stdio::from(f2)),
                Err(_) => (Stdio::from(f1), Stdio::null()),
            },
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg);

        // Keep core WM/DE-agnostic `andy` runtime binaries, GPU/PAM shims, and optional
        // `/system_ext/etc/andy/profiles/*` bundles in sync across OTA updates.
        let mut active_profile = String::from("generic");
        if !self.cfg.dry_run && spec.program == "/usr/local/bin/andy-session" {
            for (src, rel, mode) in [
                ("/system_ext/bin/andy", "usr/local/bin/andy", 0o755u32),
                (
                    "/system_ext/bin/andy-app-window",
                    "usr/local/bin/andy-app-window",
                    0o755u32,
                ),
                (
                    "/system_ext/bin/andy-universal",
                    "usr/local/bin/andy-universal",
                    0o755u32,
                ),
                (
                    "/system_ext/bin/andy-session",
                    "usr/local/bin/andy-session",
                    0o755u32,
                ),
                (
                    "/system_ext/bin/virgl_test_server",
                    "usr/bin/virgl_test_server",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libandy_kgsl_egl.so",
                    "usr/local/lib/libandy_kgsl_egl.so",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/virgl_render_server",
                    "usr/lib/virgl_render_server",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libvirglrenderer.so.1.11.0",
                    "usr/lib/libvirglrenderer.so.1.11.0",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libvulkan_virtio.so",
                    "usr/lib/libvulkan_virtio.so",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/virtio_icd.aarch64.json",
                    "usr/share/vulkan/icd.d/virtio_icd.aarch64.json",
                    0o644u32,
                ),
                (
                    "/system_ext/etc/andy/libaquamarine.so.0.16.0",
                    "usr/lib/libaquamarine.so.0.16.0",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libvulkan_freedreno.so",
                    "usr/lib/libvulkan_freedreno.so",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libcamera.so.0.7.2",
                    "usr/lib/libcamera.so.0.7.2",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/libcamera-base.so.0.7.2",
                    "usr/lib/libcamera-base.so.0.7.2",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/pam_andy.so",
                    "usr/lib/security/pam_andy.so",
                    0o755u32,
                ),
                (
                    "/system_ext/etc/andy/makepkg-andy.conf",
                    "etc/makepkg-andy.conf",
                    0o644u32,
                ),
                (
                    "/system_ext/etc/andy/pipewire-aaudio.conf",
                    "etc/pipewire/pipewire.conf.d/10-andy-aaudio.conf",
                    0o644u32,
                ),
            ] {
                if Path::new(src).is_file() {
                    let dst = self.cfg.rootfs.join(rel);
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::copy(src, &dst);
                    let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(mode));
                }
            }
            if self
                .cfg
                .rootfs
                .join("usr/lib/libvirglrenderer.so.1.11.0")
                .is_file()
            {
                for (link_name, target) in [
                    ("libvirglrenderer.so.1", "libvirglrenderer.so.1.11.0"),
                    ("libvirglrenderer.so", "libvirglrenderer.so.1"),
                ] {
                    let dst = self.cfg.rootfs.join("usr/lib").join(link_name);
                    let _ = fs::remove_file(&dst);
                    let _ = unix_fs::symlink(target, dst);
                }
            }
            if self.cfg.rootfs.join("usr/local/bin/andy").is_file() {
                for link_name in ["andyd", "brightnessctl", "nmcli", "andy-pam-auth"] {
                    let dst = self.cfg.rootfs.join("usr/local/bin").join(link_name);
                    if dst.symlink_metadata().is_err() {
                        let _ = unix_fs::symlink("andy", dst);
                    }
                }
            }
            // Install generic MS_NOSUID-compatible PAM stack (`/etc/pam.d/andy-auth` -> `pam_andy.so`).
            let pam_path = self.cfg.rootfs.join("etc/pam.d/andy-auth");
            if fs::read_to_string(&pam_path)
                .map(|s| !s.contains("pam_andy.so"))
                .unwrap_or(true)
            {
                if let Some(parent) = pam_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let pam_stanza = "#%PAM-1.0\n\
                    auth       required    pam_andy.so\n\
                    account    required    pam_permit.so\n";
                let _ = fs::write(&pam_path, pam_stanza);
                let _ = fs::set_permissions(&pam_path, fs::Permissions::from_mode(0o644));
            }
            // Sync optional adapter profiles (`/system_ext/etc/andy/profiles/<name>/` -> `<rootfs>/etc/andy/profiles/<name>/`).
            let sys_profiles = Path::new("/system_ext/etc/andy/profiles");
            if sys_profiles.is_dir() {
                copy_dir_recursive(sys_profiles, &self.cfg.rootfs.join("etc/andy/profiles"));
            }
            active_profile = spec
                .env
                .get("ANDY_PROFILE")
                .cloned()
                .unwrap_or_else(|| detect_active_andy_profile(&self.cfg.rootfs));
        }

        for (k, v) in mount_ns::arch_default_env_for_uid(self.cfg.creds.uid) {
            if !spec.env.contains_key(k) {
                cmd.env(k, v);
            }
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        if !self.cfg.dry_run {
            let mnt_ns_fd = match self.container_mnt_ns_fd {
                Some(fd) => fd,
                None => {
                    let mount_cfg = MountConfig {
                        rootfs: self.cfg.rootfs.clone(),
                        phone_media_src: self.cfg.phone_media_dir.clone(),
                        mesa_cache_src: self.cfg.mesa_cache_dir.clone(),
                        run_andy_src: self.cfg.run_dir.clone(),
                        pivot_root: self.cfg.enable_pivot_root,
                        runtime_uid: self.cfg.creds.uid,
                        runtime_gid: self.cfg.creds.gid,
                    };
                    let fd = mount_ns::create_persistent_mount_namespace(&mount_cfg)?;
                    self.container_mnt_ns_fd = Some(fd);
                    fd
                }
            };
            if spec.program == "/usr/local/bin/andy-session" {
                self.run_profile_rootfs_sync(mnt_ns_fd, &active_profile);
            }
            let uid = self.cfg.creds.uid as libc::uid_t;
            let gid = self.cfg.creds.gid as libc::gid_t;
            let gids: Vec<libc::gid_t> = self
                .cfg
                .creds
                .supplementary_gids
                .iter()
                .map(|&g| g as libc::gid_t)
                .collect();

            // SAFETY: runs strictly in the freshly forked child right before exec (zero heap alloc).
            unsafe {
                cmd.pre_exec(move || {
                    let _ = libc::setpgid(0, 0);
                    mount_ns::join_mount_namespace(mnt_ns_fd)?;
                    NetCredentials::apply_in_child_noalloc(uid, gid, &gids)?;
                    Ok(())
                });
            }
        } else {
            unsafe {
                cmd.pre_exec(|| {
                    let _ = libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }

        let child = cmd.spawn()?;
        let pid = child.id();
        let cgroup_path = self.cgroup.attach_pid(spec.class, pid)?;

        self.children.push(ManagedChild {
            pid,
            name: name.clone(),
            class: spec.class,
            program: spec.program,
            child,
            alive: true,
            exit_code: None,
        });

        Ok(LaunchResult {
            pid,
            name,
            class: spec.class,
            cgroup: cgroup_path.display().to_string(),
        })
    }

    /// Cleanly terminate and reap every supervised child process (`SIGTERM` -> grace -> `SIGKILL`).
    pub fn terminate_all(&mut self, grace: Duration) {
        self.reap_exited();

        // Thaw frozen GUI processes so they can observe SIGTERM/SIGKILL cleanly.
        if self.cgroup.is_gui_frozen() {
            let _ = self.set_screen_off(false);
        }

        for entry in &self.children {
            if entry.alive {
                unsafe {
                    libc::kill(entry.pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }

        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            self.reap_exited();
            if self.children.iter().all(|c| !c.alive) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // Escalate remaining live children to SIGKILL and wait synchronously to leave zero zombies.
        for entry in &mut self.children {
            if entry.alive {
                unsafe {
                    libc::kill(entry.pid as libc::pid_t, libc::SIGKILL);
                }
                if let Ok(status) = entry.child.wait() {
                    entry.alive = false;
                    entry.exit_code = status.code();
                    self.cgroup.remove_dead_pid(entry.pid);
                }
            }
        }
    }

    /// Produce a full JSON-serializable status snapshot.
    pub fn status(&mut self) -> StatusSnapshot {
        self.reap_exited();
        let children = self
            .children
            .iter()
            .map(|c| ChildSummary {
                pid: c.pid,
                name: c.name.clone(),
                class: c.class,
                program: c.program.clone(),
                alive: c.alive,
                exit_code: c.exit_code,
            })
            .collect();

        StatusSnapshot {
            dry_run: self.cfg.dry_run,
            rootfs: self.cfg.rootfs.display().to_string(),
            rootfs_ready: self.is_rootfs_ready(),
            cgroup_root: self.cfg.cgroup_root.display().to_string(),
            focused: self.cgroup.is_focused(),
            screen_off: self.cgroup.is_screen_off(),
            gui_frozen: self.cgroup.is_gui_frozen(),
            background_frozen: self.cgroup.is_background_frozen(),
            uid: self.cfg.creds.uid,
            gid: self.cfg.creds.gid,
            supplementary_gids: self.cfg.creds.supplementary_gids.clone(),
            dns_servers: self.dns.servers.clone(),
            dns_search: self.dns.search.clone(),
            children,
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Some(fd) = self.container_mnt_ns_fd.take() {
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
}

/// Ensure pre-existing directories/files inside an incomplete rootfs tree are writable by
/// `andy-linuxd` (`uid=0`, supplementary `gid=10500`, `CAP_FOWNER`, no `CAP_DAC_OVERRIDE`)
/// before `tar -xzf` overwrites them. Never follows symlinks.
fn normalize_tree_modes_for_extraction(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return;
    }
    if ft.is_dir() {
        let mode = meta.permissions().mode() & 0o7777;
        if (mode & 0o775) != 0o775 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o775));
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                normalize_tree_modes_for_extraction(&entry.path());
            }
        }
    } else if ft.is_file() {
        let mode = meta.permissions().mode() & 0o7777;
        if (mode & 0o660) != 0o660 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o660));
        }
    }
}

/// Convert Android SELinux-blocked `link(2)` hardlinks AND Toybox `0.8.12-android`
/// chroot-skipped absolute symlinks reported in `bootstrap-tar.log`:
///   - `tar: can't link './dst' -> './src': Permission denied`
///   - `tar: './dst' /abs/target not under '/data/andy/arch'`
///
/// Fails if any unexpected error line appears in `log_txt`.
fn repair_tar_hardlinks_from_log(rootfs: &Path, log_txt: &str) -> Result<usize, String> {
    let mut repaired = 0usize;
    let not_under_suffix = format!(" not under '{}'", rootfs.display());
    let clean_rel = |p: &str| -> Result<PathBuf, String> {
        let trimmed = p.trim_start_matches("./").trim_start_matches('/');
        let pb = PathBuf::from(trimmed);
        if pb.as_os_str().is_empty()
            || pb
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(format!("unsafe tar link path: {p}"));
        }
        Ok(pb)
    };
    let chown_if_home = |dst_rel: &Path, dst_full: &Path| {
        if dst_rel.starts_with("home/andy") {
            if let Ok(c_dst) = std::ffi::CString::new(dst_full.to_string_lossy().as_bytes()) {
                unsafe {
                    let _ = libc::lchown(c_dst.as_ptr(), 10500, 10500);
                }
            }
        }
    };

    for raw_line in log_txt.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line == "tar: had errors" {
            continue;
        }
        // Pattern 1: Toybox absolute symlink inside chroot:
        // `tar: './home/andy/...' /usr/share/... not under '/data/andy/arch'`
        if let Some(after_q) = line.strip_prefix("tar: '") {
            if let Some(without_suf) = after_q.strip_suffix(&not_under_suffix) {
                if let Some((dst_raw, abs_target)) = without_suf.split_once("' ") {
                    let dst_rel = clean_rel(dst_raw)?;
                    let dst_full = rootfs.join(&dst_rel);
                    if let Some(parent) = dst_full.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::remove_file(&dst_full);
                    unix_fs::symlink(abs_target, &dst_full).map_err(|e| {
                        format!("symlink {} -> {abs_target}: {e}", dst_full.display())
                    })?;
                    chown_if_home(&dst_rel, &dst_full);
                    repaired += 1;
                    continue;
                }
            }
        }
        // Pattern 2: SELinux-blocked hardlink:
        // `tar: can't link './dst' -> './src': Permission denied`
        let Some(after_prefix) = line
            .strip_prefix("tar: can't link '")
            .or_else(|| line.strip_prefix("tar: cannot link '"))
        else {
            return Err(line.to_string());
        };
        let Some((dst_raw, rest)) = after_prefix.split_once("' -> '") else {
            return Err(line.to_string());
        };
        let Some((src_raw, _err_msg)) = rest.split_once("':") else {
            return Err(line.to_string());
        };
        let dst_rel = clean_rel(dst_raw)?;
        let src_rel = clean_rel(src_raw)?;
        let dst_full = rootfs.join(&dst_rel);
        let src_full = rootfs.join(&src_rel);
        if !src_full.exists() {
            continue;
        }
        let dst_comps: Vec<_> = dst_rel.components().collect();
        let src_comps: Vec<_> = src_rel.components().collect();
        let dst_dir_comps = &dst_comps[..dst_comps.len().saturating_sub(1)];
        let mut common = 0usize;
        while common < dst_dir_comps.len()
            && common < src_comps.len()
            && dst_dir_comps[common] == src_comps[common]
        {
            common += 1;
        }
        let mut rel_target = PathBuf::new();
        for _ in common..dst_dir_comps.len() {
            rel_target.push("..");
        }
        for c in &src_comps[common..] {
            rel_target.push(c.as_os_str());
        }
        if let Some(parent) = dst_full.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&dst_full);
        unix_fs::symlink(&rel_target, &dst_full)
            .map_err(|e| format!("symlink {} -> {}: {e}", dst_full.display(), rel_target.display()))?;
        chown_if_home(&dst_rel, &dst_full);
        repaired += 1;
    }
    Ok(repaired)
}

fn run_bounded_child(mut cmd: Command, timeout: Duration) {
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let pid = child.id() as libc::pid_t;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGKILL);
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

fn copy_dir_recursive(src_dir: &Path, dst_dir: &Path) {
    let Ok(entries) = fs::read_dir(src_dir) else {
        return;
    };
    let _ = fs::create_dir_all(dst_dir);
    for entry in entries.flatten() {
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());
        let Ok(meta) = fs::symlink_metadata(&src_path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else if meta.file_type().is_file() {
            let _ = fs::copy(&src_path, &dst_path);
            let mode = if src_path.extension().and_then(|s| s.to_str()) == Some("sh")
                || src_path.extension().and_then(|s| s.to_str()) == Some("py")
                || (meta.permissions().mode() & 0o111) != 0
            {
                0o755
            } else {
                0o644
            };
            let _ = fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode));
        }
    }
}

fn detect_active_andy_profile(rootfs: &Path) -> String {
    for rel in [
        "home/andy/.config/andy/session.conf",
        "etc/andy/session.conf",
    ] {
        let Ok(txt) = fs::read_to_string(rootfs.join(rel)) else {
            continue;
        };
        for raw_line in txt.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let stripped = line.strip_prefix("export ").unwrap_or(line).trim();
            if let Some(val) = stripped.strip_prefix("ANDY_PROFILE=") {
                let clean = val
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !clean.is_empty()
                    && clean
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return clean.to_string();
                }
            }
        }
    }
    String::from("generic")
}

#[cfg(test)]
mod hardlink_repair_tests {
    use super::{detect_active_andy_profile, repair_tar_hardlinks_from_log};
    use std::fs;

    #[test]
    fn profile_detection_defaults_to_generic_and_reads_session_conf() {
        let root = std::env::temp_dir().join(format!("andy-prof-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("etc/andy")).unwrap();
        assert_eq!(detect_active_andy_profile(&root), "generic");

        fs::write(
            root.join("etc/andy/session.conf"),
            "# comment\nANDY_PROFILE=\"sway\"\nANDY_SESSION=hyprland\n",
        )
        .unwrap();
        assert_eq!(detect_active_andy_profile(&root), "sway");

        fs::create_dir_all(root.join("home/andy/.config/andy")).unwrap();
        fs::write(
            root.join("home/andy/.config/andy/session.conf"),
            "export ANDY_PROFILE=plasma-mobile\n",
        )
        .unwrap();
        assert_eq!(detect_active_andy_profile(&root), "plasma-mobile");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn converts_toybox_tar_hardlink_errors_into_working_relative_symlinks() {
        let root = std::env::temp_dir().join(format!("andy-hl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("usr/lib/qt6/bin")).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("usr/lib/getconf")).unwrap();
        fs::write(root.join("usr/lib/qt6/bin/qmake"), b"qmake-bin").unwrap();
        fs::write(root.join("usr/bin/getconf"), b"getconf-bin").unwrap();

        let log = format!("\
tar: can't link './usr/lib/qt6/bin/qmake6' -> './usr/lib/qt6/bin/qmake': Permission denied
tar: can't link './usr/lib/getconf/POSIX_V6_LP64_OFF64' -> './usr/bin/getconf': Permission denied
tar: './etc/localtime' /usr/share/zoneinfo/UTC not under '{}'
tar: had errors
", root.display());
        let count = repair_tar_hardlinks_from_log(&root, &log).unwrap();
        assert_eq!(count, 3);
        assert_eq!(
            fs::read_link(root.join("etc/localtime")).unwrap().to_str().unwrap(),
            "/usr/share/zoneinfo/UTC"
        );
        assert_eq!(
            fs::read(root.join("usr/lib/qt6/bin/qmake6")).unwrap(),
            b"qmake-bin"
        );
        assert_eq!(
            fs::read(root.join("usr/lib/getconf/POSIX_V6_LP64_OFF64")).unwrap(),
            b"getconf-bin"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
