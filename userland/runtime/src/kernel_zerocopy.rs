//! Kernel-to-kernel zero-copy IPC & storage primitives:
//! 1. **Immutable Sealed `memfd` (`MFD_ALLOW_SEALING` + `F_ADD_SEALS`)**: passes MB-scale images,
//!    PDFs, and XKB keymaps across processes with 0 copies AND kernel-enforced immutability (no SIGBUS).
//! 2. **In-kernel `copy_file_range(2)`**: copies files directly inside the kernel/filesystem
//!    (automatic reflink on CoW FS, 0 userspace read/write bounces).

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

pub const REQUIRED_IMMUTABLE_SEALS: libc::c_int =
    libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;

/// Creates an anonymous `memfd`, writes `data`, and locks it permanently with kernel seals
/// (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`) for zero-copy safe IPC handoff.
pub fn create_sealed_memfd(name: &str, data: &[u8]) -> io::Result<OwnedFd> {
    let cname = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in memfd name"))?;
    let raw_fd = unsafe {
        libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    {
        let mut f = unsafe { File::from_raw_fd(libc::dup(fd.as_raw_fd())) };
        f.write_all(data)?;
        f.seek(SeekFrom::Start(0))?;
    }
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, REQUIRED_IMMUTABLE_SEALS) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Verifies via `fcntl(F_GET_SEALS)` that an incoming `memfd` cannot be shrunk, grown, or mutated.
pub fn verify_memfd_immutable(fd: RawFd) -> io::Result<bool> {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((seals & REQUIRED_IMMUTABLE_SEALS) == REQUIRED_IMMUTABLE_SEALS)
}

/// Copies a file completely inside the kernel using Linux `copy_file_range(2)` (0 userspace copies),
/// falling back transparently to `std::io::copy` only if the kernel returns `EXDEV`/`ENOSYS`.
pub fn copy_file_zero_copy(src_path: &Path, dst_path: &Path) -> io::Result<u64> {
    let mut src = File::open(src_path)?;
    let mut dst = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst_path)?;
    let total = src.metadata()?.len();
    let mut copied: u64 = 0;

    while copied < total {
        let want = ((total - copied) as usize).min(64 * 1024 * 1024);
        let n = unsafe {
            libc::copy_file_range(
                src.as_raw_fd(),
                std::ptr::null_mut(),
                dst.as_raw_fd(),
                std::ptr::null_mut(),
                want,
                0,
            )
        };
        if n > 0 {
            copied += n as u64;
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) {
                src.seek(SeekFrom::Start(copied))?;
                dst.seek(SeekFrom::Start(copied))?;
                let rest = io::copy(&mut src, &mut dst)?;
                return Ok(copied + rest);
            }
            return Err(err);
        }
    }
    Ok(copied)
}
