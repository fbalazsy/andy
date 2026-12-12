use andy_ota::ab_slot::{AbSlot, AbSlotController, PostBootHealthCheck, Tier2OtaApproval};
use andy_ota::crypto::OtaSigningKey;
use andy_ota::delta::{apply_delta_bundle, build_delta_bundle};
use andy_ota::manifest::{build_payload_and_manifest, verify_payload_file};
use andy_ota::transport::{fetch_and_verify_ota, fetch_and_verify_ota_single_pass, OtaPushServer};
use p256::ecdsa::SigningKey as P256SigningKey;
use rand::rngs::OsRng;
use std::fs;
use tempfile::tempdir;

#[tokio::test]
async fn signed_ota_streaming_ed25519_tier2_biometric_and_ab_slot_lifecycle() {
    let dir = tempdir().unwrap();

    // Create synthetic partition images strictly in TMPDIR (never touching keys/ or real images).
    let sys_img = dir.path().join("system.part");
    let ext_img = dir.path().join("system_ext.part");
    let prod_img = dir.path().join("product.part");
    fs::write(&sys_img, vec![0xA5u8; 180_000]).unwrap();
    fs::write(&ext_img, vec![0x5Au8; 64_000]).unwrap();
    fs::write(&prod_img, vec![0x3Cu8; 32_000]).unwrap();

    let payload_path = dir.path().join("ota-payload.bin");
    let manifest = build_payload_and_manifest(
        "refphone",
        "andy-ref-20261206-v2",
        42,
        &[
            ("system", &sys_img),
            ("system_ext", &ext_img),
            ("product", &prod_img),
        ],
        &payload_path,
    )
    .unwrap();
    assert_eq!(manifest.partitions.len(), 3);
    assert_eq!(manifest.payload_size_bytes, 276_000);

    // Sign with ephemeral Ed25519 key
    let ota_key = OtaSigningKey::generate_ephemeral_ed25519();
    let ota_pub = ota_key.verifying_key();
    let bundle = ota_key.sign_manifest(manifest.clone(), "ephemeral-test-ed25519");

    // Start local streaming OTA server requiring peer header (simulating Tailscale mTLS peer identity)
    let srv = OtaPushServer::start(
        "127.0.0.1:0",
        bundle.clone(),
        payload_path.clone(),
        Some("workstation".into()),
    )
    .await
    .unwrap();

    // Unauthorized peer is rejected with 403
    let rx_bad = dir.path().join("rx-bad.bin");
    assert!(
        fetch_and_verify_ota(srv.addr(), "rogue-peer", &ota_pub, "refphone", 40, &rx_bad)
            .await
            .is_err()
    );

    // Rollback downgrade (min floor 43 > manifest 42) is rejected
    assert!(
        fetch_and_verify_ota(srv.addr(), "workstation", &ota_pub, "refphone", 43, &rx_bad)
            .await
            .is_err()
    );

    // Authorized peer streams via 128 KiB Range chunks and verifies signature + per-partition SHA-256
    let rx_ok = dir.path().join("rx-ok.bin");
    let verified = fetch_and_verify_ota(srv.addr(), "workstation", &ota_pub, "refphone", 40, &rx_ok)
        .await
        .expect("verified OTA download");
    assert_eq!(verified.manifest.build_id, "andy-ref-20261206-v2");

    // Check update_engine headers
    let headers = verified.manifest.update_engine_headers(true);
    assert!(headers.iter().any(|h| h == "SWITCH_SLOT_ON_REBOOT=1"));
    assert!(headers.iter().any(|h| h == "OMANDY_DEVICE=refphone"));
    assert!(headers.iter().any(|h| h.starts_with("FILE_HASH=")));

    // 1-bit tamper detection on downloaded payload
    let mut corrupted = fs::read(&rx_ok).unwrap();
    corrupted[100_000] ^= 0x01;
    let corrupt_path = dir.path().join("rx-corrupt.bin");
    fs::write(&corrupt_path, corrupted).unwrap();
    assert!(verify_payload_file(&verified.manifest, &corrupt_path).is_err());

    srv.stop().await;

    // A/B slot controller: Tier-2 hardware biometric approval is MANDATORY
    let tee_sk = P256SigningKey::random(&mut OsRng);
    let tee_vk = *tee_sk.verifying_key();
    let mut slots = AbSlotController::new(AbSlot::A, 40);

    // Without Tier-2 approval -> REJECTED
    assert!(slots
        .stage_verified_ota(&verified.manifest, None, &tee_vk, 1_900_000_000)
        .is_err());

    // With valid Tier-2 biometric approval -> staged to inactive slot B
    let ap = Tier2OtaApproval::sign_for_test(
        &tee_sk,
        "ota-ch-1",
        &verified.manifest,
        AbSlot::B,
        1_900_000_090,
    );
    let target = slots
        .stage_verified_ota(&verified.manifest, Some(&ap), &tee_vk, 1_900_000_000)
        .unwrap();
    assert_eq!(target, AbSlot::B);

    // Reboot into B, then simulate 3 unhealthy boots (post-boot health gate failed) -> automatic rollback to A!
    assert_eq!(slots.reboot_into_pending().unwrap(), AbSlot::B);
    let bad_health = PostBootHealthCheck {
        surface_host_ready: true,
        telephony_ims_registered: true,
        tatra_rasp_clean: false,
        avb_verified: true,
    };
    assert_eq!(slots.report_boot_health(bad_health), AbSlot::B); // tries left: 2
    assert_eq!(slots.report_boot_health(bad_health), AbSlot::B); // tries left: 1
    assert_eq!(slots.report_boot_health(bad_health), AbSlot::A); // auto-rolled back to A!
    assert_eq!(slots.current_rollback_index, 40);

    // Now test healthy boot commit with ECDSA P-256 signed manifest
    let ota_p256 = OtaSigningKey::generate_ephemeral_p256();
    let p256_bundle = ota_p256.sign_manifest(manifest.clone(), "ephemeral-test-p256");
    ota_p256
        .verifying_key()
        .verify_bundle(&p256_bundle, "refphone", 40)
        .expect("ECDSA P-256 manifest verifies");

    let target2 = slots
        .stage_verified_ota(&p256_bundle.manifest, Some(&ap), &tee_vk, 1_900_000_000)
        .unwrap();
    assert_eq!(target2, AbSlot::B);
    slots.reboot_into_pending().unwrap();
    let good_health = PostBootHealthCheck {
        surface_host_ready: true,
        telephony_ims_registered: true,
        tatra_rasp_clean: true,
        avb_verified: true,
    };
    assert_eq!(slots.report_boot_health(good_health), AbSlot::B);
    assert!(slots.boot_verified);
    assert_eq!(slots.current_rollback_index, 42);
}

