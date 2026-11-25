mod config;
mod contracts;
mod dashboard;
mod executor;
mod graphql;
mod notify;
mod scanner;
mod swap;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockNumberOrTag,
    primitives::FixedBytes,
    providers::{DynProvider, Provider, ProviderBuilder, WsConnect},
};
use anyhow::{bail, Context, Result};
use futures_util::{
    future::{join_all, select_ok},
    StreamExt,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{redact_url, ExecutionMode, LogFormat, MorphoBotConfig},
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_morpho_dashboard_server,
        ExecutionControlAction, ExecutionControlCommand, PAUSED_STATUS_DETAIL,
    },
    executor::{ExecutionTelemetry, MorphoExecutor},
    graphql::{
        build_graphql_client, fetch_morpho_graphql, MorphoMarketMeta, MorphoSeededPosition,
    },
    scanner::{
        scan_morpho_positions_onchain, MorphoDashboardSnapshot, MorphoState, OnchainScanSummary,
    },
    swap::{build_swap_http_client, probe_dex_spot_price_in_loan, DexSpotProbe},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

struct AbortOnDrop(Vec<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

#[derive(Debug)]
enum WssEvent {
    Block {
        number: u64,
        base_fee: Option<u128>,
    },
    Closed {
        source: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = MorphoBotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path("morpho", config.chain.name());
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        chain = config.chain.name(),
        chain_id = config.chain.chain_id(),
        morpho = %config.chain.default_morpho_address(),
        http = ?config.redacted_http_urls(),
        wss = ?config.redacted_wss_urls(),
        graphql = %config.graphql_url,
        max_scan_positions = config.max_scan_positions,
        scan_interval_ms = config.scan_interval_ms,
        hot_scan_ms = config.hot_scan_interval_ms,
        min_debt_usd = config.min_debt_usd,
        min_profit_usd = config.min_profit_usd,
        execution_mode = config.execution_mode.label(),
        liquidator_contract = ?config.liquidator_contract,
        discord_enabled = config.discord_webhook_url.is_some(),
        dashboard_bind = %config.dashboard_bind,
        monitoring_enabled = initial_enabled,
        "Starting Morpho Blue Liquidation Bot (Turbo Multi-RPC Edition)"
    );

    let started_at = Instant::now();
    let mut initial_dash = MorphoDashboardSnapshot::initializing(
        &config,
        "Morpho GraphQL API および マルチRPC へ接続中...",
    );
    if !initial_enabled {
        initial_dash.status = "PAUSED".to_string();
        initial_dash.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _) = watch::channel(Arc::new(initial_dash));
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ExecutionControlCommand>();
    let _dashboard_handle = spawn_morpho_dashboard_server(
        config.dashboard_bind.clone(),
        dash_tx.clone(),
        ctrl_tx,
        power_tx,
        pause_marker,
        started_at,
    )
    .await?;

    let mut runtime_mode = config.execution_mode;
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
                Some(cmd) = ctrl_rx.recv() => {
                    let _ = cmd.reply_tx.send(Err(
                        "監視 OFF 中のため、先に「監視 ON」にしてから操作してください".to_string(),
                    ));
                }
            }
            continue;
        }

        let session_started = Instant::now();
        match run_session(
            &config,
            started_at,
            &dash_tx,
            &mut ctrl_rx,
            &mut runtime_mode,
            &mut power_rx,
        )
        .await
        {
            Ok(SessionOutcome::Shutdown) => {
                info!("Shutdown signal handled cleanly. Exiting.");
                break;
            }
            Ok(SessionOutcome::Paused) => {
                info!("Morpho monitoring paused via dashboard; WSS/RPC/GraphQL traffic stopped.");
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
                    res = power_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if *power_rx.borrow_and_update() {
                            backoff_secs = 1;
                        }
                    }
                    Some(cmd) = ctrl_rx.recv() => {
                        let _ = cmd.reply_tx.send(Err(
                            "RPC 再接続中のため少し待ってから再試行してください".to_string(),
                        ));
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }
    }

    Ok(())
}

