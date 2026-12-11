//! Hardware TEE BiometricPrompt ECDSA P-256 authentication for Linux `sudo`/PAM,
//! `polkit`, and `ssh-agent` on `omandy` (`refphone`).
//!
//! Zero `su`, zero password caching: every privileged Linux elevation or SSH key
//! signature requests a single-use `OmandyAndyBridge` Tier-2 challenge over
//! `/run/omandy/mcp.sock`, awaits physical optical UDFPS confirmation via Android
//! `BiometricPrompt` + TEE KeyMint, and verifies the ASN.1 DER `SHA256withECDSA`
//! P-256 signature locally against the pinned device TEE public key.

pub mod mcp_client;
pub mod pam_polkit;
pub mod protocol;
pub mod ssh_agent;
pub mod verify;

pub use mcp_client::{ApprovalOutcome, McpApprovalClient};
pub use pam_polkit::{AuthRequest, AuthService, PamPolkitAuthenticator};
pub use protocol::{
    canonical_arguments, sha256_hex, signing_transcript, ApprovalChallenge, SignedApproval,
};
pub use ssh_agent::{SshAgentProxy, SshAgentProxyConfig};
pub use verify::{ApprovalError, TeeApprovalVerifier};
