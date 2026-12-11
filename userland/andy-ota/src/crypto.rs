//! Ed25519 and ECDSA P-256 signing & verification for `omandy` OTA manifests.
//! Never references production `keys/` implicitly; callers pass explicit ephemeral/configured keys.

use crate::manifest::{OtaManifest, SignedOtaBundle};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_compact::{KeyPair as EdKeyPair, PublicKey as EdPublicKey, Signature as EdSignature};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, SigningKey as P256SigningKey, VerifyingKey as P256VerifyingKey};
use rand::rngs::OsRng;

pub const ALG_ED25519: &str = "ed25519";
pub const ALG_ECDSA_P256: &str = "ecdsa-p256-sha256";

pub enum OtaSigningKey {
    Ed25519(EdKeyPair),
    EcdsaP256(P256SigningKey),
}

pub enum OtaVerifyingKey {
    Ed25519(EdPublicKey),
    EcdsaP256(P256VerifyingKey),
}

impl OtaSigningKey {
    pub fn generate_ephemeral_ed25519() -> Self {
        Self::Ed25519(EdKeyPair::generate())
    }

    pub fn generate_ephemeral_p256() -> Self {
        Self::EcdsaP256(P256SigningKey::random(&mut OsRng))
    }

    pub fn verifying_key(&self) -> OtaVerifyingKey {
        match self {
            Self::Ed25519(kp) => OtaVerifyingKey::Ed25519(kp.pk),
            Self::EcdsaP256(sk) => OtaVerifyingKey::EcdsaP256(*sk.verifying_key()),
        }
    }

    pub fn sign_manifest(&self, manifest: OtaManifest, key_id: &str) -> SignedOtaBundle {
        let msg = signing_payload(&manifest);
        match self {
            Self::Ed25519(kp) => {
                let sig = kp.sk.sign(&msg, None);
                SignedOtaBundle {
                    manifest,
                    algorithm: ALG_ED25519.into(),
                    signature_base64: BASE64.encode(sig.as_ref()),
                    key_id: key_id.into(),
                }
            }
            Self::EcdsaP256(sk) => {
                let sig: DerSignature = sk.sign(&msg);
                SignedOtaBundle {
                    manifest,
                    algorithm: ALG_ECDSA_P256.into(),
                    signature_base64: BASE64.encode(sig.as_bytes()),
                    key_id: key_id.into(),
                }
            }
        }
    }
}

impl OtaVerifyingKey {
    pub fn verify_bundle(
        &self,
        bundle: &SignedOtaBundle,
        expected_device: &str,
        min_rollback_index: u64,
    ) -> Result<(), String> {
        if bundle.manifest.device != expected_device {
            return Err(format!(
                "device mismatch: expected '{expected_device}', got '{}'",
                bundle.manifest.device
            ));
        }
        if bundle.manifest.rollback_index < min_rollback_index {
            return Err(format!(
                "rollback downgrade rejected: manifest index {} < device floor {}",
                bundle.manifest.rollback_index, min_rollback_index
            ));
        }
        let sig_bytes = BASE64
            .decode(bundle.signature_base64.trim())
            .map_err(|e| format!("decode signature base64: {e}"))?;
        let msg = signing_payload(&bundle.manifest);

        match (self, bundle.algorithm.as_str()) {
            (Self::Ed25519(pk), ALG_ED25519) => {
                let sig = EdSignature::from_slice(&sig_bytes)
                    .map_err(|e| format!("invalid Ed25519 signature length: {e}"))?;
                pk.verify(&msg, &sig)
                    .map_err(|_| "Ed25519 OTA manifest signature verification failed".to_string())
            }
            (Self::EcdsaP256(vk), ALG_ECDSA_P256) => {
                let sig = DerSignature::from_bytes(&sig_bytes)
                    .map_err(|e| format!("invalid ECDSA P-256 DER signature: {e}"))?;
                vk.verify(&msg, &sig)
                    .map_err(|_| "ECDSA P-256 OTA manifest signature verification failed".to_string())
            }
            (_, alg) => Err(format!("key type does not match manifest algorithm '{alg}'")),
        }
    }
}

fn signing_payload(manifest: &OtaManifest) -> Vec<u8> {
    let mut out = b"omandy-ota-v1\n".to_vec();
    out.extend_from_slice(&manifest.canonical_bytes());
    out
}
