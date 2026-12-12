//! `andy-audit` — prints and verifies the framework audit log.

use andy_audit::chain;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "Usage: andy-audit [--socket PATH] [--limit N] [--json] {tail|verify}";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut socket = PathBuf::from(andy_varlink::FRAMEWORK_SOCKET);
    let mut limit = 50u32;
    let mut json = false;
    let mut cmd = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => match args.next() {
                Some(v) => socket = v.into(),
                None => return usage(),
            },
            "--limit" => match args.next().and_then(|v| v.parse().ok()) {
                Some(v) => limit = v,
                None => return usage(),
            },
            "--json" => json = true,
            "tail" | "verify" if cmd.is_none() => cmd = Some(a),
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => return usage(),
        }
    }
    let Some(cmd) = cmd else { return usage() };

    let entries = match andy_audit::tail(&socket, limit).await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("andy-audit: {}: {e}", socket.display());
            return ExitCode::FAILURE;
        }
    };
    let report = chain::verify(&entries);
    if cmd == "tail" {
        if json {
            println!("{}", serde_json::json!({ "entries": entries, "report": report }));
        } else {
            for e in &entries {
                println!("{:>8} {:>16} {:<24} {:<40} {}", e.seq, e.timestamp_usec, e.caller, e.method, e.result);
            }
        }
    } else if json {
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else if report.valid {
        println!("chain valid ({} entries{})", report.checked, if report.anchored { ", anchored" } else { "" });
    } else {
        println!("chain broken at seq {}: {}", report.broken_at_seq.unwrap_or(-1), report.reason.as_deref().unwrap_or(""));
    }
    if report.valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
