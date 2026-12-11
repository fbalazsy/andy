//! CLI for `omandy-continuity` (clipboard sync one-shot / daemon + Share Sheet ingest).

use andy_bridge::clipboard::{
    ClipboardSyncEngine, McpClipboardAdapter, WlClipboardAdapter,
};
use andy_bridge::share::{ShareInbox, SharePacket};
use std::env;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() {
    eprintln!(
        "omandy-continuity {} — Clipboard MIME sync & Android Share Sheet bridge for ARM64 phone
Usage:
  omandy-continuity clip-sync [--direction wayland-to-android|android-to-wayland] [--mcp <SOCK>]
  omandy-continuity share-ingest [--inbox <DIR>] < packet.json",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        usage();
        return ExitCode::from(2);
    };
    match cmd.as_str() {
        "clip-sync" => {
            let mut direction = "android-to-wayland".to_string();
            let mut mcp = PathBuf::from("/run/omandy/mcp.sock");
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--direction" => {
                        if let Some(v) = args.next() {
                            direction = v;
                        }
                    }
                    "--mcp" => {
                        if let Some(v) = args.next() {
                            mcp = PathBuf::from(v);
                        }
                    }
                    _ => {}
                }
            }
            let mut engine = ClipboardSyncEngine::default();
            let wl = WlClipboardAdapter;
            let android = McpClipboardAdapter::new(mcp);
            let res = match direction.as_str() {
                "wayland-to-android" => engine.sync_wayland_to_android(&wl, &android),
                _ => engine.sync_android_to_wayland(&android, &wl),
            };
            match res {
                Ok(dec) => {
                    println!("{dec:?}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("clip-sync failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "share-ingest" => {
            let home = env::var("HOME").unwrap_or_else(|_| "/home/omarchy".into());
            let mut inbox = PathBuf::from(home).join("Phone/Inbox");
            while let Some(a) = args.next() {
                if a == "--inbox" {
                    if let Some(v) = args.next() {
                        inbox = PathBuf::from(v);
                    }
                }
            }
            let mut raw = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut raw) {
                eprintln!("read stdin: {e}");
                return ExitCode::from(1);
            }
            let pkt: SharePacket = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("invalid SharePacket JSON: {e}");
                    return ExitCode::from(2);
                }
            };
            let store = ShareInbox::new(inbox, 64 * 1024 * 1024);
            match store.ingest(&pkt) {
                Ok(staged) => {
                    println!("{}", serde_json::to_string_pretty(&staged).unwrap());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("share-ingest failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        _ => {
            usage();
            ExitCode::from(2)
        }
    }
}
