use andy_kernel::hardware::{
    compute_optimal_display_scale, CpuCoreInfo, CpuTopology, GpuBackendKind, HardwareCapabilities,
};
use andy_kernel::kernel_fs::{
    build_erofs_overlay_plan, filesystem_magic, prefetch_cold_start_files,
    recommended_f2fs_option, should_compress_f2fs_path, try_enable_f2fs_compression,
    F2fsCompOption, F2fsCompressAlgo,
};
use andy_kernel::kernel_gpu::DmabufSwapchainPool;
use andy_kernel::kernel_mm::{
    parse_reclaimable_anon_vmas, PsiEpollMonitor, ThpArena,
};
use andy_kernel::kernel_netlink::{
    encode_thermal_genl_payload, parse_thermal_genl_payload, tune_interactive_tcp_socket,
    THERMAL_GENL_EVENT_TZ_TRIP_UP,
};
use andy_kernel::kernel_sched::{
    apply_sched_profile, get_ioprio, get_sched_attr, profile_for_role, set_cpu_affinity,
    set_ioprio, ThreadRole, IOPRIO_CLASS_BE,
};
use andy_kernel::mesh_fabric::{
    plan_pocket_pc_dock, BtHidPowerProfile, DeviceRole, InternalScreenPolicy, MeshClipboardEntry,
    MeshFabric, MeshWorkload, PeerCapability, PeerNodeManifest, PocketPcInputs,
};
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn phone_agnostic_cpu_topology_classifies_any_soc_without_hardcoding() {
    // 1. Snapdragon 8+ Gen 1 (4+3+1)
    let sm8475 = CpuTopology::classify_cores(vec![
        CpuCoreInfo { cpu_id: 0, capacity: 410, max_freq_khz: 2016000 },
        CpuCoreInfo { cpu_id: 1, capacity: 410, max_freq_khz: 2016000 },
        CpuCoreInfo { cpu_id: 2, capacity: 410, max_freq_khz: 2016000 },
        CpuCoreInfo { cpu_id: 3, capacity: 410, max_freq_khz: 2016000 },
        CpuCoreInfo { cpu_id: 4, capacity: 820, max_freq_khz: 2745600 },
        CpuCoreInfo { cpu_id: 5, capacity: 820, max_freq_khz: 2745600 },
        CpuCoreInfo { cpu_id: 6, capacity: 820, max_freq_khz: 2745600 },
        CpuCoreInfo { cpu_id: 7, capacity: 1024, max_freq_khz: 3187200 },
    ]);
    assert_eq!(CpuTopology::format_cpuset(&sm8475.efficiency_cpus), "0-3");
    assert_eq!(CpuTopology::format_cpuset(&sm8475.performance_cpus), "4-7");
    assert_eq!(CpuTopology::format_cpuset(&sm8475.prime_cpus), "7");

    // 2. Snapdragon 8 Elite (2 prime + 6 performance, dual cluster!)
    let elite = CpuTopology::classify_cores(vec![
        CpuCoreInfo { cpu_id: 0, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 1, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 2, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 3, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 4, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 5, capacity: 760, max_freq_khz: 3530000 },
        CpuCoreInfo { cpu_id: 6, capacity: 1024, max_freq_khz: 4320000 },
        CpuCoreInfo { cpu_id: 7, capacity: 1024, max_freq_khz: 4320000 },
    ]);
    assert_eq!(CpuTopology::format_cpuset(&elite.efficiency_cpus), "0-5");
    assert_eq!(CpuTopology::format_cpuset(&elite.prime_cpus), "6-7");

    // 3. Phone-agnostic display scaling (omamobile-independent)
    let d1 = compute_optimal_display_scale(1080, 2412, 394, false);
    assert_eq!(d1.scale, 2.25);
    let d_4k = compute_optimal_display_scale(3840, 2160, 163, true);
    assert_eq!(d_4k.scale, 1.0);
    assert_eq!((d_4k.logical_width, d_4k.logical_height), (3840, 2160));
    let d_qhd = compute_optimal_display_scale(1440, 3120, 512, false);
    assert_eq!(d_qhd.scale, 3.0);

    // 4. Mock dev/sys/proc GPU discovery across Qualcomm vs DRM render node
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("dev/dri")).unwrap();
    fs::write(dir.path().join("dev/dri/renderD128"), b"").unwrap();
    fs::create_dir_all(dir.path().join("sys/devices/system/cpu/cpu0")).unwrap();
    fs::create_dir_all(dir.path().join("proc/pressure")).unwrap();
    fs::write(dir.path().join("proc/pressure/memory"), b"some avg10=0.00\n").unwrap();
    let caps = HardwareCapabilities::discover_from_roots(
        &dir.path().join("dev"),
        &dir.path().join("sys"),
        &dir.path().join("proc"),
    );
    assert_eq!(
        caps.gpu_backend,
        GpuBackendKind::DrmRenderNode {
            node: "/dev/dri/renderD128".into()
        }
    );
    assert!(caps.has_psi_memory);
}

