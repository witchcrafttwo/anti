use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::{
    extract::State,
    http::{StatusCode, Uri},
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use futures_util::future::join_all;
use serde::Serialize;
use tracing::{error, info, warn};

mod export;
mod proxy;

use crate::{
    config::DashboardPeer,
    discord::{DiscordConfigUpdateRequest, DiscordNotifier},
    news::NewsAggregator,
};

use export::{
    export_all_xlsx_handler, export_hl_equity_csv_handler, export_hl_fills_csv_handler,
    export_hl_simulator_csv_handler, export_summary_csv_handler,
};
#[allow(unused_imports)]
pub use export::{
    build_all_xlsx_workbook, build_hl_equity_csv, build_hl_fills_csv, build_hl_simulator_csv,
    build_summary_csv, csv_text, filename_stamp_jst, format_unix_ms_jst,
};
use proxy::{
    bot_power_all_proxy_handler, bot_power_proxy_handler, get_operation_proxy_handler,
    hl_ai_models_proxy_handler, hl_mode_proxy_handler, lp_mode_proxy_handler, lp_reset_proxy_handler,
    submit_operation_proxy_handler, trade_mode_proxy_handler, trade_reset_proxy_handler,
};

const DASHBOARD_HTML: &str = include_str!("../dashboard.html");

#[derive(Clone)]
pub(super) struct DashboardAppState {
    started_at: Instant,
    pub(super) lp_peers: Vec<DashboardPeer>,
    pub(super) trade_peers: Vec<DashboardPeer>,
    pub(super) hl_peers: Vec<DashboardPeer>,
    pub(super) http_client: reqwest::Client,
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

    let app = dashboard_router(app_state);
    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            error!(error = %err, "Web dashboard hub stopped unexpectedly");
        }
    });

    Ok(handle)
}

fn dashboard_router(app_state: DashboardAppState) -> Router {
    Router::new()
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
        .route("/api/hl/{peer}/ai/models", get(hl_ai_models_proxy_handler))
        .route(
            "/api/{kind}/{peer}/operations/{id}",
            get(get_operation_proxy_handler).post(submit_operation_proxy_handler),
        )
        .route("/api/export/all.xlsx", get(export_all_xlsx_handler))
        .route("/api/export/hl-fills.csv", get(export_hl_fills_csv_handler))
        .route("/api/export/hl-equity.csv", get(export_hl_equity_csv_handler))
        .route("/api/export/hl-simulator.csv", get(export_hl_simulator_csv_handler))
        .route("/api/export/summary.csv", get(export_summary_csv_handler))
        .route("/healthz", get(healthz_handler))
        .with_state(app_state)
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
        let url = format!("{}/api/status", peer.url.trim_end_matches('/'));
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

pub(super) async fn collect_overview_value(state: &DashboardAppState) -> serde_json::Value {
    match serde_json::to_value(collect_overview_snapshot(state).await) {
        Ok(v) => v,
        Err(err) => {
            error!(error = %err, "Failed serializing overview snapshot");
            serde_json::json!({})
        }
    }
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
                Some(snapshot) if snapshot.is_object() => {
                    active.push(BotEntry { name, snapshot });
                }
                Some(other) => {
                    warn!(
                        peer = %name,
                        payload = %other,
                        "Ignoring non-object peer status payload"
                    );
                    inactive.push(name);
                }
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

    #[tokio::test]
    async fn dashboard_proxies_control_receipts_and_exposes_partial_power_results() {
        use axum::extract::Path;
        use serde_json::{json, Value};
        use tokio::net::TcpListener;

        let peer_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let peer_url = format!("http://{}", peer_listener.local_addr().unwrap());
        let peer_router = Router::new()
            .route(
                "/api/operations/{id}",
                post(|Path(id): Path<String>, Json(body): Json<Value>| async move {
                    assert_eq!(body["action"], "close_position");
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({ "ok": true, "operation": { "id": id, "status": "processing" } })),
                    )
                })
                .get(|Path(id): Path<String>| async move {
                    Json(json!({ "ok": true, "operation": { "id": id, "status": "completed" } }))
                }),
            )
            .route("/api/power", post(|| async { Json(json!({ "ok": true, "status": "PAUSED" })) }))
            .route("/fail/api/power", post(|| async {
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": "save failed" })))
            }));
        let peer = tokio::spawn(async { axum::serve(peer_listener, peer_router).await.unwrap() });

        let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build().unwrap();
        let hub_router = dashboard_router(DashboardAppState {
            started_at: Instant::now(),
            lp_peers: vec![DashboardPeer { name: "base".to_string(), url: peer_url.clone() }],
            trade_peers: vec![DashboardPeer { name: "spot".to_string(), url: format!("{peer_url}/fail") }],
            hl_peers: vec![],
            http_client: client.clone(),
            discord: DiscordNotifier::initialize(None).unwrap(),
            news: NewsAggregator::new(),
        });
        let hub_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let hub_url = format!("http://{}", hub_listener.local_addr().unwrap());
        let hub = tokio::spawn(async { axum::serve(hub_listener, hub_router).await.unwrap() });

        let id = "0123456789abcdef0123456789abcdef";
        let url = format!("{hub_url}/api/lp/base/operations/{id}");
        let post = client.post(&url).json(&json!({ "action": "close_position" })).send().await.unwrap();
        assert_eq!(post.status(), StatusCode::ACCEPTED);
        assert_eq!(post.json::<Value>().await.unwrap()["operation"]["status"], "processing");
        let receipt: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(receipt["operation"]["id"], id);
        assert_eq!(receipt["operation"]["status"], "completed");

        let power: Value = client
            .post(format!("{hub_url}/api/bot/all/power-all"))
            .json(&json!({ "enabled": false }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(power["results"][0]["kind"], "lp");
        assert_eq!(power["results"][0]["ok"], true);
        assert_eq!(power["results"][1]["peer"], "spot");
        assert_eq!(power["results"][1]["ok"], false);
        assert_eq!(power["results"][1]["error"], "save failed");

        hub.abort();
        peer.abort();
    }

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

        // Non-object peer snapshot must be marked inactive rather than breaking #[serde(flatten)]
        let mixed = build_overview_snapshot(
            10,
            vec![("bad-lp".to_string(), Some(serde_json::json!([1, 2, 3])))],
            vec![],
            vec![("hl-ok".to_string(), Some(serde_json::json!({"ok": true})))],
        );
        assert!(mixed.lp_bots.is_empty());
        assert_eq!(mixed.inactive_lp_peers, vec!["bad-lp".to_string()]);
        let val = serde_json::to_value(mixed).unwrap();
        assert!(val.is_object());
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
