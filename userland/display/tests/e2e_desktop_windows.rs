use andy_display::guard::{
    BlockReason, EmbeddingDecision, WindowEmbedRequest, WindowEmbeddingGuard,
};
use andy_display::multi_output::{DesktopModeState, MultiOutputManager};
use andy_display::window_bridge::{
    OpenWindowResult, VirtualDisplayWindowBridge, WindowInputEvent,
};

#[test]
fn multi_output_4k_desktop_mode_lifecycle_and_layout_geometries() {
    let mut mgr = MultiOutputManager::new_default();
    assert_eq!(mgr.mode(), DesktopModeState::PhoneOnly);
    assert_eq!(mgr.outputs().len(), 1);
    assert_eq!(mgr.outputs()[0].logical_width(), 480);
    assert_eq!(mgr.outputs()[0].logical_height(), 1072);

    // Attach USB-C 4K @ 60 Hz monitor
    let ext = mgr
        .attach_external_display(2, 3840, 2160, 60_000)
        .expect("attach 4K monitor");
    assert_eq!(ext.name, "DP-2");
    assert_eq!(ext.scale, 1.0);
    assert_eq!(ext.cutout_top_px, 0);
    assert_eq!(ext.pos_x, 480);
    assert_eq!(ext.logical_width(), 3840);
    assert_eq!(ext.logical_height(), 2160);
    assert_eq!(
        mgr.mode(),
        DesktopModeState::ExtendedDesktop4K {
            external_output: "DP-2".into(),
            external_display_id: 2,
        }
    );

    let geoms = mgr.layout_geometries();
    assert_eq!(geoms.len(), 2);
    assert_eq!(geoms[0].name, "DSI-1");
    assert_eq!((geoms[0].width, geoms[0].height, geoms[0].refresh_mhz), (1080, 2412, 120_000));
    assert_eq!((geoms[0].pos_x, geoms[0].pos_y), (0, 0));
    assert_eq!(geoms[1].name, "DP-2");
    assert_eq!((geoms[1].width, geoms[1].height, geoms[1].refresh_mhz), (3840, 2160, 60_000));
    assert_eq!((geoms[1].pos_x, geoms[1].pos_y), (480, 0));

    // Cannot detach internal primary OLED display 0
    assert!(mgr.detach_external_display(0).is_err());

    // Detach external monitor -> back to PhoneOnly
    mgr.detach_external_display(2).unwrap();
    assert_eq!(mgr.mode(), DesktopModeState::PhoneOnly);
}

#[test]
fn window_embedding_hard_blocks_banking_passwords_flag_secure_and_volte() {
    let guard = WindowEmbeddingGuard::new();

    for pkg in [
        "com.example.bank",
        "com.example.bank.auth",
        "com.example.bank.pay",
        "com.example.egov",
        "com.example.eid.identity",
        "com.example.eid.docs",
        "com.google.android.apps.authenticator2",
        "com.github.android",
        "com.azure.authenticator",
        "com.okta.android.auth",
        "com.duosecurity.duomobile",
        "com.x8bit.bitwarden",
        "com.bitwarden.desktop",
        "com.kunzisoft.keepass.free",
        "com.onepassword.android",
        "com.android.settings.biometrics",
    ] {
        let dec = guard.evaluate(&WindowEmbedRequest {
            package_name: pkg.into(),
            is_flag_secure: false,
            is_biometric_or_keyguard: false,
            is_active_voice_call: false,
        });
        assert!(
            matches!(
                dec,
                EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                    reason: BlockReason::ProtectedBankingOrCredentialPackage(_),
                    target_display_id: 0
                }
            ),
            "expected hard block for {pkg}, got {dec:?}"
        );
    }

    // FLAG_SECURE hard block even for normal app
    assert!(matches!(
        guard.evaluate(&WindowEmbedRequest {
            package_name: "org.signal.app".into(),
            is_flag_secure: true,
            is_biometric_or_keyguard: false,
            is_active_voice_call: false,
        }),
        EmbeddingDecision::FallbackToPrimaryNativeDisplay {
            reason: BlockReason::FlagSecureWindow,
            target_display_id: 0
        }
    ));

    // VoLTE dialer / active voice call hard block
    assert!(matches!(
        guard.evaluate(&WindowEmbedRequest {
            package_name: "com.example.oem.dialer".into(),
            is_flag_secure: false,
            is_biometric_or_keyguard: false,
            is_active_voice_call: false,
        }),
        EmbeddingDecision::FallbackToPrimaryNativeDisplay {
            reason: BlockReason::VoLteOrTelephonyCallScreen(_),
            target_display_id: 0
        }
    ));
}

