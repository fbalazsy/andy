//! Control protocol over `/run/omandy/camera.sock` describing reference ARM64 phone
//! physical cameras (IMX890 main, JN1 ultrawide, IMX615 front) and stream parameters.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraSensorDescriptor {
    pub id: String,
    pub label: String,
    pub facing: String,
    pub max_width: u32,
    pub max_height: u32,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub supports_hdr: bool,
    pub supports_af: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum CameraControlRequest {
    ListSensors,
    OpenStream {
        sensor_id: String,
        width: u32,
        height: u32,
        fps: u32,
        format: String,
        hdr: bool,
    },
    SetAutofocus {
        sensor_id: String,
        mode: String,
    },
    CloseStream {
        sensor_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CameraControlResponse {
    Sensors {
        sensors: Vec<CameraSensorDescriptor>,
    },
    StreamReady {
        sensor_id: String,
        width: u32,
        height: u32,
        fps: u32,
        format: String,
        slot_count: u32,
    },
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}

/// Canonical reference ARM64 phone Camera2 sensor inventory.
pub fn reference_default_sensors() -> Vec<CameraSensorDescriptor> {
    vec![
        CameraSensorDescriptor {
            id: "0".into(),
            label: "Back Main (50MP OIS)".into(),
            facing: "back".into(),
            max_width: 4096,
            max_height: 3072,
            default_width: 1920,
            default_height: 1080,
            default_fps: 30,
            supports_hdr: true,
            supports_af: true,
        },
        CameraSensorDescriptor {
            id: "1".into(),
            label: "Front (32MP)".into(),
            facing: "front".into(),
            max_width: 3264,
            max_height: 2448,
            default_width: 1280,
            default_height: 720,
            default_fps: 30,
            supports_hdr: true,
            supports_af: false,
        },
        CameraSensorDescriptor {
            id: "2".into(),
            label: "Back Ultrawide (50MP Macro AF)".into(),
            facing: "back".into(),
            max_width: 4096,
            max_height: 3072,
            default_width: 1920,
            default_height: 1080,
            default_fps: 30,
            supports_hdr: true,
            supports_af: true,
        },
    ]
}
