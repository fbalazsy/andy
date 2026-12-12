//! Symmetrical Host <-> Guest `AF_VSOCK` (and `AF_UNIX` test-loopback) bridge with
//! live 4 KiB page-diffing `MAP_SHARED` `memfd` + `SCM_RIGHTS` file-descriptor virtualization.
//!
//! Makes an Android 16/17 AVF / pKVM Linux VM look 100% identical to `CLONE_NEWNS` from
//! the perspective of `andyd`, `andy`, `PipeWire`, `PipelineHandlerAndy` (`libcamera`),
//! Wayland compositors (`wayland-0`), and desktop/mobile applications.

use crate::venus_gate::{peer_uid, recv_msg_with_fds, send_all_with_fds};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const VMADDR_CID_ANY: u32 = libc::VMADDR_CID_ANY;
pub const VMADDR_CID_HOST: u32 = 2;
pub const DEFAULT_VSOCK_PORT: u32 = 7300;

const PKT_CREATE_VFD: u8 = 1;
const PKT_SYNC_VFD: u8 = 2;
const PKT_MSG: u8 = 3;
const PKT_EOF: u8 = 4;

const PAGE_CHUNK: usize = 4096;
const OMCA_MAGIC_LE: u32 = 0x4F4D_4341;
const MAX_TRACKED_VFDS: usize = 64;
const MAX_SYNC_VFD_LEN: usize = 16 * 1024 * 1024;

/// Runtime directory sockets bridged between the Android host and an AVF/pKVM guest.
pub const DEFAULT_CHANNELS: &[&str] = &[
    "org.andy.Framework",
    "org.andy.Supervisor",
    "camera.sock",
    "wayland-0",
    "aaudio.sock",
];

#[derive(Debug, Clone)]
pub enum BridgeTransport {
    /// Real hardware-virtualized `AF_VSOCK` (`vhost-vsock` / Android AVF `crosvm`).
    Vsock { cid: u32, port: u32 },
    /// Local `AF_UNIX` directory multiplexing (`<dir>/vsock-mux.sock`) for unprivileged unit tests.
    UnixMux { socket_path: PathBuf },
}

/// Raw stream wrapper unifying `AF_VSOCK` (`SOCK_STREAM`) and `AF_UNIX` (`SOCK_STREAM`) FDs.
pub struct RawStream(OwnedFd);

impl RawStream {
    pub fn from_owned(fd: OwnedFd) -> Self {
        Self(fd)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let dup_fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(dup_fd) }))
    }

    pub fn shutdown_both(&self) {
        unsafe {
            let _ = libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR);
        }
    }
}

impl Read for RawStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

