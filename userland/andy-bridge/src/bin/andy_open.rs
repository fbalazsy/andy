//! `omandy-open` — drop-in `xdg-open` smart router for reference ARM64 phone.

use andy_bridge::router::{classify_uri, to_android_mcp_call, RouteDecision, RouterConfig};
use serde_json::json;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let mut dry_run = false;
    let mut mcp = PathBuf::from(
        env::var("OMANDY_MCP_SOCKET").unwrap_or_else(|_| "/run/omandy/mcp.sock".into()),
    );
    let mut target: Option<String> = None;

    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dry-run" => dry_run = true,
            "--mcp" => {
                if let Some(v) = args.next() {
                    mcp = PathBuf::from(v);
                }
            }
            "-h" | "--help" => {
                eprintln!("Usage: omandy-open [--dry-run] [--mcp <SOCK>] <URI_OR_PATH>");
                return ExitCode::SUCCESS;
            }
            other => {
                target = Some(other.to_string());
            }
        }
    }

    let Some(uri) = target else {
        eprintln!("omandy-open: missing URI or path");
        return ExitCode::from(2);
    };

    let cfg = RouterConfig::default();
    let decision = match classify_uri(&uri, &cfg) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("omandy-open: {e}");
            return ExitCode::from(2);
        }
    };

    if dry_run {
        println!("{}", serde_json::to_string_pretty(&decision).unwrap());
        return ExitCode::SUCCESS;
    }

    if let Some((tool, tool_args)) = to_android_mcp_call(&decision) {
        match send_mcp_call(&mcp, tool, tool_args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("omandy-open Android dispatch failed: {e}");
                ExitCode::from(1)
            }
        }
    } else {
        let (bin, arg) = match &decision {
            RouteDecision::LinuxBrowser { browser_bin, url } => (browser_bin, url),
            RouteDecision::LinuxLocalFile { handler_bin, path } => (handler_bin, path),
            _ => unreachable!(),
        };
        match Command::new(bin).arg(arg).spawn() {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("omandy-open failed to launch {bin}: {e}");
                ExitCode::from(1)
            }
        }
    }
}

fn send_mcp_call(sock: &PathBuf, tool: &str, arguments: serde_json::Value) -> Result<(), String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| format!("connect {}: {e}", sock.display()))?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    });
    stream
        .write_all(format!("{req}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.is_empty() {
        return Err("empty response from MCP".into());
    }
    Ok(())
}
