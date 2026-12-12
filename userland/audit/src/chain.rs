//! SHA-256 hash chain over audit entries.
//!
//! `hash = hex(SHA-256("<seq>|<timestampUsec>|<caller>|<method>|<result>|<previous hash>"))`,
//! where the previous hash of the first entry (seq 1) is 64 zeros.

use andy_varlink::system::AuditEntry;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub valid: bool,
    pub checked: usize,
    /// True when the slice starts at seq 1, so the first link is verified too.
    pub anchored: bool,
    pub broken_at_seq: Option<i64>,
    pub reason: Option<String>,
}

pub fn entry_hash(e: &AuditEntry, prev: &str) -> String {
    let material = format!("{}|{}|{}|{}|{}|{}", e.seq, e.timestamp_usec, e.caller, e.method, e.result, prev);
    hex::encode(Sha256::digest(material.as_bytes()))
}

/// Verifies a contiguous slice ordered by ascending `seq`. Without the entry
/// preceding the slice, the first entry of an unanchored slice is only used
/// as the link for its successor.
pub fn verify(entries: &[AuditEntry]) -> Report {
    let broken = |seq: i64, reason: String| Report {
        valid: false,
        checked: entries.len(),
        anchored: entries.first().is_some_and(|e| e.seq == 1),
        broken_at_seq: Some(seq),
        reason: Some(reason),
    };
    let mut prev: Option<(&str, i64)> = None;
    for e in entries {
        let link = match prev {
            Some((hash, seq)) => {
                if e.seq != seq + 1 {
                    return broken(e.seq, format!("sequence gap after {seq}"));
                }
                Some(hash)
            }
            None if e.seq == 1 => Some(GENESIS),
            None => None,
        };
        if let Some(link) = link {
            if entry_hash(e, link) != e.hash {
                return broken(e.seq, format!("hash mismatch at seq {}", e.seq));
            }
        }
        prev = Some((e.hash.as_str(), e.seq));
    }
    Report {
        valid: true,
        checked: entries.len(),
        anchored: entries.first().is_some_and(|e| e.seq == 1),
        broken_at_seq: None,
        reason: None,
    }
}
