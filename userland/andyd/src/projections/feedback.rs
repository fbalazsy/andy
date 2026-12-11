//! org.sigxcpu.Feedback (`feedbackd` standard), backed by `org.andy.Haptics`
//! Varlink.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::haptics::{self, Haptics};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use zbus::interface;
use zbus::zvariant::Value as ZValue;

pub(crate) fn feedback_event_effect(event: &str) -> haptics::Effect {
    match event {
        "button-pressed" => haptics::Effect::Click,
        "message-new-instant" => haptics::Effect::DoubleClick,
        "phone-incoming-call" | "alarm-clock-elapsed" => haptics::Effect::HeavyClick,
        _ => haptics::Effect::Tick,
    }
}

pub(crate) struct FeedbackDaemon {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
    pub(crate) next_id: Arc<AtomicU32>,
    pub(crate) active_events: Mutex<HashSet<u32>>,
}

#[interface(name = "org.sigxcpu.Feedback")]
impl FeedbackDaemon {
    pub(crate) async fn trigger_feedback(
        &self,
        _app_id: String,
        event: String,
        _hints: HashMap<String, ZValue<'_>>,
        _timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        let profile = self.state.read().await.feedback_profile.clone();
        if profile != "silent" {
            let effect = feedback_event_effect(&event);
            let mut conn = self.fw.connect().await.map_err(dbus_error)?;
            Haptics::new(&mut conn)
                .play_effect(haptics::PlayEffectParams { effect })
                .await
                .map_err(dbus_error)?;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.active_events.lock().await.insert(id);
        Ok(id)
    }

    pub(crate) async fn end_feedback(&self, id: u32) -> zbus::fdo::Result<()> {
        self.active_events.lock().await.remove(&id);
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Haptics::new(&mut conn)
            .cancel(haptics::CancelParams {})
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn profile(&self) -> String {
        self.state.read().await.feedback_profile.clone()
    }

    #[zbus(property)]
    pub(crate) async fn set_profile(&self, profile: String) -> zbus::fdo::Result<()> {
        match profile.as_str() {
            "full" | "quiet" | "silent" => {
                self.state.write().await.feedback_profile = profile;
                Ok(())
            }
            _ => Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported feedback profile '{profile}'"
            ))),
        }
    }
}
