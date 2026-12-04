mod config;
mod dashboard;
mod discord;
mod news;
mod xlsx;

use std::time::Instant;

use anyhow::Result;
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{HubConfig, LogFormat},
    dashboard::spawn_dashboard_server,
    discord::DiscordNotifier,
};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = HubConfig::from_env()?;
    init_tracing(config.log_format);

    info!(
        dashboard_bind = %config.dashboard_bind,
        lp_peers = config.lp_peers.len(),
        trade_peers = config.trade_peers.len(),
        hl_peers = config.hl_peers.len(),
        "Starting Crypto Bot Unified Dashboard Hub (Zero-RPC Aggregator)"
    );

    let discord = DiscordNotifier::initialize(config.discord_webhook_url.clone())?;
    let started_at = Instant::now();
    let _dashboard_handle = spawn_dashboard_server(
        config.dashboard_bind.clone(),
        config.lp_peers.clone(),
        config.trade_peers.clone(),
        config.hl_peers.clone(),
        discord,
        started_at,
    )
    .await?;

    shutdown_signal().await;
    info!("Dashboard hub shutdown signal handled cleanly. Exiting.");
    Ok(())
}

fn init_tracing(log_format: LogFormat) {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,dashboard_hub=debug"));

    match log_format {
        LogFormat::Pretty => {
            fmt()
                .with_env_filter(env_filter)
                .with_target(false)
                .compact()
                .init();
        }
        LogFormat::Json => {
            fmt()
                .with_env_filter(env_filter)
                .json()
                .with_current_span(false)
                .init();
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
