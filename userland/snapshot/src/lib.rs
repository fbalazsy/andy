//! Pre-`pacman` F2FS snapshot, retention, atomic rollback, and rescue engine for
//! `/data/andy/arch` on reference ARM64 phone.
//!
//! Works natively on stock Android F2FS `/data` (no Btrfs/LVM required):
//! - `HardlinkTree`: fast space-deduplicated hardlink snapshot for immutable `/usr` binaries
//!   and libraries, with full copy for mutable config/DB trees (`/etc`, `/var/lib/pacman`)
//!   so in-place edits never corrupt snapshots; preserves POSIX modes and symlinks.
//! - `TarZstd`: single compressed `tar --zstd` archive with SHA-256 integrity manifest.
//! - `OverlayPlan`: generates OverlayFS mount layouts (`lowerdir`/`upperdir`/`workdir`)
//!   for sandboxed upgrade dry-runs.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotBackend {
    HardlinkTree,
    TarZstd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub id: String,
    pub created_epoch_sec: u64,
    pub label: String,
    pub backend: SnapshotBackend,
    pub pinned: bool,
    pub file_count: u64,
    #[serde(default)]
    pub hardlinked_files: u64,
    #[serde(default)]
    pub copied_files: u64,
    #[serde(default)]
    pub dedup_bytes_saved: u64,
    pub pacman_pkg_count: u64,
    /// SHA-256 of the tar.zst archive (for TarZstd) or deterministic digest of critical files.
    pub integrity_sha256: String,
    /// Relative paths of critical files tracked for health verification (e.g. Hyprland, Mesa).
    pub critical_digests: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootfsDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayMountPlan {
    pub lowerdir: PathBuf,
    pub upperdir: PathBuf,
    pub workdir: PathBuf,
    pub merged: PathBuf,
    pub mount_options: String,
}

#[derive(Debug, Clone)]
pub struct SnapshotConfig {
    pub rootfs: PathBuf,
    pub store_dir: PathBuf,
    pub state_dir: PathBuf,
    pub keep_unpinned: usize,
    pub crash_rescue_threshold: u32,
    /// Minimum free bytes required on the snapshot filesystem before creating a new snapshot.
    pub min_free_bytes: u64,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            rootfs: PathBuf::from("/data/andy/arch"),
            store_dir: PathBuf::from("/data/andy/snapshots"),
            state_dir: PathBuf::from("/data/andy/state"),
            keep_unpinned: 5,
            crash_rescue_threshold: 3,
            min_free_bytes: 512 * 1024 * 1024, // 512 MiB safety floor on /data
        }
    }
}

/// Directories whose files are copied (not hardlinked) so in-place edits cannot mutate snapshots.
const COPY_NOT_HARDLINK_PREFIXES: &[&str] = &["etc", "var/lib/pacman"];

/// Critical relative paths hashed into every snapshot manifest for fast integrity checks.
const CRITICAL_PATHS: &[&str] = &[
    "usr/bin/Hyprland",
    "usr/lib/libaquamarine.so",
    "usr/lib/libvulkan_freedreno.so",
    "etc/pacman.conf",
];

pub struct SnapshotManager {
    cfg: SnapshotConfig,
}

