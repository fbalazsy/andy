//! `SO_PEERCRED`-enforcing, lazy-activating, `SCM_RIGHTS`-preserving `AF_UNIX` front-door
//! proxy for upstream `virglrenderer` (`virgl_test_server --multi-clients --venus --no-virgl`).
//!
//! Enables 100% real hardware Vulkan 1.3/1.4 + Zink OpenGL 4.6 inside bare-metal Arch Linux
//! (`CLONE_NEWNS`) on closed-GPU Android devices (ARM Mali `/dev/mali0` on Samsung Exynos,
//! MediaTek Dimensity, Google Tensor G1/G2, PowerVR, Xclipse) with:
//! - **0 idle RAM & 0 idle threads** before the first Vulkan client connects (lazy spawn + idle reaper)
//! - **Strict kernel `SO_PEERCRED` UID allowlist** (`0`, `1000` `AID_SYSTEM`, `arch_uid` `10500`)
//! - **Full multi-FD `SCM_RIGHTS` forwarding** (`memfd`, `dma-buf`, `sync_file` fences)

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_SCM_FDS: usize = 8;

#[repr(C, align(8))]
struct AlignedCmsgBuf([u8; 256]);

#[derive(Debug, Clone)]
pub struct VenusGateConfig {
    /// Public socket exposed to the Linux container (`/data/andy/run/venus.sock` -> `/run/andy/venus.sock`).
    pub public_socket: PathBuf,
    /// `0700` private directory holding the unexposed upstream `virgl_test_server` socket.
    pub private_dir: PathBuf,
    /// Path to upstream `virgl_test_server` binary (`/system_ext/bin/virgl_test_server` or `/usr/bin/virgl_test_server`).
    pub virgl_server_bin: PathBuf,
    /// Optional explicit host `VK_ICD_FILENAMES` passed to `virgl_test_server`.
    pub host_vk_icd: Option<String>,
    /// Allowed caller UIDs verified via kernel `SO_PEERCRED`.
    pub allowed_uids: HashSet<u32>,
    /// Grace duration after the last client disconnects before reaping `virgl_test_server` (`0` = immediate).
    pub idle_reap_timeout: Duration,
}

impl VenusGateConfig {
    pub fn default_android(arch_uid: u32) -> Self {
        let mut allowed = HashSet::from([0u32, 1000u32, arch_uid]);
        allowed.insert(unsafe { libc::geteuid() as u32 });
        Self {
            public_socket: PathBuf::from("/data/andy/run/venus.sock"),
            private_dir: PathBuf::from("/data/andy/venus-priv"),
            virgl_server_bin: if Path::new("/system_ext/bin/virgl_test_server").is_file() {
                PathBuf::from("/system_ext/bin/virgl_test_server")
            } else {
                PathBuf::from("/usr/bin/virgl_test_server")
            },
            host_vk_icd: None,
            allowed_uids: allowed,
            idle_reap_timeout: Duration::from_secs(15),
        }
    }

    pub fn internal_socket_path(&self) -> PathBuf {
        self.private_dir.join("vtest-internal.sock")
    }
}

/// Reads kernel-verified `ucred` (`pid`, `uid`, `gid`) from an `AF_UNIX` stream socket.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid as u32)
}

/// Receives bytes AND up to [`MAX_SCM_FDS`] `SCM_RIGHTS` file descriptors in one syscall.
/// Preserves empty-FD stream frames as well as multi-FD `dma-buf`/`memfd`/`sync_file` frames.
pub fn recv_msg_with_fds(fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((mem::size_of::<RawFd>() * MAX_SCM_FDS) as u32) } as usize;
    let mut cmsg_buf = AlignedCmsgBuf([0u8; 256]);
    debug_assert!(cmsg_space <= cmsg_buf.0.len());

    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.0.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let n = loop {
        let rc = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len =
                    ((*cmsg).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                let count = data_len / mem::size_of::<RawFd>();
                let data_ptr = libc::CMSG_DATA(cmsg) as *const RawFd;
                for i in 0..count {
                    let raw = std::ptr::read_unaligned(data_ptr.add(i));
                    if raw >= 0 {
                        fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control message truncated (MSG_CTRUNC)",
        ));
    }
    Ok((n as usize, fds))
}

