use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::get,
    Json, Router,
};
use tokio::sync::watch;
use tracing::{error, info};

use crate::scanner::ArbDashboardSnapshot;

const ARB_DASHBOARD_HTML: &str = include_str!("dashboard.html");

#[derive(Clone)]
struct ArbDashboardAppState {
    rx: watch::Receiver<Arc<ArbDashboardSnapshot>>,
}

/// Starts the lightweight read-only Axum dashboard server for DEX arbitrage monitoring.
pub async fn spawn_arb_dashboard_server(
    bind_addr: String,
    rx: watch::Receiver<Arc<ArbDashboardSnapshot>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind DEX arb dashboard listener on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "DEX arbitrage dashboard listening (read-only)"
    );

    let app_state = ArbDashboardAppState { rx };
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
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

async fn healthz_handler() -> &'static str {
    "ok"
}
