use andy_snap::{SnapshotBackend, SnapshotConfig, SnapshotManager};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use tempfile::tempdir;

fn build_mock_arch_rootfs(root: &Path) {
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    fs::create_dir_all(root.join("usr/lib")).unwrap();
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::create_dir_all(root.join("var/lib/pacman/local/hyprland-0.57.0-1")).unwrap();
    fs::create_dir_all(root.join("var/lib/pacman/local/mesa-26.0.0-1")).unwrap();

    fs::write(root.join("usr/bin/Hyprland"), b"ELF-HYPRLAND-GOOD-V1").unwrap();
    fs::set_permissions(
        root.join("usr/bin/Hyprland"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(root.join("usr/lib/libaquamarine.so"), b"ELF-AQUAMARINE-GOOD-V1").unwrap();
    fs::write(root.join("usr/lib/libvulkan_freedreno.so"), b"ELF-TURNIP-GOOD-V1").unwrap();
    fs::write(root.join("etc/pacman.conf"), b"[options]\nArchitecture = aarch64\n").unwrap();
    symlink("Hyprland", root.join("usr/bin/hyprland")).unwrap();
}

#[test]
fn hardlink_snapshot_and_atomic_rollback_recover_from_broken_upgrade() {
    let dir = tempdir().unwrap();
    let rootfs = dir.path().join("arch");
    let store = dir.path().join("snapshots");
    let state = dir.path().join("state");
    build_mock_arch_rootfs(&rootfs);

    let mgr = SnapshotManager::new(SnapshotConfig {
        rootfs: rootfs.clone(),
        store_dir: store.clone(),
        state_dir: state.clone(),
        keep_unpinned: 3,
        crash_rescue_threshold: 3,
        min_free_bytes: 1024,
    });

    let snap = mgr
        .create_snapshot("pre-mesa-upgrade", SnapshotBackend::HardlinkTree, false)
        .expect("create hardlink snapshot");
    assert_eq!(snap.pacman_pkg_count, 2);
    assert!(snap.hardlinked_files >= 3);
    assert!(snap.copied_files >= 1); // etc/pacman.conf copied, not hardlinked
    assert!(snap.dedup_bytes_saved > 0);
    assert!(snap.critical_digests.contains_key("usr/bin/Hyprland"));
    mgr.verify_snapshot(&snap.id).expect("verify snapshot");

    // Simulate a broken pacman upgrade (replaces Hyprland/Mesa, modifies etc in-place, adds junk).
    fs::remove_file(rootfs.join("usr/bin/Hyprland")).unwrap();
    fs::write(rootfs.join("usr/bin/Hyprland"), b"BROKEN-CRASHING-HYPRLAND").unwrap();
    fs::remove_file(rootfs.join("usr/lib/libvulkan_freedreno.so")).unwrap();
    fs::write(rootfs.join("etc/pacman.conf"), b"# CORRUPTED IN PLACE\n").unwrap();
    fs::write(rootfs.join("usr/bin/broken-artifact"), b"junk").unwrap();

    // Fast O(1)-inode delta diff catches exact added/removed/modified files before rollback!
    let diff = mgr.diff_snapshot_vs_rootfs(&snap.id).unwrap();
    assert!(diff.added.contains(&"usr/bin/broken-artifact".to_string()));
    assert!(diff.removed.contains(&"usr/lib/libvulkan_freedreno.so".to_string()));
    assert!(diff.modified.contains(&"usr/bin/Hyprland".to_string()));
    assert!(diff.modified.contains(&"etc/pacman.conf".to_string()));

    // Perform atomic rollback.
    mgr.rollback(&snap.id).expect("atomic rollback succeeds");

    assert_eq!(
        fs::read(rootfs.join("usr/bin/Hyprland")).unwrap(),
        b"ELF-HYPRLAND-GOOD-V1"
    );
    assert_eq!(
        fs::symlink_metadata(rootfs.join("usr/bin/Hyprland"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::read(rootfs.join("usr/lib/libvulkan_freedreno.so")).unwrap(),
        b"ELF-TURNIP-GOOD-V1"
    );
    assert_eq!(
        fs::read(rootfs.join("etc/pacman.conf")).unwrap(),
        b"[options]\nArchitecture = aarch64\n"
    );
    assert!(!rootfs.join("usr/bin/broken-artifact").exists());
    assert_eq!(
        fs::read_link(rootfs.join("usr/bin/hyprland")).unwrap(),
        Path::new("Hyprland")
    );
}

#[test]
fn tar_zstd_snapshot_verify_tamper_detection_and_rollback() {
    let dir = tempdir().unwrap();
    let rootfs = dir.path().join("arch");
    let store = dir.path().join("snapshots");
    let state = dir.path().join("state");
    build_mock_arch_rootfs(&rootfs);

    let mgr = SnapshotManager::new(SnapshotConfig {
        rootfs: rootfs.clone(),
        store_dir: store.clone(),
        state_dir: state,
        keep_unpinned: 2,
        crash_rescue_threshold: 3,
        min_free_bytes: 1024,
    });

    let snap = mgr
        .create_snapshot("pre-hyprland", SnapshotBackend::TarZstd, true)
        .expect("create tar-zstd snapshot");
    assert!(store.join(&snap.id).join("rootfs.tar.zst").is_file());
    mgr.verify_snapshot(&snap.id).expect("tar-zstd verified");

    // Break rootfs and rollback cleanly.
    fs::write(rootfs.join("usr/bin/Hyprland"), b"SEGFAULT").unwrap();
    mgr.rollback(&snap.id).expect("tar-zstd rollback");
    assert_eq!(
        fs::read(rootfs.join("usr/bin/Hyprland")).unwrap(),
        b"ELF-HYPRLAND-GOOD-V1"
    );

    // Corrupt archive and ensure verifier refuses to roll back.
    let archive = store.join(&snap.id).join("rootfs.tar.zst");
    let mut bytes = fs::read(&archive).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&archive, bytes).unwrap();
    assert!(mgr.verify_snapshot(&snap.id).is_err());
    assert!(mgr.rollback(&snap.id).is_err());
}

#[test]
fn retention_pruning_respects_pinned_and_rescue_recovers_after_crash_loop() {
    let dir = tempdir().unwrap();
    let rootfs = dir.path().join("arch");
    let store = dir.path().join("snapshots");
    let state = dir.path().join("state");
    build_mock_arch_rootfs(&rootfs);

    let mgr = SnapshotManager::new(SnapshotConfig {
        rootfs: rootfs.clone(),
        store_dir: store,
        state_dir: state,
        keep_unpinned: 2,
        crash_rescue_threshold: 3,
        min_free_bytes: 1024,
    });

    let pinned = mgr
        .create_snapshot("golden-p7", SnapshotBackend::HardlinkTree, true)
        .unwrap();
    let s1 = mgr
        .create_snapshot("u1", SnapshotBackend::HardlinkTree, false)
        .unwrap();
    let s2 = mgr
        .create_snapshot("u2", SnapshotBackend::HardlinkTree, false)
        .unwrap();
    let s3 = mgr
        .create_snapshot("u3", SnapshotBackend::HardlinkTree, false)
        .unwrap();

    let pruned = mgr.prune().unwrap();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0], s1.id);

    let remaining: Vec<String> = mgr.list_snapshots().unwrap().into_iter().map(|m| m.id).collect();
    assert!(remaining.contains(&pinned.id));
    assert!(remaining.contains(&s2.id));
    assert!(remaining.contains(&s3.id));

    // Simulate Hyprland crash loop: 1 & 2 do not trigger rescue; 3 triggers automatic rescue rollback.
    fs::remove_file(rootfs.join("usr/bin/Hyprland")).unwrap();
    fs::write(rootfs.join("usr/bin/Hyprland"), b"CRASH-LOOP-V2").unwrap();

    assert_eq!(mgr.record_boot_crash().unwrap(), 1);
    assert!(mgr.rescue_if_needed(false).unwrap().is_none());
    assert_eq!(mgr.record_boot_crash().unwrap(), 2);
    assert!(mgr.rescue_if_needed(false).unwrap().is_none());
    assert_eq!(mgr.record_boot_crash().unwrap(), 3);

    let restored = mgr
        .rescue_if_needed(false)
        .unwrap()
        .expect("rescue must trigger at threshold 3");
    assert_eq!(restored.id, s3.id);
    assert_eq!(mgr.crash_count().unwrap(), 0);
    assert_eq!(
        fs::read(rootfs.join("usr/bin/Hyprland")).unwrap(),
        b"ELF-HYPRLAND-GOOD-V1"
    );

    // OverlayFS plan smoke check.
    let plan = mgr.prepare_overlay_plan("test-upgrade").unwrap();
    assert!(plan.mount_options.contains("lowerdir="));
    assert!(plan.upperdir.is_dir());
    assert!(plan.workdir.is_dir());
    assert!(plan.merged.is_dir());
}
