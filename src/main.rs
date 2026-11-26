mod config;
mod contracts;
mod dashboard;
mod monitor;
mod notifier;
mod provider;
mod scanner;
mod simulator;
mod state;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use alloy::providers::{DynProvider, Provider};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::{
    sync::{watch, Mutex},
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{BotConfig, LogFormat},
    contracts::ResolvedContracts,
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_dashboard_server,
        PAUSED_STATUS_DETAIL,
    },
    monitor::{
        apply_crawl_step_result, backfill_borrowers, build_pool_event_filter,
        fetch_pool_logs_range, handle_pool_log, load_reserves_and_prices, plan_next_crawl_step,
        refresh_oracle_prices, resolve_protocol_contracts, seed_borrowers_from_subgraph,
    },
    notifier::{log_heartbeat, report_simulation},
    provider::{connect_http_provider, connect_ws_provider},
    scanner::{scan_borrowers_by_scope, LiquidationCandidate, ScanScope},
    simulator::{simulate_candidate, SimulationSnapshot},
    state::{BotState, DashboardSnapshot},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Load .env if present (in Docker Compose, env_file injects variables directly)
    let _ = dotenvy::dotenv();

    let config = BotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path("aave", config.chain.name());
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        chain = config.chain.name(),
        chain_id = config.chain.chain_id(),
        wss = %config.redacted_wss_url(),
        http = ?config.redacted_http_url(),
        subgraph = ?config.redacted_subgraph_url(),
        dashboard_bind = %config.dashboard_bind,
        simulate_hf_threshold = config.simulate_hf_threshold,
        min_profit_usd = config.min_profit_usd,
        monitoring_enabled = initial_enabled,
        "Starting Aave V3 Liquidation Detector Bot (PHASE 1: DRY-RUN ONLY, NO TX SENDING)"
    );

    let started_at = Instant::now();
    let mut initial_snap = DashboardSnapshot::initializing(
        &config,
        "RPC接続および初期バックフィルを実行中...",
    );
    if !initial_enabled {
        initial_snap.status = "PAUSED".to_string();
        initial_snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _) = watch::channel(Arc::new(initial_snap));
    let _dashboard_handle = spawn_dashboard_server(
        config.dashboard_bind.clone(),
        config.dashboard_peers.clone(),
        config.dashboard_arb_peers.clone(),
        config.dashboard_morpho_peers.clone(),
        config.dashboard_lp_peers.clone(),
        config.dashboard_trade_peers.clone(),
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
                info!("Aave monitoring paused via dashboard; RPC/WSS sockets closed.");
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
                    "Session disconnected or errored; scheduling reconnect"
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
    config: &BotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<DashboardSnapshot>>,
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
        anyhow::bail!(
            "Chain ID mismatch: RPC returned {chain_id}, but CHAIN={} expects {}",
            config.chain.name(),
            config.chain.chain_id()
        );
    }

    let read_provider: DynProvider = match &config.rpc_http_url {
        Some(http_url) => connect_http_provider(http_url)?,
        None => ws_provider.clone(),
    };

    let contracts = resolve_protocol_contracts(&read_provider, config).await?;
    info!(
        addresses_provider = %contracts.pool_addresses_provider,
        pool = %contracts.pool,
        oracle = %contracts.oracle,
        data_provider = %contracts.data_provider,
        "Resolved Aave V3 contracts on-chain"
    );

    let mut initial_state = BotState::new(contracts.base_currency_unit);
    let cached_count = initial_state
        .load_borrowers_cache(&config.borrowers_cache_path, &config.watch_addresses)?;
    if cached_count > 0 {
        info!(cached_count, "Loaded borrowers from local cache / WATCH_ADDRESSES");
    }
    if let Err(err) = initial_state.load_dry_run_history(&config.dry_run_history_path) {
        warn!(error = %err, "Failed to load dry-run history cache; starting with empty history");
    }

    load_reserves_and_prices(&read_provider, &contracts, &mut initial_state).await?;
    publish_dashboard(&initial_state, config, started_at, dash_tx, Some(("INITIALIZING", "過去イベントのバックフィルを実行中...")));

    if let Err(err) = seed_borrowers_from_subgraph(config, &mut initial_state).await {
        warn!(error = %err, "Subgraph borrower seeding failed; continuing with eth_getLogs backfill");
    }

    backfill_borrowers(&read_provider, &contracts, config, &mut initial_state).await?;
    if !*power_rx.borrow_and_update() {
        let _ = initial_state.save_borrowers_cache(&config.borrowers_cache_path);
        return Ok(SessionOutcome::Paused);
    }

    match scan_borrowers_by_scope(
        &read_provider,
        &contracts,
        config,
        &mut initial_state,
        ScanScope::HotAndUnknown,
    )
    .await
    {
        Ok(initial_candidates) => {
            info!(
                active_borrowers = initial_state.borrowers.len(),
                immediate_candidates = initial_candidates.len(),
                "Initial Multicall3 verification scan completed"
            );
        }
        Err(err) => {
            warn!(error = %err, "Initial Multicall3 verification scan failed");
        }
    }

    match initial_state.save_borrowers_cache(&config.borrowers_cache_path) {
        Ok(()) => info!(
            saved_active_borrowers = initial_state.borrowers.len(),
            path = %config.borrowers_cache_path.display(),
            "Saved initial borrowers cache"
        ),
        Err(err) => warn!(
            path = %config.borrowers_cache_path.display(),
            error = %err,
            "Failed to save initial borrowers cache"
        ),
    }

    log_heartbeat(&initial_state);
    publish_dashboard(&initial_state, config, started_at, dash_tx, None);

    let state = Arc::new(Mutex::new(initial_state));

    // Subscribe to new block headers and Pool events over WebSocket
    let block_sub = ws_provider
        .subscribe_blocks()
        .await
        .context("Failed to subscribe to newHeads via WSS")?;
    let mut block_stream = block_sub.into_stream();

    let pool_filter = build_pool_event_filter(contracts.pool);
    let log_sub = ws_provider
        .subscribe_logs(&pool_filter)
        .await
        .context("Failed to subscribe to Aave Pool logs via WSS")?;
    let mut log_stream = log_sub.into_stream();

    info!("WebSocket subscriptions active (blocks + Aave V3 Pool events). Monitoring live...");

    let mut hot_tick = interval(Duration::from_millis(config.hot_scan_interval_ms.max(250)));
    hot_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut warm_tick = interval(Duration::from_secs(config.warm_scan_interval_secs.max(5)));
    warm_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut cold_tick = interval(Duration::from_secs(config.cold_scan_interval_secs.max(15)));
    cold_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut oracle_tick = interval(Duration::from_secs(config.oracle_refresh_interval_secs.max(5)));
    oracle_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut heartbeat_tick = interval(Duration::from_secs(30));
    heartbeat_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut stale_check_tick = interval(Duration::from_secs(5));
    stale_check_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut crawler_tick = interval(Duration::from_millis(config.crawler_interval_ms.max(500)));
    crawler_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut last_block_dash_publish = Instant::now();
    let mut shutdown = std::pin::pin!(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                let mut guard = state.lock().await;
                match guard.save_borrowers_cache(&config.borrowers_cache_path) {
                    Ok(()) => info!(
                        saved_borrowers = guard.borrowers.len(),
                        path = %config.borrowers_cache_path.display(),
                        "Saved borrowers cache before shutdown"
                    ),
                    Err(err) => warn!(
                        path = %config.borrowers_cache_path.display(),
                        error = %err,
                        "Failed to save borrowers cache on shutdown"
                    ),
                }
                if let Err(err) = guard.save_dry_run_history(&config.dry_run_history_path) {
                    warn!(error = %err, "Failed to save dry-run history on shutdown");
                }
                return Ok(SessionOutcome::Shutdown);
            }

            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    let mut guard = state.lock().await;
                    let _ = guard.save_borrowers_cache(&config.borrowers_cache_path);
                    let _ = guard.save_dry_run_history(&config.dry_run_history_path);
                    return Ok(SessionOutcome::Paused);
                }
            }

            maybe_header = block_stream.next() => {
                let Some(header) = maybe_header else {
                    anyhow::bail!("WebSocket block header stream ended");
                };
                let mut guard = state.lock().await;
                guard.latest_block_number = header.number;
                if let Some(base_fee) = header.base_fee_per_gas {
                    guard.latest_base_fee_wei = base_fee as u128;
                }
                guard.last_block_received_at = Instant::now();
                if last_block_dash_publish.elapsed() >= Duration::from_millis(500) {
                    publish_dashboard(&guard, config, started_at, dash_tx, None);
                    last_block_dash_publish = Instant::now();
                }
            }

            maybe_log = log_stream.next() => {
                let Some(log) = maybe_log else {
                    anyhow::bail!("WebSocket Pool log stream ended");
                };
                let mut guard = state.lock().await;
                handle_pool_log(&log, &mut guard);
                if guard.cache_dirty {
                    if let Err(err) = guard.save_borrowers_cache(&config.borrowers_cache_path) {
                        warn!(error = %err, "Failed to immediately persist newly discovered borrower");
                    }
                    publish_dashboard(&guard, config, started_at, dash_tx, None);
                }
            }

            _ = oracle_tick.tick() => {
                let mut guard = state.lock().await;
                if let Err(err) = refresh_oracle_prices(&read_provider, &contracts, &mut guard).await {
                    warn!(error = %err, "Failed to refresh oracle prices");
                }
            }

            _ = hot_tick.tick() => {
                run_scan_and_simulate(&read_provider, &contracts, config, &state, ScanScope::HotAndUnknown, started_at, dash_tx).await?;
            }

            _ = warm_tick.tick() => {
                run_scan_and_simulate(&read_provider, &contracts, config, &state, ScanScope::Warm, started_at, dash_tx).await?;
            }

            _ = cold_tick.tick() => {
                run_scan_and_simulate(&read_provider, &contracts, config, &state, ScanScope::Cold, started_at, dash_tx).await?;
                let mut guard = state.lock().await;
                if guard.cache_dirty {
                    if let Err(err) = guard.save_borrowers_cache(&config.borrowers_cache_path) {
                        warn!(error = %err, "Failed to persist borrowers cache");
                    }
                }
            }

            _ = heartbeat_tick.tick() => {
                let mut guard = state.lock().await;
                log_heartbeat(&guard);
                if guard.cache_dirty {
                    if let Err(err) = guard.save_borrowers_cache(&config.borrowers_cache_path) {
                        warn!(error = %err, "Failed to persist borrowers cache");
                    }
                }
                publish_dashboard(&guard, config, started_at, dash_tx, None);
            }

            _ = stale_check_tick.tick() => {
                let guard = state.lock().await;
                publish_dashboard(&guard, config, started_at, dash_tx, None);
                let elapsed = guard.last_block_received_at.elapsed();
                if elapsed > Duration::from_secs(config.stale_block_timeout_secs) {
                    anyhow::bail!(
                        "No blocks received for {}s (exceeded STALE_BLOCK_TIMEOUT_SECS={})",
                        elapsed.as_secs(),
                        config.stale_block_timeout_secs
                    );
                }
            }

            _ = crawler_tick.tick() => {
                let plan_opt = {
                    let guard = state.lock().await;
                    plan_next_crawl_step(&guard, config)
                };
                if let Some(plan) = plan_opt {
                    let res = fetch_pool_logs_range(
                        &read_provider,
                        contracts.pool,
                        plan.from_block,
                        plan.to_block,
                    )
                    .await;
                    let mut guard = state.lock().await;
                    let outcome = apply_crawl_step_result(&mut guard, plan, res);
                    if outcome.should_save_cache {
                        if let Err(err) = guard.save_borrowers_cache(&config.borrowers_cache_path) {
                            warn!(error = %err, "Failed to save borrowers cache after background crawl");
                        }
                    }
                    if outcome.newly_discovered > 0 || outcome.completed || guard.crawler_chunks_done % 5 == 0 {
                        publish_dashboard(&guard, config, started_at, dash_tx, None);
                    }
                }
            }
        }
    }
}

