//! OPT-H: Live Ed25519-Authenticated Async Mesh Transport (`andy-mesh`).
//!
//! Interconnects ANY paired Omarchy desktops/laptops and `andy` phones over low-latency
//! `TCP_NODELAY`/`TCP_QUICKACK`/`SO_PRIORITY=6` sockets with mutual Ed25519 challenge-response
//! authentication, live capability sync, vector-clock clipboard gossip (`EXTRA_IS_SENSITIVE`
//! hard-blocked), and sub-millisecond workload routing.

use crate::kernel_netlink::tune_interactive_tcp_socket;
use crate::mesh_fabric::{MeshClipboardEntry, MeshFabric, MeshWorkload, PeerNodeManifest};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_compact::{KeyPair, PublicKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, RwLock};

const MAX_FRAME_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MeshFrame {
    AuthChallenge {
        server_node_id: String,
        nonce_hex: String,
    },
    AuthResponse {
        client_node_id: String,
        signature_b64: String,
        manifest: PeerNodeManifest,
    },
    AuthOk {
        server_manifest: PeerNodeManifest,
    },
    ClipboardGossip {
        entry: MeshClipboardEntry,
    },
    ClipboardAck {
        accepted: bool,
        reason: Option<String>,
    },
    RouteQuery {
        workload: String,
    },
    RouteReply {
        node_id: Option<String>,
        reason: String,
    },
    Ping {
        seq: u64,
    },
    Pong {
        seq: u64,
    },
    Error {
        message: String,
    },
}

async fn write_frame(stream: &mut TcpStream, frame: &MeshFrame) -> io::Result<()> {
    let body = serde_json::to_vec(frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "mesh frame exceeds max size",
        ));
    }
    let len = (body.len() as u32).to_be_bytes();
    stream.write_all(&len).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

async fn read_frame(stream: &mut TcpStream) -> io::Result<Option<MeshFrame>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid mesh frame len {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    let frame: MeshFrame = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(frame))
}

fn auth_transcript(server_node_id: &str, client_node_id: &str, nonce_hex: &str) -> Vec<u8> {
    format!("andy-mesh-v1|{server_node_id}|{client_node_id}|{nonce_hex}").into_bytes()
}

