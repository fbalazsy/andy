//! `andy-display` — Phone- & ricing-agnostic multi-`wl_output` USB-C 4K Pocket-PC display manager,
//! dirty-region damage coalescer, and seamless per-app Android `VirtualDisplay` window bridge
//! with fail-closed `FLAG_SECURE` / sensitive-app / VoLTE protection.

pub mod damage;
pub mod guard;
pub mod input_resampler;
pub mod multi_output;
pub mod window_bridge;
