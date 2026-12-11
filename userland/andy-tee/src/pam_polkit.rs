//! PAM (`sudo`) and `polkit` hardware TEE biometric authenticator.

use crate::mcp_client::McpApprovalClient;
use crate::protocol::canonical_arguments;
use crate::verify::{ApprovalError, TeeApprovalVerifier};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthService {
    Sudo,
    Polkit,
    SshSign,
}

impl AuthService {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Sudo => "linux.sudo.authorize",
            Self::Polkit => "linux.polkit.authorize",
            Self::SshSign => "linux.ssh.sign",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Polkit => "polkit",
            Self::SshSign => "ssh-agent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRequest {
    pub service: AuthService,
    pub user: String,
    pub action: String,
    pub command: String,
    pub pid: u32,
    pub tty: String,
    pub nonce: String,
}

impl AuthRequest {
    pub fn to_arguments_json(&self) -> serde_json::Value {
        json!({
            "service": self.service.label(),
            "user": self.user,
            "action": self.action,
            "command": self.command,
            "pid": self.pid,
            "tty": self.tty,
            "nonce": self.nonce,
        })
    }

    pub fn human_summary(&self) -> String {
        match self.service {
            AuthService::Sudo => format!(
                "Authorize sudo for {} ({}): {}",
                self.user, self.tty, self.command
            ),
            AuthService::Polkit => format!(
                "Authorize polkit '{}' for {} (pid {}): {}",
                self.action, self.user, self.pid, self.command
            ),
            AuthService::SshSign => format!(
                "Authorize SSH signature for {}: {}",
                self.user, self.command
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GraceKey {
    service: &'static str,
    user: String,
    tty: String,
    pid: u32,
}

/// Combines `McpApprovalClient`, local ECDSA P-256 `TeeApprovalVerifier`, and an optional
/// hardware-bound short-lived session grace cache (default `Duration::ZERO` = strict per-action).
/// Call `invalidate_grace_cache()` immediately on screen-lock / suspend events.
pub struct PamPolkitAuthenticator {
    client: Arc<McpApprovalClient>,
    verifier: Arc<TeeApprovalVerifier>,
    grace_ttl: Duration,
    grace_cache: Mutex<HashMap<GraceKey, (String, Instant)>>,
}

impl PamPolkitAuthenticator {
    pub fn new(client: Arc<McpApprovalClient>, verifier: Arc<TeeApprovalVerifier>) -> Self {
        Self::with_grace(client, verifier, Duration::ZERO)
    }

    pub fn with_grace(
        client: Arc<McpApprovalClient>,
        verifier: Arc<TeeApprovalVerifier>,
        grace_ttl: Duration,
    ) -> Self {
        Self {
            client,
            verifier,
            grace_ttl,
            grace_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Immediately clears all cached session grace tokens (must be called on screen lock).
    pub fn invalidate_grace_cache(&self) {
        self.grace_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Executes the complete end-to-end hardware fingerprint authorization flow:
    /// 1. If `grace_ttl > 0`, checks whether `(service, user, tty, pid)` holds an unexpired
    ///    hardware-verified token from a recent BiometricPrompt approval.
    /// 2. Builds canonical JSON payload bound to user/service/command/pid/nonce.
    /// 3. Calls `OmandyAndyBridge` `phone.approval.request` over `/run/omandy/mcp.sock`.
    /// 4. Verifies the returned ASN.1 DER ECDSA P-256 signature against the pinned TEE key.
    /// 5. Enforces challenge expiry, payload hash match, and single-use replay protection.
    pub fn authorize(&self, req: &AuthRequest) -> Result<String, ApprovalError> {
        let gkey = GraceKey {
            service: req.service.label(),
            user: req.user.clone(),
            tty: req.tty.clone(),
            pid: req.pid,
        };
        if !self.grace_ttl.is_zero() {
            let now = Instant::now();
            let cache = self.grace_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cid, exp)) = cache.get(&gkey) {
                if now < *exp {
                    return Ok(cid.clone());
                }
            }
        }

        let tool = req.service.tool_name();
        let args = req.to_arguments_json();
        let canonical = canonical_arguments(&args);
        let summary = req.human_summary();

        let outcome = self
            .client
            .request_biometric_approval(tool, &args, &summary)?;
        self.verifier
            .verify_and_consume(&outcome.challenge, &outcome.signed, tool, &canonical)?;

        if !self.grace_ttl.is_zero() {
            let mut cache = self.grace_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(
                gkey,
                (
                    outcome.challenge.challenge_id.clone(),
                    Instant::now() + self.grace_ttl,
                ),
            );
        }
        Ok(outcome.challenge.challenge_id)
    }
}
