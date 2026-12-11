//! Bidirectional Wayland (`wl-copy`/`wl-paste`) <-> `OmandyAndyBridge` MIME clipboard sync
//! with hard `EXTRA_IS_SENSITIVE`, protected package, and OTP/2FA leak prevention.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DEFAULT_MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
pub const DEFAULT_INLINE_IMAGE_THRESHOLD: usize = 64 * 1024; // 64 KiB: above this use zero-copy ~/Phone/.omandy-clip/ ref
pub const DEFAULT_CLIP_RING_CAPACITY: usize = 4;

const PROTECTED_PACKAGE_PREFIXES: &[&str] = &[
    "com.example.bank.",
    "com.example.bank.",
    "com.example.egov",
    "com.example.eid.",
    "com.example.esign.",
    "com.pingidentity.",
    "prod.com.pingidentity.",
    "com.google.android.apps.authenticator2",
    "com.google.android.apps.walletnfcrel",
    "com.paypal.android.",
    "com.microsoft.windowsintune.",
    "com.github.android",
    "com.azure.authenticator",
    "com.okta.android.auth",
    "com.duosecurity.duomobile",
    "com.beemdevelopment.aegis",
    "org.fedorahosted.freeotp",
    "com.bitwarden.",
    "com.x8bit.bitwarden",
    "com.kunzisoft.keepass",
    "com.onepassword.",
    "org.keepassdx",
    "com.android.settings.biometrics",
];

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
    pub is_sensitive: bool,
    pub source_package: Option<String>,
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
    BlockedSensitive,
    BlockedProtectedPackage(String),
    BlockedOtp,
    RejectedOversize {
        actual: usize,
        limit: usize,
    },
    RejectedInvalidPayload(&'static str),
}

/// Checks if a package belongs to banking or credential managers.
pub fn is_protected_package(pkg: Option<&str>) -> bool {
    let Some(p) = pkg else {
        return false;
    };
    PROTECTED_PACKAGE_PREFIXES
        .iter()
        .any(|prefix| p == prefix.trim_end_matches('.') || p.starts_with(prefix))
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
        if item.is_sensitive {
            return Err(SyncDecision::BlockedSensitive);
        }
        if let Some(pkg) = item.source_package.as_deref() {
            if is_protected_package(Some(pkg)) {
                return Err(SyncDecision::BlockedProtectedPackage(pkg.to_string()));
            }
        }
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

    /// Synchronizes current Wayland clipboard -> Android (`OmandyAndyBridge`).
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

    /// Synchronizes current Android (`OmandyAndyBridge`) clipboard -> Wayland.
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
            is_sensitive: false,
            source_package: None,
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

/// Real Android `OmandyAndyBridge` MCP AF_UNIX clipboard adapter supporting MIME text & images.
/// For large images (> `inline_threshold_bytes`), writes once to F2FS shared storage
/// (`~/Phone/.omandy-clip/`) with bounded LRU eviction and sends a ~160-byte `file_ref`
/// instead of Base64-encoding megabytes over JSON-RPC.
pub struct McpClipboardAdapter {
    socket_path: PathBuf,
    shared_clip_dir: Option<PathBuf>,
    inline_threshold_bytes: usize,
    ring_capacity: usize,
}

impl McpClipboardAdapter {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            shared_clip_dir: None,
            inline_threshold_bytes: DEFAULT_INLINE_IMAGE_THRESHOLD,
            ring_capacity: DEFAULT_CLIP_RING_CAPACITY,
        }
    }

    pub fn with_shared_clip_dir(
        mut self,
        dir: impl Into<PathBuf>,
        inline_threshold_bytes: usize,
        ring_capacity: usize,
    ) -> Self {
        self.shared_clip_dir = Some(dir.into());
        self.inline_threshold_bytes = inline_threshold_bytes;
        self.ring_capacity = ring_capacity.max(1);
        self
    }

    /// Encodes a clipboard write request payload (public for wire-size benchmarking & tests).
    pub fn encode_write_arguments(&self, item: &ClipboardItem) -> Result<Value, String> {
        match item.mime {
            ClipboardMime::TextPlain => {
                let text = String::from_utf8(item.bytes.clone())
                    .map_err(|e| format!("utf8 text clipboard: {e}"))?;
                Ok(json!({
                    "mime_type": item.mime.as_str(),
                    "content": text,
                }))
            }
            ClipboardMime::ImagePng | ClipboardMime::ImageJpeg => {
                if let Some(dir) = &self.shared_clip_dir {
                    if item.bytes.len() > self.inline_threshold_bytes {
                        let path = stage_image_lru(dir, item, self.ring_capacity)?;
                        let file_name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default();
                        return Ok(json!({
                            "mime_type": item.mime.as_str(),
                            "file_ref": file_name,
                            "sha256": item.sha256_hex(),
                            "size_bytes": item.bytes.len(),
                        }));
                    }
                }
                Ok(json!({
                    "mime_type": item.mime.as_str(),
                    "content_base64": BASE64.encode(&item.bytes),
                }))
            }
        }
    }

    fn call_mcp(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("connect {}: {e}", self.socket_path.display()))?;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        stream
            .write_all(format!("{req}\n").as_bytes())
            .map_err(|e| format!("write mcp: {e}"))?;
        stream.flush().map_err(|e| format!("flush mcp: {e}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("read mcp: {e}"))?;
        let parsed: Value =
            serde_json::from_str(line.trim()).map_err(|e| format!("parse mcp: {e}"))?;
        if let Some(err) = parsed.get("error") {
            return Err(format!("MCP error: {err}"));
        }
        parsed
            .get("result")
            .cloned()
            .ok_or_else(|| "missing result in MCP reply".to_string())
    }
}