async fn spawn_wss_fan_in(
    wss_urls: &[String],
) -> (
    mpsc::UnboundedReceiver<WssEvent>,
    Vec<JoinHandle<()>>,
    usize,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    if wss_urls.is_empty() {
        return (rx, Vec::new(), 0);
    }

    let connect_futs = wss_urls.iter().map(|url| {
        let url_owned = url.clone();
        async move {
            let label = redact_url(&url_owned);
            match tokio::time::timeout(Duration::from_secs(6), connect_ws_provider(&url_owned)).await
            {
                Ok(Ok(provider)) => match provider.subscribe_blocks().await {
                    Ok(sub) => Some((label, provider, sub)),
                    Err(err) => {
                        warn!(wss = %label, error = %err, "WSS newHeads subscribe failed");
                        None
                    }
                },
                Ok(Err(err)) => {
                    warn!(wss = %label, error = %err, "Failed to connect WSS RPC");
                    None
                }
                Err(_) => {
                    warn!(wss = %label, "WSS connection timed out");
                    None
                }
            }
        }
    });

    let connected = join_all(connect_futs).await;
    let mut handles = Vec::new();
    let mut active_count = 0usize;

    for item in connected.into_iter().flatten() {
        let (label, ws_provider, sub) = item;
        active_count += 1;
        let tx_clone = tx.clone();
        let handle = tokio::spawn(async move {
            let _keep_provider_alive = ws_provider;
            let mut stream = sub.into_stream();
            while let Some(header) = stream.next().await {
                if tx_clone
                    .send(WssEvent::Block {
                        number: header.number,
                        base_fee: header.base_fee_per_gas.map(u128::from),
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = tx_clone.send(WssEvent::Closed { source: label });
        });
        handles.push(handle);
    }

    (rx, handles, active_count)
}

async fn run_session(
    config: &MorphoBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<MorphoDashboardSnapshot>>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<ExecutionControlCommand>,
    runtime_mode: &mut ExecutionMode,
    power_rx: &mut watch::Receiver<bool>,
) -> Result<SessionOutcome> {
    let mut http_pool =
        HttpProviderPool::connect_all(&config.rpc_http_urls, config.chain.chain_id()).await?;
    let mut consecutive_rpc_errors = 0u32;

    let (mut wss_rx, wss_handles, mut active_wss_count) =
        spawn_wss_fan_in(&config.rpc_wss_urls).await;
    let _wss_guard = AbortOnDrop(wss_handles);

    let gql_client = build_graphql_client()?;
    let swap_probe_client = build_swap_http_client()?;
    let mut dex_probe_at: HashMap<FixedBytes<32>, Instant> = HashMap::new();
    let mut executor = MorphoExecutor::initialize(config, *runtime_mode)?;
    let mut state = MorphoState::new(config);
    if let Err(err) = state.load_history(&config.history_path) {
        warn!(error = %err, "Failed to load Morpho history; starting with clean stats");
    }

    let initial_gql = fetch_morpho_graphql(&gql_client, config)
        .await
        .context("Initial Morpho GraphQL seed failed")?;
    state.apply_graphql_refresh(initial_gql);
    refresh_dex_market_probes(&swap_probe_client, config, &mut state, &mut dex_probe_at).await;
    executor
        .prewarm_market_params(http_pool.current(), config, &state.markets)
        .await;
    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }

    info!(
        chain = config.chain.name(),
        markets = state.markets.len(),
        positions = state.positions.len(),
        chain_24h_liquidations = state.chain_24h_liquidations,
        http_rpcs = http_pool.len(),
        wss_streams = active_wss_count,
        mode = if active_wss_count > 0 { "MultiWSS+HTTP" } else { "RoundRobin-HTTP" },
        execution_mode = config.execution_mode.label(),
        hot_scan_ms = config.hot_scan_interval_ms,
        hot_limit = config.hot_scan_limit,
        "Initial Morpho GraphQL seeding completed"
    );

    if let Ok(Some((bn, base_fee_opt))) = http_pool.race_latest_block().await {
        state.latest_block_number = bn;
        if let Some(base_fee) = base_fee_opt {
            state.latest_base_fee_wei = base_fee;
        }
        state.last_block_received_at = Instant::now();
        executor
            .refresh_executor_balance(
                http_pool.current(),
                config,
                state.latest_base_fee_wei,
                state.native_price_usd,
            )
            .await;
        let _ = run_one_scan(&mut http_pool, config, &mut state, &mut executor).await;
    }
    publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);

    let scan_debounce = Duration::from_millis(config.scan_interval_ms);
    let hot_debounce = Duration::from_millis(config.hot_scan_interval_ms);
    let mut last_scan_at = Instant::now();
    let mut last_hot_scan_at = Instant::now();

    let mut poll_ticker = interval(hot_debounce);
    poll_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut hot_ticker = interval(hot_debounce);
    hot_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    hot_ticker.tick().await; // consume immediate first tick

    let mut gql_ticker = interval(Duration::from_secs(config.graphql_refresh_secs));
    gql_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    gql_ticker.tick().await; // consume immediate first tick

    let mut dex_probe_ticker = interval(Duration::from_secs(180));
    dex_probe_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    dex_probe_ticker.tick().await; // consume immediate first tick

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
                return Ok(SessionOutcome::Shutdown);
            }

            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    let _ = state.save_history(&config.history_path);
                    return Ok(SessionOutcome::Paused);
                }
            }

            Some(cmd) = ctrl_rx.recv() => {
                let res = match cmd.action {
                    ExecutionControlAction::SetMode(new_mode) => {
                        match executor.set_mode(new_mode) {
                            Ok(()) => {
                                *runtime_mode = executor.current_mode();
                                Ok(executor.telemetry.clone())
                            }
                            Err(msg) => Err(msg),
                        }
                    }
                    ExecutionControlAction::ResetCircuitBreaker => {
                        executor.reset_circuit_breaker();
                        Ok(executor.telemetry.clone())
                    }
                    ExecutionControlAction::ResetStats => {
                        state.reset_stats();
                        if let Err(err) = state.save_history(&config.history_path) {
                            warn!(error = %err, "Failed to persist cleared Morpho history");
                        }
                        executor.reset_stats();
                        Ok(executor.telemetry.clone())
                    }
                    ExecutionControlAction::TestDiscord => {
                        match executor
                            .send_discord_test(config.chain.native_token_symbol())
                            .await
                        {
                            Ok(()) => Ok(executor.telemetry.clone()),
                            Err(msg) => Err(msg),
                        }
                    }
                };
                publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                let _ = cmd.reply_tx.send(res);
            }

            maybe_ev = wss_rx.recv(), if active_wss_count > 0 => {
                match maybe_ev {
                    Some(WssEvent::Block { number, base_fee }) => {
                        if number <= state.latest_block_number && state.latest_block_number > 0 {
                            continue;
                        }
                        state.latest_block_number = number;
                        if let Some(bf) = base_fee {
                            state.latest_base_fee_wei = bf;
                        }
                        state.last_block_received_at = Instant::now();

                        // 0ms debounce on fresh block arrival: run full scan when due, else instant hot scan!
                        if last_scan_at.elapsed() >= scan_debounce {
                            last_scan_at = Instant::now();
                            last_hot_scan_at = last_scan_at;
                            if run_one_scan(&mut http_pool, config, &mut state, &mut executor).await {
                                consecutive_rpc_errors = 0;
                            } else {
                                consecutive_rpc_errors += 1;
                                if consecutive_rpc_errors >= 2 {
                                    http_pool.rotate();
                                    consecutive_rpc_errors = 0;
                                }
                            }
                            publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                        } else {
                            last_hot_scan_at = Instant::now();
                            if run_hot_scan(&mut http_pool, config, &mut state, &mut executor).await {
                                publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                            }
                        }
                    }
                    Some(WssEvent::Closed { source }) => {
                        active_wss_count = active_wss_count.saturating_sub(1);
                        warn!(wss = %source, remaining_wss = active_wss_count, "WSS stream closed");
                    }
                    None => {
                        active_wss_count = 0;
                        warn!("All WSS streams closed; falling back to round-robin HTTP polling");
                    }
                }
            }

            _ = poll_ticker.tick(), if active_wss_count == 0 => {
                match http_pool.race_latest_block().await {
                    Ok(Some((bn, base_fee_opt))) => {
                        if bn > state.latest_block_number || state.latest_block_number == 0 {
                            state.latest_block_number = bn;
                            if let Some(base_fee) = base_fee_opt {
                                state.latest_base_fee_wei = base_fee;
                            }
                            state.last_block_received_at = Instant::now();

                            if last_scan_at.elapsed() >= scan_debounce {
                                last_scan_at = Instant::now();
                                last_hot_scan_at = last_scan_at;
                                if run_one_scan(&mut http_pool, config, &mut state, &mut executor).await {
                                    consecutive_rpc_errors = 0;
                                } else {
                                    consecutive_rpc_errors += 1;
                                    if consecutive_rpc_errors >= 2 {
                                        http_pool.rotate();
                                        consecutive_rpc_errors = 0;
                                    }
                                }
                                publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                            } else {
                                last_hot_scan_at = Instant::now();
                                if run_hot_scan(&mut http_pool, config, &mut state, &mut executor).await {
                                    publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                                }
                            }
                        } else {
                            consecutive_rpc_errors = 0;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(error = %err, rpc = %http_pool.current_label(), "HTTP round-robin block poll failed");
                        consecutive_rpc_errors += 1;
                        if consecutive_rpc_errors >= 2 {
                            http_pool.rotate();
                            consecutive_rpc_errors = 0;
                        }
                    }
                }
            }

            _ = hot_ticker.tick(), if !state.positions.is_empty() && last_hot_scan_at.elapsed() >= hot_debounce => {
                last_hot_scan_at = Instant::now();
                if run_hot_scan(&mut http_pool, config, &mut state, &mut executor).await {
                    publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                }
            }

            _ = gql_ticker.tick() => {
                match fetch_morpho_graphql(&gql_client, config).await {
                    Ok(refresh) => {
                        state.apply_graphql_refresh(refresh);
                        executor
                            .prewarm_market_params(http_pool.current(), config, &state.markets)
                            .await;
                        publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                    }
                    Err(err) => {
                        warn!(error = %err, "Periodic Morpho GraphQL refresh failed (keeping previous positions)");
                    }
                }
            }

            _ = dex_probe_ticker.tick() => {
                refresh_dex_market_probes(&swap_probe_client, config, &mut state, &mut dex_probe_at).await;
            }

            _ = ui_ticker.tick() => {
                let stale_secs = state.last_block_received_at.elapsed().as_secs();
                if stale_secs > config.stale_block_timeout_secs {
                    publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
                    bail!(
                        "No new block received for {stale_secs}s (timeout: {}s); reconnecting",
                        config.stale_block_timeout_secs
                    );
                }
                publish_dashboard(&state, &executor.telemetry, config, started_at, dash_tx, None);
            }

            _ = heartbeat_ticker.tick() => {
                executor
                    .refresh_executor_balance(
                        http_pool.current(),
                        config,
                        state.latest_base_fee_wei,
                        state.native_price_usd,
                    )
                    .await;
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
                    exec_mode = %executor.telemetry.mode,
                    quote_cache_hits = executor.telemetry.quote_cache_hits,
                    last_latency_ms = ?executor.telemetry.last_dispatch_latency_ms,
                    realized_profit_usd = format!("{:.2}", executor.telemetry.realized_profit_usd),
                    "Morpho liquidation heartbeat"
                );
            }
        }
    }
}

