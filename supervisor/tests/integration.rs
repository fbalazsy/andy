use andy_supervisor::control::{dispatch, ControlServer, PeerIdentity, PeerPolicy};
use andy_supervisor::mount_ns::{self, MountConfig};
use andy_supervisor::net_creds::{
    self, DnsConfig, NetCredentials, AID_GRAPHICS, AID_INET, AID_MEDIA_RW, AID_NET_RAW,
    DEFAULT_ARCH_UID,
};
use andy_supervisor::supervisor::Supervisor;
use andy_supervisor::varlink::{self, Call, Reply};
use andy_supervisor::DaemonConfig;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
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

/// One Varlink call on a fresh connection; returns the reply object.
fn call(sock: &Path, method: &str, parameters: Value) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect to control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut msg = serde_json::to_vec(&json!({ "method": method, "parameters": parameters })).unwrap();
    msg.push(0);
    stream.write_all(&msg).unwrap();
    let mut reader = BufReader::new(stream);
    let reply = varlink::read_message(&mut reader).unwrap().expect("reply");
    serde_json::from_slice(&reply).expect("valid JSON reply")
}

fn is_ok(reply: &Value) -> bool {
    reply.get("error").is_none()
}

fn gui_session(program: &str) -> Value {
    json!({ "spec": { "program": program, "args": ["30"], "class": "gui", "name": "andy-session" } })
}

