use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::{
    config::DashboardPeer,
    discord::{DiscordConfigUpdateRequest, DiscordNotifier},
};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

#[derive(Debug, Deserialize)]
struct PowerRequest {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct BulkPowerRequest {
    enabled: bool,
    #[serde(default)]
    targets: Option<Vec<String>>,
}

#[derive(Clone)]
struct DashboardAppState {
    started_at: Instant,
    lp_peers: Vec<DashboardPeer>,
    trade_peers: Vec<DashboardPeer>,
    hl_peers: Vec<DashboardPeer>,
    http_client: reqwest::Client,
    discord: DiscordNotifier,
}

#[derive(Debug, Clone, Serialize)]
pub struct BotEntry {
    pub name: String,
    #[serde(flatten)]
    pub snapshot: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverviewSnapshot {
    pub hub_uptime_secs: u64,
    pub lp_bots: Vec<BotEntry>,
    pub inactive_lp_peers: Vec<String>,
    pub trade_bots: Vec<BotEntry>,
    pub inactive_trade_peers: Vec<String>,
    pub hl_bots: Vec<BotEntry>,
    pub inactive_hl_peers: Vec<String>,
}

/// Starts the zero-RPC Axum dashboard hub aggregating Base LP, bitbank Spot Grid, and Hyperliquid Perp bots.
pub async fn spawn_dashboard_server(
    bind_addr: String,
    lp_peers: Vec<DashboardPeer>,
    trade_peers: Vec<DashboardPeer>,
    hl_peers: Vec<DashboardPeer>,
    discord: DiscordNotifier,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind web dashboard listener on {bind_addr}"))?;

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_millis(1_200))
        .build()
        .context("Failed to initialize dashboard HTTP aggregator client")?;

    let lp_names: Vec<&str> = lp_peers.iter().map(|p| p.name.as_str()).collect();
    let trade_names: Vec<&str> = trade_peers.iter().map(|p| p.name.as_str()).collect();
    let hl_names: Vec<&str> = hl_peers.iter().map(|p| p.name.as_str()).collect();
    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        lp_peers = ?lp_names,
        trade_peers = ?trade_names,
        hl_peers = ?hl_names,
        "Unified Dashboard Hub listening"
    );

    let app_state = DashboardAppState {
        started_at,
        lp_peers,
        trade_peers,
        hl_peers,
        http_client,
        discord,
    };

    // Background 10-second watcher for fast Discord crash/risk alerts & periodic reports
    let monitor_state = app_state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let snap = collect_overview_value(&monitor_state).await;
            monitor_state.discord.evaluate_overview_tick(&snap).await;
        }
    });

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/overview", get(overview_handler))
        .route("/api/discord/status", get(discord_status_handler))
        .route("/api/discord/config", post(discord_config_handler))
        .route("/api/discord/test", post(discord_test_handler))
        .route("/api/discord/report", post(discord_report_handler))
        .route("/api/bot/{kind}/{target}/power", post(bot_power_proxy_handler))
        .route("/api/bot/{kind}/power-all", post(bot_power_all_proxy_handler))
        .route("/api/lp/{peer}/reset", post(lp_reset_proxy_handler))
        .route("/api/lp/{peer}/mode", post(lp_mode_proxy_handler))
        .route("/api/trade/{peer}/reset", post(trade_reset_proxy_handler))
        .route("/api/trade/{peer}/mode", post(trade_mode_proxy_handler))
        .route("/api/hl/{peer}/mode", post(hl_mode_proxy_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Web dashboard hub stopped unexpectedly");
        }
    });

    Ok(handle)
}

async fn index_handler() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

async fn healthz_handler() -> &'static str {
    "ok"
}

async fn fetch_json_peers(
    peers: &[DashboardPeer],
    client: &reqwest::Client,
) -> Vec<(String, Option<serde_json::Value>)> {
    let futs = peers.iter().map(|peer| {
        let client = client.clone();
        let name = peer.name.clone();
        let url = format!("{}/api/status", peer.url);
        async move {
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                    Ok(snap) => (name, Some(snap)),
                    Err(_) => (name, None),
                },
                _ => (name, None),
            }
        }
    });
    join_all(futs).await
}

