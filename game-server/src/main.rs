//! `game-server` entry point: WebSocket game server + Prometheus metrics.

mod config;
mod metrics;
mod rewind;
mod room;
mod transport;
mod ws;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};

use crate::config::Config;
use crate::metrics::Metrics;
use crate::ws::{build_metrics_router, build_router, AppState};

#[tokio::main]
async fn main() -> Result<()> {
    fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();

    let config = Arc::new(Config::from_env()?);
    let metrics = Arc::new(Metrics::new()?);
    let state = AppState::new(config.clone(), metrics.clone());

    let main_listener = TcpListener::bind(config.bind_addr).await?;
    let metrics_listener = TcpListener::bind(config.metrics_addr).await?;

    info!(
        bind = %config.bind_addr,
        metrics = %config.metrics_addr,
        max_rooms = config.max_rooms,
        max_clients_per_room = config.max_clients_per_room,
        max_conns_per_ip = config.max_conns_per_ip,
        max_rewind_ms = config.max_rewind_ms,
        "starting netcode-shooter WebSocket server"
    );

    let main_router = build_router(state.clone());
    let metrics_router = build_metrics_router(state);

    tokio::try_join!(
        async {
            axum::serve(
                main_listener,
                main_router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        },
        async {
            axum::serve(metrics_listener, metrics_router).await?;
            Ok::<(), anyhow::Error>(())
        }
    )?;

    Ok(())
}
