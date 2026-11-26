use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use alloy::primitives::Address;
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
use tokio::sync::watch;
use tracing::{error, info};

use crate::{
    config::DashboardPeer,
    state::{DashboardSnapshot, DryRunHistoryEntry},
};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");
pub const PAUSED_STATUS_DETAIL: &str =
    "帯域節約のため監視 OFF 中（RPC/WSS 通信停止・管理画面から即再開可能）";

#[derive(Debug, Deserialize)]
pub struct PowerRequest {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
struct BulkPowerRequest {
    enabled: bool,
    #[serde(default)]
    targets: Option<Vec<String>>,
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
struct DashboardAppState {
    rx: watch::Receiver<Arc<DashboardSnapshot>>,
    dash_tx: watch::Sender<Arc<DashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
    peers: Vec<DashboardPeer>,
    arb_peers: Vec<DashboardPeer>,
    morpho_peers: Vec<DashboardPeer>,
    lp_peers: Vec<DashboardPeer>,
    trade_peers: Vec<DashboardPeer>,
    http_client: reqwest::Client,
}

#[derive(Debug, Clone, Serialize)]
pub struct AggregateSummary {
    pub active_chains: usize,
    pub total_tracked: usize,
    pub hot: usize,
    pub warm: usize,
    pub cold: usize,
    pub unknown: usize,
    pub lowest_hf: Option<f64>,
    pub total_simulations: u64,
    pub liquidatable_count: u64,
    pub profitable_count: u64,
    pub cumulative_net_profit_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrossChainRiskyPosition {
    pub rank: usize,
    pub chain: String,
    pub chain_id: u64,
    pub explorer_url: String,
    pub address: Address,
    pub tier: String,
    pub health_factor: f64,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub last_checked_age_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrossChainSimulationEntry {
    pub chain: String,
    pub explorer_url: String,
    #[serde(flatten)]
    pub entry: DryRunHistoryEntry,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArbBotEntry {
    pub name: String,
    #[serde(flatten)]
    pub snapshot: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverviewSnapshot {
    pub chains: Vec<DashboardSnapshot>,
    pub inactive_peers: Vec<String>,
    pub aggregate: AggregateSummary,
    pub top_risky_positions: Vec<CrossChainRiskyPosition>,
    pub recent_simulations: Vec<CrossChainSimulationEntry>,
    pub arb_bots: Vec<ArbBotEntry>,
    pub inactive_arb_peers: Vec<String>,
    pub morpho_bots: Vec<ArbBotEntry>,
    pub inactive_morpho_peers: Vec<String>,
    pub lp_bots: Vec<ArbBotEntry>,
    pub inactive_lp_peers: Vec<String>,
    pub trade_bots: Vec<ArbBotEntry>,
    pub inactive_trade_peers: Vec<String>,
}

/// Starts the lightweight Axum dashboard server on a separate Tokio task.
/// Uses a `watch::Receiver<Arc<DashboardSnapshot>>` so HTTP requests never lock `BotState`.
pub async fn spawn_dashboard_server(
    bind_addr: String,
    peers: Vec<DashboardPeer>,
    arb_peers: Vec<DashboardPeer>,
    morpho_peers: Vec<DashboardPeer>,
    lp_peers: Vec<DashboardPeer>,
    trade_peers: Vec<DashboardPeer>,
    dash_tx: watch::Sender<Arc<DashboardSnapshot>>,
    power_tx: watch::Sender<bool>,
    pause_marker_path: PathBuf,
    started_at: Instant,
) -> Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind web dashboard listener on {bind_addr}"))?;

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_millis(1_200))
        .build()
        .context("Failed to initialize dashboard HTTP aggregator client")?;

    let peer_names: Vec<&str> = peers.iter().map(|p| p.name.as_str()).collect();
    let arb_peer_names: Vec<&str> = arb_peers.iter().map(|p| p.name.as_str()).collect();
    let morpho_peer_names: Vec<&str> = morpho_peers.iter().map(|p| p.name.as_str()).collect();
    let lp_peer_names: Vec<&str> = lp_peers.iter().map(|p| p.name.as_str()).collect();
    let trade_peer_names: Vec<&str> = trade_peers.iter().map(|p| p.name.as_str()).collect();
    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        peers = ?peer_names,
        arb_peers = ?arb_peer_names,
        morpho_peers = ?morpho_peer_names,
        lp_peers = ?lp_peer_names,
        trade_peers = ?trade_peer_names,
        "Web management dashboard listening (control enabled)"
    );

    let rx = dash_tx.subscribe();
    let app_state = DashboardAppState {
        rx,
        dash_tx,
        power_tx,
        pause_marker_path,
        started_at,
        peers,
        arb_peers,
        morpho_peers,
        lp_peers,
        trade_peers,
        http_client,
    };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/api/overview", get(overview_handler))
        .route("/api/power", post(local_power_handler))
        .route("/api/bot/{kind}/{target}/power", post(bot_power_proxy_handler))
        .route("/api/bot/{kind}/power-all", post(bot_power_all_proxy_handler))
        .route("/api/lp/{peer}/reset", post(lp_reset_proxy_handler))
        .route("/api/lp/{peer}/mode", post(lp_mode_proxy_handler))
        .route("/api/trade/{peer}/reset", post(trade_reset_proxy_handler))
        .route("/api/trade/{peer}/mode", post(trade_mode_proxy_handler))
        .route("/api/morpho/mode-all", post(morpho_mode_all_proxy_handler))
        .route("/api/morpho/{peer}/mode", post(morpho_mode_proxy_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state);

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

async fn status_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    let snapshot = state.rx.borrow().clone();
    Json(snapshot)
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
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<serde_json::Value>().await {
                        Ok(snap) => (name, Some(snap)),
                        Err(_) => (name, None),
                    }
                }
                _ => (name, None),
            }
        }
    });
    join_all(futs).await
}

