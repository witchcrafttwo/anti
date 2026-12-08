use std::time::Duration;

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use futures_util::future::join_all;
use serde::Deserialize;

use super::DashboardAppState;
use crate::config::DashboardPeer;

#[derive(Debug, Deserialize)]
pub(super) struct PowerRequest {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct BulkPowerRequest {
    enabled: bool,
    #[serde(default)]
    targets: Option<Vec<String>>,
}

async fn post_peer_power(
    client: &reqwest::Client,
    peer_url: &str,
    enabled: bool,
) -> (StatusCode, serde_json::Value) {
    let url = format!("{}/api/power", peer_url.trim_end_matches('/'));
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

pub(super) async fn bot_power_proxy_handler(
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

pub(super) async fn bot_power_all_proxy_handler(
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

    let url = format!("{}{}", peer.url.trim_end_matches('/'), endpoint_path);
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

pub(super) async fn lp_reset_proxy_handler(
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

pub(super) async fn lp_mode_proxy_handler(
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

pub(super) async fn trade_reset_proxy_handler(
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

pub(super) async fn trade_mode_proxy_handler(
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

pub(super) async fn hl_mode_proxy_handler(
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
