//! Hardware TEE-gated OpenSSH `ssh-agent` AF_UNIX binary protocol proxy.
//!
//! Speaks the standard OpenSSH agent wire protocol (`draft-miller-ssh-agent`):
//! - `SSH_AGENTC_REQUEST_IDENTITIES` (11): forwarded directly to upstream agent.
//! - `SSH_AGENTC_SIGN_REQUEST` (13): computes key SHA-256 fingerprint & payload digest,
//!   triggers hardware TEE `BiometricPrompt` approval via `OmandyAndyBridge`, and forwards
//!   to the upstream `ssh-agent` ONLY if the ECDSA P-256 signature verifies locally.
//!   Denial, timeout, or bad signature returns `SSH_AGENT_FAILURE` (5).

use crate::pam_polkit::{AuthRequest, AuthService, PamPolkitAuthenticator};
use base64::engine::general_purpose::STANDARD_NO_PAD as BASE64_NOPAD;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const SSH_AGENT_FAILURE: u8 = 5;
pub const SSH_AGENT_SUCCESS: u8 = 6;
pub const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
pub const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
pub const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
pub const SSH_AGENT_SIGN_RESPONSE: u8 = 14;

const MAX_AGENT_PACKET_LEN: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct SshAgentProxyConfig {
    pub listen_socket: PathBuf,
    pub upstream_socket: PathBuf,
    pub user: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSignRequest {
    pub key_blob: Vec<u8>,
    pub data: Vec<u8>,
    pub flags: u32,
}

/// Parses an `SSH_AGENTC_SIGN_REQUEST` body (after the leading type byte 13).
pub fn parse_sign_request(body: &[u8]) -> Result<ParsedSignRequest, String> {
    let mut cursor = body;
    let key_blob = read_ssh_string(&mut cursor)?;
    let data = read_ssh_string(&mut cursor)?;
    let flags = if cursor.len() >= 4 {
        u32::from_be_bytes([cursor[0], cursor[1], cursor[2], cursor[3]])
    } else {
        0
    };
    Ok(ParsedSignRequest {
        key_blob,
        data,
        flags,
    })
}

/// Computes standard OpenSSH `SHA256:<base64>` key fingerprint from an SSH key blob.
pub fn ssh_key_fingerprint(key_blob: &[u8]) -> String {
    let digest = Sha256::digest(key_blob);
    format!("SHA256:{}", BASE64_NOPAD.encode(digest))
}

fn read_ssh_string(cursor: &mut &[u8]) -> Result<Vec<u8>, String> {
    if cursor.len() < 4 {
        return Err("truncated ssh string length".into());
    }
    let len = u32::from_be_bytes([cursor[0], cursor[1], cursor[2], cursor[3]]) as usize;
    *cursor = &cursor[4..];
    if cursor.len() < len {
        return Err(format!("truncated ssh string body (need {len}, have {})", cursor.len()));
    }
    let out = cursor[..len].to_vec();
    *cursor = &cursor[len..];
    Ok(out)
}

pub fn read_agent_packet<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_AGENT_PACKET_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid ssh-agent packet length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

pub fn write_agent_packet<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = payload.len() as u32;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

pub fn encode_ssh_string(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

pub struct SshAgentProxy {
    config: SshAgentProxyConfig,
    authenticator: Arc<PamPolkitAuthenticator>,
    stop_flag: Arc<AtomicBool>,
    nonce_counter: Arc<AtomicU64>,
}

impl SshAgentProxy {
    pub fn new(config: SshAgentProxyConfig, authenticator: Arc<PamPolkitAuthenticator>) -> Self {
        Self {
            config,
            authenticator,
            stop_flag: Arc::new(AtomicBool::new(false)),
            nonce_counter: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        self.stop_flag.clone()
    }

    pub fn run(&self) -> io::Result<()> {
        if self.config.listen_socket.exists() {
            let _ = std::fs::remove_file(&self.config.listen_socket);
        }
        if let Some(parent) = self.config.listen_socket.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&self.config.listen_socket)?;
        listener.set_nonblocking(true)?;

        while !self.stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((client, _)) => {
                    let upstream_path = self.config.upstream_socket.clone();
                    let user = self.config.user.clone();
                    let auth = self.authenticator.clone();
                    let counter = self.nonce_counter.clone();
                    thread::spawn(move || {
                        let _ = handle_client(client, &upstream_path, &user, &auth, &counter);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
        let _ = std::fs::remove_file(&self.config.listen_socket);
        Ok(())
    }
}

fn handle_client(
    mut client: UnixStream,
    upstream_path: &Path,
    user: &str,
    auth: &PamPolkitAuthenticator,
    counter: &AtomicU64,
) -> io::Result<()> {
    client.set_nonblocking(false)?;
    let mut upstream = UnixStream::connect(upstream_path)?;

    while let Some(packet) = read_agent_packet(&mut client)? {
        let msg_type = packet[0];
        if msg_type == SSH_AGENTC_SIGN_REQUEST {
            let parsed = match parse_sign_request(&packet[1..]) {
                Ok(p) => p,
                Err(_) => {
                    write_agent_packet(&mut client, &[SSH_AGENT_FAILURE])?;
                    continue;
                }
            };
            let fp = ssh_key_fingerprint(&parsed.key_blob);
            let data_digest = hex::encode(Sha256::digest(&parsed.data));
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let req = AuthRequest {
                service: AuthService::SshSign,
                user: user.to_string(),
                action: "ssh.sign".to_string(),
                command: format!("key={fp} payload_sha256={} flags={}", &data_digest[..16], parsed.flags),
                pid: std::process::id(),
                tty: "ssh-agent".to_string(),
                nonce: format!("ssh-{seq}-{}", &data_digest[..12]),
            };
            if auth.authorize(&req).is_err() {
                write_agent_packet(&mut client, &[SSH_AGENT_FAILURE])?;
                continue;
            }
        }

        write_agent_packet(&mut upstream, &packet)?;
        match read_agent_packet(&mut upstream)? {
            Some(resp) => write_agent_packet(&mut client, &resp)?,
            None => {
                write_agent_packet(&mut client, &[SSH_AGENT_FAILURE])?;
                break;
            }
        }
    }
    Ok(())
}
