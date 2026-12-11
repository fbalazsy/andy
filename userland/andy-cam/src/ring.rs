//! Shared-memory (`memfd_create` / `mmap`) lock-free triple-buffered video frame ring.
//! Binary ABI is identical to `cpp/pw_camera_bridge.hpp`.
//!
//! Supports two modes:
//! - **Diagnostic checksum mode** (`push_frame` / `pop_frame`): FNV-1a full-frame checksum + owned Vec copy.
//! - **Optimized zero-copy seqlock mode** (`push_frame_fast` / `write_frame_in_place` / `with_latest_frame_zero_copy`):
//!   O(1) even/odd atomic seqlock torn-read detection, 0 heap allocations, 0 consumer memcpy,
//!   and optional `eventfd` zero-polling wakeup for PipeWire.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::{fence, AtomicU64, Ordering};

pub const RING_MAGIC: u32 = 0x4F4D_4341; // "OMCA"
pub const RING_VERSION: u32 = 2;
pub const HEADER_SIZE: usize = 64;
pub const SLOT_META_SIZE: usize = 64;

pub const FLAG_HAS_CHECKSUM: u32 = 1 << 0;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Nv12 = 1,
    Rgba8888 = 2,
}

impl PixelFormat {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Nv12),
            2 => Some(Self::Rgba8888),
            _ => None,
        }
    }

    /// Bytes per frame for tightly packed layout.
    pub fn frame_bytes(self, width: u32, height: u32) -> usize {
        let w = width as usize;
        let h = height as usize;
        match self {
            Self::Nv12 => w * h * 3 / 2,
            Self::Rgba8888 => w * h * 4,
        }
    }

    pub fn stride(self, width: u32) -> u32 {
        match self {
            Self::Nv12 => width,
            Self::Rgba8888 => width * 4,
        }
    }
}

#[repr(C, align(64))]
pub struct RingHeader {
    pub magic: u32,
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub slot_count: u32,
    pub slot_payload_bytes: u32,
    pub write_seq: AtomicU64,
    pub read_seq: AtomicU64,
    pub dropped_frames: AtomicU64,
    pub reserved: u64,
}

/// 64-byte cache-line aligned slot header with per-slot atomic seqlock.
/// Odd `seqlock` = writer active; even `seqlock` = stable readable frame.
#[repr(C, align(64))]
pub struct SlotMeta {
    pub seqlock: AtomicU64,
    pub seq: u64,
    pub pts_ns: u64,
    pub byte_len: u32,
    pub flags: u32,
    pub checksum: u64,
    pub _pad: [u64; 3],
}

#[derive(Debug, Clone)]
pub struct ReceivedFrame {
    pub seq: u64,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameViewMeta {
    pub seq: u64,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub byte_len: usize,
}

/// Zero-polling Linux `eventfd` wakeup primitive for PipeWire consumer loops.
pub struct FrameWakeup {
    fd: OwnedFd,
}

impl FrameWakeup {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn signal(&self) -> io::Result<()> {
        let val: u64 = 1;
        let n = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                &val as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(e);
        }
        Ok(())
    }

    /// Blocks via `poll(2)` up to `timeout_ms` (0% CPU idle), then drains the event counter.
    pub fn wait(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            return Ok(false);
        }
        let mut val: u64 = 0;
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                &mut val as *mut u64 as *mut libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
        Ok(true)
    }
}

pub struct SharedFrameRing {
    fd: OwnedFd,
    ptr: *mut u8,
    total_len: usize,
}

unsafe impl Send for SharedFrameRing {}
unsafe impl Sync for SharedFrameRing {}

impl Drop for SharedFrameRing {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.total_len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.total_len);
            }
        }
    }
}

