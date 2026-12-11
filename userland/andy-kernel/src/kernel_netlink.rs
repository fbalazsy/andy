//! Zero-polling Linux Generic Netlink (`NETLINK_GENERIC` -> `"thermal"`, `CONFIG_THERMAL_NETLINK=y`)
//! packet parser & low-latency `FQ_CODEL` socket tuner (`TCP_NODELAY`, `TCP_QUICKACK`, `SO_PRIORITY`).

use serde::{Deserialize, Serialize};
use std::io;
use std::mem;
use std::os::fd::RawFd;

// Linux UAPI `include/uapi/linux/thermal.h`
pub const THERMAL_GENL_FAMILY_NAME: &str = "thermal";
pub const THERMAL_GENL_EVENT_GROUP_NAME: &str = "event";
pub const THERMAL_GENL_EVENT_TZ_TRIP_UP: u8 = 4;
pub const THERMAL_GENL_EVENT_TZ_TRIP_DOWN: u8 = 5;
pub const THERMAL_GENL_ATTR_TZ_ID: u16 = 1;
pub const THERMAL_GENL_ATTR_TZ_TEMP: u16 = 2;
pub const THERMAL_GENL_ATTR_TZ_TRIP_ID: u16 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GenlMsgHdr {
    pub cmd: u8,
    pub version: u8,
    pub reserved: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThermalTripEvent {
    pub kind: &'static str,
    pub zone_id: u32,
    pub trip_id: u32,
    pub temp_mc: i32,
}

/// Parses a raw Generic Netlink (`genlmsghdr` + `nlattr` stream) thermal event payload
/// emitted by Linux `CONFIG_THERMAL_NETLINK=y` (zero `/sys/class/thermal` polling!).
pub fn parse_thermal_genl_payload(payload: &[u8]) -> Option<ThermalTripEvent> {
    if payload.len() < mem::size_of::<GenlMsgHdr>() {
        return None;
    }
    let cmd = payload[0];
    let kind = match cmd {
        THERMAL_GENL_EVENT_TZ_TRIP_UP => "trip_up",
        THERMAL_GENL_EVENT_TZ_TRIP_DOWN => "trip_down",
        _ => return None,
    };

    let mut zone_id = 0u32;
    let mut trip_id = 0u32;
    let mut temp_mc = 0i32;

    let mut offset = 4usize; // sizeof(genlmsghdr)
    while offset + 4 <= payload.len() {
        let nla_len = u16::from_ne_bytes([payload[offset], payload[offset + 1]]) as usize;
        let nla_type = u16::from_ne_bytes([payload[offset + 2], payload[offset + 3]]) & 0x3fff;
        if nla_len < 4 || offset + nla_len > payload.len() {
            break;
        }
        let val = &payload[offset + 4..offset + nla_len];
        if val.len() >= 4 {
            let v32 = u32::from_ne_bytes([val[0], val[1], val[2], val[3]]);
            match nla_type {
                THERMAL_GENL_ATTR_TZ_ID => zone_id = v32,
                THERMAL_GENL_ATTR_TZ_TRIP_ID => trip_id = v32,
                THERMAL_GENL_ATTR_TZ_TEMP => temp_mc = v32 as i32,
                _ => {}
            }
        }
        // Netlink attributes are 4-byte aligned (`NLA_ALIGN`).
        offset += (nla_len + 3) & !3;
    }

    Some(ThermalTripEvent {
        kind,
        zone_id,
        trip_id,
        temp_mc,
    })
}

/// Encodes a `THERMAL_GENL_EVENT_TZ_TRIP_*` payload (used in offline tests & mocks).
pub fn encode_thermal_genl_payload(cmd: u8, zone_id: u32, trip_id: u32, temp_mc: i32) -> Vec<u8> {
    let mut buf = vec![cmd, 1u8, 0u8, 0u8]; // genlmsghdr
    for (attr_type, val) in [
        (THERMAL_GENL_ATTR_TZ_ID, zone_id),
        (THERMAL_GENL_ATTR_TZ_TRIP_ID, trip_id),
        (THERMAL_GENL_ATTR_TZ_TEMP, temp_mc as u32),
    ] {
        buf.extend_from_slice(&8u16.to_ne_bytes());
        buf.extend_from_slice(&attr_type.to_ne_bytes());
        buf.extend_from_slice(&val.to_ne_bytes());
    }
    buf
}

/// Applies real low-latency TCP/mesh socket options compatible with `CONFIG_NET_SCH_FQ_CODEL=y`:
/// `TCP_NODELAY=1`, `TCP_QUICKACK=1`, `SO_PRIORITY=6` (interactive class), `IP_TOS=IPTOS_LOWDELAY`.
pub fn tune_interactive_tcp_socket(fd: RawFd) -> io::Result<()> {
    let one: libc::c_int = 1;
    let prio: libc::c_int = 6;
    let tos: libc::c_int = 0x10; // IPTOS_LOWDELAY

    unsafe {
        if libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &one as *const _ as *const libc::c_void,
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            &one as *const _ as *const libc::c_void,
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            &prio as *const _ as *const libc::c_void,
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_TOS,
            &tos as *const _ as *const libc::c_void,
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok(())
}
