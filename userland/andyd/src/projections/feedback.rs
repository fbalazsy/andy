//! org.sigxcpu.Feedback (`feedbackd` standard), backed by `org.andy.Haptics`
//! and `org.andy.Audio` Varlink.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::audio::{self, Audio};
use andy_varlink::haptics::{self, Haptics};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use zbus::interface;
use zbus::zvariant::Value as ZValue;

pub(crate) fn ringer_mode_to_feedback_profile(mode: audio::RingerMode) -> &'static str {
    match mode {
        audio::RingerMode::Normal => "full",
        audio::RingerMode::Vibrate => "quiet",
        audio::RingerMode::Silent => "silent",
    }
}

pub(crate) fn feedback_profile_to_ringer_mode(profile: &str) -> Option<audio::RingerMode> {
    match profile {
        "full" => Some(audio::RingerMode::Normal),
        "quiet" => Some(audio::RingerMode::Vibrate),
        "silent" => Some(audio::RingerMode::Silent),
        _ => None,
    }
}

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
    pub(crate) active_ring_ids: Mutex<HashSet<u32>>,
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
        let is_ring = event == "phone-incoming-call";
        if profile != "silent" {
            let mut conn = self.fw.connect().await.map_err(dbus_error)?;
            if is_ring && profile == "full" {
                Audio::new(&mut conn)
                    .set_ringing(audio::SetRingingParams { active: true })
                    .await
                    .map_err(dbus_error)?;
            } else if is_ring && profile == "quiet" {
                Haptics::new(&mut conn)
                    .play_waveform(haptics::PlayWaveformParams {
                        timings_ms: vec![0, 800, 1000],
                        amplitudes: None,
                        repeat_index: Some(0),
                    })
                    .await
                    .map_err(dbus_error)?;
            } else {
                let effect = feedback_event_effect(&event);
                Haptics::new(&mut conn)
                    .play_effect(haptics::PlayEffectParams { effect })
                    .await
                    .map_err(dbus_error)?;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.active_events.lock().await.insert(id);
        if is_ring {
            self.active_ring_ids.lock().await.insert(id);
        }
        Ok(id)
    }

    pub(crate) async fn end_feedback(&self, id: u32) -> zbus::fdo::Result<()> {
        self.active_events.lock().await.remove(&id);
        let stop_ring = {
            let mut rings = self.active_ring_ids.lock().await;
            rings.remove(&id) && rings.is_empty()
        };
        if stop_ring {
            let mut conn = self.fw.connect().await.map_err(dbus_error)?;
            let _ = Audio::new(&mut conn)
                .set_ringing(audio::SetRingingParams { active: false })
                .await;
        }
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
        let mode = feedback_profile_to_ringer_mode(&profile).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("unsupported feedback profile '{profile}'"))
        })?;
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Audio::new(&mut conn)
            .set_ringer(audio::SetRingerParams {
                mode: Some(mode),
                do_not_disturb: None,
                vibrate_on_ring: None,
                haptics: None,
            })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.feedback_profile = profile;
        Ok(())
    }
}
