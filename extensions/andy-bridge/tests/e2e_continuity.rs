use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use andy_bridge::clipboard::{
    stage_image_for_android, ClipboardBackend, ClipboardItem, ClipboardMime, ClipboardSyncEngine,
    McpClipboardAdapter, SyncDecision,
};
use andy_bridge::router::{classify_uri, to_android_mcp_call, RouteDecision, RouterConfig};
use andy_bridge::share::{AgentHint, ShareInbox, SharePacket};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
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
        is_sensitive: false,
        source_package: Some("com.android.systemui".into()),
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
        is_sensitive: false,
        source_package: None,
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

    // 4. EXTRA_IS_SENSITIVE password -> HARD BLOCKED
    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: b"super-secret-master-password".to_vec(),
        is_sensitive: true,
        source_package: Some("com.example.notes".into()),
    }));
    assert_eq!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedSensitive
    );
    // Wayland clipboard untouched (still JPEG)
    assert_eq!(wl.get().unwrap().mime, ClipboardMime::ImageJpeg);

    // 5. Protected banking/password manager package -> HARD BLOCKED
    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: b"some banking copy".to_vec(),
        is_sensitive: false,
        source_package: Some("com.example.bank".into()),
    }));
    assert!(matches!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedProtectedPackage(_)
    ));

    // 6. OTP / 2FA code in plain text + SBA eGov / PingID / Google Auth / GitHub packages + bare TOTP -> HARD BLOCKED
    for mfa_pkg in [
        "com.example.egov",
        "com.example.eid.identity",
        "com.example.eid.docs",
        "com.pingidentity.pingid",
        "com.google.android.apps.authenticator2",
        "com.github.android",
    ] {
        android.set(Some(ClipboardItem {
            mime: ClipboardMime::TextPlain,
            bytes: b"mfa token copy".to_vec(),
            is_sensitive: false,
            source_package: Some(mfa_pkg.into()),
        }));
        assert!(matches!(
            engine.sync_android_to_wayland(&android, &wl).unwrap(),
            SyncDecision::BlockedProtectedPackage(_)
        ));
    }

    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: b"482 910".to_vec(),
        is_sensitive: false,
        source_package: None,
    }));
    assert_eq!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedOtp
    );

    android.set(Some(ClipboardItem {
        mime: ClipboardMime::TextPlain,
        bytes: "Vas overovaci kod je 482910 pre prihlasenie".as_bytes().to_vec(),
        is_sensitive: false,
        source_package: Some("com.android.messaging".into()),
    }));
    assert_eq!(
        engine.sync_android_to_wayland(&android, &wl).unwrap(),
        SyncDecision::BlockedOtp
    );

    // 7. Corrupted PNG magic bytes -> rejected
    wl.set(Some(ClipboardItem {
        mime: ClipboardMime::ImagePng,
        bytes: b"NOT_A_PNG".to_vec(),
        is_sensitive: false,
        source_package: None,
    }));
    assert!(matches!(
        engine.sync_wayland_to_android(&wl, &android).unwrap(),
        SyncDecision::RejectedInvalidPayload(_)
    ));

    // 8. Large image staging helper
    let tmp = tempdir().unwrap();
    let staged = stage_image_for_android(
        tmp.path(),
        &ClipboardItem {
            mime: ClipboardMime::ImagePng,
            bytes: minimal_png(),
            is_sensitive: false,
            source_package: None,
        },
    )
    .unwrap();
    assert!(staged.is_file());
    assert_eq!(staged.extension().unwrap(), "png");
}

#[test]
fn mcp_clipboard_adapter_respects_extra_is_sensitive_over_af_unix() {
    let dir = tempdir().unwrap();
    let sock = dir.path().join("mcp-clip.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();

    let h = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = listener.accept() {
                s.set_nonblocking(false).ok();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{
                                "type": "text",
                                "text": "Clipboard item is flagged EXTRA_IS_SENSITIVE (password/secret) and blocked"
                            }]
                        }
                    });
                    let _ = s.write_all(format!("{reply}\n").as_bytes());
                }
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let adapter = McpClipboardAdapter::new(&sock);
    let wl = MemoryClipboard::default();
    let mut engine = ClipboardSyncEngine::default();
    let dec = engine.sync_android_to_wayland(&adapter, &wl).unwrap();
    assert_eq!(dec, SyncDecision::BlockedSensitive);

    stop.store(true, Ordering::Relaxed);
    h.join().unwrap();
}

