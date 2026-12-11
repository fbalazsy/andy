//! Wire protocol matching `OmandyAndyBridge` `HardwareApprovalGate` (`PolicyEngine.kt`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Single-use hardware approval challenge issued by `OmandyAndyBridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalChallenge {
    pub challenge_id: String,
    pub tool: String,
    pub payload_sha256: String,
    pub human_summary: String,
    pub expires_at_epoch_sec: i64,
}

/// Hardware TEE ECDSA P-256 signature over `signing_transcript(&challenge)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedApproval {
    pub challenge_id: String,
    pub signature_base64: String,
}

/// Computes lowercase hex SHA-256 of UTF-8 input.
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}

/// Computes lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Canonicalizes a JSON object identically to `CapabilityBroker.canonicalArguments`:
/// drops `_approval`, sorts top-level keys lexicographically, and serializes compactly.
pub fn canonical_arguments(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string());
    };
    let mut keys: Vec<&String> = obj.keys().filter(|k| k.as_str() != "_approval").collect();
    keys.sort();
    let mut ordered = Map::new();
    for k in keys {
        if let Some(v) = obj.get(k) {
            ordered.insert(k.clone(), v.clone());
        }
    }
    serde_json::to_string(&Value::Object(ordered)).unwrap_or_else(|_| "{}".to_string())
}

/// Exact signing transcript matching `HardwareApprovalGate.signingTranscript` in Kotlin:
/// `"omandy-tier2|<challengeId>|<tool>|<payloadSha256>|<expiresAtEpochSec>"`.
pub fn signing_transcript(ch: &ApprovalChallenge) -> Vec<u8> {
    format!(
        "omandy-tier2|{}|{}|{}|{}",
        ch.challenge_id, ch.tool, ch.payload_sha256, ch.expires_at_epoch_sec
    )
    .into_bytes()
}
