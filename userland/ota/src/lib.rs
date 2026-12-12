//! Signed wireless A/B OTA (`andy ota`) for reference ARM64 phone.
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

/// Shared CLI entrypoint for standalone `andy-ota` and the unified `andy ota` / `andy-ota` applet.
pub fn run_cli(args: &[String]) -> std::process::ExitCode {
    use crate::manifest::{verify_payload_file, SignedOtaBundle};
    use std::fs;
    use std::path::Path;
    use std::process::ExitCode;

    match args.first().map(String::as_str) {
        Some("headers") => {
            let Some(path) = args.get(1) else {
                eprintln!("Usage: andy-ota headers <SIGNED_BUNDLE.json>");
                return ExitCode::from(2);
            };
            let raw = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read {path}: {e}");
                    return ExitCode::from(1);
                }
            };
            let bundle: SignedOtaBundle = match serde_json::from_str(&raw) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("parse bundle: {e}");
                    return ExitCode::from(1);
                }
            };
            for h in bundle.manifest.update_engine_headers(true) {
                println!("{h}");
            }
            ExitCode::SUCCESS
        }
        Some("verify") => {
            let (Some(bundle_path), Some(payload_path)) = (args.get(1), args.get(2)) else {
                eprintln!("Usage: andy-ota verify <SIGNED_BUNDLE.json> <PAYLOAD.bin>");
                return ExitCode::from(2);
            };
            let raw = match fs::read_to_string(bundle_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read {bundle_path}: {e}");
                    return ExitCode::from(1);
                }
            };
            let bundle: SignedOtaBundle = match serde_json::from_str(&raw) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("parse bundle: {e}");
                    return ExitCode::from(1);
                }
            };
            match verify_payload_file(&bundle.manifest, Path::new(payload_path)) {
                Ok(()) => {
                    println!(
                        "verified {} (device={}, rollback={}, sha256={})",
                        bundle.manifest.build_id,
                        bundle.manifest.device,
                        bundle.manifest.rollback_index,
                        bundle.manifest.payload_sha256
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-ota verify failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some("-h" | "--help") => {
            eprintln!(
                "andy-ota {} — Signed wireless A/B OTA tool for ARM64 devices\nUsage:\n  andy-ota headers <BUNDLE.json>\n  andy-ota verify <BUNDLE.json> <PAYLOAD.bin>",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "andy-ota {} — Signed wireless A/B OTA tool for ARM64 devices\nUsage:\n  andy-ota headers <BUNDLE.json>\n  andy-ota verify <BUNDLE.json> <PAYLOAD.bin>",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::from(2)
        }
    }
}
