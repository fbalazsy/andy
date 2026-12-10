use andy_tee::protocol::{canonical_arguments, sha256_hex, ApprovalChallenge};
use andy_tee::ssh_agent::{
    encode_ssh_string, read_agent_packet, write_agent_packet, SSH_AGENTC_REQUEST_IDENTITIES,
    SSH_AGENTC_SIGN_REQUEST, SSH_AGENT_FAILURE, SSH_AGENT_IDENTITIES_ANSWER,
    SSH_AGENT_SIGN_RESPONSE,
};
use andy_tee::verify::sign_challenge_der;
use andy_tee::{
    ApprovalError, AuthRequest, AuthService, McpApprovalClient, PamPolkitAuthenticator,
    SshAgentProxy, SshAgentProxyConfig, TeeApprovalVerifier,
};
use p256::ecdsa::SigningKey;
use p256::pkcs8::EncodePublicKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

#[derive(Clone, Copy)]
enum MockBehavior {
    ApproveInline,
    ApproveTwoStep,
    DenyUser,
    TamperSignature,
    WrongPayloadHash,
    ExpiredChallenge,
    TimeoutHang,
}

fn spawn_mock_agent_core(
    sock_path: &Path,
    signing_key: SigningKey,
    behavior: MockBehavior,
) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(sock_path).expect("bind mock mcp socket");
    listener.set_nonblocking(true).expect("set nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();

    let handle = thread::spawn(move || {
        let mut last_challenge: Option<ApprovalChallenge> = None;
        while !stop_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let tool_name = req
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let args = req
                        .pointer("/params/arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));

                    if matches!(behavior, MockBehavior::TimeoutHang) {
                        thread::sleep(Duration::from_millis(600));
                        continue;
                    }

                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as i64;

                    let resp = match tool_name {
                        "phone.approval.request" => {
                            let target_tool =
                                args.get("tool").and_then(Value::as_str).unwrap_or("");
                            let target_args =
                                args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                            let summary =
                                args.get("summary").and_then(Value::as_str).unwrap_or("");
                            let mut payload_hash = sha256_hex(&canonical_arguments(&target_args));
                            if matches!(behavior, MockBehavior::WrongPayloadHash) {
                                payload_hash = sha256_hex("tampered-command");
                            }
                            let expires = if matches!(behavior, MockBehavior::ExpiredChallenge) {
                                now - 30
                            } else {
                                now + 90
                            };
                            let ch = ApprovalChallenge {
                                challenge_id: format!("ch-{now}-{}", id),
                                tool: target_tool.to_string(),
                                payload_sha256: payload_hash,
                                human_summary: summary.to_string(),
                                expires_at_epoch_sec: expires,
                            };
                            last_challenge = Some(ch.clone());

                            match behavior {
                                MockBehavior::ApproveTwoStep => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": false,
                                        "content": [{"type": "text", "text": "issued"}],
                                        "structuredContent": ch
                                    }
                                }),
                                MockBehavior::DenyUser => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": false,
                                        "content": [{"type": "text", "text": "denied"}],
                                        "structuredContent": {
                                            "challenge": ch,
                                            "denied": true,
                                            "reason": "User tapped Cancel on optical UDFPS prompt"
                                        }
                                    }
                                }),
                                MockBehavior::ApproveInline
                                | MockBehavior::TamperSignature
                                | MockBehavior::WrongPayloadHash
                                | MockBehavior::ExpiredChallenge => {
                                    let mut signed = sign_challenge_der(&signing_key, &ch);
                                    if matches!(behavior, MockBehavior::TamperSignature) {
                                        // Corrupt signature bytes while keeping valid base64.
                                        let wrong_key = SigningKey::random(&mut OsRng);
                                        signed = sign_challenge_der(&wrong_key, &ch);
                                    }
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "isError": false,
                                            "content": [{"type": "text", "text": "approved"}],
                                            "structuredContent": {
                                                "challenge": ch,
                                                "approval": signed
                                            }
                                        }
                                    })
                                }
                                MockBehavior::TimeoutHang => unreachable!(),
                            }
                        }
                        "phone.approval.await" => {
                            let ch = last_challenge.clone().expect("challenge issued");
                            let signed = sign_challenge_der(&signing_key, &ch);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{"type": "text", "text": "signed"}],
                                    "structuredContent": { "approval": signed }
                                }
                            })
                        }
                        other => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("unknown tool {other}") }
                        }),
                    };

                    let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    (stop, handle)
}

