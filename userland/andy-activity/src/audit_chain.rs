//! Tamper-evident SHA-256 hash chain verifier matching `OmandyAndyBridge` `AuditLog` (`PolicyEngine.kt`).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub seq: i64,
    pub timestamp: String,
    pub caller: String,
    pub tool: String,
    pub tier: String,
    pub outcome: String,
    pub summary: String,
    pub prev_hash: String,
    pub entry_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainVerificationReport {
    pub valid: bool,
    pub checked_entries: usize,
    pub broken_at_seq: Option<i64>,
    pub reason: Option<String>,
}

/// Computes the exact `AuditLog` entry hash matching Kotlin `PolicyEngine.kt`:
/// `sha256("$seq|$timestamp|$caller|$tool|$tier|$outcome|$summary|$prevHash")`.
pub fn compute_entry_hash(entry: &AuditEntry) -> String {
    let material = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        entry.seq,
        entry.timestamp,
        entry.caller,
        entry.tool,
        entry.tier,
        entry.outcome,
        entry.summary,
        entry.prev_hash
    );
    hex::encode(Sha256::digest(material.as_bytes()))
}

/// Verifies a slice of ordered `AuditEntry` records (either full chain starting at seq 1 with
/// 64 zero genesis `prevHash`, or a contiguous tail slice where `entry[i].prevHash == entry[i-1].entryHash`).
pub fn verify_audit_chain(entries: &[AuditEntry]) -> ChainVerificationReport {
    let genesis = "0".repeat(64);
    let mut expected_prev: Option<String> = None;

    for e in entries {
        if e.seq == 1 && e.prev_hash != genesis {
            return ChainVerificationReport {
                valid: false,
                checked_entries: entries.len(),
                broken_at_seq: Some(e.seq),
                reason: Some("genesis entry prevHash is not 64 zeros".into()),
            };
        }
        if let Some(prev) = &expected_prev {
            if &e.prev_hash != prev {
                return ChainVerificationReport {
                    valid: false,
                    checked_entries: entries.len(),
                    broken_at_seq: Some(e.seq),
                    reason: Some(format!("broken prevHash link at seq {}", e.seq)),
                };
            }
        }
        let recomputed = compute_entry_hash(e);
        if recomputed != e.entry_hash {
            return ChainVerificationReport {
                valid: false,
                checked_entries: entries.len(),
                broken_at_seq: Some(e.seq),
                reason: Some(format!("entryHash tampered at seq {}", e.seq)),
            };
        }
        expected_prev = Some(e.entry_hash.clone());
    }

    ChainVerificationReport {
        valid: true,
        checked_entries: entries.len(),
        broken_at_seq: None,
        reason: None,
    }
}

/// Helper for tests: constructs a valid hash-chained `AuditEntry` appending to `prev_hash`.
pub fn make_chained_entry(
    seq: i64,
    timestamp: &str,
    caller: &str,
    tool: &str,
    tier: &str,
    outcome: &str,
    summary: &str,
    prev_hash: Option<&str>,
) -> AuditEntry {
    let prev = prev_hash
        .map(ToString::to_string)
        .unwrap_or_else(|| "0".repeat(64));
    let mut entry = AuditEntry {
        seq,
        timestamp: timestamp.into(),
        caller: caller.into(),
        tool: tool.into(),
        tier: tier.into(),
        outcome: outcome.into(),
        summary: summary.into(),
        prev_hash: prev,
        entry_hash: String::new(),
    };
    entry.entry_hash = compute_entry_hash(&entry);
    entry
}