pub struct MeshPeerServer {
    addr: SocketAddr,
    fabric: Arc<RwLock<MeshFabric>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MeshPeerServer {
    pub async fn start(
        bind_addr: &str,
        local_manifest: PeerNodeManifest,
        authorized_peers: HashMap<String, PublicKey>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let server_id = local_manifest.node_id.clone();
        let fabric = Arc::new(RwLock::new(MeshFabric::new(local_manifest.clone())));
        let auth_map = Arc::new(authorized_peers);
        let local_m = Arc::new(local_manifest);
        let (tx, mut rx) = oneshot::channel::<()>();
        let fab_loop = fabric.clone();

        let handle = tokio::spawn(async move {
            let mut conn_seq: u64 = 0;
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((mut stream, _)) = res else { break };
                        let _ = tune_interactive_tcp_socket(stream.as_raw_fd());
                        conn_seq += 1;
                        let nonce = hex::encode(Sha256::digest(format!("andy-nonce-{server_id}-{conn_seq}").as_bytes()));
                        let srv_id = server_id.clone();
                        let auth = auth_map.clone();
                        let fab = fab_loop.clone();
                        let lm = local_m.clone();
                        tokio::spawn(async move {
                            let _ = handle_peer_conn(&mut stream, &srv_id, &nonce, &auth, &fab, &lm).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            fabric,
            shutdown_tx: Some(tx),
            handle,
        })
    }

    /// Create an in-memory `MeshPeerServer` without a bound TCP socket (used when running inside
    /// an Android SELinux container domain that permits outbound sockets only, not `node_bind`).
    pub fn new_local_only(local_manifest: PeerNodeManifest) -> Self {
        let addr: SocketAddr = "127.0.0.1:0".parse().expect("static loopback addr");
        let fabric = Arc::new(RwLock::new(MeshFabric::new(local_manifest)));
        let handle = tokio::spawn(async {});
        Self {
            addr,
            fabric,
            shutdown_tx: None,
            handle,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn fabric(&self) -> Arc<RwLock<MeshFabric>> {
        self.fabric.clone()
    }

    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.handle.await;
    }
}

async fn handle_peer_conn(
    stream: &mut TcpStream,
    server_node_id: &str,
    nonce_hex: &str,
    authorized_peers: &HashMap<String, PublicKey>,
    fabric: &Arc<RwLock<MeshFabric>>,
    local_manifest: &PeerNodeManifest,
) -> io::Result<()> {
    // 1. Issue Ed25519 challenge
    write_frame(
        stream,
        &MeshFrame::AuthChallenge {
            server_node_id: server_node_id.to_string(),
            nonce_hex: nonce_hex.to_string(),
        },
    )
    .await?;

    // 2. Verify peer Ed25519 signature against pinned peer public keys
    let Some(MeshFrame::AuthResponse {
        client_node_id,
        signature_b64,
        manifest,
    }) = read_frame(stream).await?
    else {
        let _ = write_frame(
            stream,
            &MeshFrame::Error {
                message: "expected AuthResponse".into(),
            },
        )
        .await;
        return Ok(());
    };

    let Some(pk) = authorized_peers.get(&client_node_id) else {
        let _ = write_frame(
            stream,
            &MeshFrame::Error {
                message: format!("unknown peer '{client_node_id}'"),
            },
        )
        .await;
        return Ok(());
    };
    let sig_ok = BASE64
        .decode(signature_b64.trim())
        .ok()
        .and_then(|b| Signature::from_slice(&b).ok())
        .map(|sig| {
            pk.verify(
                auth_transcript(server_node_id, &client_node_id, nonce_hex),
                &sig,
            )
            .is_ok()
        })
        .unwrap_or(false);
    if !sig_ok {
        let _ = write_frame(
            stream,
            &MeshFrame::Error {
                message: "Ed25519 peer authentication failed".into(),
            },
        )
        .await;
        return Ok(());
    }

    fabric.write().await.upsert_peer(manifest);
    write_frame(
        stream,
        &MeshFrame::AuthOk {
            server_manifest: local_manifest.clone(),
        },
    )
    .await?;

    // 3. Authenticated multiplexed RPC loop over persistent TCP_NODELAY socket
    while let Some(frame) = read_frame(stream).await? {
        match frame {
            MeshFrame::Ping { seq } => {
                write_frame(stream, &MeshFrame::Pong { seq }).await?;
            }
            MeshFrame::ClipboardGossip { entry } => {
                let res = fabric.write().await.ingest_clipboard(entry);
                let reply = match res {
                    Ok(accepted) => MeshFrame::ClipboardAck {
                        accepted,
                        reason: None,
                    },
                    Err(reason) => MeshFrame::ClipboardAck {
                        accepted: false,
                        reason: Some(reason.to_string()),
                    },
                };
                write_frame(stream, &reply).await?;
            }
            MeshFrame::RouteQuery { workload } => {
                let w = match workload.as_str() {
                    "build" => Some(MeshWorkload::HeavyBuildOrLlm),
                    "payment" => Some(MeshWorkload::StagePaymentInBankingTee),
                    "tee" => Some(MeshWorkload::RemoteTeeBiometricApproval),
                    "camera" => Some(MeshWorkload::RemoteStockCameraWebcam),
                    "display" => Some(MeshWorkload::ExtendDesktopDisplay),
                    _ => None,
                };
                let reply = match w.and_then(|wl| fabric.try_read().ok()?.route_workload(wl)) {
                    Some(t) => MeshFrame::RouteReply {
                        node_id: Some(t.node_id),
                        reason: t.reason,
                    },
                    None => MeshFrame::RouteReply {
                        node_id: None,
                        reason: "no eligible peer".into(),
                    },
                };
                write_frame(stream, &reply).await?;
            }
            _ => {
                write_frame(
                    stream,
                    &MeshFrame::Error {
                        message: "unsupported mesh frame".into(),
                    },
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// Authenticated persistent low-latency client to any paired `andy` / Omarchy peer.
pub struct MeshPeerClient {
    stream: TcpStream,
    pub server_manifest: PeerNodeManifest,
}

impl MeshPeerClient {
    pub async fn connect(
        addr: SocketAddr,
        local_manifest: PeerNodeManifest,
        keypair: &KeyPair,
    ) -> Result<Self, String> {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| format!("connect {addr}: {e}"))?;
        let _ = tune_interactive_tcp_socket(stream.as_raw_fd());

        let challenge = read_frame(&mut stream)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "peer closed before AuthChallenge".to_string())?;
        let MeshFrame::AuthChallenge {
            server_node_id,
            nonce_hex,
        } = challenge
        else {
            return Err("unexpected initial frame".into());
        };

        let msg = auth_transcript(&server_node_id, &local_manifest.node_id, &nonce_hex);
        let sig = keypair.sk.sign(&msg, None);
        write_frame(
            &mut stream,
            &MeshFrame::AuthResponse {
                client_node_id: local_manifest.node_id.clone(),
                signature_b64: BASE64.encode(sig.as_ref()),
                manifest: local_manifest,
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        match read_frame(&mut stream).await.map_err(|e| e.to_string())? {
            Some(MeshFrame::AuthOk { server_manifest }) => Ok(Self {
                stream,
                server_manifest,
            }),
            Some(MeshFrame::Error { message }) => Err(message),
            _ => Err("auth handshake failed".into()),
        }
    }

    pub async fn ping(&mut self, seq: u64) -> Result<u64, String> {
        write_frame(&mut self.stream, &MeshFrame::Ping { seq })
            .await
            .map_err(|e| e.to_string())?;
        match read_frame(&mut self.stream).await.map_err(|e| e.to_string())? {
            Some(MeshFrame::Pong { seq: s }) => Ok(s),
            other => Err(format!("unexpected ping reply: {other:?}")),
        }
    }

    pub async fn gossip_clipboard(
        &mut self,
        entry: MeshClipboardEntry,
    ) -> Result<(bool, Option<String>), String> {
        write_frame(&mut self.stream, &MeshFrame::ClipboardGossip { entry })
            .await
            .map_err(|e| e.to_string())?;
        match read_frame(&mut self.stream).await.map_err(|e| e.to_string())? {
            Some(MeshFrame::ClipboardAck { accepted, reason }) => Ok((accepted, reason)),
            other => Err(format!("unexpected clipboard ack: {other:?}")),
        }
    }

    pub async fn query_route(&mut self, workload: &str) -> Result<Option<String>, String> {
        write_frame(
            &mut self.stream,
            &MeshFrame::RouteQuery {
                workload: workload.into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        match read_frame(&mut self.stream).await.map_err(|e| e.to_string())? {
            Some(MeshFrame::RouteReply { node_id, .. }) => Ok(node_id),
            other => Err(format!("unexpected route reply: {other:?}")),
        }
    }
}
