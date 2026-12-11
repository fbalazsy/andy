//! `andyd` — Unified Single-Process Zero-Polling Substrate Daemon.
//!
//! Consolidates ALL background `andy` services into ONE fat-LTO ARM64 process:
//! - ONE Tokio runtime with `PR_SET_TIMERSLACK = 50 ms` (deep SoC C-states)
//! - ONE `zbus::Connection` exporting `org.andy.{Daemon,Audit,Theme,PocketPc,Mesh}`
//!   plus freedesktop D-Bus projections (`UPower`, `NetworkManager`, `BlueZ`,
//!   `ModemManager1`, `CallAudio`, `SensorProxy`, `Notifications`, `login1`)
//! - ONE live Ed25519 `MeshPeerServer` sharing `Arc<RwLock<MeshFabric>>` directly
//! - ONE `AndyFramework` Varlink endpoint (`/run/andy/org.andy.Framework`).

pub mod daemon;
pub mod dbus_hub;
pub mod framework;
pub mod projections;
