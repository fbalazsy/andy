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

pub(crate) fn mm_access_tech_bits(tech: &str) -> u32 {
    match tech.trim().to_ascii_uppercase().as_str() {
        "NR" | "5G" => 1 << 15,
        "LTE" | "LTE-CA" | "4G" => 1 << 14,
        "HSPA+" | "HSPAP" | "H+" => 1 << 9,
        "HSPA" | "HSDPA" | "HSUPA" | "H" => 1 << 8,
        "UMTS" | "3G" => 1 << 5,
        "EDGE" | "E" => 1 << 4,
        "GPRS" | "G" => 1 << 3,
        "GSM" | "2G" => 1 << 1,
        _ => 0,
    }
}

pub(crate) fn mm_modem_state(m: &ModemState) -> i32 {
    if m.sim_absent {
        return -1; // MM_MODEM_STATE_FAILED (reason: SIM_MISSING)
    }
    if m.registered {
        if m.data_connected {
            11 // MM_MODEM_STATE_CONNECTED
        } else {
            8 // MM_MODEM_STATE_REGISTERED
        }
    } else if m.sim_ready {
        7 // MM_MODEM_STATE_SEARCHING
    } else {
        6 // MM_MODEM_STATE_ENABLED
    }
}

pub(crate) fn owned_val<T: Into<ZValue<'static>>>(v: T) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("zvariant conversion")
}

pub(crate) fn extract_str_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = props.get(key)?;
    let zv: &ZValue<'_> = val;
    if let ZValue::Str(s) = zv {
        return Some(s.to_string());
    }
    None
}

pub(crate) struct MmRoot;

#[interface(name = "org.freedesktop.ModemManager1")]
impl MmRoot {
    #[zbus(property)]
    pub(crate) async fn version(&self) -> String {
        "1.24.2".into()
    }

