//! Deterministic synthetic NV12 / RGBA8888 frame generator for offline camera bridge tests.

use crate::ring::PixelFormat;

pub fn generate_test_frame(width: u32, height: u32, format: PixelFormat, frame_idx: u64) -> Vec<u8> {
    let total = format.frame_bytes(width, height);
    let mut buf = vec![0u8; total];
    let w = width as usize;
    let h = height as usize;

    match format {
        PixelFormat::Nv12 => {
            // Luma (Y) plane: moving horizontal gradient + frame_idx stamp
            for y in 0..h {
                for x in 0..w {
                    buf[y * w + x] = ((x + y + (frame_idx as usize * 7)) & 0xff) as u8;
                }
            }
            // Interleaved UV chroma plane (h/2 rows of w bytes)
            let uv_offset = w * h;
            for y in 0..(h / 2) {
                for x in (0..w).step_by(2) {
                    buf[uv_offset + y * w + x] = (128u8).wrapping_add((frame_idx & 0x3f) as u8);
                    if x + 1 < w {
                        buf[uv_offset + y * w + x + 1] =
                            (128u8).wrapping_sub((frame_idx & 0x3f) as u8);
                    }
                }
            }
        }
        PixelFormat::Rgba8888 => {
            for y in 0..h {
                for x in 0..w {
                    let off = (y * w + x) * 4;
                    buf[off] = ((x + frame_idx as usize) & 0xff) as u8;
                    buf[off + 1] = ((y + frame_idx as usize * 3) & 0xff) as u8;
                    buf[off + 2] = 0x80;
                    buf[off + 3] = 0xff;
                }
            }
        }
    }
    buf
}
