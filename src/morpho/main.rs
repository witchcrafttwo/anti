mod config;
mod contracts;
mod dashboard;
mod graphql;
mod scanner;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockNumberOrTag,
    providers::{DynProvider, Provider, ProviderBuilder, WsConnect},
};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use tokio::{
    sync::watch,
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{LogFormat, MorphoBotConfig},
    dashboard::spawn_morpho_dashboard_server,
    graphql::{build_graphql_client, fetch_morpho_graphql},
    scanner::{scan_morpho_positions_onchain, MorphoDashboardSnapshot, MorphoState},
};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = MorphoBotConfig::from_env()?;
    init_tracing(config.log_format);

    info!(
        chain = config.chain.name(),
        chain_id = config.chain.chain_id(),
        morpho = %config.chain.default_morpho_address(),
        http = %config.redacted_http_url(),
        wss = ?config.redacted_wss_url(),
        graphql = %config.graphql_url,
        max_scan_positions = config.max_scan_positions,
        scan_interval_ms = config.scan_interval_ms,
        min_debt_usd = config.min_debt_usd,
        min_profit_usd = config.min_profit_usd,
        dashboard_bind = %config.dashboard_bind,
        "Starting Morpho Blue Liquidation Detector Bot (PHASE 1: DRY-RUN ONLY, NO TX SENDING)"
    );

    let started_at = Instant::now();
    let initial_dash = Arc::new(MorphoDashboardSnapshot::initializing(
        &config,
        "Morpho GraphQL API および RPC へ接続中...",
    ));
    let (dash_tx, dash_rx) = watch::channel(initial_dash);
    let _dashboard_handle =
        spawn_morpho_dashboard_server(config.dashboard_bind.clone(), dash_rx).await?;

    let mut backoff_secs = 1u64;

    loop {
        let session_started = Instant::now();
        match run_session(&config, started_at, &dash_tx).await {
            Ok(true) => {
                info!("Shutdown signal handled cleanly. Exiting.");
                break;
            }
            Ok(false) => {
                info!("Session ended cleanly.");
                break;
            }
            Err(err) => {
                if session_started.elapsed() > Duration::from_secs(60) {
                    backoff_secs = 1;
                }
                error!(
                    error = %err,
                    reconnect_in_secs = backoff_secs,
                    "Morpho session disconnected or errored; scheduling reconnect"
                );
                let mut snap = (*dash_tx.borrow()).as_ref().clone();
                snap.status = "RECONNECTING".to_string();
                snap.status_detail = format!("再接続待機中 ({backoff_secs}秒): {err}");
                snap.uptime_secs = started_at.elapsed().as_secs();
                let _ = dash_tx.send(Arc::new(snap));

                tokio::select! {
                    _ = shutdown_signal() => {
                        info!("Shutdown signal received during reconnect wait.");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }
    }

    Ok(())
}

async fn run_session(
    config: &MorphoBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<MorphoDashboardSnapshot>>,
) -> Result<bool> {
    let read_provider = connect_http_provider(&config.rpc_http_url)?;
    let chain_id = read_provider
        .get_chain_id()
        .await
        .context("Failed to fetch chain_id from HTTP RPC")?;

    if chain_id != config.chain.chain_id() {
        bail!(
            "Chain ID mismatch: RPC returned {chain_id}, but CHAIN={} expects {}",
            config.chain.name(),
            config.chain.chain_id()
        );
    }

    let (mut ws_provider_opt, mut block_stream) = if let Some(ref wss_url) = config.rpc_wss_url {
        match connect_ws_provider(wss_url).await {
            Ok(ws_provider) => match ws_provider.subscribe_blocks().await {
                Ok(sub) => (Some(ws_provider), Some(sub.into_stream())),
                Err(err) => {
                    warn!(error = %err, "Failed to subscribe to WSS newHeads; falling back to HTTP polling");
                    (None, None)
                }
            },
            Err(err) => {
                warn!(error = %err, "Failed to connect WSS RPC; falling back to HTTP polling");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    let gql_client = build_graphql_client()?;
    let mut state = MorphoState::new(config);
    if let Err(err) = state.load_history(&config.history_path) {
        warn!(error = %err, "Failed to load Morpho history; starting with clean stats");
    }

    let initial_gql = fetch_morpho_graphql(&gql_client, config)
        .await
        .context("Initial Morpho GraphQL seed failed")?;
    state.apply_graphql_refresh(initial_gql);

    info!(
        chain = config.chain.name(),
        markets = state.markets.len(),
        positions = state.positions.len(),
        chain_24h_liquidations = state.chain_24h_liquidations,
        mode = if block_stream.is_some() { "WSS+HTTP" } else { "HTTP-Polling" },
        "Initial Morpho GraphQL seeding completed"
    );

    if let Ok(Some(latest_block)) = read_provider
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
    {
        state.latest_block_number = latest_block.header.number;
        if let Some(base_fee) = latest_block.header.base_fee_per_gas {
            state.latest_base_fee_wei = u128::from(base_fee);
        }
        state.last_block_received_at = Instant::now();
        run_one_scan(&read_provider, config, &mut state).await;
    }
    publish_dashboard(&state, config, started_at, dash_tx, None);

    let scan_debounce = Duration::from_millis(config.scan_interval_ms);
    let mut last_scan_at = Instant::now();

    let mut poll_ticker = interval(scan_debounce);
    poll_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut gql_ticker = interval(Duration::from_secs(config.graphql_refresh_secs));
    gql_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    gql_ticker.tick().await; // consume immediate first tick

    let mut ui_ticker = interval(Duration::from_secs(5));
    ui_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut heartbeat_ticker = interval(Duration::from_secs(60));
    heartbeat_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        chain = config.chain.name(),
        latest_block = state.latest_block_number,
        tracked_positions = state.positions.len(),
        "Live Morpho Blue position monitoring started"
    );

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                if let Err(err) = state.save_history(&config.history_path) {
                    warn!(error = %err, "Failed to save Morpho history on shutdown");
                }
                drop(ws_provider_opt);
                return Ok(true);
            }

            maybe_header = async {
                match block_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_header {
                    Some(header) => {
                        state.latest_block_number = header.number;
                        if let Some(base_fee) = header.base_fee_per_gas {
                            state.latest_base_fee_wei = u128::from(base_fee);
                        }
                        state.last_block_received_at = Instant::now();

                        if last_scan_at.elapsed() >= scan_debounce {
                            last_scan_at = Instant::now();
                            run_one_scan(&read_provider, config, &mut state).await;
                            publish_dashboard(&state, config, started_at, dash_tx, None);
                        }
                    }
                    None => {
                        warn!("WSS newHeads stream closed; switching to HTTP polling fallback");
                        block_stream = None;
                        ws_provider_opt = None;
                    }
                }
            }

            _ = poll_ticker.tick(), if block_stream.is_none() => {
                match read_provider.get_block_by_number(BlockNumberOrTag::Latest).await {
                    Ok(Some(block)) => {
                        if block.header.number > state.latest_block_number || state.latest_block_number == 0 {
                            state.latest_block_number = block.header.number;
                            if let Some(base_fee) = block.header.base_fee_per_gas {
                                state.latest_base_fee_wei = u128::from(base_fee);
                            }
                            state.last_block_received_at = Instant::now();
                            last_scan_at = Instant::now();
                            run_one_scan(&read_provider, config, &mut state).await;
                            publish_dashboard(&state, config, started_at, dash_tx, None);
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(error = %err, "HTTP block poll failed");
                    }
                }
            }

            _ = gql_ticker.tick() => {
                match fetch_morpho_graphql(&gql_client, config).await {
                    Ok(refresh) => {
                        state.apply_graphql_refresh(refresh);
                        publish_dashboard(&state, config, started_at, dash_tx, None);
                    }
                    Err(err) => {
                        warn!(error = %err, "Periodic Morpho GraphQL refresh failed (keeping previous positions)");
                    }
                }
            }

            _ = ui_ticker.tick() => {
                let stale_secs = state.last_block_received_at.elapsed().as_secs();
                if stale_secs > config.stale_block_timeout_secs {
                    publish_dashboard(&state, config, started_at, dash_tx, None);
                    bail!(
                        "No new block received for {stale_secs}s (timeout: {}s); reconnecting",
                        config.stale_block_timeout_secs
                    );
                }
                publish_dashboard(&state, config, started_at, dash_tx, None);
            }

            _ = heartbeat_ticker.tick() => {
                let lowest = state
                    .lowest_hf
                    .map(|hf| format!("{hf:.4}"))
                    .unwrap_or_else(|| "N/A".to_string());
                info!(
                    chain = config.chain.name(),
                    block = state.latest_block_number,
                    markets = state.markets.len(),
                    positions = state.positions.len(),
                    hot = state.hot_count,
                    liquidatable_now = state.liquidatable_now,
                    lowest_hf = %lowest,
                    chain_24h_liqs = state.chain_24h_liquidations,
                    total_opps = state.stats.total_opportunities,
                    multi_block_opps = state.stats.multi_block_opportunities,
                    cum_peak_profit_usd = format!("{:.2}", state.stats.cumulative_peak_profit_usd),
                    "Morpho liquidation heartbeat"
                );
            }
        }
    }
}

async fn run_one_scan(
    provider: &DynProvider,
    config: &MorphoBotConfig,
    state: &mut MorphoState,
) {
    match scan_morpho_positions_onchain(
        provider,
        config,
        &state.markets,
        &state.positions,
        state.latest_base_fee_wei,
        state.native_price_usd,
    )
    .await
    {
        Ok(mut summary) => {
            state.hot_count = summary.hot_count;
            state.liquidatable_now = summary.liquidatable_now;
            state.lowest_hf = summary.lowest_hf;
            let closed_any = state.reconcile_opportunities(
                state.latest_block_number,
                config.max_zombie_blocks,
                summary.live_opportunities,
            );
            state.mark_ignored_zombies(&mut summary.top_risky_positions);
            state.top_risky_positions = summary.top_risky_positions;
            if closed_any {
                if let Err(err) = state.save_history(&config.history_path) {
                    warn!(error = %err, "Failed to persist Morpho dry-run history");
                }
            }
        }
        Err(err) => {
            warn!(error = %err, block = state.latest_block_number, "Morpho Multicall3 scan failed");
        }
    }
}

fn publish_dashboard(
    state: &MorphoState,
    config: &MorphoBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<MorphoDashboardSnapshot>>,
    status_override: Option<(&str, &str)>,
) {
    let snap = state.build_dashboard_snapshot(config, started_at, status_override);
    let _ = dash_tx.send(Arc::new(snap));
}

async fn connect_ws_provider(wss_url: &str) -> Result<DynProvider> {
    let ws = WsConnect::new(wss_url);
    let provider = ProviderBuilder::new()
        .connect_ws(ws)
        .await
        .context("Failed to establish WebSocket RPC connection")?;
    Ok(provider.erased())
}

fn connect_http_provider(http_url: &str) -> Result<DynProvider> {
    let url = http_url
        .parse()
        .with_context(|| format!("Invalid RPC_HTTP_URL: {http_url}"))?;
    let provider = ProviderBuilder::new().connect_http(url);
    Ok(provider.erased())
}

fn init_tracing(log_format: LogFormat) {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,morpho_liq_bot=debug"));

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