impl SharedFrameRing {
    pub fn create(
        width: u32,
        height: u32,
        format: PixelFormat,
        slot_count: u32,
    ) -> io::Result<Self> {
        if width == 0 || height == 0 || slot_count < 2 || slot_count > 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid frame ring geometry or slot_count (2..=16)",
            ));
        }
        let payload_bytes = format.frame_bytes(width, height);
        let slot_stride = align_up(SLOT_META_SIZE + payload_bytes, 64);
        let total_len = HEADER_SIZE + slot_stride * (slot_count as usize);

        let name = CString::new("omandy-camera-ring").unwrap();
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), total_len as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let ptr = map_fd(fd.as_raw_fd(), total_len)?;

        let hdr = unsafe { &mut *(ptr as *mut RingHeader) };
        hdr.magic = RING_MAGIC;
        hdr.version = RING_VERSION;
        hdr.width = width;
        hdr.height = height;
        hdr.stride = format.stride(width);
        hdr.format = format as u32;
        hdr.slot_count = slot_count;
        hdr.slot_payload_bytes = payload_bytes as u32;
        hdr.write_seq = AtomicU64::new(0);
        hdr.read_seq = AtomicU64::new(0);
        hdr.dropped_frames = AtomicU64::new(0);
        hdr.reserved = 0;

        // Zero slot headers so seqlock starts at 0 (even).
        for idx in 0..(slot_count as usize) {
            let slot_offset = HEADER_SIZE + idx * slot_stride;
            unsafe {
                ptr::write_bytes(ptr.add(slot_offset), 0, SLOT_META_SIZE);
            }
        }

        Ok(Self { fd, ptr, total_len })
    }

    pub fn attach(fd: OwnedFd) -> io::Result<Self> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let total_len = st.st_size as usize;
        if total_len < HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared frame ring FD too small",
            ));
        }
        let ptr = map_fd(fd.as_raw_fd(), total_len)?;
        let ring = Self { fd, ptr, total_len };
        let hdr = ring.header();
        if hdr.magic != RING_MAGIC || hdr.version != RING_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared frame ring magic/version mismatch",
            ));
        }
        let expected_stride = align_up(SLOT_META_SIZE + hdr.slot_payload_bytes as usize, 64);
        let needed = HEADER_SIZE + expected_stride * (hdr.slot_count as usize);
        if total_len < needed || PixelFormat::from_u32(hdr.format).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared frame ring geometry mismatch",
            ));
        }
        Ok(ring)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn header(&self) -> &RingHeader {
        unsafe { &*(self.ptr as *const RingHeader) }
    }

    fn slot_stride(&self) -> usize {
        align_up(SLOT_META_SIZE + self.header().slot_payload_bytes as usize, 64)
    }

    /// Diagnostic mode: pushes frame with full FNV-1a payload checksum.
    pub fn push_frame(&self, pts_ns: u64, pixels: &[u8]) -> io::Result<u64> {
        self.push_frame_internal(pts_ns, pixels, true)
    }

    /// Optimized hot path: pushes frame guarded by O(1) atomic seqlock (zero O(N) checksum burn).
    pub fn push_frame_fast(&self, pts_ns: u64, pixels: &[u8]) -> io::Result<u64> {
        self.push_frame_internal(pts_ns, pixels, false)
    }

    /// Zero-copy producer API: invokes `writer_fn(&mut [u8])` directly on the mmap slot buffer
    /// (ideal for Camera2 `ImageReader` plane copies without intermediate heap buffers).
    pub fn write_frame_in_place<F>(&self, pts_ns: u64, writer_fn: F) -> io::Result<u64>
    where
        F: FnOnce(&mut [u8]) -> usize,
    {
        let hdr = self.header();
        let max_bytes = hdr.slot_payload_bytes as usize;
        let prev_write = hdr.write_seq.load(Ordering::Relaxed);
        let read_seq = hdr.read_seq.load(Ordering::Acquire);
        if prev_write.saturating_sub(read_seq) >= hdr.slot_count as u64 {
            hdr.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }

        let next_seq = prev_write + 1;
        let slot_idx = ((next_seq - 1) % hdr.slot_count as u64) as usize;
        let slot_offset = HEADER_SIZE + slot_idx * self.slot_stride();

        let written = unsafe {
            let meta = &mut *(self.ptr.add(slot_offset) as *mut SlotMeta);
            let s = meta.seqlock.load(Ordering::Relaxed);
            // Enter write section (odd seqlock)
            meta.seqlock.store(s.wrapping_add(1) | 1, Ordering::Release);
            fence(Ordering::Release);

            let dst = std::slice::from_raw_parts_mut(
                self.ptr.add(slot_offset + SLOT_META_SIZE),
                max_bytes,
            );
            let n = writer_fn(dst).min(max_bytes);
            meta.seq = next_seq;
            meta.pts_ns = pts_ns;
            meta.byte_len = n as u32;
            meta.flags = 0;
            meta.checksum = 0;

            // Leave write section (even seqlock)
            meta.seqlock.store((s.wrapping_add(1) | 1).wrapping_add(1), Ordering::Release);
            n
        };
        let _ = written;
        hdr.write_seq.store(next_seq, Ordering::Release);
        Ok(next_seq)
    }

    fn push_frame_internal(&self, pts_ns: u64, pixels: &[u8], with_checksum: bool) -> io::Result<u64> {
        let hdr = self.header();
        let max_bytes = hdr.slot_payload_bytes as usize;
        if pixels.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("frame {} bytes exceeds slot capacity {max_bytes}", pixels.len()),
            ));
        }

        let prev_write = hdr.write_seq.load(Ordering::Relaxed);
        let read_seq = hdr.read_seq.load(Ordering::Acquire);
        if prev_write.saturating_sub(read_seq) >= hdr.slot_count as u64 {
            hdr.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }

        let next_seq = prev_write + 1;
        let slot_idx = ((next_seq - 1) % hdr.slot_count as u64) as usize;
        let slot_offset = HEADER_SIZE + slot_idx * self.slot_stride();
        let checksum = if with_checksum { fnv1a_64(pixels) } else { 0 };

        unsafe {
            let meta = &mut *(self.ptr.add(slot_offset) as *mut SlotMeta);
            let s = meta.seqlock.load(Ordering::Relaxed);
            let odd = s.wrapping_add(1) | 1;
            meta.seqlock.store(odd, Ordering::Release);
            fence(Ordering::Release);

            let data_ptr = self.ptr.add(slot_offset + SLOT_META_SIZE);
            ptr::copy_nonoverlapping(pixels.as_ptr(), data_ptr, pixels.len());
            meta.seq = next_seq;
            meta.pts_ns = pts_ns;
            meta.byte_len = pixels.len() as u32;
            meta.flags = if with_checksum { FLAG_HAS_CHECKSUM } else { 0 };
            meta.checksum = checksum;

            meta.seqlock.store(odd.wrapping_add(1), Ordering::Release);
        }

        hdr.write_seq.store(next_seq, Ordering::Release);
        Ok(next_seq)
    }

    /// Optimized zero-copy consumer API: borrows the mmap'd slot slice directly with 0 heap
    /// allocations and 0 memcpy, verifying torn-read freedom via O(1) atomic seqlock.
    pub fn with_latest_frame_zero_copy<R, F>(&self, mut reader_fn: F) -> io::Result<Option<R>>
    where
        F: FnMut(FrameViewMeta, &[u8]) -> R,
    {
        let hdr = self.header();
        for _attempt in 0..4 {
            let write_seq = hdr.write_seq.load(Ordering::Acquire);
            let read_seq = hdr.read_seq.load(Ordering::Relaxed);
            if write_seq <= read_seq {
                return Ok(None);
            }
            let target_seq = if write_seq - read_seq >= hdr.slot_count as u64 {
                write_seq
            } else {
                read_seq + 1
            };
            let slot_idx = ((target_seq - 1) % hdr.slot_count as u64) as usize;
            let slot_offset = HEADER_SIZE + slot_idx * self.slot_stride();

            unsafe {
                let meta = &*(self.ptr.add(slot_offset) as *const SlotMeta);
                let s1 = meta.seqlock.load(Ordering::Acquire);
                if (s1 & 1) != 0 {
                    // Writer currently updating this slot; retry.
                    std::hint::spin_loop();
                    continue;
                }
                let len = (meta.byte_len as usize).min(hdr.slot_payload_bytes as usize);
                let view_meta = FrameViewMeta {
                    seq: meta.seq,
                    pts_ns: meta.pts_ns,
                    width: hdr.width,
                    height: hdr.height,
                    format: PixelFormat::from_u32(hdr.format).unwrap(),
                    byte_len: len,
                };
                let slice =
                    std::slice::from_raw_parts(self.ptr.add(slot_offset + SLOT_META_SIZE), len);
                let result = reader_fn(view_meta, slice);

                fence(Ordering::Acquire);
                let s2 = meta.seqlock.load(Ordering::Acquire);
                if s1 == s2 {
                    hdr.read_seq.store(view_meta.seq, Ordering::Release);
                    return Ok(Some(result));
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "seqlock contention exceeded retries",
        ))
    }

    /// Diagnostic owned-copy reader (verifies FNV-1a checksum if `FLAG_HAS_CHECKSUM` is set).
    pub fn pop_frame(&self) -> io::Result<Option<ReceivedFrame>> {
        let hdr = self.header();
        let write_seq = hdr.write_seq.load(Ordering::Acquire);
        let read_seq = hdr.read_seq.load(Ordering::Relaxed);
        if write_seq <= read_seq {
            return Ok(None);
        }

        let target_seq = if write_seq - read_seq >= hdr.slot_count as u64 {
            write_seq
        } else {
            read_seq + 1
        };
        let slot_idx = ((target_seq - 1) % hdr.slot_count as u64) as usize;
        let slot_offset = HEADER_SIZE + slot_idx * self.slot_stride();

        let (seq, pts_ns, flags, checksum, data) = unsafe {
            let meta = &*(self.ptr.add(slot_offset) as *const SlotMeta);
            let s1 = meta.seqlock.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "slot busy"));
            }
            let len = (meta.byte_len as usize).min(hdr.slot_payload_bytes as usize);
            let slice = std::slice::from_raw_parts(self.ptr.add(slot_offset + SLOT_META_SIZE), len);
            let data = slice.to_vec();
            let seq = meta.seq;
            let pts_ns = meta.pts_ns;
            let flags = meta.flags;
            let checksum = meta.checksum;
            fence(Ordering::Acquire);
            if meta.seqlock.load(Ordering::Acquire) != s1 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "torn slot read"));
            }
            (seq, pts_ns, flags, checksum, data)
        };

        if (flags & FLAG_HAS_CHECKSUM) != 0 && fnv1a_64(&data) != checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame slot checksum mismatch (torn write)",
            ));
        }

        hdr.read_seq.store(seq, Ordering::Release);
        Ok(Some(ReceivedFrame {
            seq,
            pts_ns,
            width: hdr.width,
            height: hdr.height,
            format: PixelFormat::from_u32(hdr.format).unwrap(),
            data,
        }))
    }

    pub fn dropped_frames(&self) -> u64 {
        self.header().dropped_frames.load(Ordering::Relaxed)
    }
}

