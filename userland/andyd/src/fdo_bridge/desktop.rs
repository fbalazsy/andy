#![allow(unused_imports, dead_code)]
use super::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zbus::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value as ZValue};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DesktopSyncReport {
    pub written: usize,
    pub removed: usize,
    pub unchanged: usize,
}

pub fn is_valid_package_name(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.contains('.')
        && !pkg.contains("..")
        && !pkg.starts_with('.')
        && !pkg.ends_with('.')
        && pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

pub(crate) fn sanitize_desktop_value(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\n' && c != '\r' && c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn fallback_xdg_icon_for_android_package(pkg: &str) -> &'static str {
    match pkg {
        "com.android.camera2"  => "camera-photo",
        "com.android.dialer" | "com.google.android.dialer" => "call-start",
        "com.android.messaging" | "com.google.android.apps.messaging" => "mail-unread",
        "com.android.contacts" => "x-office-address-book",
        "com.android.settings" => "preferences-system",
        "com.android.documentsui" => "system-file-manager",
        "com.android.calculator2" => "accessories-calculator",
        "com.android.deskclock" => "preferences-system-time",
        "com.android.calendar"  => "x-office-calendar",
        _ => "application-x-executable",
    }
}

pub(crate) fn decode_base64_png(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    if out.len() >= 8 && &out[0..4] == b"\x89PNG" {
        Some(out)
    } else {
        None
    }
}

pub(crate) fn android_icons_dir(applications_dir: &Path) -> PathBuf {
    applications_dir
        .parent()
        .unwrap_or(applications_dir)
        .join("icons")
        .join("andy-android")
}

pub async fn hydrate_android_app_icons(
    applications_dir: &Path,
    apps: &[LaunchableApp],
    mcp: &McpCaller,
) {
    let icons_dir = android_icons_dir(applications_dir);
    let _ = fs::create_dir_all(&icons_dir);
    for app in apps {
        if !app.launchable || !is_valid_package_name(&app.package_name) {
            continue;
        }
        let png_path = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package_name));
        if png_path.is_file() && fs::metadata(&png_path).map(|m| m.len() > 64).unwrap_or(false) {
            continue;
        }
        if let Ok(res) = mcp
            .call_tool("phone.app.icon", json!({ "package": app.package_name }))
            .await
        {
            if let Some(b64) = res
                .pointer("/structuredContent/pngBase64")
                .and_then(Value::as_str)
            {
                if let Some(bytes) = decode_base64_png(b64) {
                    let tmp = icons_dir.join(format!(".{MANAGED_PREFIX}{}.png.tmp", app.package_name));
                    if fs::write(&tmp, &bytes).is_ok() {
                        let _ = fs::rename(&tmp, &png_path);
                    }
                }
            }
        }
    }
}

pub fn sync_android_desktop_entries(
    applications_dir: &Path,
    apps: &[LaunchableApp],
) -> Result<DesktopSyncReport, String> {
    fs::create_dir_all(applications_dir)
        .map_err(|e| format!("create {}: {e}", applications_dir.display()))?;
    let icons_dir = android_icons_dir(applications_dir);
    let mut report = DesktopSyncReport::default();
    let mut expected = HashSet::new();

    for app in apps {
        if !app.launchable || !is_valid_package_name(&app.package_name) {
            continue;
        }
        // Skip internal AOSP WebView test harness shell from polluting Linux app drawers.
        if app.package_name == "org.chromium.webview_shell" {
            continue;
        }
        let filename = format!("{MANAGED_PREFIX}{}.desktop", app.package_name);
        let label = sanitize_desktop_value(&app.label);
        let display_name = if label.is_empty() {
            app.package_name.clone()
        } else {
            label
        };
        let cached_png = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package_name));
        let icon = sanitize_desktop_value(&app.icon_name);
        let icon_name = if cached_png.is_file() {
            cached_png.to_string_lossy().into_owned()
        } else if icon.is_empty() || icon == "android" || icon.starts_with(MANAGED_PREFIX) {
            fallback_xdg_icon_for_android_package(&app.package_name).to_string()
        } else {
            icon
        };
        let wm_class = format!("{MANAGED_PREFIX}{}", app.package_name);
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={display_name}\n\
             Comment=Android application ({pkg}) via AndyBridge\n\
             Exec=andy launch {pkg}\n\
             Icon={icon_name}\n\
             Terminal=false\n\
             Categories=Android;Application;\n\
             StartupNotify=true\n\
             StartupWMClass={wm_class}\n\
             {MANAGED_MARKER}\n\
             X-Andy-Android-Package={pkg}\n",
            pkg = app.package_name
        );
        expected.insert(filename.clone());
        let target = applications_dir.join(&filename);
        if fs::read_to_string(&target).ok().as_deref() == Some(content.as_str()) {
            report.unchanged += 1;
            continue;
        }
        let tmp = applications_dir.join(format!(".{filename}.tmp"));
        fs::write(&tmp, content.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &target).map_err(|e| format!("rename {}: {e}", target.display()))?;
        report.written += 1;
    }

    for entry in fs::read_dir(applications_dir)
        .map_err(|e| format!("read_dir {}: {e}", applications_dir.display()))?
        .flatten()
    {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else { continue };
        if !name.starts_with(MANAGED_PREFIX) || !name.ends_with(".desktop") || expected.contains(name) {
            continue;
        }
        let path = entry.path();
        if let Ok(text) = fs::read_to_string(&path) {
            if text.lines().any(|l| l.trim() == MANAGED_MARKER) {
                let _ = fs::remove_file(&path);
                report.removed += 1;
            }
        }
    }
    Ok(report)
}

// ============================================================================
// Standard Freedesktop D-Bus Interfaces
// ============================================================================

