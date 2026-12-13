//! Unified WM/DE-agnostic multicall binary `andy` — core Fusion OS substrate CLI,
//! single-process `andyd` Freedesktop + `org.andy.*` D-Bus/Varlink/Mesh daemon,
//! `andy-activate` zero-Python `epoll` lazy socket activator, `brightnessctl` shim,
//! and DSU dual-boot packager compiled into ONE static ARM64 binary.
//!
//! 100% independent of any window manager or desktop profile (zero Hyprland coupling,
//! zero desktop-profile defaults, zero benchmark/demo bloat).

mod orient;

use andy_share::router::{classify_uri, RouteDecision, RouterConfig};
use andy_bringup::doctor::run_bringup_doctor;
use andy_bringup::dsu::prepare_dsu_dualboot_package;
use andy_bringup::session::{
    build_session_plan, prepare_bringup_configs, BringupProfile, SessionBringupConfig,
};
use andy_bringup::socket_activator::{LazyServiceSpec, MultiSocketActivator};
use andy_display::guard::{WindowEmbedRequest, WindowEmbeddingGuard};
use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::theme_contract::ThemeTokens;
use andyd::daemon::{AndydConfig, AndydHandle};
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "andy".into());
    let base = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("andy");

    let (applet, rest): (String, Vec<String>) = if base == "andy" {
        match args.next() {
            Some(sub) => (sub, args.collect()),
            None => {
                print_applets();
                return ExitCode::SUCCESS;
            }
        }
    } else {
        (base.to_string(), args.collect())
    };

    match applet.as_str() {
        "andyd" | "daemon" => run_andyd_applet(&rest),
        "brightnessctl" | "brightness" => run_brightness_applet(&rest),
        "nmcli" => run_nmcli_applet(&rest),
        "sudo" => run_sudo_applet(&rest),
        "andy-pam-auth" | "pam-auth" => run_pam_auth_applet(&rest),
        "lock-pin" => run_lock_pin_applet(&rest),
        "torch" => run_torch_applet(&rest),
        "wifi" => run_wifi_applet(&rest),
        "camera" => run_camera_applet(&rest),
        "call" => run_varlink_call(&rest),
        "introspect" => run_varlink_introspect(&rest),
        "status" | "tools" | "interfaces" | "launch" | "hardware" | "clipboard" | "tether"
        | "biometric" | "notifications" | "modem" | "airplane" | "media" => {
            run_cli_applet(&applet, &rest)
        }
        "andy-session" | "boot" | "session" => run_session_applet(&rest),
        "andy-dsu" | "dsu" => run_dsu_applet(&rest),
        "andy-activate" | "activate" => run_activate_applet(&rest),
        "andy-snapshot" | "andy-snap" | "snapshot" => andy_snap::run_cli(&rest),
        "andy-ota" | "ota" => andy_ota::run_cli(&rest),
        "andy-auth" | "andy-tee" | "auth" => andy_tee::run_cli(&rest),
        "dbus" => run_dbus_applet(&rest),
        "orient-daemon" => orient::run_orient_daemon(&rest),
        "andy-doctor" | "doctor" => {
            let report = run_bringup_doctor();
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            ExitCode::SUCCESS
        }
        "andy-kernel" | "kernel" | "probe" => {
            let caps = HardwareCapabilities::discover_live();
            println!("{}", serde_json::to_string_pretty(&caps).unwrap());
            ExitCode::SUCCESS
        }
        "andy-share" | "open" => run_open_applet(&rest),
        "andy-display" | "display" | "guard" => {
            let Some(pkg) = rest.first() else {
                eprintln!("Usage: andy guard <android.package.name>");
                return ExitCode::from(2);
            };
            let dec = WindowEmbeddingGuard::new().evaluate(&WindowEmbedRequest {
                package_name: pkg.clone(),
                is_flag_secure: false,
                is_biometric_or_keyguard: false,
                is_active_voice_call: false,
            });
            println!("{}", serde_json::to_string_pretty(&dec).unwrap());
            ExitCode::SUCCESS
        }
        "andy-theme" | "theme" => {
            let scheme = rest
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            let tokens = ThemeTokens::from_xdg_portal(scheme, None);
            println!("{}", serde_json::to_string_pretty(&tokens).unwrap());
            ExitCode::SUCCESS
        }
        "--list" | "list" | "-h" | "--help" => {
            print_applets();
            ExitCode::SUCCESS
        }
        "-V" | "--version" => {
            println!("andy {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("andy: unknown applet '{other}'");
            print_applets();
            ExitCode::from(2)
        }
    }
}

fn run_dbus_applet(rest: &[String]) -> ExitCode {
    match rest.first().map(String::as_str) {
        Some("hold") => run_dbus_hold(&rest[1..]),
        Some("watch-prop") => run_dbus_watch_prop(&rest[1..]),
        Some("watch-mm") => run_dbus_watch_mm(&rest[1..]),
        Some("watch-exec") => run_dbus_watch_exec(&rest[1..]),
        _ => {
            eprintln!("Usage:\n  andy dbus hold [--system|--session] <bus.name>\n  andy dbus watch-prop [--system|--session] <dest> <path> <iface> <prop> [--prefix <str>] [--default <val>]\n  andy dbus watch-mm [--system|--session]\n  andy dbus watch-exec [--system|--session] [--hold <bus.name>] --match <rule>... -- <cmd> [args...]");
            ExitCode::from(2)
        }
    }
}

fn run_dbus_hold(rest: &[String]) -> ExitCode {
    let mut use_system = false;
    let mut bus_name: Option<String> = None;
    for arg in rest {
        match arg.as_str() {
            "--system" => use_system = true,
            "--session" => use_system = false,
            s if !s.starts_with('-') && bus_name.is_none() => bus_name = Some(s.to_string()),
            _ => {}
        }
    }
    let Some(name) = bus_name else {
        eprintln!("Usage: andy dbus hold [--system|--session] <bus.name>");
        return ExitCode::from(2);
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async move {
        let conn = if use_system {
            zbus::Connection::system().await
        } else {
            zbus::Connection::session().await
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("andy dbus hold: connect failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        let _ = conn.request_name_with_flags(
            name.as_str(),
            zbus::fdo::RequestNameFlags::DoNotQueue.into(),
        ).await;
        // Sleep with zero wakeups until SIGTERM or SIGINT.
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        ExitCode::SUCCESS
    })
}

fn format_zvariant_scalar(val: &zbus::zvariant::Value<'_>) -> String {
    match val {
        zbus::zvariant::Value::Bool(b) => b.to_string(),
        zbus::zvariant::Value::Str(s) => s.to_string(),
        zbus::zvariant::Value::I32(n) => n.to_string(),
        zbus::zvariant::Value::U32(n) => n.to_string(),
        zbus::zvariant::Value::I64(n) => n.to_string(),
        zbus::zvariant::Value::U64(n) => n.to_string(),
        zbus::zvariant::Value::F64(f) => f.to_string(),
        other => format!("{other:?}"),
    }
}

fn run_dbus_watch_prop(rest: &[String]) -> ExitCode {
    let mut use_system = false;
    let mut prefix = String::new();
    let mut default_val = String::from("false");
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--system" => { use_system = true; i += 1; }
            "--session" => { use_system = false; i += 1; }
            "--prefix" if i + 1 < rest.len() => { prefix = rest[i + 1].clone(); i += 2; }
            "--default" if i + 1 < rest.len() => { default_val = rest[i + 1].clone(); i += 2; }
            s => { positional.push(s.to_string()); i += 1; }
        }
    }
    if positional.len() < 4 {
        eprintln!("Usage: andy dbus watch-prop [--system|--session] <dest> <path> <iface> <prop> [--prefix <str>] [--default <val>]");
        return ExitCode::from(2);
    }
    let dest = positional[0].clone();
    let path = positional[1].clone();
    let iface = positional[2].clone();
    let prop = positional[3].clone();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async move {
        use futures_lite::StreamExt;
        use std::io::Write;

        let conn = if use_system {
            zbus::Connection::system().await
        } else {
            zbus::Connection::session().await
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("andy dbus watch-prop: connect failed: {e}");
                return ExitCode::FAILURE;
            }
        };

        let mut last = String::new();
        let emit = |val: &str, last: &mut String| -> bool {
            if val == last.as_str() {
                return true;
            }
            *last = val.to_string();
            let mut out = std::io::stdout().lock();
            writeln!(out, "{prefix}{val}").is_ok() && out.flush().is_ok()
        };

        let query = |conn: zbus::Connection| {
            let dest = dest.clone();
            let path = path.clone();
            let iface = iface.clone();
            let prop = prop.clone();
            let default_val = default_val.clone();
            async move {
                let Ok(b) = zbus::fdo::PropertiesProxy::builder(&conn).destination(dest.as_str()) else {
                    return default_val;
                };
                let Ok(b) = b.path(path.as_str()) else {
                    return default_val;
                };
                let Ok(proxy) = b.build().await else {
                    return default_val;
                };
                let Ok(iface_name) = zbus::names::InterfaceName::try_from(iface.as_str()) else {
                    return default_val;
                };
                match proxy.get(iface_name, prop.as_str()).await {
                    Ok(owned) => format_zvariant_scalar(&zbus::zvariant::Value::from(owned)),
                    Err(_) => default_val,
                }
            }
        };

        let initial = query(conn.clone()).await;
        if !emit(&initial, &mut last) {
            return ExitCode::SUCCESS;
        }

        let Ok(props_proxy) = zbus::fdo::PropertiesProxy::builder(&conn)
            .destination(dest.as_str()).unwrap()
            .path(path.as_str()).unwrap()
            .build().await
        else {
            return ExitCode::FAILURE;
        };
        let Ok(mut prop_stream) = props_proxy.receive_properties_changed().await else {
            return ExitCode::FAILURE;
        };
        let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await else {
            return ExitCode::FAILURE;
        };
        let Ok(mut owner_stream) = dbus_proxy.receive_name_owner_changed_with_args(&[(0, dest.as_str())]).await else {
            return ExitCode::FAILURE;
        };

        let stdout_closed = wait_stdout_pipe_closed();
        tokio::pin!(stdout_closed);
        loop {
            tokio::select! {
                _ = &mut stdout_closed => break,
                Some(sig) = prop_stream.next() => {
                    if let Ok(args) = sig.args() {
                        if args.interface_name().as_str() == iface.as_str() {
                            if let Some(val) = args.changed_properties().get(prop.as_str()) {
                                let s = format_zvariant_scalar(val);
                                if !emit(&s, &mut last) { break; }
                            }
                        }
                    }
                }
                Some(_) = owner_stream.next() => {
                    let s = query(conn.clone()).await;
                    if !emit(&s, &mut last) { break; }
                }
                else => break,
            }
        }
        ExitCode::SUCCESS
    })
}

/// Resolves immediately once stdout's reader end closes (`POLLERR` / `POLLHUP`) when stdout is a pipe or socket.
/// Prevents long-lived `andy dbus watch-*` helpers from leaking across shell restarts during quiet periods.
async fn wait_stdout_pipe_closed() {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(libc::STDOUT_FILENO, &mut st) } != 0 {
        std::future::pending::<()>().await;
    }
    let ftype = st.st_mode & libc::S_IFMT;
    if ftype != libc::S_IFIFO && ftype != libc::S_IFSOCK {
        std::future::pending::<()>().await;
    }
    let _ = tokio::task::spawn_blocking(|| {
        let mut pfd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: 0,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if rc > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
        }
    })
    .await;
}