async fn overview_handler(State(state): State<DashboardAppState>) -> impl IntoResponse {
    let local = (*state.rx.borrow().clone()).clone();

    let aave_futures = state.peers.iter().map(|peer| {
        let client = state.http_client.clone();
        let name = peer.name.clone();
        let url = format!("{}/api/status", peer.url);
        async move {
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<DashboardSnapshot>().await
                {
                    Ok(snap) => (name, Some(snap)),
                    Err(_) => (name, None),
                },
                _ => (name, None),
            }
        }
    });

    let (peer_results, arb_results, morpho_results, lp_results, trade_results) = tokio::join!(
        join_all(aave_futures),
        fetch_json_peers(&state.arb_peers, &state.http_client),
        fetch_json_peers(&state.morpho_peers, &state.http_client),
        fetch_json_peers(&state.lp_peers, &state.http_client),
        fetch_json_peers(&state.trade_peers, &state.http_client)
    );
    Json(build_overview_snapshot(
        local,
        peer_results,
        arb_results,
        morpho_results,
        lp_results,
        trade_results,
    ))
}

async fn healthz_handler() -> &'static str {
    "ok"
}

async fn morpho_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let Some(peer) = state.morpho_peers.iter().find(|p| p.name == peer_name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("未知の Morpho Bot: {peer_name}")
            })),
        );
    };

    let url = format!("{}/api/mode", peer.url);
    match state
        .http_client
        .post(&url)
        .timeout(Duration::from_secs(6))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            match resp.json::<serde_json::Value>().await {
                Ok(json_body) => (status, Json(json_body)),
                Err(err) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("ピア応答の解析に失敗しました: {err}")
                    })),
                ),
            }
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("{} へ接続できません (停止中の可能性): {err}", peer.name)
            })),
        ),
    }
}