async fn refresh_dex_market_probes(
    client: &reqwest::Client,
    config: &MorphoBotConfig,
    state: &mut MorphoState,
    probed_at: &mut HashMap<FixedBytes<32>, Instant>,
) {
    let mut candidate_markets: Vec<FixedBytes<32>> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for v in &state.top_risky_positions {
        if seen.insert(v.market_id) {
            candidate_markets.push(v.market_id);
        }
    }
    if candidate_markets.is_empty() {
        for pos in state.positions.iter().take(60) {
            if seen.insert(pos.market_id) {
                candidate_markets.push(pos.market_id);
            }
        }
    }

    let due_markets: Vec<MorphoMarketMeta> = candidate_markets
        .into_iter()
        .filter_map(|mkt_id| state.markets.get(&mkt_id).cloned())
        .filter(|meta| {
            !meta.coll_address.is_zero()
                && !meta.loan_address.is_zero()
                && meta.coll_address != meta.loan_address
                && probed_at
                    .get(&meta.market_id)
                    .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(300))
        })
        .take(15)
        .collect();

    if due_markets.is_empty() {
        return;
    }

    let now = Instant::now();
    for chunk in due_markets.chunks(4) {
        let futs = chunk.iter().map(|meta| {
            let mkt_id = meta.market_id;
            let coll_addr = meta.coll_address;
            let coll_dec = meta.coll_decimals;
            let coll_px = meta.coll_price_usd;
            let loan_addr = meta.loan_address;
            let loan_dec = meta.loan_decimals;
            async move {
                let probe = probe_dex_spot_price_in_loan(
                    client, config.chain, coll_addr, coll_dec, coll_px, loan_addr, loan_dec,
                )
                .await;
                (mkt_id, probe)
            }
        });

        for (mkt_id, probe) in join_all(futs).await {
            match probe {
                DexSpotProbe::Quoted(rate) => {
                    if let Some(m) = state.markets.get_mut(&mkt_id) {
                        m.dex_loan_per_coll = Some(rate);
                        m.dex_route_missing = false;
                    }
                    probed_at.insert(mkt_id, now);
                }
                DexSpotProbe::NoRoute => {
                    if let Some(m) = state.markets.get_mut(&mkt_id) {
                        m.dex_loan_per_coll = None;
                        m.dex_route_missing = true;
                    }
                    probed_at.insert(mkt_id, now);
                }
                DexSpotProbe::Unavailable => {
                    // Retry in ~60s instead of full 300s cooldown
                    if let Some(retry_at) = now.checked_sub(Duration::from_secs(240)) {
                        probed_at.insert(mkt_id, retry_at);
                    }
                }
            }
        }
    }

    if probed_at.len() > 512 {
        probed_at.retain(|k, _| state.markets.contains_key(k));
    }
}

