use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy::primitives::Address;
use anyhow::anyhow;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::config::{MN_UNIVERSE_COINS, MONITORED_HL_COINS};

const HYPERLIQUID_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
const WS_PING_INTERVAL_SECS: u64 = 25;
const WS_IDLE_TIMEOUT_SECS: u64 = 65;
const WS_SEND_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, Serialize)]
pub struct HlWsTelemetry {
    pub enabled: bool,
    pub connected: bool,
    pub state: String,
    pub messages_received: u64,
    pub fill_events_received: u64,
    pub last_message_unix: Option<u64>,
    pub last_error: Option<String>,
}

impl Default for HlWsTelemetry {
    fn default() -> Self {
        Self {
            enabled: true,
            connected: false,
            state: "INITIALIZING".to_string(),
            messages_received: 0,
            fill_events_received: 0,
            last_message_unix: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum HlWsEvent {
    AllMids(HashMap<String, f64>),
    AccountOrderOrFill { summary: String },
    StatusUpdated,
}

#[derive(Clone)]
pub struct HlWsHandle {
    pub enabled_tx: watch::Sender<bool>,
    pub telemetry: Arc<RwLock<HlWsTelemetry>>,
}

impl HlWsHandle {
    pub async fn set_enabled(&self, enabled: bool) {
        {
            let mut t = self.telemetry.write().await;
            t.enabled = enabled;
            if !enabled {
                t.connected = false;
                t.state = "DISABLED".to_string();
                t.last_error = None;
            } else if !t.connected {
                t.state = "CONNECTING".to_string();
            }
        }
        let _ = self.enabled_tx.send(enabled);
    }

    pub fn is_enabled(&self) -> bool {
        *self.enabled_tx.borrow()
    }

    pub async fn snapshot(&self) -> HlWsTelemetry {
        self.telemetry.read().await.clone()
    }
}

pub fn spawn_hyperliquid_ws(
    initial_enabled: bool,
    account_address: Option<Address>,
    mut power_rx: watch::Receiver<bool>,
    event_tx: mpsc::Sender<HlWsEvent>,
) -> HlWsHandle {
    let (enabled_tx, mut enabled_rx) = watch::channel(initial_enabled);
    let telemetry = Arc::new(RwLock::new(HlWsTelemetry {
        enabled: initial_enabled,
        connected: false,
        state: if initial_enabled {
            "CONNECTING".to_string()
        } else {
            "DISABLED".to_string()
        },
        ..Default::default()
    }));

    let tracked_coins: HashSet<String> = MONITORED_HL_COINS
        .iter()
        .chain(MN_UNIVERSE_COINS.iter())
        .map(|s| (*s).to_string())
        .collect();

    let telemetry_bg = telemetry.clone();
    tokio::spawn(async move {
        let mut backoff_secs = 2u64;
        loop {
            let ws_on = *enabled_rx.borrow_and_update();
            let power_on = *power_rx.borrow_and_update();
            if !ws_on || !power_on {
                {
                    let mut t = telemetry_bg.write().await;
                    t.enabled = ws_on;
                    t.connected = false;
                    t.state = if !power_on {
                        "PAUSED".to_string()
                    } else {
                        "DISABLED".to_string()
                    };
                }
                let _ = event_tx.try_send(HlWsEvent::StatusUpdated);
                tokio::select! {
                    res = enabled_rx.changed() => {
                        if res.is_err() { break; }
                    }
                    res = power_rx.changed() => {
                        if res.is_err() { break; }
                    }
                }
                backoff_secs = 2;
                continue;
            }

            {
                let mut t = telemetry_bg.write().await;
                t.enabled = true;
                t.connected = false;
                t.state = "CONNECTING".to_string();
            }

            let session_started = Instant::now();
            match run_ws_session(
                account_address,
                &tracked_coins,
                &mut enabled_rx,
                &mut power_rx,
                &event_tx,
                &telemetry_bg,
            )
            .await
            {
                Ok(WsExitReason::DisabledOrPaused) => {
                    backoff_secs = 2;
                }
                Ok(WsExitReason::ChannelClosed) => break,
                Err(err) => {
                    if session_started.elapsed() > Duration::from_secs(60) {
                        backoff_secs = 2;
                    }
                    let err_str = format!("{err:#}");
                    warn!(error = %err_str, reconnect_in_secs = backoff_secs, "Hyperliquid WS disconnected; scheduling reconnect");
                    {
                        let mut t = telemetry_bg.write().await;
                        t.connected = false;
                        t.state = "RECONNECTING".to_string();
                        t.last_error = Some(err_str);
                    }
                    let _ = event_tx.try_send(HlWsEvent::StatusUpdated);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        res = enabled_rx.changed() => {
                            if res.is_err() { break; }
                        }
                        res = power_rx.changed() => {
                            if res.is_err() { break; }
                        }
                    }
                    backoff_secs = (backoff_secs * 2).min(45);
                }
            }
        }
    });

    HlWsHandle {
        enabled_tx,
        telemetry,
    }
}

enum WsExitReason {
    DisabledOrPaused,
    ChannelClosed,
}

async fn run_ws_session(
    account_address: Option<Address>,
    tracked_coins: &HashSet<String>,
    enabled_rx: &mut watch::Receiver<bool>,
    power_rx: &mut watch::Receiver<bool>,
    event_tx: &mpsc::Sender<HlWsEvent>,
    telemetry: &Arc<RwLock<HlWsTelemetry>>,
) -> anyhow::Result<WsExitReason> {
    let (ws_stream, _) =
        tokio::time::timeout(Duration::from_secs(12), connect_async(HYPERLIQUID_WS_URL))
            .await
            .map_err(|_| anyhow::anyhow!("WebSocket connect timeout (12s)"))??;

    let (mut write, mut read) = ws_stream.split();

    // 1. Subscribe to allMids
    let sub_mids = json!({
        "method": "subscribe",
        "subscription": { "type": "allMids" }
    });
    write.send(Message::Text(sub_mids.to_string().into())).await?;

    // 2. Subscribe to real-time account order/fill streams when address is configured
    if let Some(addr) = account_address {
        let user_hex = format!("{addr:#x}");
        let sub_orders = json!({
            "method": "subscribe",
            "subscription": { "type": "orderUpdates", "user": user_hex }
        });
        write
            .send(Message::Text(sub_orders.to_string().into()))
            .await?;

        let sub_events = json!({
            "method": "subscribe",
            "subscription": { "type": "userEvents", "user": user_hex }
        });
        write
            .send(Message::Text(sub_events.to_string().into()))
            .await?;
    }

    info!(
        url = HYPERLIQUID_WS_URL,
        account_stream = account_address.is_some(),
        "Hyperliquid WebSocket connected and subscribed"
    );

    {
        let mut t = telemetry.write().await;
        t.enabled = true;
        t.connected = true;
        t.state = "CONNECTED".to_string();
        t.last_error = None;
    }
    let _ = event_tx.try_send(HlWsEvent::StatusUpdated);

    let mut ping_tick = tokio::time::interval(Duration::from_secs(WS_PING_INTERVAL_SECS));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ping_tick.tick().await; // consume immediate first tick

    let mut last_msg_at = Instant::now();

    loop {
        tokio::select! {
            res = enabled_rx.changed() => {
                if res.is_err() {
                    let _ = write.send(Message::Close(None)).await;
                    return Ok(WsExitReason::ChannelClosed);
                }
                if !*enabled_rx.borrow_and_update() {
                    info!("Hyperliquid WebSocket disabled via dashboard toggle; closing socket");
                    let _ = write.send(Message::Close(None)).await;
                    return Ok(WsExitReason::DisabledOrPaused);
                }
            }
            res = power_rx.changed() => {
                if res.is_err() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        write.send(Message::Close(None)),
                    )
                    .await;
                    return Ok(WsExitReason::ChannelClosed);
                }
                if !*power_rx.borrow_and_update() {
                    info!("Hyperliquid bot paused; closing WebSocket");
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        write.send(Message::Close(None)),
                    )
                    .await;
                    return Ok(WsExitReason::DisabledOrPaused);
                }
            }
            _ = ping_tick.tick() => {
                if last_msg_at.elapsed() >= Duration::from_secs(WS_IDLE_TIMEOUT_SECS) {
                    anyhow::bail!("WebSocket idle timeout ({WS_IDLE_TIMEOUT_SECS}s without server message)");
                }
                let ping_msg = json!({ "method": "ping" }).to_string();
                tokio::time::timeout(
                    Duration::from_secs(WS_SEND_TIMEOUT_SECS),
                    write.send(Message::Text(ping_msg.into())),
                )
                .await
                .map_err(|_| anyhow!("WebSocket ping send timed out ({WS_SEND_TIMEOUT_SECS}s)"))??;
            }
            incoming = read.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_msg_at = Instant::now();
                        let now_unix = unix_now_secs();
                        let parsed = parse_ws_text_frame(&text, tracked_coins);
                        let is_fill_evt = matches!(parsed, Some(HlWsEvent::AccountOrderOrFill { .. }));
                        {
                            let mut t = telemetry.write().await;
                            t.messages_received = t.messages_received.saturating_add(1);
                            t.last_message_unix = Some(now_unix);
                            if is_fill_evt {
                                t.fill_events_received = t.fill_events_received.saturating_add(1);
                            }
                        }
                        if let Some(evt) = parsed {
                            match evt {
                                HlWsEvent::AllMids(_) => {
                                    // Non-blocking drop if main loop is busy; newer price supersedes older
                                    let _ = event_tx.try_send(evt);
                                }
                                HlWsEvent::AccountOrderOrFill { .. } => {
                                    if event_tx.send(evt).await.is_err() {
                                        return Ok(WsExitReason::ChannelClosed);
                                    }
                                }
                                HlWsEvent::StatusUpdated => {
                                    let _ = event_tx.try_send(evt);
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_msg_at = Instant::now();
                        {
                            let mut t = telemetry.write().await;
                            t.last_message_unix = Some(unix_now_secs());
                        }
                        tokio::time::timeout(
                            Duration::from_secs(WS_SEND_TIMEOUT_SECS),
                            write.send(Message::Pong(payload)),
                        )
                        .await
                        .map_err(|_| anyhow!("WebSocket pong send timed out ({WS_SEND_TIMEOUT_SECS}s)"))??;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_msg_at = Instant::now();
                        let mut t = telemetry.write().await;
                        t.last_message_unix = Some(unix_now_secs());
                    }
                    Some(Ok(Message::Close(frame))) => {
                        anyhow::bail!("WebSocket closed by server: {frame:?}");
                    }
                    Some(Ok(_)) => {
                        last_msg_at = Instant::now();
                        let mut t = telemetry.write().await;
                        t.last_message_unix = Some(unix_now_secs());
                    }
                    Some(Err(err)) => {
                        return Err(err.into());
                    }
                    None => {
                        anyhow::bail!("WebSocket stream ended");
                    }
                }
            }
        }
    }
}

