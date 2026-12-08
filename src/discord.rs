use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tracing::{info, warn};

const DISCORD_STATE_PATH: &str = "data/discord_notify.json";
const MONITORED_COINS: &[&str] = &["BTC", "ETH", "SOL", "DOGE", "XRP", "SUI", "HYPE"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordNotifyConfig {
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub crash_alerts_enabled: bool,
    #[serde(default = "default_true")]
    pub risk_alerts_enabled: bool,
    #[serde(default = "default_report_interval_hours")]
    pub report_interval_hours: u64,
    #[serde(default = "default_drop_15m_pct")]
    pub drop_15m_threshold_pct: f64,
    #[serde(default = "default_drop_1h_pct")]
    pub drop_1h_threshold_pct: f64,
    #[serde(default = "default_btc_lead_pct")]
    pub btc_lead_threshold_pct: f64,
}

fn default_true() -> bool {
    true
}
fn default_report_interval_hours() -> u64 {
    6
}
fn default_drop_15m_pct() -> f64 {
    1.8
}
fn default_drop_1h_pct() -> f64 {
    3.2
}
fn default_btc_lead_pct() -> f64 {
    1.2
}

impl Default for DiscordNotifyConfig {
    fn default() -> Self {
        Self {
            webhook_url: String::new(),
            enabled: true,
            crash_alerts_enabled: true,
            risk_alerts_enabled: true,
            report_interval_hours: 6,
            drop_15m_threshold_pct: 1.8,
            drop_1h_threshold_pct: 3.2,
            btc_lead_threshold_pct: 1.2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordConfigUpdateRequest {
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub clear_webhook: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub crash_alerts_enabled: Option<bool>,
    #[serde(default)]
    pub risk_alerts_enabled: Option<bool>,
    #[serde(default)]
    pub report_interval_hours: Option<u64>,
    #[serde(default)]
    pub drop_15m_threshold_pct: Option<f64>,
    #[serde(default)]
    pub drop_1h_threshold_pct: Option<f64>,
    #[serde(default)]
    pub btc_lead_threshold_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscordStatusTelemetry {
    pub configured: bool,
    pub webhook_masked: String,
    pub enabled: bool,
    pub crash_alerts_enabled: bool,
    pub risk_alerts_enabled: bool,
    pub report_interval_hours: u64,
    pub drop_15m_threshold_pct: f64,
    pub drop_1h_threshold_pct: f64,
    pub btc_lead_threshold_pct: f64,
    pub sent_count: u64,
    pub last_sent_unix: Option<u64>,
    pub last_message: String,
    pub tracked_price_samples: usize,
}

#[derive(Debug, Clone)]
pub struct AlertMessage {
    pub key: String,
    pub cooldown_secs: u64,
    pub title: String,
    pub description: String,
    pub color: u32,
    pub fields: Vec<(String, String, bool)>,
}

#[derive(Debug, Default)]
struct DiscordRuntimeState {
    config: DiscordNotifyConfig,
    price_history: HashMap<String, VecDeque<(u64, f64)>>,
    last_alert_sent: HashMap<String, u64>,
    last_dd_tier: u8,
    last_range_edge_alerted: bool,
    last_crash_shield_active: bool,
    last_squeeze_shield_active: bool,
    last_seen_auto_evacuate_unix: u64,
    last_seen_ai_committee_run_unix: u64,
    last_seen_ai_committee_error_unix: u64,
    last_breaker_tripped: bool,
    last_unhealthy_status: Option<String>,
    last_report_unix: u64,
    sent_count: u64,
    last_sent_unix: Option<u64>,
    last_message: String,
}

#[derive(Clone)]
pub struct DiscordNotifier {
    inner: Arc<RwLock<DiscordRuntimeState>>,
    http: reqwest::Client,
    state_path: PathBuf,
}

impl DiscordNotifier {
    pub fn initialize(env_webhook_url: Option<String>) -> Result<Self> {
        let state_path = PathBuf::from(DISCORD_STATE_PATH);
        let mut cfg = load_config_from_disk(&state_path).unwrap_or_default();
        if cfg.webhook_url.is_empty() {
            if let Some(url) = env_webhook_url {
                if validate_discord_webhook_url(&url).is_ok() {
                    cfg.webhook_url = url;
                }
            }
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("crypto-bot-dashboard-hub/1.0")
            .build()?;

        let msg = if cfg.webhook_url.is_empty() {
            "未設定: Discord チャンネルの Webhook URL を貼り付けて「設定を保存」してください".to_string()
        } else {
            "設定済み: 30 秒ごとに急変・危険アラートを監視中".to_string()
        };

        Ok(Self {
            inner: Arc::new(RwLock::new(DiscordRuntimeState {
                config: cfg,
                last_message: msg,
                ..Default::default()
            })),
            http,
            state_path,
        })
    }

    pub async fn status(&self) -> DiscordStatusTelemetry {
        let st = self.inner.read().await;
        let samples = st
            .price_history
            .get("BTC")
            .map(|q| q.len())
            .unwrap_or(0);
        DiscordStatusTelemetry {
            configured: !st.config.webhook_url.is_empty(),
            webhook_masked: mask_webhook_url(&st.config.webhook_url),
            enabled: st.config.enabled,
            crash_alerts_enabled: st.config.crash_alerts_enabled,
            risk_alerts_enabled: st.config.risk_alerts_enabled,
            report_interval_hours: st.config.report_interval_hours,
            drop_15m_threshold_pct: st.config.drop_15m_threshold_pct,
            drop_1h_threshold_pct: st.config.drop_1h_threshold_pct,
            btc_lead_threshold_pct: st.config.btc_lead_threshold_pct,
            sent_count: st.sent_count,
            last_sent_unix: st.last_sent_unix,
            last_message: st.last_message.clone(),
            tracked_price_samples: samples,
        }
    }

    pub async fn update_config(
        &self,
        req: DiscordConfigUpdateRequest,
    ) -> Result<DiscordStatusTelemetry, String> {
        let mut st = self.inner.write().await;
        let mut next_cfg = st.config.clone();
        if req.clear_webhook.unwrap_or(false) {
            next_cfg.webhook_url.clear();
        } else if let Some(raw_url) = req.webhook_url {
            let trimmed = raw_url.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                validate_discord_webhook_url(trimmed).map_err(|e| e.to_string())?;
                next_cfg.webhook_url = trimmed.to_string();
            }
        }
        if let Some(v) = req.enabled {
            next_cfg.enabled = v;
        }
        if let Some(v) = req.crash_alerts_enabled {
            next_cfg.crash_alerts_enabled = v;
        }
        if let Some(v) = req.risk_alerts_enabled {
            next_cfg.risk_alerts_enabled = v;
        }
        if let Some(h) = req.report_interval_hours {
            if h > 168 {
                return Err("定期レポート間隔は 0〜168 時間で指定してください".to_string());
            }
            next_cfg.report_interval_hours = h;
        }
        if let Some(v) = req.drop_15m_threshold_pct {
            if !v.is_finite() || !(0.5..=15.0).contains(&v) {
                return Err("15分急変閾値は 0.5% 〜 15.0% の範囲で指定してください".to_string());
            }
            next_cfg.drop_15m_threshold_pct = v;
        }
        if let Some(v) = req.drop_1h_threshold_pct {
            if !v.is_finite() || !(1.0..=25.0).contains(&v) {
                return Err("1時間急変閾値は 1.0% 〜 25.0% の範囲で指定してください".to_string());
            }
            next_cfg.drop_1h_threshold_pct = v;
        }
        if let Some(v) = req.btc_lead_threshold_pct {
            if !v.is_finite() || !(0.5..=10.0).contains(&v) {
                return Err("BTC先行急変閾値は 0.5% 〜 10.0% の範囲で指定してください".to_string());
            }
            next_cfg.btc_lead_threshold_pct = v;
        }
        save_config_to_disk(&self.state_path, &next_cfg)
            .map_err(|e| format!("Discord 設定の保存に失敗しました: {e}"))?;
        st.config = next_cfg;
        st.last_message = if st.config.webhook_url.is_empty() {
            "Webhook URL をクリアしました".to_string()
        } else {
            format!(
                "設定を保存しました（通知: {} / 定期レポート: {}）",
                if st.config.enabled { "ON" } else { "OFF" },
                if st.config.report_interval_hours == 0 {
                    "OFF".to_string()
                } else {
                    format!("{}時間ごと", st.config.report_interval_hours)
                }
            )
        };
        drop(st);
        Ok(self.status().await)
    }

    pub async fn send_test(&self) -> Result<DiscordStatusTelemetry, String> {
        let webhook = {
            let st = self.inner.read().await;
            if st.config.webhook_url.is_empty() {
                return Err("先に Discord Webhook URL を入力して保存してください".to_string());
            }
            st.config.webhook_url.clone()
        };
        let embed = build_embed(
            "✅ Crypto Bot Discord 通知テスト OK",
            "管理画面 (`dashboard-hub`) からの Discord Webhook 連携が正常に疎通しました。\n暴落予兆・レンジ端接近・DD警告・定期ステータス報告がこのチャンネルへ届きます。",
            0x10B981,
            vec![
                ("監視間隔".to_string(), "30秒ごと (ゼロ追加コスト)".to_string(), true),
                ("対象".to_string(), "Hyperliquid / Base LP / bitbank".to_string(), true),
            ],
        );
        self.post_webhook(&webhook, embed)
            .await
            .map_err(|e| format!("Discord 送信失敗: {e}"))?;
        {
            let mut st = self.inner.write().await;
            st.sent_count += 1;
            st.last_sent_unix = Some(unix_now_secs());
            st.last_message = "テスト通知を送信しました".to_string();
        }
        Ok(self.status().await)
    }

    pub async fn send_manual_report(&self, overview: &Value) -> Result<DiscordStatusTelemetry, String> {
        let (webhook, changes) = {
            let st = self.inner.read().await;
            if st.config.webhook_url.is_empty() {
                return Err("先に Discord Webhook URL を入力して保存してください".to_string());
            }
            let now = unix_now_secs();
            let ch = compute_price_changes_map(&st.price_history, now);
            (st.config.webhook_url.clone(), ch)
        };
        let embed = build_status_report_embed(overview, &changes, false);
        self.post_webhook(&webhook, embed)
            .await
            .map_err(|e| format!("Discord レポート送信失敗: {e}"))?;
        {
            let mut st = self.inner.write().await;
            let now = unix_now_secs();
            st.sent_count += 1;
            st.last_sent_unix = Some(now);
            st.last_report_unix = now;
            st.last_message = "手動ステータスレポートを送信しました".to_string();
        }
        Ok(self.status().await)
    }

    /// Evaluates one monitoring tick (called every ~30s by dashboard-hub background task).
    pub async fn evaluate_overview_tick(&self, overview: &Value) {
        let now = unix_now_secs();
        let (webhook, alerts, send_periodic, changes) = {
            let mut st = self.inner.write().await;
            record_overview_prices(&mut st.price_history, overview, now);

            if !st.config.enabled || st.config.webhook_url.is_empty() {
                return;
            }
            let changes = compute_price_changes_map(&st.price_history, now);
            let mut alerts = Vec::new();
            if st.config.crash_alerts_enabled {
                collect_crash_alerts(&st.config, overview, &changes, &mut alerts);
            }
            if st.config.risk_alerts_enabled {
                collect_risk_alerts(&mut st, overview, now, &mut alerts);
            }

            // Apply per-key cooldown filter (cooldown timestamp committed only after webhook succeeds)
            let mut due_alerts = Vec::new();
            for alert in alerts {
                let last = st.last_alert_sent.get(&alert.key).copied().unwrap_or(0);
                if now.saturating_sub(last) >= alert.cooldown_secs {
                    due_alerts.push(alert);
                }
            }

            // Periodic report schedule (last_report_unix advances on delivery success)
            let interval_secs = st.config.report_interval_hours.saturating_mul(3600);
            let send_periodic = if interval_secs == 0 {
                false
            } else if st.last_report_unix == 0 {
                // Avoid sending a report immediately at container restart; start timer from now
                st.last_report_unix = now;
                false
            } else {
                now.saturating_sub(st.last_report_unix) >= interval_secs
            };

            (st.config.webhook_url.clone(), due_alerts, send_periodic, changes)
        };

        for alert in alerts {
            let embed = build_embed(&alert.title, &alert.description, alert.color, alert.fields);
            match self.post_webhook(&webhook, embed).await {
                Ok(()) => {
                    info!(alert_key = %alert.key, "Sent Discord alert");
                    let sent_now = unix_now_secs();
                    let mut st = self.inner.write().await;
                    st.last_alert_sent.insert(alert.key, sent_now);
                    st.sent_count += 1;
                    st.last_sent_unix = Some(sent_now);
                    st.last_message = format!("アラート送信: {}", alert.title);
                }
                Err(err) => {
                    warn!(alert_key = %alert.key, error = %err, "Failed sending Discord alert");
                    let mut st = self.inner.write().await;
                    st.last_message = format!("送信エラー: {err}");
                }
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }

        if send_periodic {
            let embed = build_status_report_embed(overview, &changes, true);
            match self.post_webhook(&webhook, embed).await {
                Ok(()) => {
                    info!("Sent periodic Discord status report");
                    let sent_now = unix_now_secs();
                    let mut st = self.inner.write().await;
                    st.sent_count += 1;
                    st.last_sent_unix = Some(sent_now);
                    st.last_report_unix = sent_now;
                    st.last_message = "定期ステータスレポートを送信しました".to_string();
                }
                Err(err) => {
                    warn!(error = %err, "Failed sending periodic Discord report");
                    let mut st = self.inner.write().await;
                    st.last_message = format!("定期レポート送信エラー: {err}");
                }
            }
        }
    }

    async fn post_webhook(&self, webhook_url: &str, embed: Value) -> Result<()> {
        validate_discord_webhook_url(webhook_url)?;
        let payload = json!({
            "username": "Crypto Bot 監視アラート",
            "embeds": [embed],
        });
        let resp = self
            .http
            .post(webhook_url)
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("HTTP {} {}", status.as_u16(), body.chars().take(160).collect::<String>()));
        }
        Ok(())
    }
}

pub fn validate_discord_webhook_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    let base = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let rest = base
        .strip_prefix("https://discord.com/api/webhooks/")
        .or_else(|| base.strip_prefix("https://discordapp.com/api/webhooks/"))
        .or_else(|| base.strip_prefix("https://ptb.discord.com/api/webhooks/"))
        .or_else(|| base.strip_prefix("https://canary.discord.com/api/webhooks/"));
    let valid_segments = rest.is_some_and(|r| {
        let mut segs = r.split('/');
        matches!(
            (segs.next(), segs.next(), segs.next()),
            (Some(id), Some(tok), None) if !id.is_empty() && !tok.is_empty()
        )
    });
    if !valid_segments || trimmed.len() < 55 || trimmed.contains(char::is_whitespace) {
        return Err(anyhow!(
            "Discord 公式の Webhook URL (https://discord.com/api/webhooks/...) を入力してください"
        ));
    }
    Ok(())
}

pub fn mask_webhook_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let segs: Vec<&str> = base.split('/').collect();
    if let Some(wh_idx) = segs.iter().rposition(|&s| s == "webhooks") {
        if wh_idx + 2 < segs.len() {
            let id = segs[wh_idx + 1];
            let token = segs[wh_idx + 2];
            if !id.is_empty() && !token.is_empty() {
                let suffix: String = if token.chars().count() >= 12 {
                    token
                        .chars()
                        .rev()
                        .take(4)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect()
                } else {
                    String::new()
                };
                return format!("https://discord.com/api/webhooks/{id}/****{suffix}");
            }
        }
    }
    "設定済み (マスク)".to_string()
}

fn load_config_from_disk(path: &Path) -> Result<DiscordNotifyConfig> {
    let raw = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

fn save_config_to_disk(path: &Path, cfg: &DiscordNotifyConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(cfg)?;
    let tmp = path.with_extension("json.tmp");
    let write_atomic = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_atomic.is_err() {
        fs::write(path, &json)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

fn record_overview_prices(
    history: &mut HashMap<String, VecDeque<(u64, f64)>>,
    overview: &Value,
    now: u64,
) {
    let Some(markets) = overview.pointer("/hl_bots/0/markets").and_then(|v| v.as_array()) else {
        return;
    };
    for m in markets {
        let Some(coin) = m.get("coin").and_then(|v| v.as_str()) else {
            continue;
        };
        if !MONITORED_COINS.contains(&coin) {
            continue;
        }
        let px = m.get("mark_px").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if !px.is_finite() || px <= 0.0 {
            continue;
        }
        let ring = history
            .entry(coin.to_string())
            .or_insert_with(|| VecDeque::with_capacity(470));
        ring.push_back((now, px));
        // Keep ~76 minutes of 10s samples
        while ring.len() > 460 {
            ring.pop_front();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CoinPriceChange {
    latest_px: f64,
    chg_15m_pct: Option<f64>,
    chg_1h_pct: Option<f64>,
}

fn compute_price_changes_map(
    history: &HashMap<String, VecDeque<(u64, f64)>>,
    now: u64,
) -> HashMap<String, CoinPriceChange> {
    let mut out = HashMap::new();
    for (coin, ring) in history {
        let Some(&(_, latest_px)) = ring.back() else {
            continue;
        };
        let chg_15m = pct_change_over(ring, now, 900, 300);
        let chg_1h = pct_change_over(ring, now, 3600, 1800);
        out.insert(
            coin.clone(),
            CoinPriceChange {
                latest_px,
                chg_15m_pct: chg_15m,
                chg_1h_pct: chg_1h,
            },
        );
    }
    out
}

fn pct_change_over(
    ring: &VecDeque<(u64, f64)>,
    now: u64,
    target_age_secs: u64,
    min_age_secs: u64,
) -> Option<f64> {
    let &(_, latest_px) = ring.back()?;
    if latest_px <= 0.0 {
        return None;
    }
    let target_ts = now.saturating_sub(target_age_secs);
    let mut best: Option<(u64, f64)> = None;
    for &(ts, px) in ring {
        if px <= 0.0 || now.saturating_sub(ts) < min_age_secs {
            continue;
        }
        match best {
            None => best = Some((ts, px)),
            Some((prev_ts, _)) => {
                if ts.abs_diff(target_ts) < prev_ts.abs_diff(target_ts) {
                    best = Some((ts, px));
                }
            }
        }
    }
    let (_, old_px) = best?;
    Some(((latest_px - old_px) / old_px) * 100.0)
}

fn collect_crash_alerts(
    cfg: &DiscordNotifyConfig,
    overview: &Value,
    changes: &HashMap<String, CoinPriceChange>,
    out: &mut Vec<AlertMessage>,
) {
    let hl_live = overview.pointer("/hl_bots/0/live");
    let active_sym = hl_live
        .and_then(|l| l.get("selected_symbol"))
        .and_then(|v| v.as_str())
        .unwrap_or("ETH");
    let hl_mode = hl_live
        .and_then(|l| l.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("DRY_RUN");
    let open_buys = hl_live.and_then(|l| l.get("open_buy_orders")).and_then(|v| v.as_u64()).unwrap_or(0);
    let open_sells = hl_live.and_then(|l| l.get("open_sell_orders")).and_then(|v| v.as_u64()).unwrap_or(0);

    // 1. BTC leading sharp drop/pump warning
    if let Some(btc) = changes.get("BTC") {
        if let Some(c15) = btc.chg_15m_pct {
            if c15 <= -cfg.btc_lead_threshold_pct {
                out.push(AlertMessage {
                    key: "btc_lead_drop".to_string(),
                    cooldown_secs: 1800,
                    title: format!("⚠️ BTC 先行急落検知 ({c15:+.2}% / 15分)"),
                    description: format!(
                        "先行指標の BTC が急落しています（現在 **${:.0}**）。\n運用中の **{}** にも連れ安が波及しやすいためご注意ください。",
                        btc.latest_px, active_sym
                    ),
                    color: 0xF59E0B,
                    fields: vec![
                        ("BTC 現在価格".to_string(), format!("${:.0} ({c15:+.2}%)", btc.latest_px), true),
                        ("HL 稼働状態".to_string(), format!("{hl_mode} | {active_sym} (買{open_buys}・売{open_sells})"), true),
                    ],
                });
            }
        }
    }

    // 2. Active coin 15m & 1h sharp move alert
    if let Some(act) = changes.get(active_sym) {
        if let Some(c15) = act.chg_15m_pct {
            if c15.abs() >= cfg.drop_15m_threshold_pct {
                let is_drop = c15 < 0.0;
                out.push(AlertMessage {
                    key: format!("active_15m_{}", if is_drop { "drop" } else { "pump" }),
                    cooldown_secs: 1800,
                    title: format!(
                        "{} {} 急{} ({c15:+.2}% / 15分)",
                        if is_drop { "🚨" } else { "📈" },
                        active_sym,
                        if is_drop { "落" } else { "騰" }
                    ),
                    description: format!(
                        "**{active_sym}** が直近 15 分で **{c15:+.2}%** 動きました（現在 **${:.2}**）。\n狭めグリッド稼働中の場合はレンジ外れ・標準幅切替や停止の判断目安にしてください。",
                        act.latest_px
                    ),
                    color: if is_drop { 0xEF4444 } else { 0x38BDF8 },
                    fields: vec![
                        (format!("{active_sym} 価格"), format!("${:.2}", act.latest_px), true),
                        ("HL 注文網".to_string(), format!("{hl_mode} | 買{open_buys}・売{open_sells}"), true),
                    ],
                });
            }
        }
        if let Some(c1h) = act.chg_1h_pct {
            if c1h.abs() >= cfg.drop_1h_threshold_pct {
                let is_drop = c1h < 0.0;
                out.push(AlertMessage {
                    key: format!("active_1h_{}", if is_drop { "drop" } else { "pump" }),
                    cooldown_secs: 3600,
                    title: format!(
                        "{} {} 1時間大変動 ({c1h:+.2}% / 1時間)",
                        if is_drop { "🔥" } else { "🚀" },
                        active_sym
                    ),
                    description: format!(
                        "**{active_sym}** が 1 時間で **{c1h:+.2}%** 変動しています（現在 **${:.2}**）。トレンド相場へ移行している可能性があります。",
                        act.latest_px
                    ),
                    color: if is_drop { 0xDC2626 } else { 0x2563EB },
                    fields: vec![
                        (format!("{active_sym} 1h変化"), format!("{c1h:+.2}%"), true),
                        ("HL 状態".to_string(), format!("{hl_mode} | 買{open_buys}・売{open_sells}"), true),
                    ],
                });
            }
        }
    }

    // 3. Broad market sell-off (5+ of 7 coins dropping >= 1.0% in 15m)
    let mut dropping = Vec::new();
    for &coin in MONITORED_COINS {
        if let Some(ch) = changes.get(coin) {
            if let Some(c15) = ch.chg_15m_pct {
                if c15 <= -1.0 {
                    dropping.push(format!("{coin} {c15:+.1}%"));
                }
            }
        }
    }
    if dropping.len() >= 5 {
        out.push(AlertMessage {
            key: "broad_market_selloff".to_string(),
            cooldown_secs: 2400,
            title: format!("🚨 仮想通貨全面安を検知 ({}/7 銘柄が 15分で -1%超)", dropping.len()),
            description: "市場全体で一斉に売りが強まっています。グリッド逆張りの含み損拡大・自動損切り発動に注意してください。".to_string(),
            color: 0xDC2626,
            fields: vec![
                ("急落銘柄 (15分)".to_string(), dropping.join(" / "), false),
            ],
        });
    }
}

fn collect_risk_alerts(
    st: &mut DiscordRuntimeState,
    overview: &Value,
    now_unix: u64,
    out: &mut Vec<AlertMessage>,
) {
    let Some(hl) = overview.pointer("/hl_bots/0") else {
        return;
    };
    let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("UNKNOWN");
    let Some(live) = hl.get("live") else {
        return;
    };
    let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
    let sym = live.get("selected_symbol").and_then(|v| v.as_str()).unwrap_or("ETH");
    let strat = live.get("strategy_mode").and_then(|v| v.as_str()).unwrap_or("grid");
    let eq = live.get("account_value_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let dd = live.get("current_drawdown_pct").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let sl = live.get("stop_loss_pct").and_then(|v| v.as_f64()).unwrap_or(12.0);
    let tripped = live
        .get("circuit_breaker_tripped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reason = live
        .get("circuit_breaker_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("安全上限到達");

    // 1. Circuit breaker tripped (critical)
    if tripped && !st.last_breaker_tripped {
        out.push(AlertMessage {
            key: "hl_breaker_tripped".to_string(),
            cooldown_secs: 300,
            title: "🛑 Hyperliquid サーキットブレーカー発動（全決済停止）".to_string(),
            description: format!("安全装置が発動し、全注文取消・全ポジション決済のうえ停止しました。\n理由: **{reason}**"),
            color: 0xDC2626,
            fields: vec![
                ("口座評価額".to_string(), format!("${eq:.2}"), true),
                ("現在 DD".to_string(), format!("-{dd:.2}%"), true),
            ],
        });
    }
    st.last_breaker_tripped = tripped;

    // 1b. Auto-evacuation to USDC (CloseAndWait volatile action) — fires even though mode switched to DRY_RUN
    let evac_ts = live
        .get("last_auto_evacuate_unix")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if evac_ts > 0 && evac_ts != st.last_seen_auto_evacuate_unix {
        st.last_seen_auto_evacuate_unix = evac_ts;
        if now_unix.saturating_sub(evac_ts) <= 300 {
            let evac_reason = live
                .get("last_auto_evacuate_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("急変検知");
            out.push(AlertMessage {
                key: "hl_auto_evacuate_usdc".to_string(),
                cooldown_secs: 300,
                title: format!("🛡️ {sym} 急変退避完了（全決済・USDC待機）"),
                description: format!(
                    "急変時設定「**全決済して USDC 退避**」が作動し、全注文取消・全ポジション決済のうえ `DRY_RUN` へ安全停止しました。\n理由: **{evac_reason}**"
                ),
                color: 0xF97316,
                fields: vec![
                    ("口座評価額".to_string(), format!("${eq:.2}"), true),
                    ("現在モード".to_string(), mode.to_string(), true),
                ],
            });
        }
    }

    // 2. Unhealthy status (STALE / RECONNECTING) while LIVE
    if mode == "LIVE" && matches!(status, "STALE" | "RECONNECTING") {
        if st.last_unhealthy_status.as_deref() != Some(status) {
            out.push(AlertMessage {
                key: format!("hl_status_{status}"),
                cooldown_secs: 900,
                title: format!("⚠️ Hyperliquid Bot 接続異常 ({status})"),
                description: "API 通信の遅延または再接続が発生しています。管理画面または Docker ログを確認してください。".to_string(),
                color: 0xF97316,
                fields: vec![
                    ("ステータス".to_string(), status.to_string(), true),
                    ("評価額".to_string(), format!("${eq:.2}"), true),
                ],
            });
            st.last_unhealthy_status = Some(status.to_string());
        }
    } else if status == "HEALTHY" && st.last_unhealthy_status.is_some() {
        out.push(AlertMessage {
            key: "hl_status_recovered".to_string(),
            cooldown_secs: 300,
            title: "✅ Hyperliquid Bot 正常復帰 (HEALTHY)".to_string(),
            description: "API 接続が正常に回復しました。".to_string(),
            color: 0x10B981,
            fields: vec![("評価額".to_string(), format!("${eq:.2}"), true)],
        });
        st.last_unhealthy_status = None;
    }

    // 2b. AI Committee debate completion & fail-closed API error alerts (even in DRY_RUN proposal mode)
    if let Some(ai) = live.get("ai_committee") {
        let ai_run_ts = ai
            .get("last_run_unix")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if ai_run_ts > 0 && ai_run_ts != st.last_seen_ai_committee_run_unix {
            if let Some(latest) = ai.get("latest_run") {
                if latest.get("run_unix").and_then(|v| v.as_u64()).unwrap_or(0) == ai_run_ts {
                    st.last_seen_ai_committee_run_unix = ai_run_ts;
                    if now_unix.saturating_sub(ai_run_ts) <= 600 {
                        let final_v = latest
                            .pointer("/guard/final_verdict")
                            .and_then(|v| v.as_str())
                            .unwrap_or("NO_GO");
                        let judge_v = latest
                            .pointer("/judge/verdict")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-");
                        let plan = latest
                            .pointer("/guard/adopted_plan")
                            .and_then(|v| v.as_str())
                            .unwrap_or("cash_wait");
                        let coin = latest
                            .pointer("/guard/adopted_symbol")
                            .and_then(|v| v.as_str())
                            .unwrap_or("SOL");
                        let cal_conf = latest
                            .pointer("/guard/calibrated_confidence")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let thesis = latest
                            .pointer("/judge/thesis")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let note = latest
                            .get("execution_note")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let cost_usd = latest
                            .pointer("/usage/estimated_cost_usd")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let color = match final_v {
                            "GO" => 0x10B981,
                            "GO_SMALLER" => 0xF59E0B,
                            _ => 0x64748B,
                        };
                        out.push(AlertMessage {
                            key: format!("ai_committee_run_{ai_run_ts}"),
                            cooldown_secs: 60,
                            title: format!("🧠 AI 議論判定: {final_v} → {plan} ({coin})"),
                            description: format!(
                                "**根拠**: {}\n**結果**: {note}",
                                thesis.chars().take(180).collect::<String>()
                            ),
                            color,
                            fields: vec![
                                ("Judge / 校正確信度".to_string(), format!("{judge_v} / {cal_conf:.1}%"), true),
                                ("実行ステータス".to_string(), note.to_string(), true),
                                ("推定 API コスト".to_string(), format!("${cost_usd:.5}"), true),
                            ],
                        });
                    }
                }
            }
        }
        let ai_err_ts = ai
            .get("last_error_unix")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if ai_err_ts > 0 && ai_err_ts != st.last_seen_ai_committee_error_unix {
            st.last_seen_ai_committee_error_unix = ai_err_ts;
            if now_unix.saturating_sub(ai_err_ts) <= 300 {
                let err_msg = ai
                    .get("last_error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Gemini API error");
                out.push(AlertMessage {
                    key: format!("ai_committee_err_{ai_err_ts}"),
                    cooldown_secs: 300,
                    title: "⚠️ AI 議論 Fail-Closed（現状維持）".to_string(),
                    description: format!(
                        "Gemini 議論中にエラーが発生したため切替せず既存建玉・設定を維持しました。\n内容: `{err_msg}`"
                    ),
                    color: 0xF97316,
                    fields: vec![("現在モード".to_string(), mode.to_string(), true)],
                });
            }
        }
    }

    if mode != "LIVE" {
        st.last_dd_tier = 0;
        st.last_range_edge_alerted = false;
        return;
    }

    // 3. Drawdown step warnings (-5%, -8%, -10%)
    let tier = if dd >= 10.0 {
        3
    } else if dd >= 8.0 {
        2
    } else if dd >= 5.0 {
        1
    } else {
        0
    };
    if tier > st.last_dd_tier {
        let (icon, label, color) = match tier {
            3 => ("🚨", "緊急警告 (-10%超)", 0xDC2626),
            2 => ("⚠️", "警戒 (-8%超)", 0xF97316),
            _ => ("⚡", "注意 (-5%超)", 0xF59E0B),
        };
        out.push(AlertMessage {
            key: format!("hl_dd_tier_{tier}"),
            cooldown_secs: 1800,
            title: format!("{icon} Hyperliquid ドローダウン{label}"),
            description: format!(
                "ピーク資産から **-{dd:.2}%** 下落しています（自動損切りライン: **-{sl:.0}%** まで残り {:.1}%）。",
                (sl - dd).max(0.0)
            ),
            color,
            fields: vec![
                ("口座評価額".to_string(), format!("${eq:.2}"), true),
                ("対象".to_string(), format!("{sym} ({strat})"), true),
            ],
        });
    }
    if dd < 3.5 {
        st.last_dd_tier = 0;
    } else if tier > st.last_dd_tier {
        st.last_dd_tier = tier;
    }

    // 3b. Crash-Buy-Pause Shield activation alert (during LIVE)
    let crash_shield_active = live
        .get("crash_shield_active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if crash_shield_active && !st.last_crash_shield_active {
        let cs_reason = live
            .get("crash_shield_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("急落検知");
        let regime_id = live
            .get("regime_id")
            .and_then(|v| v.as_str())
            .unwrap_or("VOLATILE_CRASH");
        let vol_action = live
            .get("volatile_action_label")
            .and_then(|v| v.as_str())
            .unwrap_or("防御 MM へ移行 (推奨)");
        let ar_on = live
            .get("auto_regime_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(AlertMessage {
            key: "hl_crash_shield_active".to_string(),
            cooldown_secs: 1800,
            title: format!("🛡️ {sym} 急落買停止ガード発動（新規買いを一時停止）"),
            description: format!(
                "急落を検知したため、**買い指値のみ一時停止し、上の売り利確は維持**しています（理由: {cs_reason}）。"
            ),
            color: 0xF97316,
            fields: vec![
                ("評価額 / DD".to_string(), format!("${eq:.2} (-{dd:.1}%)"), true),
                ("相場レジーム".to_string(), regime_id.to_string(), true),
                (
                    "急変時アクション".to_string(),
                    if ar_on {
                        vol_action.to_string()
                    } else {
                        "片側停止のみ (自動切替OFF)".to_string()
                    },
                    false,
                ),
            ],
        });
    }
    st.last_crash_shield_active = crash_shield_active;

    // 3c. Upward Squeeze-Sell-Pause Shield activation alert (during LIVE)
    let squeeze_shield_active = live
        .get("squeeze_shield_active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if squeeze_shield_active && !st.last_squeeze_shield_active {
        let sq_reason = live
            .get("squeeze_shield_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("急反発検知");
        let regime_id = live
            .get("regime_id")
            .and_then(|v| v.as_str())
            .unwrap_or("VOLATILE_CRASH");
        let vol_action = live
            .get("volatile_action_label")
            .and_then(|v| v.as_str())
            .unwrap_or("防御 MM へ移行 (推奨)");
        let ar_on = live
            .get("auto_regime_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(AlertMessage {
            key: "hl_squeeze_shield_active".to_string(),
            cooldown_secs: 1800,
            title: format!("🛡️ {sym} 急騰売停止ガード発動（新規売りを一時停止）"),
            description: format!(
                "急反発・踏み上げを検知したため、**新規の売り指値のみ一時停止**しています（理由: {sq_reason}）。"
            ),
            color: 0xF59E0B,
            fields: vec![
                ("評価額 / DD".to_string(), format!("${eq:.2} (-{dd:.1}%)"), true),
                ("相場レジーム".to_string(), regime_id.to_string(), true),
                (
                    "急変時アクション".to_string(),
                    if ar_on {
                        vol_action.to_string()
                    } else {
                        "片側停止のみ (自動切替OFF)".to_string()
                    },
                    false,
                ),
            ],
        });
    }
    st.last_squeeze_shield_active = squeeze_shield_active;

    // 4. Grid range edge warning (only 0 or 1 buy/sell orders remaining; ignore intentional buy/sell pause)
    if strat == "grid" {
        let buys = live.get("open_buy_orders").and_then(|v| v.as_u64()).unwrap_or(0);
        let sells = live.get("open_sell_orders").and_then(|v| v.as_u64()).unwrap_or(0);
        let total = buys + sells;
        let low_edge = buys <= 1 && !crash_shield_active;
        let high_edge = sells <= 1 && !squeeze_shield_active;
        let at_edge = total >= 4 && (low_edge || high_edge);
        if at_edge && !st.last_range_edge_alerted {
            let side_msg = if buys <= 1 {
                "下限（買い残り 1 本以下）"
            } else {
                "上限（売り残り 1 本以下）"
            };
            let lo = live.get("grid_lower_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let hi = live.get("grid_upper_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            out.push(AlertMessage {
                key: "hl_grid_range_edge".to_string(),
                cooldown_secs: 3600,
                title: format!("📏 {sym} グリッドがレンジ{side_msg}へ接近"),
                description: format!(
                    "注文網が **買 {buys}本 / 売 {sells}本** まで偏っています。まもなくレンジ端（`${lo:.2}〜${hi:.2}`）に到達します。"
                ),
                color: 0xF59E0B,
                fields: vec![
                    ("評価額 / DD".to_string(), format!("${eq:.2} (-{dd:.1}%)"), true),
                    ("設定レンジ".to_string(), format!("${lo:.2} 〜 ${hi:.2}"), true),
                ],
            });
        }
        st.last_range_edge_alerted = at_edge;
    }
}

fn build_status_report_embed(
    overview: &Value,
    changes: &HashMap<String, CoinPriceChange>,
    is_periodic: bool,
) -> Value {
    let jpy_rate = overview
        .pointer("/lp_bots/0/usd_jpy_rate")
        .and_then(|v| v.as_f64())
        .filter(|r| *r > 50.0)
        .unwrap_or(160.0);

    let mut fields: Vec<(String, String, bool)> = Vec::new();
    let mut color = 0x38BDF8u32;

    if let Some(hl) = overview.pointer("/hl_bots/0") {
        let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("-");
        if let Some(live) = hl.get("live") {
            let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
            let sym = live.get("selected_symbol").and_then(|v| v.as_str()).unwrap_or("ETH");
            let lev = live.get("leverage").and_then(|v| v.as_u64()).unwrap_or(3);
            let strat_label = live
                .get("strategy_label")
                .and_then(|v| v.as_str())
                .unwrap_or("グリッド");
            let eq = live.get("account_value_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let init_eq = live.get("initial_equity_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let fills = live.get("live_fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let realized = live
                .get("live_realized_pnl_usd")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let dd = live
                .get("current_drawdown_pct")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let buys = live.get("open_buy_orders").and_then(|v| v.as_u64()).unwrap_or(0);
            let sells = live.get("open_sell_orders").and_then(|v| v.as_u64()).unwrap_or(0);

            let diff_str = if init_eq > 0.0 {
                let d = eq - init_eq;
                let pct = (d / init_eq) * 100.0;
                if d >= 0.0 {
                    color = 0x10B981;
                } else if dd >= 5.0 {
                    color = 0xF59E0B;
                }
                format!("{:+.2}$ ({:+.2}% / {:+.0}円)", d, pct, d * jpy_rate)
            } else {
                "-".to_string()
            };

            let pos_str = live
                .get("open_positions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    if arr.is_empty() {
                        "なし".to_string()
                    } else {
                        arr.iter()
                            .filter_map(|p| {
                                let c = p.get("coin")?.as_str()?;
                                let szi = p.get("szi")?.as_f64()?;
                                let upnl = p.get("unrealized_pnl_usd")?.as_f64()?;
                                Some(format!(
                                    "{c} {} {:.3} ({upnl:+.2}$)",
                                    if szi >= 0.0 { "L" } else { "S" },
                                    szi.abs()
                                ))
                            })
                            .collect::<Vec<_>>()
                            .join(" / ")
                    }
                })
                .unwrap_or_else(|| "なし".to_string());

            let ws_state = live
                .pointer("/ws/state")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let shield_str = if !live
                .get("crash_shield_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
                && !live
                    .get("squeeze_shield_enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
            {
                "OFF"
            } else if live
                .get("crash_shield_active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "急落買停止中"
            } else if live
                .get("squeeze_shield_active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "急騰売停止中"
            } else {
                "上下監視中"
            };
            let regime_id = live
                .get("regime_id")
                .and_then(|v| v.as_str())
                .unwrap_or("-");

            fields.push((
                format!("⚡ Hyperliquid ({mode} / {status})"),
                format!(
                    "設定: **{sym} {lev}x** ({strat_label})\n評価額: **${eq:.2}** (約 {:.0}円)\n開始比: **{diff_str}** | DD: -{dd:.2}%\n注文網: 買{buys}・売{sells} | 約定 {fills}回 (確定 {realized:+.2}$)\n防御: WS={ws_state} / 買停止={shield_str} / レジーム={regime_id}\n建玉: {pos_str}",
                    eq * jpy_rate
                ),
                false,
            ));
        }

        // Market snapshot (BTC / ETH / SOL)
        if let Some(markets) = hl.get("markets").and_then(|v| v.as_array()) {
            let mut m_lines = Vec::new();
            for target in ["BTC", "ETH", "SOL"] {
                if let Some(m) = markets.iter().find(|x| x.get("coin").and_then(|c| c.as_str()) == Some(target)) {
                    let px = m.get("mark_px").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let fr = m.get("funding_apr_pct").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let chg_txt = changes
                        .get(target)
                        .and_then(|c| c.chg_1h_pct.or(c.chg_15m_pct))
                        .map(|p| format!(" ({p:+.2}%)"))
                        .unwrap_or_default();
                    m_lines.push(format!("**{target}**: ${px:.2}{chg_txt} | FR {fr:+.1}%"));
                }
            }
            if !m_lines.is_empty() {
                fields.push(("📈 主要相場スナップ".to_string(), m_lines.join("\n"), false));
            }
        }

        // Parallel multi-lane paper simulator summary (cap to 8 lines for Discord 1024-char field limit)
        if let Some(lanes) = hl.pointer("/sim/lanes").and_then(|v| v.as_array()) {
            let total_lanes = lanes.len();
            let mut lines: Vec<String> = lanes
                .iter()
                .take(8)
                .filter_map(|l| {
                    let name = l.get("name")?.as_str()?;
                    let pnl = l.get("pnl_usd")?.as_f64()?;
                    let pct = l.get("pnl_pct")?.as_f64()?;
                    let fills = l.get("fills_count")?.as_u64()?;
                    Some(format!("{name}: **{pnl:+.2}$ ({pct:+.2}%)** [{fills}回]"))
                })
                .collect();
            if total_lanes > 8 {
                lines.push(format!("…他 {} レーン稼働中", total_lanes - 8));
            }
            if !lines.is_empty() {
                fields.push((
                    format!("🧪 仮想シミュレーター ({total_lanes}レーン稼働中)"),
                    lines.join("\n"),
                    false,
                ));
            }
        }
    }

    // Include LP / bitbank only if LIVE
    if let Some(lp_live) = overview.pointer("/lp_bots/0/live") {
        if lp_live.get("mode").and_then(|v| v.as_str()) == Some("LIVE") {
            let pos = lp_live.get("position_value_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let fee = lp_live.get("uncollected_fees_usd").and_then(|v| v.as_f64()).unwrap_or(0.0);
            fields.push((
                "💧 Base LP (LIVE)".to_string(),
                format!("LP ${pos:.2} | 未回収手数料 ${fee:.4}"),
                true,
            ));
        }
    }
    if let Some(tr_live) = overview.pointer("/trade_bots/0/live") {
        if tr_live.get("mode").and_then(|v| v.as_str()) == Some("LIVE") {
            let eq = tr_live.get("account_pair_equity_jpy").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let pnl = tr_live.get("live_realized_pnl_jpy").and_then(|v| v.as_f64()).unwrap_or(0.0);
            fields.push((
                "🏦 bitbank 現物 (LIVE)".to_string(),
                format!("評価 {:.0}円 | 確定 {pnl:+.0}円", eq),
                true,
            ));
        }
    }

    build_embed(
        if is_periodic {
            "📊 Crypto Bot 定期ステータスレポート"
        } else {
            "📊 Crypto Bot 現在の稼働ステータス"
        },
        "統合管理ダッシュボード (`http://localhost:18080`) からの最新サマリーです。",
        color,
        fields,
    )
}

fn build_embed(
    title: &str,
    description: &str,
    color: u32,
    fields: Vec<(String, String, bool)>,
) -> Value {
    let field_vals: Vec<Value> = fields
        .into_iter()
        .map(|(name, value, inline)| {
            json!({
                "name": name,
                "value": value,
                "inline": inline,
            })
        })
        .collect();
    json!({
        "title": title,
        "description": description,
        "color": color,
        "fields": field_vals,
    })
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
    fn validates_and_masks_discord_webhook_urls_strictly() {
        let valid = "https://discord.com/api/webhooks/123456789012345678/abcdefghijklmnopqrstuvwxyz123456";
        assert!(validate_discord_webhook_url(valid).is_ok());
        let masked = mask_webhook_url(valid);
        assert!(masked.contains("123456789012345678"));
        assert!(masked.ends_with("****3456"));
        assert!(!masked.contains("abcdefgh"));

        // Reject SSRF / non-Discord URLs
        assert!(validate_discord_webhook_url("http://127.0.0.1:18080/api/overview").is_err());
        assert!(validate_discord_webhook_url("https://example.com/webhooks/123").is_err());
    }

    #[test]
    fn detects_crash_selloff_and_range_edge_alerts() {
        let cfg = DiscordNotifyConfig::default();
        let mut history: HashMap<String, VecDeque<(u64, f64)>> = HashMap::new();
        let t0 = 1_700_000_000u64;
        let t1 = t0 + 900;
        for &c in MONITORED_COINS {
            let mut q = VecDeque::new();
            q.push_back((t0, 100.0));
            // Broad -2.2% drop across all 7 coins in 15m
            q.push_back((t1, 97.8));
            history.insert(c.to_string(), q);
        }
        let changes = compute_price_changes_map(&history, t1);
        let overview = json!({
            "hl_bots": [{
                "status": "HEALTHY",
                "live": {
                    "mode": "LIVE",
                    "strategy_mode": "grid",
                    "selected_symbol": "ETH",
                    "account_value_usd": 190.0,
                    "current_drawdown_pct": 6.4,
                    "stop_loss_pct": 12.0,
                    "open_buy_orders": 1,
                    "open_sell_orders": 9,
                    "grid_lower_usd": 1544.0,
                    "grid_upper_usd": 1777.0,
                    "circuit_breaker_tripped": false
                }
            }]
        });

        let mut crash_alerts = Vec::new();
        collect_crash_alerts(&cfg, &overview, &changes, &mut crash_alerts);
        assert!(crash_alerts.iter().any(|a| a.key == "btc_lead_drop"));
        assert!(crash_alerts.iter().any(|a| a.key == "active_15m_drop"));
        assert!(crash_alerts.iter().any(|a| a.key == "broad_market_selloff"));

        let mut st = DiscordRuntimeState::default();
        let mut risk_alerts = Vec::new();
        collect_risk_alerts(&mut st, &overview, t1, &mut risk_alerts);
        assert!(risk_alerts.iter().any(|a| a.key == "hl_dd_tier_1"));
        assert!(risk_alerts.iter().any(|a| a.key == "hl_grid_range_edge"));

        // Verify fresh auto-evacuation alert fires even when mode switched to DRY_RUN,
        // and stale/duplicate timestamps are ignored.
        let evac_overview = json!({
            "hl_bots": [{
                "status": "HEALTHY",
                "live": {
                    "mode": "DRY_RUN",
                    "strategy_mode": "grid",
                    "selected_symbol": "ETH",
                    "account_value_usd": 198.5,
                    "current_drawdown_pct": 1.2,
                    "stop_loss_pct": 12.0,
                    "circuit_breaker_tripped": false,
                    "last_auto_evacuate_unix": t1 - 20,
                    "last_auto_evacuate_reason": "BTC 15分急落 (-1.60%)"
                }
            }]
        });
        let mut evac_alerts = Vec::new();
        collect_risk_alerts(&mut st, &evac_overview, t1, &mut evac_alerts);
        assert!(evac_alerts.iter().any(|a| a.key == "hl_auto_evacuate_usdc"));

        // Second tick with same timestamp -> no duplicate
        let mut evac_dup = Vec::new();
        collect_risk_alerts(&mut st, &evac_overview, t1 + 10, &mut evac_dup);
        assert!(evac_dup.is_empty());

        // Stale timestamp (> 300s old after restart) -> ignored cleanly
        let mut st_restart = DiscordRuntimeState::default();
        let mut evac_stale = Vec::new();
        collect_risk_alerts(&mut st_restart, &evac_overview, t1 + 600, &mut evac_stale);
        assert!(evac_stale.is_empty());
    }

    #[test]
    fn masks_webhook_tokens_even_with_trailing_slash_or_query() {
        let with_slash = "https://discord.com/api/webhooks/123456789012345678/SecretTokenBody9999/";
        let masked_slash = mask_webhook_url(with_slash);
        assert!(masked_slash.contains("123456789012345678"));
        assert!(!masked_slash.contains("SecretTokenBody"));
        assert!(masked_slash.ends_with("****9999"));

        let with_query = "https://discord.com/api/webhooks/123456789012345678/SecretTokenBody9999/?wait=true";
        let masked_q = mask_webhook_url(with_query);
        assert!(!masked_q.contains("SecretTokenBody"));
        assert!(!masked_q.contains("wait=true"));
        assert!(masked_q.ends_with("****9999"));
    }

    #[tokio::test]
    async fn update_config_does_not_mutate_memory_when_validation_fails() {
        let tmp_dir = std::env::temp_dir().join(format!("discord_cfg_test_{}", std::process::id()));
        let state_path = tmp_dir.join("discord_notify.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        let notifier = DiscordNotifier {
            inner: Arc::new(RwLock::new(DiscordRuntimeState::default())),
            http: reqwest::Client::new(),
            state_path,
        };

        let ok_res = notifier
            .update_config(DiscordConfigUpdateRequest {
                webhook_url: Some(
                    "https://discord.com/api/webhooks/123456789012345678/abcdefghijklmnopqrstuvwxyz123456/"
                        .to_string(),
                ),
                clear_webhook: None,
                enabled: Some(true),
                crash_alerts_enabled: None,
                risk_alerts_enabled: None,
                report_interval_hours: Some(6),
                drop_15m_threshold_pct: Some(2.0),
                drop_1h_threshold_pct: None,
                btc_lead_threshold_pct: None,
            })
            .await;
        assert!(ok_res.is_ok());

        // Invalid interval later in the request must leave webhook/enabled/thresholds completely untouched
        let err_res = notifier
            .update_config(DiscordConfigUpdateRequest {
                webhook_url: None,
                clear_webhook: Some(true),
                enabled: Some(false),
                crash_alerts_enabled: None,
                risk_alerts_enabled: None,
                report_interval_hours: Some(999),
                drop_15m_threshold_pct: Some(3.5),
                drop_1h_threshold_pct: None,
                btc_lead_threshold_pct: None,
            })
            .await;
        assert!(err_res.is_err());

        let status = notifier.status().await;
        assert!(status.configured);
        assert!(status.enabled);
        assert!((status.drop_15m_threshold_pct - 2.0).abs() < 1e-9);
        assert_eq!(status.report_interval_hours, 6);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn collects_ai_committee_completion_and_error_alerts_without_duplicates() {
        let now = unix_now_secs();
        let mut st = DiscordRuntimeState::default();
        let overview = json!({
            "hl_bots": [{
                "status": "HEALTHY",
                "live": {
                    "mode": "DRY_RUN",
                    "selected_symbol": "SOL",
                    "strategy_mode": "ai_committee",
                    "account_value_usd": 180.0,
                    "current_drawdown_pct": 1.0,
                    "stop_loss_pct": 12.0,
                    "circuit_breaker_tripped": false,
                    "ai_committee": {
                        "last_run_unix": now - 10,
                        "last_error_unix": now - 5,
                        "last_error": "HTTP 429 quota",
                        "latest_run": {
                            "run_unix": now - 10,
                            "judge": {
                                "verdict": "GO",
                                "thesis": "SOL 1h range tight with mild funding"
                            },
                            "guard": {
                                "final_verdict": "GO_SMALLER",
                                "adopted_plan": "grid_wide",
                                "adopted_symbol": "SOL",
                                "calibrated_confidence": 74.5
                            },
                            "usage": { "estimated_cost_usd": 0.00042 },
                            "execution_note": "Bear CRITICAL 警告のため GO_SMALLER"
                        }
                    }
                }
            }]
        });

        let mut alerts = Vec::new();
        collect_risk_alerts(&mut st, &overview, now, &mut alerts);
        assert_eq!(alerts.len(), 2);
        assert!(alerts[0].title.contains("AI 議論判定: GO_SMALLER"));
        assert!(alerts[1].title.contains("Fail-Closed"));

        let mut alerts2 = Vec::new();
        collect_risk_alerts(&mut st, &overview, now + 10, &mut alerts2);
        assert!(alerts2.is_empty());
    }
}
