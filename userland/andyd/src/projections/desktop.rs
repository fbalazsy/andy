//! XDG `.desktop` entry and icon synchronization for User 0 Android apps,
//! backed by `org.andy.Apps`.

use crate::framework::Framework;
use andy_varlink::apps::{self, App, Apps};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const MANAGED_PREFIX: &str = "andy-android-";
pub const MANAGED_MARKER: &str = "X-Andy-Managed=true";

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
        "com.android.camera2" => "camera-photo",
        "com.android.dialer" | "com.google.android.dialer" => "call-start",
        "com.android.messaging" | "com.google.android.apps.messaging" => "mail-unread",
        "com.android.contacts" => "x-office-address-book",
        "com.android.settings" => "preferences-system",
        "com.android.documentsui" => "system-file-manager",
        "com.android.calculator2" => "accessories-calculator",
        "com.android.deskclock" => "preferences-system-time",
        "com.android.calendar" => "x-office-calendar",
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

pub const ICON_BADGE_MARKER: &str = ".andy-badge-v2";

/// Stock AOSP helper/picker packages kept enabled inside Android so Android apps have
/// 100% vanilla intent targets (camera capture, contact/media pickers, WebView browser,
/// print spooler) without cluttering the Linux app launcher with duplicate stock icons.
pub fn is_hidden_stock_android_app(pkg: &str) -> bool {
    matches!(
        pkg,
        "org.chromium.webview_shell"
            | "com.android.contacts"
            | "com.android.gallery3d"
            | "com.android.camera2"
            | "com.android.dialer"
            | "com.android.messaging"
            | "com.android.deskclock"
            | "com.android.music"
            | "com.android.printspooler"
            | "com.android.htmlviewer"
            | "com.android.soundpicker"
    )
}

pub async fn hydrate_android_app_icons(applications_dir: &Path, apps: &[App], fw: &Framework) {
    let icons_dir = android_icons_dir(applications_dir);
    let badge_marker = icons_dir.join(ICON_BADGE_MARKER);
    let icons_dir_init = icons_dir.clone();
    let badge_marker_init = badge_marker.clone();
    let force_refresh = tokio::task::spawn_blocking(move || {
        let _ = fs::create_dir_all(&icons_dir_init);
        !badge_marker_init.is_file()
    })
    .await
    .unwrap_or(false);

    let mut refreshed_any = false;
    for app in apps {
        if !app.launchable
            || !is_valid_package_name(&app.package)
            || is_hidden_stock_android_app(&app.package)
        {
            continue;
        }
        let png_path = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package));
        if !force_refresh {
            let png_check = png_path.clone();
            let cached = tokio::task::spawn_blocking(move || {
                png_check.is_file()
                    && fs::metadata(&png_check).map(|m| m.len() > 64).unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if cached {
                continue;
            }
        }
        if let Ok(mut conn) = fw.connect().await {
            if let Ok(reply) = Apps::new(&mut conn)
                .get_icon(apps::GetIconParams {
                    package: app.package.clone(),
                    size: None,
                })
                .await
            {
                if let Some(bytes) = decode_base64_png(&reply.png) {
                    let tmp =
                        icons_dir.join(format!(".{MANAGED_PREFIX}{}.png.tmp", app.package));
                    let dst = png_path.clone();
                    let wrote = tokio::task::spawn_blocking(move || {
                        if fs::write(&tmp, &bytes).is_ok() {
                            fs::rename(&tmp, &dst).is_ok()
                        } else {
                            false
                        }
                    })
                    .await
                    .unwrap_or(false);
                    if wrote {
                        refreshed_any = true;
                    }
                }
            }
        }
    }
    if force_refresh && (refreshed_any || apps.iter().all(|a| !a.launchable)) {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = fs::write(&badge_marker, b"v2\n");
        })
        .await;
    }
}

pub fn sync_android_desktop_entries(
    applications_dir: &Path,
    apps: &[App],
) -> Result<DesktopSyncReport, String> {
    fs::create_dir_all(applications_dir)
        .map_err(|e| format!("create {}: {e}", applications_dir.display()))?;
    let icons_dir = android_icons_dir(applications_dir);
    let mut report = DesktopSyncReport::default();
    let mut expected = HashSet::new();

    for app in apps {
        if !app.launchable
            || !is_valid_package_name(&app.package)
            || is_hidden_stock_android_app(&app.package)
        {
            continue;
        }
        let filename = format!("{MANAGED_PREFIX}{}.desktop", app.package);
        let label = sanitize_desktop_value(&app.label);
        let display_name = if label.is_empty() {
            app.package.clone()
        } else {
            label
        };
        let cached_png = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package));
        let icon_name = if cached_png.is_file() {
            cached_png.to_string_lossy().into_owned()
        } else {
            fallback_xdg_icon_for_android_package(&app.package).to_string()
        };
        let wm_class = format!("{MANAGED_PREFIX}{}", app.package);
        let mime_line = app
            .schemes
            .as_deref()
            .map(|list| {
                let valid: Vec<String> = list
                    .iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| {
                        !s.is_empty()
                            && s.as_bytes()[0].is_ascii_alphabetic()
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
                    })
                    .map(|s| format!("x-scheme-handler/{s}"))
                    .collect();
                if valid.is_empty() {
                    String::new()
                } else {
                    format!("MimeType={};\n", valid.join(";"))
                }
            })
            .unwrap_or_default();
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={display_name}\n\
             Comment=Android application ({pkg}) via AndyFramework\n\
             Exec=andy launch {pkg} %u\n\
             Icon={icon_name}\n\
             Terminal=false\n\
             Categories=Android;Application;\n\
             {mime_line}\
             StartupNotify=true\n\
             StartupWMClass={wm_class}\n\
             {MANAGED_MARKER}\n\
             X-Andy-Android-Package={pkg}\n",
            pkg = app.package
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
        if !name.starts_with(MANAGED_PREFIX)
            || !name.ends_with(".desktop")
            || expected.contains(name)
        {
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
    if report.written > 0 || report.removed > 0 {
        let _ = std::process::Command::new("update-desktop-database")
            .arg(applications_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(report)
}
