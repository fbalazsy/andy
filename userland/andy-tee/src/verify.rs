//! Local ECDSA P-256 (secp256r1 / SHA256withECDSA ASN.1 DER) verification of
//! hardware TEE BiometricPrompt approvals with replay and expiry protection.

use crate::protocol::{sha256_hex, signing_transcript, ApprovalChallenge, SignedApproval};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use std::collections::HashSet;
use std::fmt;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    Expired {
        challenge_id: String,
        expires_at: i64,
        now: i64,
    },
    ReplayDetected(String),
    ChallengeIdMismatch {
        expected: String,
        actual: String,
    },
    ToolMismatch {
        expected: String,
        actual: String,
    },
    PayloadHashMismatch {
        expected: String,
        actual: String,
    },
    MalformedSignature(String),
    InvalidSignature,
    Denied(String),
    Timeout(String),
    Transport(String),
    InvalidPublicKey(String),
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired {
                challenge_id,
                expires_at,
                now,
            } => write!(
                f,
                "challenge {challenge_id} expired (expires_at={expires_at}, now={now})"
            ),
            Self::ReplayDetected(id) => write!(f, "replay detected for challenge {id}"),
            Self::ChallengeIdMismatch { expected, actual } => {
                write!(f, "challenge id mismatch: expected {expected}, got {actual}")
            }
            Self::ToolMismatch { expected, actual } => {
                write!(f, "tool mismatch: expected {expected}, got {actual}")
            }
            Self::PayloadHashMismatch { expected, actual } => {
                write!(
                    f,
                    "payload hash mismatch: expected {expected}, got {actual}"
                )
            }
            Self::MalformedSignature(msg) => write!(f, "malformed signature: {msg}"),
            Self::InvalidSignature => write!(f, "ECDSA P-256 signature verification failed"),
            Self::Denied(msg) => write!(f, "biometric approval denied: {msg}"),
            Self::Timeout(msg) => write!(f, "biometric approval timed out: {msg}"),
            Self::Transport(msg) => write!(f, "MCP transport error: {msg}"),
            Self::InvalidPublicKey(msg) => write!(f, "invalid TEE public key: {msg}"),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// Verifies TEE-signed `SignedApproval` responses against a pinned P-256 public key.
pub struct TeeApprovalVerifier {
    verifying_key: VerifyingKey,
    consumed: Mutex<HashSet<String>>,
}

impl TeeApprovalVerifier {
    pub fn new(verifying_key: VerifyingKey) -> Self {
        Self {
            verifying_key,
            consumed: Mutex::new(HashSet::new()),
        }
    }

    /// Loads a SubjectPublicKeyInfo (SPKI) PEM or raw Base64 SPKI DER P-256 public key.
    pub fn from_spki_pem_or_b64(input: &str) -> Result<Self, ApprovalError> {
        let trimmed = input.trim();
        let vk = if trimmed.starts_with("-----BEGIN") {
            VerifyingKey::from_public_key_pem(trimmed)
                .map_err(|e| ApprovalError::InvalidPublicKey(e.to_string()))?
        } else {
            let der = BASE64
                .decode(trimmed)
                .map_err(|e| ApprovalError::InvalidPublicKey(format!("base64 decode: {e}")))?;
            VerifyingKey::from_public_key_der(&der)
                .map_err(|e| ApprovalError::InvalidPublicKey(format!("SPKI DER decode: {e}")))?
        };
        Ok(Self::new(vk))
    }

    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.verifying_key
    }

    /// Exports the pinned public key as standard Base64-encoded SPKI DER.
    pub fn public_key_spki_b64(&self) -> Result<String, ApprovalError> {
        let doc = self
            .verifying_key
            .to_public_key_der()
            .map_err(|e| ApprovalError::InvalidPublicKey(e.to_string()))?;
        Ok(BASE64.encode(doc.as_bytes()))
    }

    /// Verifies and single-use consumes a `SignedApproval` using wall-clock UTC time.
    pub fn verify_and_consume(
        &self,
        challenge: &ApprovalChallenge,
        approval: &SignedApproval,
        expected_tool: &str,
        expected_canonical_payload: &str,
    ) -> Result<(), ApprovalError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.verify_and_consume_at(
            challenge,
            approval,
            expected_tool,
            expected_canonical_payload,
            now,
        )
    }

    /// Deterministic verification at a caller-supplied epoch timestamp (for unit tests).
    pub fn verify_and_consume_at(
        &self,
        challenge: &ApprovalChallenge,
        approval: &SignedApproval,
        expected_tool: &str,
        expected_canonical_payload: &str,
        now_epoch_sec: i64,
    ) -> Result<(), ApprovalError> {
        if approval.challenge_id != challenge.challenge_id {
            return Err(ApprovalError::ChallengeIdMismatch {
                expected: challenge.challenge_id.clone(),
                actual: approval.challenge_id.clone(),
            });
        }
        if now_epoch_sec > challenge.expires_at_epoch_sec {
            return Err(ApprovalError::Expired {
                challenge_id: challenge.challenge_id.clone(),
                expires_at: challenge.expires_at_epoch_sec,
                now: now_epoch_sec,
            });
        }
        if challenge.tool != expected_tool {
            return Err(ApprovalError::ToolMismatch {
                expected: expected_tool.to_string(),
                actual: challenge.tool.clone(),
            });
        }
        let expected_hash = sha256_hex(expected_canonical_payload);
        if challenge.payload_sha256 != expected_hash {
            return Err(ApprovalError::PayloadHashMismatch {
                expected: expected_hash,
                actual: challenge.payload_sha256.clone(),
            });
        }

        let mut consumed = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        if consumed.contains(&challenge.challenge_id) {
            return Err(ApprovalError::ReplayDetected(challenge.challenge_id.clone()));
        }

        let sig_bytes = BASE64
            .decode(approval.signature_base64.trim())
            .map_err(|e| ApprovalError::MalformedSignature(format!("base64 decode: {e}")))?;
        let der_sig = DerSignature::from_bytes(&sig_bytes)
            .map_err(|e| ApprovalError::MalformedSignature(format!("ASN.1 DER decode: {e}")))?;

        let transcript = signing_transcript(challenge);
        self.verifying_key
            .verify(&transcript, &der_sig)
            .map_err(|_| ApprovalError::InvalidSignature)?;

        consumed.insert(challenge.challenge_id.clone());
        Ok(())
    }
}

/// Helper for test harnesses / mock TEE signers: signs a challenge with an ephemeral P-256 key.
pub fn sign_challenge_der(signing_key: &SigningKey, ch: &ApprovalChallenge) -> SignedApproval {
    let transcript = signing_transcript(ch);
    let sig: DerSignature = signing_key.sign(&transcript);
    SignedApproval {
        challenge_id: ch.challenge_id.clone(),
        signature_base64: BASE64.encode(sig.as_bytes()),
    }
}
