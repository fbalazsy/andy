//! A/B slot state machine with mandatory Tier-2 hardware biometric approval and
//! post-boot health verification / automatic rollback on failed boot.

use crate::manifest::OtaManifest;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AbSlot {
    A,
    B,
}

impl AbSlot {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::A => "_a",
            Self::B => "_b",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tier2OtaApproval {
    pub challenge_id: String,
    pub manifest_sha256: String,
    pub target_slot: AbSlot,
    pub expires_at_epoch_sec: i64,
    pub signature_base64: String,
}

impl Tier2OtaApproval {
    pub fn transcript(
        challenge_id: &str,
        manifest_sha256: &str,
        target_slot: AbSlot,
        expires_at_epoch_sec: i64,
    ) -> Vec<u8> {
        format!(
            "andy-tier2|{}|org.andy.System.ApplyOta|{}|{}|{}",
            challenge_id,
            manifest_sha256,
            target_slot.suffix(),
            expires_at_epoch_sec
        )
        .into_bytes()
    }

    pub fn sign_for_test(
        tee_key: &SigningKey,
        challenge_id: &str,
        manifest: &OtaManifest,
        target_slot: AbSlot,
        expires_at_epoch_sec: i64,
    ) -> Self {
        let mhash = manifest.manifest_sha256_hex();
        let msg = Self::transcript(challenge_id, &mhash, target_slot, expires_at_epoch_sec);
        let sig: DerSignature = tee_key.sign(&msg);
        Self {
            challenge_id: challenge_id.into(),
            manifest_sha256: mhash,
            target_slot,
            expires_at_epoch_sec,
            signature_base64: BASE64.encode(sig.as_bytes()),
        }
    }

    pub fn verify(
        &self,
        tee_pubkey: &VerifyingKey,
        manifest: &OtaManifest,
        expected_slot: AbSlot,
        now_epoch_sec: i64,
    ) -> Result<(), String> {
        if now_epoch_sec > self.expires_at_epoch_sec {
            return Err("Tier-2 OTA biometric approval expired".into());
        }
        let expected_hash = manifest.manifest_sha256_hex();
        if self.manifest_sha256 != expected_hash {
            return Err("Tier-2 approval manifest SHA-256 mismatch".into());
        }
        if self.target_slot != expected_slot {
            return Err("Tier-2 approval target slot mismatch".into());
        }
        let sig_bytes = BASE64
            .decode(self.signature_base64.trim())
            .map_err(|e| format!("decode approval sig: {e}"))?;
        let der = DerSignature::from_bytes(&sig_bytes)
            .map_err(|e| format!("parse DER sig: {e}"))?;
        let msg = Self::transcript(
            &self.challenge_id,
            &self.manifest_sha256,
            self.target_slot,
            self.expires_at_epoch_sec,
        );
        tee_pubkey
            .verify(&msg, &der)
            .map_err(|_| "Tier-2 biometric ECDSA signature verification failed".to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostBootHealthCheck {
    pub surface_host_ready: bool,
    pub telephony_ims_registered: bool,
    pub tatra_rasp_clean: bool,
    pub avb_verified: bool,
}

impl PostBootHealthCheck {
    pub fn all_healthy(self) -> bool {
        self.surface_host_ready
            && self.telephony_ims_registered
            && self.tatra_rasp_clean
            && self.avb_verified
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbSlotController {
    pub active_slot: AbSlot,
    pub current_rollback_index: u64,
    pub pending_slot: Option<AbSlot>,
    pub pending_rollback_index: Option<u64>,
    pub boot_verified: bool,
    pub remaining_boot_tries: u8,
}

impl AbSlotController {
    pub fn new(active_slot: AbSlot, current_rollback_index: u64) -> Self {
        Self {
            active_slot,
            current_rollback_index,
            pending_slot: None,
            pending_rollback_index: None,
            boot_verified: true,
            remaining_boot_tries: 3,
        }
    }

    pub fn inactive_slot(&self) -> AbSlot {
        self.active_slot.other()
    }

    /// Stages a verified OTA onto the inactive slot ONLY after verifying Tier-2 biometric approval.
    pub fn stage_verified_ota(
        &mut self,
        manifest: &OtaManifest,
        approval: Option<&Tier2OtaApproval>,
        tee_pubkey: &VerifyingKey,
        now_epoch_sec: i64,
    ) -> Result<AbSlot, String> {
        let Some(ap) = approval else {
            return Err("Tier-2 hardware BiometricPrompt approval is mandatory before OTA apply".into());
        };
        if manifest.rollback_index < self.current_rollback_index {
            return Err("OTA rollback downgrade blocked by slot controller".into());
        }
        let target = self.inactive_slot();
        ap.verify(tee_pubkey, manifest, target, now_epoch_sec)?;
        self.pending_slot = Some(target);
        self.pending_rollback_index = Some(manifest.rollback_index);
        self.remaining_boot_tries = 3;
        Ok(target)
    }

    /// Simulates reboot into the newly staged inactive slot (unverified until health check passes).
    pub fn reboot_into_pending(&mut self) -> Result<AbSlot, String> {
        let target = self
            .pending_slot
            .ok_or_else(|| "no pending OTA slot staged".to_string())?;
        self.active_slot = target;
        self.boot_verified = false;
        Ok(target)
    }

    /// Evaluates post-boot health: commits slot on full pass, or triggers A/B rollback if
    /// tries are exhausted or health fails.
    pub fn report_boot_health(&mut self, health: PostBootHealthCheck) -> AbSlot {
        if self.boot_verified {
            return self.active_slot;
        }
        if health.all_healthy() {
            self.boot_verified = true;
            if let Some(ri) = self.pending_rollback_index.take() {
                self.current_rollback_index = ri;
            }
            self.pending_slot = None;
            self.remaining_boot_tries = 3;
            return self.active_slot;
        }

        self.remaining_boot_tries = self.remaining_boot_tries.saturating_sub(1);
        if self.remaining_boot_tries == 0 {
            // Automatic A/B fallback to last known-good slot!
            self.active_slot = self.active_slot.other();
            self.pending_slot = None;
            self.pending_rollback_index = None;
            self.boot_verified = true;
        }
        self.active_slot
    }
}
