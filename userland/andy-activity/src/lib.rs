//! Live "Agent Active" indicator, 1-tap kill switch, and hash-chained audit viewer
//! D-Bus service (`org.omandy.AgentActivity`) for `omamobile-shell` on `refphone`.

pub mod audit_chain;
pub mod dbus_service;
pub mod mcp_watcher;