async fn run_one_scan(
    http_pool: &mut HttpProviderPool,
    config: &MorphoBotConfig,
    state: &mut MorphoState,
    executor: &mut MorphoExecutor,
) -> bool {
    match http_pool
        .race_scan_positions(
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
            let actionable_opps: Vec<_> = summary
                .live_opportunities
                .iter()
                .filter(|opp| !state.is_ignored_zombie(opp.market_id, opp.borrower))
                .cloned()
                .collect();
            if config.discord_notify_dry_run {
                for opp in &actionable_opps {
                    if !state.is_active_opportunity(opp.market_id, opp.borrower) {
                        executor.notify_dry_run_opportunity(opp);
                    }
                }
            }
            if executor.is_enabled() {
                if !actionable_opps.is_empty() {
                    executor
                        .process_opportunities(
                            http_pool.current(),
                            config,
                            &actionable_opps,
                            state.latest_base_fee_wei,
                            state.native_price_usd,
                        )
                        .await;
                }
                if !summary.near_candidates.is_empty() {
                    executor
                        .prewarm_near_quotes(config, &summary.near_candidates)
                        .await;
                }
            }
            let closed_any = state.reconcile_opportunities(
                state.latest_block_number,
                config.max_zombie_blocks,
                summary.live_opportunities,
                &summary.underwater_keys,
            );
            state.mark_ignored_zombies(&mut summary.top_risky_positions);
            state.top_risky_positions = summary.top_risky_positions;
            if closed_any {
                if let Err(err) = state.save_history(&config.history_path) {
                    warn!(error = %err, "Failed to persist Morpho dry-run history");
                }
            }
            true
        }
        Err(err) => {
            warn!(error = %err, block = state.latest_block_number, "Morpho Multicall3 scan failed across RPC pool");
            false
        }
    }
}

