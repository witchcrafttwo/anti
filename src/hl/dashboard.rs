use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use crypto_trading_suite::control_operations::{control_error, ControlOperations, ControlResponse};
use serde::Deserialize;
use tokio::sync::{mpsc, watch};
use tracing::{error, info};

use crate::{
    ai_committee::{fetch_gemini_models, AiCommitteeSettings, GeminiEndpoint, GridAiSettings, GEMINI_API_BASE_URL},
    config::{HlBotConfig, HlExecutionMode},
    live::{HlAiPreference, HlControlAction, HlDashboardSnapshot, HlModeCommand},
    simulator::HlSimLiveTarget,
    strategies::{AutoBestConfig, HlStrategyParams},
};

pub const PAUSED_STATUS_DETAIL: &str =
    "監視 OFF（帯域節約のため Hyperliquid API 通信を停止中 / 管理画面からいつでも再開可能）";

#[derive(Debug, Deserialize)]
struct PowerRequest {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct HlModeRequest {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    strategy_mode: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    leverage: Option<u32>,
    #[serde(default)]
    budget_usd: Option<f64>,
    #[serde(default)]
    preset_id: Option<String>,
    #[serde(default)]
    sim_capital_usd: Option<f64>,
    #[serde(default)]
    sim_symbol: Option<String>,
    #[serde(default)]
    sim_mm_leverage: Option<u32>,
    #[serde(default)]
    sim_mn_leverage: Option<u32>,
    #[serde(default)]
    sim_lane_id: Option<String>,
    expected_live_target: Option<HlSimLiveTarget>,
    expected_current_mode: Option<String>,
    #[serde(default)]
    sim_strategy: Option<String>,
    #[serde(default)]
    sim_leverage: Option<u32>,
    #[serde(default)]
    sim_shields_enabled: Option<bool>,
    #[serde(default)]
    sim_label: Option<String>,
    sim_grid_placement: Option<crate::simulator::SimGridPlacementMode>,
    #[serde(default)]
    initial_equity_usd: Option<f64>,
    #[serde(default)]
    reset_pnl_stats: Option<bool>,
    #[serde(default)]
    crash_shield_enabled: Option<bool>,
    #[serde(default)]
    squeeze_shield_enabled: Option<bool>,
    #[serde(default)]
    crash_btc_15m_pct: Option<f64>,
    #[serde(default)]
    crash_coin_15m_pct: Option<f64>,
    #[serde(default)]
    crash_coin_1h_pct: Option<f64>,
    #[serde(default)]
    ws_enabled: Option<bool>,
    #[serde(default)]
    auto_regime_enabled: Option<bool>,
    #[serde(default)]
    auto_regime_allow_mn: Option<bool>,
    #[serde(default)]
    auto_regime_auto_grid_width: Option<bool>,
    #[serde(default)]
    auto_regime_trend_directional_grid: Option<bool>,
    #[serde(default)]
    auto_regime_max_daily_switches: Option<u32>,
    #[serde(default)]
    volatile_action: Option<String>,
    #[serde(default)]
    range_return_action: Option<String>,
    #[serde(default)]
    portfolio_primary_strategy: Option<String>,
    #[serde(default)]
    portfolio_secondary_strategy: Option<String>,
    #[serde(default)]
    portfolio_primary_alloc_pct: Option<u32>,
    #[serde(default)]
    max_daily_orders: Option<u32>,
    #[serde(default)]
    reset_daily_orders: Option<bool>,
    #[serde(default)]
    auto_resume_live: Option<bool>,
    #[serde(default)]
    mn_vol_brake_enabled: Option<bool>,
    #[serde(default)]
    stop_loss_pct: Option<f64>,
    #[serde(default)]
    strategy_params: Option<HlStrategyParams>,
    #[serde(default)]
    auto_best_config: Option<AutoBestConfig>,
    #[serde(default)]
    ai_committee_auto_execute: Option<bool>,
    ai_committee_settings: Option<AiCommitteeSettings>,
    #[serde(default)]
    reset_ai_committee_settings: bool,
    grid_placement_mode: Option<crate::live::GridPlacementMode>,
    ai_enabled: Option<bool>,
    ai_debate_enabled: Option<bool>,
    grid_ai_settings: Option<GridAiSettings>,
}

#[derive(Clone)]
struct HlDashboardState {
    rx: watch::Receiver<Arc<HlDashboardSnapshot>>,
    dash_tx: watch::Sender<Arc<HlDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    mode_tx: mpsc::UnboundedSender<HlModeCommand>,
    operations: ControlOperations,
    http: reqwest::Client,
    gemini_api_key: Option<String>,
    pause_marker: PathBuf,
    started_at: Instant,
}

pub fn pause_marker_path() -> PathBuf {
    PathBuf::from("data/hl/hyperliquid_paused.flag")
}

pub fn load_initial_monitoring_enabled(marker: &Path) -> bool {
    !marker.exists()
}

fn persist_monitoring_enabled(marker: &Path, enabled: bool) -> std::io::Result<()> {
    if enabled {
        return match fs::remove_file(marker) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    if let Some(parent) = marker.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(marker, "paused\n")
}

pub async fn spawn_hl_dashboard_server(
    config: &HlBotConfig,
    http: reqwest::Client,
    dash_tx: watch::Sender<Arc<HlDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    mode_tx: mpsc::UnboundedSender<HlModeCommand>,
    pause_marker: PathBuf,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let bind_addr = &config.dashboard_bind;
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("Failed to bind Hyperliquid bot dashboard on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        "Hyperliquid Perp Bot status API listening"
    );

    let state = HlDashboardState {
        rx: dash_tx.subscribe(),
        dash_tx,
        power_tx,
        mode_tx,
        operations: ControlOperations::default(),
        http,
        gemini_api_key: config.gemini_api_key.clone(),
        pause_marker,
        started_at,
    };

    let app = Router::new()
        .route("/api/status", get(status_handler))
        .route("/api/ai/models", get(gemini_models_handler))
        .route("/api/power", post(power_handler))
        .route("/api/mode", post(mode_handler))
        .route("/api/operations/{id}", get(operation_handler).post(submit_operation_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Hyperliquid dashboard server stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn status_handler(State(state): State<HlDashboardState>) -> impl IntoResponse {
    let snap = state.rx.borrow().clone();
    Json((*snap).clone())
}

async fn gemini_models_handler(State(state): State<HlDashboardState>) -> ControlResponse {
    let Some(api_key) = state.gemini_api_key.as_deref() else {
        return control_error(StatusCode::SERVICE_UNAVAILABLE, "Gemini API が未設定です。");
    };
    match fetch_gemini_models(GeminiEndpoint {
        client: &state.http,
        base_url: GEMINI_API_BASE_URL,
        api_key,
    })
    .await
    {
        Ok(models) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "models": models }))),
        Err(message) => control_error(StatusCode::BAD_GATEWAY, message),
    }
}

async fn healthz_handler() -> &'static str {
    "ok"
}