#[test]
fn live_linux_syscalls_sched_ioprio_thp_fadvise_netlink_and_tcp_tuning() {
    // 1. Live SYS_sched_getattr + apply_sched_profile (BackgroundBuildOrAgent) + ioprio + affinity
    let topo = CpuTopology::discover_live();
    assert!(topo.total_cores >= 1);
    let attr = get_sched_attr(0).expect("live SYS_sched_getattr");
    assert_eq!(attr.size, 56);

    let bg = profile_for_role(ThreadRole::BackgroundBuildOrAgent, &topo);
    let applied = apply_sched_profile(0, &bg).expect("live SYS_sched_setattr");
    assert_eq!(applied.size, 56);
    set_ioprio(0, IOPRIO_CLASS_BE, 4).expect("live SYS_ioprio_set");
    let (cls, lvl) = get_ioprio(0).expect("live SYS_ioprio_get");
    assert_eq!((cls, lvl), (IOPRIO_CLASS_BE, 4));
    set_cpu_affinity(0, &topo.efficiency_cpus).expect("live sched_setaffinity");

    // 2. Live THP MADV_HUGEPAGE + MADV_PAGEOUT + /proc/self/maps VMA parser
    let mut arena = ThpArena::allocate(2 * 1024 * 1024, true).expect("THP arena");
    let last = arena.len() - 1;
    arena.as_mut_slice()[0] = 0xAB;
    arena.as_mut_slice()[last] = 0xCD;
    arena.reclaim_to_zram().expect("MADV_PAGEOUT");

    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    let vmas = parse_reclaimable_anon_vmas(&maps, 4096);
    assert!(!vmas.is_empty(), "current process must have reclaimable anon VMAs");

    // Live PSI epoll trigger check if kernel exposes /proc/pressure/memory
    if Path::new("/proc/pressure/memory").exists() {
        if let Ok(mon) = PsiEpollMonitor::open(Path::new("/proc/pressure/memory"), "some", 500_000, 1_000_000) {
            let _ = mon.wait_event(1).expect("epoll_wait on PSI");
        }
    }

    // 3. F2FS compression policy + safe non-F2FS fallback + parallel posix_fadvise + EROFS plan
    assert!(!should_compress_f2fs_path(Path::new("photo.png")));
    assert_eq!(
        recommended_f2fs_option(Path::new("usr/lib/libvulkan_freedreno.so")),
        Some(F2fsCompOption {
            algorithm: F2fsCompressAlgo::Lz4 as u8,
            log_cluster_size: 2
        })
    );
    assert_eq!(
        recommended_f2fs_option(Path::new("usr/share/doc/readme.txt")),
        Some(F2fsCompOption {
            algorithm: F2fsCompressAlgo::Zstd as u8,
            log_cluster_size: 2
        })
    );

    let dir = tempdir().unwrap();
    let f1 = dir.path().join("test.so");
    fs::write(&f1, vec![0x11u8; 65536]).unwrap();
    let _magic = filesystem_magic(dir.path()).expect("statfs magic");
    let _ = try_enable_f2fs_compression(
        &f1,
        F2fsCompOption {
            algorithm: F2fsCompressAlgo::Lz4 as u8,
            log_cluster_size: 2,
        },
    )
    .expect("graceful non-F2FS fallback");
    let pf = prefetch_cold_start_files(&[f1]);
    assert_eq!(pf.files_prefetched, 1);
    assert_eq!(pf.total_bytes_advised, 65536);

    let erofs = build_erofs_overlay_plan(&dir.path().join("erofs-root")).unwrap();
    assert!(erofs.overlay_mount_opts.contains("metacopy=on"));

    // 4. Thermal Generic Netlink round-trip + live TCP socket FQ_CODEL low-latency tuning
    let genl = encode_thermal_genl_payload(THERMAL_GENL_EVENT_TZ_TRIP_UP, 7, 2, 46_500);
    let parsed = parse_thermal_genl_payload(&genl).expect("parse thermal genl");
    assert_eq!(parsed.kind, "trip_up");
    assert_eq!(parsed.zone_id, 7);
    assert_eq!(parsed.temp_mc, 46_500);

    let sock = TcpListener::bind("127.0.0.1:0").unwrap();
    tune_interactive_tcp_socket(sock.as_raw_fd()).expect("TCP_NODELAY/SO_PRIORITY");

    // 5. DMA-BUF swapchain pool zero-alloc reuse (triple-buffered pipeline: 2 frames in flight)
    let mut pool = DmabufSwapchainPool::new(3, 1080, 2412, 4);
    let mut in_flight = std::collections::VecDeque::new();
    for seq in 1..=100u64 {
        if in_flight.len() == 3 {
            let done = in_flight.pop_front().unwrap();
            pool.release_on_fence_signaled(done);
        }
        let id = pool.acquire_slot(seq).unwrap();
        pool.mark_presented(id);
        in_flight.push_back(id);
    }
    assert_eq!(pool.kernel_allocations(), 3);
    assert_eq!(pool.pool_reuses(), 97);
}

