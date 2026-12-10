mod ai_activity;
mod ai_committee;
mod client;
mod config;
mod dashboard;
mod live;
mod pg_store;
mod simulator;
mod strategies;
mod ws;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use tokio::{
    sync::{mpsc, watch},
    time::{interval, MissedTickBehavior},
};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

use crate::{
    client::HlAssetMarket,
    config::{HlBotConfig, LogFormat, MONITORED_HL_COINS},
    dashboard::{
        load_initial_monitoring_enabled, pause_marker_path, spawn_hl_dashboard_server,
        PAUSED_STATUS_DETAIL,
    },
    live::{HlControlAction, HlDashboardSnapshot, HlLiveManager, HlModeCommand},
    ws::{spawn_hyperliquid_ws, HlWsEvent, HlWsHandle},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Paused,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let config = HlBotConfig::from_env()?;
    init_tracing(config.log_format);

    let pause_marker = pause_marker_path();
    let initial_enabled = load_initial_monitoring_enabled(&pause_marker);
    let (power_tx, mut power_rx) = watch::channel(initial_enabled);

    info!(
        execution_mode = config.execution_mode.label(),
        strategy = config.strategy_mode.id(),
        symbol = %config.symbol,
        leverage = config.leverage,
        budget_usd = config.budget_usd,
        scan_interval_secs = config.scan_interval_secs,
        dashboard_bind = %config.dashboard_bind,
        monitoring_enabled = initial_enabled,
        "Starting Hyperliquid Perp Bot (Low-Lev Grid & Funding Rate)"
    );

    let started_at = Instant::now();
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("antigravity-hl-bot/0.1")
        .build()
        .context("Failed to initialize HTTP client for Hyperliquid")?;

    let mut live_mgr = HlLiveManager::initialize(http_client.clone(), &config)?;
    let mut ai_result_rx = live_mgr.take_ai_result_rx();
    let (ws_event_tx, mut ws_event_rx) = mpsc::channel::<HlWsEvent>(64);
    let ws_handle = spawn_hyperliquid_ws(
        live_mgr.ws_enabled(),
        live_mgr.account_address(),
        power_tx.subscribe(),
        ws_event_tx,
    );
    live_mgr.set_ws_telemetry(ws_handle.snapshot().await);

    let empty_markets: HashMap<String, HlAssetMarket> = HashMap::new();
    let mut initial_snap = HlDashboardSnapshot::initializing(
        &config,
        "Hyperliquid マーケットへ接続中...",
        live_mgr.build_telemetry(&config),
        live_mgr.build_sim_snapshot(&empty_markets),
    );
    if !initial_enabled {
        initial_snap.status = "PAUSED".to_string();
        initial_snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let (dash_tx, _dash_rx) = watch::channel(Arc::new(initial_snap));
    let (mode_tx, mut mode_rx) = mpsc::unbounded_channel::<HlModeCommand>();

    let _dashboard_handle = spawn_hl_dashboard_server(
        &config,
        http_client,
        dash_tx.clone(),
        power_tx,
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
            dash_tx.send_replace(Arc::new(snap));

            tokio::select! {
                _ = shutdown_signal() => {
                    info!("Shutdown signal handled cleanly while HL bot paused. Exiting.");
                    break;
                }
                res = power_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                Some(cmd) = mode_rx.recv() => {
                    handle_idle_mode_command(&mut live_mgr, &config, &dash_tx, cmd, "監視 OFF 中です。先に「監視 ON」にしてください");
                }
            }
            continue;
        }

        let session_started = Instant::now();
        match run_session(
            &config,
            started_at,
            &dash_tx,
            &mut mode_rx,
            &mut live_mgr,
            &mut power_rx,
            &ws_handle,
            &mut ws_event_rx,
            &mut ai_result_rx,
        )
        .await
        {
            Ok(SessionOutcome::Shutdown) => {
                info!("Hyperliquid bot shutdown handled cleanly. Exiting.");
                break;
            }
            Ok(SessionOutcome::Paused) => {
                info!("Hyperliquid bot monitoring paused via dashboard; API traffic stopped.");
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
                error!(error = %err, reconnect_in_secs = backoff_secs, "HL session errored; scheduling reconnect");
                let mut snap = (*dash_tx.borrow()).as_ref().clone();
                snap.status = "RECONNECTING".to_string();
                snap.status_detail = format!("再接続待機中 ({backoff_secs}秒): {err}");
                snap.uptime_secs = started_at.elapsed().as_secs();
                dash_tx.send_replace(Arc::new(snap));

                tokio::select! {
                    _ = shutdown_signal() => break,
                    res = power_rx.changed() => {
                        if res.is_err() { break; }
                        if *power_rx.borrow_and_update() { backoff_secs = 2; }
                    }
                    Some(cmd) = mode_rx.recv() => {
                        handle_idle_mode_command(&mut live_mgr, &config, &dash_tx, cmd, "Hyperliquid API 再接続中のため少し待ってから再試行してください");
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }
    }

    Ok(())
}

fn handle_idle_mode_command(
    live_mgr: &mut HlLiveManager,
    config: &HlBotConfig,
    dash_tx: &watch::Sender<Arc<HlDashboardSnapshot>>,
    cmd: HlModeCommand,
    unavailable: &str,
) {
    let response = match cmd.action {
        HlControlAction::AiPreference(preference) => {
            live_mgr.apply_ai_preference(config, preference).map(|()| {
                let live = live_mgr.build_telemetry(config);
                dash_tx.send_modify(|snapshot| Arc::make_mut(snapshot).live = live.clone());
                live
            })
        }
        _ => Err(unavailable.to_string()),
    };
    let _ = cmd.reply_tx.send(response);
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    config: &HlBotConfig,
    started_at: Instant,
    dash_tx: &watch::Sender<Arc<HlDashboardSnapshot>>,
    mode_rx: &mut mpsc::UnboundedReceiver<HlModeCommand>,
    live_mgr: &mut HlLiveManager,
    power_rx: &mut watch::Receiver<bool>,
    ws_handle: &HlWsHandle,
    ws_event_rx: &mut mpsc::Receiver<HlWsEvent>,
    ai_result_rx: &mut mpsc::UnboundedReceiver<ai_committee::AiCommitteeJobResult>,
) -> Result<SessionOutcome> {
    let mut markets: HashMap<String, HlAssetMarket> = HashMap::new();

    poll_markets_once(live_mgr, &mut markets).await?;
    let mut last_rest_poll_at = Instant::now();
    let mut last_feed_at = Instant::now();
    let mut last_ws_dash_publish = Instant::now() - Duration::from_secs(10);
    let mut last_active_px = markets
        .get(live_mgr.selected_symbol())
        .map(|m| m.mid_px)
        .unwrap_or(0.0);

    live_mgr.set_ws_telemetry(ws_handle.snapshot().await);
    live_mgr.on_tick(config, &markets).await;
    publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);

    if !*power_rx.borrow_and_update() {
        return Ok(SessionOutcome::Paused);
    }

    let mut scan_tick = interval(Duration::from_secs(config.scan_interval_secs));
    scan_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    scan_tick.tick().await;

    let mut heartbeat_tick = interval(Duration::from_secs(60));
    heartbeat_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(SessionOutcome::Shutdown),
            res = power_rx.changed() => {
                if res.is_err() || !*power_rx.borrow_and_update() {
                    return Ok(SessionOutcome::Paused);
                }
            }
            Some(cmd) = mode_rx.recv() => {
                let res = live_mgr.handle_control_command(config, &markets, cmd.action).await;
                if ws_handle.is_enabled() != live_mgr.ws_enabled() {
                    ws_handle.set_enabled(live_mgr.ws_enabled()).await;
                }
                live_mgr.set_ws_telemetry(ws_handle.snapshot().await);
                publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                let _ = cmd.reply_tx.send(res);
                // Run initial Market Neutral Maker-chase rebalance immediately AFTER returning
                // the HTTP response so the UI reflects LIVE instantaneously without timing out.
                if live_mgr.needs_immediate_mn_rebalance() {
                    live_mgr.on_tick(config, &markets).await;
                    publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                }
            }
            Some(ws_evt) = ws_event_rx.recv() => {
                live_mgr.set_ws_telemetry(ws_handle.snapshot().await);
                match ws_evt {
                    HlWsEvent::AllMids(mids) => {
                        for (coin, px) in mids {
                            if let Some(mkt) = markets.get_mut(&coin) {
                                mkt.mid_px = px;
                                // Keep mark_px synced closely when REST metadata is healthy
                                mkt.mark_px = px;
                            }
                        }
                        last_feed_at = Instant::now();
                        let crash_just_triggered = live_mgr.on_ws_mids_update(&markets);
                        let cur_active_px = markets
                            .get(live_mgr.selected_symbol())
                            .map(|m| m.mid_px)
                            .unwrap_or(0.0);
                        let moved_sharply = last_active_px > 0.0
                            && cur_active_px > 0.0
                            && ((cur_active_px - last_active_px).abs() / last_active_px) >= 0.0025;

                        if crash_just_triggered {
                            if live_mgr.on_fast_ws_tick(config, &markets, "crash_shield_triggered", 500).await {
                                last_active_px = cur_active_px;
                            }
                            publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                            last_ws_dash_publish = Instant::now();
                        } else if moved_sharply && live_mgr.is_live() {
                            if live_mgr.on_fast_ws_tick(config, &markets, "price_move_0.25pct", 2000).await {
                                last_active_px = cur_active_px;
                            }
                            publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                            last_ws_dash_publish = Instant::now();
                        } else if last_ws_dash_publish.elapsed() >= Duration::from_millis(1000) {
                            publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                            last_ws_dash_publish = Instant::now();
                        }
                    }
                    HlWsEvent::AccountOrderOrFill { summary } => {
                        let _ = live_mgr.on_fast_ws_tick(config, &markets, &summary, 500).await;
                        last_active_px = markets
                            .get(live_mgr.selected_symbol())
                            .map(|m| m.mid_px)
                            .unwrap_or(last_active_px);
                        publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                        last_ws_dash_publish = Instant::now();
                    }
                    HlWsEvent::StatusUpdated => {
                        publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                    }
                }
            }
            Some((job_id, ai_outcome)) = ai_result_rx.recv() => {
                live_mgr.apply_ai_committee_outcome(config, &markets, job_id, ai_outcome).await;
                publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
            }
            _ = scan_tick.tick() => {
                match poll_markets_once(live_mgr, &mut markets).await {
                    Ok(()) => {
                        last_rest_poll_at = Instant::now();
                        last_feed_at = Instant::now();
                        live_mgr.set_ws_telemetry(ws_handle.snapshot().await);
                        live_mgr.on_tick(config, &markets).await;
                        last_active_px = markets
                            .get(live_mgr.selected_symbol())
                            .map(|m| m.mid_px)
                            .unwrap_or(last_active_px);
                        publish_dashboard(config, started_at, last_feed_at, &markets, live_mgr, dash_tx);
                    }
                    Err(err) => {
                        warn!(error = %err, "Hyperliquid metaAndAssetCtxs poll failed");
                        let ws_connected = ws_handle.snapshot().await.connected;
                        let rest_limit = if ws_connected {
                            config.stale_timeout_secs.saturating_mul(2)
                        } else {
                            config.stale_timeout_secs
                        };
                        let rest_stale = last_rest_poll_at.elapsed().as_secs();
                        if rest_stale > rest_limit {
                            publish_dashboard(config, started_at, last_rest_poll_at, &markets, live_mgr, dash_tx);
                            bail!("Hyperliquid REST metadata feed stale for {rest_stale}s; restarting session");
                        }
                    }
                }
            }
            _ = heartbeat_tick.tick() => {
                live_mgr.set_ws_telemetry(ws_handle.snapshot().await);
                let live = live_mgr.build_telemetry(config);
                info!(
                    mode = %live.mode,
                    strategy = %live.strategy_mode,
                    symbol = %live.selected_symbol,
                    leverage = live.leverage,
                    equity_usd = format!("{:.2}", live.account_value_usd),
                    positions = live.open_positions.len(),
                    open_orders = live.active_open_orders_count,
                    ws_state = %live.ws.state,
                    crash_shield = live.crash_shield_active,
                    regime = %live.regime_id,
                    "Hyperliquid perp bot heartbeat"
                );
            }
        }
    }
}

