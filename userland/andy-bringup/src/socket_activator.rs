//! Pure-Rust single-`epoll` multi-socket `sd_listen_fds` lazy activator.
//!
//! Replaces Python3 `shell/lazy-socket-activate.py` (which burned ~25 MiB RAM per socket!):
//! ONE tiny `epoll_wait` loop watches N `AF_UNIX` sockets (`pipewire-0`, `xdg-desktop-portal`,
//! `Xwayland`, `ssh-agent`) with 0% idle CPU and 0 wakeups, then hands the exact listening FD
//! on FD 3 (`LISTEN_PID` + `LISTEN_FDS=1` + `LISTEN_FDNAMES`) to the spawned service!

use andy_kernel::reactor::KernelEventReactor;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LazyServiceSpec {
    pub name: String,
    pub socket_path: PathBuf,
    pub mode: u32,
    pub program: String,
    pub args: Vec<String>,
}

struct ArmedSocket {
    spec: LazyServiceSpec,
    listener: Option<UnixListener>,
}

/// Watches N AF_UNIX sockets in ONE `epoll` instance and spawns each service on first connection
/// using standard systemd `sd_listen_fds` (`FD 3` + `LISTEN_PID` + `LISTEN_FDS=1`).
pub struct MultiSocketActivator {
    reactor: KernelEventReactor,
    sockets: Vec<ArmedSocket>,
}

impl MultiSocketActivator {
    pub fn arm(specs: Vec<LazyServiceSpec>) -> io::Result<Self> {
        let reactor = KernelEventReactor::new()?;
        let mut sockets = Vec::with_capacity(specs.len());

        for (idx, spec) in specs.into_iter().enumerate() {
            if let Some(parent) = spec.socket_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if spec.socket_path.exists() {
                let _ = fs::remove_file(&spec.socket_path);
            }
            let listener = UnixListener::bind(&spec.socket_path)?;
            fs::set_permissions(&spec.socket_path, fs::Permissions::from_mode(spec.mode))?;
            reactor.register_fd(listener.as_raw_fd(), libc::EPOLLIN as u32, idx as u64)?;
            sockets.push(ArmedSocket {
                spec,
                listener: Some(listener),
            });
        }
        Ok(Self { reactor, sockets })
    }

    pub fn armed_count(&self) -> usize {
        self.sockets.iter().filter(|s| s.listener.is_some()).count()
    }

    /// Blocks in `epoll_wait` up to `timeout_ms` (0% idle CPU) and activates any socket whose
    /// first client has connected. Returns `(service_name, child_pid)` for each activated service.
    pub fn wait_and_activate_once(&mut self, timeout_ms: i32) -> io::Result<Vec<(String, i32)>> {
        let mut events = Vec::with_capacity(self.sockets.len().max(1));
        let n = self
            .reactor
            .wait(&mut events, self.sockets.len().max(1), timeout_ms)?;
        if n == 0 {
            return Ok(Vec::new());
        }

        let mut activated = Vec::new();
        for ev in events {
            let idx = ev.token as usize;
            let Some(slot) = self.sockets.get_mut(idx) else {
                continue;
            };
            let Some(listener) = slot.listener.take() else {
                continue;
            };
            let _ = self.reactor.unregister_fd(listener.as_raw_fd());
            let pid = spawn_with_sd_listen_fd(listener, &slot.spec)?;
            activated.push((slot.spec.name.clone(), pid));
        }
        Ok(activated)
    }
}

/// Forks and execs `spec.program` passing `listener` as inherited FD 3 (`SD_LISTEN_FDS_START`)
/// with `LISTEN_PID`, `LISTEN_FDS=1`, and `LISTEN_FDNAMES`.
fn spawn_with_sd_listen_fd(listener: UnixListener, spec: &LazyServiceSpec) -> io::Result<i32> {
    let listen_fd: RawFd = listener.into_raw_fd();
    let prog = CString::new(spec.program.as_str())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in program"))?;
    let mut argv_c: Vec<CString> = Vec::with_capacity(spec.args.len() + 1);
    argv_c.push(prog.clone());
    for a in &spec.args {
        argv_c.push(
            CString::new(a.as_str())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in arg"))?,
        );
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let fd_name = CString::new(spec.name.as_str())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in service name"))?;

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe { libc::close(listen_fd) };
        return Err(io::Error::last_os_error());
    }

    if pid == 0 {
        // Child process: place listening socket on FD 3 and clear FD_CLOEXEC
        unsafe {
            if listen_fd != 3 {
                if libc::dup2(listen_fd, 3) < 0 {
                    libc::_exit(126);
                }
                libc::close(listen_fd);
            }
            let flags = libc::fcntl(3, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            let pid_str = CString::new(libc::getpid().to_string()).unwrap();
            let k_pid = CString::new("LISTEN_PID").unwrap();
            let k_fds = CString::new("LISTEN_FDS").unwrap();
            let v_fds = CString::new("1").unwrap();
            let k_names = CString::new("LISTEN_FDNAMES").unwrap();
            libc::setenv(k_pid.as_ptr(), pid_str.as_ptr(), 1);
            libc::setenv(k_fds.as_ptr(), v_fds.as_ptr(), 1);
            libc::setenv(k_names.as_ptr(), fd_name.as_ptr(), 1);

            libc::execvp(prog.as_ptr(), argv_ptrs.as_ptr());
            libc::_exit(127);
        }
    }

    // Parent closes its copy of the listening FD; child now exclusively owns it on FD 3.
    unsafe { libc::close(listen_fd) };
    Ok(pid)
}