#[test]
fn seamless_n_device_omarchy_omandy_mesh_and_pocket_pc_usbc_bt_hid() {
    let phone = PeerNodeManifest {
        node_id: "phone-a".into(),
        role: DeviceRole::Phone,
        arch: "aarch64".into(),
        cpu_cores: 8,
        ram_gb: 12,
        battery_percent: Some(82),
        on_ac_power: false,
        idle_score: 0.7,
        tailscale_addr: "100.64.0.10".into(),
        capabilities: BTreeSet::from([
            PeerCapability::ComputeBuild,
            PeerCapability::GpuVulkan,
            PeerCapability::TelephonyVoLte,
            PeerCapability::BankingTee,
            PeerCapability::Camera2PipeWire,
            PeerCapability::UsbCDockHost,
        ]),
    };
    let workstation = PeerNodeManifest {
        node_id: "workstation".into(),
        role: DeviceRole::Desktop,
        arch: "aarch64".into(),
        cpu_cores: 14,
        ram_gb: 48,
        battery_percent: None,
        on_ac_power: true,
        idle_score: 0.9,
        tailscale_addr: "100.64.0.1".into(),
        capabilities: BTreeSet::from([
            PeerCapability::ComputeBuild,
            PeerCapability::GpuVulkan,
            PeerCapability::DisplaySink,
        ]),
    };

    let mut mesh = MeshFabric::new(phone);
    mesh.upsert_peer(workstation);
    assert_eq!(mesh.peer_count(), 2);

    // Heavy builds offload to workstation; banking/TEE/camera route seamlessly to phone!
    assert_eq!(
        mesh.route_workload(MeshWorkload::HeavyBuildOrLlm).unwrap().node_id,
        "workstation"
    );
    assert_eq!(
        mesh.route_workload(MeshWorkload::StagePaymentInBankingTee)
            .unwrap()
            .node_id,
        "phone-a"
    );
    assert_eq!(
        mesh.route_workload(MeshWorkload::RemoteStockCameraWebcam)
            .unwrap()
            .node_id,
        "phone-a"
    );
    assert_eq!(
        mesh.route_workload(MeshWorkload::ExtendDesktopDisplay)
            .unwrap()
            .node_id,
        "workstation"
    );

    // Mesh clipboard: blocks EXTRA_IS_SENSITIVE, deduplicates loops, resolves via Lamport clock
    assert!(mesh
        .ingest_clipboard(MeshClipboardEntry {
            lamport_ts: 1,
            origin_node: "phone-a".into(),
            mime_type: "text/plain".into(),
            sha256: "sec".into(),
            payload_preview: "secret".into(),
            is_sensitive: true,
        })
        .is_err());

    assert!(mesh
        .ingest_clipboard(MeshClipboardEntry {
            lamport_ts: 5,
            origin_node: "workstation".into(),
            mime_type: "text/plain".into(),
            sha256: "abc123".into(),
            payload_preview: "hello mesh".into(),
            is_sensitive: false,
        })
        .unwrap());
    // Duplicate digest ignored (no echo loop)
    assert!(!mesh
        .ingest_clipboard(MeshClipboardEntry {
            lamport_ts: 6,
            origin_node: "phone-a".into(),
            mime_type: "text/plain".into(),
            sha256: "abc123".into(),
            payload_preview: "hello mesh".into(),
            is_sensitive: false,
        })
        .unwrap());

    // Pocket-PC USB-C 4K + Bluetooth mouse/keyboard docking plan (battery-optimized!)
    let topo = CpuTopology::classify_cores(vec![
        CpuCoreInfo { cpu_id: 0, capacity: 400, max_freq_khz: 2000000 },
        CpuCoreInfo { cpu_id: 1, capacity: 400, max_freq_khz: 2000000 },
        CpuCoreInfo { cpu_id: 2, capacity: 800, max_freq_khz: 2800000 },
        CpuCoreInfo { cpu_id: 3, capacity: 1024, max_freq_khz: 3200000 },
    ]);

    // Case A: USB-C 4K + BT mouse & keyboard on phone battery -> phone OLED turns OFF (saves ~1.5W!), proactive ZRAM reclaim ON!
    let docked_bt = plan_pocket_pc_dock(
        &topo,
        &PocketPcInputs {
            external_width: 3840,
            external_height: 2160,
            external_dpi: 163,
            external_hz: 60,
            usb_pd_charging: false,
            battery_percent: 65,
            bt_mouse_connected: true,
            bt_keyboard_connected: true,
            usb_hid_connected: false,
            idle_ms: 200,
        },
    );
    assert_eq!(docked_bt.internal_screen, InternalScreenPolicy::OffPowerSaving);
    assert_eq!(docked_bt.bt_hid_profile, BtHidPowerProfile::ActiveLowLatency);
    assert_eq!(docked_bt.estimated_oled_mw_saved, 1500);
    assert!(docked_bt.proactive_zram_reclaim);
    assert_eq!(docked_bt.compositor_cpuset, "2-3");
    assert_eq!(docked_bt.background_cpuset, "0-1");

    // Case B: USB-C 4K with BT keyboard ONLY (no mouse) + idle 3s -> OLED switches to Precision Touchpad & BT enters SniffPowerSave!
    let docked_trackpad = plan_pocket_pc_dock(
        &topo,
        &PocketPcInputs {
            external_width: 3840,
            external_height: 2160,
            external_dpi: 163,
            external_hz: 60,
            usb_pd_charging: true,
            battery_percent: 90,
            bt_mouse_connected: false,
            bt_keyboard_connected: true,
            usb_hid_connected: false,
            idle_ms: 3000,
        },
    );
    assert_eq!(
        docked_trackpad.internal_screen,
        InternalScreenPolicy::PrecisionTouchpadMode
    );
    assert_eq!(
        docked_trackpad.bt_hid_profile,
        BtHidPowerProfile::SniffPowerSave
    );
}

