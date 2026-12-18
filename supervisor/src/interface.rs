//! Types of the `org.andy.Supervisor` Varlink interface.
//!
//! Field names and JSON shapes follow spec/interfaces/org.andy.Supervisor.yaml
//! and the generated IDL in spec/generated/varlink/org.andy.Supervisor.varlink.
//! The supervisor is built for Android without an async runtime, so these
//! types mirror the generated `andy_varlink::supervisor` module instead of
//! depending on it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use crate::cgroup::ProcessClass;

pub const INTERFACE: &str = "org.andy.Supervisor";

/// IDL served by `org.varlink.service.GetInterfaceDescription`.
pub const DESCRIPTION: &str =
    include_str!("../../spec/generated/varlink/org.andy.Supervisor.varlink");

/// Fully qualified method names.
pub mod methods {
    pub const GET_STATUS: &str = "org.andy.Supervisor.GetStatus";
    pub const SET_FOCUS: &str = "org.andy.Supervisor.SetFocus";
    pub const SET_SCREEN: &str = "org.andy.Supervisor.SetScreen";
    pub const SET_DNS: &str = "org.andy.Supervisor.SetDns";
    pub const LAUNCH: &str = "org.andy.Supervisor.Launch";
    pub const ENSURE_SESSION: &str = "org.andy.Supervisor.EnsureSession";
    pub const BOOTSTRAP: &str = "org.andy.Supervisor.Bootstrap";
    pub const SHUTDOWN: &str = "org.andy.Supervisor.Shutdown";
    pub const EXEC_PRIVILEGED: &str = "org.andy.Supervisor.ExecPrivileged";
    pub const SET_PROCESS_CLASS: &str = "org.andy.Supervisor.SetProcessClass";

    pub const ALL: [&str; 10] = [
        GET_STATUS,
        SET_FOCUS,
        SET_SCREEN,
        SET_DNS,
        LAUNCH,
        ENSURE_SESSION,
        BOOTSTRAP,
        SHUTDOWN,
        EXEC_PRIVILEGED,
        SET_PROCESS_CLASS,
    ];
}

/// Fully qualified error names.
pub mod errors {
    pub const ROOTFS_MISSING: &str = "org.andy.Supervisor.RootfsMissing";
    pub const INVALID_DNS: &str = "org.andy.Supervisor.InvalidDns";
    pub const PERMISSION_DENIED: &str = "org.andy.Supervisor.PermissionDenied";
    pub const SYSTEM_ERROR: &str = "org.andy.Supervisor.SystemError";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub rootfs: String,
    #[serde(rename = "rootfsReady")]
    pub rootfs_ready: bool,
    pub focused: bool,
    #[serde(rename = "screenOff")]
    pub screen_off: bool,
    #[serde(rename = "guiFrozen")]
    pub gui_frozen: bool,
    #[serde(rename = "backgroundFrozen")]
    pub background_frozen: bool,
    pub uid: i64,
    pub gid: i64,
    #[serde(rename = "supplementaryGids", default)]
    pub supplementary_gids: Vec<i64>,
    #[serde(rename = "dnsServers", default)]
    pub dns_servers: Vec<String>,
    pub children: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub class: ProcessClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub pid: i64,
    pub name: String,
    pub class: ProcessClass,
    pub cgroup: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetFocusParams {
    pub focused: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetProcessClassParams {
    pub class: ProcessClass,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetScreenParams {
    #[serde(rename = "screenOn")]
    pub screen_on: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetDnsParams {
    #[serde(default)]
    pub servers: Vec<String>,
    #[serde(default)]
    pub search: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LaunchParams {
    pub spec: LaunchSpec,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BootstrapParams {
    #[serde(default)]
    pub tarball: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecPrivilegedParams {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(rename = "nonInteractive", default)]
    pub non_interactive: Option<bool>,
    #[serde(rename = "invalidateCache", default)]
    pub invalidate_cache: Option<bool>,
    #[serde(default)]
    pub credential: Option<String>,
}
