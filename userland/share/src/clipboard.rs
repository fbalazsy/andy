//! Wayland (`wl-copy`/`wl-paste`) <-> Android clipboard synchronisation with
//! sensitive-clip, protected-package and one-time-code filtering.

use andy_varlink::clipboard::{Clipboard, GetParams, SetParams};
use andy_varlink::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const DEFAULT_MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardMime {
    #[serde(rename = "text/plain;charset=utf-8")]
    TextPlain,
    #[serde(rename = "image/png")]
    ImagePng,
    #[serde(rename = "image/jpeg")]
    ImageJpeg,
}

impl ClipboardMime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TextPlain => "text/plain;charset=utf-8",
            Self::ImagePng => "image/png",
            Self::ImageJpeg => "image/jpeg",
        }
    }

    pub fn from_mime_str(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.starts_with("text/plain") {
            Some(Self::TextPlain)
        } else if lower == "image/png" {
            Some(Self::ImagePng)
        } else if lower == "image/jpeg" || lower == "image/jpg" {
            Some(Self::ImageJpeg)
        } else {
            None
        }
    }

    pub fn validate_magic(self, bytes: &[u8]) -> bool {
        match self {
            Self::TextPlain => std::str::from_utf8(bytes).is_ok(),
            Self::ImagePng => bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n",
            Self::ImageJpeg => bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardItem {
    pub mime: ClipboardMime,
    pub bytes: Vec<u8>,
}

impl ClipboardItem {
    pub fn sha256_hex(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.mime.as_str().as_bytes());
        h.update(b":");
        h.update(&self.bytes);
        hex::encode(h.finalize())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncDecision {
    Synced {
        direction: &'static str,
        mime: ClipboardMime,
        sha256: String,
        bytes: usize,
    },
    Unchanged,
    BlockedOtp,
    RejectedOversize {
        actual: usize,
        limit: usize,
    },
    RejectedInvalidPayload(&'static str),
}

/// Detects common OTP / 2FA / TOTP / PingID authorization codes in text clipboard items.
pub fn contains_otp_secret(text: &str) -> bool {
    let trimmed = text.trim();
    // Standalone 6-digit or 3+3 space/dash TOTP token (exact Google Authenticator / PingID copy format).
    let compact: String = trimmed
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .collect();
    if trimmed.len() <= 9 && compact.len() == 6 && compact.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }

    let lower = text.to_ascii_lowercase();
    let keywords = [
        "otp",
        "totp",
        "pingid",
        "kod",
        "kód",
        "code",
        "pin",
        "overovac",
        "autorizac",
        "autorizač",
        "heslo",
        "password",
        "verification",
    ];
    let has_keyword = keywords.iter().any(|k| lower.contains(k));
    if !has_keyword {
        return false;
    }
    // Look for a 4..=8 consecutive ASCII digit token.
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| (4..=8).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_digit()))
}

pub trait ClipboardBackend {
    fn read_clipboard(&self) -> Result<Option<ClipboardItem>, String>;
    fn write_clipboard(&self, item: &ClipboardItem) -> Result<(), String>;
}

/// Bidirectional clipboard synchronizer with SHA-256 loop prevention & security invariants.
pub struct ClipboardSyncEngine {
    max_bytes: usize,
    last_synced_hash: Option<String>,
}

impl Default for ClipboardSyncEngine {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CLIPBOARD_BYTES)
    }
}

impl ClipboardSyncEngine {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            last_synced_hash: None,
        }
    }

    pub fn validate_item(&self, item: &ClipboardItem) -> Result<(), SyncDecision> {
        if item.bytes.len() > self.max_bytes {
            return Err(SyncDecision::RejectedOversize {
                actual: item.bytes.len(),
                limit: self.max_bytes,
            });
        }
        if !item.mime.validate_magic(&item.bytes) {
            return Err(SyncDecision::RejectedInvalidPayload(
                "payload does not match declared MIME magic bytes",
            ));
        }
        if item.mime == ClipboardMime::TextPlain {
            if let Ok(s) = std::str::from_utf8(&item.bytes) {
                if contains_otp_secret(s) {
                    return Err(SyncDecision::BlockedOtp);
                }
            }
        }
        Ok(())
    }

    /// Copies the Wayland clipboard to Android.
    pub fn sync_wayland_to_android<W: ClipboardBackend, A: ClipboardBackend>(
        &mut self,
        wayland: &W,
        android: &A,
    ) -> Result<SyncDecision, String> {
        let Some(item) = wayland.read_clipboard()? else {
            return Ok(SyncDecision::Unchanged);
        };
        if let Err(blocked) = self.validate_item(&item) {
            return Ok(blocked);
        }
        let hash = item.sha256_hex();
        if self.last_synced_hash.as_deref() == Some(hash.as_str()) {
            return Ok(SyncDecision::Unchanged);
        }
        android.write_clipboard(&item)?;
        self.last_synced_hash = Some(hash.clone());
        Ok(SyncDecision::Synced {
            direction: "wayland->android",
            mime: item.mime,
            sha256: hash,
            bytes: item.bytes.len(),
        })
    }

    /// Copies the Android clipboard to Wayland.
    pub fn sync_android_to_wayland<A: ClipboardBackend, W: ClipboardBackend>(
        &mut self,
        android: &A,
        wayland: &W,
    ) -> Result<SyncDecision, String> {
        let Some(item) = android.read_clipboard()? else {
            return Ok(SyncDecision::Unchanged);
        };
        if let Err(blocked) = self.validate_item(&item) {
            return Ok(blocked);
        }
        let hash = item.sha256_hex();
        if self.last_synced_hash.as_deref() == Some(hash.as_str()) {
            return Ok(SyncDecision::Unchanged);
        }
        wayland.write_clipboard(&item)?;
        self.last_synced_hash = Some(hash.clone());
        Ok(SyncDecision::Synced {
            direction: "android->wayland",
            mime: item.mime,
            sha256: hash,
            bytes: item.bytes.len(),
        })
    }
}

