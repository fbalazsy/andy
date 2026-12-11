//! `andy-share` — clipboard synchronisation, URI routing and share inbox.

use andy_share::clipboard::{ClipboardSyncEngine, FrameworkClipboard, WlClipboardAdapter};
use andy_share::router::{android_open_uri, classify_uri, RouteDecision, RouterConfig};
use andy_share::share::{ShareInbox, SharePacket};
use andy_varlink::apps::Apps;
use andy_varlink::Connection;
use std::env;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const USAGE: &str = "Usage:
  andy-share clip-sync [--direction wayland-to-android|android-to-wayland] [--socket PATH]
  andy-share share-ingest [--inbox DIR] < packet.json
  andy-share open [--dry-run] [--socket PATH] URI";

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "clip-sync" => clip_sync(&rest),
        "share-ingest" => share_ingest(&rest),
        "open" => open(&rest),
        "-h" | "--help" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn option(rest: &[String], name: &str) -> Option<String> {
    rest.iter().position(|a| a == name).and_then(|i| rest.get(i + 1)).cloned()
}

fn socket(rest: &[String]) -> PathBuf {
    option(rest, "--socket").map_or_else(|| PathBuf::from(andy_varlink::FRAMEWORK_SOCKET), PathBuf::from)
}

fn clip_sync(rest: &[String]) -> ExitCode {
    let android = match FrameworkClipboard::new(socket(rest)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("andy-share: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut engine = ClipboardSyncEngine::default();
    let res = match option(rest, "--direction").as_deref() {
        Some("wayland-to-android") => engine.sync_wayland_to_android(&WlClipboardAdapter, &android),
        None | Some("android-to-wayland") => engine.sync_android_to_wayland(&android, &WlClipboardAdapter),
        Some(other) => {
            eprintln!("andy-share: unknown direction '{other}'");
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(dec) => {
            println!("{dec:?}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy-share clip-sync: {e}");
            ExitCode::FAILURE
        }
    }
}

fn share_ingest(rest: &[String]) -> ExitCode {
    let inbox = option(rest, "--inbox").map_or_else(
        || PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/home/andy".into())).join("Phone/Inbox"),
        PathBuf::from,
    );
    let mut raw = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut raw) {
        eprintln!("andy-share: read stdin: {e}");
        return ExitCode::FAILURE;
    }
    let pkt: SharePacket = match serde_json::from_str(&raw) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("andy-share: invalid share packet: {e}");
            return ExitCode::from(2);
        }
    };
    match ShareInbox::new(inbox, 64 * 1024 * 1024).ingest(&pkt) {
        Ok(staged) => {
            println!("{}", serde_json::to_string_pretty(&staged).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("andy-share share-ingest: {e}");
            ExitCode::FAILURE
        }
    }
}

fn open(rest: &[String]) -> ExitCode {
    let dry_run = rest.iter().any(|a| a == "--dry-run");
    let mut skip = false;
    let target = rest.iter().find(|a| {
        if std::mem::take(&mut skip) {
            return false;
        }
        skip = a.as_str() == "--socket";
        !a.starts_with("--")
    });
    let Some(uri) = target else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let decision = match classify_uri(uri, &RouterConfig::default()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("andy-share open: {e}");
            return ExitCode::from(2);
        }
    };
    if dry_run {
        println!("{}", serde_json::to_string_pretty(&decision).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    if let Some(params) = android_open_uri(&decision) {
        let sock = socket(rest);
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("andy-share: tokio runtime: {e}");
                return ExitCode::FAILURE;
            }
        };
        let res = rt.block_on(async {
            let mut conn = Connection::connect(&sock).await?;
            Apps::new(&mut conn).open_uri(params).await
        });
        return match res {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("andy-share open: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let (bin, arg) = match &decision {
        RouteDecision::LinuxBrowser { browser_bin, url } => (browser_bin, url),
        RouteDecision::LinuxLocalFile { handler_bin, path } => (handler_bin, path),
        RouteDecision::AndroidIntent { .. } => unreachable!("handled above"),
    };
    match Command::new(bin).arg(arg).spawn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("andy-share open: {bin}: {e}");
            ExitCode::FAILURE
        }
    }
}
