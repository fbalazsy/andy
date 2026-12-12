//! OPT-F: VSYNC-Aligned High-Frequency Input Resampler & Bounded Velocity Predictor.
//!
//! Coalesces 240 Hz touchscreen / 125 Hz Bluetooth mouse / 1000 Hz USB-C mouse streams into
//! exact VSYNC-timestamped events (`120 Hz` OLED or `60 Hz` 4K Pocket-PC), eliminating
//! beat-frequency aliasing jitter while cutting Wayland IPC wakeups by 2x-16.7x!

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RawInputSample {
    pub timestamp_ns: u64,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResampledInput {
    pub vsync_ns: u64,
    pub x: f32,
    pub y: f32,
    pub coalesced_raw_count: usize,
    pub predicted: bool,
}

pub struct InputResampler {
    /// Maximum forward prediction horizon (capped at <= 0.5 frame period to prevent overshoot).
    max_prediction_ns: u64,
    history: Vec<RawInputSample>,
    raw_received: u64,
    resampled_emitted: u64,
}

impl InputResampler {
    pub fn for_refresh_hz(refresh_hz: u32) -> Self {
        let hz = refresh_hz.clamp(24, 240) as u64;
        let frame_ns = 1_000_000_000u64 / hz;
        Self {
            max_prediction_ns: frame_ns / 2,
            history: Vec::with_capacity(32),
            raw_received: 0,
            resampled_emitted: 0,
        }
    }

    pub fn push_raw(&mut self, sample: RawInputSample) {
        self.raw_received += 1;
        if let Some(last) = self.history.last() {
            if sample.timestamp_ns < last.timestamp_ns {
                return; // Reject out-of-order stale sample
            }
        }
        self.history.push(sample);
        if self.history.len() > 64 {
            let drain = self.history.len() - 32;
            self.history.drain(0..drain);
        }
    }

    /// Emits a single VSYNC-aligned interpolated or bounded-predicted sample and clears
    /// consumed raw events (keeping the last 2 samples for velocity continuity).
    pub fn resample_at_vsync(&mut self, vsync_ns: u64) -> Option<ResampledInput> {
        let count = self.history.len();
        if count == 0 {
            return None;
        }
        self.resampled_emitted += 1;

        let res = if count == 1 {
            let s = self.history[0];
            ResampledInput {
                vsync_ns,
                x: s.x,
                y: s.y,
                coalesced_raw_count: 1,
                predicted: false,
            }
        } else if let Some(idx) = self
            .history
            .windows(2)
            .position(|w| w[0].timestamp_ns <= vsync_ns && vsync_ns <= w[1].timestamp_ns)
        {
            // Exact linear interpolation between bracketing samples
            let s0 = self.history[idx];
            let s1 = self.history[idx + 1];
            let dt = s1.timestamp_ns.saturating_sub(s0.timestamp_ns);
            let alpha = if dt == 0 {
                1.0
            } else {
                (vsync_ns - s0.timestamp_ns) as f32 / (dt as f32)
            };
            ResampledInput {
                vsync_ns,
                x: s0.x + (s1.x - s0.x) * alpha,
                y: s0.y + (s1.y - s0.y) * alpha,
                coalesced_raw_count: count,
                predicted: false,
            }
        } else {
            // Bounded velocity prediction forward to upcoming VSYNC
            let s0 = self.history[count - 2];
            let s1 = self.history[count - 1];
            let dt = s1.timestamp_ns.saturating_sub(s0.timestamp_ns);
            let lead = vsync_ns.saturating_sub(s1.timestamp_ns);
            // Suppress prediction on sharp reversal (dot product of last 2 segments < 0)
            let reversing = if count >= 3 {
                let sm = self.history[count - 3];
                let d1x = s0.x - sm.x;
                let d1y = s0.y - sm.y;
                let d2x = s1.x - s0.x;
                let d2y = s1.y - s0.y;
                (d1x * d2x + d1y * d2y) < 0.0
            } else {
                false
            };

            if dt == 0 || lead == 0 || reversing {
                ResampledInput {
                    vsync_ns,
                    x: s1.x,
                    y: s1.y,
                    coalesced_raw_count: count,
                    predicted: false,
                }
            } else {
                let clamped_lead = lead.min(self.max_prediction_ns) as f32;
                let inv_dt = 1.0 / (dt as f32);
                ResampledInput {
                    vsync_ns,
                    x: s1.x + (s1.x - s0.x) * inv_dt * clamped_lead,
                    y: s1.y + (s1.y - s0.y) * inv_dt * clamped_lead,
                    coalesced_raw_count: count,
                    predicted: true,
                }
            }
        };

        // Retain only the newest 2 samples as velocity anchors for the next VSYNC.
        if self.history.len() > 2 {
            let keep_from = self.history.len() - 2;
            self.history.drain(0..keep_from);
        }
        Some(res)
    }

    pub fn clear(&mut self) {
        self.history.clear();
    }

    pub fn coalescing_ratio(&self) -> f64 {
        (self.raw_received as f64) / (self.resampled_emitted.max(1) as f64)
    }
}