fn sample_sudo_req() -> AuthRequest {
    AuthRequest {
        service: AuthService::Sudo,
        user: "omarchy".into(),
        action: "sudo.exec".into(),
        command: "/usr/bin/pacman -Syu".into(),
        pid: 4242,
        tty: "/dev/pts/0".into(),
        nonce: "nonce-12345".into(),
    }
}

#[test]
fn pam_sudo_happy_path_inline_and_two_step_with_pem_key() {
    let dir = tempdir().unwrap();
    let signing_key = SigningKey::random(&mut OsRng);
    let pem = signing_key
        .verifying_key()
        .to_public_key_pem(p256::pkcs8::LineEnding::LF)
        .unwrap();

    for (idx, mode) in [MockBehavior::ApproveInline, MockBehavior::ApproveTwoStep]
        .into_iter()
        .enumerate()
    {
        let sock = dir.path().join(format!("mcp-{idx}.sock"));
        let (stop, h) = spawn_mock_agent_core(&sock, signing_key.clone(), mode);

        let verifier = Arc::new(TeeApprovalVerifier::from_spki_pem_or_b64(&pem).unwrap());
        let client = Arc::new(McpApprovalClient::new(&sock, Duration::from_secs(3)));
        let auth = PamPolkitAuthenticator::new(client, verifier);

        let cid = auth.authorize(&sample_sudo_req()).expect("TEE approval must pass");
        assert!(cid.starts_with("ch-"));

        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
    }
}

