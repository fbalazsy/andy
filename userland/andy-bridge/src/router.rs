//! Intelligent `andy open` (`xdg-open`) URL/file router:
//! - `tel:`, `sms:`, `smsto:`, `geo:`, `intent:`, `market:`, `otpauth:` -> Android via `AndyBridge`
//! - Standard `http://` / `https://` -> Linux browser
//! - Local PDFs / images / documents -> Linux desktop handler

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteDecision {
    /// Route telephony, SMS, maps, MFA, or Android deep links to Android via `AndyBridge`.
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

    // 1. Native Android telephony / geo / MFA authenticator / intent schemes -> native display 0.
    if let Some((scheme, _rest)) = lower.split_once(':') {
        if matches!(
            scheme,
            "tel"
                | "sms"
                | "smsto"
                | "mms"
                | "geo"
                | "intent"
                | "market"
                | "android-app"
                | "otpauth"
                | "otpauth-migration"
                | "pingid"
                | "github"
        ) {
            return Ok(RouteDecision::AndroidIntent {
                scheme: scheme.to_string(),
                uri: trimmed.to_string(),
            });
        }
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
    }

    // 2. Bare filesystem path -> Linux handler.
    Ok(classify_local_path(trimmed, cfg))
}

/// Converts a `RouteDecision` targeting Android into the exact `AndyBridge` MCP tool call.
pub fn to_android_mcp_call(decision: &RouteDecision) -> Option<(&'static str, Value)> {
    match decision {
        RouteDecision::AndroidIntent { scheme, uri } => Some((
            "phone.intent.open",
            json!({
                "action": "android.intent.action.VIEW",
                "scheme": scheme,
                "uri": uri,
                "display_id": 0,
            }),
        )),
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
