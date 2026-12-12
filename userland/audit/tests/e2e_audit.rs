use andy_audit::chain::{entry_hash, verify, GENESIS};
use andy_audit::dbus::{register, BUS_NAME, PATH};
use andy_varlink::system::AuditEntry;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

struct PrivateDbus {
    child: Child,
    address: String,
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_private_dbus(dir: &Path) -> PrivateDbus {
    let sock = dir.join("bus.sock");
    let address = format!("unix:path={}", sock.display());
    let child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", &format!("--address={address}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dbus-daemon");
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    PrivateDbus { child, address }
}

fn chain(n: i64) -> Vec<AuditEntry> {
    let mut prev = GENESIS.to_string();
    (1..=n)
        .map(|seq| {
            let mut e = AuditEntry {
                seq,
                timestamp_usec: 1_765_000_000_000_000 + seq,
                caller: "uid:10500".into(),
                method: "org.andy.Telephony.Dial".into(),
                result: "ok".into(),
                hash: String::new(),
            };
            e.hash = entry_hash(&e, &prev);
            prev = e.hash.clone();
            e
        })
        .collect()
}

/// Serves `org.andy.System.TailAudit` with `entries` on every connection.
fn spawn_framework(path: &Path, entries: Vec<AuditEntry>) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            let entries = entries.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = s.into_split();
                let mut rd = BufReader::new(rd);
                loop {
                    let mut buf = Vec::new();
                    if rd.read_until(0, &mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let msg: Value = serde_json::from_slice(&buf[..buf.len() - 1]).unwrap();
                    assert_eq!(msg["method"], "org.andy.System.TailAudit");
                    let limit = msg["parameters"]["limit"].as_u64().unwrap_or(10) as usize;
                    let tail: Vec<_> = entries.iter().rev().take(limit).cloned().collect();
                    let reply = json!({ "parameters": { "entries": tail } });
                    wr.write_all(reply.to_string().as_bytes()).await.unwrap();
                    wr.write_all(&[0]).await.unwrap();
                }
            });
        }
    })
}

#[test]
fn chain_verifies_full_and_tail_slices_and_detects_tampering() {
    let full = chain(5);
    let r = verify(&full);
    assert!(r.valid && r.anchored && r.checked == 5);

    let tail = &full[2..];
    let r = verify(tail);
    assert!(r.valid && !r.anchored);

    let mut tampered = full.clone();
    tampered[3].result = "denied".into();
    let r = verify(&tampered);
    assert!(!r.valid);
    assert_eq!(r.broken_at_seq, Some(4));

    let mut gap = full.clone();
    gap.remove(2);
    let r = verify(&gap);
    assert!(!r.valid);
    assert_eq!(r.broken_at_seq, Some(4));
}

#[tokio::test]
async fn refresh_reads_tail_audit_and_publishes_report() {
    let dir = tempfile::tempdir().unwrap();
    let bus = spawn_private_dbus(dir.path());
    let fw = dir.path().join("org.andy.Framework");
    let server = spawn_framework(&fw, chain(8));

    let entries = andy_audit::tail(&fw, 3).await.unwrap();
    assert_eq!(entries.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![6, 7, 8]);

    let svc = zbus::connection::Builder::address(bus.address.as_str()).unwrap().build().await.unwrap();
    register(&svc, fw.clone(), true).await.unwrap();
    let client = zbus::connection::Builder::address(bus.address.as_str()).unwrap().build().await.unwrap();
    let proxy = zbus::Proxy::new(&client, BUS_NAME, PATH, "org.andy.Audit").await.unwrap();
    let report: String = proxy.call("Refresh", &(8u32,)).await.unwrap();
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["valid"], true);
    assert_eq!(report["anchored"], true);
    assert_eq!(report["checked"], 8);
    assert!(proxy.get_property::<bool>("ChainValid").await.unwrap());
    let tail: Vec<Value> = serde_json::from_str(&proxy.get_property::<String>("TailJson").await.unwrap()).unwrap();
    assert_eq!(tail.len(), 8);
    server.abort();
}