pub fn parse_ws_text_frame(text: &str, tracked_coins: &HashSet<String>) -> Option<HlWsEvent> {
    let val: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            let snippet: String = text.chars().take(160).collect();
            warn!(error = %err, %snippet, "Failed parsing Hyperliquid WS JSON frame");
            return None;
        }
    };
    let channel = val.get("channel")?.as_str()?;

    match channel {
        "allMids" => {
            let mids_obj = val.get("data")?.get("mids")?.as_object()?;
            let mut out = HashMap::with_capacity(tracked_coins.len());
            for coin in tracked_coins {
                if let Some(px_str) = mids_obj.get(coin).and_then(|v| v.as_str()) {
                    if let Ok(px) = px_str.parse::<f64>() {
                        if px.is_finite() && px > 0.0 {
                            out.insert(coin.clone(), px);
                        }
                    }
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(HlWsEvent::AllMids(out))
            }
        }
        "orderUpdates" => {
            let arr = val.get("data")?.as_array()?;
            let mut notable: Vec<String> = Vec::new();
            for item in arr {
                let status = item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // Exclude routine user "canceled" so our own requotes/shield cancels don't trigger redundant syncs.
                if matches!(
                    status,
                    "filled"
                        | "marginCanceled"
                        | "reduceOnlyCanceled"
                        | "rejected"
                        | "minTradeNtlRejected"
                        | "perpMarginRejected"
                        | "reduceOnlyRejected"
                        | "liquidated"
                ) {
                    let coin = item
                        .get("order")
                        .and_then(|o| o.get("coin"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    let side = item
                        .get("order")
                        .and_then(|o| o.get("side"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    if status != "filled" {
                        warn!(coin, side, status, "Hyperliquid WS notable order status update");
                    }
                    notable.push(format!("{coin}:{side}:{status}"));
                }
            }
            if notable.is_empty() {
                None
            } else {
                Some(HlWsEvent::AccountOrderOrFill {
                    summary: format!("WS注文更新 ({})", notable.join(", ")),
                })
            }
        }
        "userEvents" | "user" => {
            let data = val.get("data")?;
            let fills_summary = data
                .get("fills")
                .and_then(|v| v.as_array())
                .filter(|fills| !fills.is_empty())
                .map(|fills| {
                    let coins: Vec<&str> = fills
                        .iter()
                        .filter_map(|f| f.get("coin").and_then(|v| v.as_str()))
                        .take(3)
                        .collect();
                    format!("WS約定検知 ({}件: {})", fills.len(), coins.join(","))
                });
            let has_liq = data.get("liquidation").is_some_and(|v| !v.is_null());
            if has_liq {
                warn!(
                    liquidation = ?data.get("liquidation"),
                    "Hyperliquid WS liquidation event detected"
                );
            }
            match (has_liq, fills_summary) {
                (true, Some(fs)) => Some(HlWsEvent::AccountOrderOrFill {
                    summary: format!("WS清算イベント検知 + {fs}"),
                }),
                (true, None) => Some(HlWsEvent::AccountOrderOrFill {
                    summary: "WS清算イベント検知".to_string(),
                }),
                (false, Some(fs)) => Some(HlWsEvent::AccountOrderOrFill { summary: fs }),
                (false, None) => None,
            }
        }
        "error" => {
            warn!(data = ?val.get("data"), "Hyperliquid WS error channel message");
            None
        }
        "pong" | "subscriptionResponse" => {
            debug!(channel, "Hyperliquid WS control frame");
            None
        }
        _ => None,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_mids_and_filters_universe() {
        let mut tracked = HashSet::new();
        tracked.insert("ETH".to_string());
        tracked.insert("BTC".to_string());
        let raw = r#"{"channel":"allMids","data":{"mids":{"ETH":"1625.5","BTC":"58000.0","MEME":"0.001"}}}"#;
        let evt = parse_ws_text_frame(raw, &tracked).expect("should parse allMids");
        match evt {
            HlWsEvent::AllMids(m) => {
                assert_eq!(m.len(), 2);
                assert!((m["ETH"] - 1625.5).abs() < 1e-9);
                assert!((m["BTC"] - 58000.0).abs() < 1e-9);
            }
            _ => panic!("expected AllMids"),
        }
    }

    #[test]
    fn parses_order_updates_and_user_fills() {
        let tracked = HashSet::new();
        let raw_order = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"ETH","side":"B"},"status":"filled"}]}"#;
        let evt = parse_ws_text_frame(raw_order, &tracked).expect("should parse filled order");
        assert!(matches!(evt, HlWsEvent::AccountOrderOrFill { .. }));

        let raw_open = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"ETH","side":"B"},"status":"open"}]}"#;
        assert!(parse_ws_text_frame(raw_open, &tracked).is_none());

        let raw_cancel = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"ETH","side":"B"},"status":"canceled"}]}"#;
        assert!(parse_ws_text_frame(raw_cancel, &tracked).is_none());

        let raw_margin = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"ETH","side":"B"},"status":"marginCanceled"}]}"#;
        assert!(matches!(
            parse_ws_text_frame(raw_margin, &tracked),
            Some(HlWsEvent::AccountOrderOrFill { .. })
        ));

        let raw_fill = r#"{"channel":"userEvents","data":{"fills":[{"coin":"ETH","px":"1620.0","sz":"0.04"}]}}"#;
        let evt2 = parse_ws_text_frame(raw_fill, &tracked).expect("should parse userEvents fill");
        assert!(matches!(evt2, HlWsEvent::AccountOrderOrFill { .. }));

        let raw_pong = r#"{"channel":"pong"}"#;
        assert!(parse_ws_text_frame(raw_pong, &tracked).is_none());
    }

    #[test]
    fn handles_combined_fill_with_liquidation_rejections_and_errors() {
        let tracked = HashSet::new();

        // Both fills and liquidation in same userEvents frame -> preserves liquidation signal
        let combined = r#"{"channel":"userEvents","data":{"fills":[{"coin":"HYPE","px":"20.1","sz":"1.0"}],"liquidation":{"lid":42}}}"#;
        match parse_ws_text_frame(combined, &tracked) {
            Some(HlWsEvent::AccountOrderOrFill { summary }) => {
                assert!(summary.contains("清算"));
                assert!(summary.contains("HYPE"));
            }
            _ => panic!("expected combined liquidation + fill event"),
        }

        // Rejected statuses must trigger account sync
        for status in ["rejected", "minTradeNtlRejected"] {
            let msg = format!(
                r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"HYPE","side":"B"}},"status":"{status}"}}]}}"#
            );
            match parse_ws_text_frame(&msg, &tracked) {
                Some(HlWsEvent::AccountOrderOrFill { summary }) => assert!(summary.contains(status)),
                _ => panic!("expected rejected order update for {status}"),
            }
        }

        // Error channel & malformed JSON return None gracefully
        assert!(parse_ws_text_frame(r#"{"channel":"error","data":"rate limit"}"#, &tracked).is_none());
        assert!(parse_ws_text_frame("{not-json", &tracked).is_none());
    }
}
