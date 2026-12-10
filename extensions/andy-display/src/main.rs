//! CLI inspection / simulation helper for `omandy-desktop-windows`.

use andy_display::guard::{WindowEmbedRequest, WindowEmbeddingGuard};
use andy_display::multi_output::MultiOutputManager;
use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        eprintln!(
            "Usage:\n  omandy-desktop-windows check-embed <PACKAGE> [--flag-secure]\n  omandy-desktop-windows plan-4k <DISPLAY_ID> [WIDTH] [HEIGHT] [HZ]"
        );
        return ExitCode::from(2);
    };
    match cmd.as_str() {
        "check-embed" => {
            let Some(pkg) = args.next() else {
                eprintln!("missing <PACKAGE>");
                return ExitCode::from(2);
            };
            let flag_secure = args.any(|a| a == "--flag-secure");
            let guard = WindowEmbeddingGuard::new();
            let dec = guard.evaluate(&WindowEmbedRequest {
                package_name: pkg,
                is_flag_secure: flag_secure,
                is_biometric_or_keyguard: false,
                is_active_voice_call: false,
            });
            println!("{}", serde_json::to_string_pretty(&dec).unwrap());
            ExitCode::SUCCESS
        }
        "plan-4k" => {
            let id: i32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(2);
            let w: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(3840);
            let h: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(2160);
            let hz: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(60);
            let mut mgr = MultiOutputManager::new_default();
            match mgr.attach_external_display(id, w, h, hz * 1000) {
                Ok(_) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&mgr.hyprctl_reconcile_commands()).unwrap()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("plan-4k failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        _ => ExitCode::from(2),
    }
}
