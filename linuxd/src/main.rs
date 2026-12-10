//! CLI entry point for `andy-linuxd`.

#![allow(
    missing_docs,
    clippy::undocumented_unsafe_blocks,
    clippy::write_with_newline,
    clippy::unnecessary_cast,
    clippy::suspicious_open_options
)]

use andy_linuxd::control::ControlServer;
use andy_linuxd::mount_ns::{self, MountConfig};
use andy_linuxd::net_creds::NetCredentials;
use andy_linuxd::supervisor::Supervisor;
use andy_linuxd::DaemonConfig;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::Release);
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(fd, (&one as *const u64).cast::<libc::c_void>(), 8);
        }
    }
}

extern "C" fn handle_sigchld(_sig: libc::c_int) {
    let fd = SIGNAL_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(fd, (&one as *const u64).cast::<libc::c_void>(), 8);
        }
    }
}

fn install_signal_handlers() -> RawFd {
    unsafe {
        // Reset Android init's restrictive umask (0077) to standard Linux FHS 0022 so
        // /run/user, /run/dbus, /dev/dma_heap, and Arch child processes have normal permissions.
        libc::umask(0o022);
        // Coalesce any kernel timer expirations to 50 ms for deep-sleep battery savings.
        // PR_SET_TIMERSLACK = 29 (<linux/prctl.h>; omitted by Android Bionic libc crate bindings).
        const PR_SET_TIMERSLACK: libc::c_int = 29;
        let _ = libc::prctl(PR_SET_TIMERSLACK, 50_000_000 as libc::c_ulong, 0, 0, 0);

        let wake_fd = libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC);
        if wake_fd >= 0 {
            SIGNAL_WAKE_FD.store(wake_fd, Ordering::Release);
        }

        let mut sa_stop: libc::sigaction = std::mem::zeroed();
        sa_stop.sa_sigaction = handle_stop_signal as *const () as usize;
        sa_stop.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa_stop.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa_stop, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa_stop, std::ptr::null_mut());

        let mut sa_chld: libc::sigaction = std::mem::zeroed();
        sa_chld.sa_sigaction = handle_sigchld as *const () as usize;
        sa_chld.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
        libc::sigemptyset(&mut sa_chld.sa_mask);
        libc::sigaction(libc::SIGCHLD, &sa_chld, std::ptr::null_mut());

        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        wake_fd
    }
}

fn print_usage() {
    eprintln!(
        "\
Usage: andy-linuxd [OPTIONS]

Native bare-metal Arch Linux ARM supervisor for andy Unified Fusion OS
(CLONE_NEWNS + private tmpfs /dev + hybrid GKI cgroups freeze/top-app handoff; zero PID_NS/SYSVIPC).

Options:
  --rootfs <PATH>          Arch Linux ARM F2FS rootfs directory [default: /data/andy/arch]
  --cgroup-root <PATH>     Cgroup v2 hierarchy root [default: /sys/fs/cgroup]
  --top-app-cgroup <REL>   Relative path under cgroup-root for top-app [default: top-app]
  --control-sock <PATH>    AF_UNIX control socket [default: /run/andy/linuxd.sock]
  --run-dir <PATH>         Host runtime dir bound to /run/andy [default: /data/andy/run]
  --phone-media <PATH>     Host Android storage dir bound to ~/Phone [default: /data/media/0]
  --mesa-cache <PATH>      Host Mesa shader cache dir [default: /data/andy/cache/mesa]
  --uid <UID>              netd-routable UID for Arch children [default: 10500]
  --gid <GID>              Primary GID for Arch children [default: 10500]
  --no-pivot               Skip pivot_root after CLONE_NEWNS setup
  --dry-run                Offline test mode (skip mount_ns/pivot_root and UID/GID drops)
  -h, --help               Print help and exit
  -V, --version            Print version and exit"
    );
}

fn parse_args(args: &[String]) -> Result<Option<DaemonConfig>, String> {
    let mut cfg = DaemonConfig::default();
    let mut uid = cfg.creds.uid;
    let mut gid = cfg.creds.gid;
    let mut i = 1usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!(
                    "andy-linuxd {}",
                    option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0")
                );
                return Ok(None);
            }
            "--dry-run" => {
                cfg.dry_run = true;
                i += 1;
            }
            "--no-pivot" => {
                cfg.enable_pivot_root = false;
                i += 1;
            }
            flag @ ("--rootfs"
            | "--cgroup-root"
            | "--top-app-cgroup"
            | "--control-sock"
            | "--run-dir"
            | "--phone-media"
            | "--mesa-cache"
            | "--uid"
            | "--gid") => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("missing value for {flag}"))?;
                match flag {
                    "--rootfs" => cfg.rootfs = PathBuf::from(val),
                    "--cgroup-root" => cfg.cgroup_root = PathBuf::from(val),
                    "--top-app-cgroup" => cfg.top_app_cgroup = PathBuf::from(val),
                    "--control-sock" => cfg.control_sock = PathBuf::from(val),
                    "--run-dir" => cfg.run_dir = PathBuf::from(val),
                    "--phone-media" => cfg.phone_media_dir = PathBuf::from(val),
                    "--mesa-cache" => cfg.mesa_cache_dir = PathBuf::from(val),
                    "--uid" => {
                        uid = val
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --uid value: {val}"))?;
                    }
                    "--gid" => {
                        gid = val
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --gid value: {val}"))?;
                    }
                    _ => unreachable!(),
                }
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    cfg.creds = NetCredentials::with_uid_gid(uid, gid);
    Ok(Some(cfg))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let cfg = match parse_args(&args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("andy-linuxd: {msg}");
            print_usage();
            return ExitCode::from(2);
        }
    };

    let wake_fd = install_signal_handlers();

    if cfg.dry_run {
        let plan = mount_ns::plan_mounts(&MountConfig {
            rootfs: cfg.rootfs.clone(),
            phone_media_src: cfg.phone_media_dir.clone(),
            mesa_cache_src: cfg.mesa_cache_dir.clone(),
            run_andy_src: cfg.run_dir.clone(),
            pivot_root: cfg.enable_pivot_root,
            runtime_uid: cfg.creds.uid,
            runtime_gid: cfg.creds.gid,
        });
        eprintln!(
            "andy-linuxd: dry-run mode (rootfs={}, cgroup_root={}, sock={}, planned_devices={})",
            plan.rootfs.display(),
            cfg.cgroup_root.display(),
            cfg.control_sock.display(),
            plan.bound_devices.len()
        );
    }

    let mut supervisor = match Supervisor::new(cfg.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("andy-linuxd: supervisor init failed: {e}");
            if wake_fd >= 0 {
                unsafe { libc::close(wake_fd) };
            }
            return ExitCode::FAILURE;
        }
    };

    let server = match ControlServer::bind(&cfg.control_sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "andy-linuxd: failed to bind control socket {}: {e}",
                cfg.control_sock.display()
            );
            if wake_fd >= 0 {
                unsafe { libc::close(wake_fd) };
            }
            return ExitCode::FAILURE;
        }
    };

    let res = server.serve_with_wake_fd(
        &mut supervisor,
        &SIGNAL_STOP,
        if wake_fd >= 0 { Some(wake_fd) } else { None },
    );

    SIGNAL_WAKE_FD.store(-1, Ordering::Release);
    if wake_fd >= 0 {
        unsafe { libc::close(wake_fd) };
    }

    if let Err(e) = res {
        eprintln!("andy-linuxd: control loop error: {e}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
