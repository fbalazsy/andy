//! `org.andy.Auth.Confirm` client.

use crate::verify::ApprovalError;
use andy_varlink::auth::{self, Auth, ConfirmParams};
use andy_varlink::Connection;
use std::path::PathBuf;
use std::time::Duration;

/// Signature returned by the framework for one challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    /// Base64 ASN.1 DER ECDSA signature.
    pub signature: String,
    /// Base64 SubjectPublicKeyInfo of the signing key.
    pub public_key: String,
}

pub struct AuthClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl AuthClient {
    pub fn new(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self { socket_path: socket_path.into(), timeout }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Asks the user to confirm and returns the signature over `challenge`.
    pub fn confirm(&self, title: &str, subtitle: Option<&str>, challenge: &str) -> Result<Confirmation, ApprovalError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ApprovalError::Transport(format!("tokio runtime: {e}")))?;
        let params = ConfirmParams {
            title: title.to_string(),
            subtitle: subtitle.map(str::to_string),
            challenge: challenge.to_string(),
        };
        let call = async {
            let mut conn = Connection::connect(&self.socket_path).await?;
            Auth::new(&mut conn).confirm(params).await
        };
        match rt.block_on(async { tokio::time::timeout(self.timeout, call).await }) {
            Err(_) => Err(ApprovalError::Timeout(format!("no confirmation within {:?}", self.timeout))),
            Ok(Ok(r)) => Ok(Confirmation { signature: r.signature, public_key: r.public_key }),
            Ok(Err(e)) if e.is(auth::errors::CANCELLED) => Err(ApprovalError::Denied("cancelled by the user".into())),
            Ok(Err(e)) if e.is(auth::errors::UNAVAILABLE) => Err(ApprovalError::Unavailable),
            Ok(Err(e)) => Err(ApprovalError::Transport(format!("{}: {e}", self.socket_path.display()))),
        }
    }
}
