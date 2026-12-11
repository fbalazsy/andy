//! Real Linux 5.10+ filesystem optimization layer:
//! 1. **F2FS In-Kernel Transparent Compression** (`F2FS_IOC_SET_COMPRESS_OPTION` + `FS_COMPR_FL`,
//!    exact UAPI verified against `refphone` 5.10.246 `include/uapi/linux/f2fs.h`) — LZ4 for hot
//!    executables/libs/Mesa cache, ZSTD for cold `/usr/share`, skipping incompressible media!
//! 2. **Parallel Cold-Start Readahead (`posix_fadvise(POSIX_FADV_WILLNEED)`)** — saturates UFS 3.1
//!    / NVMe queue depth across ARM64 cores to cut compositor & browser cold-start latency.
//! 3. **EROFS + OverlayFS Immutable Base Planner** (`CONFIG_EROFS_FS_PCPU_KTHREAD_HIPRI=y`).

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

// Verified exact Linux 5.10 UAPI constants (`include/uapi/linux/f2fs.h` & `linux/fs.h`):
pub const FS_COMPR_FL: u32 = 0x0000_0004;
pub const F2FS_SUPER_MAGIC: i64 = 0xF2F5_2010;
pub const EROFS_SUPER_MAGIC: i64 = 0xE0F5_E1E2;

/// `_IOR('f', 1, long)` / `_IOW('f', 2, long)` on Linux aarch64/x86_64.
pub const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
pub const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;

/// `_IOW(0xf5, 22, struct f2fs_comp_option)` (sizeof = 2) -> `(1 << 30) | (2 << 16) | (0xf5 << 8) | 22`.
pub const F2FS_IOC_SET_COMPRESS_OPTION: libc::c_ulong = 0x4002_F516;
/// `_IO(0xf5, 24)` -> `(0xf5 << 8) | 24`.
pub const F2FS_IOC_COMPRESS_FILE: libc::c_ulong = 0x0000_F518;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum F2fsCompressAlgo {
    Lzo = 0,
    Lz4 = 1,
    Zstd = 2,
}

/// Exact Linux 5.10+ UAPI `struct f2fs_comp_option` (2 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct F2fsCompOption {
    pub algorithm: u8,
    pub log_cluster_size: u8, // 2 => 4 pages = 16 KiB cluster
}

const _: () = assert!(mem::size_of::<F2fsCompOption>() == 2);

/// Extensions already compressed — never waste kernel CPU trying to re-compress them.
const INCOMPRESSIBLE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "avif", "heic", "mp4", "mkv", "webm", "opus", "ogg", "mp3",
    "flac", "zip", "gz", "xz", "zst", "bz2", "lz4", "apk", "jar", "woff2", "pdf",
];

pub fn should_compress_f2fs_path(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if INCOMPRESSIBLE_EXTS.contains(&lower.as_str()) {
            return false;
        }
    }
    true
}

/// Chooses the optimal F2FS kernel compression algorithm by directory role:
/// - Hot executables / `.so` / Mesa shader cache -> **LZ4** (multi-GB/s decode, minimal CPU)
/// - Cold docs / headers / share data -> **ZSTD** (maximum UFS 3.1 space savings)
pub fn recommended_f2fs_option(rel_path: &Path) -> Option<F2fsCompOption> {
    if !should_compress_f2fs_path(rel_path) {
        return None;
    }
    let s = rel_path.to_string_lossy();
    if s.starts_with("usr/share/") || s.starts_with("usr/include/") {
        Some(F2fsCompOption {
            algorithm: F2fsCompressAlgo::Zstd as u8,
            log_cluster_size: 2, // 16 KiB cluster
        })
    } else if s.starts_with("usr/bin/")
        || s.starts_with("usr/lib/")
        || s.starts_with("var/cache/mesa_shader_cache/")
    {
        Some(F2fsCompOption {
            algorithm: F2fsCompressAlgo::Lz4 as u8,
            log_cluster_size: 2,
        })
    } else {
        None
    }
}

