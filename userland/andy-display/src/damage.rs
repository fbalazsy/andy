//! OPT-E: Dirty-Region Damage Coalescer & Adaptive LTPO 1-120 Hz Frame Pacer for `andy-display`.
//!
//! Eliminates full-4K (`3840x2160` = 33.2 MiB RGBA!) recomposition on small UI changes
//! (cursor blink, typing) and drops static screens cleanly to 0 GPU draws / 1 Hz LTPO refresh.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DamageRect {
    pub fn area(self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }

    pub fn union(self, other: Self) -> Self {
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = (self.x + self.width).max(other.x + other.width);
        let y2 = (self.y + self.height).max(other.y + other.height);
        Self {
            x: x1,
            y: y1,
            width: x2.saturating_sub(x1),
            height: y2.saturating_sub(y1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum FrameCommitAdvice {
    /// Zero damage since last commit -> skip GPU composite entirely & allow LTPO 1 Hz idle!
    SkipUnchangedFrame,
    /// Partial dirty region -> scissor/partial-damage upload only `dirty_pct` of screen pixels.
    PartialDamage {
        bounding_box: DamageRect,
        dirty_pct: f32,
    },
    /// >65% of screen damaged -> full-frame swapchain commit.
    FullFrame,
}

pub struct DamageTracker {
    surface_width: u32,
    surface_height: u32,
    pending_bbox: Option<DamageRect>,
    skipped_frames: u64,
    partial_frames: u64,
    full_frames: u64,
}

impl DamageTracker {
    pub fn new(surface_width: u32, surface_height: u32) -> Self {
        Self {
            surface_width: surface_width.max(1),
            surface_height: surface_height.max(1),
            pending_bbox: None,
            skipped_frames: 0,
            partial_frames: 0,
            full_frames: 0,
        }
    }

    pub fn add_damage(&mut self, rect: DamageRect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let clamped_x = rect.x.min(self.surface_width);
        let clamped_y = rect.y.min(self.surface_height);
        let clamped = DamageRect {
            x: clamped_x,
            y: clamped_y,
            width: rect.width.min(self.surface_width.saturating_sub(clamped_x)),
            height: rect.height.min(self.surface_height.saturating_sub(clamped_y)),
        };
        if clamped.area() == 0 {
            return;
        }
        self.pending_bbox = Some(match self.pending_bbox {
            Some(prev) => prev.union(clamped),
            None => clamped,
        });
    }

    /// Consumes accumulated damage for the upcoming VSYNC and returns the minimal GPU work plan.
    pub fn evaluate_commit(&mut self) -> FrameCommitAdvice {
        let Some(bbox) = self.pending_bbox.take() else {
            self.skipped_frames += 1;
            return FrameCommitAdvice::SkipUnchangedFrame;
        };
        let total = (self.surface_width as u64) * (self.surface_height as u64);
        let pct = ((bbox.area() as f64 / total.max(1) as f64) * 100.0) as f32;
        if pct >= 65.0 {
            self.full_frames += 1;
            FrameCommitAdvice::FullFrame
        } else {
            self.partial_frames += 1;
            FrameCommitAdvice::PartialDamage {
                bounding_box: bbox,
                dirty_pct: pct,
            }
        }
    }

    pub fn skipped_frames(&self) -> u64 {
        self.skipped_frames
    }

    pub fn partial_frames(&self) -> u64 {
        self.partial_frames
    }

    pub fn full_frames(&self) -> u64 {
        self.full_frames
    }
}
