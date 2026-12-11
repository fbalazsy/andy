//! PAM (`sudo`) and `polkit` hardware TEE biometric authenticator.

use crate::client::AuthClient;
use crate::protocol::{canonical_arguments, Challenge};
use crate::verify::{ApprovalError, TeeApprovalVerifier};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthService {
    Sudo,
    Polkit,
    SshSign,
}

impl AuthService {
    pub fn scope(self) -> &'static str {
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

/// Combines `AuthClient`, the local `TeeApprovalVerifier` and an optional
/// short-lived grace cache (default `Duration::ZERO`: every action is confirmed).
/// Call `invalidate_grace_cache()` on screen lock and suspend.
pub struct PamPolkitAuthenticator {
    client: Arc<AuthClient>,
    verifier: Arc<TeeApprovalVerifier>,
    grace_ttl: Duration,
    grace_cache: Mutex<HashMap<GraceKey, (String, Instant)>>,
}

impl PamPolkitAuthenticator {
    pub fn new(client: Arc<AuthClient>, verifier: Arc<TeeApprovalVerifier>) -> Self {
        Self::with_grace(client, verifier, Duration::ZERO)
    }

    pub fn with_grace(
        client: Arc<AuthClient>,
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

    /// Authorises one request:
    /// 1. with a non-zero grace period, reuses a recent confirmation for the
    ///    same `(service, user, tty, pid)`;
    /// 2. builds a fresh challenge bound to the canonical request arguments;
    /// 3. asks for confirmation with `org.andy.Auth.Confirm`;
    /// 4. verifies expiry, single use, signing key and signature locally.
    ///
    /// Returns the challenge nonce.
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

        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let canonical = canonical_arguments(&req.to_arguments_json());
        let ttl = self.client.timeout().as_secs().max(1) as i64;
        let challenge = Challenge::new(req.service.scope(), &canonical, now, ttl);
        let confirmation = self.client.confirm(&req.human_summary(), Some(&req.command), &challenge.encode())?;
        let done = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        self.verifier.verify_and_consume(&challenge, &confirmation, done)?;

        if !self.grace_ttl.is_zero() {
            let mut cache = self.grace_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(
                gkey,
                (challenge.nonce.clone(), Instant::now() + self.grace_ttl),
            );
        }
        Ok(challenge.nonce)
    }
}
