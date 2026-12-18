//! `org.andy.Supervisor` Varlink service on the control socket
//! (`/data/andy/run/org.andy.Supervisor`, `/run/andy/org.andy.Supervisor` in the session).
//!
//! Peers are identified with `SO_PEERCRED`. Accepted are uid 0, the session uid and
//! the uids of the configured Android packages (`--peer-package`). Focus and screen
//! changes are accepted only from Android callers, `Bootstrap` and `Shutdown` only
//! from uid 0.

use crate::interface::{
    self, errors, methods, BootstrapParams, ExecPrivilegedParams, LaunchParams, SetDnsParams,
    SetFocusParams, SetProcessClassParams, SetScreenParams,
};
use crate::mount_ns;
use crate::net_creds::{DnsConfig, NetCredentials};
use crate::supervisor::{Supervisor, SupervisorError};
use crate::varlink::{self, Call, Reply};
use crate::DaemonConfig;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::ffi::CString;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const SUDO_CACHE_TTL: Duration = Duration::from_secs(300);
const PRODUCT: &str = "andy-supervisor";
const VENDOR: &str = "andy";
const URL: &str = "https://github.com/fbalazsy/andy";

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

/// Class of an accepted peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// uid 0 or the supervisor's own effective uid.
    Root,
    /// A configured Android package (framework, surface).
    Android,
    /// The session user.
    Session,
}

/// Maps peer uids to callers.
#[derive(Debug, Clone)]
pub struct PeerPolicy {
    self_uid: u32,
    session_uid: u32,
    packages: Vec<String>,
    packages_list: PathBuf,
}

impl PeerPolicy {
    pub fn from_config(cfg: &DaemonConfig) -> Self {
        Self {
            self_uid: unsafe { libc::geteuid() } as u32,
            session_uid: cfg.creds.uid,
            packages: cfg.peer_packages.clone(),
            packages_list: cfg.packages_list.clone(),
        }
    }

    /// Classify `uid`; `None` for peers that may not talk to the supervisor at all.
    pub fn classify(&self, uid: u32) -> Option<Caller> {
        if uid == 0 || uid == self.self_uid {
            return Some(Caller::Root);
        }
        if uid == self.session_uid {
            return Some(Caller::Session);
        }
        if self.package_uids().contains(&uid) {
            return Some(Caller::Android);
        }
        None
    }

    /// uids of the configured packages. packages.list lines are
    /// `<name> <uid> <debuggable> <data dir> <seinfo> <gids>`; it is re-read on every
    /// connection because package uids change on reinstall.
    fn package_uids(&self) -> Vec<u32> {
        if self.packages.is_empty() {
            return Vec::new();
        }
        let Ok(text) = fs::read_to_string(&self.packages_list) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| {
                let mut f = line.split_ascii_whitespace();
                let name = f.next()?;
                let uid = f.next()?.parse::<u32>().ok()?;
                self.packages.iter().any(|p| p == name).then_some(uid)
            })
            .collect()
    }
}

fn permitted(method: &str, caller: Caller) -> bool {
    match method {
        methods::SET_FOCUS | methods::SET_SCREEN | methods::SET_DNS => caller != Caller::Session,
        methods::BOOTSTRAP | methods::SHUTDOWN => caller == Caller::Root,
        methods::EXEC_PRIVILEGED | methods::SET_PROCESS_CLASS => {
            caller == Caller::Root || caller == Caller::Session
        }
        _ => true,
    }
}

