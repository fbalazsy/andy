use andy_tee::protocol::{canonical_arguments, Challenge};
use andy_tee::ssh_agent::{
    encode_ssh_string, read_agent_packet, write_agent_packet, SSH_AGENTC_REQUEST_IDENTITIES,
    SSH_AGENTC_SIGN_REQUEST, SSH_AGENT_FAILURE, SSH_AGENT_IDENTITIES_ANSWER,
    SSH_AGENT_SIGN_RESPONSE,
};
use andy_tee::{
    ApprovalError, AuthClient, AuthRequest, AuthService, Confirmation, PamPolkitAuthenticator,
    SshAgentProxy, SshAgentProxyConfig, TeeApprovalVerifier,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

#[derive(Clone, Copy)]
enum Peer {
    Approve,
    Cancel,
    WrongKey,
    TamperSignature,
    Hang,
}

fn sign(key: &SigningKey, msg: &[u8]) -> String {
    let sig: DerSignature = key.sign(msg);
    BASE64.encode(sig.as_bytes())
}

fn spki_b64(key: &SigningKey) -> String {
    BASE64.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes())
}

/// Varlink peer serving `org.andy.Auth.Confirm` on one connection per call.
fn spawn_framework(sock: &Path, key: SigningKey, behaviour: Peer) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(sock).expect("bind framework socket");
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            let Ok((conn, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            conn.set_nonblocking(false).unwrap();
            let mut rd = BufReader::new(conn.try_clone().unwrap());
            let mut wr = conn;
            let mut buf = Vec::new();
            if rd.read_until(0, &mut buf).unwrap_or(0) == 0 {
                continue;
            }
            let msg: Value = serde_json::from_slice(&buf[..buf.len() - 1]).unwrap();
            assert_eq!(msg["method"], "org.andy.Auth.Confirm");
            let challenge = msg["parameters"]["challenge"].as_str().unwrap().as_bytes().to_vec();
            let reply = match behaviour {
                Peer::Approve => json!({ "parameters": { "signature": sign(&key, &challenge), "publicKey": spki_b64(&key) } }),
                Peer::Cancel => json!({ "error": "org.andy.Auth.Cancelled", "parameters": {} }),
                Peer::WrongKey => {
                    let other = SigningKey::random(&mut OsRng);
                    json!({ "parameters": { "signature": sign(&other, &challenge), "publicKey": spki_b64(&other) } })
                }
                Peer::TamperSignature => {
                    let other = SigningKey::random(&mut OsRng);
                    json!({ "parameters": { "signature": sign(&other, &challenge), "publicKey": spki_b64(&key) } })
                }
                Peer::Hang => {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };
            let _ = wr.write_all(reply.to_string().as_bytes());
            let _ = wr.write_all(&[0]);
        }
    });
    (stop, handle)
}

fn sample_sudo_req() -> AuthRequest {
    AuthRequest {
        service: AuthService::Sudo,
        user: "andy".into(),
        action: "sudo.exec".into(),
        command: "/usr/bin/pacman -Syu".into(),
        pid: 4242,
        tty: "/dev/pts/0".into(),
        nonce: "nonce-12345".into(),
    }
}

#[test]
fn pam_sudo_confirmation_verifies_against_pem_key() {
    let dir = tempdir().unwrap();
    let key = SigningKey::random(&mut OsRng);
    let pem = key.verifying_key().to_public_key_pem(p256::pkcs8::LineEnding::LF).unwrap();
    let sock = dir.path().join("org.andy.Framework");
    let (stop, h) = spawn_framework(&sock, key, Peer::Approve);

    let auth = PamPolkitAuthenticator::new(
        Arc::new(AuthClient::new(&sock, Duration::from_secs(3))),
        Arc::new(TeeApprovalVerifier::from_spki_pem_or_b64(&pem).unwrap()),
    );
    let nonce = auth.authorize(&sample_sudo_req()).expect("confirmation must verify");
    assert_eq!(nonce.len(), 64);

    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
}

