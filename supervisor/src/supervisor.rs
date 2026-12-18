//! Session process supervision: launch, cgroup placement, reaping and shutdown.

use crate::cgroup::{CgroupConfig, CgroupManager, ProcessClass};
use crate::interface::{LaunchSpec, Process, Status};
use crate::mount_ns::{self, MountConfig};
use crate::net_creds::{self, DnsConfig, NetCredentials};
use crate::DaemonConfig;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Failure of a supervisor operation, mapped onto `org.andy.Supervisor` errors.
#[derive(Debug)]
pub enum SupervisorError {
    /// No root file system and no tarball to create it from.
    RootfsMissing { searched: Vec<String> },
    /// A DNS server or search domain is malformed.
    InvalidDns { value: String },
    /// A request field is malformed; carries the parameter path.
    InvalidParameter(&'static str),
    /// The kernel or file system refused an operation.
    System {
        operation: &'static str,
        source: io::Error,
    },
}

impl SupervisorError {
    fn system(operation: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| SupervisorError::System { operation, source }
    }
}

impl std::fmt::Display for SupervisorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SupervisorError::RootfsMissing { searched } => {
                write!(f, "no root file system, searched {}", searched.join(", "))
            }
            SupervisorError::InvalidDns { value } => write!(f, "invalid DNS value {value:?}"),
            SupervisorError::InvalidParameter(p) => write!(f, "invalid parameter {p}"),
            SupervisorError::System { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}

impl std::error::Error for SupervisorError {}

struct ManagedChild {
    pid: u32,
    name: String,
    class: ProcessClass,
    child: Child,
    alive: bool,
    /// Identity (st_dev, st_ino) of the Wayland socket the child was started against.
    display: Option<(u64, u64)>,
}

/// Central runtime state of the supervisor.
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
            session_uid: Some(cfg.creds.uid),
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

