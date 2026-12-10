//! Android `Share Sheet` (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) inbox ingestor.
//!
//! Receives JSON handoff packets from `AndyAgentCore` (Android Layer 1), verifies
//! MIME magic bytes, prevents path traversal, stages PDF invoices / screenshots / text
//! into `~/Phone/Inbox/`, and emits structured `AgentShareMetadata` hints (e.g. detected
//! `payme.sk` URL or SBA IBAN for invoice staging into Example Bank).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharePacket {
    pub source_package: String,
    pub mime_type: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    /// Either inline Base64 bytes OR an already-staged relative path under `/storage/emulated/0`.
    #[serde(default)]
    pub payload_base64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentHint {
    PaymeUrlDetected(String),
    SBAIbanDetected(String),
    PdfInvoiceCandidate,
    SharedImage,
    SharedText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedShareItem {
    pub id: String,
    pub source_package: String,
    pub mime_type: String,
    pub staged_path: PathBuf,
    pub metadata_path: PathBuf,
    pub sha256: String,
    pub size_bytes: usize,
    pub hints: Vec<AgentHint>,
}

pub struct ShareInbox {
    inbox_dir: PathBuf,
    max_file_bytes: usize,
}

impl ShareInbox {
    pub fn new(inbox_dir: impl Into<PathBuf>, max_file_bytes: usize) -> Self {
        Self {
            inbox_dir: inbox_dir.into(),
            max_file_bytes,
        }
    }

    pub fn ingest(&self, packet: &SharePacket) -> Result<StagedShareItem, String> {
        fs::create_dir_all(&self.inbox_dir)
            .map_err(|e| format!("create inbox {}: {e}", self.inbox_dir.display()))?;

        let raw_bytes: Vec<u8> = if let Some(b64) = &packet.payload_base64 {
            BASE64
                .decode(b64.trim())
                .map_err(|e| format!("decode payload_base64: {e}"))?
        } else if let Some(txt) = &packet.text {
            txt.as_bytes().to_vec()
        } else {
            return Err("SharePacket must contain either payload_base64 or text".into());
        };

        if raw_bytes.len() > self.max_file_bytes {
            return Err(format!(
                "shared item exceeds max size ({} > {})",
                raw_bytes.len(),
                self.max_file_bytes
            ));
        }

        let mime = packet.mime_type.trim().to_ascii_lowercase();
        validate_share_magic(&mime, &raw_bytes)?;

        let sha = hex::encode(Sha256::digest(&raw_bytes));
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let default_ext = ext_for_mime(&mime);
        let safe_name = sanitize_filename(packet.filename.as_deref(), default_ext)?;
        let id = format!("{ts}-{}", &sha[..12]);
        let staged_path = self.inbox_dir.join(format!("{id}-{safe_name}"));
        let metadata_path = self.inbox_dir.join(format!("{id}-{safe_name}.omandy.json"));

        // Verify resolved destination stays strictly inside inbox_dir.
        if staged_path.parent() != Some(self.inbox_dir.as_path()) {
            return Err("path traversal blocked".into());
        }

        fs::write(&staged_path, &raw_bytes)
            .map_err(|e| format!("write {}: {e}", staged_path.display()))?;

        let hints = extract_agent_hints(&mime, packet.text.as_deref(), &raw_bytes);
        let item = StagedShareItem {
            id,
            source_package: packet.source_package.clone(),
            mime_type: mime,
            staged_path,
            metadata_path: metadata_path.clone(),
            sha256: sha,
            size_bytes: raw_bytes.len(),
            hints,
        };
        let meta_json = serde_json::to_string_pretty(&item)
            .map_err(|e| format!("serialize share metadata: {e}"))?;
        fs::write(&metadata_path, format!("{meta_json}\n"))
            .map_err(|e| format!("write metadata: {e}"))?;
        Ok(item)
    }

    pub fn inbox_dir(&self) -> &Path {
        &self.inbox_dir
    }
}

fn validate_share_magic(mime: &str, bytes: &[u8]) -> Result<(), String> {
    match mime {
        "application/pdf" => {
            if bytes.len() < 5 || &bytes[..5] != b"%PDF-" {
                return Err("application/pdf payload missing %PDF- header".into());
            }
        }
        "image/png" => {
            if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
                return Err("image/png payload missing PNG signature".into());
            }
        }
        "image/jpeg" | "image/jpg" => {
            if bytes.len() < 3 || bytes[0] != 0xFF || bytes[1] != 0xD8 || bytes[2] != 0xFF {
                return Err("image/jpeg payload missing JPEG SOI signature".into());
            }
        }
        m if m.starts_with("text/") => {
            if std::str::from_utf8(bytes).is_err() {
                return Err("text/* payload is not valid UTF-8".into());
            }
        }
        other => {
            return Err(format!("unsupported shared MIME type '{other}'"));
        }
    }
    Ok(())
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        _ => "txt",
    }
}

pub fn sanitize_filename(raw: Option<&str>, fallback_ext: &str) -> Result<String, String> {
    let Some(name) = raw else {
        return Ok(format!("shared.{fallback_ext}"));
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(format!("shared.{fallback_ext}"));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") || trimmed.contains('\0') {
        return Err(format!("unsafe shared filename rejected: '{trimmed}'"));
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if clean.starts_with('.') || clean.is_empty() {
        return Err(format!("unsafe leading-dot filename rejected: '{trimmed}'"));
    }
    Ok(clean)
}

fn extract_agent_hints(mime: &str, text: Option<&str>, bytes: &[u8]) -> Vec<AgentHint> {
    let mut hints = Vec::new();
    if mime == "application/pdf" {
        hints.push(AgentHint::PdfInvoiceCandidate);
    } else if mime.starts_with("image/") {
        hints.push(AgentHint::SharedImage);
    } else if mime.starts_with("text/") {
        hints.push(AgentHint::SharedText);
    }

    let search_text = text
        .map(ToString::to_string)
        .or_else(|| std::str::from_utf8(bytes).ok().map(ToString::to_string))
        .unwrap_or_default();

    for token in search_text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | ',' | ')'));
        if cleaned.to_ascii_lowercase().starts_with("https://payme.sk/")
            || cleaned.to_ascii_lowercase().starts_with("https://www.payme.sk/")
        {
            hints.push(AgentHint::PaymeUrlDetected(cleaned.to_string()));
        }
    }

    // Detect SBA IBAN (SK + 22 digits, optionally space-grouped).
    let compact: String = search_text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() >= 24 {
        for i in 0..=(chars.len() - 24) {
            if chars[i] == 'S'
                && chars[i + 1] == 'K'
                && chars[i + 2..i + 24].iter().all(|c| c.is_ascii_digit())
            {
                let iban: String = chars[i..i + 24].iter().collect();
                hints.push(AgentHint::SBAIbanDetected(iban));
                break;
            }
        }
    }
    hints
}