/// High-frequency fast scan targeting only top hot-priority positions (single Multicall3 batch),
/// dispatching Phase 2 execution immediately and pre-warming DEX quotes without modifying full-scan stats.
/// Returns `true` when any live opportunity was detected.
async fn run_hot_scan(
    http_pool: &mut HttpProviderPool,
    config: &MorphoBotConfig,
    state: &mut MorphoState,
    executor: &mut MorphoExecutor,
) -> bool {
    let slice_len = state.positions.len().min(config.hot_scan_limit);
    if slice_len == 0 {
        return false;
    }

    match http_pool
        .race_scan_positions(
            config,
            &state.markets,
            &state.positions[..slice_len],
            state.latest_base_fee_wei,
            state.native_price_usd,
        )
        .await
    {
        Ok(summary) => {
            if let Some(hf) = summary.lowest_hf {
                state.lowest_hf = Some(match state.lowest_hf {
                    Some(prev) => prev.min(hf),
                    None => hf,
                });
            }
            if executor.is_enabled() && !summary.near_candidates.is_empty() {
                executor
                    .prewarm_near_quotes(config, &summary.near_candidates)
                    .await;
            }
            let actionable_opps: Vec<_> = summary
                .live_opportunities
                .into_iter()
                .filter(|opp| !state.is_ignored_zombie(opp.market_id, opp.borrower))
                .collect();
            if actionable_opps.is_empty() {
                return false;
            }
            state.liquidatable_now = state.liquidatable_now.max(summary.liquidatable_now);
            if executor.is_enabled() {
                executor
                    .process_opportunities(
                        http_pool.current(),
                        config,
                        &actionable_opps,
                        state.latest_base_fee_wei,
                        state.native_price_usd,
                    )
                    .await;
            }
            true
        }
        Err(_) => false,
    }
}

