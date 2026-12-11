#![allow(unused_imports, dead_code)]
use super::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zbus::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value as ZValue};

pub(crate) struct FreedesktopNotifications {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
    pub(crate) next_id: Arc<AtomicU32>,
}
#[interface(name = "org.freedesktop.Notifications")]
impl FreedesktopNotifications {
    pub(crate) async fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into(), "persistence".into()]
    }
    pub(crate) async fn get_server_information(&self) -> (String, String, String, String) {
        ("andyd".into(), "andy".into(), env!("CARGO_PKG_VERSION").into(), "1.2".into())
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, ZValue<'_>>,
        _expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        let pkg = if app_name.contains('.') {
            app_name
        } else if app_name.is_empty() {
            "org.andy.linux".into()
        } else {
            format!("org.andy.linux.{app_name}")
        };
        let res = self
            .mcp
            .call_tool(
                "phone.notifications.post",
                json!({ "package": pkg, "title": summary, "text": body }),
            )
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let android_id = res
            .pointer("/structuredContent/id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let id = if replaces_id != 0 {
            replaces_id
        } else if let Some(aid) = android_id {
            self.state.write().await.register_notification(aid, &self.next_id)
        } else {
            self.next_id.fetch_add(1, Ordering::Relaxed)
        };
        Ok(id)
    }
    pub(crate) async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let aid = self.state.read().await.dbus_to_android_notif.get(&id).cloned();
        if let Some(aid) = aid {
            let _ = self
                .mcp
                .call_tool("phone.notifications.dismiss", json!({ "id": aid }))
                .await;
        }
        Self::notification_closed(&emitter, id, 3).await?;
        Ok(())
    }
    #[zbus(signal)]
    pub(crate) async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
}

pub(crate) struct AndyNotificationsExt {
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.andy.Notifications")]
impl AndyNotificationsExt {
    #[zbus(property)]
    pub(crate) async fn active_json(&self) -> String {
        serde_json::to_string(&self.state.read().await.snapshot.notifications)
            .unwrap_or_else(|_| "[]".into())
    }
    #[zbus(property)]
    pub(crate) async fn unread_count(&self) -> u32 {
        self.state.read().await.snapshot.notifications.len() as u32
    }
    #[zbus(signal)]
    pub(crate) async fn notifications_updated(emitter: &SignalEmitter<'_>, json_payload: &str) -> zbus::Result<()>;
}

