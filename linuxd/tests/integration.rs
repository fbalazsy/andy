use andy_linuxd::cgroup::ProcessClass;
use andy_linuxd::control::{dispatch_line_with_peer, ControlResponse, ControlServer, PeerIdentity};
use andy_linuxd::mount_ns::{self, MountConfig};
use andy_linuxd::net_creds::{
    self, DnsConfig, NetCredentials, AID_GRAPHICS, AID_INET, AID_MEDIA_RW, AID_NET_RAW,
    DEFAULT_ARCH_UID,
};
use andy_linuxd::supervisor::Supervisor;
use andy_linuxd::DaemonConfig;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn make_temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        % 1_000_000_000;
    let dir = PathBuf::from("/tmp").join(format!(
        "omd-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn send_cmd(sock: &Path, json_line: &str) -> ControlResponse {
    let mut stream = UnixStream::connect(sock).expect("connect to control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(json_line.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).unwrap();
    serde_json::from_str(&resp_line).expect("valid JSON response")
}

#[test]
fn uid_gid_spec_verification() {
    let default_creds = NetCredentials::default();
    assert_eq!(default_creds.uid, DEFAULT_ARCH_UID);
    assert_eq!(default_creds.uid, 10500);
    assert!(NetCredentials::is_netd_routable_uid(default_creds.uid));
    assert_eq!(
        default_creds.supplementary_gids,
        vec![AID_INET, AID_NET_RAW, AID_GRAPHICS, AID_MEDIA_RW]
    );
    assert!(default_creds.validate().is_ok());

    let custom = NetCredentials::with_uid_gid(10612, 10612);
    assert!(NetCredentials::is_netd_routable_uid(custom.uid));
    assert!(custom.validate().is_ok());

    let missing_inet = NetCredentials {
        uid: 10500,
        gid: 10500,
        supplementary_gids: vec![AID_GRAPHICS, AID_MEDIA_RW],
    };
    assert!(missing_inet.validate().is_err());
}

#[test]
fn atomic_resolv_conf_replaces_inode_and_leaves_no_temp_files() {
    let rootfs = make_temp_dir("resolv");

    let first = DnsConfig {
        servers: vec!["1.1.1.1".to_string(), "9.9.9.9".to_string()],
        search: vec!["wifi.local".to_string()],
    };
    let path1 = net_creds::write_resolv_conf_atomic(&rootfs, &first).unwrap();
    let ino1 = fs::metadata(&path1).unwrap().ino();
    let content1 = fs::read_to_string(&path1).unwrap();
    assert!(content1.contains("search wifi.local\n"));
    assert!(content1.contains("nameserver 1.1.1.1\n"));
    assert!(content1.contains("nameserver 9.9.9.9\n"));

    let second = DnsConfig {
        servers: vec!["100.100.100.100".to_string(), "2606:4700:4700::1111".to_string()],
        search: vec!["tailnet.ts.net".to_string()],
    };
    let path2 = net_creds::write_resolv_conf_atomic(&rootfs, &second).unwrap();
    assert_eq!(path1, path2);
    let ino2 = fs::metadata(&path2).unwrap().ino();
    assert_ne!(
        ino1, ino2,
        "atomic temp-file + rename must replace the inode rather than truncating in place"
    );

    let content2 = fs::read_to_string(&path2).unwrap();
    assert!(content2.contains("search tailnet.ts.net\n"));
    assert!(content2.contains("nameserver 100.100.100.100\n"));
    assert!(content2.contains("nameserver 2606:4700:4700::1111\n"));
    assert!(!content2.contains("1.1.1.1"));

    // Ensure no temp files remain in <rootfs>/etc.
    let entries: Vec<String> = fs::read_dir(rootfs.join("etc"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["resolv.conf"]);

    let _ = fs::remove_dir_all(&rootfs);
}

#[test]
fn control_socket_e2e_launch_focus_freeze_dns_and_clean_shutdown() {
    let base = make_temp_dir("e2e");
    let rootfs = base.join("rootfs");
    let cgroup_root = base.join("cgroup");
    let sock_path = base.join("run/linuxd.sock");
    fs::create_dir_all(&rootfs).unwrap();
    fs::create_dir_all(cgroup_root.join("top-app")).unwrap();
    // Simulate Android's AndySurfaceHost PID already inside top-app.
    fs::write(cgroup_root.join("top-app/cgroup.procs"), "7777\n").unwrap();

    let cfg = DaemonConfig {
        rootfs: rootfs.clone(),
        cgroup_root: cgroup_root.clone(),
        control_sock: sock_path.clone(),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("mesa"),
        dry_run: true,
        ..Default::default()
    };

    let mut supervisor = Supervisor::new(cfg).unwrap();
    let server = ControlServer::bind(&sock_path).unwrap();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);

    let handle = std::thread::spawn(move || server.serve(&mut supervisor, stop_clone));

    // 1. Initial status check.
    let status = send_cmd(&sock_path, r#"{"cmd":"status"}"#);
    assert!(status.ok, "status failed: {:?}", status.error);
    let data = status.data.unwrap();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["focused"], false);
    assert_eq!(data["gui_frozen"], false);
    assert_eq!(data["uid"], 10500);

    // 2. Launch a GUI child and a background child (using /bin/sleep).
    let gui_launch = send_cmd(
        &sock_path,
        r#"{"cmd":"launch","class":"gui","name":"mock-hyprland","program":"/bin/sleep","args":["30"]}"#,
    );
    assert!(gui_launch.ok, "gui launch failed: {:?}", gui_launch.error);
    let gui_pid = gui_launch.data.unwrap()["pid"].as_u64().unwrap() as u32;

    let bg_launch = send_cmd(
        &sock_path,
        r#"{"cmd":"launch","class":"background","name":"mock-sshd","program":"/bin/sleep","args":["30"]}"#,
    );
    assert!(bg_launch.ok, "bg launch failed: {:?}", bg_launch.error);
    let bg_pid = bg_launch.data.unwrap()["pid"].as_u64().unwrap() as u32;

    assert!(fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));
    assert!(fs::read_to_string(cgroup_root.join("andy/background/cgroup.procs"))
        .unwrap()
        .contains(&bg_pid.to_string()));

    // 2b. Verify ensure_session is idempotent (second call returns same PID without spawning duplicate).
    let s1 = send_cmd(
        &sock_path,
        r#"{"cmd":"ensure_session","class":"gui","name":"andy-session","program":"/bin/sleep","args":["30"]}"#,
    );
    assert!(s1.ok, "ensure_session #1 failed: {:?}", s1.error);
    let s1_pid = s1.data.unwrap()["pid"].as_u64().unwrap() as u32;
    let s2 = send_cmd(
        &sock_path,
        r#"{"cmd":"ensure_session","class":"gui","name":"andy-session","program":"/bin/sleep","args":["30"]}"#,
    );
    assert!(s2.ok, "ensure_session #2 failed: {:?}", s2.error);
    let s2_pid = s2.data.unwrap()["pid"].as_u64().unwrap() as u32;
    assert_eq!(s1_pid, s2_pid, "ensure_session must not spawn duplicate session");

    // 3. Focus: GUI PID moves to top-app alongside Android PID 7777.
    let focus_resp = send_cmd(&sock_path, r#"{"cmd":"focus"}"#);
    assert!(focus_resp.ok);
    let top_procs = fs::read_to_string(cgroup_root.join("top-app/cgroup.procs")).unwrap();
    assert!(top_procs.contains("7777"));
    assert!(top_procs.contains(&gui_pid.to_string()));
    assert!(!fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));

    // 4. Unfocus: GUI PID returns to omandy/gui, Android PID 7777 remains untouched.
    let unfocus_resp = send_cmd(&sock_path, r#"{"cmd":"unfocus"}"#);
    assert!(unfocus_resp.ok);
    let top_procs_after = fs::read_to_string(cgroup_root.join("top-app/cgroup.procs")).unwrap();
    assert!(top_procs_after.contains("7777"));
    assert!(!top_procs_after.contains(&gui_pid.to_string()));
    assert!(fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));

    // 5. Screen off freezes omandy/gui while leaving omandy/background unfrozen.
    let screen_off = send_cmd(&sock_path, r#"{"cmd":"screen_off"}"#);
    assert!(screen_off.ok);
    assert_eq!(
        fs::read_to_string(cgroup_root.join("andy/gui/cgroup.freeze"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(cgroup_root.join("andy/background/cgroup.freeze"))
            .unwrap()
            .trim(),
        "0"
    );

    // 6. Screen on thaws omandy/gui.
    let screen_on = send_cmd(&sock_path, r#"{"cmd":"screen_on"}"#);
    assert!(screen_on.ok);
    assert_eq!(
        fs::read_to_string(cgroup_root.join("andy/gui/cgroup.freeze"))
            .unwrap()
            .trim(),
        "0"
    );

    // 7. Dynamic DNS update writes <rootfs>/etc/resolv.conf atomically.
    let dns_resp = send_cmd(
        &sock_path,
        r#"{"cmd":"dns_update","servers":["1.1.1.1","8.8.8.8"],"search":["local"]}"#,
    );
    assert!(dns_resp.ok, "dns_update failed: {:?}", dns_resp.error);
    let resolv = fs::read_to_string(rootfs.join("etc/resolv.conf")).unwrap();
    assert!(resolv.contains("nameserver 1.1.1.1\n"));
    assert!(resolv.contains("nameserver 8.8.8.8\n"));
    assert!(resolv.contains("search local\n"));

    // 8. Verify invalid DNS command returns clean error without crashing server.
    let bad_dns = send_cmd(
        &sock_path,
        r#"{"cmd":"dns_update","servers":["bad-ip"]}"#,
    );
    assert!(!bad_dns.ok);

    // 9. Shutdown terminates and reaps both children and removes the control socket.
    let shut = send_cmd(&sock_path, r#"{"cmd":"shutdown"}"#);
    assert!(shut.ok);

    handle.join().unwrap().unwrap();

    // Neither child should still be alive (kill(pid, 0) must return ESRCH).
    for pid in [gui_pid, bg_pid] {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(rc, -1, "child PID {pid} should be reaped after shutdown");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
    assert!(
        !sock_path.exists(),
        "control socket should be removed cleanly on shutdown"
    );

    // Suppress unused import warning on ProcessClass if needed.
    let _ = ProcessClass::Gui;
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn real_clone_newns_private_dev_tmpfs_bind_mounts_and_pivot_root() {
    let base = make_temp_dir("mountns");
    let rootfs = base.join("arch");
    let run_dir = base.join("run");
    let phone_media = base.join("phone_media");
    let mesa_cache = base.join("mesa_cache");

    fs::create_dir_all(&rootfs).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&phone_media).unwrap();
    fs::create_dir_all(&mesa_cache).unwrap();

    fs::write(rootfs.join("omandy-rootfs-marker"), "arch-f2fs-ok\n").unwrap();
    fs::write(run_dir.join("mcp.sock.marker"), "run-ok\n").unwrap();
    fs::write(phone_media.join("DCIM.marker"), "phone-ok\n").unwrap();
    fs::write(mesa_cache.join("turnip.bin"), "mesa-ok\n").unwrap();

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");

    if pid == 0 {
        // Child: enter unprivileged user namespace so we have CAP_SYS_ADMIN for CLONE_NEWNS + pivot_root.
        let rc = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
        if rc != 0 {
            // Host kernel disallows unprivileged user namespaces; exit with sentinel 77.
            unsafe { libc::_exit(77) };
        }
        let _ = fs::write("/proc/self/setgroups", "deny");
        if fs::write("/proc/self/uid_map", format!("0 {uid} 1\n")).is_err() {
            unsafe { libc::_exit(77) };
        }
        if fs::write("/proc/self/gid_map", format!("0 {gid} 1\n")).is_err() {
            unsafe { libc::_exit(77) };
        }

        let cfg = MountConfig {
            rootfs: rootfs.clone(),
            phone_media_src: phone_media.clone(),
            mesa_cache_src: mesa_cache.clone(),
            run_andy_src: run_dir.clone(),
            pivot_root: true,
            runtime_uid: 0,
            runtime_gid: 0,
        };

        let report = match mount_ns::enter_mount_namespace(&cfg) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("enter_mount_namespace failed: {e}");
                unsafe { libc::_exit(10) };
            }
        };

        if !report.pivoted {
            eprintln!("expected pivoted == true");
            unsafe { libc::_exit(11) };
        }

        // Verify we are actually pivoted into our Arch rootfs directory!
        let checks = [
            ("/omandy-rootfs-marker", "arch-f2fs-ok\n"),
            ("/run/andy/mcp.sock.marker", "run-ok\n"),
            ("/run/omandy/mcp.sock.marker", "run-ok\n"),
            ("/home/andy/Phone/DCIM.marker", "phone-ok\n"),
            ("/var/cache/mesa_shader_cache/turnip.bin", "mesa-ok\n"),
        ];
        for (path, expected) in checks {
            match fs::read_to_string(path) {
                Ok(val) if val == expected => {}
                other => {
                    eprintln!("check failed for {path}: got {other:?}");
                    unsafe { libc::_exit(12) };
                }
            }
        }

        // Verify /dev/null works inside the private tmpfs /dev (not blocked by nodev!).
        if fs::write("/dev/null", b"ok").is_err() {
            eprintln!("write to /dev/null failed");
            unsafe { libc::_exit(13) };
        }
        if !Path::new("/dev/shm").is_dir()
            || !Path::new("/tmp/.X11-unix").is_dir()
            || !Path::new("/run/user/0").is_dir()
            || !Path::new("/proc/self/stat").exists()
        {
            eprintln!("/dev/shm, /tmp/.X11-unix, /run/user/0, or /proc missing after pivot_root");
            unsafe { libc::_exit(14) };
        }
        let xdg_mode = fs::metadata("/run/user/0").unwrap().mode() & 0o777;
        if xdg_mode != 0o700 {
            eprintln!("/run/user/0 mode is {:o}, expected 0700", xdg_mode);
            unsafe { libc::_exit(18) };
        }

        // Verify /dev mount in /proc/self/mountinfo is tmpfs and does NOT carry nodev.
        let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let dev_line = mountinfo
            .lines()
            .find(|l| l.split_whitespace().nth(4) == Some("/dev"));
        match dev_line {
            Some(line) => {
                let mount_opts = line.split_whitespace().nth(5).unwrap_or("");
                if mount_opts.split(',').any(|o| o == "nodev") {
                    eprintln!("/dev unexpectedly has nodev: {line}");
                    unsafe { libc::_exit(15) };
                }
                if !mount_opts.split(',').any(|o| o == "nosuid") {
                    eprintln!("/dev missing nosuid: {line}");
                    unsafe { libc::_exit(16) };
                }
            }
            None => {
                eprintln!("/dev mount not found in /proc/self/mountinfo");
                unsafe { libc::_exit(17) };
            }
        }

        unsafe { libc::_exit(0) };
    }

    let mut status: libc::c_int = 0;
    let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid);
    assert!(libc::WIFEXITED(status), "child terminated abnormally: {status}");
    let code = libc::WEXITSTATUS(status);
    let _ = fs::remove_dir_all(&base);
    assert_ne!(
        code, 77,
        "unprivileged user namespaces unexpectedly unavailable on this host"
    );
    assert_eq!(
        code, 0,
        "real CLONE_NEWNS + private /dev tmpfs + pivot_root test failed with exit code {code}"
    );
}

#[test]
fn cgroup_resource_tuning_applies_uclamp_and_memory_low() {
    let base = make_temp_dir("tuning");
    let gui = base.join("andy/gui");
    let bg = base.join("andy/background");
    fs::create_dir_all(&gui).unwrap();
    fs::create_dir_all(&bg).unwrap();
    fs::write(gui.join("cpu.uclamp.min"), "0.00\n").unwrap();
    fs::write(gui.join("memory.low"), "0\n").unwrap();
    fs::write(bg.join("cpu.uclamp.max"), "max\n").unwrap();

    let cfg = andy_linuxd::cgroup::CgroupConfig {
        cgroup_root: base.clone(),
        ..Default::default()
    };
    let _mgr = andy_linuxd::cgroup::CgroupManager::init(cfg).unwrap();

    assert_eq!(fs::read_to_string(gui.join("cpu.uclamp.min")).unwrap().trim(), "25.00");
    assert_eq!(fs::read_to_string(gui.join("memory.low")).unwrap().trim(), "268435456");
    assert_eq!(fs::read_to_string(bg.join("cpu.uclamp.max")).unwrap().trim(), "40.00");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn control_server_eventfd_wakeup_exits_without_polling() {
    let base = make_temp_dir("wake");
    let cfg = DaemonConfig {
        rootfs: base.join("rootfs"),
        cgroup_root: base.join("cgroup"),
        control_sock: base.join("run/linuxd.sock"),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("mesa"),
        dry_run: true,
        ..Default::default()
    };
    fs::create_dir_all(&cfg.rootfs).unwrap();

    let mut supervisor = Supervisor::new(cfg.clone()).unwrap();
    let server = ControlServer::bind(&cfg.control_sock).unwrap();
    let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(wake_fd >= 0);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_flag);
    let handle = std::thread::spawn(move || server.serve_with_wake_fd(&mut supervisor, &stop_bg, Some(wake_fd)));

    // Give poll(-1) a moment to enter kernel sleep, then trigger eventfd + stop_flag.
    std::thread::sleep(Duration::from_millis(20));
    let t0 = std::time::Instant::now();
    stop_flag.store(true, std::sync::atomic::Ordering::Release);
    let one: u64 = 1;
    unsafe {
        let _ = libc::write(wake_fd, (&one as *const u64).cast::<libc::c_void>(), 8);
    }

    handle.join().unwrap().unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "eventfd wakeup took too long: {:?}",
        t0.elapsed()
    );
    unsafe { libc::close(wake_fd) };
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn persistent_shared_mount_namespace_shares_dev_shm_and_tmp_across_processes() {
    let base = make_temp_dir("shared-mntns");
    let rootfs = base.join("arch");
    let run_dir = base.join("run");
    fs::create_dir_all(rootfs.join("home/andy")).unwrap();
    fs::create_dir_all(&run_dir).unwrap();

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            unsafe { libc::_exit(77) };
        }
        let _ = fs::write("/proc/self/setgroups", "deny");
        if fs::write("/proc/self/uid_map", format!("0 {uid} 1\n")).is_err()
            || fs::write("/proc/self/gid_map", format!("0 {gid} 1\n")).is_err()
        {
            unsafe { libc::_exit(77) };
        }

        let cfg = MountConfig {
            rootfs: rootfs.clone(),
            phone_media_src: base.join("media"),
            mesa_cache_src: base.join("mesa"),
            run_andy_src: run_dir.clone(),
            pivot_root: true,
            runtime_uid: 0,
            runtime_gid: 0,
        };
        let ns_fd = match mount_ns::create_persistent_mount_namespace(&cfg) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("create_persistent_mount_namespace failed: {e}");
                unsafe { libc::_exit(10) };
            }
        };

        // Process A joins shared container namespace and writes to /dev/shm and /tmp.
        let p1 = unsafe { libc::fork() };
        if p1 == 0 {
            if mount_ns::join_mount_namespace(ns_fd).is_err() {
                unsafe { libc::_exit(11) };
            }
            if fs::write("/dev/shm/wl-shared-buf", "zero-copy-shm").is_err()
                || fs::write("/tmp/.X11-unix/X0.marker", "xwayland-shared").is_err()
            {
                unsafe { libc::_exit(12) };
            }
            unsafe { libc::_exit(0) };
        }
        let mut st1 = 0;
        unsafe { libc::waitpid(p1, &mut st1, 0) };
        if !libc::WIFEXITED(st1) || libc::WEXITSTATUS(st1) != 0 {
            unsafe { libc::_exit(13) };
        }

        // Process B joins the SAME shared container namespace and reads both tmpfs files!
        let p2 = unsafe { libc::fork() };
        if p2 == 0 {
            if mount_ns::join_mount_namespace(ns_fd).is_err() {
                unsafe { libc::_exit(14) };
            }
            let shm_ok = fs::read_to_string("/dev/shm/wl-shared-buf").ok().as_deref()
                == Some("zero-copy-shm");
            let tmp_ok = fs::read_to_string("/tmp/.X11-unix/X0.marker").ok().as_deref()
                == Some("xwayland-shared");
            unsafe { libc::_exit(if shm_ok && tmp_ok { 0 } else { 15 }) };
        }
        let mut st2 = 0;
        unsafe { libc::waitpid(p2, &mut st2, 0) };
        unsafe { libc::close(ns_fd) };
        if !libc::WIFEXITED(st2) || libc::WEXITSTATUS(st2) != 0 {
            unsafe { libc::_exit(16) };
        }

        // Verify /tmp was RAM tmpfs and NEVER touched underlying F2FS <rootfs>/tmp!
        if rootfs.join("tmp/.X11-unix/X0.marker").exists() {
            unsafe { libc::_exit(17) };
        }
        unsafe { libc::_exit(0) };
    }

    let mut status = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
    let _ = fs::remove_dir_all(&base);
    assert!(libc::WIFEXITED(status));
    let code = libc::WEXITSTATUS(status);
    assert_ne!(code, 77);
    assert_eq!(code, 0, "shared mount namespace test failed with code {code}");
}

