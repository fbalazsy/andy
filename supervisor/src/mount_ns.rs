//! Mount namespace (`CLONE_NEWNS`) and root file system setup for the supervisor.
//!
//! Preserves 100% unmodified stock GKI `5.10.246` `boot.img`/KMI by never using
//! `CLONE_NEWPID` (`CONFIG_PID_NS`) or SysV IPC (`CONFIG_SYSVIPC`).

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs as unix_fs;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

/// Device nodes exposed inside the private `tmpfs` `/dev` mount.
///
/// Nodes marked `required: false` (e.g., `/dev/kgsl-3d0`, `/dev/dma_heap/system`)
/// are hardware-specific and skipped gracefully on non-Qualcomm hosts or offline
/// test environments when absent on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceNodeSpec {
    pub path: &'static str,
    pub required: bool,
}

/// Canonical device node list mounted into `<rootfs>/dev`.
pub const DEVICE_NODES: &[DeviceNodeSpec] = &[
    DeviceNodeSpec {
        path: "/dev/kgsl-3d0",
        required: false,
    },
    DeviceNodeSpec {
        path: "/dev/dma_heap/system",
        required: false,
    },
    DeviceNodeSpec {
        path: "/dev/null",
        required: true,
    },
    DeviceNodeSpec {
        path: "/dev/zero",
        required: true,
    },
    DeviceNodeSpec {
        path: "/dev/full",
        required: false,
    },
    DeviceNodeSpec {
        path: "/dev/random",
        required: true,
    },
    DeviceNodeSpec {
        path: "/dev/urandom",
        required: true,
    },
    DeviceNodeSpec {
        path: "/dev/tty",
        required: false,
    },
];

/// Configuration for setting up the Arch Linux ARM mount namespace.
#[derive(Debug, Clone)]
pub struct MountConfig {
    /// Native F2FS directory holding the Arch Linux ARM rootfs (e.g., `/data/andy/arch`).
    pub rootfs: PathBuf,
    /// Host Android shared media directory (`/data/media/0` -> `<rootfs>/home/andy/Phone`).
    pub phone_media_src: PathBuf,
    /// Host Mesa shader cache (`/data/andy/cache/mesa` -> `<rootfs>/var/cache/mesa_shader_cache`).
    pub mesa_cache_src: PathBuf,
    /// Host runtime socket directory (`/data/andy/run` -> `<rootfs>/run/andy`).
    pub run_andy_src: PathBuf,
    /// Perform `pivot_root` after preparing mounts inside `CLONE_NEWNS`.
    pub pivot_root: bool,
    /// Unprivileged Arch user UID owning `/run/user/<uid>` (`0700` `XDG_RUNTIME_DIR`).
    pub runtime_uid: u32,
    /// Unprivileged Arch primary GID owning `/run/user/<uid>`.
    pub runtime_gid: u32,
}

impl Default for MountConfig {
    fn default() -> Self {
        Self {
            rootfs: PathBuf::from("/data/andy/arch"),
            phone_media_src: PathBuf::from("/data/media/0"),
            mesa_cache_src: PathBuf::from("/data/andy/cache/mesa"),
            run_andy_src: PathBuf::from("/data/andy/run"),
            pivot_root: true,
            runtime_uid: 10500,
            runtime_gid: 10500,
        }
    }
}

/// Summary of mount operations performed (or planned in dry-run mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountReport {
    pub rootfs: PathBuf,
    pub dev_tmpfs_flags: u64,
    pub bound_devices: Vec<String>,
    pub skipped_devices: Vec<String>,
    pub bind_mounts: Vec<(PathBuf, PathBuf)>,
    pub pivoted: bool,
}

/// Mount flags used for the private `/dev` tmpfs.
///
/// Deliberately includes `MS_NOSUID` and omits `MS_NODEV` so character devices
/// (`/dev/kgsl-3d0`, `/dev/dma_heap/system`, `/dev/null`, etc.) remain usable
/// even when `/data` itself is mounted `nosuid,nodev`.
pub const DEV_TMPFS_FLAGS: u64 = libc::MS_NOSUID as u64;

/// Mount options string for the private `/dev` tmpfs.
pub const DEV_TMPFS_DATA: &str = "mode=0755,size=16m";