    pub(crate) async fn scan_devices(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn set_logging(&self, _level: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn report_kernel_event(
        &self,
        _properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn inhibit_device(&self, _uid: String, _inhibit: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

pub(crate) struct MmModem {
    pub(crate) state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem")]
impl MmModem {
    #[zbus(property)]
    pub(crate) async fn sim(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = if g.snapshot.modem.sim_absent { "/" } else { PATH_MM_SIM };
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn sim_slots(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent {
            Vec::new()
        } else {
            vec![OwnedObjectPath::try_from(PATH_MM_SIM).unwrap()]
        }
    }

    #[zbus(property)]
    pub(crate) async fn primary_sim_slot(&self) -> u32 {
        1
    }

    #[zbus(property)]
    pub(crate) async fn bearers(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn supported_capabilities(&self) -> Vec<u32> {
        vec![0x4c] // GSM/UMTS | LTE | 5GNR
    }

    #[zbus(property)]
    pub(crate) async fn current_capabilities(&self) -> u32 {
        0x4c
    }

    #[zbus(property)]
    pub(crate) async fn max_bearers(&self) -> u32 {
        1
    }

    #[zbus(property)]
    pub(crate) async fn max_active_bearers(&self) -> u32 {
        1
    }

    #[zbus(property)]
    pub(crate) async fn max_active_multiplexed_bearers(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn manufacturer(&self) -> String {
        "Android".into()
    }

    #[zbus(property)]
    pub(crate) async fn model(&self) -> String {
        "A065".into()
    }

    #[zbus(property)]
    pub(crate) async fn revision(&self) -> String {
        "android-ril".into()
    }

    #[zbus(property)]
    pub(crate) async fn carrier_configuration(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn carrier_configuration_revision(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn hardware_revision(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn device_identifier(&self) -> String {
        "andy-modem-0".into()
    }

    #[zbus(property)]
    pub(crate) async fn device(&self) -> String {
        "/sys/devices/virtual/andy-modem0".into()
    }

    #[zbus(property)]
    pub(crate) async fn physdev(&self) -> String {
        "/sys/devices/virtual/andy-modem0".into()
    }

    #[zbus(property)]
    pub(crate) async fn drivers(&self) -> Vec<String> {
        vec!["andy-ril".into()]
    }

    #[zbus(property)]
    pub(crate) async fn plugin(&self) -> String {
        "andy".into()
    }

    #[zbus(property)]
    pub(crate) async fn primary_port(&self) -> String {
        "ril0".into()
    }

    #[zbus(property)]
    pub(crate) async fn ports(&self) -> Vec<(String, u32)> {
        vec![("ril0".into(), 1)]
    }

    #[zbus(property)]
    pub(crate) async fn equipment_identifier(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn unlock_required(&self) -> u32 {
        1 // MM_MODEM_LOCK_NONE
    }

    #[zbus(property)]
    pub(crate) async fn unlock_retries(&self) -> HashMap<u32, u32> {
        HashMap::new()
    }

    #[zbus(property)]
    pub(crate) async fn state(&self) -> i32 {
        let g = self.state.read().await;
        mm_modem_state(&g.snapshot.modem)
    }

    #[zbus(property)]
    pub(crate) async fn state_failed_reason(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent { 2 } else { 0 }
    }

    #[zbus(property)]
    pub(crate) async fn access_technologies(&self) -> u32 {
        let g = self.state.read().await;
        mm_access_tech_bits(&g.snapshot.modem.tech)
    }

    #[zbus(property)]
    pub(crate) async fn signal_quality(&self) -> (u32, bool) {
        let g = self.state.read().await;
        let m = &g.snapshot.modem;
        (m.signal_strength.min(100), m.registered)
    }

    #[zbus(property)]
    pub(crate) async fn own_numbers(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn power_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent { 2 } else { 3 }
    }

    #[zbus(property)]
    pub(crate) async fn supported_modes(&self) -> Vec<(u32, u32)> {
        vec![(30, 0)] // 2G|3G|4G|5G
    }

    #[zbus(property)]
    pub(crate) async fn current_modes(&self) -> (u32, u32) {
        (30, 0)
    }

    #[zbus(property)]
    pub(crate) async fn supported_bands(&self) -> Vec<u32> {
        vec![0]
    }

    #[zbus(property)]
    pub(crate) async fn current_bands(&self) -> Vec<u32> {
        vec![0]
    }

    #[zbus(property)]
    pub(crate) async fn supported_ip_families(&self) -> u32 {
        7 // IPv4 | IPv6 | IPv4v6
    }

    pub(crate) async fn enable(&self, _enable: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn list_bearers(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    pub(crate) async fn reset(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn set_power_state(&self, _state: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn state_changed_signal(
        emitter: &SignalEmitter<'_>,
        old: i32,
        new: i32,
        reason: u32,
    ) -> zbus::Result<()>;
}

pub(crate) struct MmModem3gpp {
    pub(crate) state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Modem3gpp")]
impl MmModem3gpp {
    #[zbus(property)]
    pub(crate) async fn imei(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn registration_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.registered { 1 } else { 0 } // HOME vs IDLE
    }

    #[zbus(property)]
    pub(crate) async fn network_rejection(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property)]
    pub(crate) async fn operator_code(&self) -> String {
        self.state.read().await.snapshot.modem.operator_code.clone()
    }

    #[zbus(property)]
    pub(crate) async fn operator_name(&self) -> String {
        self.state.read().await.snapshot.modem.operator_name.clone()
    }

    #[zbus(property)]
    pub(crate) async fn enabled_facility_locks(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn subscription_state(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn eps_ue_mode_operation(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn pco(&self) -> Vec<(u32, bool, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn initial_eps_bearer(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn initial_eps_bearer_settings(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property)]
    pub(crate) async fn packet_service_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.registered { 2 } else { 0 }
    }

    #[zbus(property)]
    pub(crate) async fn nr5g_registration_settings(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    pub(crate) async fn register(&self, _operator_id: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn scan(&self) -> Vec<HashMap<String, OwnedValue>> {
        Vec::new()
    }
}

pub(crate) struct MmModemSimple {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Simple")]
impl MmModemSimple {
    pub(crate) async fn get_status(&self) -> HashMap<String, OwnedValue> {
        let g = self.state.read().await;
        let m = &g.snapshot.modem;
        let mut map = HashMap::new();
        map.insert("state".into(), owned_val(mm_modem_state(m) as u32));
        map.insert(
            "signal-quality".into(),
            owned_val((m.signal_strength.min(100), m.registered)),
        );
        map.insert("access-technologies".into(), owned_val(mm_access_tech_bits(&m.tech)));
        map.insert(
            "m3gpp-registration-state".into(),
            owned_val(if m.registered { 1u32 } else { 0u32 }),
        );
        map.insert("m3gpp-operator-code".into(), owned_val(m.operator_code.clone()));
        map.insert("m3gpp-operator-name".into(), owned_val(m.operator_name.clone()));
        map
    }

    pub(crate) async fn connect(
        &self,
        _properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let _ = self.mcp.call_tool("phone.modem.data_set", json!({ "enabled": true })).await;
        Ok(OwnedObjectPath::try_from("/").unwrap())
    }

    pub(crate) async fn disconnect(&self, _bearer: OwnedObjectPath) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.modem.data_set", json!({ "enabled": false })).await;
        Ok(())
    }
}

pub(crate) struct MmSim {
    pub(crate) state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Sim")]
impl MmSim {
    #[zbus(property)]
    pub(crate) async fn active(&self) -> bool {
        let g = self.state.read().await;
        !g.snapshot.modem.sim_absent
    }

    #[zbus(property)]
    pub(crate) async fn sim_identifier(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn imsi(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn eid(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn operator_identifier(&self) -> String {
        self.state.read().await.snapshot.modem.operator_code.clone()
    }

    #[zbus(property)]
    pub(crate) async fn operator_name(&self) -> String {
        self.state.read().await.snapshot.modem.operator_name.clone()
    }

    #[zbus(property)]
    pub(crate) async fn emergency_numbers(&self) -> Vec<String> {
        vec!["112".into(), "911".into()]
    }

    #[zbus(property)]
    pub(crate) async fn preferred_networks(&self) -> Vec<(String, u32)> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn gid1(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn gid2(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property)]
    pub(crate) async fn sim_type(&self) -> u32 {
        1 // PHYSICAL
    }

    #[zbus(property)]
    pub(crate) async fn esim_status(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn removability(&self) -> u32 {
        1 // REMOVABLE
    }
}

pub(crate) struct MmCall {
    pub(crate) id: u32,
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Call")]
impl MmCall {
    #[zbus(property)]
    pub(crate) async fn state(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.state)
            .unwrap_or(7)
    }

    #[zbus(property)]
    pub(crate) async fn state_reason(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.state_reason)
            .unwrap_or(0)
    }

    #[zbus(property)]
    pub(crate) async fn direction(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.direction)
            .unwrap_or(2)
    }

    #[zbus(property)]
    pub(crate) async fn number(&self) -> String {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.number.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn multiparty(&self) -> bool {
        false
    }

    #[zbus(property)]
    pub(crate) async fn audio_port(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn audio_format(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    pub(crate) async fn start(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let (number, old_state) = {
            let g = self.state.read().await;
            let Some(rec) = g.mm_calls.get(&self.id) else {
                return Err(zbus::fdo::Error::Failed("Call no longer exists".into()));
            };
            (rec.number.clone(), rec.state)
        };
        self.mcp
            .call_tool("phone.call.place", json!({ "number": number }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                rec.state = 1; // DIALING
                rec.state_reason = 1; // OUTGOING_STARTED
                rec.created_at = Instant::now();
            }
        }
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old_state, 1, 1).await;
        Ok(())
    }

    pub(crate) async fn accept(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.mcp
            .call_tool("phone.call.answer", json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let old = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                let prev = rec.state;
                rec.state = 4; // ACTIVE
                rec.state_reason = 3; // ACCEPTED
                prev
            } else {
                0
            }
        };
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old, 4, 3).await;
        Ok(())
    }

    pub(crate) async fn hangup(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.hangup", json!({})).await;
        let old = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                let prev = rec.state;
                rec.state = 7; // TERMINATED
                rec.state_reason = 4; // TERMINATED
                prev
            } else {
                0
            }
        };
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old, 7, 4).await;
        Ok(())
    }

    pub(crate) async fn deflect(&self, _number: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn join_multiparty(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn leave_multiparty(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn send_dtmf(&self, _dtmf: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn state_changed_signal(
        emitter: &SignalEmitter<'_>,
        old: i32,
        new: i32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn dtmf_received(emitter: &SignalEmitter<'_>, dtmf: &str) -> zbus::Result<()>;
}

pub(crate) struct MmModemVoice {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Voice")]
impl MmModemVoice {
    #[zbus(property)]
    pub(crate) async fn calls(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_calls.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| g.mm_calls.get(&id))
            .filter_map(|c| OwnedObjectPath::try_from(c.path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    pub(crate) async fn emergency_only(&self) -> bool {
        let g = self.state.read().await;
        g.snapshot.modem.sim_absent
    }

    pub(crate) async fn list_calls(&self) -> Vec<OwnedObjectPath> {
        self.calls().await
    }

    pub(crate) async fn create_call(
        &self,
        properties: HashMap<String, OwnedValue>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let number = extract_str_prop(&properties, "number")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Missing 'number' property".into()))?;
        let (id, path) = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = None;
            g.next_mm_call_id += 1;
            let id = g.next_mm_call_id;
            let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
            g.mm_calls.insert(
                id,
                MmCallRecord {
                    id,
                    path: path.clone(),
                    number,
                    direction: 2, // OUTGOING
                    state: 0,     // UNKNOWN until Start()
                    state_reason: 0,
                    created_at: Instant::now(),
                    seen_live_on_modem: false,
                },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(
            path.as_str(),
            MmCall {
                id,
                state: self.state.clone(),
                mcp: self.mcp.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = self.calls_changed(&em).await;
        let _ = Self::call_added(&em, obj_path.clone()).await;
        Ok(obj_path)
    }

    pub(crate) async fn delete_call(
        &self,
        path: OwnedObjectPath,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let p = path.as_str().to_string();
        let removed = {
            let mut g = self.state.write().await;
            let found = g
                .mm_calls
                .iter()
                .find(|(_, c)| c.path == p)
                .map(|(k, _)| *k);
            if let Some(id) = found {
                g.mm_calls.remove(&id);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = obj.remove::<MmCall, _>(p.as_str()).await;
            let _ = self.calls_changed(&em).await;
            let _ = Self::call_deleted(&em, path).await;
        }
        Ok(())
    }

    pub(crate) async fn hangup_all(
        &self,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.hangup", json!({})).await;
        let paths: Vec<(String, i32)> = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            let mut out = Vec::new();
            for rec in g.mm_calls.values_mut() {
                if rec.state != 7 {
                    let prev = rec.state;
                    rec.state = 7;
                    rec.state_reason = 4;
                    out.push((rec.path.clone(), prev));
                }
            }
            out
        };
        for (p, prev) in paths {
            if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                let cem = iface.signal_emitter();
                let c = iface.get().await;
                let _ = c.state_changed(cem).await;
                let _ = MmCall::state_changed_signal(cem, prev, 7, 4).await;
            }
        }
        Ok(())
    }

    pub(crate) async fn hold_and_accept(&self) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.answer", json!({})).await;
        Ok(())
    }

    pub(crate) async fn hangup_and_accept(&self) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.answer", json!({})).await;
        Ok(())
    }

    pub(crate) async fn transfer(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn call_waiting_setup(&self, _enable: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    pub(crate) async fn call_waiting_query(&self) -> bool {
        false
    }

    #[zbus(signal)]
    pub(crate) async fn call_added(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn call_deleted(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct MmSms {
    pub(crate) id: u32,
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Sms")]
impl MmSms {
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.state)
            .unwrap_or(0)
    }

    #[zbus(property)]
    pub(crate) async fn pdu_type(&self) -> u32 {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.pdu_type)
            .unwrap_or(2)
    }

    #[zbus(property)]
    pub(crate) async fn number(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.number.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn text(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.text.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn data(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property, name = "SMSC")]
    pub(crate) async fn smsc(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn validity(&self) -> (u32, OwnedValue) {
        (0, owned_val(0u32))
    }

    #[zbus(property)]
    pub(crate) async fn class(&self) -> i32 {
        -1
    }

    #[zbus(property)]
    pub(crate) async fn teleservice_id(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn service_category(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn delivery_report_request(&self) -> bool {
        false
    }

    #[zbus(property)]
    pub(crate) async fn message_reference(&self) -> u32 {
        0
    }

    #[zbus(property)]
    pub(crate) async fn timestamp(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.timestamp.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn discharge_timestamp(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn delivery_state(&self) -> u32 {
        0x100
    }

    #[zbus(property)]
    pub(crate) async fn storage(&self) -> u32 {
        2 // ME
    }

    pub(crate) async fn send(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let (number, text) = {
            let g = self.state.read().await;
            let Some(rec) = g.mm_sms.get(&self.id) else {
                return Err(zbus::fdo::Error::Failed("SMS no longer exists".into()));
            };
            (rec.number.clone(), rec.text.clone())
        };
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_sms.get_mut(&self.id) {
                rec.state = 4; // SENDING
            }
        }
        let _ = self.state_changed(&em).await;
        self.mcp
            .call_tool("phone.sms.send", json!({ "number": number, "text": text }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_sms.get_mut(&self.id) {
                rec.state = 5; // SENT
            }
        }
        let _ = self.state_changed(&em).await;
        Ok(())
    }

    pub(crate) async fn store(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

pub(crate) struct MmModemMessaging {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Messaging")]
impl MmModemMessaging {
    #[zbus(property)]
    pub(crate) async fn messages(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_sms.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| g.mm_sms.get(&id))
            .filter_map(|s| OwnedObjectPath::try_from(s.path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    pub(crate) async fn supported_storages(&self) -> Vec<u32> {
        vec![2] // ME
    }

    #[zbus(property)]
    pub(crate) async fn default_storage(&self) -> u32 {
        2
    }

    pub(crate) async fn list(&self) -> Vec<OwnedObjectPath> {
        self.messages().await
    }

    pub(crate) async fn create(
        &self,
        properties: HashMap<String, OwnedValue>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let number = extract_str_prop(&properties, "number")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Missing 'number' property".into()))?;
        let text = extract_str_prop(&properties, "text").unwrap_or_default();
        let (id, path) = {
            let mut g = self.state.write().await;
            g.next_mm_sms_id += 1;
            let id = g.next_mm_sms_id;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            g.mm_sms.insert(
                id,
                MmSmsRecord {
                    id,
                    path: path.clone(),
                    number,
                    text,
                    state: 0,    // UNKNOWN until Send()
                    pdu_type: 2, // SUBMIT
                    timestamp: String::new(),
                },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(
            path.as_str(),
            MmSms {
                id,
                state: self.state.clone(),
                mcp: self.mcp.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = self.messages_changed(&em).await;
        let _ = Self::added(&em, obj_path.clone(), false).await;
        Ok(obj_path)
    }

    pub(crate) async fn delete(
        &self,
        path: OwnedObjectPath,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let p = path.as_str().to_string();
        let removed = {
            let mut g = self.state.write().await;
            let found = g
                .mm_sms
                .iter()
                .find(|(_, s)| s.path == p)
                .map(|(k, _)| *k);
            if let Some(id) = found {
                g.mm_sms.remove(&id);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = obj.remove::<MmSms, _>(p.as_str()).await;
            let _ = self.messages_changed(&em).await;
            let _ = Self::deleted(&em, path).await;
        }
        Ok(())
    }

    pub(crate) async fn set_default_storage(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn added(
        emitter: &SignalEmitter<'_>,
        path: OwnedObjectPath,
        received: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn deleted(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct CallAudioDaemon {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}

#[interface(name = "org.mobian_project.CallAudio")]
impl CallAudioDaemon {
    #[zbus(property)]
    pub(crate) async fn audio_mode(&self) -> u32 {
        self.state.read().await.call_audio_mode
    }

    #[zbus(property)]
    pub(crate) async fn speaker_state(&self) -> u32 {
        u32::from(self.state.read().await.call_speaker_enabled)
    }

    #[zbus(property)]
    pub(crate) async fn mic_state(&self) -> u32 {
        u32::from(!self.state.read().await.call_mic_muted)
    }

    pub(crate) async fn select_mode(
        &self,
        mode: u32,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        {
            let mut g = self.state.write().await;
            g.call_audio_mode = mode;
            if mode == 0 {
                g.call_speaker_enabled = false;
                g.call_mic_muted = false;
            }
        }
        if mode == 0 {
            let _ = self
                .mcp
                .call_tool("phone.call.audio", json!({ "speaker": false, "muted": false }))
                .await;
        }
        let _ = self.audio_mode_changed(&em).await;
        let _ = self.speaker_state_changed(&em).await;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }

    pub(crate) async fn enable_speaker(
        &self,
        enable: bool,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _ = self
            .mcp
            .call_tool("phone.call.audio", json!({ "speaker": enable }))
            .await;
        self.state.write().await.call_speaker_enabled = enable;
        let _ = self.speaker_state_changed(&em).await;
        Ok(true)
    }

    pub(crate) async fn mute_mic(
        &self,
        mute: bool,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _ = self
            .mcp
            .call_tool("phone.call.audio", json!({ "muted": mute }))
            .await;
        self.state.write().await.call_mic_muted = mute;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }
}