struct RpcEntry {
    label: String,
    provider: DynProvider,
}

struct HttpProviderPool {
    entries: Vec<RpcEntry>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    idx: usize,
}

impl HttpProviderPool {
    async fn connect_all(urls: &[String], expected_chain_id: u64) -> Result<Self> {
        let mut entries = Vec::new();
        for url in urls {
            match connect_http_provider(url) {
                Ok(provider) => match provider.get_chain_id().await {
                    Ok(cid) if cid == expected_chain_id => {
                        entries.push(RpcEntry {
                            label: redact_url(url),
                            provider,
                        });
                    }
                    Ok(cid) => {
                        warn!(
                            rpc = %redact_url(url),
                            returned_chain_id = cid,
                            expected_chain_id,
                            "Skipping HTTP RPC due to chain ID mismatch"
                        );
                    }
                    Err(err) => {
                        warn!(rpc = %redact_url(url), error = %err, "HTTP RPC initial check failed");
                    }
                },
                Err(err) => {
                    warn!(rpc = %redact_url(url), error = %err, "Invalid HTTP RPC URL");
                }
            }
        }
        if entries.is_empty() {
            bail!("All configured HTTP RPC endpoints failed chain ID verification");
        }
        Ok(Self {
            entries,
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            idx: 0,
        })
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn current(&self) -> &DynProvider {
        &self.entries[self.idx].provider
    }

    fn current_label(&self) -> &str {
        &self.entries[self.idx].label
    }

    /// Selects up to `max_n` healthy endpoints using round-robin rotation to spread public RPC load
    /// evenly while putting 429 rate-limited endpoints on a 30s automatic cooldown.
    fn next_round_robin_providers(&mut self, max_n: usize) -> Vec<(String, DynProvider)> {
        let len = self.entries.len();
        if len == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let mut healthy = Vec::with_capacity(len);
        {
            let mut map = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, until| *until > now);
            for offset in 0..len {
                let pos = (self.idx + offset) % len;
                if !map.contains_key(&self.entries[pos].label) {
                    healthy.push(pos);
                }
            }
        }

        if healthy.is_empty() {
            // If every endpoint is cooling down simultaneously, fall back to full list rather than stalling
            healthy.extend(0..len);
        }

        self.idx = (self.idx + 1) % len;

        healthy
            .into_iter()
            .take(max_n.max(1))
            .map(|pos| {
                let entry = &self.entries[pos];
                (entry.label.clone(), entry.provider.clone())
            })
            .collect()
    }