#[test]
fn rejects_denial_timeout_tampered_sig_wrong_payload_expired_and_replay() {
    let dir = tempdir().unwrap();
    let signing_key = SigningKey::random(&mut OsRng);
    let vk = *signing_key.verifying_key();

    // 1. User denial
    let sock_deny = dir.path().join("mcp-deny.sock");
    let (s, h) = spawn_mock_agent_core(&sock_deny, signing_key.clone(), MockBehavior::DenyUser);
    let auth = PamPolkitAuthenticator::new(
        Arc::new(McpApprovalClient::new(&sock_deny, Duration::from_secs(2))),
        Arc::new(TeeApprovalVerifier::new(vk)),
    );
    assert!(matches!(auth.authorize(&sample_sudo_req()), Err(ApprovalError::Denied(_))));
    s.store(true, Ordering::Relaxed);
    h.join().unwrap();

    // 2. Timeout
    let sock_to = dir.path().join("mcp-timeout.sock");
    let (s, h) = spawn_mock_agent_core(&sock_to, signing_key.clone(), MockBehavior::TimeoutHang);
    let auth = PamPolkitAuthenticator::new(
        Arc::new(McpApprovalClient::new(&sock_to, Duration::from_millis(120))),
        Arc::new(TeeApprovalVerifier::new(vk)),
    );
    assert!(matches!(auth.authorize(&sample_sudo_req()), Err(ApprovalError::Timeout(_))));
    s.store(true, Ordering::Relaxed);
    h.join().unwrap();

    // 3. Invalid ECDSA signature (signed by wrong key)
    let sock_bad = dir.path().join("mcp-badsig.sock");
    let (s, h) = spawn_mock_agent_core(&sock_bad, signing_key.clone(), MockBehavior::TamperSignature);
    let auth = PamPolkitAuthenticator::new(
        Arc::new(McpApprovalClient::new(&sock_bad, Duration::from_secs(2))),
        Arc::new(TeeApprovalVerifier::new(vk)),
    );
    assert!(matches!(
        auth.authorize(&sample_sudo_req()),
        Err(ApprovalError::InvalidSignature)
    ));
    s.store(true, Ordering::Relaxed);
    h.join().unwrap();

    // 4. Payload hash mismatch
    let sock_hash = dir.path().join("mcp-hash.sock");
    let (s, h) = spawn_mock_agent_core(&sock_hash, signing_key.clone(), MockBehavior::WrongPayloadHash);
    let auth = PamPolkitAuthenticator::new(
        Arc::new(McpApprovalClient::new(&sock_hash, Duration::from_secs(2))),
        Arc::new(TeeApprovalVerifier::new(vk)),
    );
    assert!(matches!(
        auth.authorize(&sample_sudo_req()),
        Err(ApprovalError::PayloadHashMismatch { .. })
    ));
    s.store(true, Ordering::Relaxed);
    h.join().unwrap();

    // 5. Expired challenge
    let sock_exp = dir.path().join("mcp-exp.sock");
    let (s, h) = spawn_mock_agent_core(&sock_exp, signing_key.clone(), MockBehavior::ExpiredChallenge);
    let auth = PamPolkitAuthenticator::new(
        Arc::new(McpApprovalClient::new(&sock_exp, Duration::from_secs(2))),
        Arc::new(TeeApprovalVerifier::new(vk)),
    );
    assert!(matches!(
        auth.authorize(&sample_sudo_req()),
        Err(ApprovalError::Expired { .. })
    ));
    s.store(true, Ordering::Relaxed);
    h.join().unwrap();

    // 6. Single-use replay rejection
    let verifier = TeeApprovalVerifier::new(vk);
    let payload = canonical_arguments(&sample_sudo_req().to_arguments_json());
    let ch = ApprovalChallenge {
        challenge_id: "replay-id-1".into(),
        tool: AuthService::Sudo.tool_name().into(),
        payload_sha256: sha256_hex(&payload),
        human_summary: "test".into(),
        expires_at_epoch_sec: 2_000_000_000,
    };
    let signed = sign_challenge_der(&signing_key, &ch);
    verifier
        .verify_and_consume_at(&ch, &signed, AuthService::Sudo.tool_name(), &payload, 1_900_000_000)
        .expect("first verify succeeds");
    assert!(matches!(
        verifier.verify_and_consume_at(
            &ch,
            &signed,
            AuthService::Sudo.tool_name(),
            &payload,
            1_900_000_001
        ),
        Err(ApprovalError::ReplayDetected(_))
    ));
}

