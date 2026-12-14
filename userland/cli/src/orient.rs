//! Generic WM/DE-agnostic orientation arbiter (`andy orient-daemon`).
//!
//! Unifies three event-driven sources with zero polling:
//!   1. `net.hadess.SensorProxy` (accelerometer orientation + on-demand claim/release)
//!   2. `org.andy.Display` (`AppOrientationHints` / `OrientationHintsChanged` + `SetDisplayTransform`)
//!   3. Linux `inotify` watches on the rotation-lock file and runtime orientation-hint directory,
//!      plus an optional compositor active-window Unix socket (`activewindow>><class>,...`).

use futures_lite::StreamExt;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{Duration, Instant};

const SENSOR_BUS: &str = "net.hadess.SensorProxy";
const SENSOR_PATH: &str = "/net/hadess/SensorProxy";
const DISPLAY_BUS: &str = "org.andy.Display";
const DISPLAY_PATH: &str = "/org/andy/Display";

const NATURAL_LANDSCAPE_TRANSFORM: i32 = 3;
const REVERSE_LANDSCAPE_TRANSFORM: i32 = 1;
const DEFAULT_SETTLE: Duration = Duration::from_millis(400);
const DEFAULT_COOLDOWN: Duration = Duration::from_millis(750);

/// Pure monotonic settle + post-commit cooldown debouncer for sensor-driven
/// rotations. Explicit overrides (lockscreen, rotation lock, app orientation
/// hints) bypass debounce immediately; when idle `next_deadline()` is `None`
/// so the daemon never arms a periodic timer.
#[derive(Debug, Clone)]
pub struct RotationDebouncer {
    settle: Duration,
    cooldown: Duration,
    committed: i32,
    pending: Option<i32>,
    deadline: Option<Instant>,
    last_commit: Option<Instant>,
}