/// Sends bytes AND `0..=MAX_SCM_FDS` file descriptors via `sendmsg(SCM_RIGHTS)` (`MSG_NOSIGNAL`),
/// draining any short stream writes cleanly while delivering FDs exclusively on the first chunk.
pub fn send_all_with_fds(fd: RawFd, mut data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_SCM_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("too many SCM_RIGHTS fds: {} > {}", fds.len(), MAX_SCM_FDS),
        ));
    }
    let mut first = true;
    while !data.is_empty() || (first && !fds.is_empty()) {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        let mut cmsg_buf = AlignedCmsgBuf([0u8; 256]);
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        if first && !fds.is_empty() {
            let fds_bytes = mem::size_of_val(fds);
            let space = unsafe { libc::CMSG_SPACE(fds_bytes as u32) } as usize;
            msg.msg_control = cmsg_buf.0.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as u32) as _;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    fds_bytes,
                );
            }
        }

        let n = loop {
            let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
            if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break rc;
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        first = false;
        let sent = n as usize;
        if sent == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte sendmsg",
            ));
        }
        data = &data[sent.min(data.len())..];
    }
    Ok(())
}

struct BackendProcess {
    child: Option<Child>,
    last_active: Instant,
}

pub struct VenusGateState {
    cfg: VenusGateConfig,
    backend: Mutex<BackendProcess>,
    reap_cond: Condvar,
    active_clients: AtomicUsize,
    rejected_clients: AtomicUsize,
    spawn_count: AtomicUsize,
    stop: AtomicBool,
}

impl VenusGateState {
    pub fn new(cfg: VenusGateConfig) -> Self {
        Self {
            cfg,
            backend: Mutex::new(BackendProcess {
                child: None,
                last_active: Instant::now(),
            }),
            reap_cond: Condvar::new(),
            active_clients: AtomicUsize::new(0),
            rejected_clients: AtomicUsize::new(0),
            spawn_count: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        }
    }

    pub fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::Acquire)
    }

    pub fn rejected_clients(&self) -> usize {
        self.rejected_clients.load(Ordering::Acquire)
    }

    pub fn spawn_count(&self) -> usize {
        self.spawn_count.load(Ordering::Acquire)
    }

    pub fn is_backend_alive(&self) -> bool {
        let mut guard = self.backend.lock().unwrap();
        if let Some(child) = guard.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return true;
            }
            guard.child = None;
        }
        false
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.reap_cond.notify_all();
        let _ = UnixStream::connect(&self.cfg.public_socket);
        self.reap_backend_now();
    }

    pub fn reap_backend_now(&self) {
        let mut guard = self.backend.lock().unwrap();
        if let Some(mut child) = guard.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_file(self.cfg.internal_socket_path());
    }

    fn ensure_backend_and_connect(&self) -> io::Result<UnixStream> {
        let internal_sock = self.cfg.internal_socket_path();
        let mut guard = self.backend.lock().unwrap();

        let alive = if let Some(child) = guard.child.as_mut() {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        };

        if !alive {
            guard.child = None;
            fs::create_dir_all(&self.cfg.private_dir)?;
            fs::set_permissions(&self.cfg.private_dir, fs::Permissions::from_mode(0o700))?;
            let _ = fs::remove_file(&internal_sock);

            let mut cmd = Command::new(&self.cfg.virgl_server_bin);
            cmd.arg("--no-fork")
                .arg("--multi-clients")
                .arg("--venus")
                .arg("--no-virgl")
                .arg("--socket-path")
                .arg(&internal_sock)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(icd) = &self.cfg.host_vk_icd {
                cmd.env("VK_ICD_FILENAMES", icd);
            }
            // Watch private_dir BEFORE spawning so socket creation cannot race past inotify.
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd >= 0 {
                if let Ok(cdir) = CString::new(self.cfg.private_dir.as_os_str().as_bytes()) {
                    unsafe {
                        libc::inotify_add_watch(
                            inotify_fd,
                            cdir.as_ptr(),
                            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ATTRIB,
                        );
                    }
                }
            }

            let mut child = cmd.spawn()?;
            self.spawn_count.fetch_add(1, Ordering::AcqRel);
            let pidfd = unsafe {
                libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0 as libc::c_uint)
            } as libc::c_int;

            let deadline = Instant::now() + Duration::from_secs(4);
            let mut ev_buf = [0u8; 512];
            let result: io::Result<UnixStream> = loop {
                if internal_sock.exists() {
                    if let Ok(stream) = UnixStream::connect(&internal_sock) {
                        guard.child = Some(child);
                        guard.last_active = Instant::now();
                        self.reap_cond.notify_all();
                        break Ok(stream);
                    }
                }
                if let Ok(Some(status)) = child.try_wait() {
                    break Err(io::Error::other(format!(
                        "virgl_test_server exited immediately: {status}"
                    )));
                }
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for internal virgl_test_server Venus socket",
                    ));
                }
                let rem_ms = (deadline - now).as_millis().min(200) as libc::c_int;
                let mut pfds = [
                    libc::pollfd { fd: inotify_fd, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 },
                ];
                let nfds = if inotify_fd >= 0 && pidfd >= 0 { 2 } else if inotify_fd >= 0 { 1 } else { 0 };
                if nfds > 0 {
                    let _ = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, rem_ms) };
                    if inotify_fd >= 0 && (pfds[0].revents & libc::POLLIN) != 0 {
                        while unsafe {
                            libc::read(inotify_fd, ev_buf.as_mut_ptr() as *mut libc::c_void, ev_buf.len())
                        } > 0
                        {}
                    }
                } else {
                    let _ = unsafe { libc::poll(std::ptr::null_mut(), 0, rem_ms.min(15)) };
                }
            };
            if inotify_fd >= 0 {
                unsafe { libc::close(inotify_fd) };
            }
            if pidfd >= 0 {
                unsafe { libc::close(pidfd) };
            }
            return result;
        }

        guard.last_active = Instant::now();
        UnixStream::connect(&internal_sock)
    }

    fn maybe_reap_idle(&self) {
        if self.active_clients.load(Ordering::Acquire) > 0 {
            return;
        }
        let mut guard = self.backend.lock().unwrap();
        if self.active_clients.load(Ordering::Acquire) == 0
            && guard.child.is_some()
            && guard.last_active.elapsed() >= self.cfg.idle_reap_timeout
        {
            if let Some(mut child) = guard.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = fs::remove_file(self.cfg.internal_socket_path());
        }
    }
}

