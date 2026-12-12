//! Real Linux kernel scheduler & I/O priority control (`SYS_sched_setattr`, `SYS_sched_getattr`,
//! `SYS_ioprio_set`, `sched_setaffinity`) bound dynamically to auto-discovered `CpuTopology`.
//!
//! Designed for Qualcomm WALT + Linux 5.10+ EAS (`CONFIG_UCLAMP_TASK=y`, `CONFIG_PREEMPT=y`)
//! on ANY ARM64 Android phone or Omarchy desktop — zero hardcoded core numbers.

use crate::hardware::CpuTopology;
use serde::{Deserialize, Serialize};
use std::io;
use std::mem;

// Linux UAPI `sched_attr` flags (include/uapi/linux/sched.h)
pub const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;
pub const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
pub const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
pub const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;
pub const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;
pub const SCHED_FLAG_KEEP_ALL: u64 = SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS;

// Linux UAPI `ioprio` classes (include/uapi/linux/ioprio.h)
pub const IOPRIO_WHO_PROCESS: libc::c_int = 1;
pub const IOPRIO_CLASS_RT: u16 = 1;
pub const IOPRIO_CLASS_BE: u16 = 2;
pub const IOPRIO_CLASS_IDLE: u16 = 3;

#[inline]
pub const fn ioprio_value(class: u16, data: u16) -> libc::c_int {
    (((class as u32) << 13) | (data as u32 & 0x1fff)) as libc::c_int
}

/// Exact Linux 5.10+ UAPI `struct sched_attr` (56 bytes, verified across aarch64 & x86_64).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SchedAttr {
    pub size: u32,
    pub sched_policy: u32,
    pub sched_flags: u64,
    pub sched_nice: i32,
    pub sched_priority: u32,
    pub sched_runtime: u64,
    pub sched_deadline: u64,
    pub sched_period: u64,
    pub sched_util_min: u32,
    pub sched_util_max: u32,
}