#[test]
fn live_kernel_power_sealed_memfd_copy_file_range_so_peercred_and_ricing_agnostic_themes() {
    use andy_kernel::kernel_cred::get_unix_peer_cred;
    use andy_kernel::kernel_power::{
        apply_cgroup_memory_budget, get_timer_slack_ns, read_self_wakeup_stats, set_timer_slack_ns,
        CgroupMemoryBudget, TIMER_SLACK_BACKGROUND_NS, TIMER_SLACK_INTERACTIVE_NS,
    };
    use andy_kernel::kernel_zerocopy::{
        copy_file_zero_copy, create_sealed_memfd, verify_memfd_immutable,
    };
    use andy_kernel::theme_contract::{ColorMode, ThemeTokens};
    use std::os::unix::net::UnixStream;

    // 1. Live prctl(PR_SET_TIMERSLACK) + /proc/self/status wakeup audit + cgroup memory budget
    set_timer_slack_ns(TIMER_SLACK_BACKGROUND_NS).expect("set 50ms background timer slack");
    assert_eq!(get_timer_slack_ns().unwrap(), TIMER_SLACK_BACKGROUND_NS);
    set_timer_slack_ns(TIMER_SLACK_INTERACTIVE_NS).expect("restore 50us interactive slack");
    let st = read_self_wakeup_stats().expect("read /proc/self/status");
    assert_eq!(st.pid, std::process::id());
    assert!(st.vm_rss_kib > 0);

    let dir = tempdir().unwrap();
    apply_cgroup_memory_budget(
        &dir.path().join("cg-gui"),
        CgroupMemoryBudget {
            min_bytes: Some(128 * 1024 * 1024),
            low_bytes: Some(512 * 1024 * 1024),
            high_bytes: None,
        },
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("cg-gui/memory.min")).unwrap().trim(),
        "134217728"
    );

    // 2. Live sealed immutable memfd + kernel copy_file_range(2)
    let fd = create_sealed_memfd("andy-pdf", b"%PDF-1.7-immutable").unwrap();
    assert!(verify_memfd_immutable(fd.as_raw_fd()).unwrap());

    let src = dir.path().join("a.bin");
    let dst = dir.path().join("b.bin");
    fs::write(&src, vec![0x5Au8; 128 * 1024]).unwrap();
    assert_eq!(copy_file_zero_copy(&src, &dst).unwrap(), 128 * 1024);
    assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());

    // 3. Live SO_PEERCRED kernel identity over AF_UNIX
    let (s1, _s2) = UnixStream::pair().unwrap();
    let cred = get_unix_peer_cred(s1.as_raw_fd()).expect("live SO_PEERCRED");
    assert_eq!(cred.pid, std::process::id() as i32);

    // 4. Ricing-agnostic ThemeTokens (Omarchy colors.toml adapter + XDG Portal adapter)
    let omarchy_toml = r##"
        background = "#1a1b26"
        foreground = "#c0caf5"
        accent = "#7aa2f7"
        color1 = "#f7768e"
        color2 = "#9ece6a"
    "##;
    let t_om = ThemeTokens::from_omarchy_colors_toml("tokyo-night", omarchy_toml);
    assert_eq!(t_om.mode, ColorMode::Dark);
    assert_eq!(t_om.accent, "#7aa2f7");

    let t_xdg = ThemeTokens::from_xdg_portal(2, Some((0.2, 0.5, 0.9)));
    assert_eq!(t_xdg.mode, ColorMode::Light);
    assert_eq!(t_xdg.accent, "#3380e6");
}

