//! Local verification of `org.andy.Auth.Confirm` signatures against the pinned
//! device key (P-256, SHA256withECDSA, ASN.1 DER), with expiry and replay checks.

use crate::client::Confirmation;
use crate::protocol::Challenge;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{DerSignature, VerifyingKey};
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use std::collections::HashSet;
use std::fmt;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    Expired { expires_at: i64, now: i64 },
    ReplayDetected(String),
    KeyMismatch,
    MalformedSignature(String),
    InvalidSignature,
    Denied(String),
    Unavailable,
    Timeout(String),
    Transport(String),
    InvalidPublicKey(String),
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired { expires_at, now } => write!(f, "confirmation expired (expires_at={expires_at}, now={now})"),
            Self::ReplayDetected(nonce) => write!(f, "challenge {nonce} already used"),
            Self::KeyMismatch => f.write_str("signing key differs from the pinned device key"),
            Self::MalformedSignature(msg) => write!(f, "malformed signature: {msg}"),
            Self::InvalidSignature => f.write_str("signature verification failed"),
            Self::Denied(msg) => write!(f, "confirmation denied: {msg}"),
            Self::Unavailable => f.write_str("no strong biometric enrolled"),
            Self::Timeout(msg) => write!(f, "confirmation timed out: {msg}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
            Self::InvalidPublicKey(msg) => write!(f, "invalid public key: {msg}"),
        }
    }
}

impl std::error::Error for ApprovalError {}

pub struct TeeApprovalVerifier {
    verifying_key: VerifyingKey,
    spki_b64: String,
    consumed: Mutex<HashSet<String>>,
}

impl TeeApprovalVerifier {
    pub fn new(verifying_key: VerifyingKey) -> Result<Self, ApprovalError> {
        let der = verifying_key
            .to_public_key_der()
            .map_err(|e| ApprovalError::InvalidPublicKey(e.to_string()))?;
        Ok(Self { verifying_key, spki_b64: BASE64.encode(der.as_bytes()), consumed: Mutex::new(HashSet::new()) })
    }

    pub fn spki_b64(&self) -> &str {
        &self.spki_b64
    }

    /// Loads a SubjectPublicKeyInfo P-256 key, PEM or Base64 DER.
    pub fn from_spki_pem_or_b64(input: &str) -> Result<Self, ApprovalError> {
        let trimmed = input.trim();
        let vk = if trimmed.starts_with("-----BEGIN") {
            VerifyingKey::from_public_key_pem(trimmed).map_err(|e| ApprovalError::InvalidPublicKey(e.to_string()))?
        } else {
            let der = BASE64
                .decode(trimmed)
                .map_err(|e| ApprovalError::InvalidPublicKey(format!("base64: {e}")))?;
            VerifyingKey::from_public_key_der(&der).map_err(|e| ApprovalError::InvalidPublicKey(format!("SPKI DER: {e}")))?
        };
        Self::new(vk)
    }

    /// Checks expiry, single use, signing key and signature, then marks the
    /// challenge consumed.
    pub fn verify_and_consume(
        &self,
        challenge: &Challenge,
        confirmation: &Confirmation,
        now_epoch_sec: i64,
    ) -> Result<(), ApprovalError> {
        if now_epoch_sec > challenge.expires_at_epoch_sec {
            return Err(ApprovalError::Expired { expires_at: challenge.expires_at_epoch_sec, now: now_epoch_sec });
        }
        if confirmation.public_key.trim() != self.spki_b64 {
            return Err(ApprovalError::KeyMismatch);
        }
        let mut consumed = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        if consumed.contains(&challenge.nonce) {
            return Err(ApprovalError::ReplayDetected(challenge.nonce.clone()));
        }
        let sig = BASE64
            .decode(confirmation.signature.trim())
            .map_err(|e| ApprovalError::MalformedSignature(format!("base64: {e}")))?;
        let sig = DerSignature::from_bytes(&sig).map_err(|e| ApprovalError::MalformedSignature(format!("DER: {e}")))?;
        self.verifying_key
            .verify(challenge.encode().as_bytes(), &sig)
            .map_err(|_| ApprovalError::InvalidSignature)?;
        consumed.insert(challenge.nonce.clone());
        Ok(())
    }
}
