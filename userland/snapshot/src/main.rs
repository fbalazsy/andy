//! CLI entrypoint for `andy-snapshot` (`andy snapshot`):
//!   andy-snapshot create [--label pre-pacman] [--backend hardlink|tar-zstd] [--pin]
//!   andy-snapshot list
//!   andy-snapshot verify <ID>
//!   andy-snapshot rollback <ID>
//!   andy-snapshot rescue [--force]
//!   andy-snapshot prune [--keep N]
//!   andy-snapshot diff <ID>

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    andy_snap::run_cli(&args)
}