    /// Return a `CLOEXEC` duplicate of the persistent container mount-namespace FD, if active.
    pub fn dup_mount_ns_fd(&self) -> io::Result<Option<RawFd>> {
        let Some(fd) = self.container_mnt_ns_fd else {
            return Ok(None);
        };
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(dup))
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
                Ok(Some(_)) => {
                    entry.alive = false;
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
        self.children.retain(|c| c.alive);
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

    /// Move `pid` (verified via `SO_PEERCRED` by the control server) into `gui` or `background`.
    pub fn set_process_class(&mut self, pid: u32, class: ProcessClass) -> io::Result<PathBuf> {
        let cg = self.cgroup.set_process_class(pid, class)?;
        for entry in &mut self.children {
            if entry.alive && entry.pid == pid {
                entry.class = class;
            }
        }
        Ok(cg)
    }

    /// Screen-off deep-sleep freeze/unfreeze of the GUI cgroup.
    /// Before freezing on screen-off (and right after thawing on wake), run `/etc/andy/screen-hook.sh`
    /// if the active Linux profile installed one (e.g. `ext-session-lock-v1` lockscreen), keeping
    /// the supervisor independent of the desktop environment.
    pub fn set_screen_off(&mut self, screen_off: bool) -> io::Result<()> {
        self.reap_exited();
        let gui_pids = self.live_gui_pids();
        if screen_off {
            if self.cgroup.is_frozen(&self.cgroup.gui_dir()) {
                return Ok(());
            }
            if !self.cfg.dry_run && !gui_pids.is_empty() && self.container_mnt_ns_fd.is_some() {
                self.run_screen_hook("lock", Duration::from_millis(1800));
            }
            self.cgroup.set_screen_off(true, &gui_pids)
        } else {
            let res = self.cgroup.set_screen_off(false, &gui_pids);
            if res.is_ok()
                && !self.cfg.dry_run
                && !gui_pids.is_empty()
                && self.container_mnt_ns_fd.is_some()
            {
                self.run_screen_hook("wake", Duration::from_millis(1200));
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
                NetCredentials::reset_child_process_defaults_noalloc();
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
        let mut resolved_profile = profile.to_string();
        let mut script_rel = format!("etc/andy/profiles/{resolved_profile}/rootfs-sync.sh");
        if !self.cfg.rootfs.join(&script_rel).is_file() {
            // If a previously saved session.conf references a renamed profile, fall back to the
            // sole installed profile directory containing `rootfs-sync.sh` and update session.conf.
            let profiles_dir = self.cfg.rootfs.join("etc/andy/profiles");
            let mut candidates = Vec::new();
            if let Ok(entries) = fs::read_dir(&profiles_dir) {
                for ent in entries.flatten() {
                    let path = ent.path();
                    if path.is_dir() && path.join("rootfs-sync.sh").is_file() {
                        if let Some(name) = ent.file_name().to_str() {
                            candidates.push(name.to_string());
                        }
                    }
                }
            }
            if candidates.len() == 1 {
                resolved_profile = candidates.remove(0);
                script_rel = format!("etc/andy/profiles/{resolved_profile}/rootfs-sync.sh");
                let conf_path = self.cfg.rootfs.join("etc/andy/session.conf");
                if let Ok(raw) = fs::read_to_string(&conf_path) {
                    let old_line = format!("ANDY_PROFILE={profile}");
                    let new_line = format!("ANDY_PROFILE={resolved_profile}");
                    if raw.contains(&old_line) {
                        let _ = fs::write(&conf_path, raw.replace(&old_line, &new_line));
                    }
                }
            } else {
                return;
            }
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
                NetCredentials::reset_child_process_defaults_noalloc();
                let _ = libc::setpgid(0, 0);
                mount_ns::join_mount_namespace(mnt_ns_fd)?;
                Ok(())
            });
        }
        run_bounded_child(cmd, Duration::from_secs(30));
    }

    /// Atomically update `<rootfs>/etc/resolv.conf` from Android network callbacks.
    pub fn update_dns(&mut self, dns: DnsConfig) -> Result<PathBuf, SupervisorError> {
        if let Some(value) = dns.first_invalid() {
            return Err(SupervisorError::InvalidDns { value });
        }
        let path = net_creds::write_resolv_conf_atomic(&self.cfg.rootfs, &dns)
            .map_err(SupervisorError::system("write resolv.conf"))?;
        self.dns = dns;
        Ok(path)
    }

    /// True when the root file system carries an os-release(5) file.
    fn rootfs_present(&self) -> bool {
        self.cfg.rootfs.join("etc/os-release").exists()
            || self.cfg.rootfs.join("usr/lib/os-release").exists()
    }

    /// Identity of the Wayland socket in the runtime directory, if one is bound.
    fn display_identity(&self) -> Option<(u64, u64)> {
        fs::metadata(self.cfg.run_dir.join("wayland-0"))
            .ok()
            .map(|m| (m.dev(), m.ino()))
    }

    /// Returns true if the Arch Linux ARM rootfs completed full extraction and contains `andy-session`.
    pub fn is_rootfs_ready(&self) -> bool {
        self.cfg.rootfs.join(".andy-bootstrapped").is_file()
            && self.cfg.rootfs.join("etc/arch-release").is_file()
            && self.cfg.rootfs.join("usr/local/bin/andy-session").is_file()
    }

    /// Unpack the root file system from `ArchLinuxARM-aarch64-latest.tar.gz` with `tar -xzf`,
    /// install `/system_ext/bin/{andy,andy-session}` and configuration files, write
    /// `pacman.conf` (`DisableSandbox`), create user `andy` with the Android supplementary
    /// groups (`1003,1023,3003,3004`) and seed `/etc/resolv.conf`.
    pub fn bootstrap_rootfs(
        &mut self,
        explicit_tarball: Option<&str>,
    ) -> Result<PathBuf, SupervisorError> {
        if self.is_rootfs_ready() {
            return Ok(self.cfg.rootfs.clone());
        }
        let tarball = match explicit_tarball {
            Some(raw) => {
                let p = PathBuf::from(raw);
                if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
                    return Err(SupervisorError::InvalidParameter("tarball"));
                }
                if !p.is_file() {
                    return Err(SupervisorError::RootfsMissing {
                        searched: vec![raw.to_string()],
                    });
                }
                p
            }
            None => {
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
                match candidates.iter().find(|p| p.is_file()) {
                    Some(p) => p.clone(),
                    None => {
                        return Err(SupervisorError::RootfsMissing {
                            searched: candidates
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect(),
                        })
                    }
                }
            }
        };
        self.unpack_rootfs(&tarball)
            .map_err(SupervisorError::system("bootstrap"))?;
        Ok(self.cfg.rootfs.clone())
    }