impl RotationDebouncer {
    pub fn new(initial_transform: i32, settle: Duration, cooldown: Duration) -> Self {
        Self {
            settle,
            cooldown,
            committed: initial_transform,
            pending: None,
            deadline: None,
            last_commit: None,
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn cancel_pending(&mut self) {
        self.pending = None;
        self.deadline = None;
    }

    pub fn mark_committed(&mut self, transform: i32, now: Instant) {
        self.committed = transform;
        self.pending = None;
        self.deadline = None;
        self.last_commit = Some(now);
    }

    pub fn observe(&mut self, target: i32, immediate: bool, now: Instant) -> Option<i32> {
        if immediate {
            self.cancel_pending();
            return (target != self.committed).then_some(target);
        }
        if target == self.committed {
            self.cancel_pending();
            return None;
        }
        if self.pending != Some(target) {
            let settle_at = now + self.settle;
            let cool_at = self
                .last_commit
                .map(|t| t + self.cooldown)
                .unwrap_or(now);
            self.pending = Some(target);
            self.deadline = Some(settle_at.max(cool_at));
        }
        None
    }

    pub fn take_due(&mut self, now: Instant) -> Option<i32> {
        let due = self.deadline?;
        if now < due {
            return None;
        }
        let target = self.pending.take();
        self.deadline = None;
        target.filter(|&t| t != self.committed)
    }
}

fn is_immediate_override(screen_locked: bool, rotation_locked: bool, window_hint: &str) -> bool {
    if screen_locked || rotation_locked {
        return true;
    }
    matches!(
        window_hint.trim().to_ascii_lowercase().as_str(),
        "landscape"
            | "sensor_landscape"
            | "user_landscape"
            | "reverse_landscape"
            | "portrait"
            | "sensor_portrait"
            | "user_portrait"
            | "reverse_portrait"
            | "locked"
    )
}

fn sensor_to_transform(orientation: &str) -> i32 {
    match orientation {
        "left-up" => 1,
        "bottom-up" => 2,
        "right-up" => 3,
        _ => 0,
    }
}

/// Pure deterministic orientation arbiter (100% compositor-agnostic).
pub fn resolve_target_transform(
    screen_locked: bool,
    rotation_locked: bool,
    locked_transform: i32,
    sensor_orientation: &str,
    window_hint: &str,
    current_transform: i32,
) -> i32 {
    if screen_locked {
        return 0;
    }

    let hint = window_hint.trim().to_ascii_lowercase();
    let sensor_t = sensor_to_transform(sensor_orientation);

    match hint.as_str() {
        "landscape" => NATURAL_LANDSCAPE_TRANSFORM,
        "sensor_landscape" | "user_landscape" => {
            if sensor_orientation == "left-up" {
                REVERSE_LANDSCAPE_TRANSFORM
            } else if sensor_orientation == "right-up" {
                NATURAL_LANDSCAPE_TRANSFORM
            } else if current_transform == NATURAL_LANDSCAPE_TRANSFORM
                || current_transform == REVERSE_LANDSCAPE_TRANSFORM
            {
                current_transform
            } else {
                NATURAL_LANDSCAPE_TRANSFORM
            }
        }
        "reverse_landscape" => REVERSE_LANDSCAPE_TRANSFORM,
        "portrait" | "sensor_portrait" | "user_portrait" => 0,
        "reverse_portrait" => 2,
        "locked" => current_transform,
        _ => {
            if rotation_locked {
                return locked_transform;
            }
            if sensor_t == 2 && hint != "full_sensor" {
                return if matches!(current_transform, 0 | 1 | 3) {
                    current_transform
                } else {
                    0
                };
            }
            sensor_t
        }
    }
}

fn read_rotation_lock(lock_file: Option<&Path>) -> (bool, i32) {
    let Some(p) = lock_file else {
        return (false, 0);
    };
    if !p.exists() {
        return (false, 0);
    }
    let raw = std::fs::read_to_string(p).unwrap_or_default();
    let t = raw.trim().parse::<i32>().unwrap_or(0);
    (true, if (0..=3).contains(&t) { t } else { 0 })
}

fn read_hint_for_class(
    class_name: &str,
    dbus_hints: &HashMap<String, String>,
    hint_dir: Option<&Path>,
) -> String {
    if class_name.is_empty() {
        return "auto".into();
    }
    let pkg = class_name
        .strip_prefix("andy-android-")
        .or_else(|| class_name.strip_prefix("andy-app-"))
        .unwrap_or(class_name);
    if let Some(h) = dbus_hints.get(pkg).or_else(|| dbus_hints.get(class_name)) {
        if !h.is_empty() {
            return h.clone();
        }
    }
    if let Some(dir) = hint_dir {
        for cand in [class_name, pkg] {
            if let Ok(text) = std::fs::read_to_string(dir.join(cand)) {
                let s = text.trim();
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    "auto".into()
}

async fn query_is_locked(cmd: Option<&str>) -> bool {
    let Some(c) = cmd else { return false; };
    Command::new(c)
        .output()
        .await
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

async fn apply_transform(set_cmd: Option<&str>, transform: i32) -> bool {
    let Some(c) = set_cmd else { return true; };
    Command::new(c)
        .arg(transform.to_string())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
struct InotifyWatcher {
    fd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
}

#[cfg(unix)]
impl InotifyWatcher {
    fn new(dirs: &[PathBuf]) -> Option<Self> {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;

        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM;
        for dir in dirs {
            let _ = std::fs::create_dir_all(dir);
            if let Ok(cs) = CString::new(dir.as_os_str().as_encoded_bytes()) {
                unsafe {
                    libc::inotify_add_watch(owned.as_raw_fd(), cs.as_ptr(), mask);
                }
            }
        }
        #[allow(deprecated)]
        tokio::io::unix::AsyncFd::new(owned)
            .ok()
            .map(|fd| Self { fd })
    }

    async fn wait_event(&self) -> bool {
        let Ok(mut guard) = self.fd.readable().await else {
            return false;
        };
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::read(
                    self.fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
        guard.clear_ready();
        true
    }
}

async fn query_sensor_orientation(conn: &zbus::Connection) -> String {
    let Ok(b) = zbus::fdo::PropertiesProxy::builder(conn).destination(SENSOR_BUS) else {
        return "normal".into();
    };
    let Ok(b) = b.path(SENSOR_PATH) else {
        return "normal".into();
    };
    let Ok(proxy) = b.build().await else {
        return "normal".into();
    };
    let Ok(iface) = zbus::names::InterfaceName::try_from(SENSOR_BUS) else {
        return "normal".into();
    };
    match proxy.get(iface, "AccelerometerOrientation").await {
        Ok(val) => {
            if let zbus::zvariant::Value::Str(s) = zbus::zvariant::Value::from(val) {
                s.to_string()
            } else {
                "normal".into()
            }
        }
        Err(_) => "normal".into(),
    }
}

async fn query_display_hints(conn: &zbus::Connection) -> HashMap<String, String> {
    let Ok(b) = zbus::fdo::PropertiesProxy::builder(conn).destination(DISPLAY_BUS) else {
        return HashMap::new();
    };
    let Ok(b) = b.path(DISPLAY_PATH) else {
        return HashMap::new();
    };
    let Ok(proxy) = b.build().await else {
        return HashMap::new();
    };
    let Ok(iface) = zbus::names::InterfaceName::try_from(DISPLAY_BUS) else {
        return HashMap::new();
    };
    match proxy.get(iface, "AppOrientationHints").await {
        Ok(val) => {
            if let zbus::zvariant::Value::Str(s) = zbus::zvariant::Value::from(val) {
                serde_json::from_str::<HashMap<String, String>>(s.as_str()).unwrap_or_default()
            } else {
                HashMap::new()
            }
        }
        Err(_) => HashMap::new(),
    }
}

async fn set_sensor_claim(conn: &zbus::Connection, claim: bool) {
    let method = if claim {
        "ClaimAccelerometer"
    } else {
        "ReleaseAccelerometer"
    };
    let _ = conn
        .call_method(Some(SENSOR_BUS), SENSOR_PATH, Some(SENSOR_BUS), method, &())
        .await;
}

async fn sync_display_transform(conn: &zbus::Connection, transform: i32) {
    let _ = conn
        .call_method(
            Some(DISPLAY_BUS),
            DISPLAY_PATH,
            Some(DISPLAY_BUS),
            "SetDisplayTransform",
            &(transform as u32),
        )
        .await;
}

pub fn run_orient_daemon(rest: &[String]) -> ExitCode {
    let mut lock_file: Option<PathBuf> = None;
    let mut hint_dir: Option<PathBuf> = None;
    let mut window_socket: Option<PathBuf> = None;
    let mut set_cmd: Option<String> = None;
    let mut is_locked_cmd: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--lock-file" if i + 1 < rest.len() => {
                lock_file = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--hint-dir" if i + 1 < rest.len() => {
                hint_dir = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--window-socket" if i + 1 < rest.len() => {
                window_socket = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--set-cmd" if i + 1 < rest.len() => {
                set_cmd = Some(rest[i + 1].clone());
                i += 2;
            }
            "--is-locked-cmd" if i + 1 < rest.len() => {
                is_locked_cmd = Some(rest[i + 1].clone());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async move {
        let conn = match zbus::Connection::system().await {
            Ok(c) => c,
            Err(_) => match zbus::Connection::session().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("andy orient-daemon: D-Bus connect failed: {e}");
                    return ExitCode::FAILURE;
                }
            },
        };

        if let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await {
            for rule_str in [
                "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/net/hadess/SensorProxy'",
                "type='signal',interface='org.andy.Display',member='OrientationHintsChanged',path='/org/andy/Display'",
                "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='net.hadess.SensorProxy'",
                "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.andy.Display'",
            ] {
                if let Ok(rule) = zbus::MatchRule::try_from(rule_str) {
                    let _ = dbus_proxy.add_match_rule(rule).await;
                }
            }
        }

        let mut watch_dirs: Vec<PathBuf> = Vec::new();
        if let Some(ref lf) = lock_file {
            if let Some(parent) = lf.parent() {
                watch_dirs.push(parent.to_path_buf());
            }
        }
        if let Some(ref hd) = hint_dir {
            watch_dirs.push(hd.clone());
        }
        #[cfg(unix)]
        let inotify = InotifyWatcher::new(&watch_dirs);

        let mut sensor_orientation = query_sensor_orientation(&conn).await;
        let mut dbus_hints = query_display_hints(&conn).await;
        let mut active_class = String::new();
        let mut current_transform: i32 = 0;
        let mut sensor_claimed = false;
        let mut debouncer = RotationDebouncer::new(0, DEFAULT_SETTLE, DEFAULT_COOLDOWN);

        let mut win_reader: Option<BufReader<UnixStream>> = if let Some(ref sp) = window_socket {
            UnixStream::connect(sp).await.ok().map(BufReader::new)
        } else {
            None
        };
        let mut next_sock_retry: Option<Instant> = if window_socket.is_some() && win_reader.is_none() {
            Some(Instant::now() + Duration::from_secs(2))
        } else {
            None
        };

        #[allow(clippy::too_many_arguments)]
        async fn reconcile(
            conn: &zbus::Connection,
            lock_file: Option<&Path>,
            hint_dir: Option<&Path>,
            is_locked_cmd: Option<&str>,
            set_cmd: Option<&str>,
            sensor_orientation: &str,
            dbus_hints: &HashMap<String, String>,
            active_class: &str,
            current_transform: &mut i32,
            sensor_claimed: &mut bool,
            debouncer: &mut RotationDebouncer,
            initial: bool,
        ) {
            let (rot_locked, locked_t) = read_rotation_lock(lock_file);
            let hint = read_hint_for_class(active_class, dbus_hints, hint_dir);
            // When locked (or active_class is empty at boot on lockscreen), do not claim the
            // physical accelerometer so the SoC sensor hub stays asleep (0 wakeups/5s).
            let screen_locked = if *current_transform != 0 || active_class.is_empty() {
                query_is_locked(is_locked_cmd).await
            } else {
                false
            };
            let want_claim = !screen_locked
                && (!rot_locked
                    || matches!(
                        hint.as_str(),
                        "sensor_landscape" | "user_landscape" | "full_sensor"
                    ));
            let immediate = initial || is_immediate_override(screen_locked, rot_locked, &hint);
            if want_claim != *sensor_claimed {
                *sensor_claimed = want_claim;
                set_sensor_claim(conn, want_claim).await;
            }
            if !immediate && sensor_orientation.eq_ignore_ascii_case("undefined") {
                debouncer.cancel_pending();
                return;
            }
            let target = resolve_target_transform(
                screen_locked,
                rot_locked,
                locked_t,
                sensor_orientation,
                &hint,
                *current_transform,
            );
            let now = Instant::now();
            if let Some(commit_t) = debouncer.observe(target, immediate, now) {
                if apply_transform(set_cmd, commit_t).await {
                    *current_transform = commit_t;
                    debouncer.mark_committed(commit_t, now);
                    sync_display_transform(conn, commit_t).await;
                }
            }
        }

        reconcile(
            &conn,
            lock_file.as_deref(),
            hint_dir.as_deref(),
            is_locked_cmd.as_deref(),
            set_cmd.as_deref(),
            &sensor_orientation,
            &dbus_hints,
            &active_class,
            &mut current_transform,
            &mut sensor_claimed,
            &mut debouncer,
            true,
        )
        .await;

        let mut dbus_stream = zbus::MessageStream::from(&conn);
        let mut line_buf = String::new();
        let mut exit_code = ExitCode::SUCCESS;
        #[cfg(unix)]
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

        loop {
            let retry_sleep = async {
                if let Some(when) = next_sock_retry {
                    tokio::time::sleep_until(when).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let debounce_sleep = async {
                if let Some(when) = debouncer.next_deadline() {
                    tokio::time::sleep_until(when).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let inotify_fut = async {
                #[cfg(unix)]
                {
                    if let Some(ref w) = inotify {
                        return w.wait_event().await;
                    }
                }
                std::future::pending::<bool>().await
            };
            let win_fut = async {
                if let Some(ref mut r) = win_reader {
                    line_buf.clear();
                    r.read_line(&mut line_buf).await
                } else {
                    std::future::pending::<std::io::Result<usize>>().await
                }
            };
            let sigterm_fut = async {
                #[cfg(unix)]
                {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                        return;
                    }
                }
                std::future::pending::<()>().await
            };

            let mut changed = false;
            let mut debounce_fired = false;
            tokio::select! {
                msg_opt = dbus_stream.next() => {
                    match msg_opt {
                        Some(Ok(msg)) => {
                            if msg.message_type() == zbus::message::Type::Signal {
                                let hdr = msg.header();
                                let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
                                let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
                                if path == SENSOR_PATH && member == "PropertiesChanged" {
                                    if let Ok((_iface, changed_props, _invalidated)) =
                                        msg.body().deserialize::<(String, HashMap<String, zbus::zvariant::OwnedValue>, Vec<String>)>()
                                    {
                                        if let Some(val) = changed_props.get("AccelerometerOrientation") {
                                            if let Ok(s) = <String as TryFrom<&zbus::zvariant::Value<'_>>>::try_from(&**val) {
                                                sensor_orientation = s;
                                                changed = true;
                                            }
                                        }
                                    } else {
                                        sensor_orientation = query_sensor_orientation(&conn).await;
                                        changed = true;
                                    }
                                } else if path == SENSOR_PATH || member == "NameOwnerChanged" {
                                    sensor_orientation = query_sensor_orientation(&conn).await;
                                    changed = true;
                                }
                                if path == DISPLAY_PATH || member == "OrientationHintsChanged" || member == "NameOwnerChanged" {
                                    dbus_hints = query_display_hints(&conn).await;
                                    changed = true;
                                }
                            }
                        }
                        Some(Err(e)) => {
                            eprintln!("andy orient-daemon: D-Bus stream error: {e}");
                            exit_code = ExitCode::FAILURE;
                            break;
                        }
                        None => {
                            eprintln!("andy orient-daemon: D-Bus stream closed; exiting for restart");
                            exit_code = ExitCode::FAILURE;
                            break;
                        }
                    }
                }
                ev = inotify_fut => {
                    if ev { changed = true; }
                }
                res = win_fut => {
                    match res {
                        Ok(0) | Err(_) => {
                            win_reader = None;
                            next_sock_retry = Some(Instant::now() + Duration::from_secs(2));
                        }
                        Ok(_) => {
                            let trimmed = line_buf.trim();
                            if let Some(rest) = trimmed.strip_prefix("activewindow>>") {
                                let cls = rest.split(',').next().unwrap_or("").trim();
                                if cls != active_class {
                                    active_class = cls.to_string();
                                    changed = true;
                                }
                            } else if trimmed.starts_with("openlayer>>") || trimmed.starts_with("closelayer>>") {
                                changed = true;
                            }
                        }
                    }
                }
                _ = retry_sleep => {
                    next_sock_retry = None;
                    if let Some(ref sp) = window_socket {
                        if let Ok(s) = UnixStream::connect(sp).await {
                            win_reader = Some(BufReader::new(s));
                        } else {
                            next_sock_retry = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                }
                _ = debounce_sleep => {
                    debounce_fired = true;
                }
                _ = tokio::signal::ctrl_c() => break,
                _ = sigterm_fut => break,
            }

            if debounce_fired {
                let now = Instant::now();
                if let Some(commit_t) = debouncer.take_due(now) {
                    if apply_transform(set_cmd.as_deref(), commit_t).await {
                        current_transform = commit_t;
                        debouncer.mark_committed(commit_t, now);
                        sync_display_transform(&conn, commit_t).await;
                    }
                }
            }

            if changed {
                reconcile(
                    &conn,
                    lock_file.as_deref(),
                    hint_dir.as_deref(),
                    is_locked_cmd.as_deref(),
                    set_cmd.as_deref(),
                    &sensor_orientation,
                    &dbus_hints,
                    &active_class,
                    &mut current_transform,
                    &mut sensor_claimed,
                    &mut debouncer,
                    false,
                )
                .await;
            }
        }

        if sensor_claimed {
            set_sensor_claim(&conn, false).await;
        }
        exit_code
    })
}

#[cfg(test)]
mod tests {
    use super::{
        is_immediate_override, resolve_target_transform, RotationDebouncer, DEFAULT_COOLDOWN,
        DEFAULT_SETTLE,
    };
    use tokio::time::{Duration, Instant};

    #[test]
    fn lockscreen_forces_portrait() {
        assert_eq!(
            resolve_target_transform(true, false, 0, "right-up", "sensor_landscape", 3),
            0
        );
    }

    #[test]
    fn landscape_game_overrides_rotation_lock() {
        assert_eq!(
            resolve_target_transform(false, true, 0, "normal", "sensor_landscape", 0),
            3
        );
        assert_eq!(
            resolve_target_transform(false, true, 0, "left-up", "sensor_landscape", 3),
            1
        );
    }

    #[test]
    fn leaving_landscape_game_restores_portrait() {
        assert_eq!(
            resolve_target_transform(false, true, 0, "normal", "auto", 3),
            0
        );
    }

    #[test]
    fn bottom_up_ignored_unless_full_sensor() {
        assert_eq!(
            resolve_target_transform(false, false, 0, "bottom-up", "auto", 0),
            0
        );
        assert_eq!(
            resolve_target_transform(false, false, 0, "bottom-up", "full_sensor", 0),
            2
        );
    }

    #[test]
    fn debouncer_idle_has_no_deadline_and_commits_after_settle() {
        let t0 = Instant::now();
        let mut d = RotationDebouncer::new(0, DEFAULT_SETTLE, DEFAULT_COOLDOWN);
        assert_eq!(d.next_deadline(), None);
        assert_eq!(d.observe(3, false, t0), None);
        assert_eq!(d.next_deadline(), Some(t0 + DEFAULT_SETTLE));
        assert_eq!(d.take_due(t0 + Duration::from_millis(399)), None);
        assert_eq!(d.take_due(t0 + DEFAULT_SETTLE), Some(3));
        d.mark_committed(3, t0 + DEFAULT_SETTLE);
        assert_eq!(d.next_deadline(), None);
    }

    #[test]
    fn debouncer_cancels_on_jitter_or_flat() {
        let t0 = Instant::now();
        let mut d = RotationDebouncer::new(0, DEFAULT_SETTLE, DEFAULT_COOLDOWN);
        assert_eq!(d.observe(3, false, t0), None);
        assert!(d.next_deadline().is_some());
        // Returning to committed orientation cancels pending tilt.
        assert_eq!(d.observe(0, false, t0 + Duration::from_millis(150)), None);
        assert_eq!(d.next_deadline(), None);
        // Flat ("undefined") cancels pending tilt mid-settle.
        assert_eq!(d.observe(1, false, t0 + Duration::from_millis(200)), None);
        assert!(d.next_deadline().is_some());
        d.cancel_pending();
        assert_eq!(d.next_deadline(), None);
        assert_eq!(d.take_due(t0 + Duration::from_secs(5)), None);
    }

    #[test]
    fn debouncer_enforces_post_commit_cooldown() {
        let t0 = Instant::now();
        let mut d = RotationDebouncer::new(0, DEFAULT_SETTLE, DEFAULT_COOLDOWN);
        d.mark_committed(3, t0);
        // Sensor flips back 100ms after commit -> must wait until t0 + 750ms, not t0 + 500ms.
        assert_eq!(d.observe(0, false, t0 + Duration::from_millis(100)), None);
        assert_eq!(d.next_deadline(), Some(t0 + DEFAULT_COOLDOWN));
        assert_eq!(d.take_due(t0 + Duration::from_millis(500)), None);
        assert_eq!(d.take_due(t0 + DEFAULT_COOLDOWN), Some(0));
    }

    #[test]
    fn debouncer_immediate_overrides_bypass_settle_and_cooldown() {
        let t0 = Instant::now();
        let mut d = RotationDebouncer::new(0, DEFAULT_SETTLE, DEFAULT_COOLDOWN);
        d.mark_committed(0, t0);
        assert!(is_immediate_override(true, false, "auto"));
        assert!(is_immediate_override(false, true, "auto"));
        assert!(is_immediate_override(false, false, "landscape"));
        assert!(!is_immediate_override(false, false, "auto"));
        assert!(!is_immediate_override(false, false, "full_sensor"));
        assert_eq!(d.observe(3, true, t0 + Duration::from_millis(50)), Some(3));
        assert_eq!(d.next_deadline(), None);
    }
}
