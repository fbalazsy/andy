//! org.freedesktop.ModemManager1 and org.mobian_project.CallAudio, backed by
//! `org.andy.Telephony`.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::telephony::{self, CallDirection, CallState, RegistrationState, Telephony};
use std::collections::HashMap;
use std::time::Instant;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

pub(crate) const MM_CALL_TERMINATED: i32 = 7;

fn unsupported() -> zbus::fdo::Error {
    zbus::fdo::Error::NotSupported("the modem is owned by the Android radio stack".into())
}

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

fn registered(m: &telephony::ModemState) -> bool {
    matches!(m.registration, RegistrationState::Home | RegistrationState::Roaming)
}

/// MMModemState
pub(crate) fn mm_modem_state(m: &telephony::ModemState) -> i32 {
    if !m.present || !m.sim_ready {
        -1 // FAILED
    } else if m.airplane_mode {
        3 // DISABLED
    } else if registered(m) {
        if m.mobile_data { 11 } else { 8 } // CONNECTED, REGISTERED
    } else if m.registration == RegistrationState::Searching {
        7 // SEARCHING
    } else {
        6 // ENABLED
    }
}

/// MMModem3gppRegistrationState
pub(crate) fn mm_registration_state(r: RegistrationState) -> u32 {
    match r {
        RegistrationState::Idle => 0,
        RegistrationState::Home => 1,
        RegistrationState::Searching => 2,
        RegistrationState::Denied => 3,
        RegistrationState::Unknown => 4,
        RegistrationState::Roaming => 5,
    }
}

/// MMCallState
pub(crate) fn mm_call_state(s: CallState) -> i32 {
    match s {
        CallState::Unknown => 0,
        CallState::Dialing => 1,
        CallState::RingingOut => 2,
        CallState::RingingIn => 3,
        CallState::Active => 4,
        CallState::Held => 5,
        CallState::Waiting => 6,
        CallState::Terminated => MM_CALL_TERMINATED,
    }
}

/// MMCallDirection
pub(crate) fn mm_call_direction(d: CallDirection) -> i32 {
    match d {
        CallDirection::Incoming => 1,
        CallDirection::Outgoing => 2,
    }
}