fn mm_tech_label(bits: u32) -> &'static str {
    if bits & (1 << 15) != 0 {
        "5G"
    } else if bits & ((1 << 14) | (1 << 16) | (1 << 17)) != 0 {
        "LTE"
    } else if bits & (1 << 9) != 0 {
        "H+"
    } else if bits & ((1 << 6) | (1 << 7) | (1 << 8)) != 0 {
        "H"
    } else if bits & (1 << 5) != 0 {
        "3G"
    } else if bits & (1 << 4) != 0 {
        "E"
    } else if bits & (1 << 3) != 0 {
        "G"
    } else if bits & ((1 << 1) | (1 << 2)) != 0 {
        "2G"
    } else {
        ""
    }
}

fn run_dbus_watch_mm(rest: &[String]) -> ExitCode {
    let use_session = rest.iter().any(|a| a == "--session");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async move {
        use futures_lite::StreamExt;
        use std::collections::HashMap;
        use std::io::Write;
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

        let conn = if use_session {
            zbus::Connection::session().await
        } else {
            zbus::Connection::system().await
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("andy dbus watch-mm: connect failed: {e}");
                return ExitCode::FAILURE;
            }
        };

        let query_mm = |conn: zbus::Connection| async move {
            type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;
            let no_modem = "{\"modem\":false,\"state\":\"none\",\"strength\":-1,\"tech\":\"\",\"roaming\":false}".to_string();
            let reply = conn
                .call_method(
                    Some("org.freedesktop.ModemManager1"),
                    "/org/freedesktop/ModemManager1",
                    Some("org.freedesktop.DBus.ObjectManager"),
                    "GetManagedObjects",
                    &(),
                )
                .await;
            let Ok(msg) = reply else { return no_modem; };
            let Ok(objs) = msg.body().deserialize::<ManagedObjects>() else { return no_modem; };
            let mut paths: Vec<&OwnedObjectPath> = objs.keys().collect();
            paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            for path in paths {
                let Some(ifaces) = objs.get(path) else { continue; };
                let Some(modem) = ifaces.get("org.freedesktop.ModemManager1.Modem") else { continue; };
                let gpp = ifaces.get("org.freedesktop.ModemManager1.Modem.Modem3gpp");
                let raw_state: i32 = modem
                    .get("State")
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                let fail_reason: u32 = modem
                    .get("StateFailedReason")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let state = if raw_state == -1 && (fail_reason == 2 || fail_reason == 3) {
                    "no-sim"
                } else {
                    match raw_state {
                        -1 => "failed",
                        2 => "locked",
                        3 | 4 => "off",
                        8 | 9 | 10 => "registered",
                        11 => "connected",
                        _ => "searching",
                    }
                };
                let registered = matches!(state, "registered" | "connected");
                let (pct, recent) = modem
                    .get("SignalQuality")
                    .and_then(|v| {
                        let zv = ZValue::from(v.try_clone().ok()?);
                        if let ZValue::Structure(s) = zv {
                            let fields = s.fields();
                            let p = fields.first().and_then(|f| u32::try_from(f).ok()).unwrap_or(0);
                            let r = fields.get(1).and_then(|f| bool::try_from(f).ok()).unwrap_or(false);
                            Some((p, r))
                        } else {
                            None
                        }
                    })
                    .unwrap_or((0, false));
                let strength: i32 = if registered && recent {
                    (pct.min(100)) as i32
                } else {
                    -1
                };
                let access_bits: u32 = modem
                    .get("AccessTechnologies")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let tech = if registered { mm_tech_label(access_bits) } else { "" };
                let reg_state: u32 = gpp
                    .and_then(|g| g.get("RegistrationState"))
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let roaming = registered && matches!(reg_state, 5 | 7 | 10);
                let data = state == "connected";
                return serde_json::json!({
                    "modem": true,
                    "state": state,
                    "strength": strength,
                    "tech": tech,
                    "roaming": roaming,
                    "data": data,
                })
                .to_string();
            }
            no_modem
        };

        let mut last = String::new();
        let emit = |line: &str, last: &mut String| -> bool {
            if line == last.as_str() {
                return true;
            }
            *last = line.to_string();
            let mut out = std::io::stdout().lock();
            writeln!(out, "{line}").is_ok() && out.flush().is_ok()
        };

        let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await else {
            return ExitCode::FAILURE;
        };
        for rule_str in [
            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path_namespace='/org/freedesktop/ModemManager1'",
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesAdded',path_namespace='/org/freedesktop/ModemManager1'",
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved',path_namespace='/org/freedesktop/ModemManager1'",
            "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.ModemManager1'",
        ] {
            if let Ok(rule) = zbus::MatchRule::try_from(rule_str) {
                let _ = dbus_proxy.add_match_rule(rule).await;
            }
        }

        let initial = query_mm(conn.clone()).await;
        if !emit(&initial, &mut last) {
            return ExitCode::SUCCESS;
        }

        let mut stream = zbus::MessageStream::from(&conn);
        let stdout_closed = wait_stdout_pipe_closed();
        tokio::pin!(stdout_closed);
        loop {
            tokio::select! {
                _ = &mut stdout_closed => break,
                next_msg = stream.next() => {
                    let Some(Ok(msg)) = next_msg else { break; };
                    if msg.message_type() == zbus::message::Type::Signal {
                        let line = query_mm(conn.clone()).await;
                        if !emit(&line, &mut last) {
                            break;
                        }
                    }
                }
            }
        }
        ExitCode::SUCCESS
    })
}

fn run_dbus_watch_exec(rest: &[String]) -> ExitCode {
    let mut use_system = false;
    let mut hold_name: Option<String> = None;
    let mut matches: Vec<String> = Vec::new();
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--system" => { use_system = true; i += 1; }
            "--session" => { use_system = false; i += 1; }
            "--hold" if i + 1 < rest.len() => { hold_name = Some(rest[i + 1].clone()); i += 2; }
            "--match" if i + 1 < rest.len() => { matches.push(rest[i + 1].clone()); i += 2; }
            "--" => { cmd = rest[i + 1..].to_vec(); break; }
            _ => { i += 1; }
        }
    }
    if cmd.is_empty() {
        eprintln!("Usage: andy dbus watch-exec [--system|--session] [--hold <bus.name>] --match <rule>... -- <cmd> [args...]");
        return ExitCode::from(2);
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async move {
        use futures_lite::StreamExt;
        use std::io::Write;
        use std::process::Command;

        let conn = if use_system {
            zbus::Connection::system().await
        } else {
            zbus::Connection::session().await
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("andy dbus watch-exec: connect failed: {e}");
                return ExitCode::FAILURE;
            }
        };

        if let Some(ref name) = hold_name {
            let _ = conn
                .request_name_with_flags(
                    name.as_str(),
                    zbus::fdo::RequestNameFlags::DoNotQueue.into(),
                )
                .await;
        }

        let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await else {
            return ExitCode::FAILURE;
        };
        for rule_str in &matches {
            if let Ok(rule) = zbus::MatchRule::try_from(rule_str.as_str()) {
                let _ = dbus_proxy.add_match_rule(rule).await;
            }
        }

        let mut last = String::new();
        let invoke = |member: &str, last: &mut String| -> bool {
            let Ok(output) = Command::new(&cmd[0])
                .args(&cmd[1..])
                .arg(member)
                .output()
            else {
                return true;
            };
            let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if line.is_empty() || line == last.as_str() {
                return true;
            }
            *last = line.clone();
            let mut out = std::io::stdout().lock();
            writeln!(out, "{line}").is_ok() && out.flush().is_ok()
        };

        if !invoke("", &mut last) {
            return ExitCode::SUCCESS;
        }

        let mut stream = zbus::MessageStream::from(&conn);
        let stdout_closed = wait_stdout_pipe_closed();
        tokio::pin!(stdout_closed);
        loop {
            tokio::select! {
                _ = &mut stdout_closed => break,
                next_msg = stream.next() => {
                    let Some(Ok(msg)) = next_msg else { break; };
                    if msg.message_type() == zbus::message::Type::Signal {
                        let member = msg
                            .header()
                            .member()
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        if !invoke(&member, &mut last) {
                            break;
                        }
                    }
                }
            }
        }
        ExitCode::SUCCESS
    })
}

