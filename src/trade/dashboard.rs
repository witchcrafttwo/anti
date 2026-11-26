use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info};

use crate::{
    config::TradeExecutionMode,
    engine::TradeDashboardSnapshot,
    live::{TradeControlAction, TradeLiveTelemetry, TradeModeCommand},
};

pub const PAUSED_STATUS_DETAIL: &str =
    "帯域節約のため監視 OFF 中（取引所 API 通信停止・管理画面から即再開可能）";

#[derive(Debug, Deserialize)]
pub struct PowerRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct PowerResponse {
    pub ok: bool,
    pub enabled: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn pause_marker_path(bot_kind: &str, exchange: &str) -> PathBuf {
    PathBuf::from(format!("data/power/{bot_kind}_{exchange}.paused"))
}

pub fn load_initial_monitoring_enabled(marker_path: &Path) -> bool {
    if marker_path.exists() {
        return false;
    }
    if let Ok(raw) = std::env::var("START_PAUSED") {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
            return false;
        }
    }
    true
}

pub fn persist_monitoring_state(marker_path: &Path, enabled: bool) -> Result<()> {
    if enabled {
        match fs::remove_file(marker_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to remove pause marker {}", marker_path.display())
                });
            }
        }
    } else {
        if let Some(parent) = marker_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(marker_path, b"paused\n").with_context(|| {
            format!("Failed to write pause marker {}", marker_path.display())
        })?;
    }
    Ok(())
}

const TRADE_FALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>現物グリッド / トレンド自動売買 Bot (Status API)</title>
  <style>
    body { margin: 24px; background: #0b101b; color: #e6edf7; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }
    .card { max-width: 820px; background: #131b2e; border: 1px solid #253352; border-radius: 12px; padding: 20px; }
    a { color: #7dd3fc; }
    pre { background: #0a0f1c; border: 1px solid #253352; border-radius: 8px; padding: 14px; overflow-x: auto; font-size: 12px; }
  </style>
</head>
<body>
  <div class="card">
    <h2>現物グリッド / テクニカル自動売買 Bot (Phase 1)</h2>
    <p>統合管理画面 <strong><a href="http://localhost:18080">http://localhost:18080</a></strong> の「現物グリッド / トレンド」タブからリアルタイム成績と30日バックテストを確認できます。</p>
    <p>JSON API: <a href="/api/status">/api/status</a> / Health: <a href="/healthz">/healthz</a></p>
    <pre id="out">読み込み中...</pre>
  </div>
  <script>
    async function load() {
      try {
        const res = await fetch("/api/status", { cache: "no-store" });
        const d = await res.json();
        document.getElementById("out").textContent = JSON.stringify(d, null, 2);
      } catch (e) {
        document.getElementById("out").textContent = String(e);
      }
    }
    load();
    setInterval(load, 5000);
  </script>
</body>
</html>
"#;

#[derive(Debug, Deserialize)]
struct TradeModeRequest {
    mode: Option<String>,
    pair: Option<String>,
    preset_id: Option<String>,
    budget_jpy: Option<f64>,
    action: Option<String>,
}

#[derive(Debug, Serialize)]
struct TradeModeResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<TradeLiveTelemetry>,
}

#[derive(Clone)]
struct TradeDashboardAppState {
    rx: watch::Receiver<Arc<TradeDashboardSnapshot>>,
    dash_tx: watch::Sender<Arc<TradeDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    reset_tx: mpsc::UnboundedSender<oneshot::Sender<Result<(), String>>>,
    mode_tx: mpsc::UnboundedSender<TradeModeCommand>,
    pause_marker_path: PathBuf,
    started_at: Instant,
}

/// Starts the Axum dashboard / status, power, mode, and simulation-reset API server for trade-bot.
pub async fn spawn_trade_dashboard_server(
    bind_addr: String,
    dash_tx: watch::Sender<Arc<TradeDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    reset_tx: mpsc::UnboundedSender<oneshot::Sender<Result<(), String>>>,
    mode_tx: mpsc::UnboundedSender<TradeModeCommand>,
    pause_marker_path: PathBuf,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind Trade dashboard listener on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "Spot grid & trend dashboard API listening"
    );

    let rx = dash_tx.subscribe();
    let app_state = TradeDashboardAppState {
        rx,
        dash_tx,
        power_tx,
        reset_tx,
        mode_tx,
        pause_marker_path,
        started_at,
    };
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/api/power", post(power_handler))
        .route("/api/reset", post(reset_handler))
        .route("/api/mode", post(mode_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Trade dashboard server stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn index_handler() -> Html<&'static str> {
    Html(TRADE_FALLBACK_HTML)
}

async fn status_handler(State(state): State<TradeDashboardAppState>) -> impl IntoResponse {
    let snapshot = state.rx.borrow().clone();
    Json(snapshot)
}

async fn power_handler(
    State(state): State<TradeDashboardAppState>,
    Json(req): Json<PowerRequest>,
) -> impl IntoResponse {
    if let Err(err) = persist_monitoring_state(&state.pause_marker_path, req.enabled) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(PowerResponse {
                ok: false,
                enabled: !req.enabled,
                status: "ERROR".to_string(),
                error: Some(format!("監視状態の保存に失敗しました: {err}")),
            }),
        );
    }

    state.power_tx.send_replace(req.enabled);

    let mut snap = (*state.dash_tx.borrow().clone()).clone();
    snap.uptime_secs = state.started_at.elapsed().as_secs();
    if req.enabled {
        snap.status = "INITIALIZING".to_string();
        snap.status_detail = "監視を再開しています（bitbank 公開API 再接続中）...".to_string();
    } else {
        snap.status = "PAUSED".to_string();
        snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let status = snap.status.clone();
    let _ = state.dash_tx.send(Arc::new(snap));

    (
        StatusCode::OK,
        Json(PowerResponse {
            ok: true,
            enabled: req.enabled,
            status,
            error: None,
        }),
    )
}

async fn reset_handler(State(state): State<TradeDashboardAppState>) -> impl IntoResponse {
    let (reply_tx, reply_rx) = oneshot::channel();
    if state.reset_tx.send(reply_tx).is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "ok": false,
                "error": "Trade Bot が停止中または初期化中です",
            })),
        );
    }

    match tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx).await {
        Ok(Ok(Ok(()))) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true })),
        ),
        Ok(Ok(Err(msg))) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        ),
        _ => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({ "ok": false, "error": "リセット応答がタイムアウトしました" })),
        ),
    }
}