async fn morpho_mode_all_proxy_handler(
    State(state): State<DashboardAppState>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let futs = state.morpho_peers.iter().map(|peer| {
        let client = state.http_client.clone();
        let name = peer.name.clone();
        let url = format!("{}/api/mode", peer.url);
        let payload = body.clone();
        async move {
            match client
                .post(&url)
                .timeout(Duration::from_secs(6))
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) => {
                    let ok_http = resp.status().is_success();
                    match resp.json::<serde_json::Value>().await {
                        Ok(val) => serde_json::json!({
                            "peer": name,
                            "ok": ok_http && val.get("ok").and_then(|v| v.as_bool()).unwrap_or(ok_http),
                            "error": val.get("error").cloned().unwrap_or(serde_json::Value::Null),
                            "execution": val.get("execution").cloned().unwrap_or(serde_json::Value::Null),
                        }),
                        Err(err) => serde_json::json!({
                            "peer": name,
                            "ok": false,
                            "error": format!("応答解析失敗: {err}"),
                        }),
                    }
                }
                Err(err) => serde_json::json!({
                    "peer": name,
                    "ok": false,
                    "error": format!("未接続/オフライン: {err}"),
                }),
            }
        }
    });

    let results = join_all(futs).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "results": results,
        })),
    )
}

fn matches_aave_local(local_chain: &str, target: &str) -> bool {
    target.eq_ignore_ascii_case(local_chain)
        || target.eq_ignore_ascii_case("local")
        || (local_chain.eq_ignore_ascii_case("arbitrum-one")
            && target.eq_ignore_ascii_case("arbitrum"))
}

fn apply_local_power(state: &DashboardAppState, enabled: bool) -> Result<String, String> {
    if let Err(err) = persist_monitoring_state(&state.pause_marker_path, enabled) {
        return Err(format!("監視状態の保存に失敗しました: {err}"));
    }
    state.power_tx.send_replace(enabled);

    let mut snap = (*state.dash_tx.borrow().clone()).clone();
    snap.uptime_secs = state.started_at.elapsed().as_secs();
    if enabled {
        snap.status = "INITIALIZING".to_string();
        snap.status_detail = "監視を再開しています（RPC 再接続中）...".to_string();
    } else {
        snap.status = "PAUSED".to_string();
        snap.status_detail = PAUSED_STATUS_DETAIL.to_string();
    }
    let new_status = snap.status.clone();
    let _ = state.dash_tx.send(Arc::new(snap));
    Ok(new_status)
}

async fn local_power_handler(
    State(state): State<DashboardAppState>,
    Json(req): Json<PowerRequest>,
) -> impl IntoResponse {
    match apply_local_power(&state, req.enabled) {
        Ok(status) => (
            StatusCode::OK,
            Json(PowerResponse {
                ok: true,
                enabled: req.enabled,
                status,
                error: None,
            }),
        ),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(PowerResponse {
                ok: false,
                enabled: !req.enabled,
                status: "ERROR".to_string(),
                error: Some(msg),
            }),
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
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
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
    if kind_lc == "aave" {
        let local_chain = state.dash_tx.borrow().chain.clone();
        if matches_aave_local(&local_chain, &target) {
            return match apply_local_power(&state, req.enabled) {
                Ok(status) => (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "enabled": req.enabled,
                        "status": status,
                    })),
                ),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": err,
                    })),
                ),
            };
        }
    }

    let peer_list = match kind_lc.as_str() {
        "aave" => &state.peers,
        "arb" => &state.arb_peers,
        "morpho" => &state.morpho_peers,
        "lp" => &state.lp_peers,
        "trade" => &state.trade_peers,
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
    if !matches!(kind_lc.as_str(), "aave" | "arb" | "morpho" | "lp" | "trade" | "all") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("未知の Bot 種別: {kind}"),
            })),
        );
    }

    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut remote_targets: Vec<(String, String)> = Vec::new();

    if kind_lc == "aave" || kind_lc == "all" {
        let local_chain = state.dash_tx.borrow().chain.clone();
        let include_local = match &req.targets {
            None => true,
            Some(list) => list.iter().any(|t| matches_aave_local(&local_chain, t)),
        };
        if include_local {
            match apply_local_power(&state, req.enabled) {
                Ok(status) => results.push(serde_json::json!({
                    "peer": local_chain,
                    "ok": true,
                    "status": status,
                })),
                Err(err) => results.push(serde_json::json!({
                    "peer": local_chain,
                    "ok": false,
                    "error": err,
                })),
            }
        }
        for p in &state.peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }

    if kind_lc == "arb" || kind_lc == "all" {
        for p in &state.arb_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }

    if kind_lc == "morpho" || kind_lc == "all" {
        for p in &state.morpho_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push((p.name.clone(), p.url.clone()));
            }
        }
    }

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

    results.extend(join_all(remote_futs).await);
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "results": results,
        })),
    )
}