impl ClipboardBackend for McpClipboardAdapter {
    fn read_clipboard(&self) -> Result<Option<ClipboardItem>, String> {
        let res = self.call_mcp("phone.clipboard.get", json!({ "include_media": true }))?;
        if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            let txt = res
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            if txt.contains("EXTRA_IS_SENSITIVE") {
                return Ok(Some(ClipboardItem {
                    mime: ClipboardMime::TextPlain,
                    bytes: Vec::new(),
                    is_sensitive: true,
                    source_package: None,
                }));
            }
            return Err(txt.to_string());
        }
        let Some(sc) = res.get("structuredContent") else {
            return Ok(None);
        };
        let is_sensitive = sc
            .get("is_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_package = sc
            .get("source_package")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let mime_str = sc
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("text/plain;charset=utf-8");
        let Some(mime) = ClipboardMime::from_mime_str(mime_str) else {
            return Ok(None);
        };
        let bytes = if let Some(file_ref) = sc.get("file_ref").and_then(Value::as_str) {
            let Some(dir) = &self.shared_clip_dir else {
                return Err("received file_ref without configured shared_clip_dir".into());
            };
            if file_ref.contains('/') || file_ref.contains('\\') || file_ref.contains("..") {
                return Err(format!("unsafe clipboard file_ref rejected: '{file_ref}'"));
            }
            let path = dir.join(file_ref);
            std::fs::read(&path)
                .map_err(|e| format!("read clipboard file_ref {}: {e}", path.display()))?
        } else if let Some(b64) = sc.get("content_base64").and_then(Value::as_str) {
            BASE64
                .decode(b64)
                .map_err(|e| format!("decode clipboard base64: {e}"))?
        } else if let Some(text) = sc.get("content").and_then(Value::as_str) {
            text.as_bytes().to_vec()
        } else {
            return Ok(None);
        };

        Ok(Some(ClipboardItem {
            mime,
            bytes,
            is_sensitive,
            source_package,
        }))
    }

    fn write_clipboard(&self, item: &ClipboardItem) -> Result<(), String> {
        let args = self.encode_write_arguments(item)?;
        let res = self.call_mcp("phone.clipboard.set", args)?;
        if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            return Err(res
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("phone.clipboard.set failed")
                .to_string());
        }
        Ok(())
    }
}

/// Content-addressed zero-copy image staging in `~/Phone/.omandy-clip/` with bounded LRU eviction.
pub fn stage_image_lru(
    dir: &Path,
    item: &ClipboardItem,
    max_entries: usize,
) -> Result<PathBuf, String> {
    let ext = match item.mime {
        ClipboardMime::ImagePng => "png",
        ClipboardMime::ImageJpeg => "jpg",
        ClipboardMime::TextPlain => return Err("stage_image_lru requires image MIME".into()),
    };
    std::fs::create_dir_all(dir).map_err(|e| format!("create clip dir: {e}"))?;
    let path = dir.join(format!("clip-{}.{ext}", &item.sha256_hex()[..16]));
    // Content-addressed dedup: skip disk write if identical digest already staged!
    if !path.is_file() {
        std::fs::write(&path, &item.bytes).map_err(|e| format!("write clip image: {e}"))?;
    }

    // Bounded LRU cleanup: keep newest `max_entries` files by mtime.
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|e| format!("read clip dir: {e}"))?
        .filter_map(Result::ok)
        .filter(|e| e.path() != path && e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| {
            let mt = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mt, e.path())
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let keep_others = max_entries.saturating_sub(1);
    for (_, old_path) in files.into_iter().skip(keep_others) {
        let _ = std::fs::remove_file(old_path);
    }
    Ok(path)
}

/// Backwards-compatible helper staging an image with default bounded capacity.
pub fn stage_image_for_android(dir: &Path, item: &ClipboardItem) -> Result<PathBuf, String> {
    stage_image_lru(dir, item, DEFAULT_CLIP_RING_CAPACITY)
}
