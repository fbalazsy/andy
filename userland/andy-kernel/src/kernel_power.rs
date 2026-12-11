//! Battery-obsessed Linux kernel power & wakeup minimizer:
//! - `prctl(PR_SET_TIMERSLACK)` timer coalescing (50 us interactive vs 50 ms background -> deep C-states)
//! - Cgroup v2 `memory.min` / `memory.low` / `memory.high` protection (0 compositor reclaim stutter, graceful build throttling)
//! - Live `/proc/<pid>/status` wakeup & RSS budget auditor (catches polling regressions automatically).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

pub const TIMER_SLACK_INTERACTIVE_NS: u64 = 50_000;     // 50 us (crisp VSYNC/input)
pub const TIMER_SLACK_BACKGROUND_NS: u64 = 50_000_000;  // 50 ms (coalesces hrtimers -> deep SoC sleep)

/// Sets the calling thread's kernel timer slack via `prctl(PR_SET_TIMERSLACK, ns)`.
pub fn set_timer_slack_ns(slack_ns: u64) -> io::Result<()> {
    let rc = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, slack_ns as libc::c_ulong, 0, 0, 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads the calling thread's current kernel timer slack in nanoseconds (`PR_GET_TIMERSLACK`).
pub fn get_timer_slack_ns() -> io::Result<u64> {
    let rc = unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryBudget {
    /// Hard floor protected from kernel reclaim (`memory.min` in bytes; e.g. compositor `.text`).
    pub min_bytes: Option<u64>,
    /// Soft protection from reclaim under normal pressure (`memory.low` in bytes).
    pub low_bytes: Option<u64>,
    /// Soft throttle ceiling (`memory.high` in bytes; throttles compiles smoothly before OOM/lmkd).
    pub high_bytes: Option<u64>,
}

/// Writes cgroup v2 `memory.{min,low,high}` controls into `cgroup_dir`.
pub fn apply_cgroup_memory_budget(cgroup_dir: &Path, budget: CgroupMemoryBudget) -> io::Result<()> {
    fs::create_dir_all(cgroup_dir)?;
    if let Some(v) = budget.min_bytes {
        fs::write(cgroup_dir.join("memory.min"), format!("{v}\n"))?;
    }
    if let Some(v) = budget.low_bytes {
        fs::write(cgroup_dir.join("memory.low"), format!("{v}\n"))?;
    }
    if let Some(v) = budget.high_bytes {
        fs::write(cgroup_dir.join("memory.high"), format!("{v}\n"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessWakeupStats {
    pub pid: u32,
    pub vm_rss_kib: u64,
    pub voluntary_ctxt_switches: u64,
    pub nonvoluntary_ctxt_switches: u64,
}

/// Parses `/proc/<pid>/status` to audit real RSS and scheduler wakeup counts.
pub fn parse_proc_status(pid: u32, status_text: &str) -> ProcessWakeupStats {
    let mut vm_rss_kib = 0u64;
    let mut vol = 0u64;
    let mut nonvol = 0u64;
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            vm_rss_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            vol = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
            nonvol = rest.trim().parse().unwrap_or(0);
        }
    }
    ProcessWakeupStats {
        pid,
        vm_rss_kib,
        voluntary_ctxt_switches: vol,
        nonvoluntary_ctxt_switches: nonvol,
    }
}

pub fn read_self_wakeup_stats() -> io::Result<ProcessWakeupStats> {
    let raw = fs::read_to_string("/proc/self/status")?;
    Ok(parse_proc_status(std::process::id(), &raw))
}