const _: () = assert!(mem::size_of::<SchedAttr>() == 56);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadRole {
    /// 240 Hz touch/input thread: RT priority + high uclamp floor on performance/prime cores.
    TouchInputRt,
    /// Wayland compositor main loop (Hyprland / SurfaceHost VSYNC): high uclamp floor, RT I/O.
    CompositorCritical,
    /// PipeWire audio / Camera2 bridge: low-latency RT slice.
    MediaPipelineRt,
    /// Active interactive GUI app (browser, editor, terminal).
    InteractiveGui,
    /// Background compilation, `pacman`, indexing, CLI agents: `SCHED_BATCH` + low uclamp ceiling + IDLE I/O.
    BackgroundBuildOrAgent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSchedProfile {
    pub role: ThreadRole,
    pub target_cpus: Vec<usize>,
    pub sched_policy: u32,
    pub rt_priority: u32,
    pub nice: i32,
    /// Kernel utilization clamp floor (0..=1024).
    pub uclamp_min: u32,
    /// Kernel utilization clamp ceiling (0..=1024).
    pub uclamp_max: u32,
    pub ioprio_class: u16,
    pub ioprio_level: u16,
}

/// Derives an exact kernel scheduling profile for `role` on ANY discovered `CpuTopology`.
pub fn profile_for_role(role: ThreadRole, topo: &CpuTopology) -> ThreadSchedProfile {
    match role {
        ThreadRole::TouchInputRt => ThreadSchedProfile {
            role,
            target_cpus: topo.performance_cpus.clone(),
            sched_policy: libc::SCHED_FIFO as u32,
            rt_priority: 5,
            nice: -10,
            uclamp_min: 614, // 60% -> immediate big/prime placement in WALT/EAS
            uclamp_max: 1024,
            ioprio_class: IOPRIO_CLASS_RT,
            ioprio_level: 0,
        },
        ThreadRole::CompositorCritical => ThreadSchedProfile {
            role,
            target_cpus: topo.performance_cpus.clone(),
            sched_policy: libc::SCHED_FIFO as u32,
            rt_priority: 2,
            nice: -8,
            uclamp_min: 512, // 50% floor eliminates frame-pacing stalls
            uclamp_max: 1024,
            ioprio_class: IOPRIO_CLASS_RT,
            ioprio_level: 1,
        },
        ThreadRole::MediaPipelineRt => ThreadSchedProfile {
            role,
            target_cpus: topo.performance_cpus.clone(),
            sched_policy: libc::SCHED_FIFO as u32,
            rt_priority: 3,
            nice: -6,
            uclamp_min: 307, // 30%
            uclamp_max: 1024,
            ioprio_class: IOPRIO_CLASS_RT,
            ioprio_level: 2,
        },
        ThreadRole::InteractiveGui => ThreadSchedProfile {
            role,
            target_cpus: topo.performance_cpus.clone(),
            sched_policy: libc::SCHED_OTHER as u32,
            rt_priority: 0,
            nice: 0,
            uclamp_min: 205, // 20%
            uclamp_max: 1024,
            ioprio_class: IOPRIO_CLASS_BE,
            ioprio_level: 2,
        },
        ThreadRole::BackgroundBuildOrAgent => ThreadSchedProfile {
            role,
            target_cpus: topo.efficiency_cpus.clone(),
            sched_policy: libc::SCHED_BATCH as u32,
            rt_priority: 0,
            nice: 10,
            uclamp_min: 0,
            uclamp_max: 358, // 35% ceiling -> never steals prime/big cores from 120 Hz UI
            ioprio_class: IOPRIO_CLASS_IDLE,
            ioprio_level: 7,
        },
    }
}

/// Calls real Linux `SYS_sched_getattr(pid, &attr, 56, 0)` on the running kernel.
pub fn get_sched_attr(pid: libc::pid_t) -> io::Result<SchedAttr> {
    let mut attr = SchedAttr {
        size: mem::size_of::<SchedAttr>() as u32,
        ..Default::default()
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_sched_getattr,
            pid,
            &mut attr as *mut SchedAttr,
            mem::size_of::<SchedAttr>() as u32,
            0u32,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(attr)
}

/// Applies `uclamp_min`/`uclamp_max` and policy via `SYS_sched_setattr(2)`.
/// Falls back gracefully to `SCHED_OTHER` if unprivileged caller lacks `CAP_SYS_NICE` for `SCHED_FIFO`.
pub fn apply_sched_profile(pid: libc::pid_t, prof: &ThreadSchedProfile) -> io::Result<SchedAttr> {
    let mut attr = SchedAttr {
        size: mem::size_of::<SchedAttr>() as u32,
        sched_policy: prof.sched_policy,
        sched_flags: SCHED_FLAG_UTIL_CLAMP_MIN | SCHED_FLAG_UTIL_CLAMP_MAX,
        sched_nice: prof.nice,
        sched_priority: prof.rt_priority,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
        sched_util_min: prof.uclamp_min.min(1024),
        sched_util_max: prof.uclamp_max.min(1024),
    };

    let rc = unsafe { libc::syscall(libc::SYS_sched_setattr, pid, &attr as *const SchedAttr, 0u32) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        // Unprivileged fallback: keep current policy / use SCHED_OTHER + nice when CAP_SYS_NICE absent.
        if err.raw_os_error() == Some(libc::EPERM) {
            attr.sched_policy = if prof.sched_policy == libc::SCHED_BATCH as u32 {
                libc::SCHED_BATCH as u32
            } else {
                libc::SCHED_OTHER as u32
            };
            attr.sched_priority = 0;
            attr.sched_flags = 0;
            attr.sched_nice = prof.nice.max(0);
            let rc2 = unsafe {
                libc::syscall(libc::SYS_sched_setattr, pid, &attr as *const SchedAttr, 0u32)
            };
            if rc2 != 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            return Err(err);
        }
    }
    Ok(attr)
}

/// Calls real Linux `SYS_ioprio_set(IOPRIO_WHO_PROCESS, pid, ioprio)`.
pub fn set_ioprio(pid: libc::pid_t, class: u16, level: u16) -> io::Result<()> {
    let prio = ioprio_value(class, level);
    let rc = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, pid, prio) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Calls real Linux `SYS_ioprio_get(IOPRIO_WHO_PROCESS, pid)`.
pub fn get_ioprio(pid: libc::pid_t) -> io::Result<(u16, u16)> {
    let rc = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, pid) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let class = ((rc as u32) >> 13) as u16;
    let level = ((rc as u32) & 0x1fff) as u16;
    Ok((class, level))
}

/// Pins `pid` (0 = calling thread) to `cpus` via `sched_setaffinity(2)`.
pub fn set_cpu_affinity(pid: libc::pid_t, cpus: &[usize]) -> io::Result<()> {
    if cpus.is_empty() {
        return Ok(());
    }
    unsafe {
        let mut set: libc::cpu_set_t = mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &c in cpus {
            if c < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(c, &mut set);
            }
        }
        if libc::sched_setaffinity(pid, mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
