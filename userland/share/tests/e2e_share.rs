use andy_share::clipboard::{ClipboardBackend, ClipboardItem, ClipboardMime, ClipboardSyncEngine, FrameworkClipboard, SyncDecision};
use andy_share::router::{android_open_uri, classify_uri, RouteDecision, RouterConfig};
use andy_share::share::{AgentHint, ShareInbox, SharePacket};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::tempdir;

#[derive(Default)]
struct MemoryClipboard {
    current: RefCell<Option<ClipboardItem>>,
}

impl MemoryClipboard {
    fn set(&self, item: Option<ClipboardItem>) {
        *self.current.borrow_mut() = item;
    }
    fn get(&self) -> Option<ClipboardItem> {
        self.current.borrow().clone()
    }
}

impl ClipboardBackend for MemoryClipboard {
    fn read_clipboard(&self) -> Result<Option<ClipboardItem>, String> {
        Ok(self.current.borrow().clone())
    }
    fn write_clipboard(&self, item: &ClipboardItem) -> Result<(), String> {
        *self.current.borrow_mut() = Some(item.clone());
        Ok(())
    }
}

fn minimal_png() -> Vec<u8> {
    let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
    b.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R']);
    b
}

fn minimal_jpeg() -> Vec<u8> {
    vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9]
}

#[test]
fn clipboard_bidirectional_mime_sync_loop_prevention_and_security_guards() {
    let wl = MemoryClipboard::default();
    let android = MemoryClipboard::default();
    let mut engine = ClipboardSyncEngine::default();

    // 1. Android PNG screenshot -> Wayland
    android.set(Some(ClipboardItem {
        mime: ClipboardMime::ImagePng,
        bytes: minimal_png(),
    }));
    let d1 = engine.sync_android_to_wayland(&android, &wl).unwrap();
    assert!(matches!(
        d1,
        SyncDecision::Synced {
            direction: "android->wayland",
            mime: ClipboardMime::ImagePng,
            ..
        }
    ));
    assert_eq!(wl.get().unwrap().bytes, minimal_png());

    // 2. Immediate reverse sync must be no-op (SHA-256 loop prevention)
    let d2 = engine.sync_wayland_to_android(&wl, &android).unwrap();
    assert_eq!(d2, SyncDecision::Unchanged);

    // 3. Wayland JPEG -> Android
    wl.set(Some(ClipboardItem {
        mime: ClipboardMime::ImageJpeg,
        bytes: minimal_jpeg(),
    }));
    let d3 = engine.sync_wayland_to_android(&wl, &android).unwrap();
    assert!(matches!(
        d3,
        SyncDecision::Synced {
            direction: "wayland->android",
            mime: ClipboardMime::ImageJpeg,
            ..
        }
    ));
    assert_eq!(android.get().unwrap().bytes, minimal_jpeg());

    // 4. One-time codes never leave Android.
    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: b"482 910".to_vec(),
    }));
    assert_eq!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedOtp
    );

    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: "Vas overovaci kod je 482910 pre prihlasenie".as_bytes().to_vec(),
    }));
    assert_eq!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedOtp
    );

    // 7. Corrupted PNG magic bytes -> rejected
    wl.set(Some(ClipboardItem {
        mime: ClipboardMime::ImagePng,
        bytes: b"NOT_A_PNG".to_vec(),
    }));
    assert!(matches!(
        engine.sync_wayland_to_android(&wl, &android).unwrap(),
        SyncDecision::RejectedInvalidPayload(_)
    ));

}

/// Varlink peer serving `org.andy.Clipboard` from an in-memory clip.
fn spawn_clipboard_peer(sock: &std::path::Path, clip: Arc<Mutex<Option<String>>>) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(sock).unwrap();
    thread::spawn(move || {
        for _ in 0..3 {
            let (s, _) = listener.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut buf = Vec::new();
            rd.read_until(0, &mut buf).unwrap();
            let msg: Value = serde_json::from_slice(&buf[..buf.len() - 1]).unwrap();
            let reply = match msg["method"].as_str().unwrap() {
                "org.andy.Clipboard.Get" => match clip.lock().unwrap().clone() {
                    Some(t) => json!({ "parameters": { "text": t, "mimeType": "text/plain" } }),
                    None => json!({ "parameters": {} }),
                },
                "org.andy.Clipboard.Set" => {
                    *clip.lock().unwrap() = msg["parameters"]["text"].as_str().map(String::from);
                    json!({ "parameters": {} })
                }
                m => panic!("unexpected {m}"),
            };
            wr.write_all(reply.to_string().as_bytes()).unwrap();
            wr.write_all(&[0]).unwrap();
        }
    })
}

