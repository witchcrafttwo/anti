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
    config::ExecutionMode,
    executor::ExecutionTelemetry,
    scanner::MorphoDashboardSnapshot,
};

pub const PAUSED_STATUS_DETAIL: &str =
    "帯域節約のため監視 OFF 中（RPC/WSS/GraphQL 通信停止・管理画面から即再開可能）";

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

pub fn pause_marker_path(bot_kind: &str, chain_name: &str) -> PathBuf {
    PathBuf::from(format!("data/power/{bot_kind}_{chain_name}.paused"))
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

#[derive(Debug)]
pub enum ExecutionControlAction {
    SetMode(ExecutionMode),
    ResetCircuitBreaker,
    ResetStats,
    TestDiscord,
}

#[derive(Debug)]
pub struct ExecutionControlCommand {
    pub action: ExecutionControlAction,
    pub reply_tx: oneshot::Sender<Result<ExecutionTelemetry, String>>,
}

#[derive(Debug, Deserialize)]
struct ModeControlRequest {
    mode: Option<String>,
    #[serde(default)]
    reset_breaker: bool,
    #[serde(default)]
    reset_stats: bool,
    #[serde(default)]
    test_discord: bool,
}

#[derive(Debug, Serialize)]
struct ModeControlResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<ExecutionTelemetry>,
}

const MORPHO_FALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>Morpho Blue 清算監視 Bot (Status API)</title>
  <style>
    body { margin: 24px; background: #0b101b; color: #e6edf7; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }
    .card { max-width: 820px; background: #131b2e; border: 1px solid #253352; border-radius: 12px; padding: 20px; }
    a { color: #7dd3fc; }
    pre { background: #0a0f1c; border: 1px solid #253352; border-radius: 8px; padding: 14px; overflow-x: auto; font-size: 12px; }
  </style>
</head>
<body>
  <div class="card">
    <h2>Morpho Blue 清算監視＆フラッシュ執行 Bot</h2>
    <p>普段は統合管理画面 <strong><a href="http://localhost:18080">http://localhost:18080</a></strong> の「Morpho Blue 清算」タブから全チェーンまとめて閲覧・切替できます。</p>
    <p>JSON API: <a href="/api/status">/api/status</a> / Health: <a href="/healthz">/healthz</a></p>
    <pre id="out">読み込み中...</pre>
  </div>
  <script>
    async function load() {
      try {
        const res = await fetch("/api/status", { cache: "no-store" });
        const d = await res.json();
        document.getElementById("out").textContent = JSON.stringify({
          chain: d.chain,
          chain_id: d.chain_id,
          status: d.status,
          latest_block_number: d.latest_block_number,
          tracked_positions: d.tracked_positions,
          hot_count: d.hot_count,
          liquidatable_now: d.liquidatable_now,
          lowest_hf: d.lowest_hf,
          chain_24h_liquidations: d.chain_24h_liquidations,
          execution: d.execution,
          stats: d.stats
        }, null, 2);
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

#[derive(Clone)]
struct MorphoDashboardAppState {
    rx: watch::Receiver<Arc<MorphoDashboardSnapshot>>,
    dash_tx: watch::Sender<Arc<MorphoDashboardSnapshot>>,
    ctrl_tx: mpsc::UnboundedSender<ExecutionControlCommand>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
}

/// Starts the Axum dashboard / status, power, and mode-control API server for Morpho Blue.
pub async fn spawn_morpho_dashboard_server(
    bind_addr: String,
    dash_tx: watch::Sender<Arc<MorphoDashboardSnapshot>>,
    ctrl_tx: mpsc::UnboundedSender<ExecutionControlCommand>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind Morpho dashboard listener on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "Morpho Blue dashboard API listening"
    );

    let rx = dash_tx.subscribe();
    let app_state = MorphoDashboardAppState {
        rx,
        dash_tx,
        ctrl_tx,
        power_tx,
        pause_marker_path,
        started_at,
    };
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/api/mode", post(mode_handler))
        .route("/api/power", post(power_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Morpho dashboard server stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn index_handler() -> Html<&'static str> {
    Html(MORPHO_FALLBACK_HTML)
}

async fn status_handler(State(state): State<MorphoDashboardAppState>) -> impl IntoResponse {
    let snapshot = state.rx.borrow().clone();
    Json(snapshot)
}

async fn mode_handler(
    State(state): State<MorphoDashboardAppState>,
    Json(req): Json<ModeControlRequest>,
) -> impl IntoResponse {
    let action = if req.test_discord {
        ExecutionControlAction::TestDiscord
    } else if req.reset_stats {
        ExecutionControlAction::ResetStats
    } else if req.reset_breaker {
        ExecutionControlAction::ResetCircuitBreaker
    } else if let Some(ref mode_str) = req.mode {
        match ExecutionMode::from_env_str(mode_str) {
            Ok(mode) => ExecutionControlAction::SetMode(mode),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ModeControlResponse {
                        ok: false,
                        error: Some(err.to_string()),
                        execution: None,
                    }),
                );
            }
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ModeControlResponse {
                ok: false,
                error: Some("mode または reset_breaker を指定してください".to_string()),
                execution: None,
            }),
        );
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if state
        .ctrl_tx
        .send(ExecutionControlCommand { action, reply_tx })
        .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ModeControlResponse {
                ok: false,
                error: Some("Bot が再接続中のため少し待ってから再試行してください".to_string()),
                execution: None,
            }),
        );
    }

    match tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx).await {
        Ok(Ok(Ok(telemetry))) => (
            StatusCode::OK,
            Json(ModeControlResponse {
                ok: true,
                error: None,
                execution: Some(telemetry),
            }),
        ),
        Ok(Ok(Err(msg))) => (
            StatusCode::BAD_REQUEST,
            Json(ModeControlResponse {
                ok: false,
                error: Some(msg),
                execution: None,
            }),
        ),
        _ => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(ModeControlResponse {
                ok: false,
                error: Some("モード切替応答がタイムアウトしました".to_string()),
                execution: None,
            }),
        ),
    }
}

async fn power_handler(
    State(state): State<MorphoDashboardAppState>,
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
        snap.status_detail = "監視を再開しています（Morpho GraphQL・RPC 再接続中）...".to_string();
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

async fn healthz_handler() -> &'static str {
    "ok"
}
