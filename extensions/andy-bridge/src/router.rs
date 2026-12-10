//! Intelligent `omandy-open` (`xdg-open`) URL/file router for `refphone`:
//! - `https://payme.sk/...` and `paybysquare://...` -> Example Bank (`com.example.bank`)
//! - `tel:`, `sms:`, `smsto:`, `geo:`, `intent:`, `market:` -> Android via `OmandyAgentCore`
//! - Standard `http://` / `https://` -> Linux Firefox
//! - Local PDFs / images / documents -> Linux desktop handler

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteDecision {
    /// Route SBA payme.sk or PAY by square link directly to native Example Bank on primary display.
    PaymentDeepLink {
        target_package: String,
        target_activity: String,
        uri: String,
    },
    /// Route telephony, SMS, maps, or Android deep links to Android via `OmandyAgentCore`.
    AndroidIntent {
        scheme: String,
        uri: String,
    },
    /// Route normal web links to Linux Firefox inside Arch.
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
    pub payment_package: String,
    pub payment_deeplink_activity: String,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            linux_browser: "firefox".into(),
            pdf_viewer: "firefox".into(),
            image_viewer: "imv".into(),
            payment_package: "com.example.bank".into(),
            payment_deeplink_activity: "com.example.bank/.PaymentDeepLinkActivity"
                .into(),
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

    // 1. SBA payme.sk payment URLs -> native configured banking payment activity.
    if is_payme_url(&lower) {
        return Ok(RouteDecision::PaymentDeepLink {
            target_package: cfg.payment_package.clone(),
            target_activity: cfg.payment_deeplink_activity.clone(),
            uri: trimmed.to_string(),
        });
    }
    if lower.starts_with("paybysquare://") {
        return Ok(RouteDecision::PaymentDeepLink {
            target_package: cfg.payment_package.clone(),
            target_activity: "com.example.bank/.OpenPaymentActivity"
                .into(),
            uri: trimmed.to_string(),
        });
    }

    // 2. Native Android telephony / geo / eGov / MFA authenticator / GitHub / intent schemes -> native display 0.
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
                | "egov"
                | "eidentita"
                | "edoklady"
                | "eid"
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

    // 3. Bare filesystem path -> Linux handler.
    Ok(classify_local_path(trimmed, cfg))
}

/// Converts a `RouteDecision` targeting Android into the exact `OmandyAgentCore` MCP tool call.
pub fn to_android_mcp_call(decision: &RouteDecision) -> Option<(&'static str, Value)> {
    match decision {
        RouteDecision::PaymentDeepLink {
            target_package,
            target_activity,
            uri,
        } => Some((
            "phone.intent.open",
            json!({
                "action": "android.intent.action.VIEW",
                "uri": uri,
                "package": target_package,
                "component": target_activity,
                "display_id": 0,
            }),
        )),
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

fn is_payme_url(lower: &str) -> bool {
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host == "payme.sk" || host == "www.payme.sk" || host.ends_with(".payme.sk")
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