    fn unpack_rootfs(&self, tarball_path: &Path) -> io::Result<()> {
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
                    .arg(tarball_path)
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
            for link_name in ["andyd", "brightnessctl", "nmcli", "andy-pam-auth", "sudo"] {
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

        fs::write(rootfs.join(".andy-bootstrapped"), "ok\n")
    }

    /// Idempotent session start: returns the live child named like `spec` unless it was
    /// started against a Wayland socket that has since been replaced, in which case the
    /// stale instance and its process group are terminated and a new one is started.
    pub fn ensure_session(&mut self, spec: LaunchSpec) -> Result<Process, SupervisorError> {
        self.ensure_session_with_sync(spec, true)
    }

    /// Like [`Self::ensure_session`], with explicit control over whether privileged profile
    /// rootfs sync is permitted for the caller.
    pub fn ensure_session_with_sync(
        &mut self,
        spec: LaunchSpec,
        allow_profile_sync: bool,
    ) -> Result<Process, SupervisorError> {
        self.reap_exited();
        if let Some(ref raw_name) = spec.name {
            validate_name(raw_name)?;
        }
        let target_name = child_name(&spec, "session");
        let display = self.display_identity();
        let existing = self
            .children
            .iter()
            .find(|c| c.alive && c.name == target_name)
            .map(|c| (c.pid, c.class, c.display));
        match existing {
            Some((pid, class, started_on)) if class != ProcessClass::Gui || started_on == display => {
                let cg = match class {
                    ProcessClass::Gui if self.cgroup.is_focused() && !self.cgroup.is_screen_off() => {
                        self.cgroup.top_app_dir()
                    }
                    ProcessClass::Gui => self.cgroup.gui_dir(),
                    ProcessClass::Background => self.cgroup.background_dir(),
                };
                Ok(Process {
                    pid: i64::from(pid),
                    name: target_name,
                    class,
                    cgroup: cg.display().to_string(),
                })
            }
            Some(_) => {
                self.terminate_named(&target_name);
                self.launch_with_sync(spec, allow_profile_sync)
            }
            None => self.launch_with_sync(spec, allow_profile_sync),
        }
    }

    /// Event-driven wait via `pidfd_open` + `poll` until every target PID exits or `deadline` elapses.
    fn wait_pids_exit(&mut self, pids: &[libc::pid_t], deadline: Instant) {
        let mut fds: Vec<libc::pollfd> = pids
            .iter()
            .filter_map(|&pid| {
                let pfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) } as libc::c_int;
                if pfd >= 0 {
                    Some(libc::pollfd {
                        fd: pfd,
                        events: libc::POLLIN,
                        revents: 0,
                    })
                } else {
                    None
                }
            })
            .collect();
        while !fds.is_empty() {
            self.reap_exited();
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem_ms = (deadline - now).as_millis().min(i32::MAX as u128) as libc::c_int;
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, rem_ms) };
            if rc <= 0 {
                if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            fds.retain(|p| {
                if p.revents != 0 {
                    unsafe { libc::close(p.fd) };
                    false
                } else {
                    true
                }
            });
        }
        for p in fds {
            unsafe { libc::close(p.fd) };
        }
        self.reap_exited();
    }

    /// Terminate every live child called `name` together with its process group.
    fn terminate_named(&mut self, name: &str) {
        if self.cgroup.is_gui_frozen() {
            let _ = self.set_screen_off(false);
        }
        let targets: Vec<libc::pid_t> = self
            .children
            .iter()
            .filter(|c| c.alive && c.name == name)
            .map(|c| c.pid as libc::pid_t)
            .collect();
        if targets.is_empty() {
            return;
        }
        for &pid in &targets {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGTERM);
                let _ = libc::kill(pid, libc::SIGTERM);
            }
        }
        self.wait_pids_exit(&targets, Instant::now() + Duration::from_millis(200));
        // SIGKILL the whole group even when the leader exited on SIGTERM, so descendants
        // that block SIGTERM (compositors, dbus-daemon) do not survive as orphans.
        for &pid in &targets {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
                let _ = libc::kill(pid, libc::SIGKILL);
            }
        }
        for entry in &mut self.children {
            if entry.alive && entry.name == name && entry.child.wait().is_ok() {
                entry.alive = false;
                self.cgroup.remove_dead_pid(entry.pid);
            }
        }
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
    pub fn launch(&mut self, spec: LaunchSpec) -> Result<Process, SupervisorError> {
        self.launch_with_sync(spec, true)
    }

    /// Like [`Self::launch`], with explicit control over whether privileged profile rootfs
    /// sync is permitted (denied for unprivileged `Caller::Session` callers).
    pub fn launch_with_sync(
        &mut self,
        spec: LaunchSpec,
        allow_profile_sync: bool,
    ) -> Result<Process, SupervisorError> {
        self.reap_exited();
        validate_program(&spec.program)?;
        if let Some(ref raw_name) = spec.name {
            validate_name(raw_name)?;
        }
        if !self.cfg.dry_run && !self.is_rootfs_ready() && allow_profile_sync {
            if let Err(err) = self.bootstrap_rootfs(None) {
                if !self.rootfs_present() {
                    return Err(err);
                }
            }
        }
        if !self.cfg.dry_run && !self.rootfs_present() {
            return Err(SupervisorError::RootfsMissing {
                searched: vec![self.cfg.rootfs.display().to_string()],
            });
        }

        // A GUI process started while the screen is off must be able to run.
        if spec.class == ProcessClass::Gui && self.cgroup.is_gui_frozen() {
            self.set_screen_off(false)
                .map_err(SupervisorError::system("thaw gui cgroup"))?;
        }

        let name = child_name(&spec, "child");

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
        let log_open = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o640)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&session_log_path);
        let (stdout_cfg, stderr_cfg) = match log_open {
            Ok(f1) => match f1.try_clone() {
                Ok(f2) => (Stdio::from(f1), Stdio::from(f2)),
                Err(_) => (Stdio::from(f1), Stdio::null()),
            },
            Err(e) => {
                eprintln!(
                    "andy-supervisor: warning: cannot safely open session log {}: {e}; using /dev/null",
                    session_log_path.display()
                );
                (Stdio::null(), Stdio::null())
            }
        };
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg);

        // Keep core WM/DE-agnostic `andy` runtime binaries, GPU/PAM shims, and optional
        // `/system_ext/etc/andy/profiles/*` bundles in sync across OTA updates.
        let mut active_profile = String::from("generic");
        if allow_profile_sync && !self.cfg.dry_run && spec.program == "/usr/local/bin/andy-session" {
            for (src, rel, mode) in [
                ("/system_ext/bin/andy", "usr/local/bin/andy", 0o755u32),
                (
                    "/system_ext/bin/andy-app-window",
                    "usr/local/bin/andy-app-window",
                    0o755u32,
                ),
                (
                    "/system_ext/bin/andy-venus",
                    "usr/local/bin/andy-venus",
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
                for link_name in ["andyd", "brightnessctl", "nmcli", "andy-pam-auth", "sudo"] {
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
            // Sync optional adapter profiles (`/system_ext/etc/andy/profiles/<name>/` -> `<rootfs>/etc/andy/profiles/<name>/`)
            // and prune any stale profile directories that are no longer shipped in `/system_ext/etc/andy/profiles/`.
            let sys_profiles = Path::new("/system_ext/etc/andy/profiles");
            if sys_profiles.is_dir() {
                let dst_profiles = self.cfg.rootfs.join("etc/andy/profiles");
                if let Ok(entries) = fs::read_dir(&dst_profiles) {
                    for ent in entries.flatten() {
                        let name = ent.file_name();
                        if !sys_profiles.join(&name).exists() {
                            let path = ent.path();
                            if path.is_dir() {
                                let _ = fs::remove_dir_all(&path);
                            } else {
                                let _ = fs::remove_file(&path);
                            }
                        }
                    }
                }
                copy_dir_recursive(sys_profiles, &dst_profiles);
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
                    let fd = mount_ns::create_persistent_mount_namespace(&mount_cfg)
                        .map_err(SupervisorError::system("mount namespace"))?;
                    self.container_mnt_ns_fd = Some(fd);
                    fd
                }
            };
            if allow_profile_sync && spec.program == "/usr/local/bin/andy-session" {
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
                    NetCredentials::reset_child_process_defaults_noalloc();
                    let _ = libc::setpgid(0, 0);
                    mount_ns::join_mount_namespace(mnt_ns_fd)?;
                    NetCredentials::apply_in_child_noalloc(uid, gid, &gids)?;
                    Ok(())
                });
            }
        } else {
            unsafe {
                cmd.pre_exec(|| {
                    NetCredentials::reset_child_process_defaults_noalloc();
                    let _ = libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }

        let display = self.display_identity();
        let mut child = cmd.spawn().map_err(SupervisorError::system("spawn"))?;
        let pid = child.id();
        let cgroup_path = match self.cgroup.attach_pid(spec.class, pid) {
            Ok(path) => path,
            Err(err) => {
                let p = pid as libc::pid_t;
                unsafe {
                    let _ = libc::kill(-p, libc::SIGKILL);
                    let _ = libc::kill(p, libc::SIGKILL);
                }
                let _ = child.wait();
                return Err(SupervisorError::system("cgroup attach")(err));
            }
        };

        self.children.push(ManagedChild {
            pid,
            name: name.clone(),
            class: spec.class,
            child,
            alive: true,
            display,
        });

        Ok(Process {
            pid: i64::from(pid),
            name,
            class: spec.class,
            cgroup: cgroup_path.display().to_string(),
        })
    }

    /// Cleanly terminate and reap every supervised child process (`SIGTERM` -> grace -> `SIGKILL`).
    pub fn terminate_all(&mut self, grace: Duration) {
        self.reap_exited();

        // Thaw frozen GUI processes directly without invoking profile `wake` hooks during teardown.
        if self.cgroup.is_gui_frozen() {
            let _ = self.cgroup.set_screen_off(false, &[]);
        }

        let targets: Vec<libc::pid_t> = self
            .children
            .iter()
            .filter(|c| c.alive)
            .map(|c| c.pid as libc::pid_t)
            .collect();
        for &pid in &targets {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGTERM);
                let _ = libc::kill(pid, libc::SIGTERM);
            }
        }

        if !targets.is_empty() && !grace.is_zero() {
            self.wait_pids_exit(&targets, Instant::now() + grace);
        }

        // Escalate remaining live children (and their process groups) to SIGKILL and wait synchronously.
        for entry in &mut self.children {
            if entry.alive {
                let pid = entry.pid as libc::pid_t;
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
                if entry.child.wait().is_ok() {
                    entry.alive = false;
                    self.cgroup.remove_dead_pid(entry.pid);
                }
            }
        }
        self.children.retain(|c| c.alive);

        // Sweep any surviving descendants still present in `andy/gui` or `andy/background`.
        let my_pid = std::process::id();
        for dir in [self.cgroup.gui_dir(), self.cgroup.background_dir()] {
            if let Ok(pids) = self.cgroup.list_pids(&dir) {
                for pid in pids {
                    if pid > 1 && pid != my_pid {
                        unsafe {
                            let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }

    /// Snapshot of the root file system, cgroup and session state.
    pub fn status(&mut self) -> Status {
        self.reap_exited();
        Status {
            rootfs: self.cfg.rootfs.display().to_string(),
            rootfs_ready: self.is_rootfs_ready(),
            focused: self.cgroup.is_focused(),
            screen_off: self.cgroup.is_screen_off(),
            gui_frozen: self.cgroup.is_gui_frozen(),
            background_frozen: self.cgroup.is_background_frozen(),
            uid: i64::from(self.cfg.creds.uid),
            gid: i64::from(self.cfg.creds.gid),
            supplementary_gids: self
                .cfg
                .creds
                .supplementary_gids
                .iter()
                .map(|&g| i64::from(g))
                .collect(),
            dns_servers: self.dns.servers.clone(),
            children: self.children.iter().filter(|c| c.alive).count() as i64,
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
/// the supervisor (`uid=0`, supplementary `gid=10500`, `CAP_FOWNER`, no `CAP_DAC_OVERRIDE`)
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

/// Validate a child name strictly (`[A-Za-z0-9._-]+`, 1..=64 chars, no `/` or `..`).
fn validate_name(name: &str) -> Result<(), SupervisorError> {
    if !is_valid_name(name) {
        return Err(SupervisorError::InvalidParameter("spec.name"));
    }
    Ok(())
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Name of a child: the explicit `name`, else the program's file name, else `fallback`.
fn child_name(spec: &LaunchSpec, fallback: &str) -> String {
    spec.name.clone().unwrap_or_else(|| {
        Path::new(&spec.program)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| is_valid_name(s))
            .unwrap_or(fallback)
            .to_string()
    })
}

/// Programs are absolute paths inside the root file system without `..` components.
fn validate_program(program: &str) -> Result<(), SupervisorError> {
    let path = Path::new(program);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(SupervisorError::InvalidParameter("spec.program"));
    }
    Ok(())
}

fn wait_pidfd_exit(pid: libc::pid_t, timeout: Duration) -> bool {
    let pfd_raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    if pfd_raw < 0 {
        return false;
    }
    let pfd = pfd_raw as RawFd;
    let deadline = Instant::now() + timeout;
    let exited = loop {
        let now = Instant::now();
        if now >= deadline {
            break false;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as libc::c_int;
        let mut pollfd = libc::pollfd {
            fd: pfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pollfd, 1, rem_ms) };
        if rc > 0 {
            break true;
        }
        if rc == 0 {
            break false;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break false;
        }
    };
    unsafe {
        libc::close(pfd);
    }
    exited
}

fn run_bounded_child(mut cmd: Command, timeout: Duration) {
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let pid = child.id() as libc::pid_t;
    if wait_pidfd_exit(pid, timeout) {
        let _ = child.wait();
        return;
    }
    match child.try_wait() {
        Ok(Some(_)) | Err(_) => (),
        Ok(None) => {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
                let _ = libc::kill(pid, libc::SIGKILL);
            }
            let _ = child.wait();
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
    use super::{detect_active_andy_profile, repair_tar_hardlinks_from_log, validate_name};
    use std::fs;

    #[test]
    fn validate_name_rejects_traversal_slashes_and_oversized() {
        assert!(validate_name("andy-session").is_ok());
        assert!(validate_name("app_1.2-beta").is_ok());
        assert!(validate_name(&"a".repeat(64)).is_ok());

        for bad in [
            "",
            ".",
            "..",
            "foo..bar",
            "../evil",
            "dir/child",
            "bad name",
            "bad\nname",
            &"a".repeat(65),
        ] {
            assert!(validate_name(bad).is_err(), "expected {bad:?} to be rejected");
        }
    }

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
