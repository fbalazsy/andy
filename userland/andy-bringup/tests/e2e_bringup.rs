use andy_bringup::doctor::run_bringup_doctor;
use andy_bringup::dsu::{
    is_android_sparse_image, prepare_dsu_dualboot_package, CHUNK_TYPE_DONT_CARE, CHUNK_TYPE_FILL,
    CHUNK_TYPE_RAW, SPARSE_HEADER_MAGIC,
};
use andy_bringup::session::{
    build_session_plan, prepare_bringup_configs, BringupProfile, SessionBringupConfig,
};
use andy_bringup::socket_activator::{LazyServiceSpec, MultiSocketActivator};
use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::theme_contract::ThemeTokens;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::thread;

#[test]
fn e2e_pure_rust_sd_listen_fds_lazy_socket_activator() {
    let tmp = tempfile::Builder::new()
        .prefix("andy-act-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock_a = tmp.path().join("pipewire-0");
    let sock_b = tmp.path().join("portal-0");

    // Tiny POSIX shell helper that verifies LISTEN_FDS=1, LISTEN_PID=$$, and writes back on FD 3!
    // Uses `python3`? NO! Zero Python: uses `/bin/sh` + a tiny compiled C helper or `/bin/sh` env dump!
    let marker = tmp.path().join("activated.txt");
    let spec_a = LazyServiceSpec {
        name: "pipewire-0".into(),
        socket_path: sock_a.clone(),
        mode: 0o660,
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "printf '%s|%s|%s\\n' \"$LISTEN_FDS\" \"$LISTEN_FDNAMES\" \"$(test \"$LISTEN_PID\" = \"$$\" && echo MATCH || echo MISMATCH)\" > {} && test -S /proc/self/fd/3",
                marker.display()
            ),
        ],
    };
    let spec_b = LazyServiceSpec {
        name: "portal-0".into(),
        socket_path: sock_b.clone(),
        mode: 0o660,
        program: "/bin/true".into(),
        args: vec![],
    };

    // Arm BOTH sockets in ONE single-epoll activator (0 idle CPU, 0 Python3!)
    let mut act = MultiSocketActivator::arm(vec![spec_a, spec_b]).unwrap();
    assert_eq!(act.armed_count(), 2);

    // Connect a real UnixStream client to `pipewire-0` (leaving `portal-0` idle & unspawned!)
    let sock_a_client = sock_a.clone();
    let client_h = thread::spawn(move || {
        let mut s = UnixStream::connect(&sock_a_client).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
    });

    let activated = act.wait_and_activate_once(2000).unwrap();
    assert_eq!(activated.len(), 1);
    assert_eq!(activated[0].0, "pipewire-0");
    let child_pid = activated[0].1;
    assert!(child_pid > 0);
    // Reap child cleanly and verify exit code 0 (which proves `/proc/self/fd/3` was a live socket!)
    let mut status: libc::c_int = 0;
    let waited = unsafe { libc::waitpid(child_pid, &mut status, 0) };
    assert_eq!(waited, child_pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);

    client_h.join().unwrap();

    // Verify `portal-0` stayed armed (0 RAM spent on unused service!)
    assert_eq!(act.armed_count(), 1);

    let recorded = std::fs::read_to_string(&marker).unwrap();
    assert_eq!(recorded.trim(), "1|pipewire-0|MATCH");
}

