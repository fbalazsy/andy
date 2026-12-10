//! `andyd` — Unified Single-Process Zero-Polling Substrate Daemon.
//!
//! Consolidates ALL background `andy` services into ONE fat-LTO ARM64 process:
//! - ONE Tokio runtime with `PR_SET_TIMERSLACK = 50 ms` (deep SoC C-states)
//! - ONE `zbus::Connection` exporting `org.andy.{Daemon,Activity,Theme,PocketPc,Mesh}`
//! - ONE live Ed25519 `MeshPeerServer` sharing `Arc<RwLock<MeshFabric>>` directly (0 inter-daemon IPC!)
//! - ONE live `AndyAgentCore` (`/run/andy/mcp.sock` with fallback `/run/omandy/mcp.sock`) RPC channel.

pub mod daemon;
pub mod dbus_hub;
pub mod fdo_bridge;
