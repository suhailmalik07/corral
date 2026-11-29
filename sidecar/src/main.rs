//! ie-sidecar — sits in front of ie-serve and fixes the API layer without touching the engine.
//!
//! Ports: clients keep using `:8090`; the engine moves to `:18090` (see `corral`).
//! This binary only wires up tracing, the listen address and graceful shutdown; the router,
//! proxy and rating pipeline live in [`ie_sidecar::app`].

use ie_sidecar::app::app;
use std::net::SocketAddr;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let listen: SocketAddr = std::env::var("IE_SIDECAR_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8090".into())
        .parse()
        .expect("IE_SIDECAR_LISTEN must be host:port");
    let upstream =
        std::env::var("IE_SIDECAR_UPSTREAM").unwrap_or_else(|_| "http://127.0.0.1:18090".into());

    let router = app(upstream.clone());
    let listener = TcpListener::bind(listen).await.unwrap_or_else(|e| {
        panic!("cannot listen on {listen}: {e}");
    });
    tracing::info!(%listen, %upstream, "ie-sidecar ready");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutting down");
}