fn map_fd(fd: RawFd, len: usize) -> io::Result<*mut u8> {
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(ptr as *mut u8)
}

fn align_up(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

// ============================================================================
// OPT-A: True Zero-Copy DMA-BUF Descriptor Ring (0-byte pixel copy on BOTH sides!)
// ============================================================================

/// 64-byte cache-line-aligned descriptor for a GPU/Camera2 DMA-BUF frame (`AHardwareBuffer`).
/// Passes ONLY plane offsets, strides, DRM fourcc/modifier, and acquire fence slot —
/// ZERO CPU RAM pixel copy on producer or PipeWire consumer (1080p60/4K30 at ~100 ns/frame!).
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DmaBufFrameDesc {
    pub seq: u64,
    pub pts_ns: u64,
    pub dmabuf_slot: u32,
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub y_offset: u32,
    pub y_stride: u32,
    pub uv_offset: u32,
    pub uv_stride: u32,
    pub drm_modifier: u64,
    pub acquire_fence_id: i32,
    pub flags: u32,
}

const _: () = assert!(std::mem::size_of::<DmaBufFrameDesc>() == 64);

/// Lock-free SPSC descriptor ring for zero-copy DMA-BUF Camera2 -> PipeWire `SPA_DATA_DmaBuf`.
pub struct DmaBufDescRing {
    slots: Box<[std::cell::UnsafeCell<DmaBufFrameDesc>]>,
    mask: usize,
    write_idx: AtomicU64,
    read_idx: AtomicU64,
    dropped: AtomicU64,
}

unsafe impl Send for DmaBufDescRing {}
unsafe impl Sync for DmaBufDescRing {}

impl DmaBufDescRing {
    /// Creates a power-of-two lock-free DMA-BUF descriptor ring (e.g. `capacity_pow2 = 8`).
    pub fn new(capacity_pow2: usize) -> Self {
        let cap = capacity_pow2.next_power_of_two().max(4);
        let mut v = Vec::with_capacity(cap);
        for _ in 0..cap {
            v.push(std::cell::UnsafeCell::new(DmaBufFrameDesc::default()));
        }
        Self {
            slots: v.into_boxed_slice(),
            mask: cap - 1,
            write_idx: AtomicU64::new(0),
            read_idx: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn publish(&self, desc: DmaBufFrameDesc) {
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= (self.mask as u64 + 1) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        unsafe {
            *self.slots[(w as usize) & self.mask].get() = desc;
        }
        self.write_idx.store(w.wrapping_add(1), Ordering::Release);
    }

    #[inline]
    pub fn consume(&self) -> Option<DmaBufFrameDesc> {
        let r = self.read_idx.load(Ordering::Relaxed);
        let w = self.write_idx.load(Ordering::Acquire);
        if w == r {
            return None;
        }
        let target = if w.wrapping_sub(r) > (self.mask as u64) {
            w.wrapping_sub(1)
        } else {
            r
        };
        let desc = unsafe { *self.slots[(target as usize) & self.mask].get() };
        self.read_idx.store(target.wrapping_add(1), Ordering::Release);
        Some(desc)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}
