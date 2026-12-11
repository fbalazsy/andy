//! CLI entrypoint for `omandy-snapshot`:
//!   omandy-snapshot create [--label pre-pacman] [--backend hardlink|tar-zstd] [--pin]
//!   omandy-snapshot list
//!   omandy-snapshot verify <ID>
//!   omandy-snapshot rollback <ID>
//!   omandy-snapshot rescue [--force]
//!   omandy-snapshot prune [--keep N]

use andy_snap::{SnapshotBackend, SnapshotConfig, SnapshotManager};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() {
    eprintln!(
        "omandy-snapshot {} — Pre-pacman snapshot & 1-click rollback for /data/omandy/arch
Usage:
  omandy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] create [--label NAME] [--backend hardlink|tar-zstd] [--pin]
  omandy-snapshot [--rootfs DIR] [--store DIR] list
  omandy-snapshot [--rootfs DIR] [--store DIR] verify <ID>
  omandy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] rollback <ID>
  omandy-snapshot [--rootfs DIR] [--store DIR] [--state DIR] rescue [--force]
  omandy-snapshot [--rootfs DIR] [--store DIR] prune [--keep N]",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let mut cfg = SnapshotConfig::default();
    let mut raw: Vec<String> = env::args().skip(1).collect();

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
                usage();
                return ExitCode::SUCCESS;
            }
            _ => break,
        }
    }

    let Some(cmd) = raw.first().cloned() else {
        usage();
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
                    println!("created snapshot {} ({:?}, {} files)", m.id, m.backend, m.file_count);
                    let _ = mgr.prune();
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("omandy-snapshot create failed: {e}");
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
                eprintln!("omandy-snapshot list failed: {e}");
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
        _ => {
            usage();
            ExitCode::from(2)
        }
    }
}