async fn poll_markets_once(
    live_mgr: &mut HlLiveManager,
    markets: &mut HashMap<String, HlAssetMarket>,
) -> Result<()> {
    let client = live_mgr.client().clone();
    let (perp_res, spot_res) =
        tokio::join!(client.fetch_meta_and_ctxs(), client.fetch_spot_meta_and_ctxs());
    let list = perp_res?;
    for m in list {
        markets.insert(m.coin.clone(), m);
    }
    live_mgr.update_perp_px_cache(markets);
    match spot_res {
        Ok((spot_mkts, spot_px)) => {
            live_mgr.update_spot_markets(spot_mkts, spot_px);
        }
        Err(err) => {
            warn!(error = %err, "Hyperliquid spotMetaAndAssetCtxs poll failed; retaining cached Spot markets");
        }
    }
    Ok(())
}

fn publish_dashboard(
    config: &HlBotConfig,
    started_at: Instant,
    last_poll_at: Instant,
    markets: &HashMap<String, HlAssetMarket>,
    live_mgr: &HlLiveManager,
    dash_tx: &watch::Sender<Arc<HlDashboardSnapshot>>,
) {
    let age = last_poll_at.elapsed().as_secs();
    let status = if age > config.stale_timeout_secs {
        "STALE"
    } else {
        "HEALTHY"
    };
    let live = live_mgr.build_telemetry(config);
    let sim = live_mgr.build_sim_snapshot(markets);
    let monitored: Vec<HlAssetMarket> = MONITORED_HL_COINS
        .iter()
        .filter_map(|c| markets.get(*c).cloned())
        .collect();
    let detail = if matches!(
        live.strategy_mode.as_str(),
        "market_neutral" | "short_term_reversal"
    ) {
        format!(
            "Hyperliquid {} (最大{}x / 予算 ${:.0})",
            live.strategy_label,
            live.leverage.min(config::MAX_HL_MN_LEVERAGE),
            live.budget_usd
        )
    } else if live.strategy_mode == "cash_carry" {
        format!(
            "Hyperliquid {} ({} Spot+Perp 最大{}x / 予算 ${:.0})",
            live.strategy_label,
            live.selected_symbol,
            live.leverage.min(config::MAX_HL_CASH_CARRY_LEVERAGE),
            live.budget_usd
        )
    } else {
        format!(
            "Hyperliquid {} ({} {}x / 予算 ${:.0})",
            live.strategy_label, live.selected_symbol, live.leverage, live.budget_usd
        )
    };
    let snap = HlDashboardSnapshot {
        exchange: "hyperliquid".to_string(),
        status: status.to_string(),
        status_detail: detail,
        uptime_secs: started_at.elapsed().as_secs(),
        scan_interval_secs: config.scan_interval_secs,
        last_poll_age_secs: age,
        markets: monitored,
        live,
        sim,
    };
    dash_tx.send_replace(Arc::new(snap));
}

fn init_tracing(log_format: LogFormat) {
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,hl_bot=debug"));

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