#[test]
fn rejects_cancel_timeout_foreign_key_bad_signature_expiry_and_replay() {
    let dir = tempdir().unwrap();
    let key = SigningKey::random(&mut OsRng);
    let vk = *key.verifying_key();

    for (name, peer, timeout) in [
        ("cancel", Peer::Cancel, Duration::from_secs(2)),
        ("hang", Peer::Hang, Duration::from_millis(120)),
        ("wrong-key", Peer::WrongKey, Duration::from_secs(2)),
        ("tamper", Peer::TamperSignature, Duration::from_secs(2)),
    ] {
        let sock = dir.path().join(name);
        let (stop, h) = spawn_framework(&sock, key.clone(), peer);
        let auth = PamPolkitAuthenticator::new(
            Arc::new(AuthClient::new(&sock, timeout)),
            Arc::new(TeeApprovalVerifier::new(vk).unwrap()),
        );
        let err = auth.authorize(&sample_sudo_req()).unwrap_err();
        match peer {
            Peer::Cancel => assert!(matches!(err, ApprovalError::Denied(_)), "{err}"),
            Peer::Hang => assert!(matches!(err, ApprovalError::Timeout(_)), "{err}"),
            Peer::WrongKey => assert_eq!(err, ApprovalError::KeyMismatch),
            Peer::TamperSignature => assert_eq!(err, ApprovalError::InvalidSignature),
            Peer::Approve => unreachable!(),
        }
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
    }

    let verifier = TeeApprovalVerifier::new(vk).unwrap();
    let payload = canonical_arguments(&sample_sudo_req().to_arguments_json());
    let ch = Challenge::new(AuthService::Sudo.scope(), &payload, 1_900_000_000, 60);
    let confirmation = Confirmation { signature: sign(&key, ch.encode().as_bytes()), public_key: spki_b64(&key) };
    assert!(matches!(
        verifier.verify_and_consume(&ch, &confirmation, 1_900_000_061),
        Err(ApprovalError::Expired { .. })
    ));
    verifier.verify_and_consume(&ch, &confirmation, 1_900_000_001).expect("first use verifies");
    assert!(matches!(
        verifier.verify_and_consume(&ch, &confirmation, 1_900_000_002),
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
fn ssh_agent_proxy_gates_sign_requests_on_confirmation() {
    let dir = tempdir().unwrap();
    let signing_key = SigningKey::random(&mut OsRng);
    let vk = *signing_key.verifying_key();

    let upstream_sock = dir.path().join("upstream-ssh.sock");
    let (up_stop, up_h) = spawn_mock_upstream_ssh_agent(&upstream_sock);

    // Case A: the user confirms.
    let fw_ok = dir.path().join("framework-ok");
    let (fw_stop, fw_h) = spawn_framework(&fw_ok, signing_key.clone(), Peer::Approve);
    let proxy_sock = dir.path().join("proxy-ssh-ok.sock");
    let proxy = SshAgentProxy::new(
        SshAgentProxyConfig {
            listen_socket: proxy_sock.clone(),
            upstream_socket: upstream_sock.clone(),
            user: "andy".into(),
        },
        Arc::new(PamPolkitAuthenticator::new(
            Arc::new(AuthClient::new(&fw_ok, Duration::from_secs(2))),
            Arc::new(TeeApprovalVerifier::new(vk).unwrap()),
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
    // 1) Listing identities needs no confirmation.
    write_agent_packet(&mut client, &[SSH_AGENTC_REQUEST_IDENTITIES]).unwrap();
    let ids = read_agent_packet(&mut client).unwrap().unwrap();
    assert_eq!(ids[0], SSH_AGENT_IDENTITIES_ANSWER);

    // 2) Signing succeeds after confirmation.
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
    fw_stop.store(true, Ordering::Relaxed);
    fw_h.join().unwrap();

    // Case B: the user cancels -> SSH_AGENT_FAILURE.
    let fw_deny = dir.path().join("framework-deny");
    let (fw_stop2, fw_h2) = spawn_framework(&fw_deny, signing_key, Peer::Cancel);
    let proxy_sock2 = dir.path().join("proxy-ssh-deny.sock");
    let proxy2 = SshAgentProxy::new(
        SshAgentProxyConfig {
            listen_socket: proxy_sock2.clone(),
            upstream_socket: upstream_sock.clone(),
            user: "andy".into(),
        },
        Arc::new(PamPolkitAuthenticator::new(
            Arc::new(AuthClient::new(&fw_deny, Duration::from_secs(2))),
            Arc::new(TeeApprovalVerifier::new(vk).unwrap()),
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
    fw_stop2.store(true, Ordering::Relaxed);
    fw_h2.join().unwrap();
    up_stop.store(true, Ordering::Relaxed);
    up_h.join().unwrap();
}
