//! Hybrid Android GKI 5.10 (cgroup v1 `cpuset`/`cpuctl` + cgroup v2 `cgroup.freeze`/`memory`)
//! and unified cgroup v2 lifecycle manager for the supervisor.
//!
//! On stock Android 12-16 GKI 5.10 kernels (such as `refphone` SM8475 `5.10.252-android12-9`):
//! - `/sys/fs/cgroup` is cgroup v2 (`cgroup.freeze` and optional `memory`), with NO `/sys/fs/cgroup/top-app`.
//! - `/dev/cpuset/{top-app,foreground,background}` is cgroup v1 `cpuset` (Cortex-X2/A710/A510 core affinity).
//! - `/dev/cpuctl/{top-app,foreground,background}` is cgroup v1 `cpu` + EAS `uclamp` boost.
//!
//! `CgroupManager` transparently supports both this split Android GKI hierarchy and pure unified
//! cgroup v2 hierarchies (as well as unprivileged offline test directories).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;
const CGROUP_SUPER_MAGIC: u64 = 0x0027_e0eb;

/// cgroup placement of a session process (`org.andy.Supervisor.ProcessClass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessClass {
    Gui,
    Background,
}

/// Configuration for the hybrid/unified cgroup manager.
#[derive(Debug, Clone)]
pub struct CgroupConfig {
    /// Cgroup v2 root (default `/sys/fs/cgroup`) hosting `andy/{gui,background}` and `cgroup.freeze`.
    pub cgroup_root: PathBuf,
    /// Relative path under `cgroup_root` for unified v2 `top-app` (when present).
    pub top_app_rel: PathBuf,
    /// Relative path under `cgroup_root` for Linux GUI tasks (`andy/gui`).
    pub gui_rel: PathBuf,
    /// Relative path under `cgroup_root` for Linux background tasks (`andy/background`).
    pub background_rel: PathBuf,
    /// Optional Android cgroup v1 `cpuset` root (default `/dev/cpuset` when present on Android GKI).
    pub v1_cpuset_root: Option<PathBuf>,
    /// Optional Android cgroup v1 `cpuctl` (`cpu` + `uclamp`) root (default `/dev/cpuctl` when present).
    pub v1_cpuctl_root: Option<PathBuf>,
    /// Optional session UID used to identify Linux GUI descendants in shared `top-app` cgroups.
    pub session_uid: Option<u32>,
}

impl Default for CgroupConfig {
    fn default() -> Self {
        let default_cpuset = PathBuf::from("/dev/cpuset");
        let default_cpuctl = PathBuf::from("/dev/cpuctl");
        Self {
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            top_app_rel: PathBuf::from("top-app"),
            gui_rel: PathBuf::from("andy/gui"),
            background_rel: PathBuf::from("andy/background"),
            v1_cpuset_root: default_cpuset.is_dir().then_some(default_cpuset),
            v1_cpuctl_root: default_cpuctl.is_dir().then_some(default_cpuctl),
            session_uid: None,
        }
    }
}

/// Manages cgroup membership, Android `top-app` foreground handoff, and `cgroup.freeze` transitions.
#[derive(Debug, Clone)]
pub struct CgroupManager {
    cfg: CgroupConfig,
    is_real_cgroupfs: bool,
    has_v2_top_app: bool,
    focused: bool,
    screen_off: bool,
    promoted_top_app_pids: BTreeSet<u32>,
}

