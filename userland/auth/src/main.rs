//! `andy-tee` (`andy auth` / `andy-auth`):
//!   - `andy-tee challenge ...`
//!   - `andy-tee verify ...`
//!   - `andy-tee pam ...` (`pam_exec.so` helper for `sudo`)
//!   - `andy-tee polkit ...` (polkit authorization helper)
//!   - `andy-tee ssh-proxy ...` (confirmation-gated `ssh-agent` proxy)

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    andy_tee::run_cli(&args)
}
