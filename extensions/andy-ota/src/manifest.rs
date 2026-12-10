//! Canonical A/B OTA manifest & Android `update_engine` `applyPayload` header builder.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionEntry {
    pub name: String,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtaManifest {
    pub schema_version: u32,
    pub device: String,
    pub build_id: String,
    pub rollback_index: u64,
    pub payload_size_bytes: u64,
    pub payload_sha256: String,
    pub partitions: Vec<PartitionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedOtaBundle {
    pub manifest: OtaManifest,
    pub algorithm: String,
    pub signature_base64: String,
    pub key_id: String,
}

impl OtaManifest {
    /// Produces canonical compact JSON bytes for signing and manifest hashing.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("OtaManifest serialization never fails")
    }

    pub fn manifest_sha256_hex(&self) -> String {
        hex::encode(Sha256::digest(self.canonical_bytes()))
    }

    /// Generates key=value header properties expected by Android `update_engine` `applyPayload()`.
    pub fn update_engine_headers(&self, switch_slot_on_reboot: bool) -> Vec<String> {
        let payload_hash_raw = hex::decode(&self.payload_sha256).unwrap_or_default();
        let meta_hash_raw = Sha256::digest(self.canonical_bytes());
        vec![
            format!("FILE_HASH={}", BASE64.encode(payload_hash_raw)),
            format!("FILE_SIZE={}", self.payload_size_bytes),
            format!("METADATA_HASH={}", BASE64.encode(meta_hash_raw)),
            format!("METADATA_SIZE={}", self.canonical_bytes().len()),
            format!(
                "SWITCH_SLOT_ON_REBOOT={}",
                if switch_slot_on_reboot { 1 } else { 0 }
            ),
            format!("OMANDY_DEVICE={}", self.device),
            format!("OMANDY_ROLLBACK_INDEX={}", self.rollback_index),
        ]
    }
}

/// Packs a sequence of `(partition_name, file_path)` inputs into a single contiguous
/// streaming payload file + matching `OtaManifest`.
pub fn build_payload_and_manifest(
    device: &str,
    build_id: &str,
    rollback_index: u64,
    inputs: &[(&str, &Path)],
    output_payload: &Path,
) -> io::Result<OtaManifest> {
    if inputs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least one partition payload is required",
        ));
    }
    let mut out = File::create(output_payload)?;
    let mut full_hasher = Sha256::new();
    let mut offset: u64 = 0;
    let mut partitions = Vec::with_capacity(inputs.len());
    let mut buf = [0u8; 65536];

    for (name, path) in inputs {
        let mut f = File::open(path)?;
        let mut part_hasher = Sha256::new();
        let mut part_size: u64 = 0;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            part_hasher.update(&buf[..n]);
            full_hasher.update(&buf[..n]);
            part_size += n as u64;
        }
        partitions.push(PartitionEntry {
            name: (*name).to_string(),
            offset_bytes: offset,
            size_bytes: part_size,
            sha256: hex::encode(part_hasher.finalize()),
        });
        offset += part_size;
    }
    out.flush()?;

    Ok(OtaManifest {
        schema_version: 1,
        device: device.to_string(),
        build_id: build_id.to_string(),
        rollback_index,
        payload_size_bytes: offset,
        payload_sha256: hex::encode(full_hasher.finalize()),
        partitions,
    })
}

/// Verifies a received payload file byte-for-byte against `manifest` (overall + per-partition SHA-256).
pub fn verify_payload_file(manifest: &OtaManifest, payload_path: &Path) -> Result<(), String> {
    let mut f = File::open(payload_path)
        .map_err(|e| format!("open payload {}: {e}", payload_path.display()))?;
    let actual_len = f.metadata().map_err(|e| e.to_string())?.len();
    if actual_len != manifest.payload_size_bytes {
        return Err(format!(
            "payload size mismatch: expected {}, got {actual_len}",
            manifest.payload_size_bytes
        ));
    }

    let mut full_hasher = Sha256::new();
    let mut cursor: u64 = 0;
    for p in &manifest.partitions {
        if p.offset_bytes != cursor {
            return Err(format!(
                "non-contiguous partition '{}' offset {} != {cursor}",
                p.name, p.offset_bytes
            ));
        }
        let mut part_hasher = Sha256::new();
        let mut remaining = p.size_bytes;
        let mut buf = [0u8; 65536];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            f.read_exact(&mut buf[..want])
                .map_err(|e| format!("read partition '{}': {e}", p.name))?;
            part_hasher.update(&buf[..want]);
            full_hasher.update(&buf[..want]);
            remaining -= want as u64;
        }
        let actual_part = hex::encode(part_hasher.finalize());
        if actual_part != p.sha256 {
            return Err(format!(
                "partition '{}' SHA-256 mismatch: expected {}, got {actual_part}",
                p.name, p.sha256
            ));
        }
        cursor += p.size_bytes;
    }

    let actual_full = hex::encode(full_hasher.finalize());
    if actual_full != manifest.payload_sha256 {
        return Err(format!(
            "payload SHA-256 mismatch: expected {}, got {actual_full}",
            manifest.payload_sha256
        ));
    }
    Ok(())
}