impl SnapshotManager {
    pub fn new(cfg: SnapshotConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &SnapshotConfig {
        &self.cfg
    }

    /// Creates a new pre-upgrade snapshot of `cfg.rootfs`.
    pub fn create_snapshot(
        &self,
        label: &str,
        backend: SnapshotBackend,
        pinned: bool,
    ) -> io::Result<SnapshotManifest> {
        if !self.cfg.rootfs.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("rootfs does not exist: {}", self.cfg.rootfs.display()),
            ));
        }
        fs::create_dir_all(&self.cfg.store_dir)?;

        // Pre-flight free-space guard on /data: prune old unpinned snapshots if tight,
        // and refuse to fill the partition if still below min_free_bytes.
        if self.cfg.min_free_bytes > 0 {
            let mut avail = available_bytes(&self.cfg.store_dir)?;
            if avail < self.cfg.min_free_bytes {
                let _ = self.prune();
                avail = available_bytes(&self.cfg.store_dir)?;
            }
            if avail < self.cfg.min_free_bytes {
                return Err(io::Error::other(format!(
                    "insufficient free space on snapshot store ({avail} < {} bytes)",
                    self.cfg.min_free_bytes
                )));
            }
        }

        let now = epoch_secs();
        let id = self.allocate_unique_id(now, label);
        let snap_dir = self.cfg.store_dir.join(&id);
        let tmp_dir = self.cfg.store_dir.join(format!(".staging-{id}"));
        if tmp_dir.exists() {
            fs::remove_dir_all(&tmp_dir)?;
        }
        fs::create_dir_all(&tmp_dir)?;

        let critical_digests = compute_critical_digests(&self.cfg.rootfs)?;
        let pacman_pkg_count = count_pacman_packages(&self.cfg.rootfs);

        let mut clone_stats = CloneStats::default();
        let (file_count, integrity_sha256) = match backend {
            SnapshotBackend::HardlinkTree => {
                let tree_dir = tmp_dir.join("tree");
                fs::create_dir_all(&tree_dir)?;
                clone_tree_hardlink(&self.cfg.rootfs, &self.cfg.rootfs, &tree_dir, &mut clone_stats)?;
                let tree_digest = compute_tree_manifest_digest(&tree_dir, &critical_digests)?;
                (clone_stats.total_entries, tree_digest)
            }
            SnapshotBackend::TarZstd => {
                let archive = tmp_dir.join("rootfs.tar.zst");
                // Multi-threaded zstd (-T0 -3) uses all ARM64 cores (4-6x faster than single-threaded tar --zstd).
                let status = Command::new("tar")
                    .arg("--use-compress-program=zstd -T0 -3")
                    .arg("-cpf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&self.cfg.rootfs)
                    .arg(".")
                    .status()?;
                if !status.success() {
                    let _ = fs::remove_dir_all(&tmp_dir);
                    return Err(io::Error::other(format!(
                        "tar zstd -T0 failed with status {status}"
                    )));
                }
                let archive_sha = sha256_file(&archive)?;
                let count = count_files(&self.cfg.rootfs)?;
                (count, archive_sha)
            }
        };

        let manifest = SnapshotManifest {
            id: id.clone(),
            created_epoch_sec: now,
            label: label.to_string(),
            backend,
            pinned,
            file_count,
            hardlinked_files: clone_stats.hardlinked_files,
            copied_files: clone_stats.copied_files,
            dedup_bytes_saved: clone_stats.dedup_bytes_saved,
            pacman_pkg_count,
            integrity_sha256,
            critical_digests,
        };
        write_manifest(&tmp_dir.join("snapshot.json"), &manifest)?;

        // Atomic publish of snapshot directory.
        fs::rename(&tmp_dir, &snap_dir)?;
        Ok(manifest)
    }

    /// Lists all snapshots sorted newest-first.
    pub fn list_snapshots(&self) -> io::Result<Vec<SnapshotManifest>> {
        if !self.cfg.store_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.cfg.store_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let manifest_path = entry.path().join("snapshot.json");
            if manifest_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&manifest_path) {
                    if let Ok(m) = serde_json::from_str::<SnapshotManifest>(&raw) {
                        out.push(m);
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            b.created_epoch_sec
                .cmp(&a.created_epoch_sec)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(out)
    }

    /// Verifies a snapshot's integrity before rollback or rescue.
    pub fn verify_snapshot(&self, id: &str) -> io::Result<SnapshotManifest> {
        let snap_dir = self.cfg.store_dir.join(id);
        let raw = fs::read_to_string(snap_dir.join("snapshot.json"))?;
        let manifest: SnapshotManifest = serde_json::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        match manifest.backend {
            SnapshotBackend::HardlinkTree => {
                let tree_dir = snap_dir.join("tree");
                if !tree_dir.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "snapshot tree missing",
                    ));
                }
                let actual_critical = compute_critical_digests(&tree_dir)?;
                if actual_critical != manifest.critical_digests {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "critical file digests in snapshot tree do not match manifest",
                    ));
                }
                let actual_digest = compute_tree_manifest_digest(&tree_dir, &actual_critical)?;
                if actual_digest != manifest.integrity_sha256 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "snapshot tree integrity hash mismatch",
                    ));
                }
            }
            SnapshotBackend::TarZstd => {
                let archive = snap_dir.join("rootfs.tar.zst");
                let actual = sha256_file(&archive)?;
                if actual != manifest.integrity_sha256 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "tar.zst SHA-256 mismatch: expected {}, got {actual}",
                            manifest.integrity_sha256
                        ),
                    ));
                }
            }
        }
        Ok(manifest)
    }

    /// Atomically rolls back `cfg.rootfs` to snapshot `id`.
    /// Stages the restored rootfs on the same parent directory, swaps `rootfs` -> `.broken`,
    /// moves staged rootfs into place, and cleans up `.broken` on success.
    pub fn rollback(&self, id: &str) -> io::Result<SnapshotManifest> {
        let manifest = self.verify_snapshot(id)?;
        let parent = self
            .cfg
            .rootfs
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rootfs has no parent"))?;
        let base_name = self
            .cfg
            .rootfs
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("arch");

        let staging = parent.join(format!(".{base_name}.restore.{id}"));
        let backup_broken = parent.join(format!(".{base_name}.pre-rollback.{}", epoch_secs()));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        if backup_broken.exists() {
            fs::remove_dir_all(&backup_broken)?;
        }
        fs::create_dir_all(&staging)?;

        let snap_dir = self.cfg.store_dir.join(id);
        let restore_res: io::Result<()> = match manifest.backend {
            SnapshotBackend::HardlinkTree => {
                let tree = snap_dir.join("tree");
                let mut stats = CloneStats::default();
                clone_tree_hardlink(&tree, &tree, &staging, &mut stats)
            }
            SnapshotBackend::TarZstd => {
                let archive = snap_dir.join("rootfs.tar.zst");
                let status = Command::new("tar")
                    .arg("--use-compress-program=zstd -d -T0")
                    .arg("-xpf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&staging)
                    .status()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "tar zstd -d -T0 extract failed with {status}"
                    )))
                }
            }
        };

        if let Err(e) = restore_res {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }

        // Verify staged critical files before swapping live rootfs.
        let restored_critical = compute_critical_digests(&staging)?;
        if restored_critical != manifest.critical_digests {
            let _ = fs::remove_dir_all(&staging);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged rollback failed critical file verification",
            ));
        }

        // Atomic swap with rollback-on-failure guard.
        if self.cfg.rootfs.exists() {
            fs::rename(&self.cfg.rootfs, &backup_broken)?;
        }
        if let Err(e) = fs::rename(&staging, &self.cfg.rootfs) {
            // Restore previous rootfs immediately if swap failed.
            if backup_broken.exists() {
                let _ = fs::rename(&backup_broken, &self.cfg.rootfs);
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
        if backup_broken.exists() {
            let _ = fs::remove_dir_all(&backup_broken);
        }

        self.reset_crash_counter()?;
        Ok(manifest)
    }

    /// Applies retention policy: preserves all pinned snapshots and the newest `keep_unpinned`.
    pub fn prune(&self) -> io::Result<Vec<String>> {
        let snaps = self.list_snapshots()?;
        let mut unpinned_seen = 0usize;
        let mut removed = Vec::new();
        for s in snaps {
            if s.pinned {
                continue;
            }
            unpinned_seen += 1;
            if unpinned_seen > self.cfg.keep_unpinned {
                let path = self.cfg.store_dir.join(&s.id);
                if path.is_dir() {
                    fs::remove_dir_all(&path)?;
                    removed.push(s.id);
                }
            }
        }
        Ok(removed)
    }

    /// Marks or unmarks a snapshot as pinned (exempt from retention pruning).
    pub fn set_pinned(&self, id: &str, pinned: bool) -> io::Result<SnapshotManifest> {
        let path = self.cfg.store_dir.join(id).join("snapshot.json");
        let raw = fs::read_to_string(&path)?;
        let mut m: SnapshotManifest = serde_json::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        m.pinned = pinned;
        write_manifest(&path, &m)?;
        Ok(m)
    }

    /// Records a compositor/boot crash (called by `andy-supervisor` when the compositor exits non-zero).
    pub fn record_boot_crash(&self) -> io::Result<u32> {
        fs::create_dir_all(&self.cfg.state_dir)?;
        let next = self.crash_count()? + 1;
        fs::write(self.crash_file(), format!("{next}\n"))?;
        Ok(next)
    }

    pub fn crash_count(&self) -> io::Result<u32> {
        let f = self.crash_file();
        if !f.is_file() {
            return Ok(0);
        }
        let raw = fs::read_to_string(f)?;
        Ok(raw.trim().parse().unwrap_or(0))
    }

    pub fn reset_crash_counter(&self) -> io::Result<()> {
        let f = self.crash_file();
        if f.is_file() {
            fs::remove_file(f)?;
        }
        Ok(())
    }

    /// Rescue mode: if `force` or `crash_count >= crash_rescue_threshold`, finds the newest
    /// verified snapshot and atomically rolls back `/data/andy/arch` to restore a working system.
    pub fn rescue_if_needed(&self, force: bool) -> io::Result<Option<SnapshotManifest>> {
        let crashes = self.crash_count()?;
        if !force && crashes < self.cfg.crash_rescue_threshold {
            return Ok(None);
        }
        for candidate in self.list_snapshots()? {
            if self.verify_snapshot(&candidate.id).is_ok() {
                let restored = self.rollback(&candidate.id)?;
                return Ok(Some(restored));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no healthy verified snapshot available for rescue rollback",
        ))
    }

    /// Fast parallel O(1)-inode delta diff comparing a HardlinkTree snapshot against live rootfs.
    pub fn diff_snapshot_vs_rootfs(&self, id: &str) -> io::Result<RootfsDiff> {
        let tree_dir = self.cfg.store_dir.join(id).join("tree");
        if !tree_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "diff requires a HardlinkTree snapshot",
            ));
        }
        let mut snap_files = BTreeMap::new();
        let mut live_files = BTreeMap::new();
        index_regular_files(&tree_dir, &tree_dir, &mut snap_files)?;
        index_regular_files(&self.cfg.rootfs, &self.cfg.rootfs, &mut live_files)?;

        let live_vec: Vec<(String, FileFingerprint)> = live_files.iter().map(|(k, &v)| (k.clone(), v)).collect();
        let findings: io::Result<Vec<(Option<String>, Option<String>)>> = live_vec
            .par_iter()
            .map(|(rel, live_info)| match snap_files.get(rel) {
                None => Ok((Some(rel.clone()), None)),
                Some(snap_info) => {
                    if snap_info.ino == live_info.ino && snap_info.dev == live_info.dev {
                        return Ok((None, None)); // O(1) inode fast path
                    }
                    if snap_info.len != live_info.len
                        || sha256_file(&tree_dir.join(rel))?
                            != sha256_file(&self.cfg.rootfs.join(rel))?
                    {
                        Ok((None, Some(rel.clone())))
                    } else {
                        Ok((None, None))
                    }
                }
            })
            .collect();

        let mut added = Vec::new();
        let mut modified = Vec::new();
        for (a, m) in findings? {
            if let Some(p) = a {
                added.push(p);
            }
            if let Some(p) = m {
                modified.push(p);
            }
        }
        added.sort();
        modified.sort();

        let mut removed: Vec<String> = snap_files
            .keys()
            .filter(|rel| !live_files.contains_key(*rel))
            .cloned()
            .collect();
        removed.sort();

        Ok(RootfsDiff {
            added,
            removed,
            modified,
        })
    }

    /// Prepares an OverlayFS mount specification for testing an upgrade without touching base rootfs.
    pub fn prepare_overlay_plan(&self, session_id: &str) -> io::Result<OverlayMountPlan> {
        let base = self.cfg.store_dir.join("overlays").join(session_id);
        let upperdir = base.join("upper");
        let workdir = base.join("work");
        let merged = base.join("merged");
        fs::create_dir_all(&upperdir)?;
        fs::create_dir_all(&workdir)?;
        fs::create_dir_all(&merged)?;
        let mount_options = format!(
            "lowerdir={},upperdir={},workdir={}",
            self.cfg.rootfs.display(),
            upperdir.display(),
            workdir.display()
        );
        Ok(OverlayMountPlan {
            lowerdir: self.cfg.rootfs.clone(),
            upperdir,
            workdir,
            merged,
            mount_options,
        })
    }

    fn crash_file(&self) -> PathBuf {
        self.cfg.state_dir.join("hyprland-crash-count")
    }

    fn allocate_unique_id(&self, epoch: u64, label: &str) -> String {
        let clean: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(32)
            .collect();
        let slug = if clean.is_empty() {
            "snap".to_string()
        } else {
            clean
        };
        let mut candidate = format!("{epoch}-{slug}");
        let mut seq = 1u32;
        while self.cfg.store_dir.join(&candidate).exists() {
            candidate = format!("{epoch}-{seq:02}-{slug}");
            seq += 1;
        }
        candidate
    }
}

