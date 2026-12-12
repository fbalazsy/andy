//! `org.andy.Audit` at `/org/andy/Audit` on the session bus.

use crate::chain::{self, Report};
use andy_varlink::system::AuditEntry;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection};

pub const BUS_NAME: &str = "org.andy.Audit";
pub const PATH: &str = "/org/andy/Audit";

#[derive(Debug, Default)]
pub struct AuditState {
    pub entries: Vec<AuditEntry>,
    pub report: Option<Report>,
}

pub type SharedAuditState = Arc<RwLock<AuditState>>;

pub struct AuditInterface {
    framework_socket: PathBuf,
    state: SharedAuditState,
}

#[interface(name = "org.andy.Audit")]
impl AuditInterface {
    /// False when the last fetched tail does not verify as a hash chain.
    #[zbus(property)]
    async fn chain_valid(&self) -> bool {
        self.state.read().await.report.as_ref().is_none_or(|r| r.valid)
    }

    /// The last fetched tail as a JSON array of `org.andy.System.AuditEntry`.
    #[zbus(property)]
    async fn tail_json(&self) -> String {
        serde_json::to_string(&self.state.read().await.entries).unwrap_or_else(|_| "[]".into())
    }

    /// Fetches the newest `limit` entries, verifies them and returns the
    /// verification report as JSON.
    async fn refresh(
        &self,
        limit: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<String> {
        let entries = crate::tail(&self.framework_socket, limit)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let report = chain::verify(&entries);
        let json = serde_json::to_string(&report).unwrap_or_default();
        {
            let mut st = self.state.write().await;
            st.entries = entries;
            st.report = Some(report.clone());
        }
        let _ = self.chain_valid_changed(&emitter).await;
        let _ = self.tail_json_changed(&emitter).await;
        let _ = Self::updated(&emitter, report.valid, report.checked as u32).await;
        Ok(json)
    }

    #[zbus(signal)]
    async fn updated(emitter: &SignalEmitter<'_>, valid: bool, checked: u32) -> zbus::Result<()>;
}

/// Exports `org.andy.Audit` on `connection` and optionally claims its bus name.
pub async fn register(
    connection: &Connection,
    framework_socket: PathBuf,
    claim_name: bool,
) -> Result<SharedAuditState, String> {
    let state = SharedAuditState::default();
    connection
        .object_server()
        .at(PATH, AuditInterface { framework_socket, state: state.clone() })
        .await
        .map_err(|e| format!("register {BUS_NAME}: {e}"))?;
    if claim_name {
        connection
            .request_name(BUS_NAME)
            .await
            .map_err(|e| format!("claim {BUS_NAME}: {e}"))?;
    }
    Ok(state)
}
