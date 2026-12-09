use std::time::Duration;

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use crypto_trading_suite::control_operations::{control_error, valid_operation_id, ControlResponse};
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

fn peers_for_kind<'a>(state: &'a DashboardAppState, kind: &str) -> Option<&'a [DashboardPeer]> {
    match kind {
        "lp" => Some(&state.lp_peers),
        "trade" => Some(&state.trade_peers),
        "hl" => Some(&state.hl_peers),
        _ => None,
    }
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
    let Some(peer_list) = peers_for_kind(&state, &kind_lc) else {
        return control_error(StatusCode::BAD_REQUEST, format!("未知の Bot 種別: {kind}"));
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

    let mut remote_targets = Vec::new();

    if kind_lc == "lp" || kind_lc == "all" {
        for p in &state.lp_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push(("lp", p));
            }
        }
    }
    if kind_lc == "trade" || kind_lc == "all" {
        for p in &state.trade_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push(("trade", p));
            }
        }
    }
    if kind_lc == "hl" || kind_lc == "all" {
        for p in &state.hl_peers {
            if target_in_filter(&p.name, &req.targets) {
                remote_targets.push(("hl", p));
            }
        }
    }

    let enabled = req.enabled;
    let client = &state.http_client;
    let remote_futs = remote_targets.into_iter().map(|(kind, peer)| async move {
            let (status, val) = post_peer_power(client, &peer.url, enabled).await;
            serde_json::json!({
                "kind": kind,
                "peer": peer.name,
                "ok": status.is_success() && val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                "http_status": status.as_u16(),
                "status": val.get("status").cloned().unwrap_or(serde_json::Value::Null),
                "error": val.get("error").cloned().unwrap_or(serde_json::Value::Null),
            })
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

    proxy_bot_response(req_builder, &peer.name).await
}

async fn proxy_bot_response(req_builder: reqwest::RequestBuilder, peer_name: &str) -> ControlResponse {
    match req_builder.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            match resp.json::<serde_json::Value>().await {
                Ok(val) => (status, Json(val)),
                Err(_) if status == StatusCode::NOT_FOUND => control_error(
                    status,
                    format!("{peer_name} にこの操作 API または受付記録がありません"),
                ),
                Err(_) if status.is_client_error() => {
                    control_error(status, format!("{peer_name} が操作を受け付けませんでした（HTTP {status}）"))
                }
                Err(err) => control_error(
                    StatusCode::BAD_GATEWAY,
                    format!("{peer_name} の応答の解析に失敗しました: {err}"),
                ),
            }
        }
        Err(err) => control_error(
            StatusCode::BAD_GATEWAY,
            format!("{peer_name} へ接続できません: {err}"),
        ),
    }
}

async fn proxy_operation(
    state: &DashboardAppState,
    (kind, peer_name, id): (String, String, String),
    body: Option<serde_json::Value>,
) -> ControlResponse {
    if !valid_operation_id(&id) {
        return control_error(StatusCode::BAD_REQUEST, "無効な受付 ID です");
    }
    let Some(peers) = peers_for_kind(state, &kind) else {
        return control_error(StatusCode::BAD_REQUEST, format!("未知の Bot 種別: {kind}"));
    };
    let Some(peer) = peers
        .iter()
        .find(|peer| peer.name.eq_ignore_ascii_case(&peer_name))
    else {
        return control_error(StatusCode::NOT_FOUND, format!("未知の Bot: {peer_name}"));
    };
    let url = format!("{}/api/operations/{id}", peer.url.trim_end_matches('/'));
    let request = match body {
        Some(body) => state.http_client.post(url).json(&body),
        None => state.http_client.get(url),
    };
    proxy_bot_response(request.timeout(Duration::from_secs(5)), &peer.name).await
}

pub(super) async fn submit_operation_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(path): AxumPath<(String, String, String)>,
    Json(body): Json<serde_json::Value>,
) -> ControlResponse {
    proxy_operation(&state, path, Some(body)).await
}

pub(super) async fn get_operation_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(path): AxumPath<(String, String, String)>,
) -> ControlResponse {
    proxy_operation(&state, path, None).await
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

pub(super) async fn hl_ai_models_proxy_handler(
    State(state): State<DashboardAppState>,
    AxumPath(peer_name): AxumPath<String>,
) -> ControlResponse {
    let Some(peer) = state
        .hl_peers
        .iter()
        .find(|peer| peer.name.eq_ignore_ascii_case(&peer_name))
    else {
        return control_error(StatusCode::NOT_FOUND, format!("未知の Hyperliquid Bot: {peer_name}"));
    };
    let url = format!("{}/api/ai/models", peer.url.trim_end_matches('/'));
    let request = state.http_client.get(url).timeout(Duration::from_secs(10));
    proxy_bot_response(request, &peer.name).await
}