impl CgroupManager {
    /// Initialize the cgroup manager and create the `andy/{gui,background}` v2 hierarchy.
    pub fn init(mut cfg: CgroupConfig) -> io::Result<Self> {
        fs::create_dir_all(&cfg.cgroup_root)?;
        let is_real_cgroupfs = detect_cgroupfs(&cfg.cgroup_root);

        // In offline mock mode (when cgroup_root is a temporary directory rather than real /sys/fs/cgroup),
        // never touch the host machine's /dev/cpuset or /dev/cpuctl unless explicitly pointed inside test dirs.
        if !is_real_cgroupfs {
            if cfg.v1_cpuset_root.as_deref() == Some(Path::new("/dev/cpuset")) {
                cfg.v1_cpuset_root = None;
            }
            if cfg.v1_cpuctl_root.as_deref() == Some(Path::new("/dev/cpuctl")) {
                cfg.v1_cpuctl_root = None;
            }
        }

        let andy_dir = cfg.cgroup_root.join("andy");
        let gui_dir = cfg.cgroup_root.join(&cfg.gui_rel);
        let bg_dir = cfg.cgroup_root.join(&cfg.background_rel);
        let top_app_dir = cfg.cgroup_root.join(&cfg.top_app_rel);

        fs::create_dir_all(&andy_dir)?;
        if is_real_cgroupfs {
            // Enable each controller individually: on hybrid Android GKI 5.10 kernels, `cpu` and
            // `cpuset` are bound to v1 (/dev/cpuctl, /dev/cpuset), so a combined write would fail
            // atomically with EINVAL and prevent `+memory` from being enabled on v2.
            for ctrl in ["+memory\n", "+cpu\n", "+cpuset\n"] {
                let _ = fs::write(andy_dir.join("cgroup.subtree_control"), ctrl);
            }
        }
        fs::create_dir_all(&gui_dir)?;
        fs::create_dir_all(&bg_dir)?;

        let has_v1_hierarchies = cfg
            .v1_cpuset_root
            .as_ref()
            .is_some_and(|p| p.join("top-app").is_dir())
            || cfg
                .v1_cpuctl_root
                .as_ref()
                .is_some_and(|p| p.join("top-app").is_dir());

        if !is_real_cgroupfs {
            ensure_file_with_default(&gui_dir.join("cgroup.procs"), "")?;
            ensure_file_with_default(&gui_dir.join("cgroup.freeze"), "0\n")?;
            ensure_file_with_default(&bg_dir.join("cgroup.procs"), "")?;
            ensure_file_with_default(&bg_dir.join("cgroup.freeze"), "0\n")?;
            if !has_v1_hierarchies {
                fs::create_dir_all(&top_app_dir)?;
                ensure_file_with_default(&top_app_dir.join("cgroup.procs"), "")?;
            }
        }

        let has_v2_top_app = top_app_dir.join("cgroup.procs").exists();

        let mgr = Self {
            cfg,
            is_real_cgroupfs,
            has_v2_top_app,
            focused: false,
            screen_off: false,
            promoted_top_app_pids: BTreeSet::new(),
        };
        mgr.apply_resource_tuning();
        Ok(mgr)
    }

    /// Apply best-effort `uclamp` and `memory.low` tuning to `andy/{gui,background}`:
    /// - `andy/gui/cpu.uclamp.min = 25.00` (eliminates 120 Hz scroll/compositor dips)
    /// - `andy/gui/memory.low = 268435456` (256 MiB reclaim floor for Wayland compositor + Turnip)
    /// - `andy/background/cpu.uclamp.max = 40.00` (keeps compiles/daemons on efficiency cores)
    ///
    /// Deliberately avoids mutating Android's global `/dev/cpuctl/top-app/cpu.uclamp.min`
    /// so we never fight Android PowerHAL's dynamic boost hints.
    pub fn apply_resource_tuning(&self) {
        let targets = [
            (self.gui_dir().join("cpu.uclamp.min"), "25.00\n"),
            (self.gui_dir().join("memory.low"), "268435456\n"),
            (self.background_dir().join("cpu.uclamp.max"), "40.00\n"),
        ];
        for (path, val) in targets {
            if self.is_real_cgroupfs || path.exists() {
                let _ = fs::write(&path, val);
            }
        }
    }

    pub fn gui_dir(&self) -> PathBuf {
        self.cfg.cgroup_root.join(&self.cfg.gui_rel)
    }

    pub fn background_dir(&self) -> PathBuf {
        self.cfg.cgroup_root.join(&self.cfg.background_rel)
    }

