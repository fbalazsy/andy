//! Audit log of privileged calls served by the framework component.
//!
//! The log is read with `org.andy.System.TailAudit`, verified locally as a
//! SHA-256 hash chain, and published on the session bus as `org.andy.Audit`.

pub mod chain;
pub mod dbus;

use andy_varlink::system::{self, AuditEntry};
use andy_varlink::Connection;
use std::path::Path;

/// Upper bound for one `TailAudit` request.
pub const MAX_TAIL: u32 = 200;

/// Reads the newest `limit` audit entries from the framework socket at `socket`,
/// ordered by ascending sequence number.
pub async fn tail(socket: &Path, limit: u32) -> Result<Vec<AuditEntry>, andy_varlink::Error> {
    let mut conn = Connection::connect(socket).await?;
    let reply = system::System::new(&mut conn)
        .tail_audit(system::TailAuditParams { limit: Some(i64::from(limit.clamp(1, MAX_TAIL))) })
        .await?;
    let mut entries = reply.entries;
    entries.sort_by_key(|e| e.seq);
    Ok(entries)
}
