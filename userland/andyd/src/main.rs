use andyd::daemon::{AndydConfig, AndydHandle};
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut cfg = AndydConfig::default_local("andy-phone");
    if let Ok(addr) = std::env::var("ANDYD_MESH_BIND") {
        cfg.mesh_bind_addr = addr;
    }
    if let Ok(sock) = std::env::var("ANDY_FRAMEWORK_SOCKET") {
        cfg.framework_socket = sock.into();
    }

    let handle = match AndydHandle::start(cfg).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("andyd startup failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "andyd {} running (single-process merged daemon, mesh={})",
        env!("CARGO_PKG_VERSION"),
        handle.mesh_addr()
    );
    let _ = tokio::signal::ctrl_c().await;
    handle.stop().await;
    ExitCode::SUCCESS
}