    pub fn top_app_dir(&self) -> PathBuf {
        if self.has_v2_top_app {
            self.cfg.cgroup_root.join(&self.cfg.top_app_rel)
        } else if let Some(ref cpuset) = self.cfg.v1_cpuset_root {
            cpuset.join("top-app")
        } else {
            self.cfg.cgroup_root.join(&self.cfg.top_app_rel)
        }
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn is_screen_off(&self) -> bool {
        self.screen_off
    }

    pub fn is_real_cgroupfs(&self) -> bool {
        self.is_real_cgroupfs
    }

    /// Attach a PID to its appropriate v2 (`andy/gui` or `andy/background`) and Android v1
    /// (`cpuset` + `cpuctl`) cgroups based on process class and current focus state.
    pub fn attach_pid(&mut self, class: ProcessClass, pid: u32) -> io::Result<PathBuf> {
        let v2_target = match class {
            ProcessClass::Gui if self.has_v2_top_app && self.focused && !self.screen_off => {
                self.cfg.cgroup_root.join(&self.cfg.top_app_rel)
            }
            ProcessClass::Gui => self.gui_dir(),
            ProcessClass::Background => self.background_dir(),
        };
        if let Err(e) = self.move_v2_pid(pid, &v2_target) {
            if !self.is_real_cgroupfs {
                return Err(e);
            }
        }

        let v1_lane = match class {
            ProcessClass::Gui if self.focused && !self.screen_off => "top-app",
            ProcessClass::Gui => "foreground",
            ProcessClass::Background => "background",
        };
        self.move_v1_controllers(pid, v1_lane);

        if class == ProcessClass::Gui && self.focused && !self.screen_off {
            self.promoted_top_app_pids.insert(pid);
            Ok(self.top_app_dir())
        } else {
            self.promoted_top_app_pids.remove(&pid);
            Ok(v2_target)
        }
    }

    /// Reclassify an already-running PID between `gui` (frozen on screen-off) and
    /// `background` (kept unfrozen), propagating cgroup v2 errors and clearing any
    /// prior `top-app` promotion when moving to `background` so a later unfocus
    /// never pulls it back into `andy/gui`.
    pub fn set_process_class(&mut self, pid: u32, class: ProcessClass) -> io::Result<PathBuf> {
        let v2_target = match class {
            ProcessClass::Gui if self.has_v2_top_app && self.focused && !self.screen_off => {
                self.cfg.cgroup_root.join(&self.cfg.top_app_rel)
            }
            ProcessClass::Gui => self.gui_dir(),
            ProcessClass::Background => self.background_dir(),
        };
        self.move_v2_pid(pid, &v2_target)?;

        let v1_lane = match class {
            ProcessClass::Gui if self.focused && !self.screen_off => "top-app",
            ProcessClass::Gui => "foreground",
            ProcessClass::Background => "background",
        };
        self.move_v1_controllers(pid, v1_lane);

        if class == ProcessClass::Gui && self.focused && !self.screen_off {
            self.promoted_top_app_pids.insert(pid);
            Ok(self.top_app_dir())
        } else {
            self.promoted_top_app_pids.remove(&pid);
            Ok(v2_target)
        }
    }

    /// Remove a dead/exited PID from tracked top-app sets and mock `cgroup.procs` files.
    pub fn remove_dead_pid(&mut self, pid: u32) {
        self.promoted_top_app_pids.remove(&pid);
        if self.is_real_cgroupfs {
            return;
        }
        let mut dirs = vec![self.gui_dir(), self.background_dir()];
        if self.has_v2_top_app {
            dirs.push(self.cfg.cgroup_root.join(&self.cfg.top_app_rel));
        }
        for root in [&self.cfg.v1_cpuset_root, &self.cfg.v1_cpuctl_root]
            .into_iter()
            .flatten()
        {
            for lane in ["top-app", "andy-gui", "foreground", "background"] {
                dirs.push(root.join(lane));
            }
        }
        for dir in dirs {
            let _ = remove_pid_from_mock_file(&dir.join("cgroup.procs"), pid);
        }
    }

    /// Foreground handoff: promote active Linux GUI PIDs into Android's `top-app` lane
    /// (`/dev/cpuset/top-app` + `/dev/cpuctl/top-app` on GKI 5.10 hybrid cgroups, or v2 `top-app`)
    /// on `focus`, and demote them back to `foreground` / `andy/gui` on `unfocus`.
    pub fn set_focus(&mut self, focused: bool, tracked_gui_pids: &[u32]) -> io::Result<usize> {
        if focused && self.screen_off {
            self.write_gui_freeze(false)?;
            self.screen_off = false;
        }

        let mut pids: BTreeSet<u32> = tracked_gui_pids.iter().copied().collect();
        if let Ok(existing) = read_pids(&self.gui_dir().join("cgroup.procs")) {
            pids.extend(existing);
        }

        let mut moved = 0usize;
        if focused {
            let v2_top = self.cfg.cgroup_root.join(&self.cfg.top_app_rel);
            for pid in pids {
                let mut ok = false;
                if self.has_v2_top_app && self.move_v2_pid(pid, &v2_top).is_ok() {
                    ok = true;
                }
                if self.move_v1_controllers(pid, "top-app") {
                    ok = true;
                }
                if ok {
                    self.promoted_top_app_pids.insert(pid);
                    moved += 1;
                }
            }
            self.apply_v1_gui_uclamp(true);
            self.focused = true;
            Ok(moved)
        } else {
            pids.extend(self.promoted_top_app_pids.iter().copied());
            // Only scan shared v2 `top-app` for stray session-UID descendants when v2 `top-app`
            // exists. On hybrid Android GKI 5.10 (`!self.has_v2_top_app`), Linux GUI tasks remain
            // in `self.gui_dir()` while focused (already collected above) and scanning shared v1
            // `/dev/cpuset/top-app` would probe `/proc/<pid>/status` for unrelated Android apps.
            if self.has_v2_top_app {
                if let Some(session_uid) = self.cfg.session_uid {
                    let top_dir = self.cfg.cgroup_root.join(&self.cfg.top_app_rel);
                    if let Ok(top_pids) = read_pids(&top_dir.join("cgroup.procs")) {
                        for pid in top_pids {
                            if pid_owned_by_uid(pid, session_uid) {
                                pids.insert(pid);
                            }
                        }
                    }
                }
            }
            let gui_dir = self.gui_dir();
            for pid in pids {
                let mut ok = false;
                if self.has_v2_top_app && self.move_v2_pid(pid, &gui_dir).is_ok() {
                    ok = true;
                }
                if self.move_v1_controllers(pid, "foreground") {
                    ok = true;
                }
                if ok {
                    moved += 1;
                }
            }
            self.apply_v1_gui_uclamp(false);
            self.promoted_top_app_pids.clear();
            self.focused = false;
            Ok(moved)
        }
    }

    /// Screen-off deep-sleep freeze: demotes GUI tasks out of `top-app` and writes `1` to
    /// `andy/gui/cgroup.freeze` on `screen_off` (and `0` on `screen_on`), leaving `andy/background` unfrozen.
    pub fn set_screen_off(
        &mut self,
        screen_off: bool,
        tracked_gui_pids: &[u32],
    ) -> io::Result<()> {
        if screen_off {
            if self.focused || !self.promoted_top_app_pids.is_empty() {
                self.set_focus(false, tracked_gui_pids)?;
            }
            self.apply_v1_gui_uclamp(false);
            self.write_gui_freeze(true)?;
            self.screen_off = true;
        } else {
            self.write_gui_freeze(false)?;
            self.screen_off = false;
        }
        Ok(())
    }

    /// Read current freeze state (`frozen 1` in `cgroup.events` when available,
    /// falling back to `cgroup.freeze` == `1`) for a cgroup directory.
    pub fn is_frozen(&self, dir: &Path) -> bool {
        if let Ok(events) = fs::read_to_string(dir.join("cgroup.events")) {
            for line in events.lines() {
                if let Some(val) = line.strip_prefix("frozen ") {
                    return val.trim() == "1";
                }
            }
        }
        fs::read_to_string(dir.join("cgroup.freeze"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    }

    pub fn is_gui_frozen(&self) -> bool {
        self.is_frozen(&self.gui_dir())
    }

    pub fn is_background_frozen(&self) -> bool {
        self.is_frozen(&self.background_dir())
    }

    /// Read PIDs currently listed in `dir/cgroup.procs`.
    pub fn list_pids(&self, dir: &Path) -> io::Result<Vec<u32>> {
        read_pids(&dir.join("cgroup.procs"))
    }

    fn write_gui_freeze(&self, freeze: bool) -> io::Result<()> {
        let freeze_path = self.gui_dir().join("cgroup.freeze");
        let val = if freeze { "1\n" } else { "0\n" };
        fs::write(&freeze_path, val)
    }

    fn move_v2_pid(&self, pid: u32, target_dir: &Path) -> io::Result<()> {
        let procs_path = target_dir.join("cgroup.procs");
        if self.is_real_cgroupfs {
            fs::write(&procs_path, format!("{pid}\n"))
        } else {
            let mut others = vec![self.gui_dir(), self.background_dir()];
            if self.has_v2_top_app {
                others.push(self.cfg.cgroup_root.join(&self.cfg.top_app_rel));
            }
            for other in others {
                if other != target_dir {
                    let _ = remove_pid_from_mock_file(&other.join("cgroup.procs"), pid);
                }
            }
            add_pid_to_mock_file(&procs_path, pid)
        }
    }

    fn v1_cpuctl_gui_dir(&self) -> Option<PathBuf> {
        self.cfg
            .v1_cpuctl_root
            .as_ref()
            .map(|r| r.join("andy-gui"))
            .filter(|p| p.is_dir())
    }

    /// Boost or release EAS `uclamp` on the dedicated `/dev/cpuctl/andy-gui` lane.
    /// Zero idle cost: `uclamp.min` only affects scheduling of runnable tasks (active frames)
    /// and resets to `0.00` whenever unfocused or screen-off.
    fn apply_v1_gui_uclamp(&self, boosted: bool) {
        let Some(dir) = self.v1_cpuctl_gui_dir() else {
            return;
        };
        let (min_val, lat_val) = if boosted {
            ("35.00\n", "1\n")
        } else {
            ("0.00\n", "0\n")
        };
        let is_real = self.is_real_cgroupfs || detect_cgroupfs(&dir);
        for (file, val) in [
            (dir.join("cpu.uclamp.min"), min_val),
            (dir.join("cpu.uclamp.latency_sensitive"), lat_val),
        ] {
            if is_real || file.exists() {
                let _ = fs::write(&file, val);
            }
        }
    }

    fn move_v1_controllers(&self, pid: u32, lane: &str) -> bool {
        let mut moved_any = false;
        let controllers = [
            (&self.cfg.v1_cpuset_root, lane),
            (
                &self.cfg.v1_cpuctl_root,
                if lane == "top-app" && self.v1_cpuctl_gui_dir().is_some() {
                    "andy-gui"
                } else {
                    lane
                },
            ),
        ];
        for (root_opt, target_lane) in controllers {
            let Some(root) = root_opt else {
                continue;
            };
            let target_dir = root.join(target_lane);
            let procs_path = target_dir.join("cgroup.procs");
            let tasks_path = target_dir.join("tasks");
            if self.is_real_cgroupfs || detect_cgroupfs(root) {
                let path = if procs_path.exists() {
                    procs_path
                } else {
                    tasks_path
                };
                if fs::write(&path, format!("{pid}\n")).is_ok() {
                    moved_any = true;
                }
            } else if target_dir.is_dir() {
                for other_lane in [
                    "top-app",
                    "andy-gui",
                    "foreground",
                    "background",
                    "system-background",
                ] {
                    if other_lane != target_lane {
                        let _ = remove_pid_from_mock_file(
                            &root.join(other_lane).join("cgroup.procs"),
                            pid,
                        );
                    }
                }
                if add_pid_to_mock_file(&procs_path, pid).is_ok() {
                    moved_any = true;
                }
            }
        }
        moved_any
    }
}

fn pid_owned_by_uid(pid: u32, expected_uid: u32) -> bool {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            if let Some(real_uid) = rest.split_ascii_whitespace().next() {
                return real_uid.parse::<u32>().ok() == Some(expected_uid);
            }
        }
    }
    false
}

fn detect_cgroupfs(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    let magic = stat.f_type as u64;
    magic == CGROUP2_SUPER_MAGIC || magic == CGROUP_SUPER_MAGIC
}

fn ensure_file_with_default(path: &Path, default: &str) -> io::Result<()> {
    if !path.exists() {
        fs::write(path, default)?;
    }
    Ok(())
}

fn read_pids(path: &Path) -> io::Result<Vec<u32>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut pids = Vec::new();
    for line in content.lines() {
        if let Ok(pid) = line.trim().parse::<u32>() {
            pids.push(pid);
        }
    }
    Ok(pids)
}