fn run_open_applet(rest: &[String]) -> ExitCode {
    let Some(uri) = rest.first() else {
        eprintln!("Usage: andy open <URI> [--dispatch]");
        return ExitCode::from(2);
    };
    let dispatch = rest.iter().any(|a| a == "--dispatch");
    match classify_uri(uri, &RouterConfig::default()) {
        Ok(dec) => {
            if dispatch {
                let is_android = matches!(&dec, RouteDecision::AndroidIntent { .. });
                if is_android {
                    let sock_path = resolve_framework_socket();
                    let params = serde_json::json!({
                        "uri": uri,
                    });
                    match varlink_call(&sock_path, "org.andy.Apps.OpenUri", params) {
                        Ok(reply) => {
                            if let Some(resolved_pkg) = reply
                                .get("package")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                // Spawn or focus the Android app's VirtualDisplay window so the
                                // queued ACTION_VIEW intent opens visibly in the Linux session.
                                let _ = run_cli_applet("launch", &[resolved_pkg.to_string()]);
                            }
                        }
                        Err(e) => {
                            eprintln!("andy-share: intent dispatch failed: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            }
            println!("{}", serde_json::to_string_pretty(&dec).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy-share: {e}");
            ExitCode::from(2)
        }
    }
}

fn run_dsu_applet(rest: &[String]) -> ExitCode {
    if rest.first().map(String::as_str) != Some("pack") {
        println!(
            "Usage: andy dsu pack --system <system.img> [--system-ext <system_ext.img>] [--product <product.img>] --out <dir> [--userdata-gb 16]"
        );
        return ExitCode::SUCCESS;
    }
    let mut sys: Option<PathBuf> = None;
    let mut ext: Option<PathBuf> = None;
    let mut prod: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut userdata_gb: u64 = 16;
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--system" if i + 1 < rest.len() => {
                sys = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--system-ext" if i + 1 < rest.len() => {
                ext = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--product" if i + 1 < rest.len() => {
                prod = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < rest.len() => {
                out_dir = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--userdata-gb" if i + 1 < rest.len() => {
                userdata_gb = rest[i + 1].parse().unwrap_or(16);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let (Some(sys_p), Some(out_p)) = (sys, out_dir) else {
        eprintln!("andy dsu pack: --system and --out are required");
        return ExitCode::from(2);
    };
    let mut parts: Vec<(&str, &Path)> = vec![("system", sys_p.as_path())];
    if let Some(ref p) = ext {
        parts.push(("system_ext", p.as_path()));
    }
    if let Some(ref p) = prod {
        parts.push(("product", p.as_path()));
    }
    match prepare_dsu_dualboot_package(&parts, &out_p, userdata_gb) {
        Ok(manifest) => {
            println!("{}", serde_json::to_string_pretty(&manifest).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy dsu pack failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_session_applet(rest: &[String]) -> ExitCode {
    // Strictly defaults to WM/DE-agnostic Generic profile unless a direct compositor profile is requested.
    let profile = if rest.iter().any(|a| a == "desktop" || a == "--desktop") {
        BringupProfile::Desktop
    } else {
        BringupProfile::Generic
    };
    let mut cfg = SessionBringupConfig::default_for(profile);
    if let Some(pos) = rest.iter().position(|a| a == "--config-dir") {
        if let Some(dir) = rest.get(pos + 1) {
            cfg.config_dir = PathBuf::from(dir);
        }
    }
    let caps = HardwareCapabilities::discover_live();
    let plan = build_session_plan(&cfg, &caps);

    if rest.iter().any(|a| a == "--prepare") {
        if let Err(e) = prepare_bringup_configs(&cfg, &caps, &ThemeTokens::default()) {
            eprintln!("andy session --prepare failed: {e}");
            return ExitCode::FAILURE;
        }
    }
    println!("{}", serde_json::to_string_pretty(&plan).unwrap());
    ExitCode::SUCCESS
}

fn run_activate_applet(rest: &[String]) -> ExitCode {
    let mut socket_path: Option<PathBuf> = None;
    let mut mode: u32 = 0o660;
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--socket" if i + 1 < rest.len() => {
                socket_path = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--mode" if i + 1 < rest.len() => {
                mode = u32::from_str_radix(&rest[i + 1], 8).unwrap_or(0o660);
                i += 2;
            }
            "--" => {
                cmd = rest[i + 1..].to_vec();
                break;
            }
            _ => i += 1,
        }
    }
    let (Some(sock), Some(program)) = (socket_path, cmd.first().cloned()) else {
        eprintln!("Usage: andy activate --socket <PATH> [--mode 0660] -- <program> [args...]");
        return ExitCode::from(2);
    };
    let name = sock
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("service")
        .to_string();
    let mut act = match MultiSocketActivator::arm(vec![LazyServiceSpec {
        name,
        socket_path: sock,
        mode,
        program,
        args: cmd[1..].to_vec(),
    }]) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("andy activate arm failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    match act.wait_and_activate_once(-1) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("andy activate wait failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_andyd_applet(rest: &[String]) -> ExitCode {
    if rest.iter().any(|a| a == "--check") {
        let cfg = AndydConfig::default_local("andy-device");
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "daemon": "andyd",
                "version": env!("CARGO_PKG_VERSION"),
                "subsystems": ["org.andy.Daemon", "org.andy.Audit", "org.andy.Theme", "org.andy.PocketPc", "org.andy.Mesh"],
                "freedesktop_buses": ["org.freedesktop.UPower", "org.freedesktop.NetworkManager", "org.bluez", "org.andy.Notifications", "org.freedesktop.login1"],
                "framework_socket": cfg.framework_socket,
                "single_process_merged": true,
            }))
            .unwrap()
        );
        return ExitCode::SUCCESS;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime");
    rt.block_on(async {
        let mut cfg = AndydConfig::default_local("andy-device");
        cfg.enable_projections = true;
        if let Ok(addr) = env::var("ANDY_MESH_BIND").or_else(|_| env::var("ANDYD_MESH_BIND")) {
            if !addr.is_empty() {
                cfg.mesh_bind_addr = Some(addr);
            }
        }
        if let Ok(sock) = env::var("ANDY_FRAMEWORK_SOCKET") {
            cfg.framework_socket = sock.into();
        }
        if let Ok(sock) = env::var("ANDY_SUPERVISOR_SOCKET") {
            if !sock.is_empty() {
                cfg.supervisor_socket = Some(sock.into());
            }
        }
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--bus" if i + 1 < rest.len() => {
                    cfg.dbus_address = Some(rest[i + 1].clone());
                    i += 2;
                }
                "--framework-socket" | "--mcp-socket" if i + 1 < rest.len() => {
                    cfg.framework_socket = PathBuf::from(&rest[i + 1]);
                    i += 2;
                }
                "--supervisor-socket" if i + 1 < rest.len() => {
                    cfg.supervisor_socket = Some(PathBuf::from(&rest[i + 1]));
                    i += 2;
                }
                "--applications-dir" if i + 1 < rest.len() => {
                    cfg.applications_dir = Some(PathBuf::from(&rest[i + 1]));
                    i += 2;
                }
                "--no-fdo-bridge" | "--no-projections" => {
                    cfg.enable_projections = false;
                    i += 1;
                }
                "--mesh-bind" if i + 1 < rest.len() => {
                    if !rest[i + 1].is_empty() {
                        cfg.mesh_bind_addr = Some(rest[i + 1].clone());
                    }
                    i += 2;
                }
                _ => i += 1,
            }
        }
        if cfg.applications_dir.is_none() && cfg.enable_projections {
            let xdg = env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
                let home = env::var("HOME").unwrap_or_else(|_| "/home/andy".into());
                format!("{home}/.local/share")
            });
            cfg.applications_dir = Some(PathBuf::from(xdg).join("applications"));
        }
        if cfg.supervisor_socket.is_none() && cfg.enable_projections {
            cfg.supervisor_socket = Some(PathBuf::from(andyd::daemon::DEFAULT_SUPERVISOR_SOCKET));
        }
        match AndydHandle::start(cfg).await {
            Ok(h) => {
                let mesh_label = h
                    .mesh_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "disabled".into());
                println!(
                    "andyd {} ready (single-process merged, mesh={})",
                    env!("CARGO_PKG_VERSION"),
                    mesh_label
                );
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{signal, SignalKind};
                    if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = sigterm.recv() => {}
                        }
                    } else {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                h.stop().await;
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("andyd failed: {e}");
                ExitCode::FAILURE
            }
        }
    })
}

fn resolve_framework_socket() -> PathBuf {
    env::var("ANDY_FRAMEWORK_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| andyd::daemon::resolve_framework_socket(None))
}

struct VarlinkConn {
    writer: std::os::unix::net::UnixStream,
    reader: std::io::BufReader<std::os::unix::net::UnixStream>,
}

impl VarlinkConn {
    fn connect(sock_path: &Path) -> Result<Self, String> {
        let writer = std::os::unix::net::UnixStream::connect(sock_path).map_err(|e| {
            format!(
                "failed to connect to Varlink socket {}: {e}",
                sock_path.display()
            )
        })?;
        let read_stream = writer
            .try_clone()
            .map_err(|e| format!("failed to clone Varlink socket: {e}"))?;
        Ok(Self {
            writer,
            reader: std::io::BufReader::new(read_stream),
        })
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use std::io::{BufRead, Write};

        let req = serde_json::json!({
            "method": method,
            "parameters": params,
        });
        let mut payload = serde_json::to_vec(&req)
            .map_err(|e| format!("failed to serialize Varlink request: {e}"))?;
        payload.push(0);
        self.writer
            .write_all(&payload)
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("failed to write Varlink request: {e}"))?;

        let mut raw = Vec::new();
        let n = self
            .reader
            .read_until(0, &mut raw)
            .map_err(|e| format!("failed to read Varlink response: {e}"))?;
        if n == 0 {
            return Err("empty Varlink response".into());
        }
        if raw.last() == Some(&0) {
            raw.pop();
        }
        serde_json::from_slice::<serde_json::Value>(&raw)
            .map_err(|e| format!("invalid Varlink JSON: {e}"))
    }

    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let resp = self.call_raw(method, params)?;
        if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
            let err_name = err
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| err.to_string());
            if let Some(p) = resp.get("parameters").filter(|v| !v.is_null()) {
                if p.as_object().map(|m| !m.is_empty()).unwrap_or(true) {
                    return Err(format!("{err_name}: {p}"));
                }
            }
            return Err(err_name);
        }
        Ok(resp
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})))
    }
}

fn varlink_call(
    sock_path: &Path,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    VarlinkConn::connect(sock_path)?.call(method, params)
}

fn parse_batch_line(line: &str) -> Result<Option<(String, serde_json::Value)>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    let (method, params) = match trimmed.split_once(char::is_whitespace) {
        Some((m, rest)) => {
            let raw = rest.trim();
            if raw.is_empty() {
                (m.to_string(), serde_json::json!({}))
            } else {
                let v = serde_json::from_str::<serde_json::Value>(raw)
                    .map_err(|e| format!("invalid JSON parameters for '{m}': {e}"))?;
                (m.to_string(), v)
            }
        }
        None => (trimmed.to_string(), serde_json::json!({})),
    };
    Ok(Some((method, params)))
}

fn parse_batch_args(args: &[String]) -> Result<Vec<(String, serde_json::Value)>, String> {
    let mut calls = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let method = args[i].clone();
        i += 1;
        let params = if let Some(next) = args.get(i) {
            let t = next.trim_start();
            if t.starts_with('{') || t == "null" {
                let v = serde_json::from_str::<serde_json::Value>(next)
                    .map_err(|e| format!("invalid JSON parameters for '{method}': {e}"))?;
                i += 1;
                v
            } else {
                serde_json::json!({})
            }
        } else {
            serde_json::json!({})
        };
        calls.push((method, params));
    }
    Ok(calls)
}

fn varlink_call_batch(
    sock_path: &Path,
    calls: &[(String, serde_json::Value)],
) -> Result<Vec<Result<serde_json::Value, serde_json::Value>>, String> {
    let mut conn = VarlinkConn::connect(sock_path)?;
    let mut out = Vec::with_capacity(calls.len());
    for (method, params) in calls {
        let resp = conn.call_raw(method, params.clone())?;
        if resp.get("error").is_some_and(|v| !v.is_null()) {
            out.push(Err(resp));
        } else {
            out.push(Ok(resp
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}))));
        }
    }
    Ok(out)
}

fn parse_socket_flag(rest: &[String]) -> (PathBuf, Vec<String>) {
    let mut sock_path = resolve_framework_socket();
    let mut args = rest.to_vec();
    if args.len() >= 2 && (args[0] == "--socket" || args[0] == "--framework-socket") {
        sock_path = PathBuf::from(&args[1]);
        args.drain(0..2);
    }
    (sock_path, args)
}