#[tokio::test]
async fn fastcdc_delta_ota_achieves_over_10x_bandwidth_reduction_across_shifted_offsets() {
    let dir = tempdir().unwrap();

    // Build a deterministic pseudo-random 4 MiB "base" partition image (incompressible noise so
    // raw gzip wouldn't cheat; real savings MUST come from FastCDC content-defined deduplication!).
    let mut base = vec![0u8; 4 * 1024 * 1024];
    let mut x: u64 = 0x1234_5678_9ABC_DEF0;
    for chunk in base.chunks_exact_mut(8) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        chunk.copy_from_slice(&x.to_le_bytes());
    }

    // Create a "new build" target image with:
    //  1) An inserted 4096-byte shift near the beginning (destroys naive fixed-block diffing!)
    //  2) One modified 64 KiB updated APK/binary region in the middle (~1.6% changed)
    let mut target = Vec::with_capacity(base.len() + 4096);
    target.extend_from_slice(&base[..512 * 1024]);
    target.extend_from_slice(&vec![0xEFu8; 4096]); // byte-offset shift!
    target.extend_from_slice(&base[512 * 1024..2 * 1024 * 1024]);
    let mut patch_block = vec![0u8; 64 * 1024];
    for (i, b) in patch_block.iter_mut().enumerate() {
        *b = ((i * 31) ^ 0x5A) as u8;
    }
    target.extend_from_slice(&patch_block);
    target.extend_from_slice(&base[2 * 1024 * 1024 + 64 * 1024..]);

    let base_path = dir.path().join("base.part");
    let target_out = dir.path().join("reconstructed.part");
    fs::write(&base_path, &base).unwrap();

    let bundle = build_delta_bundle("refphone", &base, &target).unwrap();
    let ratio = bundle.bandwidth_reduction_factor();
    assert!(
        ratio >= 10.0,
        "FastCDC delta must achieve >=10x wire reduction on shifted incremental build (got {ratio:.1}x, wire={} bytes vs target={} bytes)",
        bundle.total_wire_bytes(),
        target.len()
    );

    // Reconstruct target byte-for-byte and verify single-pass SHA-256!
    let written = apply_delta_bundle(&base_path, &bundle, &target_out).unwrap();
    assert_eq!(written as usize, target.len());
    assert_eq!(fs::read(&target_out).unwrap(), target);

    // Also verify single-pass streaming OTA transport on loopback
    let payload_path = dir.path().join("singlepass.bin");
    let manifest = build_payload_and_manifest("refphone", "v2-sp", 50, &[("system", &target_out)], &payload_path).unwrap();
    let key = OtaSigningKey::generate_ephemeral_ed25519();
    let signed = key.sign_manifest(manifest, "k1");
    let srv = OtaPushServer::start("127.0.0.1:0", signed, payload_path, Some("workstation".into())).await.unwrap();
    let rx = dir.path().join("sp-rx.bin");
    let verified = fetch_and_verify_ota_single_pass(srv.addr(), "workstation", &key.verifying_key(), "refphone", 49, &rx).await.unwrap();
    assert_eq!(verified.manifest.build_id, "v2-sp");
    srv.stop().await;
}
