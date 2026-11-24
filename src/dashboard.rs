use std::{sync::Arc, time::Duration};

use alloy::primitives::Address;
use anyhow::{Context, Result};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use futures_util::future::join_all;
use serde::Serialize;
use tokio::sync::watch;
use tracing::{error, info};

use crate::{
    config::DashboardPeer,
    state::{DashboardSnapshot, DryRunHistoryEntry},
};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

#[derive(Clone)]
struct DashboardAppState {
    rx: watch::Receiver<Arc<DashboardSnapshot>>,
    peers: Vec<DashboardPeer>,
    arb_peers: Vec<DashboardPeer>,
    morpho_peers: Vec<DashboardPeer>,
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
}

/// Starts the lightweight read-only Axum dashboard server on a separate Tokio task.
/// Uses a `watch::Receiver<Arc<DashboardSnapshot>>` so HTTP requests never lock `BotState`.
pub async fn spawn_dashboard_server(
    bind_addr: String,
    peers: Vec<DashboardPeer>,
    arb_peers: Vec<DashboardPeer>,
    morpho_peers: Vec<DashboardPeer>,
    rx: watch::Receiver<Arc<DashboardSnapshot>>,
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
    info!(
        bind = %bind_addr,
        url = %format!("http://{bind_addr}"),
        peers = ?peer_names,
        arb_peers = ?arb_peer_names,
        morpho_peers = ?morpho_peer_names,
        "Web management dashboard listening (read-only)"
    );

    let app_state = DashboardAppState {
        rx,
        peers,
        arb_peers,
        morpho_peers,
        http_client,
    };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/status", get(status_handler))
        .route("/api/overview", get(overview_handler))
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

    let arb_futures = state.arb_peers.iter().map(|peer| {
        let client = state.http_client.clone();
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

    let morpho_futures = state.morpho_peers.iter().map(|peer| {
        let client = state.http_client.clone();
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

    let (peer_results, arb_results, morpho_results) = tokio::join!(
        join_all(aave_futures),
        join_all(arb_futures),
        join_all(morpho_futures)
    );
    Json(build_overview_snapshot(
        local,
        peer_results,
        arb_results,
        morpho_results,
    ))
}

async fn healthz_handler() -> &'static str {
    "ok"
}

async fn morpho_mode_proxy_handler(
    State(state): State<DashboardAppState>,
    Path(peer_name): Path<String>,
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

pub fn build_overview_snapshot(
    local: DashboardSnapshot,
    peer_results: Vec<(String, Option<DashboardSnapshot>)>,
    arb_results: Vec<(String, Option<serde_json::Value>)>,
    morpho_results: Vec<(String, Option<serde_json::Value>)>,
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
        );

        assert_eq!(overview.aggregate.active_chains, 2);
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
}