fn run_varlink_call(rest: &[String]) -> ExitCode {
    use std::io::{BufRead, Write};

    let mut sock_path = resolve_framework_socket();
    let mut batch = false;
    let mut args: Vec<String> = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if (rest[i] == "--socket" || rest[i] == "--framework-socket") && i + 1 < rest.len() {
            sock_path = PathBuf::from(&rest[i + 1]);
            i += 2;
        } else if rest[i] == "--batch" && args.is_empty() {
            batch = true;
            i += 1;
        } else {
            args.push(rest[i].clone());
            i += 1;
        }
    }

    if batch {
        if !args.is_empty() {
            let calls = match parse_batch_args(&args) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("andy call --batch: {e}");
                    return ExitCode::from(2);
                }
            };
            let results = match varlink_call_batch(&sock_path, &calls) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("andy call --batch: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut stdout = std::io::stdout().lock();
            let mut had_err = false;
            for item in results {
                let line = match item {
                    Ok(v) => serde_json::to_string(&v).unwrap(),
                    Err(e) => {
                        had_err = true;
                        serde_json::to_string(&e).unwrap()
                    }
                };
                if writeln!(stdout, "{line}").is_err() {
                    return ExitCode::FAILURE;
                }
            }
            let _ = stdout.flush();
            return if had_err {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }

        // Streaming stdin batch mode over ONE persistent AF_UNIX connection.
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout().lock();
        let mut conn: Option<VarlinkConn> = None;
        let mut had_err = false;
        for line_res in stdin.lock().lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("andy call --batch: read stdin: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let parsed = match parse_batch_line(&line) {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(e) => {
                    eprintln!("andy call --batch: {e}");
                    return ExitCode::from(2);
                }
            };
            if conn.is_none() {
                match VarlinkConn::connect(&sock_path) {
                    Ok(c) => conn = Some(c),
                    Err(e) => {
                        eprintln!("andy call --batch: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            let resp = match conn.as_mut().unwrap().call_raw(&parsed.0, parsed.1) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("andy call --batch: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let out_val = if resp.get("error").is_some_and(|v| !v.is_null()) {
                had_err = true;
                resp
            } else {
                resp.get("parameters")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}))
            };
            if writeln!(stdout, "{}", serde_json::to_string(&out_val).unwrap()).is_err()
                || stdout.flush().is_err()
            {
                return ExitCode::FAILURE;
            }
        }
        return if had_err {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }

    let Some(method) = args.first() else {
        eprintln!("Usage: andy call [--socket <path>] [--batch] <Interface>.<Method> [json_params]");
        return ExitCode::from(2);
    };
    let params = match args.get(1) {
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("andy call: invalid JSON parameters: {e}");
                return ExitCode::from(2);
            }
        },
        None => serde_json::json!({}),
    };
    match varlink_call(&sock_path, method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy call: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_varlink_introspect(rest: &[String]) -> ExitCode {
    let (sock_path, args) = parse_socket_flag(rest);
    match args.first() {
        Some(iface) => {
            match varlink_call(
                &sock_path,
                "org.varlink.service.GetInterfaceDescription",
                serde_json::json!({ "interface": iface }),
            ) {
                Ok(v) => {
                    if let Some(desc) = v.get("description").and_then(|d| d.as_str()) {
                        println!("{desc}");
                    } else {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy introspect: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        None => match varlink_call(
            &sock_path,
            "org.varlink.service.GetInfo",
            serde_json::json!({}),
        ) {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("andy introspect: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Drop-in `brightnessctl` multicall shim + `andy brightness` applet backed by `AndyFramework`.
/// Supports BOTH panel backlight (`org.andy.Display`) AND rear flash LED torch
/// (`--device=white:torch` -> `org.andy.Camera.{GetTorch,SetTorch}`) for QuickSettings & Owl widgets.
fn run_brightness_applet(rest: &[String]) -> ExitCode {
    let mut sock_path = resolve_framework_socket();
    let mut machine_readable = false;
    let mut quiet = false;
    let mut is_torch = false;
    let mut device_name = String::from("andy_backlight");
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        if a == "-m" || a == "--machine-readable" {
            machine_readable = true;
            i += 1;
        } else if a == "-q" || a == "--quiet" {
            quiet = true;
            i += 1;
        } else if a == "-e" || a == "--exponent" {
            i += 1;
        } else if a == "--socket" && i + 1 < rest.len() {
            sock_path = PathBuf::from(&rest[i + 1]);
            i += 2;
        } else if let Some(dev) = a.strip_prefix("--device=").or_else(|| a.strip_prefix("-d=")) {
            device_name = dev.to_string();
            if dev.contains("torch") || dev.contains("flash") || dev.contains("led") {
                is_torch = true;
            }
            i += 1;
        } else if (a == "-d" || a == "--device") && i + 1 < rest.len() {
            let dev = rest[i + 1].as_str();
            device_name = dev.to_string();
            if dev.contains("torch") || dev.contains("flash") || dev.contains("led") {
                is_torch = true;
            }
            i += 2;
        } else if let Some(cls) = a.strip_prefix("--class=").or_else(|| a.strip_prefix("-c=")) {
            if cls == "leds" {
                is_torch = true;
            }
            i += 1;
        } else if (a == "-c" || a == "--class") && i + 1 < rest.len() {
            if rest[i + 1] == "leds" {
                is_torch = true;
            }
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            positional.push(a);
            i += 1;
        }
    }

    if is_torch {
        let read_torch = || -> Result<(bool, u32, u32), String> {
            let v = varlink_call(&sock_path, "org.andy.Camera.GetTorch", serde_json::json!({}))?;
            let t = v.get("torch");
            let avail = t
                .and_then(|x| x.get("available"))
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let enabled = t
                .and_then(|x| x.get("enabled"))
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let max = t
                .and_then(|x| x.get("maxLevel"))
                .and_then(|x| x.as_u64())
                .unwrap_or(1)
                .max(1) as u32;
            let level = t
                .and_then(|x| x.get("level"))
                .and_then(|x| x.as_u64())
                .unwrap_or(if enabled { max as u64 } else { 0 }) as u32;
            let cur = if enabled { level.max(1) } else { 0 };
            Ok((avail, cur, max))
        };

        let dev_label = if device_name == "andy_backlight" { "white:torch" } else { device_name.as_str() };
        return match positional.first().copied().unwrap_or("info") {
            "g" | "get" => match read_torch() {
                Ok((true, cur, _)) => {
                    println!("{cur}");
                    ExitCode::SUCCESS
                }
                _ => ExitCode::FAILURE,
            },
            "m" | "max" => match read_torch() {
                Ok((true, _, max)) => {
                    println!("{max}");
                    ExitCode::SUCCESS
                }
                _ => ExitCode::FAILURE,
            },
            "s" | "set" => {
                let Some(val) = positional.get(1).copied() else {
                    eprintln!("Usage: brightnessctl --device=white:torch set <0|100%>");
                    return ExitCode::from(2);
                };
                let enable = !matches!(val.trim().to_ascii_lowercase().as_str(), "0" | "0%" | "off" | "false");
                match varlink_call(
                    &sock_path,
                    "org.andy.Camera.SetTorch",
                    serde_json::json!({ "enabled": enable }),
                ) {
                    Ok(_) => {
                        let cur = if enable { 1 } else { 0 };
                        let pct = if enable { 100 } else { 0 };
                        if !quiet {
                            if machine_readable {
                                println!("{dev_label},leds,{cur},{pct}%,1");
                            } else {
                                println!("Current brightness: {cur} ({pct}%)");
                            }
                        }
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("brightnessctl: {e}");
                        ExitCode::FAILURE
                    }
                }
            }
            _ => match read_torch() {
                Ok((true, cur, max)) => {
                    let pct = if cur > 0 { 100 } else { 0 };
                    if machine_readable {
                        println!("{dev_label},leds,{cur},{pct}%,{max}");
                    } else {
                        println!("Device '{dev_label}' of class 'leds':\n\tCurrent brightness: {cur} ({pct}%)\n\tMax brightness: {max}");
                    }
                    ExitCode::SUCCESS
                }
                _ => {
                    eprintln!("Device '{dev_label}' not found");
                    ExitCode::FAILURE
                }
            },
        };
    }

    let read_state = || -> (u32, u32, u32) {
        if let Ok(v) = varlink_call(
            &sock_path,
            "org.andy.System.GetSnapshot",
            serde_json::json!({}),
        ) {
            let b = v
                .pointer("/snapshot/brightness")
                .or_else(|| v.get("brightness"));
            let cur = b.and_then(|x| x.get("current")).and_then(|x| x.as_u64()).unwrap_or(191) as u32;
            let max = b.and_then(|x| x.get("max")).and_then(|x| x.as_u64()).unwrap_or(255).max(1) as u32;
            let pct = b
                .and_then(|x| x.get("percent"))
                .and_then(|x| x.as_u64())
                .unwrap_or((cur as u64 * 100) / max as u64) as u32;
            (cur, max, pct)
        } else {
            (191, 255, 75)
        }
    };

    match positional.first().copied().unwrap_or("info") {
        "g" | "get" => {
            let (cur, _, _) = read_state();
            println!("{cur}");
            ExitCode::SUCCESS
        }
        "m" | "max" => {
            let (_, max, _) = read_state();
            println!("{max}");
            ExitCode::SUCCESS
        }
        "s" | "set" => {
            let Some(val) = positional.get(1).copied() else {
                eprintln!("Usage: brightnessctl set <VALUE>[%][+|-]");
                return ExitCode::from(2);
            };
            let (_, max, cur_pct) = read_state();
            let target_pct: i32 = if let Some(rest) = val.strip_prefix('+') {
                let d = rest.trim_end_matches('%').parse::<i32>().unwrap_or(10);
                cur_pct as i32 + d
            } else if let Some(rest) = val.strip_suffix('-') {
                let d = rest.trim_end_matches('%').parse::<i32>().unwrap_or(10);
                cur_pct as i32 - d
            } else if let Some(rest) = val.strip_suffix('+') {
                let d = rest.trim_end_matches('%').parse::<i32>().unwrap_or(10);
                cur_pct as i32 + d
            } else if let Some(p) = val.strip_suffix('%') {
                p.parse::<i32>().unwrap_or(cur_pct as i32)
            } else if let Ok(raw) = val.parse::<u32>() {
                ((raw.min(max) as u64 * 100) / max as u64) as i32
            } else {
                eprintln!("brightnessctl: invalid value '{val}'");
                return ExitCode::from(2);
            };
            let clamped = target_pct.clamp(0, 100) as u32;
            match varlink_call(
                &sock_path,
                "org.andy.Display.SetBrightness",
                serde_json::json!({ "percent": clamped }),
            ) {
                Ok(v) => {
                    let b = v.get("brightness").or(Some(&v));
                    let cur = b
                        .and_then(|x| x.get("current"))
                        .and_then(|x| x.as_u64())
                        .unwrap_or((clamped as u64 * max as u64) / 100) as u32;
                    let pct = b
                        .and_then(|x| x.get("percent"))
                        .and_then(|x| x.as_u64())
                        .unwrap_or(clamped as u64) as u32;
                    if !quiet {
                        if machine_readable {
                            println!("andy_backlight,backlight,{cur},{pct}%,{max}");
                        } else {
                            println!("Current brightness: {cur} ({pct}%)");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("brightnessctl: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            let (cur, max, pct) = read_state();
            if machine_readable {
                println!("andy_backlight,backlight,{cur},{pct}%,{max}");
            } else {
                println!(
                    "Device 'andy_backlight' of class 'backlight':\n\tCurrent brightness: {cur} ({pct}%)\n\tMax brightness: {max}"
                );
            }
            ExitCode::SUCCESS
        }
    }
}

/// `andy torch [on|off|toggle|status]` helper backed by `AndyFramework` (`CameraManager`).
fn run_torch_applet(rest: &[String]) -> ExitCode {
    let sock_path = resolve_framework_socket();
    let (method, params) = match rest.first().map(String::as_str) {
        Some("on" | "1" | "true") => (
            "org.andy.Camera.SetTorch",
            serde_json::json!({ "enabled": true }),
        ),
        Some("off" | "0" | "false") => (
            "org.andy.Camera.SetTorch",
            serde_json::json!({ "enabled": false }),
        ),
        Some("toggle") => {
            let cur = varlink_call(&sock_path, "org.andy.Camera.GetTorch", serde_json::json!({}))
                .ok()
                .and_then(|v| v.pointer("/torch/enabled").and_then(|x| x.as_bool()))
                .unwrap_or(false);
            (
                "org.andy.Camera.SetTorch",
                serde_json::json!({ "enabled": !cur }),
            )
        }
        _ => ("org.andy.Camera.GetTorch", serde_json::json!({})),
    };
    match varlink_call(&sock_path, method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy torch: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `andy wifi [status|on|off|scan|connect <ssid> [psk]|disconnect|forget <ssid>]` helper.
fn run_wifi_applet(rest: &[String]) -> ExitCode {
    let sock_path = resolve_framework_socket();
    let (method, params) = match rest.first().map(String::as_str) {
        Some("on" | "enable") => (
            "org.andy.Network.SetWifiEnabled",
            serde_json::json!({ "enabled": true }),
        ),
        Some("off" | "disable") => (
            "org.andy.Network.SetWifiEnabled",
            serde_json::json!({ "enabled": false }),
        ),
        Some("scan") => ("org.andy.Network.Scan", serde_json::json!({})),
        Some("connect") if rest.len() >= 2 => {
            let p = match rest.get(2) {
                Some(psk) if !psk.is_empty() => serde_json::json!({ "ssid": rest[1], "psk": psk }),
                _ => serde_json::json!({ "ssid": rest[1] }),
            };
            ("org.andy.Network.Connect", p)
        }
        Some("disconnect") => ("org.andy.Network.Disconnect", serde_json::json!({})),
        Some("forget") if rest.len() >= 2 => (
            "org.andy.Network.Forget",
            serde_json::json!({ "ssid": rest[1] }),
        ),
        _ => ("org.andy.System.GetSnapshot", serde_json::json!({})),
    };
    match varlink_call(&sock_path, method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy wifi: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `andy camera [list | capture [--lens back|front|wide]]` CLI/agent helper
/// over `AndyFramework` Camera2 (Linux GUI camera apps use `libcamera` `PipelineHandlerAndy`).
fn run_camera_applet(rest: &[String]) -> ExitCode {
    let sock_path = resolve_framework_socket();
    let (method, params) = match rest.first().map(String::as_str) {
        Some("capture" | "shot") => {
            let mut lens = String::from("back");
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--lens" | "-l" | "--camera" | "-c" if i + 1 < rest.len() => {
                        lens = rest[i + 1].clone();
                        i += 2;
                    }
                    "--out" | "-o" if i + 1 < rest.len() => {
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            (
                "org.andy.Camera.Capture",
                serde_json::json!({ "camera": lens }),
            )
        }
        _ => ("org.andy.Camera.List", serde_json::json!({})),
    };
    match varlink_call(&sock_path, method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy camera: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Minimal drop-in `nmcli` multicall shim for Wayland desktop Wi-Fi panels & status scripts
/// backed by `AndyFramework` (`WifiManager` / `TetheringManager`).
fn run_nmcli_applet(rest: &[String]) -> ExitCode {
    let sock_path = resolve_framework_socket();
    let mut ask = false;
    let mut fields = String::new();
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-t" | "--terse" | "-g" | "--colors" => i += 1,
            "--ask" | "-a" => {
                ask = true;
                i += 1;
            }
            "-f" | "--fields" if i + 1 < rest.len() => {
                fields = rest[i + 1].clone();
                i += 2;
            }
            s if s.starts_with('-') => i += 1,
            s => {
                pos.push(s);
                i += 1;
            }
        }
    }

    match pos.as_slice() {
        ["connection", "show"] | ["c", "show"] => {
            let active_only = rest.iter().any(|a| a == "--active");
            let Ok(v) = varlink_call(
                &sock_path,
                "org.andy.System.GetSnapshot",
                serde_json::json!({}),
            ) else {
                return ExitCode::SUCCESS;
            };
            let wifi = v.pointer("/snapshot/wifi").or_else(|| v.get("wifi"));
            if active_only {
                let connected = wifi
                    .and_then(|w| w.get("connected"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                let hotspot = wifi
                    .and_then(|w| w.get("hotspotEnabled"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or_else(|| {
                        varlink_call(
                            &sock_path,
                            "org.andy.Network.GetTethering",
                            serde_json::json!({}),
                        )
                        .ok()
                        .and_then(|t| {
                            t.pointer("/tethering/enabled")
                                .and_then(|a| a.as_array())
                                .map(|arr| arr.iter().any(|m| m.as_str() == Some("wifi")))
                        })
                        .unwrap_or(false)
                    });
                let ssid = wifi
                    .and_then(|w| w.get("ssid"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if hotspot {
                    println!("Hotspot");
                }
                if connected && !ssid.is_empty() {
                    println!("{ssid}");
                }
            } else if let Some(arr) = wifi.and_then(|w| w.get("saved")).and_then(|x| x.as_array()) {
                for item in arr {
                    let name = item.as_str().unwrap_or("");
                    if !name.is_empty() {
                        if fields.contains("UUID") {
                            println!("{name}:{name}:802-11-wireless");
                        } else {
                            println!("{name}");
                        }
                    }
                }
            } else if let Some(arr) = wifi
                .and_then(|w| w.get("savedNetworks"))
                .and_then(|x| x.as_array())
            {
                for item in arr {
                    let name = item.get("ssid").and_then(|x| x.as_str()).unwrap_or("");
                    let uuid = item.get("uuid").and_then(|x| x.as_str()).unwrap_or(name);
                    if !name.is_empty() {
                        if fields.contains("UUID") {
                            println!("{name}:{uuid}:802-11-wireless");
                        } else {
                            println!("{name}");
                        }
                    }
                }
            }
            ExitCode::SUCCESS
        }
        ["connection", "delete", "uuid", name]
        | ["c", "delete", "uuid", name]
        | ["connection", "delete", name]
        | ["c", "delete", name] => {
            if varlink_call(
                &sock_path,
                "org.andy.Network.Forget",
                serde_json::json!({ "ssid": name }),
            )
            .is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        ["connection", "up", name] | ["c", "up", name] => {
            let res = if name.eq_ignore_ascii_case("Hotspot") {
                varlink_call(
                    &sock_path,
                    "org.andy.Network.SetTethering",
                    serde_json::json!({ "mode": "wifi", "enabled": true }),
                )
            } else {
                varlink_call(
                    &sock_path,
                    "org.andy.Network.Connect",
                    serde_json::json!({ "ssid": name }),
                )
            };
            if res.is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        ["device", "wifi", "connect", ssid, ..] | ["d", "wifi", "connect", ssid, ..] => {
            let mut psk = String::new();
            if ask {
                let _ = std::io::stdin().read_line(&mut psk);
                psk = psk.trim_end_matches(&['\r', '\n'][..]).to_string();
            } else if let Some(idx) = pos.iter().position(|&p| p == "password") {
                if let Some(pw) = pos.get(idx + 1) {
                    psk = (*pw).to_string();
                }
            }
            let params = if psk.is_empty() {
                serde_json::json!({ "ssid": ssid })
            } else {
                serde_json::json!({ "ssid": ssid, "psk": psk })
            };
            match varlink_call(&sock_path, "org.andy.Network.Connect", params) {
                Ok(_) => ExitCode::SUCCESS,
                Err(_) => {
                    eprintln!("Error: Connection activation failed: Secrets were required, but not provided.");
                    ExitCode::FAILURE
                }
            }
        }
        ["device", "wifi", "hotspot", ..] | ["d", "wifi", "hotspot", ..] => {
            match varlink_call(
                &sock_path,
                "org.andy.Network.SetTethering",
                serde_json::json!({ "mode": "wifi", "enabled": true }),
            ) {
                Ok(_) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        ["connection", "down", name] | ["c", "down", name] => {
            let res = if name.eq_ignore_ascii_case("Hotspot") {
                varlink_call(
                    &sock_path,
                    "org.andy.Network.SetTethering",
                    serde_json::json!({ "mode": "wifi", "enabled": false }),
                )
            } else {
                varlink_call(
                    &sock_path,
                    "org.andy.Network.Disconnect",
                    serde_json::json!({}),
                )
            };
            if res.is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        ["device", "wifi", "list", ..] | ["d", "wifi", "list", ..] => {
            let Ok(v) = varlink_call(
                &sock_path,
                "org.andy.System.GetSnapshot",
                serde_json::json!({}),
            ) else {
                return ExitCode::FAILURE;
            };
            let wifi = v.pointer("/snapshot/wifi").or_else(|| v.get("wifi"));
            let cur_ssid = wifi
                .and_then(|w| w.get("ssid"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let connected = wifi
                .and_then(|w| w.get("connected"))
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            if let Some(aps) = wifi.and_then(|w| w.get("accessPoints")).and_then(|x| x.as_array()) {
                for ap in aps {
                    let ssid = ap.get("ssid").and_then(|x| x.as_str()).unwrap_or("");
                    if ssid.is_empty() {
                        continue;
                    }
                    let sig = ap.get("strength").and_then(|x| x.as_i64()).unwrap_or(0);
                    let sec = ap.get("security").and_then(|x| x.as_str()).unwrap_or("open");
                    let sec_label = match sec {
                        "open" | "owe" => "",
                        "sae" => "WPA3",
                        "wpa_psk" => "WPA2",
                        "eap" => "WPA2 802.1X",
                        "wep" => "WEP",
                        other => other,
                    };
                    let in_use = if connected && ssid == cur_ssid { "*" } else { " " };
                    println!("{in_use}:{ssid}:{sig}:{sec_label}");
                }
            }
            ExitCode::SUCCESS
        }
        ["device"] | ["d"] | ["device", "status"] | ["d", "status"] | ["dev"] | ["dev", "status"] => {
            let Ok(v) = varlink_call(
                &sock_path,
                "org.andy.System.GetSnapshot",
                serde_json::json!({}),
            ) else {
                return ExitCode::FAILURE;
            };
            let wifi = v.pointer("/snapshot/wifi").or_else(|| v.get("wifi"));
            let enabled = wifi.and_then(|w| w.get("enabled")).and_then(|x| x.as_bool()).unwrap_or(false);
            let connected = wifi.and_then(|w| w.get("connected")).and_then(|x| x.as_bool()).unwrap_or(false);
            let ssid = wifi.and_then(|w| w.get("ssid")).and_then(|x| x.as_str()).unwrap_or("");
            let state = if !enabled {
                "unavailable"
            } else if connected {
                "connected"
            } else {
                "disconnected"
            };
            if fields.is_empty() || fields.contains("TYPE") {
                println!("wlan0:wifi:{state}:{ssid}");
            } else if fields.contains("STATE") {
                println!("wlan0:{state}");
            } else {
                println!("wlan0:wifi:{state}:{ssid}");
            }
            ExitCode::SUCCESS
        }
        ["device", "wifi", "rescan", ..] | ["d", "wifi", "rescan", ..] => {
            if varlink_call(&sock_path, "org.andy.Network.Scan", serde_json::json!({})).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        ["radio", "wifi"] => {
            let Ok(v) = varlink_call(
                &sock_path,
                "org.andy.System.GetSnapshot",
                serde_json::json!({}),
            ) else {
                return ExitCode::FAILURE;
            };
            let enabled = v
                .pointer("/snapshot/wifi/enabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            println!("{}", if enabled { "enabled" } else { "disabled" });
            ExitCode::SUCCESS
        }
        ["radio", "wifi", state] => {
            let enabled = *state == "on";
            if varlink_call(
                &sock_path,
                "org.andy.Network.SetWifiEnabled",
                serde_json::json!({ "enabled": enabled }),
            )
            .is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => ExitCode::SUCCESS,
    }
}

fn find_desktop_for_mime(mime: &str) -> Option<(String, PathBuf)> {
    // 1. Respect user/DE default via xdg-mime when available
    if let Ok(out) = std::process::Command::new("xdg-mime")
        .args(["query", "default", mime])
        .output()
    {
        if out.status.success() {
            let desktop = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if desktop.ends_with(".desktop") {
                for dir in [
                    std::env::var("HOME")
                        .ok()
                        .map(|h| PathBuf::from(h).join(".local/share/applications")),
                    Some(PathBuf::from("/usr/local/share/applications")),
                    Some(PathBuf::from("/usr/share/applications")),
                ]
                .into_iter()
                .flatten()
                {
                    let p = dir.join(&desktop);
                    if p.is_file() {
                        let id = desktop.trim_end_matches(".desktop").to_string();
                        return Some((id, p));
                    }
                }
            }
        }
    }
    // 2. Scan standard XDG desktop directories for a native Linux app advertising this MimeType
    //    (ignoring synthetic andy-android-* wrappers so calls/SMS stay on native Linux clients).
    for dir in [
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !fname.ends_with(".desktop") || fname.starts_with("andy-android-") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let matches_mime = text.lines().any(|line| {
                line.strip_prefix("MimeType=")
                    .map(|vals| vals.split(';').any(|m| m.trim() == mime))
                    .unwrap_or(false)
            });
            if matches_mime {
                let id = fname.trim_end_matches(".desktop").to_string();
                return Some((id, path));
            }
        }
    }
    None
}

fn launch_xdg_mime_app(mime: &str) -> bool {
    let Some((desktop_id, desktop_path)) = find_desktop_for_mime(mime) else {
        return false;
    };
    if let Ok(launcher) = std::env::var("ANDY_APP_LAUNCHER") {
        if !launcher.is_empty() && std::path::Path::new(&launcher).is_file() {
            return std::process::Command::new(&launcher)
                .args(["app", &desktop_id])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
        }
    }
    if std::process::Command::new("gio")
        .arg("launch")
        .arg(&desktop_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
    {
        return true;
    }
    std::process::Command::new("gtk-launch")
        .arg(&desktop_id)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

fn run_cli_applet(cmd: &str, rest: &[String]) -> ExitCode {
    let (sock_path, args) = parse_socket_flag(rest);

    let (method, params) = match cmd {
        "status" => ("org.andy.System.GetSnapshot", serde_json::json!({})),
        "tools" | "interfaces" => ("org.andy.Framework.GetInterfaces", serde_json::json!({})),
        "notifications" => match args.first().map(String::as_str) {
            Some("dismiss") if args.len() >= 2 => (
                "org.andy.Notifications.Dismiss",
                serde_json::json!({ "key": args[1] }),
            ),
            Some("open") if args.len() >= 2 => {
                // Route headless Android telephony/SMS backend notifications (e.g. Missed calls from
                // `com.android.server.telecom`) to the Linux desktop's standard Freedesktop XDG
                // `x-scheme-handler/tel` or `x-scheme-handler/sms` application (WM/DE-agnostic),
                // then dismiss the Android backend notification.
                let target_pkg = args.get(2).map(String::as_str).unwrap_or("");
                let native_scheme = match target_pkg {
                    "com.android.server.telecom" | "com.android.phone" | "com.android.dialer" => {
                        Some("x-scheme-handler/tel")
                    }
                    "com.android.messaging" | "com.android.mms" => Some("x-scheme-handler/sms"),
                    _ => None,
                };
                if let Some(mime) = native_scheme {
                    if launch_xdg_mime_app(mime) {
                        (
                            "org.andy.Notifications.Dismiss",
                            serde_json::json!({ "key": args[1] }),
                        )
                    } else {
                        (
                            "org.andy.Notifications.Activate",
                            serde_json::json!({ "key": args[1] }),
                        )
                    }
                } else {
                    // Ensure the target Android app's embedded Wayland window is open & focused first
                    // so Android's PendingIntent contentIntent lands directly inside the Linux desktop.
                    // Route Android system notifications (`android` / `com.android.systemui`) to
                    // `com.android.settings` inside an embedded VirtualDisplay.
                    let effective_pkg = match target_pkg {
                        "android" | "com.android.systemui" => "com.android.settings",
                        other => other,
                    };
                    if !effective_pkg.is_empty() {
                        let desktop_id = format!("andy-android-{effective_pkg}");
                        let custom_launcher = std::env::var("ANDY_APP_LAUNCHER")
                            .ok()
                            .filter(|p| !p.is_empty() && std::path::Path::new(p).is_file());
                        if let Some(launcher) = custom_launcher {
                            let _ = std::process::Command::new(&launcher)
                                .args(["app", &desktop_id])
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .spawn();
                        } else if std::path::Path::new("/usr/local/bin/andy-app-window").is_file() {
                            let _ = std::process::Command::new("/usr/local/bin/andy-app-window")
                                .arg(effective_pkg)
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .spawn();
                        }
                        // `org.andy.Notifications.Activate` waits event-driven on `VirtualWindowManager`
                        // for the newly spawned window to register its VirtualDisplay (zero polling).
                    }
                    (
                        "org.andy.Notifications.Activate",
                        serde_json::json!({ "key": args[1] }),
                    )
                }
            }
            Some("action") if args.len() >= 3 => (
                "org.andy.Notifications.InvokeAction",
                serde_json::json!({ "key": args[1], "action": args[2] }),
            ),
            _ => ("org.andy.Notifications.List", serde_json::json!({})),
        },
        "launch" => {
            let mut display0 = std::env::var("ANDY_EMBED_ANDROID").ok().as_deref() == Some("0");
            let mut pkg_opt: Option<String> = None;
            let mut uri_opt: Option<String> = None;
            for a in args {
                if a == "--display0" {
                    display0 = true;
                } else if pkg_opt.is_none() {
                    pkg_opt = Some(a.clone());
                } else if uri_opt.is_none() && !a.trim().is_empty() {
                    uri_opt = Some(a.clone());
                }
            }
            let Some(pkg) = pkg_opt else {
                eprintln!("Usage: andy launch [--display0] <package> [uri]");
                return ExitCode::from(2);
            };
            if let Some(uri) = uri_opt {
                let sock_path = resolve_framework_socket();
                let _ = varlink_call(
                    &sock_path,
                    "org.andy.Apps.OpenUri",
                    serde_json::json!({ "uri": uri, "package": pkg }),
                );
            }
            if !display0 && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                for bin in ["/usr/local/bin/andy-app-window", "/system_ext/bin/andy-app-window"] {
                    if std::path::Path::new(bin).is_file() {
                        use std::os::unix::process::CommandExt;
                        let err = std::process::Command::new(bin).arg(&pkg).exec();
                        eprintln!("andy launch: failed to exec {bin}: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            ("org.andy.Apps.Launch", serde_json::json!({ "package": pkg }))
        }
        "clipboard" => match args.first().map(String::as_str) {
            Some("get") | None => ("org.andy.Clipboard.Get", serde_json::json!({})),
            Some("set") if args.len() >= 2 => (
                "org.andy.Clipboard.Set",
                serde_json::json!({ "text": args[1..].join(" ") }),
            ),
            _ => {
                eprintln!("Usage: andy clipboard get | set <text>");
                return ExitCode::from(2);
            }
        },
        "tether" => match args.first().map(String::as_str) {
            Some("status") | None => ("org.andy.Network.GetTethering", serde_json::json!({})),
            Some(s) => {
                let enabled = matches!(s, "on" | "true" | "1");
                let mode = args.get(1).cloned().unwrap_or_else(|| "wifi".into());
                (
                    "org.andy.Network.SetTethering",
                    serde_json::json!({ "mode": mode, "enabled": enabled }),
                )
            }
        },
        "modem" => match (args.first().map(String::as_str), args.get(1).map(String::as_str)) {
            (Some("data"), Some(v)) => (
                "org.andy.Telephony.SetMobileData",
                serde_json::json!({ "enabled": matches!(v, "on" | "true" | "1") }),
            ),
            (Some("roaming"), Some(v)) => (
                "org.andy.Telephony.SetDataRoaming",
                serde_json::json!({ "enabled": matches!(v, "on" | "true" | "1") }),
            ),
            _ => ("org.andy.Telephony.GetState", serde_json::json!({})),
        },
        "airplane" => {
            let enabled = matches!(args.first().map(String::as_str), Some("on" | "true" | "1"));
            (
                "org.andy.Telephony.SetAirplaneMode",
                serde_json::json!({ "enabled": enabled }),
            )
        }
        "hardware" => ("org.andy.System.GetHardware", serde_json::json!({})),
        "media" => match args.first().map(String::as_str) {
            Some("probe") => {
                let mime = args.get(1).map(String::as_str).unwrap_or("video/avc");
                let w: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1920);
                let h: i64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1080);
                (
                    "org.andy.Media.ProbeDecoder",
                    serde_json::json!({ "mimeType": mime, "width": w, "height": h }),
                )
            }
            Some("list") | None => {
                let prefix = args.get(1).cloned().unwrap_or_else(|| "video/".into());
                (
                    "org.andy.Media.ListCodecs",
                    serde_json::json!({ "mimePrefix": prefix, "hardwareOnly": true }),
                )
            }
            _ => {
                eprintln!("Usage: andy media [list [mimePrefix] | probe <mime> [width] [height]]");
                return ExitCode::from(2);
            }
        },
        "biometric" => {
            let Some(challenge) = args.first() else {
                eprintln!("Usage: andy biometric <challenge> [title]");
                return ExitCode::from(2);
            };
            let title = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "Approve sensitive action".into());
            (
                "org.andy.Auth.Confirm",
                serde_json::json!({ "challenge": challenge, "title": title }),
            )
        }
        _ => unreachable!(),
    };

    match varlink_call(&sock_path, method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_applets() {
    println!(
        "andy {} — WM/DE-agnostic Fusion OS core binary (0 Python, 0 systemd, 1 daemon)",
        env!("CARGO_PKG_VERSION")
    );
    println!(
        "Applets: daemon (andyd), activate, brightness (brightnessctl), nmcli, sudo, pam-auth (andy-pam-auth), lock-pin, torch, wifi, camera, call, introspect, status, interfaces (tools), notifications, launch, clipboard, tether, modem, airplane, hardware, biometric, session, dsu, doctor, probe, open, guard, theme, snapshot (andy-snapshot), ota (andy-ota), auth (andy-auth, andy-tee)"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SudoInvocation {
    program: String,
    args: Vec<String>,
    non_interactive: bool,
    invalidate_cache: bool,
    preserve_env: bool,
    validate_only: bool,
    read_stdin_password: bool,
}

fn parse_sudo_args(raw: &[String]) -> Result<Option<SudoInvocation>, (u8, String)> {
    let mut non_interactive = false;
    let mut invalidate_cache = false;
    let mut preserve_env = false;
    let mut validate_only = false;
    let mut login_shell = false;
    let mut run_shell = false;
    let mut read_stdin_password = false;
    let mut i = 0usize;

    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        match arg {
            "-h" | "--help" => {
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("sudo (andy {})", env!("CARGO_PKG_VERSION"));
                return Err((0, String::new()));
            }
            "-n" | "--non-interactive" => {
                non_interactive = true;
                i += 1;
            }
            "-k" | "-K" | "--reset-timestamp" | "--remove-timestamp" => {
                invalidate_cache = true;
                i += 1;
            }
            "-v" | "--validate" => {
                validate_only = true;
                i += 1;
            }
            "-E" | "--preserve-env" => {
                preserve_env = true;
                i += 1;
            }
            "-S" | "--stdin" => {
                read_stdin_password = true;
                i += 1;
            }
            "-H" | "--set-home" | "-A" | "--askpass" => {
                i += 1;
            }
            "-i" | "--login" => {
                login_shell = true;
                i += 1;
            }
            "-s" | "--shell" => {
                run_shell = true;
                i += 1;
            }
            "-u" | "--user" => {
                let Some(user) = raw.get(i + 1) else {
                    return Err((1, "sudo: option requires an argument -- 'u'".into()));
                };
                if user != "root" && user != "0" {
                    return Err((
                        1,
                        format!("sudo: unsupported target user '{user}' (only root is supported)"),
                    ));
                }
                i += 2;
            }
            "-p" | "--prompt" | "-C" | "-g" | "--group" => {
                i += 2;
            }
            s if s.starts_with("--user=") => {
                let user = &s["--user=".len()..];
                if user != "root" && user != "0" {
                    return Err((
                        1,
                        format!("sudo: unsupported target user '{user}' (only root is supported)"),
                    ));
                }
                i += 1;
            }
            s if s.starts_with("--preserve-env=") => {
                preserve_env = true;
                i += 1;
            }
            s if s.starts_with('-') && !s.starts_with("--") && s.len() > 2 => {
                // Combined short flags like `-nE`, `-kv`, `-ik`.
                for ch in s[1..].chars() {
                    match ch {
                        'n' => non_interactive = true,
                        'k' | 'K' => invalidate_cache = true,
                        'v' => validate_only = true,
                        'E' => preserve_env = true,
                        'H' | 'A' => {}
                        'S' => read_stdin_password = true,
                        'i' => login_shell = true,
                        's' => run_shell = true,
                        other => {
                            return Err((1, format!("sudo: invalid option -- '{other}'")));
                        }
                    }
                }
                i += 1;
            }
            other => {
                return Err((1, format!("sudo: unrecognized option '{other}'")));
            }
        }
    }

    let cmd = &raw[i..];
    if cmd.is_empty() {
        if login_shell {
            return Ok(Some(SudoInvocation {
                program: "/bin/bash".into(),
                args: vec!["-l".into()],
                non_interactive,
                invalidate_cache: false,
                preserve_env,
                validate_only: false,
                read_stdin_password,
            }));
        }
        if run_shell {
            return Ok(Some(SudoInvocation {
                program: "/bin/bash".into(),
                args: Vec::new(),
                non_interactive,
                invalidate_cache: false,
                preserve_env,
                validate_only: false,
                read_stdin_password,
            }));
        }
        if invalidate_cache || validate_only {
            return Ok(Some(SudoInvocation {
                program: String::new(),
                args: Vec::new(),
                non_interactive,
                invalidate_cache,
                preserve_env,
                validate_only,
                read_stdin_password,
            }));
        }
        return Ok(None);
    }

    let (program, args) = if run_shell {
        let joined = cmd.join(" ");
        ("/bin/bash".into(), vec!["-c".into(), joined])
    } else {
        (cmd[0].clone(), cmd[1..].to_vec())
    };

    Ok(Some(SudoInvocation {
        program,
        args,
        non_interactive,
        invalidate_cache: false,
        preserve_env,
        validate_only: false,
        read_stdin_password,
    }))
}

fn supervisor_socket_path() -> PathBuf {
    if let Ok(explicit) = env::var("ANDY_SUPERVISOR_SOCKET") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    let runtime = env::var("ANDY_RUNTIME_DIR").unwrap_or_else(|_| "/run/andy".into());
    PathBuf::from(runtime).join("org.andy.Supervisor")
}

fn send_stdio_fds(sock_fd: std::os::unix::io::RawFd) -> std::io::Result<()> {
    use std::os::unix::io::RawFd;
    let fds: [RawFd; 3] = [0, 1, 2];
    let mut data = [b'S'];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: data.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(&fds) as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(std::io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fds) as u32) as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            std::mem::size_of_val(&fds),
        );
    }

    let rc = unsafe { libc::sendmsg(sock_fd, &msg, 0) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn prompt_sudo_pin(from_stdin: bool) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::io::AsRawFd;

    if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string());
    }

    let user = env::var("USER").unwrap_or_else(|_| "andy".into());
    let tty_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty");

    let (fd, mut tty_out, mut tty_in): (
        std::os::unix::io::RawFd,
        Box<dyn Write>,
        Box<dyn BufRead>,
    ) = match tty_file {
        Ok(f) => {
            let fd = f.as_raw_fd();
            let out = f.try_clone()?;
            (fd, Box::new(out), Box::new(BufReader::new(f)))
        }
        Err(_) => (
            0,
            Box::new(std::io::stderr()),
            Box::new(BufReader::new(std::io::stdin())),
        ),
    };

    let _ = write!(tty_out, "[sudo] PIN for {user}: ");
    let _ = tty_out.flush();

    let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
    let is_tty = unsafe { libc::tcgetattr(fd, &mut orig_termios) == 0 };
    if is_tty {
        let mut noecho = orig_termios;
        noecho.c_lflag &= !libc::ECHO;
        unsafe {
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &noecho);
        }
    }

    let mut line = String::new();
    let read_res = tty_in.read_line(&mut line);

    if is_tty {
        unsafe {
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &orig_termios);
        }
        let _ = writeln!(tty_out);
        let _ = tty_out.flush();
    }

    read_res?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}

enum SudoAttempt {
    Exit(ExitCode),
    NeedPin(Option<String>),
}

fn try_sudo_once(
    sock_path: &Path,
    inv: &SudoInvocation,
    env_map: &serde_json::Map<String, serde_json::Value>,
    cwd: Option<&str>,
    credential: Option<&str>,
) -> SudoAttempt {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;

    let mut stream = match UnixStream::connect(sock_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("sudo: unable to connect to {}: {e}", sock_path.display());
            return SudoAttempt::Exit(ExitCode::from(1));
        }
    };

    let mut params = serde_json::Map::new();
    params.insert("program".into(), serde_json::Value::String(inv.program.clone()));
    params.insert(
        "args".into(),
        serde_json::Value::Array(
            inv.args
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    if let Some(dir) = cwd {
        params.insert("cwd".into(), serde_json::Value::String(dir.to_string()));
    }
    params.insert("env".into(), serde_json::Value::Object(env_map.clone()));
    if inv.non_interactive {
        params.insert("nonInteractive".into(), serde_json::Value::Bool(true));
    }
    if inv.invalidate_cache {
        params.insert("invalidateCache".into(), serde_json::Value::Bool(true));
    }
    if let Some(cred) = credential {
        params.insert("credential".into(), serde_json::Value::String(cred.to_string()));
    }

    let want_stdio = !inv.program.is_empty() && !inv.invalidate_cache && !inv.validate_only;
    let mut req = serde_json::Map::new();
    req.insert(
        "method".into(),
        serde_json::Value::String("org.andy.Supervisor.ExecPrivileged".into()),
    );
    req.insert("parameters".into(), serde_json::Value::Object(params));
    if want_stdio {
        req.insert("more".into(), serde_json::Value::Bool(true));
    }

    let mut payload = match serde_json::to_vec(&serde_json::Value::Object(req)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("sudo: failed to encode request: {e}");
            return SudoAttempt::Exit(ExitCode::from(1));
        }
    };
    payload.push(0);
    if let Err(e) = stream.write_all(&payload).and_then(|_| stream.flush()) {
        eprintln!("sudo: failed to send request: {e}");
        return SudoAttempt::Exit(ExitCode::from(1));
    }

    let Ok(read_stream) = stream.try_clone() else {
        eprintln!("sudo: socket clone failed");
        return SudoAttempt::Exit(ExitCode::from(1));
    };
    let mut reader = BufReader::new(read_stream);

    loop {
        let mut raw = Vec::new();
        match reader.read_until(0, &mut raw) {
            Ok(0) => {
                eprintln!("sudo: supervisor closed connection unexpectedly");
                return SudoAttempt::Exit(ExitCode::from(1));
            }
            Err(e) => {
                eprintln!("sudo: failed to read supervisor reply: {e}");
                return SudoAttempt::Exit(ExitCode::from(1));
            }
            Ok(_) => {}
        }
        if raw.last() == Some(&0) {
            raw.pop();
        }
        let reply: serde_json::Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("sudo: invalid supervisor reply: {e}");
                return SudoAttempt::Exit(ExitCode::from(1));
            }
        };

        if let Some(err) = reply.get("error").and_then(|v| v.as_str()) {
            let reason = reply
                .get("parameters")
                .and_then(|p| p.get("reason").or_else(|| p.get("message")))
                .and_then(|v| v.as_str())
                .unwrap_or(err);
            if reason == "pin_required" {
                return SudoAttempt::NeedPin(None);
            }
            if reason == "Sorry, try again." {
                return SudoAttempt::NeedPin(Some(reason.to_string()));
            }
            eprintln!("sudo: {reason}");
            return SudoAttempt::Exit(ExitCode::from(1));
        }

        if reply.get("continues").and_then(|v| v.as_bool()) == Some(true) {
            if let Err(e) = send_stdio_fds(stream.as_raw_fd()) {
                eprintln!("sudo: failed to pass terminal descriptors: {e}");
                return SudoAttempt::Exit(ExitCode::from(1));
            }
            continue;
        }

        let code = reply
            .get("parameters")
            .and_then(|p| p.get("exitCode"))
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        return SudoAttempt::Exit(ExitCode::from((code & 0xff) as u8));
    }
}

fn run_sudo_applet(rest: &[String]) -> ExitCode {
    let inv = match parse_sudo_args(rest) {
        Ok(Some(inv)) => inv,
        Ok(None) => {
            eprintln!("usage: sudo [-nkvEHisS] [-u root] [--] command [args...]");
            return ExitCode::from(1);
        }
        Err((code, msg)) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            return ExitCode::from(code);
        }
    };

    let sock_path = supervisor_socket_path();

    let mut env_map = serde_json::Map::new();
    if inv.preserve_env {
        for (k, v) in env::vars() {
            if !k.starts_with("LD_") && k != "PATH" {
                env_map.insert(k, serde_json::Value::String(v));
            }
        }
    } else {
        for k in [
            "TERM",
            "LANG",
            "LC_ALL",
            "COLORTERM",
            "NO_COLOR",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
        ] {
            if let Ok(v) = env::var(k) {
                env_map.insert(k.to_string(), serde_json::Value::String(v));
            }
        }
    }

    let cwd = env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    // First attempt: uses cached 5-minute grant or Android BiometricPrompt (fingerprint/PIN).
    // When -S is passed explicitly, read credential from stdin up front.
    let initial_cred = if inv.read_stdin_password && !inv.invalidate_cache && !inv.non_interactive {
        match prompt_sudo_pin(true) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("sudo: failed to read PIN from stdin: {e}");
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    match try_sudo_once(&sock_path, &inv, &env_map, cwd.as_deref(), initial_cred.as_deref()) {
        SudoAttempt::Exit(code) => return code,
        SudoAttempt::NeedPin(msg) => {
            if let Some(m) = msg {
                eprintln!("{m}");
            }
            if inv.non_interactive || inv.read_stdin_password {
                eprintln!("sudo: a PIN is required");
                return ExitCode::from(1);
            }
        }
    }

    for attempt in 0..3 {
        let pin = match prompt_sudo_pin(false) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("sudo: failed to read PIN: {e}");
                return ExitCode::from(1);
            }
        };
        match try_sudo_once(&sock_path, &inv, &env_map, cwd.as_deref(), Some(&pin)) {
            SudoAttempt::Exit(code) => return code,
            SudoAttempt::NeedPin(msg) => {
                if attempt < 2 {
                    eprintln!("{}", msg.as_deref().unwrap_or("Sorry, try again."));
                } else {
                    eprintln!("sudo: 3 incorrect PIN attempts");
                }
            }
        }
    }
    ExitCode::from(1)
}

const DEFAULT_LOCK_PIN: &str = "0000";
const LOCK_HASH_ROUNDS: u32 = 100_000;

fn resolve_lock_hash_path() -> PathBuf {
    if let Ok(explicit) = env::var("ANDY_LOCK_HASH_FILE") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() && home != "/" {
            return PathBuf::from(home).join(".config/andy/lock.hash");
        }
    }
    if let Ok(pam_user) = env::var("PAM_USER") {
        if !pam_user.is_empty() && !pam_user.contains('/') && pam_user != ".." {
            return PathBuf::from("/home")
                .join(pam_user)
                .join(".config/andy/lock.hash");
        }
    }
    PathBuf::from("/home/andy/.config/andy/lock.hash")
}

fn derive_lock_hash_hex(salt: &[u8], secret: &[u8], rounds: u32) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"andy-lock-v1:");
    hasher.update(salt);
    hasher.update(b":");
    hasher.update(secret);
    let mut digest = hasher.finalize();
    for _ in 1..rounds {
        let mut h = Sha256::new();
        h.update(digest);
        h.update(salt);
        digest = h.finalize();
    }
    hex::encode(digest)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_lock_secret(hash_file: &Path, candidate: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    match std::fs::read_to_string(hash_file) {
        Ok(raw) => {
            let line = raw.trim();
            let mut parts = line.split('$');
            let (Some(scheme), Some(rounds_s), Some(salt_hex), Some(expected_hex)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return false;
            };
            if scheme != "sha256" || parts.next().is_some() {
                return false;
            }
            let Ok(rounds) = rounds_s.parse::<u32>() else {
                return false;
            };
            if !(1..=2_000_000).contains(&rounds) {
                return false;
            }
            let Ok(salt) = hex::decode(salt_hex) else {
                return false;
            };
            let actual_hex = derive_lock_hash_hex(&salt, candidate.as_bytes(), rounds);
            constant_time_eq(actual_hex.as_bytes(), expected_hex.as_bytes())
        }
        Err(_) => {
            // Uninitialized container: accept documented default PIN until user runs `andy lock-pin <pin>`.
            constant_time_eq(candidate.as_bytes(), DEFAULT_LOCK_PIN.as_bytes())
        }
    }
}

fn write_lock_hash(hash_file: &Path, secret: &str) -> std::io::Result<()> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    if secret.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "PIN/password must not be empty",
        ));
    }
    let mut salt = [0u8; 16];
    let mut urand = std::fs::File::open("/dev/urandom")?;
    urand.read_exact(&mut salt)?;
    let salt_hex = hex::encode(salt);
    let digest_hex = derive_lock_hash_hex(&salt, secret.as_bytes(), LOCK_HASH_ROUNDS);
    let record = format!("sha256${LOCK_HASH_ROUNDS}${salt_hex}${digest_hex}\n");
    if let Some(parent) = hash_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = hash_file.with_extension("hash.tmp");
    std::fs::write(&tmp, record.as_bytes())?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, hash_file)?;
    Ok(())
}

/// Non-SUID PAM verifier invoked by `/etc/pam.d/andy-auth` via
/// `pam_exec.so expose_authtok quiet /usr/local/bin/andy-pam-auth`.
fn run_pam_auth_applet(_rest: &[String]) -> ExitCode {
    use std::io::Read;
    let mut raw = Vec::new();
    if std::io::stdin().read_to_end(&mut raw).is_err() {
        return ExitCode::FAILURE;
    }
    while matches!(raw.last(), Some(0 | b'\n' | b'\r')) {
        raw.pop();
    }
    let Ok(candidate) = std::str::from_utf8(&raw) else {
        return ExitCode::FAILURE;
    };
    let hash_file = resolve_lock_hash_path();
    if verify_lock_secret(&hash_file, candidate) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Set or verify the lockscreen PIN/password inside the `MS_NOSUID` Arch container.
fn run_lock_pin_applet(rest: &[String]) -> ExitCode {
    use std::io::Read;
    let hash_file = resolve_lock_hash_path();
    match rest.first().map(String::as_str) {
        Some("--verify") => {
            let Some(cand) = rest.get(1) else {
                eprintln!("Usage: andy lock-pin --verify <pin>");
                return ExitCode::from(2);
            };
            if verify_lock_secret(&hash_file, cand) {
                println!("ok");
                ExitCode::SUCCESS
            } else {
                eprintln!("mismatch");
                ExitCode::FAILURE
            }
        }
        Some("--stdin") => {
            let mut raw = String::new();
            if std::io::stdin().read_to_string(&mut raw).is_err() {
                return ExitCode::FAILURE;
            }
            let secret = raw.trim_end_matches(&['\0', '\r', '\n'][..]);
            match write_lock_hash(&hash_file, secret) {
                Ok(()) => {
                    println!("Lockscreen PIN updated ({})", hash_file.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy lock-pin: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(secret) if !secret.starts_with('-') => match write_lock_hash(&hash_file, secret) {
            Ok(()) => {
                println!("Lockscreen PIN updated ({})", hash_file.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("andy lock-pin: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("Usage: andy lock-pin <new-pin> | --stdin | --verify <pin>");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod lock_auth_tests {
    use super::*;

    #[test]
    fn pam_auth_default_pin_and_custom_salted_hash() {
        let dir = std::env::temp_dir().join(format!("andy-pam-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hash_path = dir.join("lock.hash");

        // Uninitialized -> default PIN 0000 accepted, wrong/empty rejected
        assert!(verify_lock_secret(&hash_path, "0000"));
        assert!(!verify_lock_secret(&hash_path, "1234"));
        assert!(!verify_lock_secret(&hash_path, ""));

        // Write custom salted hash -> only new PIN matches
        write_lock_hash(&hash_path, "482910").unwrap();
        assert!(verify_lock_secret(&hash_path, "482910"));
        assert!(!verify_lock_secret(&hash_path, "0000"));
        assert!(!verify_lock_secret(&hash_path, "482911"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod varlink_client_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_sock_path(label: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            "/tmp/av-{label}-{}-{n}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn varlink_call_nul_framing_and_audio_get_volume() {
        let sock = temp_sock_path("audio");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind mock varlink listener");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut raw = Vec::new();
            let n = reader.read_until(0, &mut raw).expect("read_until NUL");
            assert!(n > 1, "expected non-empty NUL-terminated frame");
            assert_eq!(raw.last(), Some(&0), "frame must be NUL-terminated");
            assert!(
                !raw.contains(&b'\n'),
                "Varlink frame must not contain newline framing"
            );
            raw.pop();

            let req: serde_json::Value =
                serde_json::from_slice(&raw).expect("valid JSON request");
            assert_eq!(req["method"], "org.andy.Audio.GetVolume");
            assert_eq!(req["parameters"], serde_json::json!({ "stream": "music" }));

            let mut reply = serde_json::to_vec(&serde_json::json!({
                "parameters": {
                    "volume": {
                        "stream": "music",
                        "level": 9,
                        "max": 15,
                        "muted": false
                    }
                }
            }))
            .unwrap();
            reply.push(0);
            stream.write_all(&reply).expect("write reply");
            stream.flush().expect("flush reply");
        });

        let res = varlink_call(
            &sock,
            "org.andy.Audio.GetVolume",
            serde_json::json!({ "stream": "music" }),
        )
        .expect("varlink_call should succeed");

        assert_eq!(res["volume"]["stream"], "music");
        assert_eq!(res["volume"]["level"], 9);
        assert_eq!(res["volume"]["max"], 15);
        assert_eq!(res["volume"]["muted"], false);

        server.join().expect("server thread");
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn varlink_call_returns_err_on_varlink_error_reply() {
        let sock = temp_sock_path("error");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind mock varlink listener");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut raw = Vec::new();
            reader.read_until(0, &mut raw).expect("read_until NUL");

            let mut reply = serde_json::to_vec(&serde_json::json!({
                "error": "org.varlink.service.MethodNotFound",
                "parameters": { "method": "org.andy.Audio.NoSuchMethod" }
            }))
            .unwrap();
            reply.push(0);
            stream.write_all(&reply).expect("write error reply");
            stream.flush().expect("flush error reply");
        });

        let err = varlink_call(
            &sock,
            "org.andy.Audio.NoSuchMethod",
            serde_json::json!({}),
        )
        .expect_err("varlink_call must return Err on error reply");

        assert!(
            err.contains("org.varlink.service.MethodNotFound"),
            "unexpected error string: {err}"
        );
        assert!(
            err.contains("org.andy.Audio.NoSuchMethod"),
            "error parameters should be preserved: {err}"
        );

        server.join().expect("server thread");
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn varlink_call_defaults_missing_parameters_to_empty_object() {
        let sock = temp_sock_path("empty-params");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind mock varlink listener");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut raw = Vec::new();
            reader.read_until(0, &mut raw).expect("read_until NUL");

            let mut reply = b"{}".to_vec();
            reply.push(0);
            stream.write_all(&reply).expect("write empty reply");
            stream.flush().expect("flush empty reply");
        });

        let res = varlink_call(
            &sock,
            "org.andy.Network.Disconnect",
            serde_json::json!({}),
        )
        .expect("varlink_call should succeed on empty reply");
        assert_eq!(res, serde_json::json!({}));

        server.join().expect("server thread");
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn varlink_call_batch_reuses_single_unix_connection() {
        let sock = temp_sock_path("batch");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind mock varlink listener");

        // Server accepts EXACTLY ONE connection and serves 3 sequential NUL-framed calls.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept single batch conn");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut served = 0usize;
            loop {
                let mut raw = Vec::new();
                let n = reader.read_until(0, &mut raw).expect("read_until NUL");
                if n == 0 {
                    break;
                }
                if raw.last() == Some(&0) {
                    raw.pop();
                }
                let req: serde_json::Value = serde_json::from_slice(&raw).expect("valid JSON");
                served += 1;
                let reply_obj = match req["method"].as_str().unwrap_or("") {
                    "org.andy.Power.GetBattery" => {
                        serde_json::json!({ "parameters": { "percentage": 88 } })
                    }
                    "org.andy.Audio.GetVolume" => serde_json::json!({
                        "parameters": { "stream": req["parameters"]["stream"], "level": 7 }
                    }),
                    _ => serde_json::json!({
                        "error": "org.varlink.service.MethodNotFound",
                        "parameters": {}
                    }),
                };
                let mut bytes = serde_json::to_vec(&reply_obj).unwrap();
                bytes.push(0);
                stream.write_all(&bytes).expect("write reply");
                stream.flush().expect("flush reply");
            }
            assert_eq!(served, 3, "all 3 calls must arrive on ONE AF_UNIX connection");
        });

        let calls = parse_batch_args(&[
            "org.andy.Power.GetBattery".into(),
            "org.andy.Audio.GetVolume".into(),
            r#"{"stream":"music"}"#.into(),
            "org.andy.Unknown.Method".into(),
        ])
        .expect("parse batch args");
        assert_eq!(calls.len(), 3);

        let replies = varlink_call_batch(&sock, &calls).expect("batch call succeeds");
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0].as_ref().unwrap()["percentage"], 88);
        assert_eq!(replies[1].as_ref().unwrap()["stream"], "music");
        assert_eq!(replies[1].as_ref().unwrap()["level"], 7);
        assert_eq!(
            replies[2].as_ref().unwrap_err()["error"],
            "org.varlink.service.MethodNotFound"
        );

        server.join().expect("server thread");
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn parse_batch_line_handles_blank_comments_and_params() {
        assert!(parse_batch_line("   ").unwrap().is_none());
        assert!(parse_batch_line("# comment").unwrap().is_none());
        let (m1, p1) = parse_batch_line("org.andy.Power.GetBattery").unwrap().unwrap();
        assert_eq!(m1, "org.andy.Power.GetBattery");
        assert_eq!(p1, serde_json::json!({}));
        let (m2, p2) =
            parse_batch_line(r#"org.andy.Display.SetBrightness {"percent": 50}"#)
                .unwrap()
                .unwrap();
        assert_eq!(m2, "org.andy.Display.SetBrightness");
        assert_eq!(p2, serde_json::json!({ "percent": 50 }));
        assert!(parse_batch_line("org.andy.Display.SetBrightness {bad").is_err());
    }

    #[test]
    fn parse_sudo_args_handles_standard_flags_and_commands() {
        let inv = parse_sudo_args(&[
            "-n".into(),
            "-E".into(),
            "pacman".into(),
            "-Sy".into(),
            "tailscale".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(inv.program, "pacman");
        assert_eq!(inv.args, vec!["-Sy", "tailscale"]);
        assert!(inv.non_interactive);
        assert!(inv.preserve_env);
        assert!(!inv.invalidate_cache);

        let inv_k = parse_sudo_args(&["-k".into()]).unwrap().unwrap();
        assert!(inv_k.invalidate_cache);
        assert!(inv_k.program.is_empty());

        let inv_i = parse_sudo_args(&["-i".into()]).unwrap().unwrap();
        assert_eq!(inv_i.program, "/bin/bash");
        assert_eq!(inv_i.args, vec!["-l"]);

        let inv_u_err = parse_sudo_args(&["-u".into(), "nobody".into(), "id".into()]);
        assert!(inv_u_err.is_err());
    }
}
