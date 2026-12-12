use andy_cam::fd_pass::{recv_with_fd, send_with_fd};
use andy_cam::protocol::{
    reference_default_sensors, CameraControlRequest, CameraControlResponse,
};
use andy_cam::ring::{FrameWakeup, PixelFormat, SharedFrameRing};
use andy_cam::synthetic::generate_test_frame;
use std::os::unix::net::UnixStream;

#[test]
fn scm_rights_memfd_ring_handoff_and_synthetic_nv12_stream() {
    let (producer_sock, consumer_sock) = UnixStream::pair().expect("AF_UNIX socketpair");

    // 1. Producer creates triple-buffered 1280x720 NV12 ring and sends FD + control JSON via SCM_RIGHTS.
    let producer_ring = SharedFrameRing::create(1280, 720, PixelFormat::Nv12, 3).unwrap();
    let ready_msg = CameraControlResponse::StreamReady {
        sensor_id: "0".into(),
        width: 1280,
        height: 720,
        fps: 30,
        format: "NV12".into(),
        slot_count: 3,
    };
    let payload = serde_json::to_vec(&ready_msg).unwrap();
    send_with_fd(&producer_sock, &payload, producer_ring.raw_fd()).expect("send SCM_RIGHTS FD");

    // 2. Consumer receives control JSON + attached memfd FD and maps the exact same ring.
    let mut buf = [0u8; 4096];
    let (n, maybe_fd) = recv_with_fd(&consumer_sock, &mut buf).expect("recv SCM_RIGHTS FD");
    let decoded: CameraControlResponse = serde_json::from_slice(&buf[..n]).unwrap();
    assert_eq!(decoded, ready_msg);
    let consumer_ring = SharedFrameRing::attach(maybe_fd.expect("attached memfd")).unwrap();

    // 3. Stream 8 synthetic NV12 frames and verify byte-exact delivery.
    for i in 0..8u64 {
        let frame = generate_test_frame(1280, 720, PixelFormat::Nv12, i);
        let seq = producer_ring
            .push_frame((i + 1) * 33_333_333, &frame)
            .unwrap();
        assert_eq!(seq, i + 1);

        let rx = consumer_ring
            .pop_frame()
            .unwrap()
            .expect("consumer must see pushed frame");
        assert_eq!(rx.seq, seq);
        assert_eq!(rx.width, 1280);
        assert_eq!(rx.height, 720);
        assert_eq!(rx.format, PixelFormat::Nv12);
        assert_eq!(rx.data, frame);
    }

    // No extra frame pending
    assert!(consumer_ring.pop_frame().unwrap().is_none());
}

#[test]
fn ring_backpressure_drops_stale_frames_and_delivers_latest_cleanly() {
    let ring = SharedFrameRing::create(320, 240, PixelFormat::Rgba8888, 3).unwrap();
    let mut last_expected = Vec::new();
    for i in 0..6u64 {
        let f = generate_test_frame(320, 240, PixelFormat::Rgba8888, i);
        ring.push_frame(i * 16_666_666, &f).unwrap();
        last_expected = f;
    }
    assert!(ring.dropped_frames() >= 3);
    let latest = ring.pop_frame().unwrap().expect("latest frame available");
    assert_eq!(latest.seq, 6);
    assert_eq!(latest.data, last_expected);
}

#[test]
fn pong_sensor_inventory_and_control_serialization() {
    let sensors = reference_default_sensors();
    assert_eq!(sensors.len(), 3);
    assert_eq!(sensors[0].facing, "back");
    assert_eq!(sensors[1].facing, "front");

    let req = CameraControlRequest::OpenStream {
        sensor_id: "0".into(),
        width: 1920,
        height: 1080,
        fps: 30,
        format: "NV12".into(),
        hdr: true,
    };
    let wire = serde_json::to_string(&req).unwrap();
    let roundtrip: CameraControlRequest = serde_json::from_str(&wire).unwrap();
    assert_eq!(roundtrip, req);
}

#[test]
fn seqlock_zero_copy_in_place_and_eventfd_wakeup_1080p() {
    let ring = SharedFrameRing::create(1920, 1080, PixelFormat::Nv12, 3).unwrap();
    let wakeup = FrameWakeup::new().unwrap();
    let frame_sz = PixelFormat::Nv12.frame_bytes(1920, 1080);

    // Zero-copy write_frame_in_place + zero-copy borrow + eventfd zero-polling wakeup
    for i in 1..=10u64 {
        let seq = ring
            .write_frame_in_place(i * 16_666_666, |dst| {
                dst[0] = i as u8;
                dst[frame_sz - 1] = (i as u8).wrapping_mul(3);
                frame_sz
            })
            .unwrap();
        wakeup.signal().unwrap();
        assert!(wakeup.wait(100).unwrap());

        let check = ring
            .with_latest_frame_zero_copy(|meta, slice| {
                assert_eq!(meta.seq, seq);
                assert_eq!(meta.byte_len, frame_sz);
                assert_eq!(slice[0], i as u8);
                assert_eq!(slice[frame_sz - 1], (i as u8).wrapping_mul(3));
                slice.len()
            })
            .unwrap()
            .expect("zero-copy frame visible");
        assert_eq!(check, frame_sz);
    }
    // No pending signal -> wait times out immediately without busy-spinning
    assert!(!wakeup.wait(1).unwrap());
}

#[test]
fn dmabuf_64b_descriptor_ring_zero_pixel_copy_handoff() {
    use andy_cam::ring::{DmaBufDescRing, DmaBufFrameDesc};
    let ring = DmaBufDescRing::new(4);
    for i in 1..=12u64 {
        ring.publish(DmaBufFrameDesc {
            seq: i,
            pts_ns: i * 16_666_666,
            dmabuf_slot: (i % 3) as u32,
            width: 3840,
            height: 2160,
            drm_fourcc: 0x3231564E,
            y_offset: 0,
            y_stride: 3840,
            uv_offset: 3840 * 2160,
            uv_stride: 3840,
            drm_modifier: 1,
            acquire_fence_id: 7,
            flags: 0,
        });
        let rx = ring.consume().expect("desc available");
        assert_eq!(rx.seq, i);
        assert_eq!(rx.width, 3840);
    }
    assert!(ring.consume().is_none());
}

#[test]
fn nv12_zero_copy_y_plane_4x_downscale_and_motion_gate() {
    use andy_cam::luma::{borrow_nv12_y_plane, downscale_y_plane_4x, luma_motion_mad};
    let f1 = generate_test_frame(640, 480, PixelFormat::Nv12, 0);
    let f2 = generate_test_frame(640, 480, PixelFormat::Nv12, 0);
    let f3 = generate_test_frame(640, 480, PixelFormat::Nv12, 5);

    let y1 = borrow_nv12_y_plane(&f1, 640, 480).unwrap();
    let y2 = borrow_nv12_y_plane(&f2, 640, 480).unwrap();
    let y3 = borrow_nv12_y_plane(&f3, 640, 480).unwrap();

    let mut s1 = Vec::new();
    let mut s2 = Vec::new();
    let mut s3 = Vec::new();
    downscale_y_plane_4x(y1, 640, 480, &mut s1);
    downscale_y_plane_4x(y2, 640, 480, &mut s2);
    downscale_y_plane_4x(y3, 640, 480, &mut s3);
    assert_eq!(s1.len(), 160 * 120);
    assert_eq!(luma_motion_mad(&s1, &s2), 0.0); // Static frame -> sleep!
    assert!(luma_motion_mad(&s1, &s3) > 5.0);  // Moving scene -> wake QR/vision!
}