fn params<T: DeserializeOwned>(call: &Call) -> Result<T, Reply> {
    serde_json::from_value(call.parameters()).map_err(|e| {
        // serde reports the offending field in the message; Varlink wants its name.
        let msg = e.to_string();
        let field = msg
            .split('`')
            .nth(1)
            .filter(|f| !f.is_empty())
            .unwrap_or("parameters")
            .to_string();
        Reply::invalid_parameter(&field)
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn supervisor_error(e: SupervisorError) -> Reply {
    match e {
        SupervisorError::RootfsMissing { searched } => {
            Reply::error(errors::ROOTFS_MISSING, json!({ "searched": searched }))
        }
        SupervisorError::InvalidDns { value } => {
            Reply::error(errors::INVALID_DNS, json!({ "value": value }))
        }
        SupervisorError::InvalidParameter(p) => Reply::invalid_parameter(p),
        SupervisorError::System { operation, source } => Reply::error(
            errors::SYSTEM_ERROR,
            json!({ "operation": operation, "message": source.to_string() }),
        ),
    }
}

fn service_call(call: &Call) -> Reply {
    match call.method.as_str() {
        "org.varlink.service.GetInfo" => Reply::Ok(json!({
            "vendor": VENDOR,
            "product": PRODUCT,
            "version": option_env!("CARGO_PKG_VERSION").unwrap_or("0"),
            "url": URL,
            "interfaces": [varlink::SERVICE_INTERFACE, interface::INTERFACE],
        })),
        "org.varlink.service.GetInterfaceDescription" => {
            let name = call
                .parameters()
                .get("interface")
                .and_then(Value::as_str)
                .map(str::to_string);
            match name.as_deref() {
                Some(varlink::SERVICE_INTERFACE) => {
                    Reply::Ok(json!({ "description": varlink::SERVICE_DESCRIPTION }))
                }
                Some(interface::INTERFACE) => {
                    Reply::Ok(json!({ "description": interface::DESCRIPTION }))
                }
                Some(other) => Reply::error(
                    varlink::errors::INTERFACE_NOT_FOUND,
                    json!({ "interface": other }),
                ),
                None => Reply::invalid_parameter("interface"),
            }
        }
        other => Reply::error(varlink::errors::METHOD_NOT_FOUND, json!({ "method": other })),
    }
}

/// Execute one call from `peer` against the supervisor.
pub fn dispatch(
    supervisor: &mut Supervisor,
    policy: &PeerPolicy,
    peer: PeerIdentity,
    call: &Call,
) -> Reply {
    let Some(caller) = policy.classify(peer.uid) else {
        return Reply::permission_denied();
    };
    if call.upgrade {
        return Reply::invalid_parameter("upgrade");
    }
    let (iface, _) = call.method.rsplit_once('.').unwrap_or(("", ""));
    if iface == varlink::SERVICE_INTERFACE {
        return service_call(call);
    }
    if iface != interface::INTERFACE {
        return Reply::error(
            varlink::errors::INTERFACE_NOT_FOUND,
            json!({ "interface": iface }),
        );
    }
    if !methods::ALL.contains(&call.method.as_str()) {
        return Reply::error(
            varlink::errors::METHOD_NOT_FOUND,
            json!({ "method": call.method }),
        );
    }
    if !permitted(&call.method, caller) {
        return Reply::permission_denied();
    }
    match call_method(supervisor, caller, peer, call) {
        Ok(reply) => reply,
        Err(reply) => reply,
    }
}

fn call_method(
    supervisor: &mut Supervisor,
    caller: Caller,
    peer: PeerIdentity,
    call: &Call,
) -> Result<Reply, Reply> {
    let allow_profile_sync = caller != Caller::Session;
    Ok(match call.method.as_str() {
        methods::GET_STATUS => Reply::Ok(json!({ "status": to_json(&supervisor.status()) })),
        methods::SET_FOCUS => {
            let p: SetFocusParams = params(call)?;
            supervisor
                .set_focus(p.focused)
                .map_err(|e| supervisor_error(system("set focus", e)))?;
            Reply::empty()
        }
        methods::SET_PROCESS_CLASS => {
            let p: SetProcessClassParams = params(call)?;
            if peer.pid <= 1 {
                return Err(Reply::invalid_parameter("pid"));
            }
            let cgroup = supervisor
                .set_process_class(peer.pid as u32, p.class)
                .map_err(|e| supervisor_error(system("set process class", e)))?;
            Reply::Ok(json!({ "cgroup": cgroup.display().to_string() }))
        }
        methods::SET_SCREEN => {
            let p: SetScreenParams = params(call)?;
            supervisor
                .set_screen_off(!p.screen_on)
                .map_err(|e| supervisor_error(system("set screen", e)))?;
            Reply::empty()
        }
        methods::SET_DNS => {
            let p: SetDnsParams = params(call)?;
            supervisor
                .update_dns(DnsConfig {
                    servers: p.servers,
                    search: p.search,
                })
                .map_err(supervisor_error)?;
            Reply::empty()
        }
        methods::LAUNCH => {
            let p: LaunchParams = params(call)?;
            let process = supervisor
                .launch_with_sync(p.spec, allow_profile_sync)
                .map_err(supervisor_error)?;
            Reply::Ok(json!({ "process": to_json(&process) }))
        }
        methods::ENSURE_SESSION => {
            let p: LaunchParams = params(call)?;
            let process = supervisor
                .ensure_session_with_sync(p.spec, allow_profile_sync)
                .map_err(supervisor_error)?;
            Reply::Ok(json!({ "process": to_json(&process) }))
        }
        methods::BOOTSTRAP => {
            let p: BootstrapParams = params(call)?;
            let rootfs = supervisor
                .bootstrap_rootfs(p.tarball.as_deref())
                .map_err(supervisor_error)?;
            Reply::Ok(json!({ "rootfs": rootfs.display().to_string() }))
        }
        methods::SHUTDOWN => {
            supervisor.request_shutdown();
            Reply::empty()
        }
        methods::EXEC_PRIVILEGED => {
            let p: ExecPrivilegedParams = params(call)?;
            if p.invalidate_cache == Some(true) {
                return Ok(Reply::Ok(json!({ "exitCode": 0 })));
            }
            if caller != Caller::Root && p.non_interactive == Some(true) {
                return Ok(Reply::error(
                    errors::PERMISSION_DENIED,
                    json!({ "reason": "authentication required" }),
                ));
            }
            Reply::error(
                errors::SYSTEM_ERROR,
                json!({ "operation": "exec_privileged", "message": "must be invoked over control socket" }),
            )
        }
        other => Reply::error(varlink::errors::METHOD_NOT_FOUND, json!({ "method": other })),
    })
}

fn system(operation: &'static str, source: io::Error) -> SupervisorError {
    SupervisorError::System { operation, source }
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
        // Callers are restricted by SELinux (andy_supervisor_socket) and by SO_PEERCRED.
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

    /// Wake a sleeping `serve*` loop (shutdown or reap).
    pub fn notify_wakeup(&self) {
        if self.wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(self.wake_fd, (&one as *const u64).cast::<libc::c_void>(), 8);
            }
        }
    }

    /// Serve the control socket until `Shutdown` or `stop_flag`.
    pub fn serve(
        &self,
        supervisor: &mut Supervisor,
        stop_flag: Arc<AtomicBool>,
    ) -> io::Result<()> {
        self.serve_with_wake_fd(supervisor, &stop_flag, None)
    }

    /// Serve with `poll(..., -1)` on the listener, `self.wake_fd` and an optional
    /// `external_wake_fd` written from the `SIGCHLD`/`SIGTERM`/`SIGINT` handlers.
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

        let policy = PeerPolicy::from_config(supervisor.config());
        let sudo_cache: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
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
                            handle_connection(stream, supervisor, &policy, &sudo_cache);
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

fn handle_connection(
    stream: UnixStream,
    supervisor: &mut Supervisor,
    policy: &PeerPolicy,
    sudo_cache: &Arc<Mutex<Option<Instant>>>,
) {
    let Ok(peer) = read_peer_cred(&stream) else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut served_any = false;

    while let Ok(Some(msg)) = varlink::read_message(&mut reader) {
        let Ok(call) = serde_json::from_slice::<Call>(&msg) else {
            break;
        };

        // Privileged execution runs asynchronously in a detached worker thread so biometric
        // confirmation or long-running commands (e.g. package installs) never block the
        // supervisor's main poll loop.
        if call.method == methods::EXEC_PRIVILEGED {
            handle_exec_privileged(reader, writer, supervisor, policy, peer, call, sudo_cache);
            return;
        }

        let reply = dispatch(supervisor, policy, peer, &call);
        let denied = reply.error_name() == Some(varlink::errors::PERMISSION_DENIED);
        if !call.oneway && varlink::write_reply(&mut writer, &reply).is_err() {
            break;
        }
        if denied || supervisor.is_shutdown_requested() {
            break;
        }
        if !served_any {
            served_any = true;
            // Allow rapid pipelined calls on the same socket without letting an idle
            // client stall the single-threaded accept loop for seconds.
            let _ = reader.get_ref().set_read_timeout(Some(Duration::from_millis(50)));
        }
    }
}

fn sudo_cache_valid(cache: &Arc<Mutex<Option<Instant>>>) -> bool {
    let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.is_some_and(|until| Instant::now() < until)
}

fn sudo_cache_refresh(cache: &Arc<Mutex<Option<Instant>>>) {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Instant::now() + SUDO_CACHE_TTL);
}

fn sudo_cache_clear(cache: &Arc<Mutex<Option<Instant>>>) {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn handle_exec_privileged(
    reader: BufReader<UnixStream>,
    mut writer: UnixStream,
    supervisor: &Supervisor,
    policy: &PeerPolicy,
    peer: PeerIdentity,
    call: Call,
    sudo_cache: &Arc<Mutex<Option<Instant>>>,
) {
    let Some(caller) = policy.classify(peer.uid) else {
        let _ = varlink::write_reply(&mut writer, &Reply::permission_denied());
        return;
    };
    if !permitted(&call.method, caller) {
        let _ = varlink::write_reply(&mut writer, &Reply::permission_denied());
        return;
    }
    let p: ExecPrivilegedParams = match params(&call) {
        Ok(p) => p,
        Err(reply) => {
            let _ = varlink::write_reply(&mut writer, &reply);
            return;
        }
    };

    if p.invalidate_cache == Some(true) {
        sudo_cache_clear(sudo_cache);
        let _ = varlink::write_reply(&mut writer, &Reply::Ok(json!({ "exitCode": 0 })));
        return;
    }

    if caller != Caller::Root && !sudo_cache_valid(sudo_cache) && p.non_interactive == Some(true) {
        let _ = varlink::write_reply(
            &mut writer,
            &Reply::error(
                errors::PERMISSION_DENIED,
                json!({ "reason": "authentication required" }),
            ),
        );
        return;
    }

    let dry_run = supervisor.config().dry_run;
    let mnt_ns_fd = match supervisor.dup_mount_ns_fd() {
        Ok(fd) => fd,
        Err(e) => {
            let _ = varlink::write_reply(
                &mut writer,
                &supervisor_error(system("dup mount namespace", e)),
            );
            return;
        }
    };
    if !dry_run && mnt_ns_fd.is_none() && !p.program.is_empty() {
        let _ = varlink::write_reply(
            &mut writer,
            &Reply::error(
                errors::ROOTFS_MISSING,
                json!({ "searched": [supervisor.config().rootfs.display().to_string()] }),
            ),
        );
        return;
    }

    let expect_stdio = call.more && !p.program.is_empty();
    if expect_stdio
        && varlink::write_continues_reply(&mut writer, json!({ "exitCode": -1 })).is_err()
    {
        if let Some(fd) = mnt_ns_fd {
            unsafe {
                libc::close(fd);
            }
        }
        return;
    }

    let stream = reader.into_inner();
    let framework_sock = supervisor.config().run_dir.join("org.andy.Framework");
    let cache = Arc::clone(sudo_cache);
    let session_uid = supervisor.config().creds.uid;
    let session_gid = supervisor.config().creds.gid;
    let supplementary_gids: Vec<libc::gid_t> = supervisor
        .config()
        .creds
        .supplementary_gids
        .iter()
        .map(|&g| g as libc::gid_t)
        .collect();

    std::thread::spawn(move || {
        run_exec_privileged_worker(
            stream,
            writer,
            caller,
            p,
            expect_stdio,
            mnt_ns_fd,
            framework_sock,
            cache,
            dry_run,
            session_uid,
            session_gid,
            supplementary_gids,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn run_exec_privileged_worker(
    stream: UnixStream,
    mut writer: UnixStream,
    caller: Caller,
    p: ExecPrivilegedParams,
    expect_stdio: bool,
    mnt_ns_fd: Option<RawFd>,
    framework_sock: PathBuf,
    cache: Arc<Mutex<Option<Instant>>>,
    dry_run: bool,
    session_uid: u32,
    session_gid: u32,
    supplementary_gids: Vec<libc::gid_t>,
) {
    struct FdGuard(Option<RawFd>);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if let Some(fd) = self.0.take() {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
    let mut ns_guard = FdGuard(mnt_ns_fd);

    let stdio_fds = if expect_stdio {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        match recv_stdio_fds(stream.as_raw_fd()) {
            Ok(fds) => Some(fds),
            Err(e) => {
                let _ = varlink::write_reply(
                    &mut writer,
                    &Reply::error(
                        errors::SYSTEM_ERROR,
                        json!({ "operation": "recv_stdio_fds", "message": e.to_string() }),
                    ),
                );
                return;
            }
        }
    } else {
        None
    };

    let _ = stream.set_read_timeout(None);
    let _ = writer.set_write_timeout(None);

    let close_stdio = |fds: Option<[RawFd; 3]>| {
        if let Some(arr) = fds {
            for fd in arr {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    };

    if caller != Caller::Root && !sudo_cache_valid(&cache) {
        let auth_res = if let Some(ref cred) = p.credential {
            verify_session_pin(ns_guard.0, session_uid, session_gid, cred)
        } else {
            match confirm_biometric(&framework_sock, &p) {
                Ok(()) => Ok(()),
                Err(reason) if reason.contains("Unavailable") => {
                    Err("pin_required".to_string())
                }
                Err(reason) => Err(reason),
            }
        };
        if let Err(reason) = auth_res {
            close_stdio(stdio_fds);
            let _ = varlink::write_reply(
                &mut writer,
                &Reply::error(errors::PERMISSION_DENIED, json!({ "reason": reason })),
            );
            return;
        }
        sudo_cache_refresh(&cache);
    }

    if p.program.is_empty() {
        close_stdio(stdio_fds);
        let _ = varlink::write_reply(&mut writer, &Reply::Ok(json!({ "exitCode": 0 })));
        return;
    }

    let mut cmd = if !p.program.contains('/') && ns_guard.0.is_some() {
        let mut c = Command::new("/usr/bin/env");
        c.arg("--").arg(&p.program).args(&p.args);
        c
    } else {
        let mut c = Command::new(&p.program);
        c.args(&p.args);
        c
    };
    cmd.env_clear();
    cmd.env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    cmd.env("HOME", "/root");
    cmd.env("USER", "root");
    cmd.env("LOGNAME", "root");
    cmd.env("TERM", "xterm-256color");
    cmd.env("ANDY_RUNTIME_DIR", "/run/andy");
    for (k, v) in &p.env {
        // Never allow untrusted callers to inject dynamic linker preload variables into root.
        if k.starts_with("LD_") || k == "PATH" {
            continue;
        }
        cmd.env(k, v);
    }

    if let Some([in_fd, out_fd, err_fd]) = stdio_fds {
        unsafe {
            cmd.stdin(Stdio::from_raw_fd(in_fd));
            cmd.stdout(Stdio::from_raw_fd(out_fd));
            cmd.stderr(Stdio::from_raw_fd(err_fd));
        }
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }

    let ns_fd_opt = ns_guard.0;
    let cwd_cstr = p
        .cwd
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|s| CString::new(s).ok());
    unsafe {
        cmd.pre_exec(move || {
            NetCredentials::reset_child_process_defaults_noalloc();
            if let Some(ns_fd) = ns_fd_opt {
                mount_ns::join_mount_namespace(ns_fd)?;
            }
            if let Some(ref cwd) = cwd_cstr {
                let _ = libc::chdir(cwd.as_ptr());
            }
            if !dry_run && !supplementary_gids.is_empty() {
                let _ = libc::setgroups(supplementary_gids.len() as _, supplementary_gids.as_ptr());
            }
            Ok(())
        });
    }

    let reply = match cmd.spawn() {
        Ok(mut child) => {
            // Close our duplicate of the mount namespace FD as soon as the child has forked.
            if let Some(fd) = ns_guard.0.take() {
                unsafe {
                    libc::close(fd);
                }
            }
            match child.wait() {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    let code = status
                        .code()
                        .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1));
                    Reply::Ok(json!({ "exitCode": code }))
                }
                Err(e) => Reply::error(
                    errors::SYSTEM_ERROR,
                    json!({ "operation": "wait", "message": e.to_string() }),
                ),
            }
        }
        Err(e) => Reply::error(
            errors::SYSTEM_ERROR,
            json!({ "operation": "spawn", "message": e.to_string() }),
        ),
    };
    let _ = varlink::write_reply(&mut writer, &reply);
}

/// Receive 3 stdio file descriptors (`[stdin, stdout, stderr]`) over `AF_UNIX` `SCM_RIGHTS`.
fn recv_stdio_fds(sock_fd: RawFd) -> io::Result<[RawFd; 3]> {
    let mut data = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: data.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * 3) as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    let n = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n <= 0 {
        return Err(if n == 0 {
            io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed before stdio handoff")
        } else {
            io::Error::last_os_error()
        });
    }

    let mut received: Vec<RawFd> = Vec::with_capacity(3);
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let cmsg_len = (*cmsg).cmsg_len as usize;
                let hdr_len = libc::CMSG_LEN(0) as usize;
                if cmsg_len > hdr_len {
                    let count = (cmsg_len - hdr_len) / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let mut fd: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            data_ptr.add(i * std::mem::size_of::<RawFd>()),
                            (&mut fd as *mut RawFd).cast::<u8>(),
                            std::mem::size_of::<RawFd>(),
                        );
                        received.push(fd);
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if received.len() < 3 {
        for fd in received {
            unsafe {
                libc::close(fd);
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected 3 stdio file descriptors",
        ));
    }
    for &extra in &received[3..] {
        unsafe {
            libc::close(extra);
        }
    }
    Ok([received[0], received[1], received[2]])
}

/// Request interactive biometric / device-credential confirmation from `AndyFramework`.
fn confirm_biometric(framework_sock: &Path, p: &ExecPrivilegedParams) -> Result<(), String> {
    let mut stream = UnixStream::connect(framework_sock)
        .map_err(|e| format!("cannot connect to framework auth socket: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(90)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut challenge_bytes = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut challenge_bytes);
    }
    let challenge: String = challenge_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let subtitle = if p.program.is_empty() {
        "Validate administrator credentials".to_string()
    } else if p.args.is_empty() {
        format!("sudo {}", p.program)
    } else {
        let joined = p.args.join(" ");
        let summary = format!("sudo {} {}", p.program, joined);
        if summary.len() > 96 {
            format!("{}...", &summary[..93])
        } else {
            summary
        }
    };

    let req = json!({
        "method": "org.andy.Auth.Confirm",
        "parameters": {
            "title": "Administrator privileges",
            "subtitle": subtitle,
            "challenge": challenge,
        }
    });
    let mut bytes = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
    bytes.push(0);
    stream
        .write_all(&bytes)
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed to send auth request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let raw = varlink::read_message(&mut reader)
        .map_err(|e| format!("failed to read auth reply: {e}"))?
        .ok_or_else(|| "framework closed connection during auth".to_string())?;
    let val: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("invalid auth reply JSON: {e}"))?;
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        let detail = val
            .get("parameters")
            .and_then(|p| p.get("reason").or_else(|| p.get("message")))
            .and_then(Value::as_str)
            .unwrap_or(err);
        return Err(detail.to_string());
    }
    Ok(())
}

/// Verify the session lockscreen PIN via `/usr/local/bin/andy-pam-auth` inside the container
/// mount namespace when Android `BiometricPrompt` reports no enrolled device credential.
fn verify_session_pin(
    mnt_ns_fd: Option<RawFd>,
    session_uid: u32,
    session_gid: u32,
    pin: &str,
) -> Result<(), String> {
    if pin.is_empty() {
        return Err("Sorry, try again.".to_string());
    }
    let Some(ns_fd) = mnt_ns_fd else {
        return Err("authentication unavailable".to_string());
    };
    let mut cmd = Command::new("/usr/local/bin/andy-pam-auth");
    cmd.env_clear()
        .env("HOME", "/home/andy")
        .env("USER", "andy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let uid_t = session_uid as libc::uid_t;
    let gid_t = session_gid as libc::gid_t;
    unsafe {
        cmd.pre_exec(move || {
            NetCredentials::reset_child_process_defaults_noalloc();
            mount_ns::join_mount_namespace(ns_fd)?;
            NetCredentials::apply_in_child_noalloc(uid_t, gid_t, &[])?;
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch pin verifier: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(pin.as_bytes());
        let _ = stdin.write_all(b"\n");
    }
    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        _ => Err("Sorry, try again.".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_idl_method_is_dispatched() {
        let declared = varlink::idl_methods(interface::DESCRIPTION);
        assert!(!declared.is_empty());
        let mut handled: Vec<&str> = methods::ALL.to_vec();
        handled.sort_unstable();
        let mut declared_sorted: Vec<&str> = declared.iter().map(String::as_str).collect();
        declared_sorted.sort_unstable();
        assert_eq!(handled, declared_sorted);
    }

    #[test]
    fn method_authorization_matrix() {
        for m in methods::ALL {
            assert!(permitted(m, Caller::Root), "{m}");
        }
        assert!(!permitted(methods::SET_FOCUS, Caller::Session));
        assert!(!permitted(methods::SET_SCREEN, Caller::Session));
        assert!(!permitted(methods::SET_DNS, Caller::Session));
        assert!(!permitted(methods::BOOTSTRAP, Caller::Android));
        assert!(!permitted(methods::SHUTDOWN, Caller::Android));
        assert!(!permitted(methods::SHUTDOWN, Caller::Session));
        assert!(permitted(methods::SET_FOCUS, Caller::Android));
        assert!(permitted(methods::SET_DNS, Caller::Android));
        assert!(permitted(methods::GET_STATUS, Caller::Session));
        assert!(permitted(methods::ENSURE_SESSION, Caller::Android));
        assert!(permitted(methods::EXEC_PRIVILEGED, Caller::Root));
        assert!(permitted(methods::EXEC_PRIVILEGED, Caller::Session));
        assert!(!permitted(methods::EXEC_PRIVILEGED, Caller::Android));
        assert!(permitted(methods::SET_PROCESS_CLASS, Caller::Root));
        assert!(permitted(methods::SET_PROCESS_CLASS, Caller::Session));
        assert!(!permitted(methods::SET_PROCESS_CLASS, Caller::Android));
    }
}