/// Real Wayland clipboard adapter using `wl-paste` and `wl-copy`.
pub struct WlClipboardAdapter;

impl ClipboardBackend for WlClipboardAdapter {
    fn read_clipboard(&self) -> Result<Option<ClipboardItem>, String> {
        let list = Command::new("wl-paste")
            .arg("--list-types")
            .output()
            .map_err(|e| format!("wl-paste --list-types: {e}"))?;
        if !list.status.success() {
            return Ok(None);
        }
        let types = String::from_utf8_lossy(&list.stdout);
        let chosen = [
            ClipboardMime::ImagePng,
            ClipboardMime::ImageJpeg,
            ClipboardMime::TextPlain,
        ]
        .into_iter()
        .find(|m| {
            types.lines().any(|line| {
                let l = line.trim();
                l.eq_ignore_ascii_case(m.as_str())
                    || (*m == ClipboardMime::TextPlain && l.starts_with("text/plain"))
            })
        });
        let Some(mime) = chosen else {
            return Ok(None);
        };
        let data = Command::new("wl-paste")
            .arg("--no-newline")
            .arg("--type")
            .arg(mime.as_str())
            .output()
            .map_err(|e| format!("wl-paste --type {}: {e}", mime.as_str()))?;
        if !data.status.success() {
            return Ok(None);
        }
        Ok(Some(ClipboardItem {
            mime,
            bytes: data.stdout,
        }))
    }

    fn write_clipboard(&self, item: &ClipboardItem) -> Result<(), String> {
        let mut child = Command::new("wl-copy")
            .arg("--type")
            .arg(item.mime.as_str())
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn wl-copy: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&item.bytes)
                .map_err(|e| format!("write wl-copy stdin: {e}"))?;
        }
        let st = child.wait().map_err(|e| format!("wait wl-copy: {e}"))?;
        if !st.success() {
            return Err(format!("wl-copy exited with {st}"));
        }
        Ok(())
    }
}

/// Android clipboard through `org.andy.Clipboard`. The interface carries text
/// only; the framework withholds sensitive clips.
pub struct FrameworkClipboard {
    socket_path: PathBuf,
    runtime: tokio::runtime::Runtime,
}

impl FrameworkClipboard {
    pub fn new(socket_path: impl Into<PathBuf>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        Ok(Self { socket_path: socket_path.into(), runtime })
    }

    async fn connect(&self) -> Result<Connection, String> {
        Connection::connect(&self.socket_path)
            .await
            .map_err(|e| format!("{}: {e}", self.socket_path.display()))
    }
}

impl ClipboardBackend for FrameworkClipboard {
    fn read_clipboard(&self) -> Result<Option<ClipboardItem>, String> {
        let reply = self.runtime.block_on(async {
            let mut conn = self.connect().await?;
            Clipboard::new(&mut conn).get(GetParams {}).await.map_err(|e| e.to_string())
        })?;
        let Some(text) = reply.text else {
            return Ok(None);
        };
        let mime = reply
            .mime_type
            .as_deref()
            .map_or(Some(ClipboardMime::TextPlain), ClipboardMime::from_mime_str);
        Ok(mime.map(|mime| ClipboardItem {
            mime,
            bytes: text.into_bytes(),
        }))
    }

    fn write_clipboard(&self, item: &ClipboardItem) -> Result<(), String> {
        if item.mime != ClipboardMime::TextPlain {
            return Err(format!("org.andy.Clipboard carries text only, not {}", item.mime.as_str()));
        }
        let text = String::from_utf8(item.bytes.clone()).map_err(|e| format!("clipboard text: {e}"))?;
        self.runtime.block_on(async {
            let mut conn = self.connect().await?;
            Clipboard::new(&mut conn)
                .set(SetParams { text, mime_type: Some(item.mime.as_str().into()) })
                .await
                .map(drop)
                .map_err(|e| e.to_string())
        })
    }
}
