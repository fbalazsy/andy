//! org.freedesktop.Notifications and org.andy.Notifications, backed by
//! `org.andy.Notifications` Varlink.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::notifications::{self, Notifications};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Value as ZValue;

pub(crate) struct FreedesktopNotifications {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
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
            SESSION_APP.into()
        } else {
            format!("{SESSION_APP}.{app_name}")
        };
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let reply = Notifications::new(&mut conn)
            .post(notifications::PostParams {
                app_name: pkg,
                title: summary,
                body,
            })
            .await
            .map_err(dbus_error)?;
        let id = if replaces_id != 0 {
            replaces_id
        } else if !reply.key.is_empty() {
            self.state.write().await.register_notification(reply.key, &self.next_id)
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
        if let Some(key) = aid {
            if let Ok(mut conn) = self.fw.connect().await {
                let _ = Notifications::new(&mut conn)
                    .dismiss(notifications::DismissParams { key })
                    .await;
            }
        }
        Self::notification_closed(&emitter, id, 3).await?;
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

pub(crate) struct AndyNotificationsExt {
    pub(crate) state: SharedState,
}

#[interface(name = "org.andy.Notifications")]
impl AndyNotificationsExt {
    #[zbus(property)]
    pub(crate) async fn active_json(&self) -> String {
        serde_json::to_string(&self.state.read().await.notifications)
            .unwrap_or_else(|_| "[]".into())
    }

    #[zbus(property)]
    pub(crate) async fn unread_count(&self) -> u32 {
        self.state.read().await.notifications.len() as u32
    }

    #[zbus(signal)]
    pub(crate) async fn notifications_updated(
        emitter: &SignalEmitter<'_>,
        json_payload: &str,
    ) -> zbus::Result<()>;
}