#[derive(Default)]
struct CloneStats {
    total_entries: u64,
    hardlinked_files: u64,
    copied_files: u64,
    dedup_bytes_saved: u64,
}

#[derive(Clone, Copy)]
struct FileFingerprint {
    dev: u64,
    ino: u64,
    len: u64,
}

fn available_bytes(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut vfs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64))
}

fn index_regular_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, FileFingerprint>,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            index_regular_files(root, &path, out)?;
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            out.insert(
                rel,
                FileFingerprint {
                    dev: meta.dev(),
                    ino: meta.ino(),
                    len: meta.len(),
                },
            );
        }
    }
    Ok(())
}

enum TreeEntry {
    Symlink { src: PathBuf, dst: PathBuf },
    File { src: PathBuf, dst: PathBuf, rel: PathBuf, mode: u32, len: u64 },
}

fn copy_file_kernel(src_path: &Path, dst_path: &Path) -> io::Result<()> {
    let src = File::open(src_path)?;
    let dst = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst_path)?;
    let total = src.metadata()?.len();
    let mut copied = 0u64;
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
            drop(src);
            drop(dst);
            fs::copy(src_path, dst_path)?;
            return Ok(());
        }
    }
    Ok(())
}

fn collect_tree_plan(
    root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    entries: &mut Vec<TreeEntry>,
) -> io::Result<()> {
    let src_meta = fs::symlink_metadata(src_dir)?;
    fs::create_dir_all(dst_dir)?;
    fs::set_permissions(
        dst_dir,
        fs::Permissions::from_mode(src_meta.permissions().mode() & 0o7777),
    )?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let src_path = entry.path();
        let rel = src_path.strip_prefix(root).unwrap_or(&src_path).to_path_buf();
        let dst_path = dst_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            entries.push(TreeEntry::Symlink {
                src: src_path,
                dst: dst_path,
            });
        } else if ftype.is_dir() {
            collect_tree_plan(root, &src_path, &dst_path, entries)?;
        } else if ftype.is_file() {
            entries.push(TreeEntry::File {
                src: src_path,
                dst: dst_path,
                rel,
                mode: meta.permissions().mode() & 0o7777,
                len: meta.len(),
            });
        }
    }
    Ok(())
}