/// Applies `FS_COMPR_FL` + `F2FS_IOC_SET_COMPRESS_OPTION` to an F2FS directory or file.
/// Returns `Ok(false)` cleanly (instead of crashing) when run on non-F2FS host filesystems
/// (`ENOTTY` / `EOPNOTSUPP`).
pub fn try_enable_f2fs_compression(path: &Path, opt: F2fsCompOption) -> io::Result<bool> {
    let f = OpenOptions::new().read(true).open(path)?;
    let fd = f.as_raw_fd();
    let mut flags: libc::c_long = 0;
    if unsafe { libc::ioctl(fd, FS_IOC_GETFLAGS as _, &mut flags) } != 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.raw_os_error(),
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL)
        ) {
            return Ok(false);
        }
        return Err(e);
    }
    flags |= FS_COMPR_FL as libc::c_long;
    if unsafe { libc::ioctl(fd, FS_IOC_SETFLAGS as _, &flags) } != 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.raw_os_error(),
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL | libc::EPERM)
        ) {
            return Ok(false);
        }
        return Err(e);
    }
    if unsafe { libc::ioctl(fd, F2FS_IOC_SET_COMPRESS_OPTION as _, &opt) } != 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.raw_os_error(),
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL)
        ) {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefetchReport {
    pub files_prefetched: usize,
    pub total_bytes_advised: u64,
}

/// Issues parallel `posix_fadvise(fd, 0, len, POSIX_FADV_WILLNEED)` across `paths` using `rayon`,
/// saturating UFS 3.1 / NVMe multi-queue command queues during parallel boot.
pub fn prefetch_cold_start_files(paths: &[PathBuf]) -> PrefetchReport {
    let results: Vec<u64> = paths
        .par_iter()
        .filter_map(|p| {
            let f = File::open(p).ok()?;
            let len = f.metadata().ok()?.len();
            if len == 0 {
                return None;
            }
            let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, len as libc::off_t, libc::POSIX_FADV_WILLNEED) };
            if rc == 0 {
                Some(len)
            } else {
                None
            }
        })
        .collect();

    PrefetchReport {
        files_prefetched: results.len(),
        total_bytes_advised: results.iter().sum(),
    }
}

/// Returns the kernel `statfs.f_type` magic number for `path`.
pub fn filesystem_magic(path: &Path) -> io::Result<i64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut st: libc::statfs = unsafe { mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.f_type as i64)
}

/// Generates an EROFS (`CONFIG_EROFS_FS_PCPU_KTHREAD_HIPRI=y`) + OverlayFS immutable base rootfs
/// mount specification for instant atomic reset and parallel per-CPU kernel decompression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErofsOverlayPlan {
    pub erofs_image: PathBuf,
    pub lower_mount: PathBuf,
    pub upper_dir: PathBuf,
    pub work_dir: PathBuf,
    pub merged_root: PathBuf,
    pub erofs_mount_opts: String,
    pub overlay_mount_opts: String,
}

pub fn build_erofs_overlay_plan(base_dir: &Path) -> io::Result<ErofsOverlayPlan> {
    let lower = base_dir.join("lower");
    let upper = base_dir.join("upper");
    let work = base_dir.join("work");
    let merged = base_dir.join("merged");
    fs::create_dir_all(&lower)?;
    fs::create_dir_all(&upper)?;
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&merged)?;
    Ok(ErofsOverlayPlan {
        erofs_image: base_dir.join("arch-base.erofs"),
        overlay_mount_opts: format!(
            "lowerdir={},upperdir={},workdir={},redirect_dir=on,metacopy=on",
            lower.display(),
            upper.display(),
            work.display()
        ),
        erofs_mount_opts: "ro,cache_strategy=readaround".into(),
        lower_mount: lower,
        upper_dir: upper,
        work_dir: work,
        merged_root: merged,
    })
}