/// MMCallStateReason for a transition into `state`.
pub(crate) fn mm_call_state_reason(state: i32) -> i32 {
    match state {
        1 | 2 => 1, // OUTGOING_STARTED
        3 => 2,     // INCOMING_NEW
        4 => 3,     // ACCEPTED
        MM_CALL_TERMINATED => 4,
        _ => 0,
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
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem")]
impl MmModem {
    #[zbus(property)]
    pub(crate) async fn sim(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = if g.modem.sim_ready { PATH_MM_SIM } else { "/" };
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn sim_slots(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        if g.modem.sim_ready {
            vec![OwnedObjectPath::try_from(PATH_MM_SIM).unwrap()]
        } else {
            Vec::new()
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
        "Andy Modem".into()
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
        self.state.read().await.modem.imei.clone().unwrap_or_default()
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
        mm_modem_state(&self.state.read().await.modem)
    }

    #[zbus(property)]
    pub(crate) async fn state_failed_reason(&self) -> u32 {
        let m = &self.state.read().await.modem;
        if !m.present {
            1 // UNKNOWN
        } else if !m.sim_ready {
            2 // SIM_MISSING
        } else {
            0
        }
    }

    #[zbus(property)]
    pub(crate) async fn access_technologies(&self) -> u32 {
        mm_access_tech_bits(&self.state.read().await.modem.access_technology)
    }

    #[zbus(property)]
    pub(crate) async fn signal_quality(&self) -> (u32, bool) {
        let m = &self.state.read().await.modem;
        (m.signal_quality.clamp(0, 100) as u32, registered(m))
    }

    #[zbus(property)]
    pub(crate) async fn own_numbers(&self) -> Vec<String> {
        self.state.read().await.modem.own_number.iter().cloned().collect()
    }

    #[zbus(property)]
    pub(crate) async fn power_state(&self) -> u32 {
        if self.state.read().await.modem.airplane_mode { 2 } else { 3 } // LOW, ON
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

    pub(crate) async fn enable(&self, enable: bool) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c)
            .set_airplane_mode(telephony::SetAirplaneModeParams { enabled: !enable })
            .await
            .map_err(dbus_error)?;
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

    pub(crate) async fn command(&self, _cmd: String, _timeout: u32) -> zbus::fdo::Result<String> {
        Err(unsupported())
    }

    pub(crate) async fn create_bearer(&self, _properties: HashMap<String, OwnedValue>) -> zbus::fdo::Result<OwnedObjectPath> {
        Err(unsupported())
    }

    pub(crate) async fn delete_bearer(&self, _bearer: OwnedObjectPath) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn factory_reset(&self, _code: String) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn get_cell_info(&self) -> zbus::fdo::Result<Vec<HashMap<String, OwnedValue>>> {
        Err(unsupported())
    }

    pub(crate) async fn set_current_bands(&self, _bands: Vec<u32>) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn set_current_capabilities(&self, _capabilities: u32) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn set_current_modes(&self, _modes: (u32, u32)) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn set_primary_sim_slot(&self, _sim_slot: u32) -> zbus::fdo::Result<()> {
        Err(unsupported())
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
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Modem3gpp")]
impl MmModem3gpp {
    #[zbus(property)]
    pub(crate) async fn imei(&self) -> String {
        self.state.read().await.modem.imei.clone().unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn registration_state(&self) -> u32 {
        mm_registration_state(self.state.read().await.modem.registration)
    }

    #[zbus(property)]
    pub(crate) async fn network_rejection(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property)]
    pub(crate) async fn operator_code(&self) -> String {
        self.state.read().await.modem.operator_code.clone()
    }

    #[zbus(property)]
    pub(crate) async fn operator_name(&self) -> String {
        self.state.read().await.modem.operator_name.clone()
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
        if registered(&self.state.read().await.modem) { 2 } else { 1 } // ATTACHED, DETACHED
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
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Simple")]
impl MmModemSimple {
    pub(crate) async fn get_status(&self) -> HashMap<String, OwnedValue> {
        let g = self.state.read().await;
        let m = &g.modem;
        let mut map = HashMap::new();
        map.insert("state".into(), owned_val(mm_modem_state(m) as u32));
        map.insert("signal-quality".into(), owned_val((m.signal_quality.clamp(0, 100) as u32, registered(m))));
        map.insert("access-technologies".into(), owned_val(mm_access_tech_bits(&m.access_technology)));
        map.insert("m3gpp-registration-state".into(), owned_val(mm_registration_state(m.registration)));
        map.insert("m3gpp-operator-code".into(), owned_val(m.operator_code.clone()));
        map.insert("m3gpp-operator-name".into(), owned_val(m.operator_name.clone()));
        map
    }

    pub(crate) async fn connect(
        &self,
        _properties: HashMap<String, OwnedValue>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.set_mobile_data(true, obj).await?;
        Ok(OwnedObjectPath::try_from("/").unwrap())
    }

    pub(crate) async fn disconnect(
        &self,
        _bearer: OwnedObjectPath,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        self.set_mobile_data(false, obj).await
    }
}

impl MmModemSimple {
    async fn set_mobile_data(&self, enabled: bool, obj: &zbus::ObjectServer) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c)
            .set_mobile_data(telephony::SetMobileDataParams { enabled })
            .await
            .map_err(dbus_error)?;
        let (prev, next) = {
            let mut g = self.state.write().await;
            g.modem.mobile_data = enabled;
            let next = mm_modem_state(&g.modem);
            let prev = std::mem::replace(&mut g.last_mm_state, next);
            (prev, next)
        };
        if let Ok(iface) = obj.interface::<_, MmModem>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let _ = iface.get().await.state_changed(em).await;
            if prev != next {
                let _ = MmModem::state_changed_signal(em, prev, next, 1).await;
            }
        }
        Ok(())
    }
}

pub(crate) struct MmSim {
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.ModemManager1.Sim")]
impl MmSim {
    #[zbus(property)]
    pub(crate) async fn active(&self) -> bool {
        self.state.read().await.modem.sim_ready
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
        self.state.read().await.modem.operator_code.clone()
    }

    #[zbus(property)]
    pub(crate) async fn operator_name(&self) -> String {
        self.state.read().await.modem.operator_name.clone()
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

    pub(crate) async fn send_pin(&self, _pin: String) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn send_puk(&self, _puk: String, _pin: String) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn enable_pin(&self, _pin: String, _enabled: bool) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn change_pin(&self, _old_pin: String, _new_pin: String) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }

    pub(crate) async fn set_preferred_networks(&self, _preferred_networks: Vec<(String, u32)>) -> zbus::fdo::Result<()> {
        Err(unsupported())
    }
}

pub(crate) struct MmCall {
    pub(crate) id: u32,
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl MmCall {
    fn record<T>(&self, g: &ProjectionState, f: impl FnOnce(&MmCallRecord) -> T) -> Option<T> {
        g.mm_calls.get(&self.id).map(f)
    }

    /// Moves this call to `next` and emits the change.
    async fn transition(&self, em: &SignalEmitter<'_>, next: i32) {
        let prev = {
            let mut g = self.state.write().await;
            let Some(rec) = g.mm_calls.get_mut(&self.id) else { return };
            let prev = rec.state;
            rec.state = next;
            rec.state_reason = mm_call_state_reason(next);
            prev
        };
        if prev != next {
            let _ = self.state_changed(em).await;
            let _ = self.state_reason_changed(em).await;
            let _ = Self::state_changed_signal(em, prev, next, mm_call_state_reason(next) as u32).await;
        }
    }
}

#[interface(name = "org.freedesktop.ModemManager1.Call")]
impl MmCall {
    #[zbus(property)]
    pub(crate) async fn state(&self) -> i32 {
        self.record(&*self.state.read().await, |c| c.state).unwrap_or(MM_CALL_TERMINATED)
    }

    #[zbus(property)]
    pub(crate) async fn state_reason(&self) -> i32 {
        self.record(&*self.state.read().await, |c| c.state_reason).unwrap_or(0)
    }

    #[zbus(property)]
    pub(crate) async fn direction(&self) -> i32 {
        self.record(&*self.state.read().await, |c| c.direction).unwrap_or(2)
    }

    #[zbus(property)]
    pub(crate) async fn number(&self) -> String {
        self.record(&*self.state.read().await, |c| c.number.clone()).unwrap_or_default()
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

    pub(crate) async fn start(&self, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let number = self
            .record(&*self.state.read().await, |c| c.number.clone())
            .ok_or_else(|| zbus::fdo::Error::UnknownObject("call no longer exists".into()))?;
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        let reply = Telephony::new(&mut c).dial(telephony::DialParams { number }).await;
        let call = match reply {
            Ok(r) => r.call,
            Err(e) => {
                self.transition(&em, MM_CALL_TERMINATED).await;
                return Err(dbus_error(e));
            }
        };
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                rec.call_id = Some(call.id);
                rec.created_at = Instant::now();
            }
        }
        let next = match mm_call_state(call.state) {
            0 => 1, // DIALING until the framework reports progress
            s => s,
        };
        self.transition(&em, next).await;
        Ok(())
    }

    pub(crate) async fn accept(&self, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c).answer(telephony::AnswerParams {}).await.map_err(dbus_error)?;
        self.transition(&em, 4).await;
        Ok(())
    }

    pub(crate) async fn hangup(&self, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c).hang_up(telephony::HangUpParams {}).await.map_err(dbus_error)?;
        self.transition(&em, MM_CALL_TERMINATED).await;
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

    pub(crate) async fn send_dtmf(&self, dtmf: String) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c).send_dtmf(telephony::SendDtmfParams { digits: dtmf }).await.map_err(dbus_error)?;
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn state_changed_signal(emitter: &SignalEmitter<'_>, old: i32, new: i32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn dtmf_received(emitter: &SignalEmitter<'_>, dtmf: &str) -> zbus::Result<()>;
}

pub(crate) struct MmModemVoice {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl MmModemVoice {
    async fn answer(&self) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c).answer(telephony::AnswerParams {}).await.map_err(dbus_error)?;
        Ok(())
    }
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Voice")]
impl MmModemVoice {
    #[zbus(property)]
    pub(crate) async fn calls(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_calls.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| OwnedObjectPath::try_from(g.mm_calls[&id].path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    pub(crate) async fn emergency_only(&self) -> bool {
        !self.state.read().await.modem.sim_ready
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
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("missing 'number' property".into()))?;
        let (id, path) = {
            let mut g = self.state.write().await;
            g.next_mm_call_id += 1;
            let id = g.next_mm_call_id;
            let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
            g.mm_calls.insert(
                id,
                MmCallRecord {
                    path: path.clone(),
                    call_id: None,
                    number,
                    direction: 2,
                    state: 0,
                    state_reason: 0,
                    created_at: Instant::now(),
                    terminated_at: None,
                },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str()).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(path.as_str(), MmCall { id, state: self.state.clone(), fw: self.fw.clone() })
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
        let removed = {
            let mut g = self.state.write().await;
            let found = g.mm_calls.iter().find(|(_, c)| c.path == path.as_str()).map(|(k, _)| *k);
            found.and_then(|id| g.mm_calls.remove(&id)).is_some()
        };
        if removed {
            let _ = obj.remove::<MmCall, _>(path.as_str()).await;
            let _ = self.calls_changed(&em).await;
            let _ = Self::call_deleted(&em, path).await;
        }
        Ok(())
    }

    pub(crate) async fn hangup_all(&self, #[zbus(object_server)] obj: &zbus::ObjectServer) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c).hang_up(telephony::HangUpParams {}).await.map_err(dbus_error)?;
        let ended: Vec<(String, i32)> = {
            let mut g = self.state.write().await;
            g.mm_calls
                .values_mut()
                .filter(|r| r.state != MM_CALL_TERMINATED)
                .map(|r| {
                    let prev = r.state;
                    r.state = MM_CALL_TERMINATED;
                    r.state_reason = mm_call_state_reason(MM_CALL_TERMINATED);
                    (r.path.clone(), prev)
                })
                .collect()
        };
        for (p, prev) in ended {
            if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                let cem = iface.signal_emitter();
                let c = iface.get().await;
                let _ = c.state_changed(cem).await;
                let _ = c.state_reason_changed(cem).await;
                let _ = MmCall::state_changed_signal(cem, prev, MM_CALL_TERMINATED, 4).await;
            }
        }
        Ok(())
    }

    pub(crate) async fn hold_and_accept(&self) -> zbus::fdo::Result<()> {
        self.answer().await
    }

    pub(crate) async fn hangup_and_accept(&self) -> zbus::fdo::Result<()> {
        self.answer().await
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
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl MmSms {
    fn field<T>(&self, g: &ProjectionState, f: impl FnOnce(&MmSmsRecord) -> T) -> Option<T> {
        g.mm_sms.get(&self.id).map(f)
    }

    async fn set_state(&self, state: u32) {
        if let Some(rec) = self.state.write().await.mm_sms.get_mut(&self.id) {
            rec.state = state;
        }
    }
}

#[interface(name = "org.freedesktop.ModemManager1.Sms")]
impl MmSms {
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        self.field(&*self.state.read().await, |s| s.state).unwrap_or(0)
    }

    #[zbus(property)]
    pub(crate) async fn pdu_type(&self) -> u32 {
        self.field(&*self.state.read().await, |s| s.pdu_type).unwrap_or(2)
    }

    #[zbus(property)]
    pub(crate) async fn number(&self) -> String {
        self.field(&*self.state.read().await, |s| s.number.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn text(&self) -> String {
        self.field(&*self.state.read().await, |s| s.text.clone()).unwrap_or_default()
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
        self.field(&*self.state.read().await, |s| s.timestamp.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn discharge_timestamp(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    pub(crate) async fn delivery_state(&self) -> u32 {
        0x100 // UNKNOWN
    }

    #[zbus(property)]
    pub(crate) async fn storage(&self) -> u32 {
        2 // ME
    }

    pub(crate) async fn send(&self, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let (number, text) = self
            .field(&*self.state.read().await, |s| (s.number.clone(), s.text.clone()))
            .ok_or_else(|| zbus::fdo::Error::UnknownObject("message no longer exists".into()))?;
        self.set_state(4).await; // SENDING
        let _ = self.state_changed(&em).await;
        let res = async {
            let mut c = self.fw.connect().await?;
            Telephony::new(&mut c).send_sms(telephony::SendSmsParams { number, text }).await
        }
        .await;
        self.set_state(if res.is_ok() { 5 } else { 0 }).await; // SENT, UNKNOWN
        let _ = self.state_changed(&em).await;
        res.map(drop).map_err(dbus_error)
    }

    pub(crate) async fn store(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

pub(crate) struct MmModemMessaging {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Messaging")]
impl MmModemMessaging {
    #[zbus(property)]
    pub(crate) async fn messages(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_sms.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| OwnedObjectPath::try_from(g.mm_sms[&id].path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    pub(crate) async fn supported_storages(&self) -> Vec<u32> {
        vec![2]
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
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("missing 'number' property".into()))?;
        let text = extract_str_prop(&properties, "text").unwrap_or_default();
        let (id, path) = {
            let mut g = self.state.write().await;
            g.next_mm_sms_id += 1;
            let id = g.next_mm_sms_id;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            g.mm_sms.insert(
                id,
                MmSmsRecord { path: path.clone(), number, text, state: 0, pdu_type: 2, timestamp: String::new() },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str()).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(path.as_str(), MmSms { id, state: self.state.clone(), fw: self.fw.clone() })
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
        let removed = {
            let mut g = self.state.write().await;
            let found = g.mm_sms.iter().find(|(_, s)| s.path == path.as_str()).map(|(k, _)| *k);
            found.and_then(|id| g.mm_sms.remove(&id)).is_some()
        };
        if removed {
            let _ = obj.remove::<MmSms, _>(path.as_str()).await;
            let _ = self.messages_changed(&em).await;
            let _ = Self::deleted(&em, path).await;
        }
        Ok(())
    }

    pub(crate) async fn set_default_storage(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn added(emitter: &SignalEmitter<'_>, path: OwnedObjectPath, received: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn deleted(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct CallAudioDaemon {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl CallAudioDaemon {
    async fn set_call_audio(&self, muted: Option<bool>, speaker: Option<bool>) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Telephony::new(&mut c)
            .set_call_audio(telephony::SetCallAudioParams { muted, speaker })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }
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

    pub(crate) async fn select_mode(&self, mode: u32, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<bool> {
        if mode == 0 {
            self.set_call_audio(Some(false), Some(false)).await?;
        }
        {
            let mut g = self.state.write().await;
            g.call_audio_mode = mode;
            if mode == 0 {
                g.call_speaker_enabled = false;
                g.call_mic_muted = false;
            }
        }
        let _ = self.audio_mode_changed(&em).await;
        let _ = self.speaker_state_changed(&em).await;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }

    pub(crate) async fn enable_speaker(&self, enable: bool, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<bool> {
        self.set_call_audio(None, Some(enable)).await?;
        self.state.write().await.call_speaker_enabled = enable;
        let _ = self.speaker_state_changed(&em).await;
        Ok(true)
    }

    pub(crate) async fn mute_mic(&self, mute: bool, #[zbus(signal_emitter)] em: SignalEmitter<'_>) -> zbus::fdo::Result<bool> {
        self.set_call_audio(Some(mute), None).await?;
        self.state.write().await.call_mic_muted = mute;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }
}
