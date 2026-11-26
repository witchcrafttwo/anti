mod config;
mod contracts;
mod dashboard;
mod live;
mod simulator;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockNumberOrTag,
    providers::{DynProvider, Provider, ProviderBuilder},
};
use anyhow::{bail, Context, Result};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{LogFormat, LpBotConfig},
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_lp_dashboard_server,
        PAUSED_STATUS_DETAIL,
    },
    live::{LpLiveManager, LpModeCommand},
    simulator::{fetch_all_pool_samples, unix_now_secs, LpDashboardSnapshot, LpState},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = LpBotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path("lp", &config.chain);
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        chain = %config.chain,
        chain_id = config.chain_id,
        http = ?config.redacted_http_urls(),
        pools = config.pools.len(),
        capital_usd = config.capital_usd,
        scan_interval_secs = config.scan_interval_secs,
        dashboard_bind = %config.dashboard_bind,
        monitoring_enabled = initial_enabled,
        "Starting Base Uniswap v3 LP Simulator & Auto-Range Bot (PHASE 1)"
    );

    let started_at = Instant::now();
    let mut initial_snap = LpDashboardSnapshot::initializing(
        &config,
        "Base Uniswap v3 プールへ接続中...",
    );
    if !initial_enabled {
        initial_snap.status = "PAUSED".to_string();
        initial_snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _) = watch::channel(Arc::new(initial_snap));
    let (reset_tx, mut reset_rx) = mpsc::unbounded_channel::<oneshot::Sender<Result<(), String>>>();
    let (mode_tx, mut mode_rx) = mpsc::unbounded_channel::<LpModeCommand>();
    let mut live_mgr = LpLiveManager::initialize(&config)?;

    let _dashboard_handle = spawn_lp_dashboard_server(
        config.dashboard_bind.clone(),
        dash_tx.clone(),
        power_tx,
        reset_tx,
        mode_tx,
        pause_marker,
        started_at,
    )
    .await?;

    let mut backoff_secs = 2u64;

    loop {
        if !*power_rx.borrow_and_update() {
            let mut snap = (*dash_tx.borrow()).as_ref().clone();
            snap.status = "PAUSED".to_string();
            snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
            snap.uptime_secs = started_at.elapsed().as_secs();
            let _ = dash_tx.send(Arc::new(snap));

            tokio::select! {
                _ = shutdown_signal() => {
                    info!("Shutdown signal handled cleanly while LP bot paused. Exiting.");
                    break;
                }
                res = power_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                Some(reply_tx) = reset_rx.recv() => {
                    let _ = std::fs::remove_file(&config.state_path);
                    let _ = reply_tx.send(Ok(()));
                }
                Some(cmd) = mode_rx.recv() => {
                    let _ = cmd.reply_tx.send(Err("監視 OFF 中です。先に「監視 ON」にしてください".to_string()));
                }
            }
            continue;
        }

        let session_started = Instant::now();
        match run_session(
            &config,
            started_at,
            &dash_tx,
            &mut reset_rx,
            &mut mode_rx,
            &mut live_mgr,
            &mut power_rx,
        )
        .await
        {
            Ok(SessionOutcome::Shutdown) => {
                info!("LP bot shutdown handled cleanly. Exiting.");
                break;
            }
            Ok(SessionOutcome::Paused) => {
                info!("LP bot monitoring paused via dashboard; RPC traffic stopped.");
                backoff_secs = 2;
                continue;
            }
            Err(err) => {
                if !*power_rx.borrow_and_update() {
                    backoff_secs = 2;
                    continue;
                }
                if session_started.elapsed() > Duration::from_secs(60) {
                    backoff_secs = 2;
                }
                error!(
                    error = %err,
                    reconnect_in_secs = backoff_secs,
                    "LP bot session errored; scheduling reconnect"
                );
                let mut snap = (*dash_tx.borrow()).as_ref().clone();
                snap.status = "RECONNECTING".to_string();
                snap.status_detail = format!("再接続待機中 ({backoff_secs}秒): {err}");
                snap.uptime_secs = started_at.elapsed().as_secs();
                let _ = dash_tx.send(Arc::new(snap));

                tokio::select! {
                    _ = shutdown_signal() => {
                        info!("Shutdown signal received during LP reconnect wait.");
                        break;
                    }
                    res = power_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if *power_rx.borrow_and_update() {
                            backoff_secs = 2;
                        }
                    }
                    Some(reply_tx) = reset_rx.recv() => {
                        let _ = std::fs::remove_file(&config.state_path);
                        let _ = reply_tx.send(Ok(()));
                    }
                    Some(cmd) = mode_rx.recv() => {
                        let _ = cmd.reply_tx.send(Err("RPC 再接続中のため少し待ってから再試行してください".to_string()));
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
    config: &LpBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<LpDashboardSnapshot>>,
    reset_rx: &mut mpsc::UnboundedReceiver<oneshot::Sender<Result<(), String>>>,
    mode_rx: &mut mpsc::UnboundedReceiver<LpModeCommand>,
    live_mgr: &mut LpLiveManager,
    power_rx: &mut watch::Receiver<bool>,
) -> Result<SessionOutcome> {
    let mut providers = connect_http_providers(&config.rpc_http_urls)?;
    let mut provider_idx = 0usize;
    let mut consecutive_errors = 0u32;

    let fx_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("antigravity-lp-bot/0.1")
        .build()
        .context("Failed to initialize HTTP FX client")?;

    let mut state = LpState::new();
    state.usd_jpy_rate = config.usd_jpy_rate;
    if config.usd_jpy_auto_fetch {
        if let Some(rate) = fetch_live_usd_jpy(&fx_client).await {
            state.usd_jpy_rate = rate;
            info!(usd_jpy_rate = format!("{rate:.2}"), "Fetched live USD/JPY rate");
        }
    }
    match state.load_from_disk(&config.state_path, config.capital_usd) {
        Ok(true) => info!(
            pools = state.pools.len(),
            rebalances = state.recent_rebalances.len(),
            "Loaded persisted LP simulation state"
        ),
        Ok(false) => {}
        Err(err) => warn!(error = %err, "Failed to load LP state; starting fresh"),
    }

    if let Err(err) = poll_once(&providers[provider_idx], config, &mut state).await {
        warn!(error = %err, "Initial LP pool poll failed on primary RPC; trying fallback");
        provider_idx = (provider_idx + 1) % providers.len();
        poll_once(&providers[provider_idx], config, &mut state).await?;
    }
    if let Err(err) = state.save_to_disk(&config.state_path, config.capital_usd) {
        warn!(error = %err, "Failed to save initial LP state");
    }
    live_mgr.on_tick(&providers[provider_idx], config, &state).await;
    publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);

    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }

    let mut scan_tick = interval(Duration::from_secs(config.scan_interval_secs));
    scan_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    scan_tick.tick().await;

    let mut heartbeat_tick = interval(Duration::from_secs(60));
    heartbeat_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut fx_tick = interval(Duration::from_secs(600));
    fx_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    fx_tick.tick().await;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        block = state.latest_block_number,
        eth_usd = format!("{:.2}", state.eth_price_usd),
        btc_usd = format!("{:.2}", state.btc_price_usd),
        "Live Base Uniswap v3 LP monitoring active"
    );

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                if let Err(err) = state.save_to_disk(&config.state_path, config.capital_usd) {
                    warn!(error = %err, "Failed to save LP state on shutdown");
                }
                return Ok(SessionOutcome::Shutdown);
            }

            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    let _ = state.save_to_disk(&config.state_path, config.capital_usd);
                    return Ok(SessionOutcome::Paused);
                }
            }

            Some(reply_tx) = reset_rx.recv() => {
                state.reset();
                let _ = poll_once(&providers[provider_idx], config, &mut state).await;
                let res = state.save_to_disk(&config.state_path, config.capital_usd)
                    .map_err(|e| e.to_string());
                publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                let _ = reply_tx.send(res);
                info!("LP simulation state reset via dashboard");
            }

            Some(cmd) = mode_rx.recv() => {
                let res = live_mgr
                    .handle_control_command(&providers[provider_idx], config, &state, cmd.action)
                    .await;
                publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                let _ = cmd.reply_tx.send(res);
            }

            _ = scan_tick.tick() => {
                match poll_once(&providers[provider_idx], config, &mut state).await {
                    Ok(rebalanced) => {
                        consecutive_errors = 0;
                        live_mgr.on_tick(&providers[provider_idx], config, &state).await;
                        if rebalanced || state.last_saved_at.elapsed() >= Duration::from_secs(300) {
                            if let Err(err) = state.save_to_disk(&config.state_path, config.capital_usd) {
                                warn!(error = %err, "Failed to persist LP state");
                            }
                        }
                        publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                    }
                    Err(err) => {
                        consecutive_errors += 1;
                        warn!(error = %err, rpc_idx = provider_idx, "LP RPC poll failed");
                        provider_idx = (provider_idx + 1) % providers.len();
                        if consecutive_errors >= 6 && providers.len() == 1 {
                            providers = connect_http_providers(&config.rpc_http_urls)?;
                            consecutive_errors = 0;
                        }
                        let stale = state.last_block_received_at.elapsed().as_secs();
                        if stale > config.stale_block_timeout_secs {
                            publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                            bail!("LP RPC stale for {stale}s; restarting session");
                        }
                    }
                }
            }

            _ = fx_tick.tick(), if config.usd_jpy_auto_fetch => {
                if let Some(rate) = fetch_live_usd_jpy(&fx_client).await {
                    state.usd_jpy_rate = rate;
                    publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                }
            }

            _ = heartbeat_tick.tick() => {
                let snap = state.build_dashboard_snapshot(
                    config,
                    started_at,
                    None,
                    live_mgr.build_telemetry(config, &state),
                );
                let best = snap
                    .strategies
                    .iter()
                    .max_by(|a, b| a.net_pnl_usd.total_cmp(&b.net_pnl_usd));
                info!(
                    block = state.latest_block_number,
                    eth_usd = format!("{:.2}", state.eth_price_usd),
                    btc_usd = format!("{:.2}", state.btc_price_usd),
                    best_strategy = best.map(|s| format!("{} {}", s.pool_label, s.strategy_name)).unwrap_or_default(),
                    best_apr_pct = best.map(|s| format!("{:.1}%", s.realized_fee_apr_pct)).unwrap_or_default(),
                    best_net_usd = best.map(|s| format!("{:+.4}", s.net_pnl_usd)).unwrap_or_default(),
                    "Base Uniswap v3 LP simulator heartbeat"
                );
            }
        }
    }
}

