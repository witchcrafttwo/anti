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

use crate::scanner::MorphoDashboardSnapshot;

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
    <h2>Morpho Blue 清算監視 Bot（Phase 1 Dry-Run）</h2>
    <p>普段は統合管理画面 <strong><a href="http://localhost:18080">http://localhost:18080</a></strong> の「Morpho Blue 清算」タブから全チェーンまとめて閲覧できます。</p>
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
}

/// Starts the lightweight read-only Axum dashboard / status API server for Morpho Blue monitoring.
pub async fn spawn_morpho_dashboard_server(
    bind_addr: String,
    rx: watch::Receiver<Arc<MorphoDashboardSnapshot>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind Morpho dashboard listener on {bind_addr}"))?;

    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        "Morpho Blue dashboard API listening (read-only)"
    );

    let app_state = MorphoDashboardAppState { rx };
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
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

async fn healthz_handler() -> &'static str {
    "ok"
}
