//! URI handler routing (`andy-share open`):
//! - `tel:`, `sms:`, `smsto:`, `geo:`, `intent:`, `market:`, `otpauth:` -> Android (`org.andy.Apps.OpenUri`)
//! - `http://` / `https://` -> Linux browser
//! - local files -> Linux desktop handler

use andy_varlink::apps::OpenUriParams;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteDecision {
    /// Telephony, SMS, maps, MFA and Android deep links, opened by Android.
    AndroidIntent {
        scheme: String,
        uri: String,
    },
    /// Route normal web links to the Linux browser.
    LinuxBrowser {
        browser_bin: String,
        url: String,
    },
    /// Route local files to native Linux viewer (`xdg-open` fallback / `firefox` / `imv`).
    LinuxLocalFile {
        handler_bin: String,
        path: String,
    },
}

#[derive(Debug, Clone)]
pub struct RouterConfig {
    pub linux_browser: String,
    pub pdf_viewer: String,
    pub image_viewer: String,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            linux_browser: "firefox".into(),
            pdf_viewer: "firefox".into(),
            image_viewer: "imv".into(),
        }
    }
}

/// Pure deterministic classifier for any URI or local file path.
pub fn classify_uri(raw: &str, cfg: &RouterConfig) -> Result<RouteDecision, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty URI/path".into());
    }
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("URI contains forbidden control characters".into());
    }

    let lower = trimmed.to_ascii_lowercase();

    // 1. Native Android telephony / geo / MFA authenticator / custom app schemes -> Android.
    if let Some((scheme, _rest)) = lower.split_once(':') {
        if scheme == "http" || scheme == "https" {
            return Ok(RouteDecision::LinuxBrowser {
                browser_bin: cfg.linux_browser.clone(),
                url: trimmed.to_string(),
            });
        }
        if scheme == "file" {
            let path = trimmed
                .strip_prefix("file://")
                .unwrap_or(trimmed)
                .to_string();
            return Ok(classify_local_path(&path, cfg));
        }
        // Any valid RFC 3986 custom URI scheme (tel:, sms:, discord://, whatsapp://, intent://,
        // otpauth://, tg://, spotify://, banking/OAuth callbacks, etc.) routes to Android.
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.');
        if valid_scheme && scheme != "mailto" {
            return Ok(RouteDecision::AndroidIntent {
                scheme: scheme.to_string(),
                uri: trimmed.to_string(),
            });
        }
    }

    // 2. Bare filesystem path -> Linux handler.
    Ok(classify_local_path(trimmed, cfg))
}

/// The `org.andy.Apps.OpenUri` call for a decision that targets Android.
pub fn android_open_uri(decision: &RouteDecision) -> Option<OpenUriParams> {
    match decision {
        RouteDecision::AndroidIntent { uri, .. } => Some(OpenUriParams { uri: uri.clone(), mime_type: None, package: None }),
        RouteDecision::LinuxBrowser { .. } | RouteDecision::LinuxLocalFile { .. } => None,
    }
}

fn classify_local_path(path: &str, cfg: &RouterConfig) -> RouteDecision {
    let lower = path.to_ascii_lowercase();
    let handler_bin = if lower.ends_with(".pdf") {
        cfg.pdf_viewer.clone()
    } else if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
    {
        cfg.image_viewer.clone()
    } else {
        "xdg-open".to_string()
    };
    RouteDecision::LinuxLocalFile {
        handler_bin,
        path: path.to_string(),
    }
}