impl Write for RawStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let n = unsafe {
                libc::send(
                    self.0.as_raw_fd(),
                    buf.as_ptr().cast(),
                    buf.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct RawListener {
    vsock_fd: Option<OwnedFd>,
    unix_lis: Option<UnixListener>,
}

impl RawListener {
    pub fn bind(transport: &BridgeTransport) -> io::Result<Self> {
        match transport {
            BridgeTransport::Vsock { cid, port } => {
                let fd = unsafe {
                    libc::socket(
                        libc::AF_VSOCK,
                        libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                        0,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                let mut addr: libc::sockaddr_vm = unsafe { mem::zeroed() };
                addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
                addr.svm_cid = *cid;
                addr.svm_port = *port;
                if unsafe {
                    libc::bind(
                        owned.as_raw_fd(),
                        (&addr as *const libc::sockaddr_vm).cast(),
                        mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if unsafe { libc::listen(owned.as_raw_fd(), 64) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    vsock_fd: Some(owned),
                    unix_lis: None,
                })
            }
            BridgeTransport::UnixMux { socket_path } => {
                if let Some(parent) = socket_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let _ = fs::remove_file(socket_path);
                let lis = UnixListener::bind(socket_path)?;
                Ok(Self {
                    vsock_fd: None,
                    unix_lis: Some(lis),
                })
            }
        }
    }

    pub fn accept(&self) -> io::Result<RawStream> {
        if let Some(vfd) = &self.vsock_fd {
            loop {
                let cfd = unsafe {
                    libc::accept4(
                        vfd.as_raw_fd(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        libc::SOCK_CLOEXEC,
                    )
                };
                if cfd < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                return Ok(RawStream::from_owned(unsafe { OwnedFd::from_raw_fd(cfd) }));
            }
        }
        let (stream, _) = self.unix_lis.as_ref().unwrap().accept()?;
        Ok(RawStream::from_owned(OwnedFd::from(stream)))
    }
}

pub fn connect_transport(transport: &BridgeTransport) -> io::Result<RawStream> {
    match transport {
        BridgeTransport::Vsock { cid, port } => {
            let fd = unsafe {
                libc::socket(
                    libc::AF_VSOCK,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut addr: libc::sockaddr_vm = unsafe { mem::zeroed() };
            addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
            addr.svm_cid = *cid;
            addr.svm_port = *port;
            if unsafe {
                libc::connect(
                    owned.as_raw_fd(),
                    (&addr as *const libc::sockaddr_vm).cast(),
                    mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(RawStream::from_owned(owned))
        }
        BridgeTransport::UnixMux { socket_path } => {
            let stream = UnixStream::connect(socket_path)?;
            Ok(RawStream::from_owned(OwnedFd::from(stream)))
        }
    }
}

/// Outbound shared-memory region (`memfd`/`wl_shm`/`OMCA` ring) sent via `SCM_RIGHTS` by a local
/// `AF_UNIX` peer and mirrored across `AF_VSOCK` via 4 KiB page-delta tracking.
struct TrackedOutboundMmap {
    vfd_id: u32,
    ptr: *const u8,
    size: usize,
    shadow: Vec<u8>,
    _fd: OwnedFd,
}

unsafe impl Send for TrackedOutboundMmap {}

impl Drop for TrackedOutboundMmap {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            unsafe {
                let _ = libc::munmap(self.ptr as *mut libc::c_void, self.size);
            }
        }
    }
}

/// Inbound virtualized `MAP_SHARED` `memfd` materialized locally for `sendmsg(SCM_RIGHTS)`.
struct MaterializedInboundMemfd {
    fd: OwnedFd,
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for MaterializedInboundMemfd {}

impl Drop for MaterializedInboundMemfd {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            unsafe {
                let _ = libc::munmap(self.ptr.cast(), self.size);
            }
        }
    }
}

fn write_pkt_create_vfd(w: &mut dyn Write, vfd_id: u32, size: u64, init: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; 1 + 4 + 8 + 4];
    hdr[0] = PKT_CREATE_VFD;
    hdr[1..5].copy_from_slice(&vfd_id.to_le_bytes());
    hdr[5..13].copy_from_slice(&size.to_le_bytes());
    hdr[13..17].copy_from_slice(&(init.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(init)?;
    w.flush()
}

fn write_pkt_sync_vfd(w: &mut dyn Write, vfd_id: u32, offset: u64, slice: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; 1 + 4 + 8 + 4];
    hdr[0] = PKT_SYNC_VFD;
    hdr[1..5].copy_from_slice(&vfd_id.to_le_bytes());
    hdr[5..13].copy_from_slice(&offset.to_le_bytes());
    hdr[13..17].copy_from_slice(&(slice.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(slice)?;
    Ok(())
}

fn write_pkt_msg(w: &mut dyn Write, payload: &[u8], vfds: &[u32]) -> io::Result<()> {
    let mut hdr = [0u8; 1 + 4 + 1];
    hdr[0] = PKT_MSG;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    hdr[5] = vfds.len() as u8;
    w.write_all(&hdr)?;
    for &id in vfds {
        w.write_all(&id.to_le_bytes())?;
    }
    w.write_all(payload)?;
    w.flush()
}

/// Scans tracked outbound `mmap`s for 4 KiB dirty pages and emits `PKT_SYNC_VFD` packets.
/// For `OMCA` lock-free camera rings (`magic == 0x4F4D4341`), payload pages (`>= 4096`) are
/// transmitted *first* and page `0` (`RingHeader` + `SlotMeta` seqlocks) is transmitted *last*
/// so lock-free readers on the remote VM side never observe torn frames!
fn sync_dirty_outbound_mmaps(
    tracked: &mut [TrackedOutboundMmap],
    tx: &Mutex<RawStream>,
) -> io::Result<usize> {
    let mut synced_pages = 0usize;
    for item in tracked.iter_mut() {
        let live = unsafe { std::slice::from_raw_parts(item.ptr, item.size) };
        let is_omca = item.size >= 64
            && u32::from_le_bytes([live[0], live[1], live[2], live[3]]) == OMCA_MAGIC_LE;

        let total_chunks = item.size.div_ceil(PAGE_CHUNK);
        // Visit payload pages first if OMCA ring, then page 0 last.
        let order: Box<dyn Iterator<Item = usize>> = if is_omca && total_chunks > 1 {
            Box::new((1..total_chunks).chain(std::iter::once(0)))
        } else {
            Box::new(0..total_chunks)
        };

        let mut dirty_slices: Vec<(usize, Vec<u8>)> = Vec::new();
        for chunk_idx in order {
            let start = chunk_idx * PAGE_CHUNK;
            let end = (start + PAGE_CHUNK).min(item.size);
            let cur = &live[start..end];
            if cur != &item.shadow[start..end] {
                item.shadow[start..end].copy_from_slice(cur);
                dirty_slices.push((start, cur.to_vec()));
            }
        }

        if !dirty_slices.is_empty() {
            let mut guard = tx.lock().unwrap();
            for (offset, data) in dirty_slices {
                write_pkt_sync_vfd(&mut *guard, item.vfd_id, offset as u64, &data)?;
                synced_pages += 1;
            }
            guard.flush()?;
        }
    }
    Ok(synced_pages)
}

fn register_outbound_fd(
    fd: OwnedFd,
    next_id: &AtomicU32,
    tracked: &Mutex<Vec<TrackedOutboundMmap>>,
    tx: &Mutex<RawStream>,
) -> io::Result<Option<u32>> {
    let mut st: libc::stat = unsafe { mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Ok(None);
    }
    let size = st.st_size.max(0) as usize;
    if size == 0 || size > 128 * 1024 * 1024 {
        return Ok(None);
    }
    let mapped = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Ok(None);
    }
    let ptr = mapped as *const u8;
    let init = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
    let vfd_id = next_id.fetch_add(1, Ordering::AcqRel);
    {
        let mut guard = tx.lock().unwrap();
        write_pkt_create_vfd(&mut *guard, vfd_id, size as u64, &init)?;
    }
    let mut tracked_guard = tracked.lock().unwrap();
    while tracked_guard.len() >= MAX_TRACKED_VFDS {
        tracked_guard.remove(0);
    }
    tracked_guard.push(TrackedOutboundMmap {
        vfd_id,
        ptr,
        size,
        shadow: init,
        _fd: fd,
    });
    Ok(Some(vfd_id))
}

/// Bridges one connected `UnixStream` <-> `RawStream` (`AF_VSOCK` or `UnixMux`) bidirectionally,
/// including full `SCM_RIGHTS` `memfd` virtualization and asynchronous `MAP_SHARED` ring syncing.
pub fn run_tunnel_session(unix: UnixStream, vsock: RawStream) {
    let Ok(unix_rx) = unix.try_clone() else {
        return;
    };
    let Ok(vsock_tx_raw) = vsock.try_clone() else {
        return;
    };

    let vsock_tx = Arc::new(Mutex::new(vsock_tx_raw));
    let tracked = Arc::new(Mutex::new(Vec::<TrackedOutboundMmap>::new()));
    let tracked_cv = Arc::new(Condvar::new());
    let alive = Arc::new(AtomicBool::new(true));
    let next_vfd_id = Arc::new(AtomicU32::new(1));

    // Event-driven delta-watcher: parks on `Condvar` (0 wakeups/sec) until at least 1
    // shared-memory FD is registered (e.g. an active `camera.sock` OMCA ring), then
    // streams dirty pages and exits immediately when `alive` becomes false.
    let watcher_tracked = Arc::clone(&tracked);
    let watcher_cv = Arc::clone(&tracked_cv);
    let watcher_tx = Arc::clone(&vsock_tx);
    let watcher_alive = Arc::clone(&alive);
    let watcher_handle = thread::spawn(move || {
        loop {
            let mut guard = watcher_tracked.lock().unwrap();
            while watcher_alive.load(Ordering::Acquire) && guard.is_empty() {
                guard = watcher_cv.wait(guard).unwrap();
            }
            if !watcher_alive.load(Ordering::Acquire) {
                break;
            }
            if sync_dirty_outbound_mmaps(&mut guard, &watcher_tx).is_err() {
                break;
            }
            let _ = watcher_cv.wait_timeout(guard, Duration::from_millis(2)).unwrap();
        }
    });

    // Direction A: Local `AF_UNIX` -> `AF_VSOCK`
    let u2v_tracked = Arc::clone(&tracked);
    let u2v_cv = Arc::clone(&tracked_cv);
    let u2v_tx = Arc::clone(&vsock_tx);
    let u2v_alive = Arc::clone(&alive);
    let u2v_next_id = Arc::clone(&next_vfd_id);
    let u2v_handle = thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        let ufd = unix_rx.as_raw_fd();
        loop {
            match recv_msg_with_fds(ufd, &mut buf) {
                Ok((0, fds)) if fds.is_empty() => break,
                Ok((n, fds)) => {
                    // Flush any in-place shared-memory edits (e.g. wl_shm pixels before wl_surface.commit!)
                    {
                        let mut guard = u2v_tracked.lock().unwrap();
                        if sync_dirty_outbound_mmaps(&mut guard, &u2v_tx).is_err() {
                            break;
                        }
                    }
                    let mut vfd_ids = Vec::new();
                    let mut ok = true;
                    for fd in fds {
                        match register_outbound_fd(fd, &u2v_next_id, &u2v_tracked, &u2v_tx) {
                            Ok(Some(id)) => {
                                vfd_ids.push(id);
                                u2v_cv.notify_all();
                            }
                            Ok(None) => {}
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        break;
                    }
                    let mut guard = u2v_tx.lock().unwrap();
                    if write_pkt_msg(&mut *guard, &buf[..n], &vfd_ids).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if let Ok(mut guard) = u2v_tx.lock() {
            let _ = guard.write_all(&[PKT_EOF]);
            let _ = guard.flush();
            guard.shutdown_both();
        }
        u2v_alive.store(false, Ordering::Release);
        u2v_cv.notify_all();
    });

    // Direction B: `AF_VSOCK` -> Local `AF_UNIX`
    let mut vsock_rx = vsock;
    let mut inbound_vfds: HashMap<u32, MaterializedInboundMemfd> = HashMap::new();
    let mut inbound_vfd_order: VecDeque<u32> = VecDeque::new();
    let ufd_tx = unix.as_raw_fd();

    loop {
        let mut tag = [0u8; 1];
        if vsock_rx.read_exact(&mut tag).is_err() {
            break;
        }
        match tag[0] {
            PKT_CREATE_VFD => {
                let mut hdr = [0u8; 4 + 8 + 4];
                if vsock_rx.read_exact(&mut hdr).is_err() {
                    break;
                }
                let vfd_id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let size = u64::from_le_bytes(hdr[4..12].try_into().unwrap()) as usize;
                let init_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                if size == 0 || size > 128 * 1024 * 1024 || init_len > size {
                    break;
                }
                let mut init = vec![0u8; init_len];
                if vsock_rx.read_exact(&mut init).is_err() {
                    break;
                }
                let cname = CString::new("andy-vsock-vfd").unwrap();
                let mfd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
                if mfd < 0 {
                    break;
                }
                let owned = unsafe { OwnedFd::from_raw_fd(mfd) };
                if unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) } != 0 {
                    break;
                }
                let mapped = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        size,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        owned.as_raw_fd(),
                        0,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    break;
                }
                let ptr = mapped as *mut u8;
                unsafe {
                    ptr::copy_nonoverlapping(init.as_ptr(), ptr, init_len);
                }
                fence(Ordering::Release);
                if !inbound_vfds.contains_key(&vfd_id) {
                    while inbound_vfds.len() >= MAX_TRACKED_VFDS {
                        if let Some(evict_id) = inbound_vfd_order.pop_front() {
                            inbound_vfds.remove(&evict_id);
                        } else {
                            break;
                        }
                    }
                    inbound_vfd_order.push_back(vfd_id);
                }
                inbound_vfds.insert(
                    vfd_id,
                    MaterializedInboundMemfd {
                        fd: owned,
                        ptr,
                        size,
                    },
                );
            }
            PKT_SYNC_VFD => {
                let mut hdr = [0u8; 4 + 8 + 4];
                if vsock_rx.read_exact(&mut hdr).is_err() {
                    break;
                }
                let vfd_id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let offset = u64::from_le_bytes(hdr[4..12].try_into().unwrap()) as usize;
                let data_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                if data_len > MAX_SYNC_VFD_LEN {
                    break;
                }
                let Some(entry) = inbound_vfds.get_mut(&vfd_id) else {
                    break;
                };
                if offset.checked_add(data_len).is_none_or(|end| end > entry.size) {
                    break;
                }
                let mut data = vec![0u8; data_len];
                if vsock_rx.read_exact(&mut data).is_err() {
                    break;
                }
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        entry.ptr.add(offset),
                        data_len,
                    );
                }
                fence(Ordering::Release);
            }
            PKT_MSG => {
                let mut hdr = [0u8; 4 + 1];
                if vsock_rx.read_exact(&mut hdr).is_err() {
                    break;
                }
                let payload_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
                let num_vfds = hdr[4] as usize;
                if payload_len > 16 * 1024 * 1024 || num_vfds > 8 {
                    break;
                }
                let mut raw_fds = Vec::with_capacity(num_vfds);
                let mut missing = false;
                for _ in 0..num_vfds {
                    let mut id_buf = [0u8; 4];
                    if vsock_rx.read_exact(&mut id_buf).is_err() {
                        missing = true;
                        break;
                    }
                    let id = u32::from_le_bytes(id_buf);
                    if let Some(entry) = inbound_vfds.get(&id) {
                        raw_fds.push(entry.fd.as_raw_fd());
                    } else {
                        missing = true;
                        break;
                    }
                }
                if missing {
                    break;
                }
                let mut payload = vec![0u8; payload_len];
                if vsock_rx.read_exact(&mut payload).is_err() {
                    break;
                }
                if send_all_with_fds(ufd_tx, &payload, &raw_fds).is_err() {
                    break;
                }
            }
            PKT_EOF | _ => break,
        }
    }

    alive.store(false, Ordering::Release);
    tracked_cv.notify_all();
    let _ = unix.shutdown(std::net::Shutdown::Both);
    let _ = u2v_handle.join();
    let _ = watcher_handle.join();
}

fn read_channel_handshake(stream: &mut RawStream) -> io::Result<String> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    let mut saw_newline = false;
    while line.len() < 128 {
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            saw_newline = true;
            break;
        }
        line.push(byte[0]);
    }
    if !saw_newline {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handshake exceeds 128 bytes without newline",
        ));
    }
    let text = String::from_utf8(line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 handshake"))?;
    let Some(chan) = text.strip_prefix("OPEN ") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected OPEN <channel>",
        ));
    };
    let chan = chan.trim();
    if chan.is_empty()
        || chan.contains('/')
        || chan.contains("..")
        || !chan
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "forbidden channel name",
        ));
    }
    Ok(chan.to_string())
}

