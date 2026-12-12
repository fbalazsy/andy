//! Biometric confirmation for `sudo` (PAM), polkit and `ssh-agent` signatures.
//!
//! Every privileged elevation or SSH signature generates a fresh challenge
//! bound to the request, asks the user to confirm it with
//! `org.andy.Auth.Confirm` (Android BiometricPrompt with a hardware-backed
//! key) and verifies the returned P-256 signature locally against the pinned
//! device key.

pub mod client;
pub mod pam_polkit;
pub mod protocol;
pub mod ssh_agent;
pub mod verify;

pub use client::{AuthClient, Confirmation};
pub use pam_polkit::{AuthRequest, AuthService, PamPolkitAuthenticator};
pub use protocol::{canonical_arguments, sha256_hex, Challenge};
pub use ssh_agent::{SshAgentProxy, SshAgentProxyConfig};
pub use verify::{ApprovalError, TeeApprovalVerifier};

fn auth_cli_usage() {
    eprintln!(
        "andy-auth {} — biometric confirmation (org.andy.Auth) for sudo, polkit, ssh-agent, and challenge verification
Usage:
  andy-auth challenge [--service <SVC>] [--payload <JSON>] [--ttl <SECS>]
  andy-auth verify --pubkey <PATH> --challenge <ENCODED> --signature <B64> [--public-key <B64>]
  andy-auth pam --pubkey <PATH> [--socket <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  andy-auth polkit --pubkey <PATH> --action <ID> [--socket <SOCK>] [--user <U>] [--command <CMD>] [--timeout-secs <N>]
  andy-auth ssh-proxy --pubkey <PATH> --listen <SOCK> --upstream <SOCK> [--socket <SOCK>] [--user <U>] [--timeout-secs <N>]",
        env!("CARGO_PKG_VERSION")
    );
}

/// Shared CLI entrypoint for standalone `andy-tee` and the unified `andy auth` / `andy-auth` / `andy-tee` applet.
pub fn run_cli(args: &[String]) -> std::process::ExitCode {
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let Some(sub) = args.first().map(String::as_str) else {
        auth_cli_usage();
        return ExitCode::from(2);
    };
    if matches!(sub, "-h" | "--help") {
        auth_cli_usage();
        return ExitCode::SUCCESS;
    }

    let rest = &args[1..];
    if sub == "challenge" {
        let mut service = "org.andy.auth".to_string();
        let mut payload_raw = "{}".to_string();
        let mut ttl_sec: i64 = 60;
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--service" if i + 1 < rest.len() => {
                    service = rest[i + 1].clone();
                    i += 2;
                }
                "--payload" if i + 1 < rest.len() => {
                    payload_raw = rest[i + 1].clone();
                    i += 2;
                }
                "--ttl" if i + 1 < rest.len() => {
                    ttl_sec = rest[i + 1].parse().unwrap_or(60).max(1);
                    i += 2;
                }
                "-h" | "--help" => {
                    auth_cli_usage();
                    return ExitCode::SUCCESS;
                }
                other => {
                    eprintln!("andy-auth challenge: unknown option '{other}'");
                    return ExitCode::from(2);
                }
            }
        }
        let canonical = match serde_json::from_str::<serde_json::Value>(&payload_raw) {
            Ok(v) => canonical_arguments(&v),
            Err(_) => payload_raw,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let ch = Challenge::new(&service, &canonical, now, ttl_sec);
        let out = serde_json::json!({
            "nonce": ch.nonce,
            "service": ch.service,
            "payload_sha256": ch.payload_sha256,
            "expires_at_epoch_sec": ch.expires_at_epoch_sec,
            "challenge": ch.encode(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return ExitCode::SUCCESS;
    }

    if sub == "verify" {
        let mut pubkey_path: Option<PathBuf> = env::var("ANDY_TEE_PUBKEY").ok().map(PathBuf::from);
        let mut challenge_str: Option<String> = None;
        let mut signature_b64: Option<String> = None;
        let mut public_key_b64: Option<String> = None;
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--pubkey" if i + 1 < rest.len() => {
                    pubkey_path = Some(PathBuf::from(&rest[i + 1]));
                    i += 2;
                }
                "--challenge" if i + 1 < rest.len() => {
                    challenge_str = Some(rest[i + 1].clone());
                    i += 2;
                }
                "--signature" if i + 1 < rest.len() => {
                    signature_b64 = Some(rest[i + 1].clone());
                    i += 2;
                }
                "--public-key" if i + 1 < rest.len() => {
                    public_key_b64 = Some(rest[i + 1].clone());
                    i += 2;
                }
                "-h" | "--help" => {
                    auth_cli_usage();
                    return ExitCode::SUCCESS;
                }
                other => {
                    eprintln!("andy-auth verify: unknown option '{other}'");
                    return ExitCode::from(2);
                }
            }
        }
        let (Some(pk_path), Some(ch_raw), Some(sig_b64)) =
            (pubkey_path, challenge_str, signature_b64)
        else {
            eprintln!("Usage: andy-auth verify --pubkey <PATH> --challenge <ENCODED> --signature <B64> [--public-key <B64>]");
            return ExitCode::from(2);
        };
        let pk_str = match fs::read_to_string(&pk_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("andy-auth: failed to read pubkey {}: {e}", pk_path.display());
                return ExitCode::from(1);
            }
        };
        let verifier = match TeeApprovalVerifier::from_spki_pem_or_b64(&pk_str) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("andy-auth: {e}");
                return ExitCode::from(1);
            }
        };
        let challenge = match Challenge::decode(&ch_raw) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("andy-auth: {e}");
                return ExitCode::from(2);
            }
        };
        let confirmation = Confirmation {
            signature: sig_b64,
            public_key: public_key_b64.unwrap_or_else(|| verifier.spki_b64().to_string()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        return match verifier.verify_and_consume(&challenge, &confirmation, now) {
            Ok(()) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "verified": true,
                        "nonce": challenge.nonce,
                        "service": challenge.service,
                    })
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("andy-auth verify failed: {e}");
                ExitCode::from(1)
            }
        };
    }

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

    let mut idx = 0;
    while idx < rest.len() {
        match rest[idx].as_str() {
            "--socket" if idx + 1 < rest.len() => {
                socket = PathBuf::from(&rest[idx + 1]);
                idx += 2;
            }
            "--pubkey" if idx + 1 < rest.len() => {
                pubkey_path = Some(PathBuf::from(&rest[idx + 1]));
                idx += 2;
            }
            "--user" if idx + 1 < rest.len() => {
                user = rest[idx + 1].clone();
                idx += 2;
            }
            "--command" if idx + 1 < rest.len() => {
                command = rest[idx + 1].clone();
                idx += 2;
            }
            "--action" if idx + 1 < rest.len() => {
                action = rest[idx + 1].clone();
                idx += 2;
            }
            "--tty" if idx + 1 < rest.len() => {
                tty = rest[idx + 1].clone();
                idx += 2;
            }
            "--timeout-secs" if idx + 1 < rest.len() => {
                timeout_secs = rest[idx + 1].parse().unwrap_or(60);
                idx += 2;
            }
            "--listen" if idx + 1 < rest.len() => {
                listen = PathBuf::from(&rest[idx + 1]);
                idx += 2;
            }
            "--upstream" if idx + 1 < rest.len() => {
                upstream = PathBuf::from(&rest[idx + 1]);
                idx += 2;
            }
            "-h" | "--help" => {
                auth_cli_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown option: {other}");
                auth_cli_usage();
                return ExitCode::from(2);
            }
        }
    }

    let Some(pk_path) = pubkey_path else {
        eprintln!("andy-auth: --pubkey <PATH> (or ANDY_TEE_PUBKEY) is required");
        return ExitCode::from(2);
    };
    let pk_str = match fs::read_to_string(&pk_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("andy-auth: failed to read pubkey {}: {e}", pk_path.display());
            return ExitCode::from(1);
        }
    };
    let verifier = match TeeApprovalVerifier::from_spki_pem_or_b64(&pk_str) {
        Ok(v) => Arc::new(v),
        Err(e) => {
            eprintln!("andy-auth: {e}");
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

    match sub {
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
                    eprintln!("andy-auth: approved (challenge {cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-auth: {e}");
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
                    eprintln!("andy-auth: approved (challenge {cid})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("andy-auth: {e}");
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
                eprintln!("andy-auth ssh-proxy error: {e}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        _ => {
            auth_cli_usage();
            ExitCode::from(2)
        }
    }
}