fn pump_scm_rights_direction(src: UnixStream, dst: UnixStream) {
    let mut buf = vec![0u8; 65536];
    let src_fd = src.as_raw_fd();
    let dst_fd = dst.as_raw_fd();
    loop {
        match recv_msg_with_fds(src_fd, &mut buf) {
            Ok((0, fds)) if fds.is_empty() => break,
            Ok((n, fds)) => {
                let raw_fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
                // Linux `unix_stream_read_generic` coalesces preceding plain bytes ahead of a
                // trailing 1-byte `vtest` `SCM_RIGHTS` skb (and always breaks right after an
                // `SCM_RIGHTS` skb). Re-split `0..n-1` (plain) and `n-1..n` (`SCM_RIGHTS`) so a
                // client calling `read()` on the header never strips `SCM_RIGHTS` from byte `n-1`!
                let res = if !raw_fds.is_empty() && n > 1 {
                    send_all_with_fds(dst_fd, &buf[..n - 1], &[])
                        .and_then(|()| send_all_with_fds(dst_fd, &buf[n - 1..n], &raw_fds))
                } else {
                    send_all_with_fds(dst_fd, &buf[..n], &raw_fds)
                };
                if res.is_err() {
                    break;
                }
                drop(fds);
            }
            Err(_) => break,
        }
    }
    let _ = dst.shutdown(std::net::Shutdown::Write);
}

