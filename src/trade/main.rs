mod bitbank_private;
mod config;
mod dashboard;
mod engine;
mod live;
mod market;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    config::{LogFormat, TradeBotConfig},
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_trade_dashboard_server,
        PAUSED_STATUS_DETAIL,
    },
    engine::{unix_now_secs, TradeDashboardSnapshot, TradeState},
    live::{TradeLiveManager, TradeModeCommand},
    market::{fetch_bitbank_4h_candles, fetch_bitbank_tickers},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = TradeBotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path("trade", &config.exchange);
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        exchange = %config.exchange,
        pairs = config.pairs.len(),
        capital_jpy = config.capital_jpy,
        scan_interval_secs = config.scan_interval_secs,
        maker_fee_bps = config.maker_fee_bps,
        taker_fee_bps = config.taker_fee_bps,
        dashboard_bind = %config.dashboard_bind,
        monitoring_enabled = initial_enabled,
        "Starting bitbank Spot Grid (#4) & Technical Trend (#5) Simulator Bot (PHASE 1)"
    );

    let started_at = Instant::now();
    let mut initial_snap = TradeDashboardSnapshot::initializing(
        &config,
        "bitbank 公開マーケットへ接続中...",
    );
    if !initial_enabled {
        initial_snap.status = "PAUSED".to_string();
        initial_snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _) = watch::channel(Arc::new(initial_snap));
    let (reset_tx, mut reset_rx) = mpsc::unbounded_channel::<oneshot::Sender<Result<(), String>>>();
    let (mode_tx, mut mode_rx) = mpsc::unbounded_channel::<TradeModeCommand>();

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("antigravity-trade-bot/0.1")
        .build()
        .context("Failed to initialize HTTP client for bitbank")?;
    let mut live_mgr = TradeLiveManager::initialize(http_client.clone(), &config);

    let _dashboard_handle = spawn_trade_dashboard_server(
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
                    info!("Shutdown signal handled cleanly while Trade bot paused. Exiting.");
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
            &http_client,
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
                info!("Trade bot shutdown handled cleanly. Exiting.");
                break;
            }
            Ok(SessionOutcome::Paused) => {
                info!("Trade bot monitoring paused via dashboard; API traffic stopped.");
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
                    "Trade bot session errored; scheduling reconnect"
                );
                let mut snap = (*dash_tx.borrow()).as_ref().clone();
                snap.status = "RECONNECTING".to_string();
                snap.status_detail = format!("再接続待機中 ({backoff_secs}秒): {err}");
                snap.uptime_secs = started_at.elapsed().as_secs();
                let _ = dash_tx.send(Arc::new(snap));

                tokio::select! {
                    _ = shutdown_signal() => {
                        info!("Shutdown signal received during Trade reconnect wait.");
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
                        let _ = cmd.reply_tx.send(Err("bitbank API 再接続中のため少し待ってから再試行してください".to_string()));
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
    client: &reqwest::Client,
    config: &TradeBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<TradeDashboardSnapshot>>,
    reset_rx: &mut mpsc::UnboundedReceiver<oneshot::Sender<Result<(), String>>>,
    mode_rx: &mut mpsc::UnboundedReceiver<TradeModeCommand>,
    live_mgr: &mut TradeLiveManager,
    power_rx: &mut watch::Receiver<bool>,
) -> Result<SessionOutcome> {
    let mut state = TradeState::new();
    match state.load_from_disk(&config.state_path, config.capital_jpy) {
        Ok(true) => info!(
            strategies = state.strategies.len(),
            fills = state.recent_fills.len(),
            "Loaded persisted spot grid/trend simulation state"
        ),
        Ok(false) => {}
        Err(err) => warn!(error = %err, "Failed to load Trade state; starting fresh"),
    }

    refresh_all_candles(client, config, &mut state).await;
    poll_tickers_once(client, config, &mut state).await?;
    if let Err(err) = state.save_to_disk(&config.state_path, config.capital_jpy) {
        warn!(error = %err, "Failed to save initial Trade state");
    }
    live_mgr.on_tick(config, &state).await;
    publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);

    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }

    let mut scan_tick = interval(Duration::from_secs(config.scan_interval_secs));
    scan_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    scan_tick.tick().await;

    let mut candle_tick = interval(Duration::from_secs(6 * 3600));
    candle_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    candle_tick.tick().await;

    let mut heartbeat_tick = interval(Duration::from_secs(60));
    heartbeat_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    info!(
        strategies = state.strategies.len(),
        backtests = state.backtests.len(),
        "Live bitbank Spot Grid & Technical Trend simulator active"
    );

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                if let Err(err) = state.save_to_disk(&config.state_path, config.capital_jpy) {
                    warn!(error = %err, "Failed to save Trade state on shutdown");
                }
                return Ok(SessionOutcome::Shutdown);
            }

            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    let _ = state.save_to_disk(&config.state_path, config.capital_jpy);
                    return Ok(SessionOutcome::Paused);
                }
            }

            Some(reply_tx) = reset_rx.recv() => {
                state.reset();
                let _ = poll_tickers_once(client, config, &mut state).await;
                let res = state.save_to_disk(&config.state_path, config.capital_jpy)
                    .map_err(|e| e.to_string());
                publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                let _ = reply_tx.send(res);
                info!("Spot trade simulation state reset via dashboard");
            }

            Some(cmd) = mode_rx.recv() => {
                let res = live_mgr
                    .handle_control_command(config, &state, cmd.action)
                    .await;
                publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                let _ = cmd.reply_tx.send(res);
            }

            _ = scan_tick.tick() => {
                match poll_tickers_once(client, config, &mut state).await {
                    Ok(had_fill) => {
                        live_mgr.on_tick(config, &state).await;
                        if had_fill || state.last_saved_at.elapsed() >= Duration::from_secs(300) {
                            if let Err(err) = state.save_to_disk(&config.state_path, config.capital_jpy) {
                                warn!(error = %err, "Failed to persist Trade state");
                            }
                        }
                        publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                    }
                    Err(err) => {
                        warn!(error = %err, "bitbank /tickers_jpy poll failed");
                        let stale = state.last_poll_received_at.elapsed().as_secs();
                        if stale > config.stale_timeout_secs {
                            publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
                            bail!("bitbank ticker feed stale for {stale}s; restarting session");
                        }
                    }
                }
            }

            _ = candle_tick.tick() => {
                refresh_all_candles(client, config, &mut state).await;
                let _ = state.save_to_disk(&config.state_path, config.capital_jpy);
                publish_dashboard(&state, config, started_at, dash_tx, None, live_mgr);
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
                    .max_by(|a, b| a.net_pnl_jpy.total_cmp(&b.net_pnl_jpy));
                info!(
                    total_trades = snap.total_live_trades,
                    best_strategy = best.map(|s| format!("{} {}", s.pair_label, s.name)).unwrap_or_default(),
                    best_pnl_jpy = best.map(|s| format!("{:+.1} JPY", s.net_pnl_jpy)).unwrap_or_default(),
                    "bitbank spot grid/trend simulator heartbeat"
                );
            }
        }
    }
}

async fn refresh_all_candles(
    client: &reqwest::Client,
    config: &TradeBotConfig,
    state: &mut TradeState,
) {
    let now_unix = unix_now_secs();
    for spec in &config.pairs {
        match fetch_bitbank_4h_candles(client, spec.pair, now_unix, 260).await {
            Ok(candles) => {
                state.apply_pair_candles(spec, &candles, config);
                info!(
                    pair = spec.pair,
                    candles = candles.len(),
                    "Loaded 4h candles & updated 30d backtest"
                );
            }
            Err(err) => {
                warn!(pair = spec.pair, error = %err, "Failed fetching bitbank 4h candles");
            }
        }
    }
}

async fn poll_tickers_once(
    client: &reqwest::Client,
    config: &TradeBotConfig,
    state: &mut TradeState,
) -> Result<bool> {
    let tickers = fetch_bitbank_tickers(client).await?;
    Ok(state.apply_tickers(config, &tickers, unix_now_secs()))
}

fn publish_dashboard(
    state: &TradeState,
    config: &TradeBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<TradeDashboardSnapshot>>,
    status_override: Option<(&str, &str)>,
    live_mgr: &TradeLiveManager,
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
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,trade_bot=debug"));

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
