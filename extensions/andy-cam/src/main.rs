//! CLI helper for `omandy-camera-bridge`: lists `refphone` sensors or runs a local synthetic
//! loopback benchmark over `memfd_create` + `SCM_RIGHTS`.

use andy_cam::protocol::reference_default_sensors;
use andy_cam::ring::{PixelFormat, SharedFrameRing};
use andy_cam::synthetic::generate_test_frame;
use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("list") => {
            println!(
                "{}",
                serde_json::to_string_pretty(&reference_default_sensors()).unwrap()
            );
            ExitCode::SUCCESS
        }
        Some("selftest") => {
            let ring = SharedFrameRing::create(640, 480, PixelFormat::Nv12, 3).unwrap();
            for i in 0..10u64 {
                let frame = generate_test_frame(640, 480, PixelFormat::Nv12, i);
                ring.push_frame(i * 33_333_333, &frame).unwrap();
                let got = ring.pop_frame().unwrap().expect("frame available");
                assert_eq!(got.seq, i + 1);
                assert_eq!(got.data.len(), frame.len());
            }
            println!("omandy-camera-bridge selftest OK (10 NV12 640x480 frames)");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Usage: omandy-camera-bridge <list|selftest>");
            ExitCode::from(2)
        }
    }
}