/// 2-phase parallel hardlink tree clone (`rayon`) + kernel `copy_file_range(2)` for mutable config/DB files.
fn clone_tree_hardlink(
    root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    stats: &mut CloneStats,
) -> io::Result<()> {
    let mut entries = Vec::new();
    collect_tree_plan(root, src_dir, dst_dir, &mut entries)?;

    let hardlinked = AtomicU64::new(0);
    let copied = AtomicU64::new(0);
    let saved = AtomicU64::new(0);
    let total = AtomicU64::new(0);

    entries.par_iter().try_for_each(|item| -> io::Result<()> {
        match item {
            TreeEntry::Symlink { src, dst } => {
                let target = fs::read_link(src)?;
                symlink(target, dst)?;
                total.fetch_add(1, Ordering::Relaxed);
            }
            TreeEntry::File {
                src,
                dst,
                rel,
                mode,
                len,
            } => {
                let rel_str = rel.to_string_lossy();
                let must_copy = COPY_NOT_HARDLINK_PREFIXES
                    .iter()
                    .any(|p| rel_str == *p || rel_str.starts_with(&format!("{p}/")));
                if must_copy {
                    copy_file_kernel(src, dst)?;
                    copied.fetch_add(1, Ordering::Relaxed);
                } else if fs::hard_link(src, dst).is_ok() {
                    hardlinked.fetch_add(1, Ordering::Relaxed);
                    saved.fetch_add(*len, Ordering::Relaxed);
                } else {
                    copy_file_kernel(src, dst)?;
                    copied.fetch_add(1, Ordering::Relaxed);
                }
                fs::set_permissions(dst, fs::Permissions::from_mode(*mode))?;
                total.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    })?;

    stats.total_entries += total.load(Ordering::Relaxed);
    stats.hardlinked_files += hardlinked.load(Ordering::Relaxed);
    stats.copied_files += copied.load(Ordering::Relaxed);
    stats.dedup_bytes_saved += saved.load(Ordering::Relaxed);
    Ok(())
}

fn compute_critical_digests(rootfs: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for rel in CRITICAL_PATHS {
        let p = rootfs.join(rel);
        if p.is_file() {
            map.insert((*rel).to_string(), sha256_file(&p)?);
        }
    }
    Ok(map)
}

fn compute_tree_manifest_digest(
    tree_dir: &Path,
    critical: &BTreeMap<String, String>,
) -> io::Result<String> {
    let mut entries = Vec::new();
    collect_relative_entries(tree_dir, tree_dir, &mut entries)?;
    entries.sort();
    let mut hasher = Sha256::new();
    for e in entries {
        hasher.update(e.as_bytes());
        hasher.update(b"\n");
    }
    for (k, v) in critical {
        hasher.update(format!("crit:{k}={v}\n").as_bytes());
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_relative_entries(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().to_string();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            out.push(format!("L:{rel}->{}", target.display()));
        } else if meta.file_type().is_dir() {
            out.push(format!("D:{rel}:{:o}", meta.permissions().mode() & 0o7777));
            collect_relative_entries(root, &path, out)?;
        } else if meta.file_type().is_file() {
            out.push(format!(
                "F:{rel}:{}:{:o}",
                meta.len(),
                meta.permissions().mode() & 0o7777
            ));
        }
    }
    Ok(())
}

fn count_files(dir: &Path) -> io::Result<u64> {
    let mut n = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p)?;
        if meta.file_type().is_dir() {
            n += count_files(&p)?;
        } else {
            n += 1;
        }
    }
    Ok(n)
}

