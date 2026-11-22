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

use crate::state::DashboardSnapshot;

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

/// Starts the lightweight read-only Axum dashboard server on a separate Tokio task.
/// Uses a `watch::Receiver<Arc<DashboardSnapshot>>` so HTTP requests never lock `BotState`.
pub async fn spawn_dashboard_server(
    bind_addr: String,
    rx: watch::Receiver<Arc<DashboardSnapshot>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind web dashboard listener on {bind_addr}"))?;

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(rx);

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "Web management dashboard listening (read-only)"
    );

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Web dashboard server stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn index_handler() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn status_handler(State(rx): State<watch::Receiver<Arc<DashboardSnapshot>>>) -> impl IntoResponse {
    let snapshot = rx.borrow().clone();
    Json(snapshot)
}

async fn healthz_handler() -> &'static str {
    "ok"
}
