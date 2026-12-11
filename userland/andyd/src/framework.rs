//! Connections to the framework Varlink service.
//!
//! Calls use one short-lived connection each. Every `Monitor` stream holds
//! one long-lived connection that is re-established with exponential backoff.

use andy_varlink::Connection;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct Framework {
    socket: Arc<PathBuf>,
}

impl Framework {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self { socket: Arc::new(socket.into()) }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub async fn connect(&self) -> Result<Connection, andy_varlink::Error> {
        Connection::connect(&*self.socket).await
    }
}

/// Maps a Varlink failure onto the D-Bus error returned to the caller.
pub fn dbus_error(e: andy_varlink::Error) -> zbus::fdo::Error {
    match e {
        andy_varlink::Error::Call { name, .. } if name == andy_varlink::framework::errors::NOT_IMPLEMENTED => {
            zbus::fdo::Error::NotSupported(name)
        }
        andy_varlink::Error::Call { name, .. } if name == andy_varlink::framework::errors::PERMISSION_DENIED => {
            zbus::fdo::Error::AccessDenied(name)
        }
        other => zbus::fdo::Error::Failed(other.to_string()),
    }
}

/// Follows the streaming `method` (an `org.andy.<Interface>.Monitor`) until
/// `shutdown` turns true, reconnecting whenever the framework goes away.
pub async fn monitor<R, F>(fw: Framework, method: &'static str, mut shutdown: watch::Receiver<bool>, mut on_event: F)
where
    R: DeserializeOwned,
    F: AsyncFnMut(R),
{
    let mut backoff = BACKOFF_MIN;
    while !*shutdown.borrow() {
        if let Ok(mut conn) = fw.connect().await {
            if let Ok(mut stream) = conn.call_more::<_, R>(method, &serde_json::json!({})).await {
                loop {
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                return;
                            }
                        }
                        ev = stream.next() => match ev {
                            Some(Ok(ev)) => {
                                backoff = BACKOFF_MIN;
                                on_event(ev).await;
                            }
                            Some(Err(_)) | None => break,
                        }
                    }
                }
            }
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}