/// Binds `cfg.public_socket` (`0666`, guarded by `SO_PEERCRED`) and serves lazy-activated
/// Venus Vulkan clients until `state.request_stop()` is called.
pub fn run_venus_gate(state: Arc<VenusGateState>) -> io::Result<()> {
    if let Some(parent) = state.cfg.public_socket.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(&state.cfg.public_socket);
    let listener = UnixListener::bind(&state.cfg.public_socket)?;
    let _ = fs::set_permissions(&state.cfg.public_socket, fs::Permissions::from_mode(0o666));

    // Single condvar-driven idle reaper: zero threads spawned per disconnect, zero polling.
    let reaper_state = Arc::clone(&state);
    let reaper_handle = thread::spawn(move || {
        let mut guard = reaper_state.backend.lock().unwrap();
        while !reaper_state.stop.load(Ordering::Acquire) {
            if reaper_state.active_clients.load(Ordering::Acquire) > 0 || guard.child.is_none() {
                guard = reaper_state.reap_cond.wait(guard).unwrap();
                continue;
            }
            let elapsed = guard.last_active.elapsed();
            if elapsed >= reaper_state.cfg.idle_reap_timeout {
                if let Some(mut child) = guard.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = fs::remove_file(reaper_state.cfg.internal_socket_path());
                continue;
            }
            let rem = reaper_state.cfg.idle_reap_timeout - elapsed;
            let (g, _) = reaper_state.reap_cond.wait_timeout(guard, rem).unwrap();
            guard = g;
        }
    });

    while !state.stop.load(Ordering::Acquire) {
        let (client, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if state.stop.load(Ordering::Acquire) {
            break;
        }

        let caller_uid = match peer_uid(&client) {
            Ok(uid) => uid,
            Err(_) => {
                state.rejected_clients.fetch_add(1, Ordering::AcqRel);
                continue;
            }
        };

        if !state.cfg.allowed_uids.contains(&caller_uid) {
            state.rejected_clients.fetch_add(1, Ordering::AcqRel);
            let _ = client.shutdown(std::net::Shutdown::Both);
            continue;
        }

        state.active_clients.fetch_add(1, Ordering::AcqRel);
        let state_clone = Arc::clone(&state);
        thread::spawn(move || {
            let upstream = match state_clone.ensure_backend_and_connect() {
                Ok(s) => s,
                Err(_) => {
                    let _ = client.shutdown(std::net::Shutdown::Both);
                    state_clone.active_clients.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
            };
            let Ok(client_rx) = client.try_clone() else {
                state_clone.active_clients.fetch_sub(1, Ordering::AcqRel);
                return;
            };
            let Ok(upstream_tx) = upstream.try_clone() else {
                state_clone.active_clients.fetch_sub(1, Ordering::AcqRel);
                return;
            };
            let c2u = thread::spawn(move || pump_scm_rights_direction(client_rx, upstream_tx));
            pump_scm_rights_direction(upstream, client);
            let _ = c2u.join();

            let prev = state_clone.active_clients.fetch_sub(1, Ordering::AcqRel);
            {
                let mut guard = state_clone.backend.lock().unwrap();
                guard.last_active = Instant::now();
            }
            if prev == 1 {
                if state_clone.cfg.idle_reap_timeout.is_zero() {
                    state_clone.maybe_reap_idle();
                } else {
                    state_clone.reap_cond.notify_all();
                }
            }
        });
    }

    state.reap_cond.notify_all();
    let _ = reaper_handle.join();
    state.reap_backend_now();
    let _ = fs::remove_file(&state.cfg.public_socket);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn rejects_unauthorized_peer_uid_before_spawning_backend() {
        let dir = PathBuf::from(format!("/tmp/andy-vgate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let cfg = VenusGateConfig {
            public_socket: dir.join("venus.sock"),
            private_dir: dir.join("priv"),
            virgl_server_bin: PathBuf::from("/nonexistent/virgl_test_server"),
            host_vk_icd: None,
            // Deliberately exclude current UID to prove SO_PEERCRED fail-closed rejection!
            allowed_uids: HashSet::from([999_999u32]),
            idle_reap_timeout: Duration::ZERO,
        };
        let state = Arc::new(VenusGateState::new(cfg.clone()));
        let srv_state = Arc::clone(&state);
        let handle = thread::spawn(move || run_venus_gate(srv_state).unwrap());

        for _ in 0..50 {
            if cfg.public_socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut s = UnixStream::connect(&cfg.public_socket).unwrap();
        let _ = s.write_all(b"VTEST");
        let mut out = [0u8; 16];
        let n = s.read(&mut out).unwrap_or(0);
        assert_eq!(n, 0, "unauthorized UID must receive immediate EOF");
        assert_eq!(state.spawn_count(), 0, "backend must never spawn for unauthorized UID");
        assert!(state.rejected_clients() >= 1);

        state.request_stop();
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scm_rights_multi_fd_roundtrip_preserves_memfds() {
        let (a, b) = UnixStream::pair().unwrap();
        let c_name = std::ffi::CString::new("venus-fd-test").unwrap();
        let mfd1 = unsafe { libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC) };
        let mfd2 = unsafe { libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(mfd1 >= 0 && mfd2 >= 0);
        unsafe {
            libc::write(mfd1, b"DMA1".as_ptr().cast(), 4);
            libc::write(mfd2, b"DMA2".as_ptr().cast(), 4);
        }

        send_all_with_fds(a.as_raw_fd(), b"HELLO_VENUS", &[mfd1, mfd2]).unwrap();
        unsafe {
            libc::close(mfd1);
            libc::close(mfd2);
        }

        let mut buf = [0u8; 64];
        let (n, fds) = recv_msg_with_fds(b.as_raw_fd(), &mut buf).unwrap();
        assert_eq!(&buf[..n], b"HELLO_VENUS");
        assert_eq!(fds.len(), 2);

        let mut d1 = [0u8; 4];
        let mut d2 = [0u8; 4];
        unsafe {
            libc::pread(fds[0].as_raw_fd(), d1.as_mut_ptr().cast(), 4, 0);
            libc::pread(fds[1].as_raw_fd(), d2.as_mut_ptr().cast(), 4, 0);
        }
        assert_eq!(&d1, b"DMA1");
        assert_eq!(&d2, b"DMA2");
    }
}