fn publish_dashboard(
    state: &BotState,
    config: &BotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<DashboardSnapshot>>,
    status_override: Option<(&str, &str)>,
) {
    let snap = state.build_dashboard_snapshot(config, started_at, status_override);
    let _ = dash_tx.send(Arc::new(snap));
}

async fn run_scan_and_simulate(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    config: &BotConfig,
    state: &Arc<Mutex<BotState>>,
    scope: ScanScope,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<DashboardSnapshot>>,
) -> Result<()> {
    let candidates: Vec<LiquidationCandidate> = {
        let mut guard = state.lock().await;
        let found = scan_borrowers_by_scope(provider, contracts, config, &mut guard, scope).await?;
        publish_dashboard(&guard, config, started_at, dash_tx, None);
        found
    };

    if candidates.is_empty() {
        return Ok(());
    }

    for candidate in candidates {
        // Avoid spamming eth_call every second for the exact same candidate on the same block
        let snapshot_opt = {
            let guard = state.lock().await;
            let skip = guard
                .borrowers
                .get(&candidate.user)
                .map(|r| {
                    let same_block = r.last_simulated_block == Some(guard.latest_block_number);
                    let recent = r
                        .last_simulated_at
                        .map(|t| t.elapsed() < Duration::from_secs(10))
                        .unwrap_or(false);
                    same_block && recent
                })
                .unwrap_or(false);
            if skip {
                None
            } else {
                Some(SimulationSnapshot::from_state(&guard))
            }
        };

        let Some(snapshot) = snapshot_opt else {
            continue;
        };

        let report_opt =
            simulate_candidate(provider, contracts, config, &snapshot, &candidate).await;

        match report_opt {
            Ok(Some(report)) => {
                report_simulation(&report);
                let mut guard = state.lock().await;
                if let Some(rec) = guard.borrowers.get_mut(&candidate.user) {
                    rec.last_simulated_at = Some(Instant::now());
                    rec.last_simulated_block = Some(snapshot.block_number);
                }
                guard.record_simulation(&report);
                if let Err(err) = guard.save_dry_run_history(&config.dry_run_history_path) {
                    warn!(error = %err, "Failed to persist dry-run history");
                }
                publish_dashboard(&guard, config, started_at, dash_tx, None);
            }
            Ok(None) => {}
            Err(err) => {
                warn!(borrower = %candidate.user, error = %err, "Simulation failed for candidate");
            }
        }
    }

    Ok(())
}

fn init_tracing(log_format: LogFormat) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,aave_liq_bot=debug"));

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
