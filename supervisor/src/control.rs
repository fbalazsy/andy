//! `org.andy.Supervisor` Varlink service on the control socket
//! (`/data/andy/run/org.andy.Supervisor`, `/run/andy/org.andy.Supervisor` in the session).
//!
//! Peers are identified with `SO_PEERCRED`. Accepted are uid 0, the session uid and
//! the uids of the configured Android packages (`--peer-package`). Focus and screen
//! changes are accepted only from Android callers, `Bootstrap` and `Shutdown` only
//! from uid 0.

use crate::interface::{
    self, errors, methods, BootstrapParams, LaunchParams, SetDnsParams, SetFocusParams,
    SetScreenParams,
};
use crate::net_creds::DnsConfig;
use crate::supervisor::{Supervisor, SupervisorError};
use crate::varlink::{self, Call, Reply};
use crate::DaemonConfig;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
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
    match call_method(supervisor, caller, call) {
        Ok(reply) => reply,
        Err(reply) => reply,
    }
}

fn call_method(supervisor: &mut Supervisor, caller: Caller, call: &Call) -> Result<Reply, Reply> {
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
                            handle_connection(stream, supervisor, &policy);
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

fn handle_connection(stream: UnixStream, supervisor: &mut Supervisor, policy: &PeerPolicy) {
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
    }
}