#[test]
fn peer_cred_authorization_blocks_unprivileged_arch_uid_from_shutdown_and_focus_spoofing() {
    let base = make_temp_dir("peercred");
    let mut cfg = DaemonConfig {
        rootfs: base.join("rootfs"),
        cgroup_root: base.join("cgroup"),
        control_sock: base.join("run/linuxd.sock"),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("mesa"),
        dry_run: true,
        ..Default::default()
    };
    fs::create_dir_all(&cfg.rootfs).unwrap();
    let mut sup = Supervisor::new(cfg.clone()).unwrap();
    // Test production authorization by flipping dry_run off on a supervisor config check:
    cfg.dry_run = false;
    let mut prod_sup = Supervisor::new(cfg).unwrap();

    let arch_peer = PeerIdentity {
        uid: 10500,
        gid: 10500,
        pid: 4242,
    };
    let host_app_peer = PeerIdentity {
        uid: 10180,
        gid: 10180,
        pid: 3131,
    };
    let root_peer = PeerIdentity {
        uid: 0,
        gid: 0,
        pid: 1,
    };

    // Unprivileged Arch UID (10500) cannot shut down linuxd or spoof focus/screen_off:
    let shut_arch = dispatch_line_with_peer(&mut prod_sup, r#"{"cmd":"shutdown"}"#, Some(arch_peer));
    assert!(!shut_arch.ok);
    let focus_arch = dispatch_line_with_peer(&mut prod_sup, r#"{"cmd":"focus"}"#, Some(arch_peer));
    assert!(!focus_arch.ok);

    // Host Android SurfaceHost app UID (10180) CAN send focus, but CANNOT shut down root linuxd:
    let focus_host = dispatch_line_with_peer(&mut prod_sup, r#"{"cmd":"focus"}"#, Some(host_app_peer));
    assert!(focus_host.ok);
    let shut_host = dispatch_line_with_peer(&mut prod_sup, r#"{"cmd":"shutdown"}"#, Some(host_app_peer));
    assert!(!shut_host.ok);

    // Path traversal or relative program path is blocked even for root:
    let traversal = dispatch_line_with_peer(
        &mut sup,
        r#"{"cmd":"launch","program":"/usr/bin/../../etc/shadow"}"#,
        Some(root_peer),
    );
    assert!(!traversal.ok);

    // Root peer CAN shut down linuxd:
    let shut_root = dispatch_line_with_peer(&mut prod_sup, r#"{"cmd":"shutdown"}"#, Some(root_peer));
    assert!(shut_root.ok);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn zero_adb_bootstrap_extracts_tarball_and_populates_arch_identity_and_pacman() {
    let base = make_temp_dir("bootstrap");
    let src_tree = base.join("src_rootfs");
    let rootfs = base.join("arch");
    let tarball = base.join("ArchLinuxARM-aarch64-latest.tar.gz");
    fs::create_dir_all(src_tree.join("etc")).unwrap();
    fs::create_dir_all(src_tree.join("usr/local/bin")).unwrap();
    fs::write(src_tree.join("etc/arch-release"), "Arch Linux ARM\n").unwrap();
    fs::write(src_tree.join("usr/local/bin/andy-session"), "#!/bin/sh\n").unwrap();

    let status = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(&src_tree)
        .arg(".")
        .status()
        .unwrap();
    assert!(status.success());

    let cfg = DaemonConfig {
        rootfs: rootfs.clone(),
        cgroup_root: base.join("cgroup"),
        control_sock: base.join("run/linuxd.sock"),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("cache/mesa"),
        dry_run: true,
        ..Default::default()
    };
    fs::create_dir_all(&rootfs).unwrap();
    let mut sup = Supervisor::new(cfg).unwrap();
    assert!(!sup.is_rootfs_ready());

    // Unprivileged Arch UID (10500) must be blocked from calling bootstrap in production mode:
    let res = sup
        .bootstrap_rootfs(Some(tarball.to_str().unwrap()))
        .unwrap();
    assert_eq!(res["bootstrapped"], true);
    assert!(sup.is_rootfs_ready());
    assert!(fs::read_to_string(rootfs.join("etc/pacman.conf"))
        .unwrap()
        .contains("DisableSandbox"));
    assert!(fs::read_to_string(rootfs.join("etc/group"))
        .unwrap()
        .contains("aid_inet:x:3003:andy"));
    assert!(fs::read_to_string(rootfs.join("etc/passwd"))
        .unwrap()
        .contains("andy:x:10500:10500:"));

    // Second call is idempotent (already_ready == true):
    let res2 = sup
        .bootstrap_rootfs(Some(tarball.to_str().unwrap()))
        .unwrap();
    assert_eq!(res2["already_ready"], true);

    let _ = fs::remove_dir_all(&base);
}