#[test]
fn omandy_open_routes_payme_to_tatra_intents_to_android_and_web_to_firefox() {
    let cfg = RouterConfig::default();

    let payme = classify_uri("https://payme.sk/?V=1&IBAN=SK8975000000000012345671&AM=42.50&CC=EUR", &cfg).unwrap();
    assert!(matches!(
        payme,
        RouteDecision::PaymentDeepLink { ref target_package, .. } if target_package == "com.example.bank"
    ));
    let (tool, args) = to_android_mcp_call(&payme).unwrap();
    assert_eq!(tool, "phone.intent.open");
    assert_eq!(args["package"], "com.example.bank");
    assert_eq!(args["display_id"], 0);

    let tel = classify_uri("tel:+421901000000", &cfg).unwrap();
    assert!(matches!(tel, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == "tel"));
    assert!(to_android_mcp_call(&tel).is_some());

    // SBA eGov, PingID, Google Authenticator & GitHub Mobile deep links ALWAYS route to native Android Display 0!
    for (uri, exp_scheme) in [
        ("otpauth://totp/Work:user@example.com?secret=JBSWY3DPEHPK3PXP", "otpauth"),
        ("otpauth-migration://offline?data=abc123", "otpauth-migration"),
        ("pingid://pair?token=xyz", "pingid"),
        ("egov://auth?req=1", "egov"),
        ("eidentita://sign?doc=1", "eidentita"),
        ("edoklady://verify", "edoklady"),
        ("github://login/2fa?nonce=1", "github"),
    ] {
        let dec = classify_uri(uri, &cfg).unwrap();
        assert!(matches!(dec, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == exp_scheme));
        let (tool, args) = to_android_mcp_call(&dec).unwrap();
        assert_eq!(tool, "phone.intent.open");
        assert_eq!(args["display_id"], 0);
    }

    let geo = classify_uri("geo:37.7749,-122.4194?q=Center", &cfg).unwrap();
    assert!(matches!(geo, RouteDecision::AndroidIntent { ref scheme, .. } if scheme == "geo"));

    let web = classify_uri("https://archlinux.org/packages/", &cfg).unwrap();
    assert!(matches!(web, RouteDecision::LinuxBrowser { ref browser_bin, .. } if browser_bin == "firefox"));
    assert!(to_android_mcp_call(&web).is_none());

    let pdf = classify_uri("/home/andy/Phone/Inbox/invoice.pdf", &cfg).unwrap();
    assert!(matches!(pdf, RouteDecision::LinuxLocalFile { ref handler_bin, .. } if handler_bin == "firefox"));

    // Control characters rejected
    assert!(classify_uri("https://payme.sk/\nmalicious", &cfg).is_err());
}

#[test]
fn share_inbox_ingests_pdf_invoice_detects_iban_and_blocks_traversal() {
    let dir = tempdir().unwrap();
    let inbox = ShareInbox::new(dir.path().join("Inbox"), 10 * 1024 * 1024);

    // 1. Valid PDF invoice with SBA IBAN + payme link in shared text
    let pdf_bytes = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF\n";
    let pkt = SharePacket {
        source_package: "com.fsck.k9".into(),
        mime_type: "application/pdf".into(),
        filename: Some("Faktura 2026-042.pdf".into()),
        subject: Some("Faktura 042".into()),
        text: Some("Prosim uhradit na SK89 7500 0000 0000 1234 5671 alebo https://payme.sk/?V=1&AM=99.00".into()),
        payload_base64: Some(BASE64.encode(pdf_bytes)),
    };
    let staged = inbox.ingest(&pkt).expect("valid PDF share ingested");
    assert!(staged.staged_path.is_file());
    assert!(staged.metadata_path.is_file());
    assert!(staged.hints.contains(&AgentHint::PdfInvoiceCandidate));
    assert!(staged
        .hints
        .contains(&AgentHint::SBAIbanDetected("SK8975000000000012345671".into())));
    assert!(staged.hints.iter().any(|h| matches!(h, AgentHint::PaymeUrlDetected(_))));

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

#[test]
fn large_image_clipboard_uses_zero_copy_file_ref_and_lru_bounds() {
    let dir = tempdir().unwrap();
    let clip_dir = dir.path().join(".omandy-clip");
    let adapter = McpClipboardAdapter::new(dir.path().join("unused.sock"))
        .with_shared_clip_dir(&clip_dir, 1024, 2);

    // 256 KiB PNG -> exceeds 1 KiB threshold -> must emit compact file_ref instead of huge Base64 JSON!
    let mut big_png = minimal_png();
    big_png.resize(256 * 1024, 0x42);
    let item1 = ClipboardItem {
        mime: ClipboardMime::ImagePng,
        bytes: big_png.clone(),
        is_sensitive: false,
        source_package: None,
    };
    let wire_args = adapter.encode_write_arguments(&item1).unwrap();
    let wire_len = serde_json::to_string(&wire_args).unwrap().len();
    assert!(wire_args.get("file_ref").is_some());
    assert!(wire_args.get("content_base64").is_none());
    assert!(
        wire_len < 300,
        "zero-copy file_ref JSON must be <300 bytes vs ~350 KB base64 (got {wire_len})"
    );

    // Stage 3 distinct images with ring_capacity=2 -> bounded at 2 files on disk!
    for salt in [1u8, 2, 3] {
        let mut png = minimal_png();
        png.resize(4096, salt);
        let it = ClipboardItem {
            mime: ClipboardMime::ImagePng,
            bytes: png,
            is_sensitive: false,
            source_package: None,
        };
        let _ = adapter.encode_write_arguments(&it).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    let count = std::fs::read_dir(&clip_dir).unwrap().count();
    assert!(count <= 2, "LRU ring must stay bounded at <=2, got {count}");
}