/// Default environment variables exported into Arch Linux ARM processes.
///
/// Configures `fakeroot-tcp` for `makepkg` compatibility without `CONFIG_SYSVIPC`,
/// plus Mesa shader cache and Wayland/Aquamarine runtime defaults.
pub fn arch_default_env() -> Vec<(&'static str, String)> {
    arch_default_env_for_uid(10500)
}

/// Build default Arch Linux ARM environment variables with a strict `0700` user-owned
/// `XDG_RUNTIME_DIR=/run/user/<uid>` (required by Qt6/KDE/Quickshell, GLib, wlroots, and PipeWire).
pub fn arch_default_env_for_uid(uid: u32) -> Vec<(&'static str, String)> {
    vec![
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/bin:/usr/sbin".to_string(),
        ),
        ("TERM", "xterm-256color".to_string()),
        ("HOME", "/home/andy".to_string()),
        ("USER", "andy".to_string()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{uid}")),
        ("ANDY_RUNTIME_DIR", "/run/andy".to_string()),
        ("XDG_SESSION_TYPE", "wayland".to_string()),
        ("WAYLAND_DISPLAY", "wayland-0".to_string()),
        ("WLR_BACKENDS", "wayland".to_string()),
        ("AQ_BACKENDS", "wayland".to_string()),
        ("QT_QPA_PLATFORM", "wayland".to_string()),
        (
            "MESA_SHADER_CACHE_DIR",
            "/var/cache/mesa_shader_cache".to_string(),
        ),
        ("MAKEPKG_CONF", "/etc/makepkg-andy.conf".to_string()),
        ("FAKEROOT", "/usr/bin/fakeroot-tcp".to_string()),
        ("FAKEROOT_USE_TCP", "1".to_string()),
        ("FAKEROOTDONTTRYCHOWN", "1".to_string()),
    ]
}

/// Build a dry-run mount plan without issuing any kernel mount syscalls.
pub fn plan_mounts(cfg: &MountConfig) -> MountReport {
    let mut bound_devices = Vec::new();
    let mut skipped_devices = Vec::new();
    for dev in DEVICE_NODES {
        if Path::new(dev.path).exists() {
            bound_devices.push(dev.path.to_string());
        } else {
            skipped_devices.push(dev.path.to_string());
        }
    }

    let bind_mounts = vec![
        (cfg.run_andy_src.clone(), cfg.rootfs.join("run/andy")),
        (
            cfg.phone_media_src.clone(),
            cfg.rootfs.join("home/andy/Phone"),
        ),
        (
            cfg.mesa_cache_src.clone(),
            cfg.rootfs.join("var/cache/mesa_shader_cache"),
        ),
    ];

    MountReport {
        rootfs: cfg.rootfs.clone(),
        dev_tmpfs_flags: DEV_TMPFS_FLAGS,
        bound_devices,
        skipped_devices,
        bind_mounts,
        pivoted: false,
    }
}