fn local_call(method: &str, parameters: Value) -> Call {
    serde_json::from_value(json!({ "method": method, "parameters": parameters })).unwrap()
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
    let sock_path = base.join("run/org.andy.Supervisor");
    fs::create_dir_all(&rootfs).unwrap();
    fs::create_dir_all(cgroup_root.join("top-app")).unwrap();
    // Simulate the AndySurface activity already inside top-app.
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
    let status = call(&sock_path, "org.andy.Supervisor.GetStatus", json!({}));
    assert!(is_ok(&status), "GetStatus failed: {status}");
    let st = &status["parameters"]["status"];
    assert_eq!(st["focused"], false);
    assert_eq!(st["guiFrozen"], false);
    assert_eq!(st["uid"], 10500);
    assert_eq!(st["children"], 0);

    // 1b. Service introspection.
    let info = call(&sock_path, "org.varlink.service.GetInfo", json!({}));
    assert_eq!(
        info["parameters"]["interfaces"],
        json!(["org.varlink.service", "org.andy.Supervisor"])
    );
    let idl = call(
        &sock_path,
        "org.varlink.service.GetInterfaceDescription",
        json!({ "interface": "org.andy.Supervisor" }),
    );
    assert!(idl["parameters"]["description"]
        .as_str()
        .unwrap()
        .contains("interface org.andy.Supervisor"));
    let unknown = call(&sock_path, "org.andy.Supervisor.RestartSession", json!({}));
    assert_eq!(unknown["error"], "org.varlink.service.MethodNotFound");

    // 2. Launch a GUI child and a background child (using /bin/sleep).
    let gui_launch = call(
        &sock_path,
        "org.andy.Supervisor.Launch",
        json!({ "spec": { "program": "/bin/sleep", "args": ["30"], "class": "gui", "name": "mock-hyprland" } }),
    );
    assert!(is_ok(&gui_launch), "gui launch failed: {gui_launch}");
    let gui_pid = gui_launch["parameters"]["process"]["pid"].as_u64().unwrap() as u32;

    let bg_launch = call(
        &sock_path,
        "org.andy.Supervisor.Launch",
        json!({ "spec": { "program": "/bin/sleep", "args": ["30"], "class": "background", "name": "mock-sshd" } }),
    );
    assert!(is_ok(&bg_launch), "bg launch failed: {bg_launch}");
    let bg_pid = bg_launch["parameters"]["process"]["pid"].as_u64().unwrap() as u32;

    assert!(fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));
    assert!(fs::read_to_string(cgroup_root.join("andy/background/cgroup.procs"))
        .unwrap()
        .contains(&bg_pid.to_string()));

    // 2b. EnsureSession is idempotent (second call returns the same pid).
    let s1 = call(&sock_path, "org.andy.Supervisor.EnsureSession", gui_session("/bin/sleep"));
    assert!(is_ok(&s1), "EnsureSession #1 failed: {s1}");
    let s1_pid = s1["parameters"]["process"]["pid"].as_u64().unwrap();
    let s2 = call(&sock_path, "org.andy.Supervisor.EnsureSession", gui_session("/bin/sleep"));
    assert!(is_ok(&s2), "EnsureSession #2 failed: {s2}");
    assert_eq!(s1_pid, s2["parameters"]["process"]["pid"].as_u64().unwrap());

    // 2c. A new Wayland socket replaces the session started against the old one.
    let wl = base.join("run/wayland-0");
    let listener = UnixListener::bind(&wl).unwrap();
    let s3 = call(&sock_path, "org.andy.Supervisor.EnsureSession", gui_session("/bin/sleep"));
    let s3_pid = s3["parameters"]["process"]["pid"].as_u64().unwrap();
    assert_ne!(s1_pid, s3_pid, "session bound to no display must be replaced");
    let s4 = call(&sock_path, "org.andy.Supervisor.EnsureSession", gui_session("/bin/sleep"));
    assert_eq!(s3_pid, s4["parameters"]["process"]["pid"].as_u64().unwrap());
    drop(listener);
    fs::remove_file(&wl).unwrap();
    let _listener = UnixListener::bind(&wl).unwrap();
    let s5 = call(&sock_path, "org.andy.Supervisor.EnsureSession", gui_session("/bin/sleep"));
    assert_ne!(s3_pid, s5["parameters"]["process"]["pid"].as_u64().unwrap());
    let st = call(&sock_path, "org.andy.Supervisor.GetStatus", json!({}));
    assert_eq!(st["parameters"]["status"]["children"], 3);

    // 3. Focus: GUI PID moves to top-app alongside Android PID 7777.
    let focus_resp = call(&sock_path, "org.andy.Supervisor.SetFocus", json!({ "focused": true }));
    assert!(is_ok(&focus_resp));
    let top_procs = fs::read_to_string(cgroup_root.join("top-app/cgroup.procs")).unwrap();
    assert!(top_procs.contains("7777"));
    assert!(top_procs.contains(&gui_pid.to_string()));
    assert!(!fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));

    // 4. Unfocus: GUI PID returns to andy/gui, Android PID 7777 remains untouched.
    let unfocus_resp = call(&sock_path, "org.andy.Supervisor.SetFocus", json!({ "focused": false }));
    assert!(is_ok(&unfocus_resp));
    let top_procs_after = fs::read_to_string(cgroup_root.join("top-app/cgroup.procs")).unwrap();
    assert!(top_procs_after.contains("7777"));
    assert!(!top_procs_after.contains(&gui_pid.to_string()));
    assert!(fs::read_to_string(cgroup_root.join("andy/gui/cgroup.procs"))
        .unwrap()
        .contains(&gui_pid.to_string()));

    // 5. Screen off freezes andy/gui while leaving andy/background unfrozen.
    let screen_off = call(&sock_path, "org.andy.Supervisor.SetScreen", json!({ "screenOn": false }));
    assert!(is_ok(&screen_off));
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

    // 6. Screen on thaws andy/gui.
    let screen_on = call(&sock_path, "org.andy.Supervisor.SetScreen", json!({ "screenOn": true }));
    assert!(is_ok(&screen_on));
    assert_eq!(
        fs::read_to_string(cgroup_root.join("andy/gui/cgroup.freeze"))
            .unwrap()
            .trim(),
        "0"
    );

    // 7. SetDns writes <rootfs>/etc/resolv.conf atomically.
    let dns_resp = call(
        &sock_path,
        "org.andy.Supervisor.SetDns",
        json!({ "servers": ["1.1.1.1", "8.8.8.8"], "search": ["local"] }),
    );
    assert!(is_ok(&dns_resp), "SetDns failed: {dns_resp}");
    let resolv = fs::read_to_string(rootfs.join("etc/resolv.conf")).unwrap();
    assert!(resolv.contains("nameserver 1.1.1.1\n"));
    assert!(resolv.contains("nameserver 8.8.8.8\n"));
    assert!(resolv.contains("search local\n"));
    let st = call(&sock_path, "org.andy.Supervisor.GetStatus", json!({}));
    assert_eq!(st["parameters"]["status"]["dnsServers"], json!(["1.1.1.1", "8.8.8.8"]));

    // 8. A malformed server is reported as InvalidDns naming the value.
    let bad_dns = call(&sock_path, "org.andy.Supervisor.SetDns", json!({ "servers": ["bad-ip"] }));
    assert_eq!(bad_dns["error"], "org.andy.Supervisor.InvalidDns");
    assert_eq!(bad_dns["parameters"]["value"], "bad-ip");

    // 8b. A missing required field is InvalidParameter.
    let bad_focus = call(&sock_path, "org.andy.Supervisor.SetFocus", json!({}));
    assert_eq!(bad_focus["error"], "org.varlink.service.InvalidParameter");
    assert_eq!(bad_focus["parameters"]["parameter"], "focused");

    // 9. Shutdown terminates and reaps the children and removes the control socket.
    let shut = call(&sock_path, "org.andy.Supervisor.Shutdown", json!({}));
    assert!(is_ok(&shut));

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

    fs::write(rootfs.join("rootfs-marker"), "arch-f2fs-ok\n").unwrap();
    fs::write(run_dir.join("run.marker"), "run-ok\n").unwrap();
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
            ("/rootfs-marker", "arch-f2fs-ok\n"),
            ("/run/andy/run.marker", "run-ok\n"),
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

    let cfg = andy_supervisor::cgroup::CgroupConfig {
        cgroup_root: base.clone(),
        ..Default::default()
    };
    let _mgr = andy_supervisor::cgroup::CgroupManager::init(cfg).unwrap();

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
        control_sock: base.join("run/org.andy.Supervisor"),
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
fn peer_policy_restricts_methods_by_caller() {
    let base = make_temp_dir("peercred");
    let mut cfg = DaemonConfig {
        rootfs: base.join("rootfs"),
        cgroup_root: base.join("cgroup"),
        control_sock: base.join("run/org.andy.Supervisor"),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("mesa"),
        dry_run: true,
        ..Default::default()
    };
    fs::create_dir_all(&cfg.rootfs).unwrap();
    cfg.packages_list = base.join("packages.list");
    fs::write(&cfg.packages_list, "org.andy.surface 10180 0 /data/user/0/org.andy.surface platform:privapp 3003\n").unwrap();
    cfg.peer_packages = vec!["org.andy.surface".into()];
    let mut sup = Supervisor::new(cfg.clone()).unwrap();
    let policy = PeerPolicy::from_config(&cfg);

    let session = PeerIdentity { uid: 10500, gid: 10500, pid: 4242 };
    let surface = PeerIdentity { uid: 10180, gid: 10180, pid: 3131 };
    let stranger = PeerIdentity { uid: 10999, gid: 10999, pid: 5151 };
    let root = PeerIdentity { uid: 0, gid: 0, pid: 1 };
    let denied = Some("org.varlink.service.PermissionDenied");

    let mut run = |peer: PeerIdentity, method: &str, p: Value| -> Reply {
        dispatch(&mut sup, &policy, peer, &local_call(method, p))
    };

    // Unknown uids are rejected for every method, including introspection.
    assert_eq!(run(stranger, "org.varlink.service.GetInfo", json!({})).error_name(), denied);
    assert_eq!(run(stranger, "org.andy.Supervisor.GetStatus", json!({})).error_name(), denied);

    // The session uid reads status but cannot change focus, screen, DNS, shut down or bootstrap.
    assert!(run(session, "org.andy.Supervisor.GetStatus", json!({})).is_ok());
    assert_eq!(run(session, "org.andy.Supervisor.SetFocus", json!({ "focused": true })).error_name(), denied);
    assert_eq!(run(session, "org.andy.Supervisor.SetScreen", json!({ "screenOn": false })).error_name(), denied);
    assert_eq!(
        run(session, "org.andy.Supervisor.SetDns", json!({ "servers": ["1.1.1.1"], "search": [] })).error_name(),
        denied
    );
    assert_eq!(run(session, "org.andy.Supervisor.Shutdown", json!({})).error_name(), denied);
    assert_eq!(run(session, "org.andy.Supervisor.Bootstrap", json!({})).error_name(), denied);

    // A configured Android package changes focus and DNS but cannot shut down or bootstrap.
    assert!(run(surface, "org.andy.Supervisor.SetFocus", json!({ "focused": true })).is_ok());
    assert!(run(surface, "org.andy.Supervisor.SetDns", json!({ "servers": ["1.1.1.1"], "search": [] })).is_ok());
    assert_eq!(run(surface, "org.andy.Supervisor.Shutdown", json!({})).error_name(), denied);
    assert_eq!(run(surface, "org.andy.Supervisor.Bootstrap", json!({})).error_name(), denied);

    // Relative programs, `..` components, and unsafe `spec.name` are rejected even for root.
    let traversal = run(
        root,
        "org.andy.Supervisor.Launch",
        json!({ "spec": { "program": "/usr/bin/../../etc/shadow", "class": "background" } }),
    );
    assert_eq!(traversal.error_name(), Some("org.varlink.service.InvalidParameter"));

    let bad_name = run(
        root,
        "org.andy.Supervisor.Launch",
        json!({ "spec": { "program": "/bin/sleep", "args": ["1"], "class": "background", "name": "../../etc/passwd" } }),
    );
    assert_eq!(bad_name.error_name(), Some("org.varlink.service.InvalidParameter"));

    // Symlinked session log is NOT followed (O_NOFOLLOW falls back to /dev/null).
    let victim = base.join("victim.txt");
    fs::write(&victim, "untouched\n").unwrap();
    let log_symlink = base.join("andy-symlink-test.log");
    std::os::unix::fs::symlink(&victim, &log_symlink).unwrap();
    let sym_launch = run(
        root,
        "org.andy.Supervisor.Launch",
        json!({ "spec": { "program": "/bin/echo", "args": ["pwned"], "class": "background", "name": "symlink-test" } }),
    );
    assert!(sym_launch.is_ok(), "launch with symlink log should fall back to /dev/null");
    std::thread::sleep(Duration::from_millis(50));
    assert!(run(root, "org.andy.Supervisor.GetStatus", json!({})).is_ok());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched\n");

    // Bootstrap without a tarball reports the searched locations.
    let missing = run(root, "org.andy.Supervisor.Bootstrap", json!({}));
    assert_eq!(missing.error_name(), Some("org.andy.Supervisor.RootfsMissing"));

    assert!(run(root, "org.andy.Supervisor.Shutdown", json!({})).is_ok());
    assert!(sup.is_shutdown_requested());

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
        control_sock: base.join("run/org.andy.Supervisor"),
        run_dir: base.join("run"),
        phone_media_dir: base.join("media"),
        mesa_cache_dir: base.join("cache/mesa"),
        dry_run: true,
        ..Default::default()
    };
    fs::create_dir_all(&rootfs).unwrap();
    let mut sup = Supervisor::new(cfg).unwrap();
    assert!(!sup.is_rootfs_ready());

    let res = sup
        .bootstrap_rootfs(Some(tarball.to_str().unwrap()))
        .unwrap();
    assert_eq!(res, rootfs);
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

    // A second call on a ready root file system does not unpack again.
    fs::remove_file(&tarball).unwrap();
    let res2 = sup
        .bootstrap_rootfs(Some(tarball.to_str().unwrap()))
        .unwrap();
    assert_eq!(res2, rootfs);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn idle_client_does_not_starve_concurrent_set_dns() {
    use std::io::BufRead;
    use std::time::Instant;

    let base = make_temp_dir("idle-starve");
    let rootfs = base.join("rootfs");
    fs::create_dir_all(rootfs.join("etc")).unwrap();
    fs::create_dir_all(base.join("run")).unwrap();
    let sock_path = base.join("run/org.andy.Supervisor");

    let cfg = DaemonConfig {
        rootfs: rootfs.clone(),
        cgroup_root: base.join("cgroup"),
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

    // Client 1 sends GetStatus and intentionally holds the socket open without closing.
    let mut idle_client = UnixStream::connect(&sock_path).unwrap();
    idle_client
        .write_all(b"{\"method\":\"org.andy.Supervisor.GetStatus\",\"parameters\":{}}\0")
        .unwrap();
    let mut r1 = BufReader::new(idle_client.try_clone().unwrap());
    let mut b1 = Vec::new();
    r1.read_until(0, &mut b1).unwrap();
    assert!(!b1.is_empty());

    // Client 2 sends SetDns concurrently and must complete well under 500 ms (no 5 s stall).
    let started = Instant::now();
    let mut c2 = UnixStream::connect(&sock_path).unwrap();
    c2.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    c2.write_all(
        b"{\"method\":\"org.andy.Supervisor.SetDns\",\"parameters\":{\"servers\":[\"1.1.1.1\"],\"search\":[]}}\0",
    )
    .unwrap();
    let mut r2 = BufReader::new(c2);
    let mut b2 = Vec::new();
    r2.read_until(0, &mut b2).unwrap();
    let elapsed = started.elapsed();
    assert!(!b2.is_empty());
    assert!(
        elapsed < Duration::from_millis(500),
        "SetDns stalled behind idle client for {:?}",
        elapsed
    );

    drop(idle_client);
    stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = call(&sock_path, "org.andy.Supervisor.Shutdown", json!({}));
    let _ = handle.join();
    let _ = fs::remove_dir_all(&base);
}