async fn mode_handler(
    State(state): State<TradeDashboardAppState>,
    Json(req): Json<TradeModeRequest>,
) -> impl IntoResponse {
    let action = if let Some(ref act) = req.action {
        match act.trim().to_ascii_lowercase().as_str() {
            "verify" => TradeControlAction::Verify,
            "cancel_all" => TradeControlAction::CancelAll,
            "reset_breaker" => TradeControlAction::ResetBreaker,
            other => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(TradeModeResponse {
                        ok: false,
                        error: Some(format!("未知の現物 Bot アクション: {other}")),
                        live: None,
                    }),
                );
            }
        }
    } else if let Some(ref mode_str) = req.mode {
        match TradeExecutionMode::from_env_str(mode_str) {
            Ok(mode) => TradeControlAction::SetMode(mode),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(TradeModeResponse {
                        ok: false,
                        error: Some(err.to_string()),
                        live: None,
                    }),
                );
            }
        }
    } else if req.pair.is_some() || req.preset_id.is_some() || req.budget_jpy.is_some() {
        TradeControlAction::SelectConfig {
            pair: req.pair,
            preset_id: req.preset_id,
            budget_jpy: req.budget_jpy,
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(TradeModeResponse {
                ok: false,
                error: Some("mode, action, pair, preset_id, budget_jpy のいずれかを指定してください".to_string()),
                live: None,
            }),
        );
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if state
        .mode_tx
        .send(TradeModeCommand { action, reply_tx })
        .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(TradeModeResponse {
                ok: false,
                error: Some("現物 Bot が初期化中のため少し待ってから再試行してください".to_string()),
                live: None,
            }),
        );
    }

    match tokio::time::timeout(std::time::Duration::from_secs(28), reply_rx).await {
        Ok(Ok(Ok(live))) => (
            StatusCode::OK,
            Json(TradeModeResponse {
                ok: true,
                error: None,
                live: Some(live),
            }),
        ),
        Ok(Ok(Err(msg))) => (
            StatusCode::BAD_REQUEST,
            Json(TradeModeResponse {
                ok: false,
                error: Some(msg),
                live: None,
            }),
        ),
        _ => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(TradeModeResponse {
                ok: false,
                error: Some("現物取引モード切替応答がタイムアウトしました".to_string()),
                live: None,
            }),
        ),
    }
}

async fn healthz_handler() -> &'static str {
    "ok"
}