async fn proxy_bot_reset(
    peers: &[DashboardPeer],
    peer_name: &str,
    client: &reqwest::Client,
    kind_label: &str,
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

    let url = format!("{}/api/reset", peer.url);
    match client
        .post(&url)
        .timeout(Duration::from_secs(6))
        .send()
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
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

async fn proxy_bot_mode(
    peers: &[DashboardPeer],
    peer_name: &str,
    client: &reqwest::Client,
    kind_label: &str,
    body: &serde_json::Value,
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

    let url = format!("{}/api/mode", peer.url);
    match client
        .post(&url)
        .timeout(Duration::from_secs(30))
        .json(body)
        .send()
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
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
    proxy_bot_reset(&state.lp_peers, &peer_name, &state.http_client, "LP").await
}

async fn lp_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    proxy_bot_mode(&state.lp_peers, &peer_name, &state.http_client, "LP", &body).await
}

async fn trade_reset_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
) -> impl IntoResponse {
    proxy_bot_reset(&state.trade_peers, &peer_name, &state.http_client, "現物トレード").await
}

async fn trade_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    proxy_bot_mode(
        &state.trade_peers,
        &peer_name,
        &state.http_client,
        "現物トレード",
        &body,
    )
    .await
}

pub fn build_overview_snapshot(
    local: DashboardSnapshot,
    peer_results: Vec<(String, Option<DashboardSnapshot>)>,
    arb_results: Vec<(String, Option<serde_json::Value>)>,
    morpho_results: Vec<(String, Option<serde_json::Value>)>,
    lp_results: Vec<(String, Option<serde_json::Value>)>,
    trade_results: Vec<(String, Option<serde_json::Value>)>,
) -> OverviewSnapshot {
    let mut chains = Vec::with_capacity(1 + peer_results.len());
    chains.push(local);

    let mut inactive_peers = Vec::new();
    for (name, maybe_snap) in peer_results {
        match maybe_snap {
            Some(snap) => chains.push(snap),
            None => inactive_peers.push(name),
        }
    }

    let mut agg = AggregateSummary {
        active_chains: chains.len(),
        total_tracked: 0,
        hot: 0,
        warm: 0,
        cold: 0,
        unknown: 0,
        lowest_hf: None,
        total_simulations: 0,
        liquidatable_count: 0,
        profitable_count: 0,
        cumulative_net_profit_usd: 0.0,
    };

    let mut all_risky = Vec::new();
    let mut all_sims = Vec::new();

    for c in &chains {
        agg.total_tracked += c.summary.total_tracked;
        agg.hot += c.summary.hot;
        agg.warm += c.summary.warm;
        agg.cold += c.summary.cold;
        agg.unknown += c.summary.unknown;

        if let Some(hf) = c.summary.lowest_hf.filter(|v| v.is_finite()) {
            agg.lowest_hf = Some(match agg.lowest_hf {
                Some(prev) => prev.min(hf),
                None => hf,
            });
        }

        agg.total_simulations += c.dry_run_stats.total_simulations;
        agg.liquidatable_count += c.dry_run_stats.liquidatable_count;
        agg.profitable_count += c.dry_run_stats.profitable_count;
        agg.cumulative_net_profit_usd += c.dry_run_stats.cumulative_net_profit_usd;

        for pos in &c.top_risky_positions {
            all_risky.push(CrossChainRiskyPosition {
                rank: 0,
                chain: c.chain.clone(),
                chain_id: c.chain_id,
                explorer_url: c.explorer_url.clone(),
                address: pos.address,
                tier: pos.tier.clone(),
                health_factor: pos.health_factor,
                collateral_usd: pos.collateral_usd,
                debt_usd: pos.debt_usd,
                last_checked_age_secs: pos.last_checked_age_secs,
            });
        }

        for sim in &c.recent_simulations {
            all_sims.push(CrossChainSimulationEntry {
                chain: c.chain.clone(),
                explorer_url: c.explorer_url.clone(),
                entry: sim.clone(),
            });
        }
    }

    all_risky.sort_by(|a, b| {
        a.health_factor
            .total_cmp(&b.health_factor)
            .then_with(|| b.debt_usd.total_cmp(&a.debt_usd))
    });
    all_risky.truncate(20);
    for (idx, pos) in all_risky.iter_mut().enumerate() {
        pos.rank = idx + 1;
    }

    all_sims.sort_by(|a, b| {
        b.entry
            .timestamp_unix
            .cmp(&a.entry.timestamp_unix)
            .then_with(|| b.entry.block_number.cmp(&a.entry.block_number))
    });
    all_sims.truncate(100);

    let mut arb_bots = Vec::new();
    let mut inactive_arb_peers = Vec::new();
    for (name, maybe_arb) in arb_results {
        match maybe_arb {
            Some(snapshot) => arb_bots.push(ArbBotEntry { name, snapshot }),
            None => inactive_arb_peers.push(name),
        }
    }

    let mut morpho_bots = Vec::new();
    let mut inactive_morpho_peers = Vec::new();
    for (name, maybe_morpho) in morpho_results {
        match maybe_morpho {
            Some(snapshot) => morpho_bots.push(ArbBotEntry { name, snapshot }),
            None => inactive_morpho_peers.push(name),
        }
    }

    let mut lp_bots = Vec::new();
    let mut inactive_lp_peers = Vec::new();
    for (name, maybe_lp) in lp_results {
        match maybe_lp {
            Some(snapshot) => lp_bots.push(ArbBotEntry { name, snapshot }),
            None => inactive_lp_peers.push(name),
        }
    }

    let mut trade_bots = Vec::new();
    let mut inactive_trade_peers = Vec::new();
    for (name, maybe_trade) in trade_results {
        match maybe_trade {
            Some(snapshot) => trade_bots.push(ArbBotEntry { name, snapshot }),
            None => inactive_trade_peers.push(name),
        }
    }

    OverviewSnapshot {
        chains,
        inactive_peers,
        aggregate: agg,
        top_risky_positions: all_risky,
        recent_simulations: all_sims,
        arb_bots,
        inactive_arb_peers,
        morpho_bots,
        inactive_morpho_peers,
        lp_bots,
        inactive_lp_peers,
        trade_bots,
        inactive_trade_peers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DryRunStats, RiskyPositionView, TierSummary};

    fn sample_snapshot(chain: &str, chain_id: u64, hf: f64, profit: f64) -> DashboardSnapshot {
        let addr: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        DashboardSnapshot {
            chain: chain.to_string(),
            chain_id,
            explorer_url: "https://arbiscan.io".to_string(),
            native_token_symbol: "ETH".to_string(),
            status: "HEALTHY".to_string(),
            status_detail: "ok".to_string(),
            uptime_secs: 100,
            server_time_unix: 1_700_000_000,
            latest_block_number: 12345,
            last_block_age_secs: 1,
            stale_block_timeout_secs: 45,
            base_fee_gwei: 0.01,
            eth_price_usd: 3000.0,
            simulate_hf_threshold: 1.0,
            min_profit_usd: 0.5,
            reserve_count: 10,
            crawler_enabled: true,
            oldest_crawled_block: 10000,
            crawler_target_block: 0,
            crawler_progress_pct: 50.0,
            summary: TierSummary {
                total_tracked: 100,
                hot: 2,
                warm: 8,
                cold: 90,
                unknown: 0,
                lowest_hf: Some(hf),
            },
            top_risky_positions: vec![RiskyPositionView {
                rank: 1,
                address: addr,
                tier: "HOT".to_string(),
                health_factor: hf,
                collateral_usd: 5000.0,
                debt_usd: 4500.0,
                last_checked_age_secs: Some(1),
            }],
            dry_run_stats: DryRunStats {
                total_simulations: 3,
                liquidatable_count: 1,
                profitable_count: 1,
                cumulative_net_profit_usd: profit,
                cumulative_gross_bonus_usd: profit + 1.0,
                cumulative_gas_cost_usd: 0.1,
            },
            recent_simulations: Vec::new(),
        }
    }

    #[test]
    fn merges_multi_chain_overview_snapshot() {
        let arb = sample_snapshot("arbitrum-one", 42161, 1.04, 12.5);
        let base = sample_snapshot("base", 8453, 0.99, 25.0);

        let arb_sample = serde_json::json!({
            "chain": "base",
            "chain_id": 8453,
            "status": "HEALTHY",
            "monitored_pairs": 9,
            "monitored_pools": 24
        });

        let morpho_sample = serde_json::json!({
            "chain": "worldchain",
            "chain_id": 480,
            "status": "HEALTHY",
            "tracked_positions": 15,
            "hot_count": 4
        });

        let overview = build_overview_snapshot(
            arb,
            vec![
                ("base".to_string(), Some(base)),
                ("optimism".to_string(), None),
            ],
            vec![
                ("dex-arb-base".to_string(), Some(arb_sample)),
                ("dex-arb-arb".to_string(), None),
            ],
            vec![
                ("morpho-worldchain".to_string(), Some(morpho_sample)),
                ("morpho-hyperevm".to_string(), None),
            ],
            Vec::new(),
            Vec::new(),
        );

        assert_eq!(overview.aggregate.active_chains, 2);
        assert!(overview.trade_bots.is_empty());
        assert_eq!(overview.aggregate.total_tracked, 200);
        assert_eq!(overview.aggregate.hot, 4);
        assert!((overview.aggregate.lowest_hf.unwrap() - 0.99).abs() < 1e-9);
        assert!((overview.aggregate.cumulative_net_profit_usd - 37.5).abs() < 1e-9);
        assert_eq!(overview.top_risky_positions.len(), 2);
        assert_eq!(overview.top_risky_positions[0].chain, "base");
        assert_eq!(overview.inactive_peers, vec!["optimism".to_string()]);
        assert_eq!(overview.arb_bots.len(), 1);
        assert_eq!(overview.arb_bots[0].name, "dex-arb-base");
        assert_eq!(overview.inactive_arb_peers, vec!["dex-arb-arb".to_string()]);
        assert_eq!(overview.morpho_bots.len(), 1);
        assert_eq!(overview.morpho_bots[0].name, "morpho-worldchain");
        assert_eq!(
            overview.inactive_morpho_peers,
            vec!["morpho-hyperevm".to_string()]
        );
    }

    #[test]
    fn persists_pause_marker_and_matches_local_aave_target() {
        assert!(matches_aave_local("arbitrum-one", "arbitrum-one"));
        assert!(matches_aave_local("arbitrum-one", "ARBITRUM"));
        assert!(matches_aave_local("arbitrum-one", "local"));
        assert!(!matches_aave_local("arbitrum-one", "base"));

        let tmp = std::env::temp_dir().join(format!(
            "defi_bot_pause_marker_test_{}.paused",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        assert!(load_initial_monitoring_enabled(&tmp));

        persist_monitoring_state(&tmp, false).unwrap();
        assert!(!load_initial_monitoring_enabled(&tmp));

        persist_monitoring_state(&tmp, true).unwrap();
        assert!(load_initial_monitoring_enabled(&tmp));
    }
}