async fn poll_once(
    provider: &DynProvider,
    config: &LpBotConfig,
    state: &mut LpState,
) -> Result<bool> {
    let (block_res, samples_res) = tokio::join!(
        provider.get_block_by_number(BlockNumberOrTag::Latest),
        fetch_all_pool_samples(provider, config)
    );
    let block_opt = block_res.context("Failed to fetch latest Base block")?;
    let samples = samples_res?;

    if let Some(block) = block_opt {
        state.latest_block_number = block.header.number;
        if let Some(bf) = block.header.base_fee_per_gas {
            state.latest_base_fee_wei = u128::from(bf);
        }
        state.last_block_received_at = Instant::now();
    }

    Ok(state.apply_samples(config, &samples, unix_now_secs()))
}

async fn fetch_live_usd_jpy(client: &reqwest::Client) -> Option<f64> {
    if let Ok(resp) = client
        .get("https://api.coinbase.com/v2/exchange-rates?currency=USD")
        .send()
        .await
    {
        if let Ok(json) = resp.json::<serde_json::Value>().await {
            if let Some(rate) = json
                .pointer("/data/rates/JPY")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
            {
                if rate.is_finite() && (50.0..=500.0).contains(&rate) {
                    return Some(rate);
                }
            }
        }
    }

    if let Ok(resp) = client
        .get("https://open.er-api.com/v6/latest/USD")
        .send()
        .await
    {
        if let Ok(json) = resp.json::<serde_json::Value>().await {
            if let Some(rate) = json
                .pointer("/rates/JPY")
                .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())))
            {
                if rate.is_finite() && (50.0..=500.0).contains(&rate) {
                    return Some(rate);
                }
            }
        }
    }

    None
}

fn connect_http_providers(urls: &[String]) -> Result<Vec<DynProvider>> {
    let mut out = Vec::with_capacity(urls.len());
    for raw in urls {
        let parsed: reqwest::Url = raw
            .parse()
            .with_context(|| format!("Invalid RPC_HTTP_URL entry: {raw}"))?;
        out.push(ProviderBuilder::new().connect_http(parsed).erased());
    }
    Ok(out)
}

fn publish_dashboard(
    state: &LpState,
    config: &LpBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<LpDashboardSnapshot>>,
    status_override: Option<(&str, &str)>,
    live_mgr: &LpLiveManager,
) {
    let snap = state.build_dashboard_snapshot(
        config,
        started_at,
        status_override,
        live_mgr.build_telemetry(config, state),
    );
    let _ = dash_tx.send(Arc::new(snap));
}

fn init_tracing(log_format: LogFormat) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,lp_bot=debug"));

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