fn add_pid_to_mock_file(path: &Path, pid: u32) -> io::Result<()> {
    let mut pids = read_pids(path).unwrap_or_default();
    if !pids.contains(&pid) {
        pids.push(pid);
    }
    write_mock_pids(path, &pids)
}

fn remove_pid_from_mock_file(path: &Path, pid: u32) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut pids = read_pids(path)?;
    let before = pids.len();
    pids.retain(|&p| p != pid);
    if pids.len() != before {
        write_mock_pids(path, &pids)?;
    }
    Ok(())
}

fn write_mock_pids(path: &Path, pids: &[u32]) -> io::Result<()> {
    let mut out = String::new();
    for pid in pids {
        out.push_str(&pid.to_string());
        out.push('\n');
    }
    fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "andy-cgroup-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn focus_handoff_and_screen_off_freeze_preserve_background_and_android_top_app() {
        let root = temp_dir("handoff");
        fs::create_dir_all(root.join("top-app")).unwrap();
        fs::write(root.join("top-app/cgroup.procs"), "9999\n").unwrap();

        let cfg = CgroupConfig {
            cgroup_root: root.clone(),
            ..Default::default()
        };
        let mut mgr = CgroupManager::init(cfg).unwrap();
        assert!(!mgr.is_real_cgroupfs());

        let gui_pid = 42001;
        let bg_pid = 42002;
        mgr.attach_pid(ProcessClass::Gui, gui_pid).unwrap();
        mgr.attach_pid(ProcessClass::Background, bg_pid).unwrap();

        assert_eq!(mgr.list_pids(&mgr.gui_dir()).unwrap(), vec![gui_pid]);
        assert_eq!(mgr.list_pids(&mgr.background_dir()).unwrap(), vec![bg_pid]);

        mgr.set_focus(true, &[gui_pid]).unwrap();
        assert!(mgr.is_focused());
        assert!(mgr.list_pids(&mgr.gui_dir()).unwrap().is_empty());
        assert_eq!(
            mgr.list_pids(&mgr.top_app_dir()).unwrap(),
            vec![9999, gui_pid]
        );
        assert_eq!(mgr.list_pids(&mgr.background_dir()).unwrap(), vec![bg_pid]);

        mgr.set_screen_off(true, &[gui_pid]).unwrap();
        assert!(mgr.is_screen_off());
        assert!(!mgr.is_focused());
        assert!(mgr.is_gui_frozen());
        assert!(!mgr.is_background_frozen());
        assert_eq!(mgr.list_pids(&mgr.top_app_dir()).unwrap(), vec![9999]);
        assert_eq!(mgr.list_pids(&mgr.gui_dir()).unwrap(), vec![gui_pid]);
        assert_eq!(mgr.list_pids(&mgr.background_dir()).unwrap(), vec![bg_pid]);

        mgr.set_screen_off(false, &[gui_pid]).unwrap();
        assert!(!mgr.is_screen_off());
        assert!(!mgr.is_gui_frozen());
        assert!(!mgr.is_background_frozen());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn android_gki_510_hybrid_v1_cpuset_cpuctl_plus_v2_freezer_works_without_v2_top_app() {
        let base = temp_dir("gki510-hybrid");
        let v2_root = base.join("sys_fs_cgroup");
        let v1_cpuset = base.join("dev_cpuset");
        let v1_cpuctl = base.join("dev_cpuctl");

        for lane in ["top-app", "foreground", "background"] {
            fs::create_dir_all(v1_cpuset.join(lane)).unwrap();
            fs::create_dir_all(v1_cpuctl.join(lane)).unwrap();
        }
        // Simulate Android SurfaceFlinger/AndySurface PID 8888 inside v1 top-app.
        fs::write(v1_cpuset.join("top-app/cgroup.procs"), "8888\n").unwrap();
        fs::write(v1_cpuctl.join("top-app/cgroup.procs"), "8888\n").unwrap();

        let cfg = CgroupConfig {
            cgroup_root: v2_root.clone(),
            v1_cpuset_root: Some(v1_cpuset.clone()),
            v1_cpuctl_root: Some(v1_cpuctl.clone()),
            ..Default::default()
        };
        let mut mgr = CgroupManager::init(cfg).unwrap();
        // Verify NO fake v2 top-app directory was fabricated when v1 hierarchies exist!
        assert!(!v2_root.join("top-app").exists());

        let gui_pid = 51001;
        let bg_pid = 51002;
        mgr.attach_pid(ProcessClass::Gui, gui_pid).unwrap();
        mgr.attach_pid(ProcessClass::Background, bg_pid).unwrap();

        // Initially unfocused: GUI lives in v2 andy/gui AND v1 foreground; BG lives in v2 andy/background AND v1 background.
        assert_eq!(mgr.list_pids(&mgr.gui_dir()).unwrap(), vec![gui_pid]);
        assert_eq!(
            mgr.list_pids(&v1_cpuset.join("foreground")).unwrap(),
            vec![gui_pid]
        );
        assert_eq!(
            mgr.list_pids(&v1_cpuctl.join("foreground")).unwrap(),
            vec![gui_pid]
        );
        assert_eq!(
            mgr.list_pids(&v1_cpuset.join("background")).unwrap(),
            vec![bg_pid]
        );

        // Focus: GUI promoted to v1 cpuset/top-app + cpuctl/top-app while staying tracked in v2 andy/gui!
        let moved = mgr.set_focus(true, &[gui_pid]).unwrap();
        assert_eq!(moved, 1);
        assert_eq!(
            mgr.list_pids(&v1_cpuset.join("top-app")).unwrap(),
            vec![8888, gui_pid]
        );
        assert_eq!(
            mgr.list_pids(&v1_cpuctl.join("top-app")).unwrap(),
            vec![8888, gui_pid]
        );
        assert!(mgr.list_pids(&v1_cpuset.join("foreground")).unwrap().is_empty());
        assert_eq!(mgr.list_pids(&mgr.gui_dir()).unwrap(), vec![gui_pid]);

        // Screen off: GUI demoted out of v1 top-app back to foreground (leaving Android 8888 intact) AND frozen in v2!
        mgr.set_screen_off(true, &[gui_pid]).unwrap();
        assert!(mgr.is_gui_frozen());
        assert!(!mgr.is_background_frozen());
        assert_eq!(
            mgr.list_pids(&v1_cpuset.join("top-app")).unwrap(),
            vec![8888]
        );
        assert_eq!(
            mgr.list_pids(&v1_cpuset.join("foreground")).unwrap(),
            vec![gui_pid]
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn is_frozen_prefers_cgroup_events_and_demotes_tracked_top_app_descendants() {
        let root = temp_dir("events-demote");
        fs::create_dir_all(root.join("top-app")).unwrap();
        fs::write(root.join("top-app/cgroup.procs"), "9999\n").unwrap();

        let cfg = CgroupConfig {
            cgroup_root: root.clone(),
            ..Default::default()
        };
        let mut mgr = CgroupManager::init(cfg).unwrap();

        let gui_leader = 43001;
        let gui_child = 43002;
        mgr.attach_pid(ProcessClass::Gui, gui_leader).unwrap();
        mgr.attach_pid(ProcessClass::Gui, gui_child).unwrap();
        mgr.set_focus(true, &[gui_leader]).unwrap();
        assert_eq!(
            mgr.list_pids(&mgr.top_app_dir()).unwrap(),
            vec![9999, gui_leader, gui_child]
        );

        // Even if caller only passes gui_leader on screen-off, promoted gui_child is demoted too.
        mgr.set_screen_off(true, &[gui_leader]).unwrap();
        assert_eq!(mgr.list_pids(&mgr.top_app_dir()).unwrap(), vec![9999]);
        let gui_pids = mgr.list_pids(&mgr.gui_dir()).unwrap();
        assert!(gui_pids.contains(&gui_leader));
        assert!(gui_pids.contains(&gui_child));

        // cgroup.events takes precedence over cgroup.freeze when present.
        fs::write(mgr.gui_dir().join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        assert!(!mgr.is_gui_frozen());
        fs::write(mgr.gui_dir().join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
        assert!(mgr.is_gui_frozen());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v1_cpuctl_andy_gui_lane_boosts_on_focus_and_drops_on_unfocus() {
        let base = temp_dir("v1-andy-gui");
        let v2 = base.join("cgroup");
        let v1_cpuset = base.join("cpuset");
        let v1_cpuctl = base.join("cpuctl");
        fs::create_dir_all(&v2).unwrap();
        for lane in ["top-app", "foreground", "background"] {
            fs::create_dir_all(v1_cpuset.join(lane)).unwrap();
            fs::create_dir_all(v1_cpuctl.join(lane)).unwrap();
        }
        let andy_gui = v1_cpuctl.join("andy-gui");
        fs::create_dir_all(&andy_gui).unwrap();
        fs::write(andy_gui.join("cpu.uclamp.min"), "0.00\n").unwrap();
        fs::write(andy_gui.join("cpu.uclamp.latency_sensitive"), "0\n").unwrap();
        fs::write(v1_cpuctl.join("top-app/cpu.uclamp.min"), "0.00\n").unwrap();

        let cfg = CgroupConfig {
            cgroup_root: v2.clone(),
            v1_cpuset_root: Some(v1_cpuset.clone()),
            v1_cpuctl_root: Some(v1_cpuctl.clone()),
            ..Default::default()
        };
        let mut mgr = CgroupManager::init(cfg).unwrap();

        let gui_pid = 44001;
        mgr.attach_pid(ProcessClass::Gui, gui_pid).unwrap();
        mgr.set_focus(true, &[gui_pid]).unwrap();

        assert_eq!(mgr.list_pids(&v1_cpuset.join("top-app")).unwrap(), vec![gui_pid]);
        assert_eq!(mgr.list_pids(&andy_gui).unwrap(), vec![gui_pid]);
        assert!(mgr.list_pids(&v1_cpuctl.join("top-app")).unwrap().is_empty());
        assert_eq!(fs::read_to_string(andy_gui.join("cpu.uclamp.min")).unwrap(), "35.00\n");
        assert_eq!(
            fs::read_to_string(andy_gui.join("cpu.uclamp.latency_sensitive")).unwrap(),
            "1\n"
        );
        // Never mutates Android's global /dev/cpuctl/top-app.
        assert_eq!(
            fs::read_to_string(v1_cpuctl.join("top-app/cpu.uclamp.min")).unwrap(),
            "0.00\n"
        );

        mgr.set_focus(false, &[gui_pid]).unwrap();
        assert_eq!(mgr.list_pids(&v1_cpuset.join("foreground")).unwrap(), vec![gui_pid]);
        assert_eq!(mgr.list_pids(&v1_cpuctl.join("foreground")).unwrap(), vec![gui_pid]);
        assert!(mgr.list_pids(&andy_gui).unwrap().is_empty());
        assert_eq!(fs::read_to_string(andy_gui.join("cpu.uclamp.min")).unwrap(), "0.00\n");
        assert_eq!(
            fs::read_to_string(andy_gui.join("cpu.uclamp.latency_sensitive")).unwrap(),
            "0\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn set_process_class_moves_pid_to_background_and_survives_unfocus() {
        let base = temp_dir("reclassify-bg");
        let v2 = base.join("cgroup");
        let v1_cpuset = base.join("cpuset");
        let v1_cpuctl = base.join("cpuctl");
        fs::create_dir_all(&v2).unwrap();
        for lane in ["top-app", "andy-gui", "foreground", "background"] {
            fs::create_dir_all(v1_cpuset.join(lane)).unwrap();
            fs::create_dir_all(v1_cpuctl.join(lane)).unwrap();
        }
        let cfg = CgroupConfig {
            cgroup_root: v2.clone(),
            v1_cpuset_root: Some(v1_cpuset.clone()),
            v1_cpuctl_root: Some(v1_cpuctl.clone()),
            ..Default::default()
        };
        let mut mgr = CgroupManager::init(cfg).unwrap();
        let pid = 55001;
        mgr.attach_pid(ProcessClass::Gui, pid).unwrap();
        mgr.set_focus(true, &[pid]).unwrap();
        assert_eq!(mgr.list_pids(&v1_cpuset.join("top-app")).unwrap(), vec![pid]);

        let cg = mgr.set_process_class(pid, ProcessClass::Background).unwrap();
        assert_eq!(cg, mgr.background_dir());
        assert_eq!(mgr.list_pids(&mgr.background_dir()).unwrap(), vec![pid]);
        assert!(mgr.list_pids(&mgr.gui_dir()).unwrap().is_empty());
        assert_eq!(mgr.list_pids(&v1_cpuset.join("background")).unwrap(), vec![pid]);
        assert_eq!(mgr.list_pids(&v1_cpuctl.join("background")).unwrap(), vec![pid]);

        // Screen-off demotion must NOT pull the reclassified PID back into `andy/gui` or `foreground`.
        mgr.set_screen_off(true, &[]).unwrap();
        assert!(mgr.is_gui_frozen());
        assert!(!mgr.is_background_frozen());
        assert_eq!(mgr.list_pids(&mgr.background_dir()).unwrap(), vec![pid]);
        assert_eq!(mgr.list_pids(&v1_cpuset.join("background")).unwrap(), vec![pid]);
        assert!(mgr.list_pids(&mgr.gui_dir()).unwrap().is_empty());

        let _ = fs::remove_dir_all(&base);
    }
}
