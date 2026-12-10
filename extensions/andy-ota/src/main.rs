//! CLI entrypoint for `omandy-ota` (manifest inspection & update_engine header preview).

use andy_ota::manifest::SignedOtaBundle;
use std::env;
use std::fs;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("headers") => {
            let Some(path) = args.next() else {
                eprintln!("Usage: omandy-ota headers <SIGNED_BUNDLE.json>");
                return ExitCode::from(2);
            };
            let raw = match fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read {path}: {e}");
                    return ExitCode::from(1);
                }
            };
            let bundle: SignedOtaBundle = match serde_json::from_str(&raw) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("parse bundle: {e}");
                    return ExitCode::from(1);
                }
            };
            for h in bundle.manifest.update_engine_headers(true) {
                println!("{h}");
            }
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("omandy-ota {} — Signed wireless A/B OTA tool for ARM64 phone\nUsage: omandy-ota headers <BUNDLE.json>", env!("CARGO_PKG_VERSION"));
            ExitCode::from(2)
        }
    }
}
