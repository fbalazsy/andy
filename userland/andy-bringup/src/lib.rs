//! `andy-bringup` — Zero-Python, zero-systemd lightweight bringup & session orchestrator.
//!
//! Keeps first-boot bringup on ANY ARM64 phone minimal, deterministic, and sub-second:
//! - `socket_activator`: Pure-Rust single-`epoll` `sd_listen_fds` multi-socket lazy activator
//!   (replaces Python3 `lazy-socket-activate.py`, saving ~25 MiB RAM & ~150 ms per service)
//! - `doctor`: <5 ms hardware/kernel/socket/compositor pre-flight diagnostic (`andy doctor`)
//! - `session`: Deterministic session bringup planner & launcher (`andy boot` / `andy-session`).

pub mod doctor;
pub mod dsu;
pub mod session;
pub mod socket_activator;
