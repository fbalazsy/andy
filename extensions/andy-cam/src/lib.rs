//! Stock Android Camera2 -> PipeWire zero-copy frame ring bridge for reference ARM64 phone.
//!
//! Preserves stock Qualcomm ISP, HDR, OIS, and autofocus by reading frames from Android
//! Camera2 (`ImageReader` / `AHardwareBuffer`) into a shared `memfd`/`dma-buf` triple-buffered
//! lock-free ring passed across `/run/omandy/camera.sock` via `SCM_RIGHTS`, then exposing it
//! as a standard PipeWire video source inside Arch Linux ARM for Firefox and QR scanners.

pub mod fd_pass;
pub mod luma;
pub mod protocol;
pub mod ring;
pub mod synthetic;
