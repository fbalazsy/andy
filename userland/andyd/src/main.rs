use andyd::daemon::{AndydConfig, AndydHandle};
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut cfg = AndydConfig::default_local("andy-phone");
    if let Ok(addr) = std::env::var("ANDY_MESH_BIND").or_else(|_| std::env::var("ANDYD_MESH_BIND")) {
        if !addr.is_empty() {
            cfg.mesh_bind_addr = Some(addr);
        }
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

    let mesh_label = handle
        .mesh_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|| "disabled".into());
    println!(
        "andyd {} running (single-process merged daemon, mesh={})",
        env!("CARGO_PKG_VERSION"),
        mesh_label
    );
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    handle.stop().await;
    ExitCode::SUCCESS
}
