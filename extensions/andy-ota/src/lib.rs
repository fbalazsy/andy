//! Signed wireless A/B OTA (`omandy ota push`) for reference ARM64 phone.
//!
//! Security guarantees:
//! - Production `keys/` are NEVER read by library defaults or tests (ephemeral test keys only).
//! - Manifests carry monotonic `rollback_index` (anti-downgrade), exact partition SHA-256 digests,
//!   and cryptographic signatures (Ed25519 or ECDSA P-256).
//! - Applying an OTA to the inactive A/B slot requires a verified Tier-2 hardware biometric
//!   ECDSA P-256 approval bound to the manifest SHA-256.
//! - Post-reboot boot health check gates `mark_boot_successful`; unverified boots roll back.

pub mod ab_slot;
pub mod crypto;
pub mod delta;
pub mod manifest;
pub mod transport;
