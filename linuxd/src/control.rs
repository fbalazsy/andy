//! Line-delimited JSON control protocol over AF_UNIX (`/run/andy/linuxd.sock`).
//!
//! Supported commands:
//! - `{"cmd":"status"}`
//! - `{"cmd":"focus"}`
//! - `{"cmd":"unfocus"}`
//! - `{"cmd":"screen_off"}`
//! - `{"cmd":"screen_on"}`
//! - `{"cmd":"dns_update","servers":["1.1.1.1"],"search":["local"]}`
//! - `{"cmd":"launch","class":"gui","program":"/usr/local/bin/andy-session","args":[],"env":{},"name":"andy-session"}`
//! - `{"cmd":"ensure_session","class":"gui","program":"/usr/local/bin/andy-session","args":[],"env":{},"name":"andy-session"}`
//! - `{"cmd":"bootstrap","tarball":null}`
//! - `{"cmd":"shutdown"}`

use crate::cgroup::ProcessClass;
use crate::net_creds::DnsConfig;
use crate::supervisor::{LaunchSpec, Supervisor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_REQUEST_LINE_BYTES: u64 = 64 * 1024;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Incoming control request parsed from a single JSON line.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCommand {
    Status,
    Focus,
    Unfocus,
    ScreenOff,
    ScreenOn,
    DnsUpdate {
        servers: Vec<String>,
        #[serde(default)]
        search: Vec<String>,
    },
    Launch {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_launch_class")]
        class: ProcessClass,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Idempotent session startup: returns existing live child with matching `name` if already
    /// running, otherwise spawns it (used by SurfaceHostActivity on resume).
    EnsureSession {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_gui_class")]
        class: ProcessClass,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Force-restart session onto a newly bound Wayland host socket (`WaylandHostServer` recreate
    /// or explicit user "Start / Retry Linux Session" tap).
    RestartSession {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_gui_class")]
        class: ProcessClass,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Zero-ADB first-boot Arch Linux ARM rootfs bootstrap from a local tarball
    /// (`/data/andy/cache/ArchLinuxARM-aarch64-latest.tar.gz` or `~/Phone/Download/...`).
    Bootstrap {
        #[serde(default)]
        tarball: Option<String>,
    },
    Shutdown,
}

fn default_launch_class() -> ProcessClass {
    ProcessClass::Background
}

fn default_gui_class() -> ProcessClass {
    ProcessClass::Gui
}

/// Outgoing single-line JSON response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ControlResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

/// Kernel-verified caller credentials extracted via `SO_PEERCRED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerIdentity {
    pub uid: u32,
    pub gid: u32,
    pub pid: i32,
}

/// Extract kernel-verified peer credentials (`SO_PEERCRED`) from an accepted `AF_UNIX` stream.
pub fn read_peer_cred(stream: &UnixStream) -> io::Result<PeerIdentity> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::last_os_error());
    }
    Ok(PeerIdentity {
        uid: cred.uid,
        gid: cred.gid,
        pid: cred.pid,
    })
}

fn validate_launch_program(program: &str) -> Result<(), &'static str> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return Err("launch requires a non-empty program path");
    }
    if !trimmed.starts_with('/') {
        return Err("launch program must be an absolute path inside rootfs");
    }
    if Path::new(trimmed)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("launch program must not contain '..' parent path traversal");
    }
    Ok(())
}

/// Dispatch one JSON command line against the supervisor.
pub fn dispatch_line(supervisor: &mut Supervisor, line: &str) -> ControlResponse {
    dispatch_line_with_peer(supervisor, line, None)
}