async fn power_handler(
    State(state): State<HlDashboardState>,
    Json(req): Json<PowerRequest>,
) -> impl IntoResponse {
    if let Err(err) = persist_monitoring_enabled(&state.pause_marker, req.enabled) {
        return control_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("監視状態の保存に失敗しました: {err}"),
        );
    }
    state.power_tx.send_replace(req.enabled);

    let mut snap = (*state.dash_tx.borrow()).as_ref().clone();
    snap.uptime_secs = state.started_at.elapsed().as_secs();
    if req.enabled {
        if snap.status == "PAUSED" {
            snap.status = "INITIALIZING".to_string();
            snap.status_detail = "監視 ON: Hyperliquid マーケットへ再接続中...".to_string();
        }
    } else {
        snap.status = "PAUSED".to_string();
        snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let status_out = snap.status.clone();
    state.dash_tx.send_replace(Arc::new(snap));

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "enabled": req.enabled,
            "status": status_out,
        })),
    )
}

async fn mode_handler(
    State(state): State<HlDashboardState>,
    Json(req): Json<HlModeRequest>,
) -> ControlResponse {
    handle_mode(&state, req, None).await
}

async fn submit_operation_handler(
    State(state): State<HlDashboardState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<HlModeRequest>,
) -> ControlResponse {
    handle_mode(&state, req, Some(id)).await
}

