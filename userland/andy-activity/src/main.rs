//! Daemon entrypoint for `omandy-agent-indicator` (`org.omandy.AgentActivity`).

use andy_activity::dbus_service::{
    watch_status_json_stream, AgentActivityState, IndicatorServiceHandle, McpRpcClient,
};
use andy_activity::mcp_watcher::run_mcp_watcher;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::{watch, RwLock};
use zbus::Connection;

#[tokio::main]
async fn main() -> ExitCode {
    let mut mcp_socket = PathBuf::from(
        env::var("OMANDY_MCP_SOCKET").unwrap_or_else(|_| "/run/omandy/mcp.sock".into()),
    );
    let mut bus_mode = env::var("OMANDY_DBUS_BUS").unwrap_or_else(|_| "session".into());
    let mut watch_mode = false;
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "watch-json" => {
                watch_mode = true;
            }
            "--mcp-socket" => {
                if let Some(v) = args.next() {
                    mcp_socket = PathBuf::from(v);
                }
            }
            "--bus" => {
                if let Some(v) = args.next() {
                    bus_mode = v;
                }
            }
            "-h" | "--help" => {
                eprintln!(
                    "omandy-agent-indicator {} — Live Agent Active D-Bus daemon & zero-fork watcher\nUsage:\n  omandy-agent-indicator [--mcp-socket PATH] [--bus session|system|ADDR]\n  omandy-agent-indicator watch-json [--bus session|system|ADDR]",
                    env!("CARGO_PKG_VERSION")
                );
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    let conn_res = match bus_mode.as_str() {
        "session" => Connection::session().await,
        "system" => Connection::system().await,
        addr => match zbus::connection::Builder::address(addr) {
            Ok(b) => b.build().await,
            Err(e) => {
                eprintln!("invalid D-Bus address '{addr}': {e}");
                return ExitCode::from(2);
            }
        },
    };
    let conn = match conn_res {
        Ok(c) => c,
        Err(e) => {
            eprintln!("D-Bus connect failed: {e}");
            return ExitCode::from(1);
        }
    };

    if watch_mode {
        if let Err(e) = watch_status_json_stream(&conn, None, |line| println!("{line}")).await {
            eprintln!("watch-json error: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    let state = Arc::new(RwLock::new(AgentActivityState::default()));
    let mcp = McpRpcClient::new(mcp_socket.clone());
    let handle = match IndicatorServiceHandle::register(conn, state.clone(), mcp, true).await {
        Ok(h) => Arc::new(h),
        Err(e) => {
            eprintln!("register org.omandy.AgentActivity failed: {e}");
            return ExitCode::from(1);
        }
    };

    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(run_mcp_watcher(mcp_socket, state, handle, rx));
    let _ = tokio::signal::ctrl_c().await;
    let _ = tx.send(true);
    let _ = task.await;
    ExitCode::SUCCESS
}