/// Enter a private mount namespace (`CLONE_NEWNS`), isolate propagation (`MS_REC | MS_SLAVE`),
/// assemble the Arch rootfs mounts (`/dev` tmpfs without `nodev`, device nodes, `/dev/pts`,
/// `/dev/shm`, `/proc`, `/sys`, `/run/andy`, `~/Phone`, Mesa shader cache), and
/// optionally `pivot_root` into `cfg.rootfs`.
///
/// Must be called from a dedicated process (e.g. a forked child before `exec`) because
/// `unshare(CLONE_NEWNS)` and `pivot_root` affect the calling process's mount table.
pub fn enter_mount_namespace(cfg: &MountConfig) -> io::Result<MountReport> {
    if !cfg.rootfs.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("rootfs directory does not exist: {}", cfg.rootfs.display()),
        ));
    }

    // 1. Reset restrictive Android init umask (0077 -> 0022) and unshare mount namespace ONLY.
    unsafe {
        libc::umask(0o022);
    }
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // 2. Isolate propagation so nothing leaks back to Android's root mount namespace.
    mount_raw(
        None,
        Path::new("/"),
        None,
        (libc::MS_REC | libc::MS_SLAVE) as libc::c_ulong,
        None,
    )?;

    // 3. Ensure rootfs is itself a mount point (required by pivot_root), and clear inherited
    //    Android /data `MS_NOSUID` strictly inside this private container mount namespace so
    //    standard Linux setuid tools (e.g. `sudo pacman`) work natively without altering Android's /data.
    mount_raw(
        Some(&cfg.rootfs),
        &cfg.rootfs,
        None,
        (libc::MS_BIND | libc::MS_REC) as libc::c_ulong,
        None,
    )?;
    let _ = mount_raw(
        None,
        &cfg.rootfs,
        None,
        (libc::MS_BIND | libc::MS_REMOUNT | libc::MS_NODEV) as libc::c_ulong,
        None,
    );

    // 4. Mount private tmpfs on <rootfs>/dev WITHOUT MS_NODEV, WITH MS_NOSUID and mode=0755.
    let dev_dir = cfg.rootfs.join("dev");
    fs::create_dir_all(&dev_dir)?;
    mount_raw(
        Some(Path::new("tmpfs")),
        &dev_dir,
        Some("tmpfs"),
        DEV_TMPFS_FLAGS as libc::c_ulong,
        Some(DEV_TMPFS_DATA),
    )?;

    // 5. Bind-mount host device nodes into <rootfs>/dev (preserves SELinux labels and works
    //    both as root on Android and in unprivileged user+mount namespaces).
    let mut bound_devices = Vec::new();
    let mut skipped_devices = Vec::new();
    for spec in DEVICE_NODES {
        let host_path = Path::new(spec.path);
        if !host_path.exists() {
            if spec.required {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("required host device node missing: {}", spec.path),
                ));
            }
            skipped_devices.push(spec.path.to_string());
            continue;
        }
        let rel = spec.path.trim_start_matches('/');
        let target = cfg.rootfs.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(
                parent,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            );
        }
        OpenOptions::new().create(true).write(true).open(&target)?;
        mount_raw(
            Some(host_path),
            &target,
            None,
            libc::MS_BIND as libc::c_ulong,
            None,
        )?;
        bound_devices.push(spec.path.to_string());
    }

    // Standard /dev stdio symlinks.
    create_symlink_if_missing("/proc/self/fd", &dev_dir.join("fd"))?;
    create_symlink_if_missing("/proc/self/fd/0", &dev_dir.join("stdin"))?;
    create_symlink_if_missing("/proc/self/fd/1", &dev_dir.join("stdout"))?;
    create_symlink_if_missing("/proc/self/fd/2", &dev_dir.join("stderr"))?;

    // 6. Mount /dev/pts (devpts) and /dev/shm (tmpfs).
    let pts_dir = dev_dir.join("pts");
    fs::create_dir_all(&pts_dir)?;
    let devpts_mounted = mount_raw(
        Some(Path::new("devpts")),
        &pts_dir,
        Some("devpts"),
        (libc::MS_NOSUID | libc::MS_NOEXEC) as libc::c_ulong,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )
    .is_ok();
    if devpts_mounted {
        create_symlink_if_missing("pts/ptmx", &dev_dir.join("ptmx"))?;
    } else if Path::new("/dev/pts").is_dir() {
        // Fallback for unprivileged user namespaces where devpts newinstance may be restricted.
        let _ = mount_raw(
            Some(Path::new("/dev/pts")),
            &pts_dir,
            None,
            libc::MS_BIND as libc::c_ulong,
            None,
        );
        if Path::new("/dev/ptmx").exists() {
            let target = dev_dir.join("ptmx");
            let _ = OpenOptions::new().create(true).write(true).open(&target);
            let _ = mount_raw(
                Some(Path::new("/dev/ptmx")),
                &target,
                None,
                libc::MS_BIND as libc::c_ulong,
                None,
            );
        }
    }

    let shm_dir = dev_dir.join("shm");
    fs::create_dir_all(&shm_dir)?;
    mount_raw(
        Some(Path::new("tmpfs")),
        &shm_dir,
        Some("tmpfs"),
        (libc::MS_NOSUID | libc::MS_NODEV) as libc::c_ulong,
        Some("mode=1777"),
    )?;

    // 7. Mount /proc and /sys via recursive bind (propagation is already MS_SLAVE from step 2).
    let proc_dir = cfg.rootfs.join("proc");
    fs::create_dir_all(&proc_dir)?;
    mount_raw(
        Some(Path::new("/proc")),
        &proc_dir,
        None,
        (libc::MS_BIND | libc::MS_REC) as libc::c_ulong,
        None,
    )?;

    let sys_dir = cfg.rootfs.join("sys");
    fs::create_dir_all(&sys_dir)?;
    mount_raw(
        Some(Path::new("/sys")),
        &sys_dir,
        None,
        (libc::MS_BIND | libc::MS_REC) as libc::c_ulong,
        None,
    )?;

    // 8. Mount fresh RAM tmpfs on <rootfs>/tmp (mode=1777, avoids F2FS flash wear and stale
    //    /tmp/.X0-lock across reboots) and <rootfs>/run (mode=0755), then assemble runtime dirs.
    let tmp_dir = cfg.rootfs.join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    mount_raw(
        Some(Path::new("tmpfs")),
        &tmp_dir,
        Some("tmpfs"),
        (libc::MS_NOSUID | libc::MS_NODEV) as libc::c_ulong,
        Some("mode=1777"),
    )?;
    let x11_dir = tmp_dir.join(".X11-unix");
    fs::create_dir_all(&x11_dir)?;
    let _ = fs::set_permissions(&x11_dir, std::os::unix::fs::PermissionsExt::from_mode(0o1777));

    let run_root = cfg.rootfs.join("run");
    fs::create_dir_all(&run_root)?;
    mount_raw(
        Some(Path::new("tmpfs")),
        &run_root,
        Some("tmpfs"),
        (libc::MS_NOSUID | libc::MS_NODEV) as libc::c_ulong,
        Some("mode=0755,size=512m"),
    )?;

    // 8b. Create XDG-compliant 0700 user runtime directory (/run/user/<uid>) with wayland-0 symlink
    //     pointing to Android's /run/andy/wayland-0 so Qt6/KDE/Quickshell/GTK/wlroots pass strict
    //     uid + 0700 ownership checks on XDG_RUNTIME_DIR.
    let user_parent_dir = run_root.join("user");
    let user_run_dir = user_parent_dir.join(cfg.runtime_uid.to_string());
    fs::create_dir_all(&user_run_dir)?;
    let _ = fs::set_permissions(
        &user_parent_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    );
    let _ = fs::set_permissions(
        &user_run_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    if let Ok(c_user_run) = path_to_cstring(&user_run_dir) {
        unsafe {
            let _ = libc::chown(
                c_user_run.as_ptr(),
                cfg.runtime_uid as libc::uid_t,
                cfg.runtime_gid as libc::gid_t,
            );
        }
    }
    let _ = create_symlink_if_missing("/run/andy/wayland-0", &user_run_dir.join("wayland-0"));

    // 8d. Android mounts /data with superblock-level SB_NOSUID, so setuid binaries living
    //     on /data cannot elevate even when the bind mount clears MNT_NOSUID. Mirror /usr/bin/sudo
    //     into a small suid-enabled tmpfs and bind-mount it back over /usr/bin/sudo so standard
    //     `sudo` works natively inside the container.
    let container_sudo = cfg.rootfs.join("usr/bin/sudo");
    if container_sudo.is_file() {
        let suid_dir = run_root.join("andy-suid");
        if fs::create_dir_all(&suid_dir).is_ok()
            && mount_raw(
                Some(Path::new("tmpfs")),
                &suid_dir,
                Some("tmpfs"),
                libc::MS_NODEV as libc::c_ulong,
                Some("mode=0755,size=4m,context=u:object_r:andy_data_file:s0"),
            )
            .is_ok()
        {
            let staged_sudo = suid_dir.join("sudo");
            if fs::copy(&container_sudo, &staged_sudo).is_ok() {
                if let Ok(c_staged) = path_to_cstring(&staged_sudo) {
                    unsafe {
                        let _ = libc::chown(c_staged.as_ptr(), 0, 0);
                    }
                }
                let _ = fs::set_permissions(
                    &staged_sudo,
                    std::os::unix::fs::PermissionsExt::from_mode(0o4755),
                );
                let _ = mount_raw(
                    Some(&staged_sudo),
                    &container_sudo,
                    None,
                    libc::MS_BIND as libc::c_ulong,
                    None,
                );
            }
        }
    }

    // 8c. Bind-mount the runtime directory (/data/andy/run) at /run/andy, ~/Phone
    //     (/data/media/0), and the Mesa shader cache.
    let mut bind_mounts = Vec::new();
    let extra_binds = [
        (&cfg.run_andy_src, cfg.rootfs.join("run/andy")),
        (&cfg.phone_media_src, cfg.rootfs.join("home/andy/Phone")),
        (
            &cfg.mesa_cache_src,
            cfg.rootfs.join("var/cache/mesa_shader_cache"),
        ),
    ];
    for (src, dst) in extra_binds {
        if src.is_dir() {
            fs::create_dir_all(&dst)?;
            mount_raw(
                Some(src),
                &dst,
                None,
                (libc::MS_BIND | libc::MS_REC) as libc::c_ulong,
                None,
            )?;
            bind_mounts.push((src.clone(), dst));
        }
    }
    // Point standard /run/dbus/system_bus_socket to /run/user/<uid>/bus so clients hardcoding
    // the system bus path (Quickshell UPower/NM/BlueZ, KDE, Phosh, Waybar) reach `andyd` directly.
    let dbus_dir = cfg.rootfs.join("run/dbus");
    if fs::create_dir_all(&dbus_dir).is_ok() {
        let _ = fs::set_permissions(
            &dbus_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        );
        let rel_bus = format!("../user/{}/bus", cfg.runtime_uid);
        let _ = create_symlink_if_missing(&rel_bus, &dbus_dir.join("system_bus_socket"));
    }

    // 9. pivot_root directly into the F2FS rootfs without leaving an old_root directory behind.
    let mut pivoted = false;
    if cfg.pivot_root {
        pivot_root_in_place(&cfg.rootfs)?;
        pivoted = true;
    }

    Ok(MountReport {
        rootfs: cfg.rootfs.clone(),
        dev_tmpfs_flags: DEV_TMPFS_FLAGS,
        bound_devices,
        skipped_devices,
        bind_mounts,
        pivoted,
    })
}