async fn collect_overview_snapshot(state: &DashboardAppState) -> OverviewSnapshot {
    let (lp_results, trade_results, hl_results) = tokio::join!(
        fetch_json_peers(&state.lp_peers, &state.http_client),
        fetch_json_peers(&state.trade_peers, &state.http_client),
        fetch_json_peers(&state.hl_peers, &state.http_client)
    );
    build_overview_snapshot(
        state.started_at.elapsed().as_secs(),
        lp_results,
        trade_results,
        hl_results,
    )
}

async fn collect_overview_value(state: &DashboardAppState) -> serde_json::Value {
    serde_json::to_value(collect_overview_snapshot(state).await).unwrap_or(serde_json::Value::Null)
}

async fn overview_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    Json(collect_overview_snapshot(&state).await)
}

async fn discord_status_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    let status = state.discord.status().await;
    Json(serde_json::json!({ "ok": true, "discord": status }))
}

async fn discord_config_handler(
    State(state): State<DashboardAppState>,
    Json(req): Json<DiscordConfigUpdateRequest>,
) -> impl IntoResponse {
    match state.discord.update_config(req).await {
        Ok(status) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "discord": status })),
        ),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn discord_test_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    match state.discord.send_test().await {
        Ok(status) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "discord": status })),
        ),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn discord_report_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    let snap = collect_overview_value(&state).await;
    match state.discord.send_manual_report(&snap).await {
        Ok(status) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "discord": status })),
        ),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn post_peer_power(
    client: &reqwest::Client,
    peer_url: &str,
    enabled: bool,
) -> (StatusCode, serde_json::Value) {
    let url = format!("{peer_url}/api/power");
    match client
        .post(&url)
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({ "enabled": enabled }))
        .send()
        .await
    {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            match resp.json::<serde_json::Value>().await {
                Ok(val) => (status, val),
                Err(err) => (
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "ok": false,
                        "error": format!("ピア応答の解析に失敗しました: {err}"),
                    }),
                ),
            }
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "ok": false,
                "error": format!("ピアへ接続できません (停止中の可能性): {err}"),
            }),
        ),
    }
}

async fn bot_power_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath((kind, target)): AxumPath<(String, String)>,
    Json(req): Json<PowerRequest>,
) -> impl IntoResponse {
    let kind_lc = kind.trim().to_ascii_lowercase();
    let peer_list = match kind_lc.as_str() {
        "lp" => &state.lp_peers,
        "trade" => &state.trade_peers,
        "hl" => &state.hl_peers,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("未知の Bot 種別: {kind}"),
                })),
            );
        }
    };

    let Some(peer) = peer_list
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(target.trim()))
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("未知のターゲット ({kind}/{target})"),
            })),
        );
    };

    let (status, body) = post_peer_power(&state.http_client, &peer.url, req.enabled).await;
    (status, Json(body))
}

fn target_in_filter(candidate: &str, targets: &Option<Vec<String>>) -> bool {
    match targets {
        None => true,
        Some(list) => list.iter().any(|t| t.eq_ignore_ascii_case(candidate)),
    }
}

async fn bot_power_all_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(kind): AxumPath<String>,
    Json(req): Json<BulkPowerRequest>,
) -> impl IntoResponse {
    let kind_lc = kind.trim().to_ascii_lowercase();
    if !matches!(kind_lc.as_str(), "lp" | "trade" | "hl" | "all") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("未知の Bot 種別: {kind}"),
            })),
        );
    }

    let mut remote_targets: Vec<(String, String)> = Vec::new();

    if kind_lc == "lp" || kind_lc == "all" {
        for p in &state.lp_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }
    if kind_lc == "trade" || kind_lc == "all" {
        for p in &state.trade_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }
    if kind_lc == "hl" || kind_lc == "all" {
        for p in &state.hl_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }

    let enabled = req.enabled;
    let client = state.http_client.clone();
    let remote_futs = remote_targets.into_iter().map(|(name, url)| {
        let c = client.clone();
        async move {
            let (status, val) = post_peer_power(&c, &url, enabled).await;
            serde_json::json!({
                "peer": name,
                "ok": status.is_success() && val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                "status": val.get("status").cloned().unwrap_or(serde_json::Value::Null),
                "error": val.get("error").cloned().unwrap_or(serde_json::Value::Null),
            })
        }
    });

    let results = join_all(remote_futs).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "results": results,
        })),
    )
}

