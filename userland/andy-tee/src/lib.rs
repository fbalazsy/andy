//! Biometric confirmation for `sudo` (PAM), polkit and `ssh-agent` signatures.
//!
//! Every privileged elevation or SSH signature generates a fresh challenge
//! bound to the request, asks the user to confirm it with
//! `org.andy.Auth.Confirm` (Android BiometricPrompt with a hardware-backed
//! key) and verifies the returned P-256 signature locally against the pinned
//! device key.

pub mod client;
pub mod pam_polkit;
pub mod protocol;
pub mod ssh_agent;
pub mod verify;

pub use client::{AuthClient, Confirmation};
pub use pam_polkit::{AuthRequest, AuthService, PamPolkitAuthenticator};
pub use protocol::{canonical_arguments, sha256_hex, Challenge};
pub use ssh_agent::{SshAgentProxy, SshAgentProxyConfig};
pub use verify::{ApprovalError, TeeApprovalVerifier};