/// Dispatch one JSON command line against the supervisor enforcing kernel `SO_PEERCRED` policy.
pub fn dispatch_line_with_peer(
    supervisor: &mut Supervisor,
    line: &str,
    peer: Option<PeerIdentity>,
) -> ControlResponse {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return ControlResponse::err("empty command");
    }

    let cmd: ControlCommand = match serde_json::from_str(trimmed) {
        Ok(c) => c,
        Err(e) => return ControlResponse::err(format!("invalid JSON command: {e}")),
    };

    let daemon_euid = unsafe { libc::geteuid() } as u32;
    let arch_uid = supervisor.config().creds.uid;
    let dry_run = supervisor.config().dry_run;

    if let Some(p) = peer {
        if !dry_run {
            match &cmd {
                ControlCommand::Shutdown => {
                    if p.uid != 0 && p.uid != daemon_euid {
                        return ControlResponse::err(format!(
                            "permission denied: shutdown requires root caller (peer uid={})",
                            p.uid
                        ));
                    }
                }
                ControlCommand::Focus
                | ControlCommand::Unfocus
                | ControlCommand::ScreenOff
                | ControlCommand::ScreenOn
                | ControlCommand::Bootstrap { .. } => {
                    if p.uid == arch_uid {
                        return ControlResponse::err(format!(
                            "permission denied: lifecycle/bootstrap commands are restricted to Android host callers (peer uid={})",
                            p.uid
                        ));
                    }
                }
                ControlCommand::Status
                | ControlCommand::DnsUpdate { .. }
                | ControlCommand::Launch { .. }
                | ControlCommand::EnsureSession { .. }
                | ControlCommand::RestartSession { .. } => {}
            }
        }
    }

    match cmd {
        ControlCommand::Status => {
            let snap = supervisor.status();
            ControlResponse::ok(serde_json::to_value(snap).unwrap_or(Value::Null))
        }
        ControlCommand::Focus => match supervisor.set_focus(true) {
            Ok(moved) => ControlResponse::ok(json!({
                "focused": true,
                "moved_pids": moved,
            })),
            Err(e) => ControlResponse::err(format!("focus failed: {e}")),
        },
        ControlCommand::Unfocus => match supervisor.set_focus(false) {
            Ok(moved) => ControlResponse::ok(json!({
                "focused": false,
                "moved_pids": moved,
            })),
            Err(e) => ControlResponse::err(format!("unfocus failed: {e}")),
        },
        ControlCommand::ScreenOff => match supervisor.set_screen_off(true) {
            Ok(()) => ControlResponse::ok(json!({
                "screen_off": true,
                "gui_frozen": true,
                "background_frozen": false,
            })),
            Err(e) => ControlResponse::err(format!("screen_off failed: {e}")),
        },
        ControlCommand::ScreenOn => match supervisor.set_screen_off(false) {
            Ok(()) => ControlResponse::ok(json!({
                "screen_off": false,
                "gui_frozen": false,
            })),
            Err(e) => ControlResponse::err(format!("screen_on failed: {e}")),
        },
        ControlCommand::DnsUpdate { servers, search } => {
            let dns = DnsConfig { servers, search };
            match supervisor.update_dns(dns) {
                Ok(path) => ControlResponse::ok(json!({
                    "resolv_conf": path.display().to_string(),
                })),
                Err(e) => ControlResponse::err(format!("dns_update failed: {e}")),
            }
        }
        ControlCommand::Launch {
            program,
            args,
            class,
            name,
            env,
        } => {
            if let Err(msg) = validate_launch_program(&program) {
                return ControlResponse::err(msg);
            }
            let spec = LaunchSpec {
                program,
                args,
                class,
                name,
                env,
            };
            match supervisor.launch(spec) {
                Ok(res) => ControlResponse::ok(serde_json::to_value(res).unwrap_or(Value::Null)),
                Err(e) => ControlResponse::err(format!("launch failed: {e}")),
            }
        }
        ControlCommand::EnsureSession {
            program,
            args,
            class,
            name,
            env,
        } => {
            if let Err(msg) = validate_launch_program(&program) {
                return ControlResponse::err(msg);
            }
            let spec = LaunchSpec {
                program,
                args,
                class,
                name,
                env,
            };
            match supervisor.ensure_session(spec) {
                Ok(res) => ControlResponse::ok(serde_json::to_value(res).unwrap_or(Value::Null)),
                Err(e) => ControlResponse::err(format!("ensure_session failed: {e}")),
            }
        }
        ControlCommand::RestartSession {
            program,
            args,
            class,
            name,
            env,
        } => {
            if let Err(msg) = validate_launch_program(&program) {
                return ControlResponse::err(msg);
            }
            let spec = LaunchSpec {
                program,
                args,
                class,
                name,
                env,
            };
            match supervisor.restart_session(spec) {
                Ok(res) => ControlResponse::ok(serde_json::to_value(res).unwrap_or(Value::Null)),
                Err(e) => ControlResponse::err(format!("restart_session failed: {e}")),
            }
        }
        ControlCommand::Bootstrap { tarball } => {
            if let Some(ref p) = tarball {
                if let Err(msg) = validate_launch_program(p) {
                    return ControlResponse::err(format!("invalid tarball path: {msg}"));
                }
            }
            match supervisor.bootstrap_rootfs(tarball.as_deref()) {
                Ok(data) => ControlResponse::ok(data),
                Err(e) => ControlResponse::err(format!("bootstrap failed: {e}")),
            }
        }
        ControlCommand::Shutdown => {
            supervisor.request_shutdown();
            ControlResponse::ok(json!({ "shutting_down": true }))
        }
    }
}