async fn operation_handler(
    State(state): State<HlDashboardState>,
    AxumPath(id): AxumPath<String>,
) -> ControlResponse {
    state.operations.get(&id)
}

async fn handle_mode(
    state: &HlDashboardState,
    req: HlModeRequest,
    operation_id: Option<String>,
) -> ControlResponse {
    let action = if let Some(act) = req.action.as_deref() {
        match act.trim().to_ascii_lowercase().as_str() {
            "verify" => HlControlAction::Verify,
            "close_all" => HlControlAction::CloseAll,
            "take_profit" => HlControlAction::TakeProfit,
            "reset_breaker" => HlControlAction::ResetBreaker,
            "update_strategy_params" => HlControlAction::UpdateStrategyParams {
                params: req.strategy_params.unwrap_or_default(),
                preset_id: req.preset_id,
                mn_vol_brake_enabled: req.mn_vol_brake_enabled,
            },
            "update_auto_best" => {
                HlControlAction::UpdateAutoBest(req.auto_best_config.unwrap_or_default())
            }
            "apply_auto_best_now" => HlControlAction::ApplyAutoBestNow,
            "update_sim" => {
                let Some(cap) = req.sim_capital_usd else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "sim_capital_usd (シミュレーション元本) を指定してください",
                        })),
                    );
                };
                HlControlAction::UpdateSim {
                    capital_usd: cap,
                    symbol: req.sim_symbol,
                    mm_leverage: req.sim_mm_leverage,
                    mn_leverage: req.sim_mn_leverage,
                }
            }
            "sim_add_lane" => HlControlAction::SimAddLane {
                strategy: req.sim_strategy.unwrap_or_else(|| "grid_std".to_string()),
                symbol: req.sim_symbol.unwrap_or_else(|| "BTC".to_string()),
                capital_usd: req.sim_capital_usd.unwrap_or(100.0),
                leverage: req.sim_leverage.unwrap_or(2),
                shields_enabled: req.sim_shields_enabled.unwrap_or(true),
                custom_name: req.sim_label,
                grid_placement: req.sim_grid_placement,
            },
            "sim_update_lane" => {
                let Some(lane_id) = req.sim_lane_id else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "sim_lane_id を指定してください",
                        })),
                    );
                };
                HlControlAction::SimUpdateLane {
                    lane_id,
                    strategy: req.sim_strategy,
                    symbol: req.sim_symbol,
                    capital_usd: req.sim_capital_usd,
                    leverage: req.sim_leverage,
                    shields_enabled: req.sim_shields_enabled,
                    custom_name: req.sim_label,
                    grid_placement: req.sim_grid_placement,
                }
            }
            "sim_reset_lane" => {
                let Some(lane_id) = req.sim_lane_id else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "sim_lane_id を指定してください",
                        })),
                    );
                };
                HlControlAction::SimResetLane { lane_id }
            }
            "sim_remove_lane" => {
                let Some(lane_id) = req.sim_lane_id else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "sim_lane_id を指定してください",
                        })),
                    );
                };
                HlControlAction::SimRemoveLane { lane_id }
            }
            "sim_populate_all" => HlControlAction::SimPopulateAll {
                capital_usd: req.sim_capital_usd.unwrap_or(200.0),
                leverage: req.sim_leverage.unwrap_or(2),
            },
            "set_initial_equity" => HlControlAction::SetInitialEquity {
                initial_equity_usd: req.initial_equity_usd,
                reset_pnl_stats: req.reset_pnl_stats.unwrap_or(false),
            },
            "update_automation" => HlControlAction::UpdateAutomation {
                crash_shield_enabled: req.crash_shield_enabled,
                squeeze_shield_enabled: req.squeeze_shield_enabled,
                crash_btc_15m_pct: req.crash_btc_15m_pct,
                crash_coin_15m_pct: req.crash_coin_15m_pct,
                crash_coin_1h_pct: req.crash_coin_1h_pct,
                ws_enabled: req.ws_enabled,
                auto_regime_enabled: req.auto_regime_enabled,
                auto_regime_allow_mn: req.auto_regime_allow_mn,
                auto_regime_auto_grid_width: req.auto_regime_auto_grid_width,
                auto_regime_trend_directional_grid: req.auto_regime_trend_directional_grid,
                auto_regime_max_daily_switches: req.auto_regime_max_daily_switches,
                volatile_action: req.volatile_action,
                range_return_action: req.range_return_action,
                portfolio_primary_strategy: req.portfolio_primary_strategy,
                portfolio_secondary_strategy: req.portfolio_secondary_strategy,
                portfolio_primary_alloc_pct: req.portfolio_primary_alloc_pct,
                max_daily_orders: req.max_daily_orders,
                reset_daily_orders: req.reset_daily_orders,
                auto_resume_live: req.auto_resume_live,
                mn_vol_brake_enabled: req.mn_vol_brake_enabled,
                stop_loss_pct: req.stop_loss_pct,
            },
            "update_ai_committee" => HlControlAction::UpdateAiCommittee {
                auto_execute: req.ai_committee_auto_execute,
                settings: req.ai_committee_settings,
                reset_settings: req.reset_ai_committee_settings,
            },
            "ai_committee_run_now" => HlControlAction::RunAiCommitteeNow,
            "set_ai_enabled" => {
                let Some(enabled) = req.ai_enabled else {
                    return control_error(StatusCode::BAD_REQUEST, "AI機能のON/OFFを指定してください。");
                };
                HlControlAction::AiPreference(HlAiPreference::MasterEnabled(enabled))
            }
            "set_ai_debate_enabled" => {
                let Some(enabled) = req.ai_debate_enabled else {
                    return control_error(StatusCode::BAD_REQUEST, "AI議論のON/OFFを指定してください。");
                };
                HlControlAction::AiPreference(HlAiPreference::DebateEnabled(enabled))
            }
            "update_grid_ai_settings" => {
                let Some(settings) = req.grid_ai_settings else {
                    return control_error(StatusCode::BAD_REQUEST, "配置AIのモデルと思考深度を指定してください。");
                };
                HlControlAction::AiPreference(HlAiPreference::PlacementSettings(settings))
            }
            "update_grid_placement" => {
                let Some(mode) = req.grid_placement_mode else {
                    return control_error(StatusCode::BAD_REQUEST, "グリッド配置方式を指定してください。");
                };
                HlControlAction::UpdateGridPlacement(mode)
            }
            "sim_apply_to_live" => {
                let Some(lane_id) = req.sim_lane_id else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "sim_lane_id を指定してください",
                        })),
                    );
                };
                HlControlAction::SimApplyToLive {
                    lane_id,
                    budget_usd: req.budget_usd,
                    ai_committee_auto_execute: req.ai_committee_auto_execute,
                    expected_live_target: req.expected_live_target,
                    expected_current_mode: req.expected_current_mode,
                }
            }
            "switch_and_start_live" => {
                let Some(strategy_mode) = req.strategy_mode else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "strategy_mode を指定してください",
                        })),
                    );
                };
                HlControlAction::SwitchAndStartLive {
                    strategy_mode,
                    preset_id: req.preset_id,
                    symbol: req.symbol,
                    leverage: req.leverage,
                    budget_usd: req.budget_usd,
                    ai_committee_auto_execute: req.ai_committee_auto_execute,
                }
            }
            other => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("未知の Hyperliquid 操作: {other}"),
                    })),
                );
            }
        }
    } else if let Some(mode_str) = req.mode.as_deref() {
        match HlExecutionMode::from_env_str(mode_str) {
            Ok(m) => HlControlAction::SetMode(m),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": err.to_string(),
                    })),
                );
            }
        }
    } else if req.strategy_mode.is_some()
        || req.symbol.is_some()
        || req.leverage.is_some()
        || req.budget_usd.is_some()
        || req.preset_id.is_some()
    {
        HlControlAction::SelectConfig {
            strategy_mode: req.strategy_mode,
            symbol: req.symbol,
            leverage: req.leverage,
            budget_usd: req.budget_usd,
            preset_id: req.preset_id,
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "mode / action / 設定のいずれかを指定してください",
            })),
        );
    };

    state
        .operations
        .run(
            operation_id,
            |reply_tx| state.mode_tx.send(HlModeCommand { action, reply_tx }).is_ok(),
            (Duration::from_secs(45), "Hyperliquid 応答がタイムアウトしました"),
            "Hyperliquid Bot 制御チャネルが停止しています",
            |live| live.last_status_message,
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::HlModeRequest;

    #[test]
    fn legacy_api_mode_requests_deserialize_without_new_optional_fields() {
        let legacy_auto: HlModeRequest = serde_json::from_str(
            r#"{
                "action": "update_automation",
                "auto_regime_enabled": true,
                "auto_regime_allow_mn": false,
                "volatile_action": "pause_only",
                "range_return_action": "grid_std"
            }"#,
        )
        .unwrap();
        assert_eq!(legacy_auto.action.as_deref(), Some("update_automation"));
        assert!(legacy_auto.auto_regime_auto_grid_width.is_none());
        assert!(legacy_auto.auto_regime_trend_directional_grid.is_none());
        assert!(legacy_auto.auto_regime_max_daily_switches.is_none());

        let legacy_best: HlModeRequest = serde_json::from_str(
            r#"{
                "action": "update_auto_best",
                "auto_best_config": {
                    "enabled": true,
                    "min_elapsed_hours": 48,
                    "min_fills": 10
                }
            }"#,
        )
        .unwrap();
        let ab = legacy_best.auto_best_config.unwrap();
        assert!(ab.enabled);
        assert!(ab.is_strategy_allowed("auto_predict"));

        let legacy_params: HlModeRequest = serde_json::from_str(
            r#"{
                "action": "update_strategy_params",
                "strategy_params": {
                    "auto_predict_min_er": 0.42
                }
            }"#,
        )
        .unwrap();
        let sp = legacy_params.strategy_params.unwrap();
        assert!(sp.auto_predict_allow_directional_grid);

        let ai_toggle: HlModeRequest = serde_json::from_str(
            r#"{"action":"update_ai_committee","ai_committee_auto_execute":true}"#,
        )
        .unwrap();
        assert_eq!(ai_toggle.action.as_deref(), Some("update_ai_committee"));
        assert_eq!(ai_toggle.ai_committee_auto_execute, Some(true));

        let ai_run: HlModeRequest =
            serde_json::from_str(r#"{"action":"ai_committee_run_now"}"#).unwrap();
        assert_eq!(ai_run.action.as_deref(), Some("ai_committee_run_now"));

        let sim_live: HlModeRequest = serde_json::from_str(
            r#"{"action":"sim_apply_to_live","sim_lane_id":"lane_10","budget_usd":75,"ai_committee_auto_execute":true}"#,
        )
        .unwrap();
        assert_eq!(sim_live.action.as_deref(), Some("sim_apply_to_live"));
        assert_eq!(sim_live.sim_lane_id.as_deref(), Some("lane_10"));
        assert_eq!(sim_live.budget_usd, Some(75.0));

        let switch_live: HlModeRequest = serde_json::from_str(
            r#"{"action":"switch_and_start_live","strategy_mode":"ai_committee","leverage":2,"budget_usd":50,"ai_committee_auto_execute":true}"#,
        )
        .unwrap();
        assert_eq!(switch_live.action.as_deref(), Some("switch_and_start_live"));
        assert_eq!(switch_live.strategy_mode.as_deref(), Some("ai_committee"));
        assert_eq!(switch_live.leverage, Some(2));
    }
}