#[test]
fn single_epoll_kernel_event_reactor_zero_polling_wakeup() {
    use andy_kernel::reactor::{EventFdSignal, KernelEventReactor};
    let reactor = KernelEventReactor::new().unwrap();
    let dock_sig = EventFdSignal::new().unwrap();
    let thermal_sig = EventFdSignal::new().unwrap();
    reactor
        .register_fd(dock_sig.raw_fd(), libc::EPOLLIN as u32, 101)
        .unwrap();
    reactor
        .register_fd(thermal_sig.raw_fd(), libc::EPOLLIN as u32, 202)
        .unwrap();

    let mut events = Vec::new();
    // Idle: 0 events, returns cleanly without busy-spinning
    assert_eq!(reactor.wait(&mut events, 8, 1).unwrap(), 0);

    // Fire dock signal -> reactor wakes immediately with exact token 101
    dock_sig.notify().unwrap();
    assert_eq!(reactor.wait(&mut events, 8, 100).unwrap(), 1);
    assert_eq!(events[0].token, 101);
    assert_eq!(dock_sig.drain(), 1);
}

#[tokio::test]
async fn live_ed25519_authenticated_andy_mesh_server_and_client() {
    use andy_kernel::mesh_transport::{MeshPeerClient, MeshPeerServer};
    use ed25519_compact::KeyPair;
    use std::collections::HashMap;

    let phone_kp = KeyPair::generate();
    let rogue_kp = KeyPair::generate();

    let workstation_manifest = PeerNodeManifest {
        node_id: "workstation".into(),
        role: DeviceRole::Desktop,
        arch: "aarch64".into(),
        cpu_cores: 14,
        ram_gb: 48,
        battery_percent: None,
        on_ac_power: true,
        idle_score: 0.9,
        tailscale_addr: "127.0.0.1".into(),
        capabilities: BTreeSet::from([
            PeerCapability::ComputeBuild,
            PeerCapability::GpuVulkan,
            PeerCapability::DisplaySink,
        ]),
    };
    let phone_manifest = PeerNodeManifest {
        node_id: "andy-phone-1".into(),
        role: DeviceRole::Phone,
        arch: "aarch64".into(),
        cpu_cores: 8,
        ram_gb: 12,
        battery_percent: Some(85),
        on_ac_power: false,
        idle_score: 0.8,
        tailscale_addr: "127.0.0.1".into(),
        capabilities: BTreeSet::from([
            PeerCapability::TelephonyVoLte,
            PeerCapability::BankingTee,
            PeerCapability::Camera2PipeWire,
            PeerCapability::UsbCDockHost,
        ]),
    };

    let mut auth_peers = HashMap::new();
    auth_peers.insert("andy-phone-1".to_string(), phone_kp.pk);

    let srv = MeshPeerServer::start("127.0.0.1:0", workstation_manifest, auth_peers)
        .await
        .unwrap();

    // 1. Rogue peer with wrong Ed25519 key is REJECTED
    assert!(
        MeshPeerClient::connect(srv.addr(), phone_manifest.clone(), &rogue_kp)
            .await
            .is_err()
    );

    // 2. Authorized phone authenticates cleanly over live TCP_NODELAY socket
    let mut client = MeshPeerClient::connect(srv.addr(), phone_manifest, &phone_kp)
        .await
        .expect("authenticated mesh client");
    assert_eq!(client.server_manifest.node_id, "workstation");
    assert_eq!(client.ping(77).await.unwrap(), 77);

    // 3. Live workload routing across the 2 connected peers
    assert_eq!(
        client.query_route("build").await.unwrap().as_deref(),
        Some("workstation")
    );
    assert_eq!(
        client.query_route("payment").await.unwrap().as_deref(),
        Some("andy-phone-1")
    );

    // 4. Live clipboard gossip: normal accepted, EXTRA_IS_SENSITIVE hard-blocked on wire!
    let (ok1, _) = client
        .gossip_clipboard(MeshClipboardEntry {
            lamport_ts: 10,
            origin_node: "andy-phone-1".into(),
            mime_type: "text/plain".into(),
            sha256: "deadbeef".into(),
            payload_preview: "hello from phone".into(),
            is_sensitive: false,
        })
        .await
        .unwrap();
    assert!(ok1);

    let (ok_sec, reason) = client
        .gossip_clipboard(MeshClipboardEntry {
            lamport_ts: 11,
            origin_node: "andy-phone-1".into(),
            mime_type: "text/plain".into(),
            sha256: "secret99".into(),
            payload_preview: "password".into(),
            is_sensitive: true,
        })
        .await
        .unwrap();
    assert!(!ok_sec);
    assert!(reason.unwrap().contains("EXTRA_IS_SENSITIVE"));

    srv.stop().await;
}