/// Bound AF_UNIX control server driving the `Supervisor` event loop.
pub struct ControlServer {
    sock_path: PathBuf,
    listener: UnixListener,
    wake_fd: RawFd,
}

impl ControlServer {
    /// Bind the AF_UNIX listener at `sock_path` (removing any stale socket file first).
    pub fn bind(sock_path: &Path) -> io::Result<Self> {
        if let Some(parent) = sock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if sock_path.exists() {
            let _ = fs::remove_file(sock_path);
        }
        let listener = UnixListener::bind(sock_path)?;
        // Access is strictly isolated by SELinux MAC (andy_linuxd_sock_file: neverallow untrusted_app).
        let _ = fs::set_permissions(sock_path, fs::Permissions::from_mode(0o666));
        listener.set_nonblocking(true)?;
        let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            sock_path: sock_path.to_path_buf(),
            listener,
            wake_fd,
        })
    }

    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    /// Wake a sleeping `serve*` loop immediately (zero-polling shutdown or reap wakeup).
    pub fn notify_wakeup(&self) {
        if self.wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(self.wake_fd, (&one as *const u64).cast::<libc::c_void>(), 8);
            }
        }
    }

    /// Run the 100% event-driven supervisor control-socket loop until `shutdown` or `stop_flag`.
    pub fn serve(
        &self,
        supervisor: &mut Supervisor,
        stop_flag: Arc<AtomicBool>,
    ) -> io::Result<()> {
        self.serve_with_wake_fd(supervisor, &stop_flag, None)
    }

    /// Run the zero-polling `poll(..., -1)` loop driven strictly by incoming AF_UNIX connections,
    /// `self.wake_fd`, and an optional async-signal-safe `external_wake_fd` (`SIGCHLD`/`SIGTERM`/`SIGINT`).
    pub fn serve_with_wake_fd(
        &self,
        supervisor: &mut Supervisor,
        stop_flag: &AtomicBool,
        external_wake_fd: Option<RawFd>,
    ) -> io::Result<()> {
        let mut pfds = [
            libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: external_wake_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if external_wake_fd.is_some_and(|fd| fd >= 0) {
            3
        } else {
            2
        };

        while !stop_flag.load(Ordering::Acquire) && !supervisor.is_shutdown_requested() {
            supervisor.reap_exited();

            for p in &mut pfds[..nfds as usize] {
                p.revents = 0;
            }
            // Infinite timeout (-1): zero idle wakeups during screen-off deep sleep.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                continue;
            }

            if (pfds[1].revents & libc::POLLIN) != 0 {
                drain_eventfd(self.wake_fd);
            }
            if nfds == 3 && (pfds[2].revents & libc::POLLIN) != 0 {
                drain_eventfd(pfds[2].fd);
            }

            if (pfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((stream, _addr)) => {
                            handle_connection(stream, supervisor);
                            if supervisor.is_shutdown_requested() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        supervisor.terminate_all(SHUTDOWN_GRACE);
        Ok(())
    }
}

fn drain_eventfd(fd: RawFd) {
    let mut buf: u64 = 0;
    loop {
        let rc = unsafe { libc::read(fd, (&mut buf as *mut u64).cast::<libc::c_void>(), 8) };
        if rc <= 0 {
            break;
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if self.wake_fd >= 0 {
            unsafe {
                libc::close(self.wake_fd);
            }
            self.wake_fd = -1;
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn handle_connection(stream: UnixStream, supervisor: &mut Supervisor) {
    let Ok(peer) = read_peer_cred(&stream) else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream.take(MAX_REQUEST_LINE_BYTES));

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let resp = dispatch_line_with_peer(supervisor, &line, Some(peer));
                if let Ok(mut encoded) = serde_json::to_string(&resp) {
                    encoded.push('\n');
                    if writer.write_all(encoded.as_bytes()).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
                if supervisor.is_shutdown_requested() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}
