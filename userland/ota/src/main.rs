//! CLI entrypoint for `andy-ota` (`andy ota`) — manifest inspection & payload verification.

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    andy_ota::run_cli(&args)
}