    async fn race_latest_block(&mut self) -> Result<Option<(u64, Option<u128>)>> {
        let providers = self.next_round_robin_providers(2);
        if providers.len() == 1 {
            let (lbl, p) = &providers[0];
            match p.get_block_by_number(BlockNumberOrTag::Latest).await {
                Ok(blk) => {
                    return Ok(blk.map(|b| {
                        (
                            b.header.number,
                            b.header.base_fee_per_gas.map(u128::from),
                        )
                    }));
                }
                Err(err) => {
                    maybe_cooldown_rpc(&self.cooldowns, lbl, &err.to_string());
                    return Err(err.into());
                }
            }
        }

        let cooldowns = Arc::clone(&self.cooldowns);
        let futs: Vec<_> = providers
            .into_iter()
            .map(|(lbl, p)| {
                let cd = Arc::clone(&cooldowns);
                Box::pin(async move {
                    match p.get_block_by_number(BlockNumberOrTag::Latest).await {
                        Ok(blk) => Ok::<_, alloy::transports::TransportError>(blk.map(|b| {
                            (
                                b.header.number,
                                b.header.base_fee_per_gas.map(u128::from),
                            )
                        })),
                        Err(err) => {
                            maybe_cooldown_rpc(&cd, &lbl, &err.to_string());
                            Err(err)
                        }
                    }
                })
            })
            .collect();

        match select_ok(futs).await {
            Ok((res, _remaining)) => Ok(res),
            Err(err) => Err(err.into()),
        }
    }

    async fn race_scan_positions(
        &mut self,
        config: &MorphoBotConfig,
        markets: &HashMap<FixedBytes<32>, MorphoMarketMeta>,
        positions: &[MorphoSeededPosition],
        base_fee_wei: u128,
        native_price_usd: f64,
    ) -> Result<OnchainScanSummary> {
        let providers = self.next_round_robin_providers(2);
        if providers.len() == 1 {
            let (lbl, p) = &providers[0];
            let res = scan_morpho_positions_onchain(
                p,
                config,
                markets,
                positions,
                base_fee_wei,
                native_price_usd,
            )
            .await;
            if let Err(ref err) = res {
                maybe_cooldown_rpc(&self.cooldowns, lbl, &err.to_string());
            }
            return res;
        }

        let cooldowns = Arc::clone(&self.cooldowns);
        let futs: Vec<_> = providers
            .into_iter()
            .map(|(lbl, p)| {
                let cd = Arc::clone(&cooldowns);
                Box::pin(async move {
                    match scan_morpho_positions_onchain(
                        &p,
                        config,
                        markets,
                        positions,
                        base_fee_wei,
                        native_price_usd,
                    )
                    .await
                    {
                        Ok(summary) => Ok(summary),
                        Err(err) => {
                            maybe_cooldown_rpc(&cd, &lbl, &err.to_string());
                            Err(err)
                        }
                    }
                })
            })
            .collect();

        match select_ok(futs).await {
            Ok((res, _remaining)) => Ok(res),
            Err(err) => Err(err),
        }
    }

    fn rotate(&mut self) {
        if self.entries.len() > 1 {
            let prev = self.idx;
            self.idx = (self.idx + 1) % self.entries.len();
            warn!(
                from = %self.entries[prev].label,
                to = %self.entries[self.idx].label,
                "Rotating HTTP RPC endpoint"
            );
        }
    }
}

fn maybe_cooldown_rpc(
    cooldowns: &Mutex<HashMap<String, Instant>>,
    label: &str,
    err_msg: &str,
) {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("429")
        || lower.contains("rate")
        || lower.contains("too many")
        || lower.contains("limit")
    {
        if let Ok(mut map) = cooldowns.lock() {
            map.insert(label.to_string(), Instant::now() + Duration::from_secs(30));
            warn!(rpc = %label, "HTTP RPC rate-limited (429); isolating for 30s");
        }
    }
}

fn publish_dashboard(
    state: &MorphoState,
    execution: &ExecutionTelemetry,
    config: &MorphoBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<MorphoDashboardSnapshot>>,
    status_override: Option<(&str, &str)>,
) {
    let snap = state.build_dashboard_snapshot(config, execution, started_at, status_override);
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