#[test]
fn virtual_display_window_bridge_lifecycle_resize_input_and_runtime_flag_secure_revocation() {
    let mut bridge = VirtualDisplayWindowBridge::default();

    // Example Bank never creates a VirtualDisplay
    let tb = bridge
        .open_window(
            &WindowEmbedRequest {
                package_name: "com.example.bank".into(),
                is_flag_secure: false,
                is_biometric_or_keyguard: false,
                is_active_voice_call: false,
            },
            900,
            1400,
            320,
        )
        .unwrap();
    assert!(matches!(
        tb,
        OpenWindowResult::RedirectedToNativePrimary { display_id: 0, .. }
    ));
    assert_eq!(bridge.active_windows().len(), 0);

    // Regular Android app embeds cleanly in Hyprland
    let opened = bridge
        .open_window(
            &WindowEmbedRequest {
                package_name: "org.osmand.plus".into(),
                is_flag_secure: false,
                is_biometric_or_keyguard: false,
                is_active_voice_call: false,
            },
            1000,
            800,
            320,
        )
        .unwrap();
    let win = match opened {
        OpenWindowResult::Embedded(w) => w,
        other => panic!("expected Embedded, got {other:?}"),
    };
    assert!(win.virtual_display_id >= 100);

    // Hyprland resizes tile -> VirtualDisplay resizes
    let resized = bridge.resize_window(win.window_id, 1920, 1080).unwrap();
    assert_eq!((resized.width, resized.height), (1920, 1080));

    // Pointer click routes to VirtualDisplay with clamping
    let (vd_id, routed) = bridge
        .route_input(
            win.window_id,
            &WindowInputEvent::PointerClick {
                x: 5000,
                y: 500,
                button: 272,
            },
        )
        .unwrap();
    assert_eq!(vd_id, win.virtual_display_id);
    assert_eq!(
        routed,
        WindowInputEvent::PointerClick {
            x: 1919,
            y: 500,
            button: 272
        }
    );

    // Normal frame commit succeeds
    assert!(bridge.on_frame_commit(win.window_id, false).unwrap().is_none());

    // Runtime FLAG_SECURE escalation tears down VirtualDisplay and redirects to display 0
    let revoked = bridge
        .on_frame_commit(win.window_id, true)
        .unwrap()
        .expect("must return redirect");
    assert!(matches!(
        revoked,
        OpenWindowResult::RedirectedToNativePrimary {
            reason: BlockReason::FlagSecureWindow,
            display_id: 0,
            ..
        }
    ));
    assert_eq!(bridge.active_windows().len(), 0);
}

#[test]
fn damage_tracker_skips_static_4k_frames_and_coalesces_dirty_rects() {
    use andy_display::damage::{DamageRect, DamageTracker, FrameCommitAdvice};
    let mut dt = DamageTracker::new(3840, 2160);
    // Static screen -> skip GPU draw -> LTPO 1 Hz idle!
    assert_eq!(dt.evaluate_commit(), FrameCommitAdvice::SkipUnchangedFrame);
    assert_eq!(dt.skipped_frames(), 1);

    // Two nearby cursor/text rects coalesce into one tight bounding box
    dt.add_damage(DamageRect { x: 100, y: 200, width: 50, height: 20 });
    dt.add_damage(DamageRect { x: 140, y: 210, width: 60, height: 30 });
    match dt.evaluate_commit() {
        FrameCommitAdvice::PartialDamage { bounding_box, dirty_pct } => {
            assert_eq!(bounding_box, DamageRect { x: 100, y: 200, width: 100, height: 40 });
            assert!(dirty_pct < 0.1);
        }
        other => panic!("expected PartialDamage, got {other:?}"),
    }

    // Fullscreen video damage promotes to FullFrame
    dt.add_damage(DamageRect { x: 0, y: 0, width: 3840, height: 2160 });
    assert_eq!(dt.evaluate_commit(), FrameCommitAdvice::FullFrame);
}

#[test]
fn input_resampler_coalesces_1000hz_mouse_and_prevents_overshoot_on_reversal() {
    use andy_display::input_resampler::{InputResampler, RawInputSample};
    let mut r = InputResampler::for_refresh_hz(60);
    // 16 raw 1000Hz samples in one 16.66ms frame moving right at 10 px/ms
    for ms in 1..=16u64 {
        r.push_raw(RawInputSample {
            timestamp_ns: ms * 1_000_000,
            x: (ms as f32) * 10.0,
            y: 500.0,
        });
    }
    let out = r.resample_at_vsync(16_666_667).unwrap();
    assert!(out.predicted);
    assert_eq!(out.coalesced_raw_count, 16);
    assert!((out.x - 166.6667).abs() < 0.2, "got x={}", out.x);
    assert!(r.coalescing_ratio() >= 16.0);

    // Sharp direction reversal must suppress prediction (zero overshoot!)
    r.push_raw(RawInputSample {
        timestamp_ns: 17_000_000,
        x: 150.0,
        y: 500.0,
    });
    let rev = r.resample_at_vsync(18_000_000).unwrap();
    assert!(!rev.predicted);
    assert_eq!(rev.x, 150.0);
}