/// Runs on the **Android Host**: accepts `AF_VSOCK` connections from the AVF/pKVM Guest VM
/// and connects each one to `<host_run_dir>/<channel>` (`/data/andy/run/{org.andy.Framework,wayland-0,camera.sock,...}`).
pub fn run_vsock_host_daemon(
    host_run_dir: PathBuf,
    transport: BridgeTransport,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let listener = RawListener::bind(&transport)?;
    while !stop.load(Ordering::Acquire) {
        let mut vsock = match listener.accept() {
            Ok(s) => s,
            Err(_) if stop.load(Ordering::Acquire) => break,
            Err(e) => return Err(e),
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let dir = host_run_dir.clone();
        thread::spawn(move || {
            let Ok(channel) = read_channel_handshake(&mut vsock) else {
                return;
            };
            let target = dir.join(&channel);
            let Ok(unix) = UnixStream::connect(&target) else {
                let _ = vsock.write_all(b"ERR\n");
                return;
            };
            if vsock.write_all(b"OK\n").is_err() {
                return;
            }
            run_tunnel_session(unix, vsock);
        });
    }
    Ok(())
}

/// Runs inside the **AVF / pKVM Guest VM**: exposes `/run/andy/{org.andy.Framework,org.andy.Supervisor,camera.sock,wayland-0,aaudio.sock}`
/// as real `AF_UNIX` sockets (with `SO_PEERCRED` UID check) and tunnels each accepted client
/// across `AF_VSOCK` (`VMADDR_CID_HOST:7300`) to the Android Host.
pub fn run_vsock_guest_daemon(
    guest_run_dir: PathBuf,
    channels: Vec<String>,
    transport: BridgeTransport,
    allowed_uids: HashSet<u32>,
    stop: Arc<AtomicBool>,
) -> io::Result<Vec<thread::JoinHandle<()>>> {
    fs::create_dir_all(&guest_run_dir)?;
    let mut handles = Vec::new();

    for channel in channels {
        let sock_path = guest_run_dir.join(&channel);
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o666));

        let tp = transport.clone();
        let uids = allowed_uids.clone();
        let stop_flag = Arc::clone(&stop);
        let chan_name = channel.clone();

        handles.push(thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let Ok((client, _)) = listener.accept() else {
                    break;
                };
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(uid) = peer_uid(&client) else {
                    continue;
                };
                if !uids.is_empty() && !uids.contains(&uid) {
                    let _ = client.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let tp_conn = tp.clone();
                let cname = chan_name.clone();
                thread::spawn(move || {
                    let Ok(mut vsock) = connect_transport(&tp_conn) else {
                        return;
                    };
                    if vsock
                        .write_all(format!("OPEN {cname}\n").as_bytes())
                        .is_err()
                    {
                        return;
                    }
                    let mut ack = [0u8; 3];
                    if vsock.read_exact(&mut ack).is_err() || &ack != b"OK\n" {
                        return;
                    }
                    run_tunnel_session(client, vsock);
                });
            }
            let _ = fs::remove_file(&sock_path);
        }));
    }

    Ok(handles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridges_varlink_wayland_shm_and_omca_camera_ring_with_scm_rights() {
        let root = PathBuf::from(format!("/tmp/andy-vsock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host_dir = root.join("host-run");
        let guest_dir = root.join("guest-run");
        fs::create_dir_all(&host_dir).unwrap();
        fs::create_dir_all(&guest_dir).unwrap();

        let mux_sock = root.join("vsock-mux.sock");
        let transport = BridgeTransport::UnixMux {
            socket_path: mux_sock.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));

        // 1. Mock host `org.andy.Framework` (Varlink), `camera.sock` (`OMCA` memfd ring) and
        //    `wayland-0` (`SCM_RIGHTS` keymap + `wl_shm`).
        let host_fw = UnixListener::bind(host_dir.join("org.andy.Framework")).unwrap();
        let host_cam = UnixListener::bind(host_dir.join("camera.sock")).unwrap();
        let host_wl = UnixListener::bind(host_dir.join("wayland-0")).unwrap();

        let fw_srv = thread::spawn(move || {
            let (mut s, _) = host_fw.accept().unwrap();
            let mut req = [0u8; 128];
            let n = s.read(&mut req).unwrap();
            assert_eq!(
                &req[..n],
                b"{\"method\":\"org.varlink.service.GetInfo\",\"parameters\":{}}\0"
            );
            s.write_all(b"{\"parameters\":{\"product\":\"andy-framework\"}}\0")
                .unwrap();
        });

        let cam_srv = thread::spawn(move || {
            let (mut s, _) = host_cam.accept().unwrap();
            let mut req = [0u8; 128];
            let n = s.read(&mut req).unwrap();
            assert!(std::str::from_utf8(&req[..n]).unwrap().contains("open_stream"));

            // Allocate real 8 KiB OMCA ring memfd on Host
            let cname = CString::new("host-omca").unwrap();
            let mfd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
            unsafe {
                libc::ftruncate(mfd, 8192);
            }
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    8192,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    mfd,
                    0,
                ) as *mut u8
            };
            unsafe {
                // Write OMCA magic at 0..4 and initial write_seq=0 at 32..40
                ptr::copy_nonoverlapping(OMCA_MAGIC_LE.to_le_bytes().as_ptr(), ptr, 4);
            }
            send_all_with_fds(
                s.as_raw_fd(),
                b"{\"status\":\"stream_ready\"}\n",
                &[mfd],
            )
            .unwrap();

            // Asynchronously push Frame #1 into page 1 (offset 4096) and bump write_seq=1 without extra socket writes!
            thread::sleep(Duration::from_millis(25));
            unsafe {
                ptr::write_bytes(ptr.add(4096), 0xA5, 256);
                fence(Ordering::Release);
                ptr::copy_nonoverlapping(1u64.to_le_bytes().as_ptr(), ptr.add(32), 8);
                fence(Ordering::Release);
            }
            // Keep stream open until guest finishes reading Frame #1
            let _ = s.read(&mut req);
            unsafe {
                libc::munmap(ptr.cast(), 8192);
                libc::close(mfd);
            }
        });

        let wl_srv = thread::spawn(move || {
            let (s, _) = host_wl.accept().unwrap();
            // Host sends XKB keymap memfd to Guest via SCM_RIGHTS
            let cname = CString::new("host-xkb").unwrap();
            let kfd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
            let keymap = b"xkb_keymap { xkb_keycodes { minimum = 8; }; };\0";
            unsafe {
                libc::ftruncate(kfd, keymap.len() as _);
                libc::pwrite(kfd, keymap.as_ptr().cast(), keymap.len(), 0);
            }
            send_all_with_fds(s.as_raw_fd(), b"WL_KEYMAP", &[kfd]).unwrap();
            unsafe {
                libc::close(kfd);
            }

            // Host receives Guest wl_shm pool memfd via SCM_RIGHTS, then a dirty-page update + WL_COMMIT!
            let mut buf = [0u8; 64];
            let (n1, fds1) = recv_msg_with_fds(s.as_raw_fd(), &mut buf).unwrap();
            assert_eq!(&buf[..n1], b"WL_CREATE_POOL");
            assert_eq!(fds1.len(), 1);
            let host_pool_fd = &fds1[0];

            let (n2, _) = recv_msg_with_fds(s.as_raw_fd(), &mut buf).unwrap();
            assert_eq!(&buf[..n2], b"WL_COMMIT");
            let mut pixel = [0u8; 4];
            unsafe {
                libc::pread(host_pool_fd.as_raw_fd(), pixel.as_mut_ptr().cast(), 4, 128);
            }
            assert_eq!(u32::from_le_bytes(pixel), 0xDEAD_BEEF);
            send_all_with_fds(s.as_raw_fd(), b"WL_FRAME_DONE", &[]).unwrap();
        });

        // 2. Start Host & Guest vsock bridge daemons
        let stop_host = Arc::clone(&stop);
        let tp_host = transport.clone();
        let h_dir = host_dir.clone();
        let host_bridge = thread::spawn(move || {
            let _ = run_vsock_host_daemon(h_dir, tp_host, stop_host);
        });
        for _ in 0..50 {
            if mux_sock.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let my_uid = unsafe { libc::geteuid() as u32 };
        let guest_handles = run_vsock_guest_daemon(
            guest_dir.clone(),
            vec!["org.andy.Framework".into(), "camera.sock".into(), "wayland-0".into()],
            transport.clone(),
            HashSet::from([my_uid]),
            Arc::clone(&stop),
        )
        .unwrap();

        // 3a. Varlink call through the guest `org.andy.Framework` socket.
        {
            let mut gs = UnixStream::connect(guest_dir.join("org.andy.Framework")).unwrap();
            gs.write_all(b"{\"method\":\"org.varlink.service.GetInfo\",\"parameters\":{}}\0")
                .unwrap();
            let mut rep = [0u8; 128];
            let n = gs.read(&mut rep).unwrap();
            assert!(rep[..n].ends_with(b"\0"));
            assert!(std::str::from_utf8(&rep[..n]).unwrap().contains("\"product\""));
        }

        // 3b. Verify Guest `camera.sock` live OMCA `SCM_RIGHTS` memfd ring sync!
        {
            let mut gs = UnixStream::connect(guest_dir.join("camera.sock")).unwrap();
            gs.write_all(b"{\"method\":\"open_stream\"}\n").unwrap();
            let mut rep = [0u8; 128];
            let (n, fds) = recv_msg_with_fds(gs.as_raw_fd(), &mut rep).unwrap();
            assert!(std::str::from_utf8(&rep[..n]).unwrap().contains("stream_ready"));
            assert_eq!(fds.len(), 1);
            let ring_fd = &fds[0];
            let gptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    8192,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    ring_fd.as_raw_fd(),
                    0,
                ) as *const u8
            };
            let mut saw_frame = false;
            for _ in 0..100 {
                fence(Ordering::Acquire);
                let seq = unsafe {
                    let mut b = [0u8; 8];
                    ptr::copy_nonoverlapping(gptr.add(32), b.as_mut_ptr(), 8);
                    u64::from_le_bytes(b)
                };
                if seq == 1 {
                    let sample = unsafe { std::slice::from_raw_parts(gptr.add(4096), 256) };
                    assert!(sample.iter().all(|&v| v == 0xA5));
                    saw_frame = true;
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            unsafe {
                libc::munmap(gptr as *mut libc::c_void, 8192);
            }
            assert!(saw_frame, "guest OMCA memfd must receive live Frame #1 over vsock");
        }

        // 3c. Verify Guest `wayland-0` bidirectional `SCM_RIGHTS` (`keymap` + `wl_shm` dirty-page commit)!
        {
            let gs = UnixStream::connect(guest_dir.join("wayland-0")).unwrap();
            let mut buf = [0u8; 64];
            let (n, fds) = recv_msg_with_fds(gs.as_raw_fd(), &mut buf).unwrap();
            assert_eq!(&buf[..n], b"WL_KEYMAP");
            assert_eq!(fds.len(), 1);
            let mut ktxt = [0u8; 24];
            unsafe {
                libc::pread(fds[0].as_raw_fd(), ktxt.as_mut_ptr().cast(), 24, 0);
            }
            assert!(std::str::from_utf8(&ktxt).unwrap().starts_with("xkb_keymap"));

            // Create guest wl_shm pool memfd (initially zeroed), send WL_CREATE_POOL, then draw 0xDEADBEEF and send WL_COMMIT!
            let cname = CString::new("guest-wl-shm").unwrap();
            let pfd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
            unsafe {
                libc::ftruncate(pfd, 4096);
            }
            let pmap = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    pfd,
                    0,
                ) as *mut u8
            };
            send_all_with_fds(gs.as_raw_fd(), b"WL_CREATE_POOL", &[pfd]).unwrap();
            thread::sleep(Duration::from_millis(15));
            unsafe {
                ptr::copy_nonoverlapping(0xDEAD_BEEFu32.to_le_bytes().as_ptr(), pmap.add(128), 4);
            }
            send_all_with_fds(gs.as_raw_fd(), b"WL_COMMIT", &[]).unwrap();

            let (n3, _) = recv_msg_with_fds(gs.as_raw_fd(), &mut buf).unwrap();
            assert_eq!(&buf[..n3], b"WL_FRAME_DONE");
            unsafe {
                libc::munmap(pmap.cast(), 4096);
                libc::close(pfd);
            }
        }

        fw_srv.join().unwrap();
        cam_srv.join().unwrap();
        wl_srv.join().unwrap();

        stop.store(true, Ordering::Release);
        let _ = connect_transport(&transport);
        for ch in ["org.andy.Framework", "camera.sock", "wayland-0"] {
            let _ = UnixStream::connect(guest_dir.join(ch));
        }
        host_bridge.join().unwrap();
        for h in guest_handles {
            h.join().unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }
}
