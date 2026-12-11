//! `andy-venus` command line, and the PID 1 entry point of the KVM verification guest.

use andy_universal::avf_vm::AvfVmConfig;
use andy_universal::gpu_selector::UniversalBackendPlan;
use andy_universal::venus_gate::{
    recv_msg_with_fds, run_venus_gate, send_all_with_fds, VenusGateConfig, VenusGateState,
};
use andy_universal::vsock_bridge::{
    run_vsock_guest_daemon, run_vsock_host_daemon, BridgeTransport, DEFAULT_CHANNELS,
    DEFAULT_VSOCK_PORT, VMADDR_CID_ANY, VMADDR_CID_HOST,
};
use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "Usage: andy-venus <subcommand> [options]
Subcommands:
  detect                         Print auto-detected execution & GPU tier as JSON
  gpu-env                        Emit POSIX shell exports for /system_ext/bin/andy-session
  avf-config                     Emit Android 16/17 AVF VirtualizationService vm_config.json
  venus-gate [--socket <p>] [--private-dir <d>] [--server-bin <b>] [--host-icd <j>] [--idle-ms <n>] [--allow-uid <u>]
  vsock-host [--run-dir <d>] [--port <p>]
  vsock-guest [--run-dir <d>] [--host-cid <c>] [--port <p>]
  kvm-guest-e2e-init             PID-1 ARM64 /dev/kvm guest init verifying real AF_VSOCK + SCM_RIGHTS"
    );
    std::process::exit(2);
}

fn finit_module_if_exists(path: &str) {
    let Ok(file) = fs::File::open(path) else {
        return;
    };
    let empty = CString::new("").unwrap();
    unsafe {
        let _ = libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), empty.as_ptr(), 0);
    }
}

fn mount_fs(src: &str, dst: &str, fstype: &str) {
    let _ = fs::create_dir_all(dst);
    let c_src = CString::new(src).unwrap();
    let c_dst = CString::new(dst).unwrap();
    let c_fs = CString::new(fstype).unwrap();
    unsafe {
        let _ = libc::mount(c_src.as_ptr(), c_dst.as_ptr(), c_fs.as_ptr(), 0, ptr::null());
    }
}