fn spawn_mock_upstream_ssh_agent(sock: &Path) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(sock).expect("bind mock ssh-agent");
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let h = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    conn.set_nonblocking(false).ok();
                    while let Ok(Some(pkt)) = read_agent_packet(&mut conn) {
                        match pkt[0] {
                            SSH_AGENTC_REQUEST_IDENTITIES => {
                                let mut out = vec![SSH_AGENT_IDENTITIES_ANSWER];
                                out.extend_from_slice(&1u32.to_be_bytes());
                                encode_ssh_string(b"ssh-ed25519-test-pubkey-blob", &mut out);
                                encode_ssh_string(b"user@phone", &mut out);
                                let _ = write_agent_packet(&mut conn, &out);
                            }
                            SSH_AGENTC_SIGN_REQUEST => {
                                let mut out = vec![SSH_AGENT_SIGN_RESPONSE];
                                encode_ssh_string(b"mock-ssh-signature-bytes", &mut out);
                                let _ = write_agent_packet(&mut conn, &out);
                            }
                            _ => {
                                let _ = write_agent_packet(&mut conn, &[SSH_AGENT_FAILURE]);
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (stop, h)
}

#[test]
fn ssh_agent_proxy_gates_sign_requests_on_tee_approval() {
    let dir = tempdir().unwrap();
    let signing_key = SigningKey::random(&mut OsRng);
    let vk = *signing_key.verifying_key();

    let upstream_sock = dir.path().join("upstream-ssh.sock");
    let (up_stop, up_h) = spawn_mock_upstream_ssh_agent(&upstream_sock);

    // Case A: TEE approves signing
    let mcp_ok = dir.path().join("mcp-ssh-ok.sock");
    let (mcp_stop, mcp_h) =
        spawn_mock_agent_core(&mcp_ok, signing_key.clone(), MockBehavior::ApproveInline);
    let proxy_sock = dir.path().join("proxy-ssh-ok.sock");
    let proxy = SshAgentProxy::new(
        SshAgentProxyConfig {
            listen_socket: proxy_sock.clone(),
            upstream_socket: upstream_sock.clone(),
            user: "omarchy".into(),
        },
        Arc::new(PamPolkitAuthenticator::new(
            Arc::new(McpApprovalClient::new(&mcp_ok, Duration::from_secs(2))),
            Arc::new(TeeApprovalVerifier::new(vk)),
        )),
    );
    let proxy_stop = proxy.stop_handle();
    let proxy_h = thread::spawn(move || proxy.run().unwrap());

    for _ in 0..50 {
        if proxy_sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let mut client = UnixStream::connect(&proxy_sock).unwrap();
    // 1) List identities passes without biometric prompt
    write_agent_packet(&mut client, &[SSH_AGENTC_REQUEST_IDENTITIES]).unwrap();
    let ids = read_agent_packet(&mut client).unwrap().unwrap();
    assert_eq!(ids[0], SSH_AGENT_IDENTITIES_ANSWER);

    // 2) Sign request succeeds when TEE approves
    let mut sign_req = vec![SSH_AGENTC_SIGN_REQUEST];
    encode_ssh_string(b"ssh-ed25519-test-pubkey-blob", &mut sign_req);
    encode_ssh_string(b"ssh-session-exchange-hash", &mut sign_req);
    sign_req.extend_from_slice(&0u32.to_be_bytes());
    write_agent_packet(&mut client, &sign_req).unwrap();
    let sig_resp = read_agent_packet(&mut client).unwrap().unwrap();
    assert_eq!(sig_resp[0], SSH_AGENT_SIGN_RESPONSE);

    drop(client);
    proxy_stop.store(true, Ordering::Relaxed);
    proxy_h.join().unwrap();
    mcp_stop.store(true, Ordering::Relaxed);
    mcp_h.join().unwrap();

    // Case B: TEE denies signing -> SSH_AGENT_FAILURE
    let mcp_deny = dir.path().join("mcp-ssh-deny.sock");
    let (mcp_stop2, mcp_h2) =
        spawn_mock_agent_core(&mcp_deny, signing_key, MockBehavior::DenyUser);
    let proxy_sock2 = dir.path().join("proxy-ssh-deny.sock");
    let proxy2 = SshAgentProxy::new(
        SshAgentProxyConfig {
            listen_socket: proxy_sock2.clone(),
            upstream_socket: upstream_sock.clone(),
            user: "omarchy".into(),
        },
        Arc::new(PamPolkitAuthenticator::new(
            Arc::new(McpApprovalClient::new(&mcp_deny, Duration::from_secs(2))),
            Arc::new(TeeApprovalVerifier::new(vk)),
        )),
    );
    let proxy_stop2 = proxy2.stop_handle();
    let proxy_h2 = thread::spawn(move || proxy2.run().unwrap());

    for _ in 0..50 {
        if proxy_sock2.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let mut client2 = UnixStream::connect(&proxy_sock2).unwrap();
    write_agent_packet(&mut client2, &sign_req).unwrap();
    let deny_resp = read_agent_packet(&mut client2).unwrap().unwrap();
    assert_eq!(deny_resp, vec![SSH_AGENT_FAILURE]);

    drop(client2);
    proxy_stop2.store(true, Ordering::Relaxed);
    proxy_h2.join().unwrap();
    mcp_stop2.store(true, Ordering::Relaxed);
    mcp_h2.join().unwrap();
    up_stop.store(true, Ordering::Relaxed);
    up_h.join().unwrap();
}
