//! OPT-I: Zero-Copy NV12 Luma (Y-Plane) Fast Path for QR / PAY by square / Agent Vision.
//!
//! In NV12, bytes `[0..width*height]` are ALREADY contiguous 8-bit grayscale luma!
//! Borrowing the Y-plane directly + SIMD-friendly 4x4 box downscale + Mean Absolute Difference
//! (MAD) static-frame motion gate lets QR scanners and vision agents skip full RGBA conversion
//! and skip idle/static frames completely -> massive CPU & battery savings!

/// Zero-copy slice borrow of the contiguous Y (grayscale luma) plane from an NV12 frame.
#[inline]
pub fn borrow_nv12_y_plane(nv12: &[u8], width: usize, height: usize) -> Option<&[u8]> {
    let y_len = width.checked_mul(height)?;
    nv12.get(..y_len)
}

/// Fast 4x4 box-filter downscale of an NV12 Y-plane (`1920x1080` -> `480x270`) into a reusable
/// caller buffer (zero heap allocations in steady state, autovectorized on ARM64 NEON).
pub fn downscale_y_plane_4x(y_plane: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    let out_w = width / 4;
    let out_h = height / 4;
    out.resize(out_w * out_h, 0);
    if y_plane.len() < width * height || out_w == 0 || out_h == 0 {
        return;
    }

    for oy in 0..out_h {
        let base_y = oy * 4;
        let r0 = &y_plane[base_y * width..];
        let r1 = &y_plane[(base_y + 1) * width..];
        let r2 = &y_plane[(base_y + 2) * width..];
        let r3 = &y_plane[(base_y + 3) * width..];
        let dst_row = &mut out[oy * out_w..(oy + 1) * out_w];

        for ox in 0..out_w {
            let x = ox * 4;
            let sum = (r0[x] as u32 + r0[x + 1] as u32 + r0[x + 2] as u32 + r0[x + 3] as u32)
                + (r1[x] as u32 + r1[x + 1] as u32 + r1[x + 2] as u32 + r1[x + 3] as u32)
                + (r2[x] as u32 + r2[x + 1] as u32 + r2[x + 2] as u32 + r2[x + 3] as u32)
                + (r3[x] as u32 + r3[x + 1] as u32 + r3[x + 2] as u32 + r3[x + 3] as u32);
            dst_row[ox] = ((sum + 8) >> 4) as u8;
        }
    }
}

/// Computes Mean Absolute Difference (MAD, 0.0..255.0) between two downscaled luma previews.
/// Values below ~1.5 indicate a static scene -> vision/QR pipelines can sleep instead of decoding.
pub fn luma_motion_mad(prev: &[u8], curr: &[u8]) -> f32 {
    let n = prev.len().min(curr.len());
    if n == 0 {
        return 0.0;
    }
    let acc: u64 = prev[..n]
        .iter()
        .zip(&curr[..n])
        .map(|(&a, &b)| a.abs_diff(b) as u64)
        .sum();
    (acc as f64 / n as f64) as f32
}
