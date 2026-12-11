//! CLI entrypoint for `omandy-tee-auth`:
//!   - `omandy-tee-auth pam ...` (drop-in `pam_exec.so` helper for `sudo`)
//!   - `omandy-tee-auth polkit ...` (polkit authorization helper)
//!   - `omandy-tee-auth ssh-proxy ...` (TEE-gated OpenSSH `ssh-agent` proxy)

use andy_tee::{
    AuthRequest, AuthService, McpApprovalClient, PamPolkitAuthenticator, SshAgentProxy,
    SshAgentProxyConfig, TeeApprovalVerifier,
};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn usage() {
    eprintln!(
        "omandy-tee-auth {} — Hardware TEE fingerprint authenticator for Linux sudo/polkit/ssh-agent
Usage:
  omandy-tee-auth pam --pubkey <PATH> [--mcp <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  omandy-tee-auth polkit --pubkey <PATH> --action <ID> [--mcp <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  omandy-tee-auth ssh-proxy --pubkey <PATH> --listen <SOCK> --upstream <SOCK> [--mcp <SOCK>] [--user <U>] [--timeout-secs <N>]",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(sub) = args.next() else {
        usage();
        return ExitCode::from(2);
    };

    let mut mcp = PathBuf::from(
        env::var("OMANDY_MCP_SOCKET").unwrap_or_else(|_| "/run/omandy/mcp.sock".into()),
    );
    let mut pubkey_path: Option<PathBuf> = env::var("OMANDY_TEE_PUBKEY").ok().map(PathBuf::from);
    let mut user = env::var("PAM_USER")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "omarchy".into());
    let mut command = env::var("SUDO_COMMAND").unwrap_or_else(|_| "privileged-command".into());
    let mut action = "org.omandy.sudo".to_string();
    let mut tty = env::var("PAM_TTY").unwrap_or_else(|_| "tty".into());
    let mut timeout_secs: u64 = 60;
    let mut listen = PathBuf::from("/run/omandy/ssh-agent.sock");
    let mut upstream = PathBuf::from(
        env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| "/run/user/1000/ssh-agent.sock".into()),
    );

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--mcp" => {
                if let Some(v) = args.next() {
                    mcp = PathBuf::from(v);
                }
            }
            "--pubkey" => {
                if let Some(v) = args.next() {
                    pubkey_path = Some(PathBuf::from(v));
                }
            }
            "--user" => {
                if let Some(v) = args.next() {
                    user = v;
                }
            }
            "--command" => {
                if let Some(v) = args.next() {
                    command = v;
                }
            }
            "--action" => {
                if let Some(v) = args.next() {
                    action = v;
                }
            }
            "--tty" => {
                if let Some(v) = args.next() {
                    tty = v;
                }
            }
            "--timeout-secs" => {
                if let Some(v) = args.next() {
                    timeout_secs = v.parse().unwrap_or(60);
                }
            }
            "--listen" => {
                if let Some(v) = args.next() {
                    listen = PathBuf::from(v);
                }
            }
            "--upstream" => {
                if let Some(v) = args.next() {
                    upstream = PathBuf::from(v);
                }
            }
            "-h" | "--help" => {
                usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown option: {other}");
                usage();
                return ExitCode::from(2);
            }
        }
    }

    let Some(pk_path) = pubkey_path else {
        eprintln!("omandy-tee-auth: --pubkey <PATH> (or OMANDY_TEE_PUBKEY) is required");
        return ExitCode::from(2);
    };
    let pk_str = match fs::read_to_string(&pk_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("omandy-tee-auth: failed to read pubkey {}: {e}", pk_path.display());
            return ExitCode::from(1);
        }
    };
    let verifier = match TeeApprovalVerifier::from_spki_pem_or_b64(&pk_str) {
        Ok(v) => Arc::new(v),
        Err(e) => {
            eprintln!("omandy-tee-auth: {e}");
            return ExitCode::from(1);
        }
    };
    let client = Arc::new(McpApprovalClient::new(mcp, Duration::from_secs(timeout_secs)));
    let authenticator = Arc::new(PamPolkitAuthenticator::new(client, verifier));

    let nonce = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    match sub.as_str() {
        "pam" => {
            let req = AuthRequest {
                service: AuthService::Sudo,
                user,
                action: "sudo.exec".into(),
                command,
                pid: std::process::id(),
                tty,
                nonce,
            };
            match authenticator.authorize(&req) {
                Ok(cid) => {
                    eprintln!("omandy-tee-auth: approved (challenge={cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("omandy-tee-auth: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "polkit" => {
            let req = AuthRequest {
                service: AuthService::Polkit,
                user,
                action,
                command,
                pid: std::process::id(),
                tty,
                nonce,
            };
            match authenticator.authorize(&req) {
                Ok(cid) => {
                    eprintln!("omandy-tee-auth: approved (challenge={cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("omandy-tee-auth: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "ssh-proxy" => {
            let proxy = SshAgentProxy::new(
                SshAgentProxyConfig {
                    listen_socket: listen,
                    upstream_socket: upstream,
                    user,
                },
                authenticator,
            );
            if let Err(e) = proxy.run() {
                eprintln!("omandy-tee-auth ssh-proxy error: {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        _ => {
            usage();
            ExitCode::from(2)
        }
    }
}