#[test]
fn framework_clipboard_round_trips_text_and_withheld_clip_is_unchanged() {
    let dir = tempdir().unwrap();
    let sock = dir.path().join("org.andy.Framework");
    let clip = Arc::new(Mutex::new(None));
    let peer = spawn_clipboard_peer(&sock, clip.clone());
    let android = FrameworkClipboard::new(&sock).unwrap();
    let wl = MemoryClipboard::default();
    let mut engine = ClipboardSyncEngine::default();

    assert_eq!(engine.sync_android_to_wayland(&android, &wl).unwrap(), SyncDecision::Unchanged);

    wl.set(Some(ClipboardItem { mime: ClipboardMime::TextPlain, bytes: b"hello from linux".to_vec() }));
    assert!(matches!(engine.sync_wayland_to_android(&wl, &android).unwrap(), SyncDecision::Synced { .. }));
    assert_eq!(clip.lock().unwrap().as_deref(), Some("hello from linux"));

    *clip.lock().unwrap() = Some("hello from android".into());
    assert!(matches!(engine.sync_android_to_wayland(&android, &wl).unwrap(), SyncDecision::Synced { .. }));
    assert_eq!(wl.get().unwrap().bytes, b"hello from android");

    let png = ClipboardItem { mime: ClipboardMime::ImagePng, bytes: minimal_png() };
    assert!(android.write_clipboard(&png).is_err());
    peer.join().unwrap();
}

#[test]
fn andy_open_routes_intents_to_android_and_web_to_browser() {
    let cfg = RouterConfig::default();

    let tel = classify_uri("tel:+421901000000", &cfg).unwrap();
    assert!(matches!(tel, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == "tel"));
    let call = android_open_uri(&tel).unwrap();
    assert_eq!(call.uri, "tel:+421901000000");

    // Authenticator and GitHub Mobile deep links open on Android.
    for (uri, exp_scheme) in [
        ("otpauth://totp/Work:user@example.com?secret=JBSWY3DPEHPK3PXP", "otpauth"),
        ("otpauth-migration://offline?data=abc123", "otpauth-migration"),
        ("pingid://pair?token=xyz", "pingid"),
        ("github://login/2fa?nonce=1", "github"),
    ] {
        let dec = classify_uri(uri, &cfg).unwrap();
        assert!(matches!(dec, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == exp_scheme));
        assert_eq!(android_open_uri(&dec).unwrap().uri, uri);
    }

    let geo = classify_uri("geo:37.7749,-122.4194?q=Center", &cfg).unwrap();
    assert!(matches!(geo, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == "geo"));

    let web = classify_uri("https://archlinux.org/packages/", &cfg).unwrap();
    assert!(matches!(web, RouteDecision::LinuxBrowser { ref browser_bin, .. } if browser_bin == "firefox"));
    assert!(android_open_uri(&web).is_none());

    let pdf = classify_uri("/home/andy/Phone/Inbox/document.pdf", &cfg).unwrap();
    assert!(matches!(pdf, RouteDecision::LinuxLocalFile { ref handler_bin, .. } if handler_bin == "firefox"));

    // Control characters rejected
    assert!(classify_uri("https://example.org/\nmalicious", &cfg).is_err());
}

#[test]
fn share_inbox_ingests_pdf_detects_urls_and_blocks_traversal() {
    let dir = tempdir().unwrap();
    let inbox = ShareInbox::new(dir.path().join("Inbox"), 10 * 1024 * 1024);

    // 1. Valid PDF document with URL in shared text
    let pdf_bytes = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF\n";
    let pkt = SharePacket {
        source_package: "com.fsck.k9".into(),
        mime_type: "application/pdf".into(),
        filename: Some("Report 2026-042.pdf".into()),
        subject: Some("Report 042".into()),
        text: Some("See details at https://example.org/reports/42".into()),
        payload_base64: Some(BASE64.encode(pdf_bytes)),
    };
    let staged = inbox.ingest(&pkt).expect("valid PDF share ingested");
    assert!(staged.staged_path.is_file());
    assert!(staged.metadata_path.is_file());
    assert!(staged.hints.contains(&AgentHint::PdfDocument));
    assert!(staged.hints.iter().any(|h| matches!(h, AgentHint::UrlDetected(_))));

    // 2. Path traversal attempt -> REJECTED
    let bad_name = SharePacket {
        source_package: "com.evil.app".into(),
        mime_type: "application/pdf".into(),
        filename: Some("../../etc/cron.d/pwn.pdf".into()),
        subject: None,
        text: None,
        payload_base64: Some(BASE64.encode(pdf_bytes)),
    };
    assert!(inbox.ingest(&bad_name).is_err());

    // 3. Fake PDF without %PDF- magic -> REJECTED
    let fake_pdf = SharePacket {
        source_package: "com.evil.app".into(),
        mime_type: "application/pdf".into(),
        filename: Some("fake.pdf".into()),
        subject: None,
        text: None,
        payload_base64: Some(BASE64.encode(b"#!/bin/sh\nrm -rf /")),
    };
    assert!(inbox.ingest(&fake_pdf).is_err());
}
