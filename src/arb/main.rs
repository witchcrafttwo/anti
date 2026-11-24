mod config;
mod contracts;
mod dashboard;
mod discovery;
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
    config::{ArbBotConfig, LogFormat},
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_arb_dashboard_server,
        PAUSED_STATUS_DETAIL,
    },
    discovery::discover_active_pools,
    scanner::{scan_and_simulate_cycle, ArbDashboardSnapshot, ArbState},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = ArbBotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path("arb", config.chain.name());
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        chain = config.chain.name(),
        chain_id = config.chain.chain_id(),
        wss = %config.redacted_wss_url(),
        http = ?config.redacted_http_url(),
        pairs = config.pairs.len(),
        scan_interval_ms = config.scan_interval_ms,
        min_net_spread_bps = config.min_net_spread_bps,
        min_profit_usd = config.min_profit_usd,
        dashboard_bind = %config.dashboard_bind,
        monitoring_enabled = initial_enabled,
        "Starting DEX Arbitrage Detector Bot (PHASE 1: DRY-RUN ONLY, NO TX SENDING)"
    );

    let started_at = Instant::now();
    let mut initial_snap = ArbDashboardSnapshot::initializing(
        &config,
        "RPC接続およびDEXプール自動検出を実行中...",
    );
    if !initial_enabled {
        initial_snap.status = "PAUSED".to_string();
        initial_snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _) = watch::channel(Arc::new(initial_snap));
    let _dashboard_handle = spawn_arb_dashboard_server(
        config.dashboard_bind.clone(),
        dash_tx.clone(),
        power_tx,
        pause_marker,
        started_at,
    )
    .await?;

    let mut backoff_secs = 1u64;

    loop {
        if !*power_rx.borrow_and_update() {
            let mut snap = (*dash_tx.borrow()).as_ref().clone();
            snap.status = "PAUSED".to_string();
            snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
            snap.uptime_secs = started_at.elapsed().as_secs();
            let _ = dash_tx.send(Arc::new(snap));

            tokio::select! {
                _ = shutdown_signal() => {
                    info!("Shutdown signal handled cleanly while paused. Exiting.");
                    break;
                }
                res = power_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
            continue;
        }

        let session_started = Instant::now();
        match run_session(&config, started_at, &dash_tx, &mut power_rx).await {
            Ok(SessionOutcome::Shutdown) => {
                info!("Shutdown signal handled cleanly. Exiting.");
                break;
            }
            Ok(SessionOutcome::Paused) => {
                info!("DEX arb monitoring paused via dashboard; RPC/WSS sockets closed.");
                backoff_secs = 1;
                continue;
            }
            Err(err) => {
                if !*power_rx.borrow_and_update() {
                    backoff_secs = 1;
                    continue;
                }
                if session_started.elapsed() > Duration::from_secs(60) {
                    backoff_secs = 1;
                }
                error!(
                    error = %err,
                    reconnect_in_secs = backoff_secs,
                    "DEX arb session disconnected or errored; scheduling reconnect"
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
                    res = power_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if *power_rx.borrow_and_update() {
                            backoff_secs = 1;
                        }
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
    config: &ArbBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<ArbDashboardSnapshot>>,
    power_rx: &mut watch::Receiver<bool>,
) -> Result<SessionOutcome> {
    let ws_provider = connect_ws_provider(&config.rpc_wss_url).await?;
    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }
    let chain_id = ws_provider
        .get_chain_id()
        .await
        .context("Failed to fetch chain_id from WSS RPC")?;

    if chain_id != config.chain.chain_id() {
        bail!(
            "Chain ID mismatch: RPC returned {chain_id}, but CHAIN={} expects {}",
            config.chain.name(),
            config.chain.chain_id()
        );
    }

    let read_provider: DynProvider = match &config.rpc_http_url {
        Some(http_url) => connect_http_provider(http_url)?,
        None => ws_provider.clone(),
    };

    let pools = discover_active_pools(&read_provider, config).await?;
    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }
    if pools.is_empty() {
        bail!("No active multi-DEX pairs found on {}", config.chain.name());
    }

    let mut state = ArbState::new(pools);
    if let Err(err) = state.load_history(&config.history_path) {
        warn!(error = %err, "Failed to load arb history; starting with clean stats");
    }

    // Seed initial block metadata and execute one immediate scan so the dashboard populates right away.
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

    let block_sub = ws_provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads via WSS")?;
    let mut block_stream = block_sub.into_stream();

    let scan_debounce = Duration::from_millis(config.scan_interval_ms.max(250));
    let mut last_scan_at = Instant::now();

    let mut ui_ticker = interval(Duration::from_secs(5));
    ui_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut heartbeat_ticker = interval(Duration::from_secs(60));
    heartbeat_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        chain = config.chain.name(),
        pools = state.pools.len(),
        latest_block = state.latest_block_number,
        "Live DEX spread monitoring started"
    );

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                if let Err(err) = state.save_history(&config.history_path) {
                    warn!(error = %err, "Failed to save arb history on shutdown");
                }
                return Ok(SessionOutcome::Shutdown);
            }

            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    let _ = state.save_history(&config.history_path);
                    return Ok(SessionOutcome::Paused);
                }
            }

            maybe_header = block_stream.next() => {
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
                        bail!("WSS newHeads stream closed unexpectedly");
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

                // Fallback scan if blocks are slow or debounced
                if state.latest_block_number > 0
                    && last_scan_at.elapsed() >= scan_debounce.max(Duration::from_secs(5))
                {
                    last_scan_at = Instant::now();
                    run_one_scan(&read_provider, config, &mut state).await;
                }
                publish_dashboard(&state, config, started_at, dash_tx, None);
            }

            _ = heartbeat_ticker.tick() => {
                let best_spread = state
                    .pair_spreads
                    .first()
                    .map(|p| format!("{} ({:+.2} bps)", p.pair_symbol, p.net_spread_bps))
                    .unwrap_or_else(|| "none".to_string());
                info!(
                    chain = config.chain.name(),
                    block = state.latest_block_number,
                    pools = state.pools.len(),
                    eth_usd = format!("{:.2}", state.eth_price_usd),
                    best_net_spread = %best_spread,
                    total_opps = state.stats.total_opportunities,
                    multi_block_opps = state.stats.multi_block_opportunities,
                    cum_peak_profit_usd = format!("{:.2}", state.stats.cumulative_peak_profit_usd),
                    "DEX arb heartbeat"
                );
            }
        }
    }
}

async fn run_one_scan(provider: &DynProvider, config: &ArbBotConfig, state: &mut ArbState) {
    match scan_and_simulate_cycle(
        provider,
        config,
        &state.pools,
        state.latest_base_fee_wei,
        state.eth_price_usd,
    )
    .await
    {
        Ok((eth_price, pair_spreads, profitable_opps)) => {
            if eth_price > 0.0 {
                state.eth_price_usd = eth_price;
            }
            state.pair_spreads = pair_spreads;
            let closed_any = state.reconcile_opportunities(state.latest_block_number, profitable_opps);
            if closed_any {
                if let Err(err) = state.save_history(&config.history_path) {
                    warn!(error = %err, "Failed to persist DEX arb history");
                }
            }
        }
        Err(err) => {
            warn!(error = %err, block = state.latest_block_number, "DEX scan cycle failed");
        }
    }
}

fn publish_dashboard(
    state: &ArbState,
    config: &ArbBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<ArbDashboardSnapshot>>,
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
        .unwrap_or_else(|_| EnvFilter::new("info,dex_arb_bot=debug"));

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
