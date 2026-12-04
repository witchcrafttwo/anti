use std::{
    collections::BTreeMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use axum::{
    extract::{Path as AxumPath, State},
    http::{header, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::{
    config::DashboardPeer,
    discord::{DiscordConfigUpdateRequest, DiscordNotifier},
    news::NewsAggregator,
    xlsx::{build_xlsx_workbook, XlsxCell, XlsxSheet},
};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");
const HL_PUBLIC_INFO_URL: &str = "https://api.hyperliquid.xyz/info";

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
    news: NewsAggregator,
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
        news: NewsAggregator::new(),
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
        .route("/api/news", get(news_handler))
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
        .route("/api/export/all.xlsx", get(export_all_xlsx_handler))
        .route("/api/export/hl-fills.csv", get(export_hl_fills_csv_handler))
        .route("/api/export/hl-equity.csv", get(export_hl_equity_csv_handler))
        .route("/api/export/hl-simulator.csv", get(export_hl_simulator_csv_handler))
        .route("/api/export/summary.csv", get(export_summary_csv_handler))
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

async fn news_handler(
    State(state): State<DashboardAppState>,
    uri: Uri,
) -> impl IntoResponse {
    let force = uri
        .query()
        .map(|q| q.split('&').any(|pair| pair == "refresh=1" || pair == "refresh=true"))
        .unwrap_or(false);
    let snap = state.news.get_snapshot(force).await;
    Json(snap)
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
        Duration::from_secs(50),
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
        Duration::from_secs(50),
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
        Duration::from_secs(50),
        Some(&body),
    )
    .await
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Converts a Unix timestamp (milliseconds) to `YYYY-MM-DD HH:MM:SS` in JST (UTC+9),
/// which Microsoft Excel parses natively as a date/time cell.
pub fn format_unix_ms_jst(ts_ms: u64) -> String {
    let total_secs = (ts_ms / 1000).saturating_add(9 * 3600);
    let days = (total_secs / 86_400) as i64;
    let sod = total_secs % 86_400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

fn filename_stamp_jst(ts_ms: u64) -> String {
    let s = format_unix_ms_jst(ts_ms);
    // "YYYY-MM-DD HH:MM:SS" -> "YYYYMMDD_HHMM"
    format!(
        "{}{}{}_{}{}",
        &s[0..4],
        &s[5..7],
        &s[8..10],
        &s[11..13],
        &s[14..16]
    )
}

/// Escapes a text cell for RFC-4180 Excel CSV and neutralizes spreadsheet formula injection.
pub fn csv_text(raw: &str) -> String {
    let cleaned = raw.replace(['\r', '\n'], " ");
    let safe = if cleaned.starts_with(['=', '+', '-', '@', '\t']) {
        format!("'{cleaned}")
    } else {
        cleaned
    };
    if safe.contains([',', '"']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

fn parse_json_f64(v: Option<&serde_json::Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

fn csv_attachment_response(filename: &str, body_with_bom: String) -> Response {
    let mut resp = Response::new(axum::body::Body::from(body_with_bom));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

fn extract_hl_account_and_jpy(overview: &serde_json::Value) -> (Option<String>, f64) {
    let addr = overview
        .pointer("/hl_bots/0/live/account_address")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let jpy_rate = overview
        .pointer("/lp_bots/0/usd_jpy_rate")
        .and_then(|v| v.as_f64())
        .filter(|r| r.is_finite() && *r > 50.0)
        .unwrap_or(155.0);
    (addr, jpy_rate)
}

pub fn build_hl_fills_csv(fills: &[serde_json::Value], jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    out.push_str(
        "日時(JST),銘柄,区分,売買,約定価格($),数量,約定金額($),確定損益($),手数料($),純損益($),純損益(円),注文ID,取引ハッシュ\r\n",
    );
    for f in fills {
        let ts_ms = f.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
        let coin = f.get("coin").and_then(|v| v.as_str()).unwrap_or("");
        let dir = f.get("dir").and_then(|v| v.as_str()).unwrap_or("");
        let side = match f.get("side").and_then(|v| v.as_str()).unwrap_or("") {
            "B" => "買",
            "A" => "売",
            other => other,
        };
        let px = parse_json_f64(f.get("px"));
        let sz = parse_json_f64(f.get("sz"));
        let notional = px * sz;
        let closed_pnl = parse_json_f64(f.get("closedPnl"));
        let fee = parse_json_f64(f.get("fee"));
        let net_pnl = closed_pnl - fee;
        let net_jpy = net_pnl * jpy_rate;
        let oid = f.get("oid").and_then(|v| v.as_u64()).unwrap_or(0);
        let hash = f.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!(
            "{},{},{},{},{:.6},{:.6},{:.4},{:.6},{:.6},{:.6},{:.1},{},{}\r\n",
            format_unix_ms_jst(ts_ms),
            csv_text(coin),
            csv_text(dir),
            csv_text(side),
            px,
            sz,
            notional,
            closed_pnl,
            fee,
            net_pnl,
            net_jpy,
            oid,
            csv_text(hash),
        ));
    }
    out
}

pub fn build_hl_equity_csv(portfolio: &serde_json::Value, jpy_rate: f64) -> String {
    // Merge allTime + month + week + day deduplicated by timestamp so Excel gets both full history & recent granularity.
    let mut eq_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    let mut pnl_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    if let Some(arr) = portfolio.as_array() {
        for period in ["allTime", "month", "week", "day"] {
            if let Some(entry) = arr
                .iter()
                .find(|item| item.get(0).and_then(|v| v.as_str()) == Some(period))
            {
                if let Some(body) = entry.get(1) {
                    if let Some(hist) = body.get("accountValueHistory").and_then(|v| v.as_array()) {
                        for pt in hist {
                            if let (Some(ts), Some(v)) = (
                                pt.get(0).and_then(|x| x.as_u64()),
                                pt.get(1).map(|x| parse_json_f64(Some(x))),
                            ) {
                                eq_by_ts.insert(ts, v);
                            }
                        }
                    }
                    if period == "allTime" {
                        if let Some(hist) = body.get("pnlHistory").and_then(|v| v.as_array()) {
                            for pt in hist {
                                if let (Some(ts), Some(v)) = (
                                    pt.get(0).and_then(|x| x.as_u64()),
                                    pt.get(1).map(|x| parse_json_f64(Some(x))),
                                ) {
                                    pnl_by_ts.insert(ts, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut out = String::from("\u{FEFF}");
    out.push_str("日時(JST),口座評価額($),参考円換算(円),全期間累計損益($)\r\n");
    for (ts, eq) in eq_by_ts {
        let jpy = eq * jpy_rate;
        let pnl_cell = pnl_by_ts
            .get(&ts)
            .map(|p| format!("{p:.4}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{:.4},{:.0},{}\r\n",
            format_unix_ms_jst(ts),
            eq,
            jpy,
            pnl_cell
        ));
    }
    out
}

pub fn build_hl_simulator_csv(overview: &serde_json::Value, now_ms: u64, jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    out.push_str(
        "書き出し日時(JST),レーンID,レーン名,戦略,銘柄,レバレッジ,仮想元本($),急変ガード,経過時間(秒),仮想評価額($),参考円換算(円),純損益($),純損益(%),確定益($),含み損益($),手数料($),約定・再配分回数,最大DD(%),損切回数,仮想建玉,指値・状態,メモ\r\n",
    );
    let now_str = format_unix_ms_jst(now_ms);
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let id = l.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let guard = if l.get("shields_enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                "ON"
            } else {
                "OFF"
            };
            let elapsed = l.get("elapsed_secs").and_then(|v| v.as_u64()).unwrap_or(0);
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pnl_pct = parse_json_f64(l.get("pnl_pct"));
            let realized = parse_json_f64(l.get("realized_pnl_usd"));
            let upnl = parse_json_f64(l.get("unrealized_pnl_usd"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills = l.get("fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let sl = l.get("stop_loss_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            let quote = l.get("quote_summary").and_then(|v| v.as_str()).unwrap_or("");
            let note = l.get("status_note").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "{},{},{},{},{},{},{:.2},{},{},{:.4},{:.0},{:.4},{:.2},{:.4},{:.4},{:.4},{},{:.2},{},{},{},{}\r\n",
                now_str,
                csv_text(id),
                csv_text(name),
                csv_text(strat),
                csv_text(sym),
                lev,
                cap,
                guard,
                elapsed,
                eq,
                eq * jpy_rate,
                pnl,
                pnl_pct,
                realized,
                upnl,
                fees,
                fills,
                dd,
                sl,
                csv_text(pos),
                csv_text(quote),
                csv_text(note),
            ));
        }
    }
    out
}

pub fn build_summary_csv(overview: &serde_json::Value, now_ms: u64, jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    let now_str = format_unix_ms_jst(now_ms);
    out.push_str(&format!(
        "Crypto Bot 総合レポート,書き出し日時(JST),{},参考為替(円/$),{:.2}\r\n\r\n",
        now_str, jpy_rate
    ));

    // Section 1: Hyperliquid Live summary
    if let Some(hl) = overview.pointer("/hl_bots/0") {
        let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("-");
        if let Some(live) = hl.get("live") {
            let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
            let strat = live.get("strategy_label").and_then(|v| v.as_str()).unwrap_or("-");
            let sym = live.get("selected_symbol").and_then(|v| v.as_str()).unwrap_or("-");
            let lev = live.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let eq = parse_json_f64(live.get("account_value_usd"));
            let init_eq = parse_json_f64(live.get("initial_equity_usd"));
            let wd = parse_json_f64(live.get("withdrawable_usd"));
            let margin = parse_json_f64(live.get("total_margin_used_usd"));
            let dd = parse_json_f64(live.get("current_drawdown_pct"));
            let fills = live.get("live_fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let realized = parse_json_f64(live.get("live_realized_pnl_usd"));
            let regime = live.get("regime_id").and_then(|v| v.as_str()).unwrap_or("-");
            out.push_str("【1. Hyperliquid 本番サマリー】\r\n");
            out.push_str("ステータス,モード,戦略,銘柄,レバ,口座評価額($),参考円(円),開始時元本($),開始比損益($),出金可能($),使用証拠金($),現在DD(%),約定回数,確定利益($),レジーム\r\n");
            out.push_str(&format!(
                "{},{},{},{},{},{:.4},{:.0},{:.4},{:.4},{:.4},{:.4},{:.2},{},{:.4},{}\r\n\r\n",
                csv_text(status),
                csv_text(mode),
                csv_text(strat),
                csv_text(sym),
                lev,
                eq,
                eq * jpy_rate,
                init_eq,
                if init_eq > 0.0 { eq - init_eq } else { 0.0 },
                wd,
                margin,
                dd,
                fills,
                realized,
                csv_text(regime),
            ));

            // Section 2: Current Open Positions
            out.push_str("【2. Hyperliquid 保有ポジション】\r\n");
            out.push_str("銘柄,方向,数量,参入価格($),建玉評価額($),含み損益($),含み損益(円),レバ,清算価格($),累計FR($)\r\n");
            if let Some(positions) = live.get("open_positions").and_then(|v| v.as_array()) {
                for p in positions {
                    let coin = p.get("coin").and_then(|v| v.as_str()).unwrap_or("");
                    let szi = parse_json_f64(p.get("szi"));
                    let dir = if szi >= 0.0 { "LONG" } else { "SHORT" };
                    let entry = parse_json_f64(p.get("entry_px"));
                    let ntl = parse_json_f64(p.get("position_value_usd"));
                    let upnl = parse_json_f64(p.get("unrealized_pnl_usd"));
                    let p_lev = p.get("leverage_value").and_then(|v| v.as_u64()).unwrap_or(0);
                    let liq = p
                        .get("liquidation_px")
                        .and_then(|v| v.as_f64())
                        .map(|x| format!("{x:.4}"))
                        .unwrap_or_default();
                    let fr = parse_json_f64(p.get("cum_funding_since_open"));
                    out.push_str(&format!(
                        "{},{},{:.6},{:.6},{:.4},{:.4},{:.0},{},{},{:.4}\r\n",
                        csv_text(coin),
                        dir,
                        szi.abs(),
                        entry,
                        ntl,
                        upnl,
                        upnl * jpy_rate,
                        p_lev,
                        liq,
                        fr,
                    ));
                }
            }
            out.push_str("\r\n");
        }

        // Section 3: Hyperliquid Market & FR Snapshot
        out.push_str("【3. Hyperliquid 相場・FR一覧】\r\n");
        out.push_str("銘柄,マーク価格($),1時間FR(%),年利換算FR(%),24h出来高($),最大レバ\r\n");
        if let Some(markets) = hl.get("markets").and_then(|v| v.as_array()) {
            for m in markets {
                let coin = m.get("coin").and_then(|v| v.as_str()).unwrap_or("");
                let px = parse_json_f64(m.get("mark_px"));
                let f1h = parse_json_f64(m.get("funding_1h")) * 100.0;
                let fapr = parse_json_f64(m.get("funding_apr_pct"));
                let vlm = parse_json_f64(m.get("day_ntl_vlm"));
                let mlev = m.get("max_leverage").and_then(|v| v.as_u64()).unwrap_or(0);
                out.push_str(&format!(
                    "{},{:.6},{:.5},{:.2},{:.0},{}\r\n",
                    csv_text(coin),
                    px,
                    f1h,
                    fapr,
                    vlm,
                    mlev
                ));
            }
        }
        out.push_str("\r\n");
    }

    // Section 4: Simulator Lanes
    out.push_str("【4. 仮想シミュレーター全レーン】\r\n");
    out.push_str("レーン名,戦略,銘柄,レバ,仮想元本($),仮想評価額($),純損益($),純損益(%),手数料($),約定回数,最大DD(%),仮想建玉\r\n");
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pct = parse_json_f64(l.get("pnl_pct"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills = l.get("fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "{},{},{},{},{:.2},{:.4},{:.4},{:.2},{:.4},{},{:.2},{}\r\n",
                csv_text(name),
                csv_text(strat),
                csv_text(sym),
                lev,
                cap,
                eq,
                pnl,
                pct,
                fees,
                fills,
                dd,
                csv_text(pos),
            ));
        }
    }
    out
}

fn xlsx_attachment_response(filename: &str, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(axum::body::Body::from(bytes));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub fn build_all_xlsx_workbook(
    overview: &serde_json::Value,
    fills: &[serde_json::Value],
    portfolio: &serde_json::Value,
    now_ms: u64,
    jpy_rate: f64,
) -> Vec<u8> {
    let now_str = format_unix_ms_jst(now_ms);
    let mut sheets: Vec<XlsxSheet> = Vec::with_capacity(6);

    // Sheet 1: 総合サマリー
    let mut s_sum = XlsxSheet::new("総合サマリー", vec!["項目", "値", "補足"]);
    s_sum.push_row(vec![
        XlsxCell::text("書き出し日時 (JST)"),
        XlsxCell::text(&now_str),
        XlsxCell::text("全6シート一括書き出し"),
    ]);
    s_sum.push_row(vec![
        XlsxCell::text("参考為替レート (円/$)"),
        XlsxCell::num((jpy_rate * 100.0).round() / 100.0),
        XlsxCell::text("USD/JPY"),
    ]);
    if let Some(hl) = overview.pointer("/hl_bots/0") {
        let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("-");
        if let Some(live) = hl.get("live") {
            let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
            let strat = live
                .get("strategy_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let sym = live
                .get("selected_symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let lev = live.get("leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            let eq = parse_json_f64(live.get("account_value_usd"));
            let init_eq = parse_json_f64(live.get("initial_equity_usd"));
            let wd = parse_json_f64(live.get("withdrawable_usd"));
            let margin = parse_json_f64(live.get("total_margin_used_usd"));
            let dd = parse_json_f64(live.get("current_drawdown_pct"));
            let fills_cnt = live
                .get("live_fills_count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let realized = parse_json_f64(live.get("live_realized_pnl_usd"));
            let regime = live.get("regime_id").and_then(|v| v.as_str()).unwrap_or("-");
            let vol_act = live
                .get("volatile_action_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let rng_act = live
                .get("range_return_action_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let diff_usd = if init_eq > 0.0 { eq - init_eq } else { 0.0 };
            let diff_pct = if init_eq > 0.0 {
                (diff_usd / init_eq) * 100.0
            } else {
                0.0
            };

            s_sum.push_row(vec![
                XlsxCell::text("Hyperliquid 稼働状態"),
                XlsxCell::text(format!("{mode} / {status}")),
                XlsxCell::text(strat),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("設定銘柄 / レバレッジ"),
                XlsxCell::text(format!("{sym} ({lev}x)")),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("口座評価額 ($)"),
                XlsxCell::num((eq * 10000.0).round() / 10000.0),
                XlsxCell::text(format!("約 {:.0}円", eq * jpy_rate)),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("開始時元本 ($)"),
                XlsxCell::num((init_eq * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("開始比損益 ($)"),
                XlsxCell::num((diff_usd * 10000.0).round() / 10000.0),
                XlsxCell::text(format!("{diff_pct:+.2}% ({:+.0}円)", diff_usd * jpy_rate)),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("出金可能 USDC ($)"),
                XlsxCell::num((wd * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("使用証拠金 ($)"),
                XlsxCell::num((margin * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("現在ドローダウン (%)"),
                XlsxCell::num((dd * 100.0).round() / 100.0),
                XlsxCell::text("自動損切りライン -12%"),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("累計約定回数"),
                XlsxCell::int(fills_cnt),
                XlsxCell::text(format!("累計確定益 {realized:+.2}$")),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("相場レジーム"),
                XlsxCell::text(regime),
                XlsxCell::text(format!("急変時: {vol_act} / 復帰時: {rng_act}")),
            ]);
        }
    }
    sheets.push(s_sum);

    // Sheet 2: 保有ポジション
    let mut s_pos = XlsxSheet::new(
        "保有ポジション",
        vec![
            "銘柄",
            "方向",
            "数量",
            "参入価格($)",
            "建玉評価額($)",
            "含み損益($)",
            "含み損益(円)",
            "レバレッジ",
            "清算価格($)",
            "累計FR($)",
        ],
    );
    if let Some(positions) = overview
        .pointer("/hl_bots/0/live/open_positions")
        .and_then(|v| v.as_array())
    {
        for p in positions {
            let coin = p.get("coin").and_then(|v| v.as_str()).unwrap_or("");
            let szi = parse_json_f64(p.get("szi"));
            let dir = if szi >= 0.0 { "LONG" } else { "SHORT" };
            let entry = parse_json_f64(p.get("entry_px"));
            let ntl = parse_json_f64(p.get("position_value_usd"));
            let upnl = parse_json_f64(p.get("unrealized_pnl_usd"));
            let p_lev = p.get("leverage_value").and_then(|v| v.as_i64()).unwrap_or(0);
            let liq_cell = p
                .get("liquidation_px")
                .and_then(|v| v.as_f64())
                .map(XlsxCell::num)
                .unwrap_or(XlsxCell::Empty);
            let fr = parse_json_f64(p.get("cum_funding_since_open"));
            s_pos.push_row(vec![
                XlsxCell::text(coin),
                XlsxCell::text(dir),
                XlsxCell::num(szi.abs()),
                XlsxCell::num(entry),
                XlsxCell::num((ntl * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * jpy_rate).round()),
                XlsxCell::int(p_lev),
                liq_cell,
                XlsxCell::num((fr * 10000.0).round() / 10000.0),
            ]);
        }
    }
    sheets.push(s_pos);

    // Sheet 3: 約定履歴
    let mut s_fills = XlsxSheet::new(
        "約定履歴",
        vec![
            "日時(JST)",
            "銘柄",
            "区分",
            "売買",
            "約定価格($)",
            "数量",
            "約定金額($)",
            "確定損益($)",
            "手数料($)",
            "純損益($)",
            "純損益(円)",
            "注文ID",
            "取引ハッシュ",
        ],
    );
    for f in fills {
        let ts_ms = f.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
        let coin = f.get("coin").and_then(|v| v.as_str()).unwrap_or("");
        let dir = f.get("dir").and_then(|v| v.as_str()).unwrap_or("");
        let side = match f.get("side").and_then(|v| v.as_str()).unwrap_or("") {
            "B" => "買",
            "A" => "売",
            other => other,
        };
        let px = parse_json_f64(f.get("px"));
        let sz = parse_json_f64(f.get("sz"));
        let notional = px * sz;
        let closed_pnl = parse_json_f64(f.get("closedPnl"));
        let fee = parse_json_f64(f.get("fee"));
        let net_pnl = closed_pnl - fee;
        let oid = f.get("oid").and_then(|v| v.as_u64()).unwrap_or(0);
        let hash = f.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        s_fills.push_row(vec![
            XlsxCell::text(format_unix_ms_jst(ts_ms)),
            XlsxCell::text(coin),
            XlsxCell::text(dir),
            XlsxCell::text(side),
            XlsxCell::num(px),
            XlsxCell::num(sz),
            XlsxCell::num((notional * 10000.0).round() / 10000.0),
            XlsxCell::num((closed_pnl * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((fee * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((net_pnl * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((net_pnl * jpy_rate * 10.0).round() / 10.0),
            XlsxCell::text(oid.to_string()),
            XlsxCell::text(hash),
        ]);
    }
    sheets.push(s_fills);

    // Sheet 4: 資産推移
    let mut s_eq = XlsxSheet::new(
        "資産推移",
        vec![
            "日時(JST)",
            "口座評価額($)",
            "参考円換算(円)",
            "全期間累計損益($)",
        ],
    );
    let mut eq_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    let mut pnl_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    if let Some(arr) = portfolio.as_array() {
        for period in ["allTime", "month", "week", "day"] {
            if let Some(entry) = arr
                .iter()
                .find(|item| item.get(0).and_then(|v| v.as_str()) == Some(period))
            {
                if let Some(body) = entry.get(1) {
                    if let Some(hist) = body.get("accountValueHistory").and_then(|v| v.as_array()) {
                        for pt in hist {
                            if let (Some(ts), Some(v)) = (
                                pt.get(0).and_then(|x| x.as_u64()),
                                pt.get(1).map(|x| parse_json_f64(Some(x))),
                            ) {
                                eq_by_ts.insert(ts, v);
                            }
                        }
                    }
                    if period == "allTime" {
                        if let Some(hist) = body.get("pnlHistory").and_then(|v| v.as_array()) {
                            for pt in hist {
                                if let (Some(ts), Some(v)) = (
                                    pt.get(0).and_then(|x| x.as_u64()),
                                    pt.get(1).map(|x| parse_json_f64(Some(x))),
                                ) {
                                    pnl_by_ts.insert(ts, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for (ts, eq) in eq_by_ts {
        let pnl_cell = pnl_by_ts
            .get(&ts)
            .map(|p| XlsxCell::num((*p * 10000.0).round() / 10000.0))
            .unwrap_or(XlsxCell::Empty);
        s_eq.push_row(vec![
            XlsxCell::text(format_unix_ms_jst(ts)),
            XlsxCell::num((eq * 10000.0).round() / 10000.0),
            XlsxCell::num((eq * jpy_rate).round()),
            pnl_cell,
        ]);
    }
    sheets.push(s_eq);

    // Sheet 5: シミュレーター
    let mut s_sim = XlsxSheet::new(
        "シミュレーター",
        vec![
            "レーンID",
            "レーン名",
            "戦略",
            "銘柄",
            "レバレッジ",
            "仮想元本($)",
            "急変ガード",
            "経過時間(秒)",
            "仮想評価額($)",
            "参考円換算(円)",
            "純損益($)",
            "純損益(%)",
            "確定益($)",
            "含み損益($)",
            "手数料($)",
            "約定・再配分回数",
            "最大DD(%)",
            "損切回数",
            "仮想建玉",
            "指値・状態",
            "メモ",
        ],
    );
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let id = l.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let guard = if l.get("shields_enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                "ON"
            } else {
                "OFF"
            };
            let elapsed = l.get("elapsed_secs").and_then(|v| v.as_i64()).unwrap_or(0);
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pnl_pct = parse_json_f64(l.get("pnl_pct"));
            let realized = parse_json_f64(l.get("realized_pnl_usd"));
            let upnl = parse_json_f64(l.get("unrealized_pnl_usd"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills_cnt = l.get("fills_count").and_then(|v| v.as_i64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let sl = l.get("stop_loss_count").and_then(|v| v.as_i64()).unwrap_or(0);
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            let quote = l.get("quote_summary").and_then(|v| v.as_str()).unwrap_or("");
            let note = l.get("status_note").and_then(|v| v.as_str()).unwrap_or("");
            s_sim.push_row(vec![
                XlsxCell::text(id),
                XlsxCell::text(name),
                XlsxCell::text(strat),
                XlsxCell::text(sym),
                XlsxCell::int(lev),
                XlsxCell::num((cap * 100.0).round() / 100.0),
                XlsxCell::text(guard),
                XlsxCell::int(elapsed),
                XlsxCell::num((eq * 10000.0).round() / 10000.0),
                XlsxCell::num((eq * jpy_rate).round()),
                XlsxCell::num((pnl * 10000.0).round() / 10000.0),
                XlsxCell::num((pnl_pct * 100.0).round() / 100.0),
                XlsxCell::num((realized * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * 10000.0).round() / 10000.0),
                XlsxCell::num((fees * 10000.0).round() / 10000.0),
                XlsxCell::int(fills_cnt),
                XlsxCell::num((dd * 100.0).round() / 100.0),
                XlsxCell::int(sl),
                XlsxCell::text(pos),
                XlsxCell::text(quote),
                XlsxCell::text(note),
            ]);
        }
    }
    sheets.push(s_sim);

    // Sheet 6: 相場FR一覧
    let mut s_mkt = XlsxSheet::new(
        "相場FR一覧",
        vec![
            "銘柄",
            "マーク価格($)",
            "1時間FR(%)",
            "年利換算FR(%)",
            "24h出来高($)",
            "最大レバ",
        ],
    );
    if let Some(markets) = overview
        .pointer("/hl_bots/0/markets")
        .and_then(|v| v.as_array())
    {
        for m in markets {
            let coin = m.get("coin").and_then(|v| v.as_str()).unwrap_or("");
            let px = parse_json_f64(m.get("mark_px"));
            let f1h = parse_json_f64(m.get("funding_1h")) * 100.0;
            let fapr = parse_json_f64(m.get("funding_apr_pct"));
            let vlm = parse_json_f64(m.get("day_ntl_vlm"));
            let mlev = m.get("max_leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            s_mkt.push_row(vec![
                XlsxCell::text(coin),
                XlsxCell::num(px),
                XlsxCell::num((f1h * 100_000.0).round() / 100_000.0),
                XlsxCell::num((fapr * 100.0).round() / 100.0),
                XlsxCell::num(vlm.round()),
                XlsxCell::int(mlev),
            ]);
        }
    }
    sheets.push(s_mkt);

    build_xlsx_workbook(&sheets)
}

async fn export_all_xlsx_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (user_opt, jpy_rate) = extract_hl_account_and_jpy(&overview);

    let (fills, portfolio) = if let Some(user) = user_opt {
        let fills_fut = async {
            match state
                .http_client
                .post(HL_PUBLIC_INFO_URL)
                .timeout(Duration::from_secs(12))
                .json(&serde_json::json!({ "type": "userFills", "user": &user }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r
                    .json::<Vec<serde_json::Value>>()
                    .await
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        };
        let port_fut = async {
            match state
                .http_client
                .post(HL_PUBLIC_INFO_URL)
                .timeout(Duration::from_secs(12))
                .json(&serde_json::json!({ "type": "portfolio", "user": &user }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or(serde_json::Value::Null),
                _ => serde_json::Value::Null,
            }
        };
        tokio::join!(fills_fut, port_fut)
    } else {
        (Vec::new(), serde_json::Value::Null)
    };

    let now_ms = unix_now_ms();
    let filename = format!("crypto_bot_all_{}.xlsx", filename_stamp_jst(now_ms));
    let bytes = build_all_xlsx_workbook(&overview, &fills, &portfolio, now_ms, jpy_rate);
    xlsx_attachment_response(&filename, bytes)
}

async fn export_hl_fills_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (Some(user), jpy_rate) = extract_hl_account_and_jpy(&overview) else {
        return (
            StatusCode::BAD_REQUEST,
            "Hyperliquid ウォレットアドレスが未設定です",
        )
            .into_response();
    };
    let resp = state
        .http_client
        .post(HL_PUBLIC_INFO_URL)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({ "type": "userFills", "user": user }))
        .send()
        .await;
    let fills = match resp {
        Ok(r) if r.status().is_success() => r
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap_or_default(),
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Hyperliquid から約定履歴を取得できませんでした",
            )
                .into_response();
        }
    };
    let now_ms = unix_now_ms();
    let filename = format!("hl_fills_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_fills_csv(&fills, jpy_rate);
    csv_attachment_response(&filename, csv)
}

async fn export_hl_equity_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (Some(user), jpy_rate) = extract_hl_account_and_jpy(&overview) else {
        return (
            StatusCode::BAD_REQUEST,
            "Hyperliquid ウォレットアドレスが未設定です",
        )
            .into_response();
    };
    let resp = state
        .http_client
        .post(HL_PUBLIC_INFO_URL)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({ "type": "portfolio", "user": user }))
        .send()
        .await;
    let portfolio = match resp {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .unwrap_or(serde_json::Value::Null),
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Hyperliquid から資産推移データを取得できませんでした",
            )
                .into_response();
        }
    };
    let now_ms = unix_now_ms();
    let filename = format!("hl_equity_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_equity_csv(&portfolio, jpy_rate);
    csv_attachment_response(&filename, csv)
}

async fn export_hl_simulator_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (_, jpy_rate) = extract_hl_account_and_jpy(&overview);
    let now_ms = unix_now_ms();
    let filename = format!("hl_simulator_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_simulator_csv(&overview, now_ms, jpy_rate);
    csv_attachment_response(&filename, csv)
}

async fn export_summary_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (_, jpy_rate) = extract_hl_account_and_jpy(&overview);
    let now_ms = unix_now_ms();
    let filename = format!("crypto_summary_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_summary_csv(&overview, now_ms, jpy_rate);
    csv_attachment_response(&filename, csv)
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

    #[test]
    fn formats_jst_timestamps_and_escapes_excel_csv_safely() {
        // 2026-12-04T04:45:12Z == 2026-12-04 13:45:12 JST
        let ts_ms = 1_796_359_512_000u64;
        assert_eq!(format_unix_ms_jst(ts_ms), "2026-12-04 13:45:12");
        assert_eq!(filename_stamp_jst(ts_ms), "20261204_1345");

        // Neutralizes formula injection and quotes commas/quotes
        assert_eq!(csv_text("=SUM(A1:A2)"), "'=SUM(A1:A2)");
        assert_eq!(csv_text("a,b\"c"), "\"a,b\"\"c\"");
        assert_eq!(csv_text("BTC"), "BTC");

        let fills = vec![serde_json::json!({
            "time": ts_ms,
            "coin": "ETH",
            "dir": "Close Short",
            "side": "B",
            "px": "1600.5",
            "sz": "0.05",
            "closedPnl": "2.50",
            "fee": "0.036",
            "oid": 123456,
            "hash": "0xabc"
        })];
        let csv = build_hl_fills_csv(&fills, 155.0);
        assert!(csv.starts_with('\u{FEFF}'));
        assert!(csv.contains("2026-12-04 13:45:12,ETH,Close Short,買"));
        assert!(csv.contains("2.464000")); // 2.50 - 0.036

        let port = serde_json::json!([
            ["allTime", {
                "accountValueHistory": [[ts_ms - 3_600_000, "200.0"], [ts_ms, "195.5"]],
                "pnlHistory": [[ts_ms - 3_600_000, "0.0"], [ts_ms, "-4.5"]]
            }],
            ["day", {
                "accountValueHistory": [[ts_ms, "195.75"]]
            }]
        ]);
        let eq_csv = build_hl_equity_csv(&port, 155.0);
        assert!(eq_csv.starts_with('\u{FEFF}'));
        // Later 'day' point overrides same-timestamp 'allTime' cleanly
        assert!(eq_csv.contains("2026-12-04 13:45:12,195.7500"));

        // Combined 6-sheet Excel (.xlsx) workbook builds valid ZIP with all tabs
        let ov = serde_json::json!({
            "hl_bots": [{
                "status": "HEALTHY",
                "live": {
                    "mode": "LIVE",
                    "strategy_label": "マーケットニュートラル",
                    "selected_symbol": "ETH",
                    "leverage": 2,
                    "account_value_usd": 195.75,
                    "initial_equity_usd": 203.11,
                    "open_positions": [{
                        "coin": "BTC", "szi": -0.001, "entry_px": 52000.0,
                        "position_value_usd": 52.0, "unrealized_pnl_usd": 0.5,
                        "leverage_value": 2, "cum_funding_since_open": 0.0
                    }]
                },
                "markets": [{
                    "coin": "BTC", "mark_px": 51900.0, "funding_1h": 0.0000125,
                    "funding_apr_pct": 10.95, "day_ntl_vlm": 1000000000.0, "max_leverage": 40
                }],
                "sim": {
                    "lanes": [{
                        "id": "lane_1", "name": "MN 2x", "strategy": "market_neutral",
                        "symbol": "12銘柄", "leverage": 2, "capital_usd": 100.0,
                        "shields_enabled": false, "elapsed_secs": 3600,
                        "equity_usd": 102.0, "pnl_usd": 2.0, "pnl_pct": 2.0,
                        "realized_pnl_usd": 0.0, "unrealized_pnl_usd": 2.0,
                        "fees_usd": 0.1, "fills_count": 1, "max_drawdown_pct": 0.5,
                        "stop_loss_count": 0, "position_summary": "L/S",
                        "quote_summary": "24h", "status_note": "ok"
                    }]
                }
            }]
        });
        let xlsx = build_all_xlsx_workbook(&ov, &fills, &port, ts_ms, 155.0);
        assert_eq!(&xlsx[0..4], b"PK\x03\x04");
        let text = String::from_utf8_lossy(&xlsx);
        assert!(text.contains("xl/worksheets/sheet6.xml"));
        assert!(text.contains("総合サマリー"));
        assert!(text.contains("保有ポジション"));
        assert!(text.contains("約定履歴"));
        assert!(text.contains("資産推移"));
        assert!(text.contains("シミュレーター"));
        assert!(text.contains("相場FR一覧"));
    }
}