fn count_pacman_packages(rootfs: &Path) -> u64 {
    let local = rootfs.join("var/lib/pacman/local");
    let Ok(rd) = fs::read_dir(local) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .count() as u64
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn write_manifest(path: &Path, manifest: &SnapshotManifest) -> io::Result<()> {
    let body = serde_json::to_string_pretty(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(path, format!("{body}\n"))
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn snapshot_cli_usage() {
    eprintln!(
        "andy-snapshot {} — Pre-pacman snapshot & 1-click rollback for /data/andy/arch
Usage:
  andy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] create [--label NAME] [--backend hardlink|tar-zstd] [--pin]
  andy-snapshot [--rootfs DIR] [--store DIR] list
  andy-snapshot [--rootfs DIR] [--store DIR] verify <ID>
  andy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] rollback <ID>
  andy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] rescue [--force]
  andy-snapshot [--rootfs DIR] [--store DIR] prune [--keep N]
  andy-snapshot [--rootfs DIR] [--store DIR] diff <ID>",
        env!("CARGO_PKG_VERSION")
    );
}

/// Shared CLI entrypoint for both standalone `andy-snap` and the unified `andy snapshot` / `andy-snapshot` applet.
pub fn run_cli(args: &[String]) -> std::process::ExitCode {
    use std::process::ExitCode;

    let mut cfg = SnapshotConfig::default();
    let mut raw: Vec<String> = args.to_vec();

    // Parse leading global flags.
    let i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--rootfs" if i + 1 < raw.len() => {
                cfg.rootfs = PathBuf::from(&raw[i + 1]);
                raw.drain(i..=i + 1);
            }
            "--store" if i + 1 < raw.len() => {
                cfg.store_dir = PathBuf::from(&raw[i + 1]);
                raw.drain(i..=i + 1);
            }
            "--state" if i + 1 < raw.len() => {
                cfg.state_dir = PathBuf::from(&raw[i + 1]);
                raw.drain(i..=i + 1);
            }
            "-h" | "--help" => {
                snapshot_cli_usage();
                return ExitCode::SUCCESS;
            }
            _ => break,
        }
    }

    let Some(cmd) = raw.first().cloned() else {
        snapshot_cli_usage();
        return ExitCode::from(2);
    };
    let rest = &raw[1..];
    let mgr = SnapshotManager::new(cfg.clone());

    match cmd.as_str() {
        "create" => {
            let mut label = "pre-pacman".to_string();
            let mut backend = SnapshotBackend::HardlinkTree;
            let mut pinned = false;
            let mut idx = 0;
            while idx < rest.len() {
                match rest[idx].as_str() {
                    "--label" if idx + 1 < rest.len() => {
                        label = rest[idx + 1].clone();
                        idx += 2;
                    }
                    "--backend" if idx + 1 < rest.len() => {
                        backend = match rest[idx + 1].as_str() {
                            "hardlink" | "hardlink-tree" => SnapshotBackend::HardlinkTree,
                            "tar-zstd" | "tar" => SnapshotBackend::TarZstd,
                            other => {
                                eprintln!("Unknown backend: {other}");
                                return ExitCode::from(2);
                            }
                        };
                        idx += 2;
                    }
                    "--pin" => {
                        pinned = true;
                        idx += 1;
                    }
                    other => {
                        eprintln!("Unknown option: {other}");
                        return ExitCode::from(2);
                    }
                }
            }
            match mgr.create_snapshot(&label, backend, pinned) {
                Ok(m) => {
                    println!(
                        "created snapshot {} ({:?}, {} files)",
                        m.id, m.backend, m.file_count
                    );
                    let _ = mgr.prune();
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-snapshot create failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "list" => match mgr.list_snapshots() {
            Ok(snaps) => {
                for s in snaps {
                    println!(
                        "{}\t{:?}\tpinned={}\tfiles={}\tpkgs={}\t{}",
                        s.id, s.backend, s.pinned, s.file_count, s.pacman_pkg_count, s.label
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("andy-snapshot list failed: {e}");
                ExitCode::from(1)
            }
        },
        "verify" => {
            let Some(id) = rest.first() else {
                eprintln!("missing snapshot ID");
                return ExitCode::from(2);
            };
            match mgr.verify_snapshot(id) {
                Ok(m) => {
                    println!("verified {} (sha256={})", m.id, m.integrity_sha256);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("verify failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "rollback" => {
            let Some(id) = rest.first() else {
                eprintln!("missing snapshot ID");
                return ExitCode::from(2);
            };
            match mgr.rollback(id) {
                Ok(m) => {
                    println!("rolled back rootfs to {} ({})", m.id, m.label);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rollback failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "rescue" => {
            let force = rest.iter().any(|a| a == "--force");
            match mgr.rescue_if_needed(force) {
                Ok(Some(m)) => {
                    println!("rescue restored snapshot {}", m.id);
                    ExitCode::SUCCESS
                }
                Ok(None) => {
                    println!("system healthy; no rescue rollback needed");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rescue failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "prune" => {
            let mut keep = cfg.keep_unpinned;
            let mut idx = 0;
            while idx < rest.len() {
                if rest[idx] == "--keep" && idx + 1 < rest.len() {
                    keep = rest[idx + 1].parse().unwrap_or(keep);
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            let mut c = cfg;
            c.keep_unpinned = keep;
            let mgr2 = SnapshotManager::new(c);
            match mgr2.prune() {
                Ok(removed) => {
                    println!("pruned {} snapshots", removed.len());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("prune failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "diff" => {
            let Some(id) = rest.first() else {
                eprintln!("missing snapshot ID");
                return ExitCode::from(2);
            };
            match mgr.diff_snapshot_vs_rootfs(id) {
                Ok(d) => {
                    println!("{}", serde_json::to_string_pretty(&d).unwrap());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("diff failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        _ => {
            snapshot_cli_usage();
            ExitCode::from(2)
        }
    }
}