#[test]
fn e2e_bringup_doctor_and_zero_python_session_plan() {
    let report = run_bringup_doctor();
    assert!(report.cpu_cores >= 1);
    assert!(!report.checks.is_empty());

    let tmp = tempfile::Builder::new()
        .prefix("andy-boot-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut cfg = SessionBringupConfig::default_for(BringupProfile::Generic);
    cfg.runtime_dir = tmp.path().join("run");
    cfg.xdg_runtime_dir = tmp.path().join("xdg");
    cfg.config_dir = tmp.path().join("andy");

    let caps = HardwareCapabilities::discover_live();
    let plan = build_session_plan(&cfg, &caps);
    assert!(!plan.python_required);
    assert!(!plan.systemd_pid1_required);
    assert_eq!(plan.profile, BringupProfile::Generic);
    assert_eq!(plan.steps.len(), 4);
    assert_eq!(plan.steps[1].name, "andyd-merged");
    assert_eq!(plan.steps[2].name, "andy-activate-lazy-sockets");
    assert_eq!(plan.steps[3].name, "desktop-session");

    let files = prepare_bringup_configs(&cfg, &caps, &ThemeTokens::default()).unwrap();
    assert_eq!(files.len(), 1);
    assert!(cfg.config_dir.join("session.conf").exists());
}

#[test]
fn e2e_android_sparse_unsparse_and_multi_partition_dsu_dualboot_zip() {
    let tmp = tempfile::Builder::new()
        .prefix("andy-dsu-")
        .tempdir_in("/tmp")
        .unwrap();

    // Synthesize a valid Android sparse image (blk_sz=4096, 3 blocks: RAW + FILL + DONT_CARE)
    let blk_sz = 4096u32;
    let mut sparse = Vec::new();
    sparse.extend_from_slice(&SPARSE_HEADER_MAGIC.to_le_bytes());
    sparse.extend_from_slice(&1u16.to_le_bytes()); // major
    sparse.extend_from_slice(&0u16.to_le_bytes()); // minor
    sparse.extend_from_slice(&28u16.to_le_bytes()); // file_hdr_sz
    sparse.extend_from_slice(&12u16.to_le_bytes()); // chunk_hdr_sz
    sparse.extend_from_slice(&blk_sz.to_le_bytes());
    sparse.extend_from_slice(&3u32.to_le_bytes()); // total_blks
    sparse.extend_from_slice(&3u32.to_le_bytes()); // total_chunks
    sparse.extend_from_slice(&0u32.to_le_bytes()); // checksum

    // Chunk 1: RAW (1 block of 0xAA)
    sparse.extend_from_slice(&CHUNK_TYPE_RAW.to_le_bytes());
    sparse.extend_from_slice(&0u16.to_le_bytes());
    sparse.extend_from_slice(&1u32.to_le_bytes());
    sparse.extend_from_slice(&(12 + blk_sz).to_le_bytes());
    sparse.extend_from_slice(&vec![0xAAu8; blk_sz as usize]);

    // Chunk 2: FILL (1 block of 0xDEADBEEF)
    sparse.extend_from_slice(&CHUNK_TYPE_FILL.to_le_bytes());
    sparse.extend_from_slice(&0u16.to_le_bytes());
    sparse.extend_from_slice(&1u32.to_le_bytes());
    sparse.extend_from_slice(&(12 + 4u32).to_le_bytes());
    sparse.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    // Chunk 3: DONT_CARE (1 block of zeros)
    sparse.extend_from_slice(&CHUNK_TYPE_DONT_CARE.to_le_bytes());
    sparse.extend_from_slice(&0u16.to_le_bytes());
    sparse.extend_from_slice(&1u32.to_le_bytes());
    sparse.extend_from_slice(&12u32.to_le_bytes());

    let sys_sparse = tmp.path().join("system.img");
    let ext_raw = tmp.path().join("system_ext.img");
    let prod_raw = tmp.path().join("product.img");
    std::fs::write(&sys_sparse, &sparse).unwrap();
    std::fs::write(&ext_raw, vec![0x33u8; 4096]).unwrap();
    std::fs::write(&prod_raw, vec![0x44u8; 4096]).unwrap();

    assert!(is_android_sparse_image(&sys_sparse).unwrap());
    assert!(!is_android_sparse_image(&ext_raw).unwrap());

    let out_dir = tmp.path().join("out");
    let manifest = prepare_dsu_dualboot_package(
        &[
            ("system", sys_sparse.as_path()),
            ("system_ext", ext_raw.as_path()),
            ("product", prod_raw.as_path()),
        ],
        &out_dir,
        16,
    )
    .unwrap();

    assert!(manifest.preserves_stock_super);
    assert!(manifest.preserves_stock_userdata);
    assert_eq!(manifest.partitions.len(), 3);
    assert!(manifest.partitions[0].was_sparse);
    assert_eq!(manifest.partitions[0].raw_bytes, 3 * 4096);
    assert_eq!(manifest.total_system_bytes, 5 * 4096);
    assert!(manifest.dsu_zip_path.is_file());

    // Verify unsparsed RAW + FILL + DONT_CARE payload bytes exactly!
    let raw_sys = std::fs::read(&manifest.partitions[0].staged_path).unwrap();
    assert_eq!(raw_sys.len(), 3 * 4096);
    assert!(raw_sys[..4096].iter().all(|&b| b == 0xAA));
    assert_eq!(&raw_sys[4096..4100], &[0xDE, 0xAD, 0xBE, 0xEF]);
    assert!(raw_sys[8192..].iter().all(|&b| b == 0x00));

    // Verify ZIP PK header & EOCD footer
    let zip_bytes = std::fs::read(&manifest.dsu_zip_path).unwrap();
    assert_eq!(&zip_bytes[0..4], b"PK\x03\x04");
    assert!(zip_bytes.windows(4).any(|w| w == b"PK\x05\x06"));
}
