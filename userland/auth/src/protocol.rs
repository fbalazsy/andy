//! Challenge format for `org.andy.Auth.Confirm`.
//!
//! The session side generates every challenge, so freshness and binding to the
//! authorised request do not depend on the peer. The framework signs the UTF-8
//! bytes of the encoded challenge with the device key (SHA256withECDSA).

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const CHALLENGE_VERSION: &str = "andy-auth/1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// 32 random bytes, hex encoded.
    pub nonce: String,
    pub service: String,
    /// SHA-256 of the canonical request arguments, hex encoded.
    pub payload_sha256: String,
    pub expires_at_epoch_sec: i64,
}

impl Challenge {
    pub fn new(service: &str, canonical_payload: &str, now_epoch_sec: i64, ttl_sec: i64) -> Self {
        Self {
            nonce: hex::encode(rand::random::<[u8; 32]>()),
            service: service.to_string(),
            payload_sha256: sha256_hex(canonical_payload),
            expires_at_epoch_sec: now_epoch_sec + ttl_sec,
        }
    }

    /// `andy-auth/1|<nonce>|<service>|<payload sha256>|<expiry>`
    pub fn encode(&self) -> String {
        format!(
            "{CHALLENGE_VERSION}|{}|{}|{}|{}",
            self.nonce, self.service, self.payload_sha256, self.expires_at_epoch_sec
        )
    }

    /// Parses an encoded `andy-auth/1|<nonce>|<service>|<payload sha256>|<expiry>` string.
    pub fn decode(encoded: &str) -> Result<Self, String> {
        let mut parts = encoded.trim().split('|');
        let (Some(ver), Some(nonce), Some(service), Some(payload_sha256), Some(exp_s)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err("invalid challenge format (expected 5 '|'-separated fields)".into());
        };
        if parts.next().is_some() {
            return Err("invalid challenge format (trailing fields)".into());
        }
        if ver != CHALLENGE_VERSION {
            return Err(format!("unsupported challenge version '{ver}'"));
        }
        let expires_at_epoch_sec = exp_s
            .parse::<i64>()
            .map_err(|e| format!("invalid challenge expiry '{exp_s}': {e}"))?;
        Ok(Self {
            nonce: nonce.to_string(),
            service: service.to_string(),
            payload_sha256: payload_sha256.to_string(),
            expires_at_epoch_sec,
        })
    }
}

/// Lower-case hex SHA-256 of UTF-8 input.
pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// Compact JSON with top-level keys sorted lexicographically.
pub fn canonical_arguments(args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return args.to_string();
    };
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    let ordered: Map<String, Value> = keys.into_iter().map(|k| (k.clone(), obj[k].clone())).collect();
    Value::Object(ordered).to_string()
}