/// Perform `pivot_root(".", ".")` + `umount2(".", MNT_DETACH)` as documented in `pivot_root(2)`.
pub fn pivot_root_in_place(new_root: &Path) -> io::Result<()> {
    std::env::set_current_dir(new_root)?;
    let dot = CString::new(".").expect("static cstring");
    let rc = unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::umount2(dot.as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(io::Error::last_os_error());
    }
    std::env::set_current_dir("/")?;
    Ok(())
}

/// Create ONE persistent container mount namespace (`CLONE_NEWNS` + `/dev`, `/dev/pts`, `/dev/shm`,
/// `/tmp`, `/run/user/<uid>`, bind-mounts, and `pivot_root`) and return an open `/proc/<pid>/ns/mnt`
/// file descriptor (`O_RDONLY | O_CLOEXEC`) keeping the namespace alive with zero extra daemon PIDs.
///
/// Every subsequent `launch` enters this exact shared namespace via [`join_mount_namespace`] so all
/// Arch processes share `/dev/shm`, `/dev/pts`, `/tmp/.X11-unix`, and `/run/user/<uid>`.
pub fn create_persistent_mount_namespace(cfg: &MountConfig) -> io::Result<RawFd> {
    let mut ready_fds = [-1i32; 2];
    let mut ack_fds = [-1i32; 2];
    if unsafe { libc::pipe2(ready_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::pipe2(ack_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        unsafe {
            libc::close(ready_fds[0]);
            libc::close(ready_fds[1]);
        }
        return Err(io::Error::last_os_error());
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(ready_fds[0]);
            libc::close(ready_fds[1]);
            libc::close(ack_fds[0]);
            libc::close(ack_fds[1]);
        }
        return Err(err);
    }

    if pid == 0 {
        unsafe {
            libc::close(ready_fds[0]);
            libc::close(ack_fds[1]);
        }
        match enter_mount_namespace(cfg) {
            Ok(_) => {
                unsafe {
                    let _ = libc::write(ready_fds[1], b"OK".as_ptr().cast(), 2);
                    libc::close(ready_fds[1]);
                    let mut byte = 0u8;
                    let _ = libc::read(ack_fds[0], (&mut byte as *mut u8).cast(), 1);
                    libc::close(ack_fds[0]);
                    libc::_exit(0);
                }
            }
            Err(e) => {
                let msg = format!("ERR:{e}");
                let bytes = msg.as_bytes();
                let len = bytes.len().min(240);
                unsafe {
                    let _ = libc::write(ready_fds[1], bytes.as_ptr().cast(), len);
                    libc::close(ready_fds[1]);
                    libc::close(ack_fds[0]);
                    libc::_exit(1);
                }
            }
        }
    }

    unsafe {
        libc::close(ready_fds[1]);
        libc::close(ack_fds[0]);
    }

    let mut buf = [0u8; 256];
    let n = loop {
        let rc = unsafe { libc::read(ready_fds[0], buf.as_mut_ptr().cast(), buf.len()) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    unsafe {
        libc::close(ready_fds[0]);
    }

    let result = if n == 2 && &buf[..2] == b"OK" {
        let ns_path = CString::new(format!("/proc/{pid}/ns/mnt")).expect("valid proc path");
        let ns_fd = unsafe { libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if ns_fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ns_fd)
        }
    } else if n > 0 {
        let msg = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
        Err(io::Error::other(msg))
    } else {
        Err(io::Error::other("namespace builder exited unexpectedly"))
    };

    unsafe {
        let _ = libc::write(ack_fds[1], b"1".as_ptr().cast(), 1);
        libc::close(ack_fds[1]);
        let mut status: libc::c_int = 0;
        while libc::waitpid(pid, &mut status, 0) < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }

    result
}

/// Join an already-constructed persistent container mount namespace (`pre_exec` safe, zero heap allocation).
pub fn join_mount_namespace(mnt_ns_fd: RawFd) -> io::Result<()> {
    if unsafe { libc::setns(mnt_ns_fd, libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let home = b"/home/andy\0";
    let root = b"/\0";
    unsafe {
        if libc::chdir(home.as_ptr().cast()) != 0 && libc::chdir(root.as_ptr().cast()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn create_symlink_if_missing(original: &str, link: &Path) -> io::Result<()> {
    if link.symlink_metadata().is_ok() {
        return Ok(());
    }
    unix_fs::symlink(original, link)
}

fn mount_raw(
    source: Option<&Path>,
    target: &Path,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let c_source = match source {
        Some(p) => Some(path_to_cstring(p)?),
        None => None,
    };
    let c_target = path_to_cstring(target)?;
    let c_fstype = match fstype {
        Some(s) => Some(CString::new(s).map_err(invalid_input)?),
        None => None,
    };
    let c_data = match data {
        Some(s) => Some(CString::new(s).map_err(invalid_input)?),
        None => None,
    };

    let rc = unsafe {
        libc::mount(
            c_source
                .as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr()),
            c_target.as_ptr(),
            c_fstype
                .as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr()),
            flags,
            c_data
                .as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr() as *const libc::c_void),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn path_to_cstring(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(invalid_input)
}

fn invalid_input<E: std::fmt::Display>(err: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_tmpfs_flags_allow_devices_and_block_suid() {
        assert_eq!(DEV_TMPFS_FLAGS & (libc::MS_NODEV as u64), 0);
        assert_ne!(DEV_TMPFS_FLAGS & (libc::MS_NOSUID as u64), 0);
        assert!(DEV_TMPFS_DATA.contains("mode=0755"));
    }

    #[test]
    fn device_node_list_includes_gpu_dmabuf_and_core_nodes() {
        let paths: Vec<&str> = DEVICE_NODES.iter().map(|d| d.path).collect();
        for expected in [
            "/dev/kgsl-3d0",
            "/dev/dma_heap/system",
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
        ] {
            assert!(paths.contains(&expected), "missing device spec: {expected}");
        }
    }

    #[test]
    fn arch_env_enables_fakeroot_tcp_and_mesa_cache() {
        let env = arch_default_env();
        assert!(env.contains(&("FAKEROOT", "/usr/bin/fakeroot-tcp".to_string())));
        assert!(env.contains(&("FAKEROOT_USE_TCP", "1".to_string())));
        assert!(env.contains(&("MAKEPKG_CONF", "/etc/makepkg-andy.conf".to_string())));
        assert!(env.contains(&(
            "MESA_SHADER_CACHE_DIR",
            "/var/cache/mesa_shader_cache".to_string()
        )));
        assert!(env.contains(&("XDG_RUNTIME_DIR", "/run/user/10500".to_string())));

        let custom_env = arch_default_env_for_uid(10612);
        assert!(custom_env.contains(&("XDG_RUNTIME_DIR", "/run/user/10612".to_string())));
    }
}
