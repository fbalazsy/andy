//! `andy-tee`:
//!   - `andy-tee pam ...` (`pam_exec.so` helper for `sudo`)
//!   - `andy-tee polkit ...` (polkit authorization helper)
//!   - `andy-tee ssh-proxy ...` (confirmation-gated `ssh-agent` proxy)

use andy_tee::{
    AuthClient, AuthRequest, AuthService, PamPolkitAuthenticator, SshAgentProxy,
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
        "andy-tee {} — biometric confirmation for sudo, polkit and ssh-agent
Usage:
  andy-tee pam --pubkey <PATH> [--socket <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  andy-tee polkit --pubkey <PATH> --action <ID> [--socket <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  andy-tee ssh-proxy --pubkey <PATH> --listen <SOCK> --upstream <SOCK> [--socket <SOCK>] [--user <U>] [--timeout-secs <N>]",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(sub) = args.next() else {
        usage();
        return ExitCode::from(2);
    };

    let mut socket = PathBuf::from(andy_varlink::FRAMEWORK_SOCKET);
    let mut pubkey_path: Option<PathBuf> = env::var("ANDY_TEE_PUBKEY").ok().map(PathBuf::from);
    let mut user = env::var("PAM_USER")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "andy".into());
    let mut command = env::var("SUDO_COMMAND").unwrap_or_else(|_| "privileged-command".into());
    let mut action = "org.andy.sudo".to_string();
    let mut tty = env::var("PAM_TTY").unwrap_or_else(|_| "tty".into());
    let mut timeout_secs: u64 = 60;
    let mut listen = PathBuf::from("/run/andy/ssh-agent.sock");
    let mut upstream = PathBuf::from(
        env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| "/run/user/1000/ssh-agent.sock".into()),
    );

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--socket" => {
                if let Some(v) = args.next() {
                    socket = PathBuf::from(v);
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
        eprintln!("andy-tee: --pubkey <PATH> (or ANDY_TEE_PUBKEY) is required");
        return ExitCode::from(2);
    };
    let pk_str = match fs::read_to_string(&pk_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("andy-tee: failed to read pubkey {}: {e}", pk_path.display());
            return ExitCode::from(1);
        }
    };
    let verifier = match TeeApprovalVerifier::from_spki_pem_or_b64(&pk_str) {
        Ok(v) => Arc::new(v),
        Err(e) => {
            eprintln!("andy-tee: {e}");
            return ExitCode::from(1);
        }
    };
    let client = Arc::new(AuthClient::new(socket, Duration::from_secs(timeout_secs)));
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
                    eprintln!("andy-tee: approved (challenge {cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-tee: {e}");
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
                    eprintln!("andy-tee: approved (challenge {cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-tee: {e}");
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
                eprintln!("andy-tee ssh-proxy error: {e}");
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