fn poweroff_guest() -> ! {
    unsafe {
        libc::sync();
        let _ = libc::reboot(libc::RB_POWER_OFF);
    }
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

/// Runs as PID 1 (`/init`) inside a real ARM64 `/dev/kvm` QEMU guest VM to prove
/// `AF_VSOCK` (`vhost-vsock-pci`) with `SCM_RIGHTS` end to end: a Varlink call on
/// `org.andy.Framework`, the `camera.sock` `OMCA` memfd ring and `wayland-0` keymap + `wl_shm` commit.
fn run_kvm_guest_e2e_init() -> ! {
    mount_fs("proc", "/proc", "proc");
    mount_fs("sysfs", "/sys", "sysfs");
    mount_fs("devtmpfs", "/dev", "devtmpfs");
    mount_fs("tmpfs", "/run", "tmpfs");
    let _ = fs::create_dir_all("/run/andy");

    println!("[KVM-GUEST] Loading virtio_pci + vmw_vsock_virtio_transport kernel modules...");
    for ko in [
        "/modules/virtio_pci_modern_dev.ko",
        "/modules/virtio_pci_legacy_dev.ko",
        "/modules/virtio_pci.ko",
        "/modules/vsock.ko",
        "/modules/vmw_vsock_virtio_transport_common.ko",
        "/modules/vmw_vsock_virtio_transport.ko",
    ] {
        finit_module_if_exists(ko);
    }
    thread::sleep(Duration::from_millis(150));

    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let port = cmdline
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("andy.vsock_port="))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_VSOCK_PORT);

    let stop = Arc::new(AtomicBool::new(false));
    let uids = HashSet::from([0u32, 10500u32]);
    let _handles = match run_vsock_guest_daemon(
        PathBuf::from("/run/andy"),
        vec!["org.andy.Framework".into(), "camera.sock".into(), "wayland-0".into()],
        BridgeTransport::Vsock {
            cid: VMADDR_CID_HOST,
            port,
        },
        uids,
        Arc::clone(&stop),
    ) {
        Ok(h) => h,
        Err(e) => {
            println!("[KVM-GUEST] FAIL: guest daemon start failed: {e}");
            poweroff_guest();
        }
    };

    // 1. Varlink org.varlink.service.GetInfo across the VM boundary.
    let mut fw = UnixStream::connect("/run/andy/org.andy.Framework")
        .expect("connect guest org.andy.Framework");
    fw.write_all(b"{\"method\":\"org.varlink.service.GetInfo\",\"parameters\":{}}\0")
        .expect("write GetInfo");
    let mut buf = [0u8; 256];
    let n = fw.read(&mut buf).expect("read GetInfo reply");
    let reply = String::from_utf8_lossy(&buf[..n]);
    assert!(
        reply.ends_with('\0') && reply.contains("\"product\":\"andy-framework\""),
        "unexpected GetInfo reply: {reply}"
    );
    println!("[KVM-GUEST] PASS 1/3: Varlink GetInfo over AF_VSOCK");

    // 2. Cross-VM `camera.sock` `SCM_RIGHTS` `OMCA` memfd seqlock frame ring
    let mut cam = UnixStream::connect("/run/andy/camera.sock").expect("connect guest camera.sock");
    cam.write_all(b"{\"method\":\"open_stream\",\"sensor_id\":\"0\"}\n")
        .expect("write cam");
    let (cn, cfds) = recv_msg_with_fds(cam.as_raw_fd(), &mut buf).expect("recv cam fd");
    assert!(String::from_utf8_lossy(&buf[..cn]).contains("stream_ready"));
    assert_eq!(cfds.len(), 1);
    let gptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            8192,
            libc::PROT_READ,
            libc::MAP_SHARED,
            cfds[0].as_raw_fd(),
            0,
        ) as *const u8
    };
    let mut cam_ok = false;
    for _ in 0..150 {
        fence(Ordering::Acquire);
        let seq = unsafe {
            let mut b = [0u8; 8];
            ptr::copy_nonoverlapping(gptr.add(32), b.as_mut_ptr(), 8);
            u64::from_le_bytes(b)
        };
        if seq >= 1 {
            let slice = unsafe { std::slice::from_raw_parts(gptr.add(4096), 128) };
            assert!(slice.iter().all(|&v| v == 0x5A));
            cam_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(cam_ok, "camera OMCA frame did not arrive over AF_VSOCK");
    let _ = cam.write_all(b"DONE\n");
    println!("[KVM-GUEST] PASS 2/3: camera.sock SCM_RIGHTS OMCA memfd ring over real AF_VSOCK");

    // 3. Cross-VM `wayland-0` bidirectional `SCM_RIGHTS` (`keymap` + `wl_shm` commit)
    let wl = UnixStream::connect("/run/andy/wayland-0").expect("connect guest wayland-0");
    let (wn, wfds) = recv_msg_with_fds(wl.as_raw_fd(), &mut buf).expect("recv wl keymap");
    assert_eq!(&buf[..wn], b"WL_KEYMAP");
    assert_eq!(wfds.len(), 1);

    let cname = CString::new("kvm-guest-shm").unwrap();
    let pfd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    unsafe {
        libc::ftruncate(pfd, 4096);
    }
    let pmap = unsafe {
        libc::mmap(
            ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            pfd,
            0,
        ) as *mut u8
    };
    send_all_with_fds(wl.as_raw_fd(), b"WL_CREATE_POOL", &[pfd]).expect("send pool");
    thread::sleep(Duration::from_millis(20));
    unsafe {
        ptr::copy_nonoverlapping(0xCAFE_BABEu32.to_le_bytes().as_ptr(), pmap.add(64), 4);
    }
    send_all_with_fds(wl.as_raw_fd(), b"WL_COMMIT", &[]).expect("send commit");
    let (wn2, _) = recv_msg_with_fds(wl.as_raw_fd(), &mut buf).expect("recv frame done");
    assert_eq!(&buf[..wn2], b"WL_FRAME_DONE");
    println!("[KVM-GUEST] PASS 3/3: wayland-0 SCM_RIGHTS keymap + wl_shm pixel commit over real AF_VSOCK");
    println!("ANDY_KVM_VSOCK_E2E_ALL_PASS");

    poweroff_guest();
}

fn main() {
    let mut all_args = env::args();
    let argv0 = all_args.next().unwrap_or_default();
    if std::process::id() == 1 && argv0.ends_with("/init") {
        run_kvm_guest_e2e_init();
    }
    let Some(sub) = all_args.next() else {
        usage();
    };
    let args = all_args;

    match sub.as_str() {
        "detect" => {
            let plan = UniversalBackendPlan::discover_live();
            println!("{}", serde_json::to_string_pretty(&plan).unwrap());
        }
        "gpu-env" => {
            let plan = UniversalBackendPlan::discover_live();
            print!("{}", plan.emit_shell_env());
        }
        "avf-config" => {
            let cfg = AvfVmConfig::default();
            println!("{}", cfg.to_pretty_json());
        }
        "venus-gate" => {
            let mut cfg = VenusGateConfig::default_android(10500);
            let rest: Vec<String> = args.collect();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--socket" => {
                        cfg.public_socket = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    "--private-dir" => {
                        cfg.private_dir = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    "--server-bin" => {
                        cfg.virgl_server_bin = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    "--host-icd" => {
                        cfg.host_vk_icd = Some(rest[i + 1].clone());
                        i += 2;
                    }
                    "--idle-ms" => {
                        let ms: u64 = rest[i + 1].parse().expect("valid --idle-ms");
                        cfg.idle_reap_timeout = Duration::from_millis(ms);
                        i += 2;
                    }
                    "--allow-uid" => {
                        let u: u32 = rest[i + 1].parse().expect("valid --allow-uid");
                        cfg.allowed_uids.insert(u);
                        i += 2;
                    }
                    _ => usage(),
                }
            }
            let state = Arc::new(VenusGateState::new(cfg));
            if let Err(e) = run_venus_gate(state) {
                eprintln!("andy-venus venus-gate failed: {e}");
                std::process::exit(1);
            }
        }
        "vsock-host" => {
            let mut run_dir = PathBuf::from("/data/andy/run");
            let mut port = DEFAULT_VSOCK_PORT;
            let rest: Vec<String> = args.collect();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--run-dir" => {
                        run_dir = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    "--port" => {
                        port = rest[i + 1].parse().expect("valid --port");
                        i += 2;
                    }
                    _ => usage(),
                }
            }
            let stop = Arc::new(AtomicBool::new(false));
            if let Err(e) = run_vsock_host_daemon(
                run_dir,
                BridgeTransport::Vsock {
                    cid: VMADDR_CID_ANY,
                    port,
                },
                stop,
            ) {
                eprintln!("andy-venus vsock-host failed: {e}");
                std::process::exit(1);
            }
        }
        "vsock-guest" => {
            let mut run_dir = PathBuf::from("/run/andy");
            let mut host_cid = VMADDR_CID_HOST;
            let mut port = DEFAULT_VSOCK_PORT;
            let rest: Vec<String> = args.collect();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--run-dir" => {
                        run_dir = PathBuf::from(&rest[i + 1]);
                        i += 2;
                    }
                    "--host-cid" => {
                        host_cid = rest[i + 1].parse().expect("valid --host-cid");
                        i += 2;
                    }
                    "--port" => {
                        port = rest[i + 1].parse().expect("valid --port");
                        i += 2;
                    }
                    _ => usage(),
                }
            }
            if !Path::new("/dev/vsock").exists() {
                eprintln!("warning: /dev/vsock missing in guest");
            }
            let stop = Arc::new(AtomicBool::new(false));
            let uids = HashSet::from([0u32, 1000u32, 10500u32, unsafe { libc::geteuid() as u32 }]);
            let channels = DEFAULT_CHANNELS.iter().map(|s| (*s).to_string()).collect();
            match run_vsock_guest_daemon(
                run_dir,
                channels,
                BridgeTransport::Vsock {
                    cid: host_cid,
                    port,
                },
                uids,
                stop,
            ) {
                Ok(handles) => {
                    for h in handles {
                        let _ = h.join();
                    }
                }
                Err(e) => {
                    eprintln!("andy-venus vsock-guest failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        "kvm-guest-e2e-init" => run_kvm_guest_e2e_init(),
        _ => usage(),
    }
}