async fn proxy_bot_post(
    peers: &[DashboardPeer],
    peer_name: &str,
    client: &reqwest::Client,
    kind_label: &str,
    endpoint_path: &str,
    timeout: Duration,
    body: Option<&serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(peer) = peers
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(peer_name.trim()))
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("未知の {kind_label} Bot: {peer_name}"),
            })),
        );
    };

    let url = format!("{}{}", peer.url, endpoint_path);
    let mut req_builder = client.post(&url).timeout(timeout);
    if let Some(payload) = body {
        req_builder = req_builder.json(payload);
    }

    match req_builder.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            match resp.json::<serde_json::Value>().await {
                Ok(val) => (status, Json(val)),
                Err(err) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("{kind_label} Bot 応答の解析に失敗しました: {err}"),
                    })),
                ),
            }
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("{} へ接続できません: {err}", peer.name),
            })),
        ),
    }
}

async fn lp_reset_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
) -> impl IntoResponse {
    proxy_bot_post(
        &state.lp_peers,
        &peer_name,
        &state.http_client,
        "LP",
        "/api/reset",
        Duration::from_secs(6),
        None,
    )
    .await
}

async fn lp_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    proxy_bot_post(
        &state.lp_peers,
        &peer_name,
        &state.http_client,
        "LP",
        "/api/mode",
        Duration::from_secs(30),
        Some(&body),
    )
    .await
}

async fn trade_reset_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
) -> impl IntoResponse {
    proxy_bot_post(
        &state.trade_peers,
        &peer_name,
        &state.http_client,
        "現物トレード",
        "/api/reset",
        Duration::from_secs(6),
        None,
    )
    .await
}

async fn trade_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    proxy_bot_post(
        &state.trade_peers,
        &peer_name,
        &state.http_client,
        "現物トレード",
        "/api/mode",
        Duration::from_secs(30),
        Some(&body),
    )
    .await
}

async fn hl_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    proxy_bot_post(
        &state.hl_peers,
        &peer_name,
        &state.http_client,
        "Hyperliquid 先物",
        "/api/mode",
        Duration::from_secs(30),
        Some(&body),
    )
    .await
}

pub fn build_overview_snapshot(
    hub_uptime_secs: u64,
    lp_results: Vec<(String, Option<serde_json::Value>)>,
    trade_results: Vec<(String, Option<serde_json::Value>)>,
    hl_results: Vec<(String, Option<serde_json::Value>)>,
) -> OverviewSnapshot {
    let split_peers = |results: Vec<(String, Option<serde_json::Value>)>| {
        let mut active = Vec::new();
        let mut inactive = Vec::new();
        for (name, maybe_snap) in results {
            match maybe_snap {
                Some(snapshot) => active.push(BotEntry { name, snapshot }),
                None => inactive.push(name),
            }
        }
        (active, inactive)
    };

    let (lp_bots, inactive_lp_peers) = split_peers(lp_results);
    let (trade_bots, inactive_trade_peers) = split_peers(trade_results);
    let (hl_bots, inactive_hl_peers) = split_peers(hl_results);

    OverviewSnapshot {
        hub_uptime_secs,
        lp_bots,
        inactive_lp_peers,
        trade_bots,
        inactive_trade_peers,
        hl_bots,
        inactive_hl_peers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_hub_overview_snapshot_for_lp_trade_and_hl() {
        let lp_sample = serde_json::json!({
            "chain": "base",
            "chain_id": 8453,
            "status": "HEALTHY"
        });
        let hl_sample = serde_json::json!({
            "exchange": "hyperliquid",
            "status": "HEALTHY"
        });

        let overview = build_overview_snapshot(
            125,
            vec![("lp-base".to_string(), Some(lp_sample))],
            vec![("trade-bitbank".to_string(), None)],
            vec![("hl-mainnet".to_string(), Some(hl_sample))],
        );

        assert_eq!(overview.hub_uptime_secs, 125);
        assert_eq!(overview.lp_bots.len(), 1);
        assert_eq!(overview.lp_bots[0].name, "lp-base");
        assert!(overview.inactive_lp_peers.is_empty());
        assert!(overview.trade_bots.is_empty());
        assert_eq!(
            overview.inactive_trade_peers,
            vec!["trade-bitbank".to_string()]
        );
        assert_eq!(overview.hl_bots.len(), 1);
        assert_eq!(overview.hl_bots[0].name, "hl-mainnet");
        assert!(overview.inactive_hl_peers.is_empty());
    }
}
