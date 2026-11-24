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
use tokio::sync::watch;
use tracing::{error, info};

use crate::scanner::ArbDashboardSnapshot;

const ARB_DASHBOARD_HTML: &str = include_str!("dashboard.html");
pub const PAUSED_STATUS_DETAIL: &str =
    "帯域節約のため監視 OFF 中（RPC/WSS 通信停止・管理画面から即再開可能）";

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

#[derive(Clone)]
struct ArbDashboardAppState {
    rx: watch::Receiver<Arc<ArbDashboardSnapshot>>,
    dash_tx: watch::Sender<Arc<ArbDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
}

/// Starts the lightweight Axum dashboard & power-control server for DEX arbitrage monitoring.
pub async fn spawn_arb_dashboard_server(
    bind_addr: String,
    dash_tx: watch::Sender<Arc<ArbDashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind DEX arb dashboard listener on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "DEX arbitrage dashboard listening (control enabled)"
    );

    let rx = dash_tx.subscribe();
    let app_state = ArbDashboardAppState {
        rx,
        dash_tx,
        power_tx,
        pause_marker_path,
        started_at,
    };
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/api/power", post(power_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "DEX arbitrage dashboard server stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn index_handler() -> Html<&'static str> {
    Html(ARB_DASHBOARD_HTML)
}

async fn status_handler(State(state): State<ArbDashboardAppState>) -> impl IntoResponse {
    let snapshot = state.rx.borrow().clone();
    Json(snapshot)
}

async fn power_handler(
    State(state): State<ArbDashboardAppState>,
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
        snap.status_detail = "監視を再開しています（DEX プール・RPC 再接続中）...".to_string();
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
