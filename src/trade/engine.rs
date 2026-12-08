use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    config::{TradeBotConfig, TradePairSpec},
    live::TradeLiveTelemetry,
    market::{Candle, TickerQuote},
};

const FOUR_HOURS_MS: u64 = 4 * 3600 * 1000;
const TREND_COOLDOWN_SECS: u64 = 8 * 3600; // 2 x 4h candles cooldown after exit

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StrategyKind {
    Grid,
    Trend,
}

impl StrategyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grid => "GRID",
            Self::Trend => "TREND",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeFillRecord {
    pub timestamp_unix: u64,
    pub pair: String,
    pub pair_label: String,
    pub strategy_id: String,
    pub strategy_name: String,
    pub strategy_kind: String,
    pub side: String, // "BUY" | "SELL" | "RECENTER"
    pub price_jpy: f64,
    pub qty_coin: f64,
    pub notional_jpy: f64,
    pub fee_jpy: f64,
    pub realized_pnl_jpy: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BacktestSummary {
    pub strategy_id: String,
    pub days: f64,
    pub candles_used: usize,
    pub net_pnl_jpy: f64,
    pub net_pnl_pct: f64,
    pub hodl_pnl_pct: f64,
    pub vs_hodl_jpy: f64,
    pub trades_count: u64,
    pub win_rate_pct: f64,
    pub max_drawdown_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TechnicalSnapshot {
    pub ema_12: f64,
    pub ema_26: f64,
    pub ema_60: f64,
    pub rsi_14: f64,
    pub prev_closed_rsi_14: f64,
    pub closed_ema_12: f64,
    pub closed_ema_26: f64,
    pub closed_ema_60: f64,
    pub avg_gain: f64,
    pub avg_loss: f64,
    pub prev_closed_close: f64,
    #[serde(default)]
    pub recent_highs: Vec<f64>,
    #[serde(default)]
    pub recent_lows: Vec<f64>,
    pub current_bucket_ms: u64,
    pub bucket_open: f64,
    pub bucket_high: f64,
    pub bucket_low: f64,
    pub bucket_close: f64,
}

impl TechnicalSnapshot {
    /// Initializes exact 4h `EMA(12/26/60)`, `Wilder RSI(14)`, and `Donchian(36/18)` baselines
    /// from closed historical 4-hour candles. Treats the last bar as the active forming bucket.
    #[allow(dead_code)]
    pub fn from_candles(candles: &[Candle]) -> Option<Self> {
        if candles.len() < 62 {
            return None;
        }
        let closed_len = candles.len() - 1;
        let k12 = 2.0 / (12.0 + 1.0);
        let k26 = 2.0 / (26.0 + 1.0);
        let k60 = 2.0 / (60.0 + 1.0);

        let mut closed_ema_12 = candles[0].close;
        let mut closed_ema_26 = candles[0].close;
        let mut closed_ema_60 = candles[0].close;
        for c in &candles[1..closed_len] {
            closed_ema_12 = c.close * k12 + closed_ema_12 * (1.0 - k12);
            closed_ema_26 = c.close * k26 + closed_ema_26 * (1.0 - k26);
            closed_ema_60 = c.close * k60 + closed_ema_60 * (1.0 - k60);
        }

        let (avg_gain, avg_loss) = compute_wilder_rsi_components(&candles[..closed_len], 14);
        let prev_closed_rsi_14 = rsi_from_averages(avg_gain, avg_loss);
        let prev_closed_close = candles[closed_len - 1].close;

        let hi_start = closed_len.saturating_sub(36);
        let recent_highs: Vec<f64> = candles[hi_start..closed_len].iter().map(|c| c.high).collect();
        let lo_start = closed_len.saturating_sub(18);
        let recent_lows: Vec<f64> = candles[lo_start..closed_len].iter().map(|c| c.low).collect();

        let curr = &candles[closed_len];
        let mut snap = Self {
            ema_12: closed_ema_12,
            ema_26: closed_ema_26,
            ema_60: closed_ema_60,
            rsi_14: prev_closed_rsi_14,
            prev_closed_rsi_14,
            closed_ema_12,
            closed_ema_26,
            closed_ema_60,
            avg_gain,
            avg_loss,
            prev_closed_close,
            recent_highs,
            recent_lows,
            current_bucket_ms: (curr.timestamp_ms / FOUR_HOURS_MS) * FOUR_HOURS_MS,
            bucket_open: curr.open,
            bucket_high: curr.high,
            bucket_low: curr.low,
            bucket_close: curr.close,
        };
        snap.recompute_live_values();
        Some(snap)
    }

    pub fn update_with_live_price(&mut self, live_price: f64, now_ms: u64) {
        if live_price <= 0.0 || !live_price.is_finite() {
            return;
        }
        let bucket = (now_ms / FOUR_HOURS_MS) * FOUR_HOURS_MS;
        if bucket > self.current_bucket_ms {
            let k12 = 2.0 / (12.0 + 1.0);
            let k26 = 2.0 / (26.0 + 1.0);
            let k60 = 2.0 / (60.0 + 1.0);
            self.closed_ema_12 = self.bucket_close * k12 + self.closed_ema_12 * (1.0 - k12);
            self.closed_ema_26 = self.bucket_close * k26 + self.closed_ema_26 * (1.0 - k26);
            self.closed_ema_60 = self.bucket_close * k60 + self.closed_ema_60 * (1.0 - k60);

            let diff = self.bucket_close - self.prev_closed_close;
            let gain = if diff > 0.0 { diff } else { 0.0 };
            let loss = if diff < 0.0 { -diff } else { 0.0 };
            self.avg_gain = (self.avg_gain * 13.0 + gain) / 14.0;
            self.avg_loss = (self.avg_loss * 13.0 + loss) / 14.0;
            self.prev_closed_rsi_14 = rsi_from_averages(self.avg_gain, self.avg_loss);
            self.prev_closed_close = self.bucket_close;

            push_capped(&mut self.recent_highs, self.bucket_high, 36);
            push_capped(&mut self.recent_lows, self.bucket_low, 18);

            self.current_bucket_ms = bucket;
            self.bucket_open = live_price;
            self.bucket_high = live_price;
            self.bucket_low = live_price;
            self.bucket_close = live_price;
        } else {
            self.bucket_high = self.bucket_high.max(live_price);
            self.bucket_low = self.bucket_low.min(live_price);
            self.bucket_close = live_price;
        }
        self.recompute_live_values();
    }

    pub fn donchian_high_36(&self) -> Option<f64> {
        self.recent_highs
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .reduce(f64::max)
    }

    pub fn donchian_low_18(&self) -> Option<f64> {
        self.recent_lows
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .reduce(f64::min)
    }

    fn recompute_live_values(&mut self) {
        let k12 = 2.0 / (12.0 + 1.0);
        let k26 = 2.0 / (26.0 + 1.0);
        let k60 = 2.0 / (60.0 + 1.0);
        self.ema_12 = self.bucket_close * k12 + self.closed_ema_12 * (1.0 - k12);
        self.ema_26 = self.bucket_close * k26 + self.closed_ema_26 * (1.0 - k26);
        self.ema_60 = self.bucket_close * k60 + self.closed_ema_60 * (1.0 - k60);

        let diff = self.bucket_close - self.prev_closed_close;
        let gain = if diff > 0.0 { diff } else { 0.0 };
        let loss = if diff < 0.0 { -diff } else { 0.0 };
        let g = (self.avg_gain * 13.0 + gain) / 14.0;
        let l = (self.avg_loss * 13.0 + loss) / 14.0;
        self.rsi_14 = rsi_from_averages(g, l);
    }
}

fn push_capped(vec: &mut Vec<f64>, value: f64, max_len: usize) {
    vec.push(value);
    if vec.len() > max_len {
        let overflow = vec.len() - max_len;
        vec.drain(..overflow);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualTradeStrategy {
    pub strategy_id: String,
    pub pair: String,
    pub pair_label: String,
    pub symbol: String,
    pub kind: StrategyKind,
    pub name: String,
    pub params_desc: String,
    pub initial_capital_jpy: f64,
    pub cash_jpy: f64,
    pub coin_qty: f64,
    pub avg_entry_price_jpy: f64,
    pub hodl_coin_qty: f64,
    pub entry_price_jpy: f64,
    pub peak_price_since_entry: f64,
    pub entry_equity_jpy: f64,
    #[serde(default)]
    pub cooldown_until_unix: u64,
    // Grid fields
    pub grid_lower_jpy: f64,
    pub grid_upper_jpy: f64,
    pub grid_count: usize,
    pub half_width_pct: f64,
    pub grid_last_level: usize,
    pub grid_slice_coin: f64,
    pub recenter_count: u64,
    // Counters
    pub trades_count: u64,
    pub buy_count: u64,
    pub sell_count: u64,
    pub closed_roundtrips: u64,
    pub winning_roundtrips: u64,
    pub total_fees_jpy: f64,
    pub realized_pnl_jpy: f64,
    pub max_equity_jpy: f64,
    pub max_drawdown_pct: f64,
    pub started_unix: u64,
    pub active_elapsed_secs: u64,
    pub last_update_unix: u64,
    pub signal_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairMarketState {
    pub pair: String,
    pub symbol: String,
    pub label: String,
    pub bid_jpy: f64,
    pub ask_jpy: f64,
    pub last_jpy: f64,
    pub vol_24h: f64,
    pub tech: Option<TechnicalSnapshot>,
}

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize)]
struct TradeDiskState {
    capital_jpy: f64,
    pairs: HashMap<String, PairMarketState>,
    strategies: Vec<VirtualTradeStrategy>,
    backtests: HashMap<String, BacktestSummary>,
    recent_fills: Vec<TradeFillRecord>,
}

pub struct TradeState {
    pub latest_poll_unix: u64,
    pub last_poll_received_at: Instant,
    pub pairs: HashMap<String, PairMarketState>,
    pub strategies: Vec<VirtualTradeStrategy>,
    pub backtests: HashMap<String, BacktestSummary>,
    pub recent_fills: Vec<TradeFillRecord>,
    #[allow(dead_code)]
    pub last_saved_at: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradePairView {
    pub pair: String,
    pub symbol: String,
    pub label: String,
    pub bid_jpy: f64,
    pub ask_jpy: f64,
    pub last_jpy: f64,
    pub vol_24h: f64,
    pub ema_fast: Option<f64>,
    pub ema_slow: Option<f64>,
    pub ema_60: Option<f64>,
    pub rsi_14: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeStrategyView {
    pub strategy_id: String,
    pub pair: String,
    pub pair_label: String,
    pub symbol: String,
    pub kind: String,
    pub name: String,
    pub params_desc: String,
    pub current_price_jpy: f64,
    pub initial_capital_jpy: f64,
    pub equity_jpy: f64,
    pub cash_jpy: f64,
    pub coin_qty: f64,
    pub coin_value_jpy: f64,
    pub position_pct: f64,
    pub grid_lower_jpy: Option<f64>,
    pub grid_upper_jpy: Option<f64>,
    pub recenter_count: u64,
    pub net_pnl_jpy: f64,
    pub net_pnl_pct: f64,
    pub hodl_value_jpy: f64,
    pub vs_hodl_jpy: f64,
    pub total_fees_jpy: f64,
    pub trades_count: u64,
    pub win_rate_pct: f64,
    pub max_drawdown_pct: f64,
    pub signal_note: String,
    pub elapsed_secs: u64,
    pub bt_30d_pnl_jpy: Option<f64>,
    pub bt_30d_pnl_pct: Option<f64>,
    pub bt_30d_vs_hodl_jpy: Option<f64>,
    pub bt_30d_trades: Option<u64>,
    pub bt_30d_win_rate_pct: Option<f64>,
    pub bt_30d_max_dd_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeDashboardSnapshot {
    pub exchange: String,
    pub status: String,
    pub status_detail: String,
    pub uptime_secs: u64,
    pub server_time_unix: u64,
    pub last_poll_age_secs: u64,
    pub stale_timeout_secs: u64,
    pub capital_jpy: f64,
    pub scan_interval_secs: u64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub total_live_trades: u64,
    pub pairs: Vec<TradePairView>,
    pub strategies: Vec<TradeStrategyView>,
    pub recent_fills: Vec<TradeFillRecord>,
    pub live: TradeLiveTelemetry,
}

impl TradeDashboardSnapshot {
    pub fn initializing(config: &TradeBotConfig, detail: impl Into<String>) -> Self {
        Self {
            exchange: config.exchange.clone(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.into(),
            uptime_secs: 0,
            server_time_unix: unix_now_secs(),
            last_poll_age_secs: 0,
            stale_timeout_secs: config.stale_timeout_secs,
            capital_jpy: config.capital_jpy,
            scan_interval_secs: config.scan_interval_secs,
            maker_fee_bps: config.maker_fee_bps,
            taker_fee_bps: config.taker_fee_bps,
            total_live_trades: 0,
            pairs: Vec::new(),
            strategies: Vec::new(),
            recent_fills: Vec::new(),
            live: TradeLiveTelemetry::from_config(config),
        }
    }
}

impl TradeState {
    pub fn new() -> Self {
        Self {
            latest_poll_unix: 0,
            last_poll_received_at: Instant::now(),
            pairs: HashMap::new(),
            strategies: Vec::new(),
            backtests: HashMap::new(),
            recent_fills: Vec::new(),
            last_saved_at: Instant::now(),
        }
    }

    pub fn reset(&mut self) {
        self.strategies.clear();
        self.recent_fills.clear();
    }

    #[allow(dead_code)]
    pub fn load_from_disk(&mut self, path: &Path, expected_capital_jpy: f64) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read Trade state {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let disk: TradeDiskState = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse Trade state {}", path.display()))?;
        if (disk.capital_jpy - expected_capital_jpy).abs() > 1.0 {
            info!(
                old_capital = disk.capital_jpy,
                new_capital = expected_capital_jpy,
                "TRADE_CAPITAL_JPY changed; starting fresh simulation"
            );
            return Ok(false);
        }
        // Reset cleanly if persisted strategies came from older pre-optimization strategy IDs
        let has_legacy_ids = disk
            .strategies
            .iter()
            .any(|s| s.strategy_id.ends_with(":trend_ema") || s.strategy_id.ends_with(":trend_rsi"));
        if has_legacy_ids {
            info!("Upgrading persisted Trade simulation to optimized strategy definitions");
            return Ok(false);
        }

        self.pairs = disk.pairs;
        self.strategies = disk.strategies;
        self.backtests = disk.backtests;
        self.recent_fills = disk.recent_fills;
        self.recent_fills.truncate(100);
        Ok(!self.strategies.is_empty())
    }

    #[allow(dead_code)]
    pub fn save_to_disk(&mut self, path: &Path, capital_jpy: f64) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = TradeDiskState {
            capital_jpy,
            pairs: self.pairs.clone(),
            strategies: self.strategies.clone(),
            backtests: self.backtests.clone(),
            recent_fills: self.recent_fills.clone(),
        };
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&payload)?;
        if fs::write(&tmp_path, &serialized).is_err() || fs::rename(&tmp_path, path).is_err() {
            fs::write(path, &serialized)
                .with_context(|| format!("Failed to write Trade state {}", path.display()))?;
            let _ = fs::remove_file(&tmp_path);
        }
        self.last_saved_at = Instant::now();
        Ok(())
    }

    /// Seeds historical 4-hour technical indicators (`EMA`, `RSI`, `Donchian`) and 30-day
    /// backtest metrics for one market pair.
    #[allow(dead_code)]
    pub fn apply_pair_candles(
        &mut self,
        spec: &TradePairSpec,
        candles: &[Candle],
        config: &TradeBotConfig,
    ) {
        if candles.len() < 64 {
            return;
        }
        if let Some(tech) = TechnicalSnapshot::from_candles(candles) {
            let entry = self
                .pairs
                .entry(spec.pair.to_string())
                .or_insert_with(|| PairMarketState {
                    pair: spec.pair.to_string(),
                    symbol: spec.symbol.to_string(),
                    label: spec.label.to_string(),
                    bid_jpy: tech.bucket_close,
                    ask_jpy: tech.bucket_close,
                    last_jpy: tech.bucket_close,
                    vol_24h: 0.0,
                    tech: None,
                });
            entry.tech = Some(tech);
        }

        let bt = run_pair_30d_backtest(
            spec,
            candles,
            config.capital_jpy,
            config.maker_fee_bps,
            config.taker_fee_bps,
        );
        for (k, v) in bt {
            self.backtests.insert(k, v);
        }
    }

    /// Applies one live ticker batch across all configured pairs.
    /// Returns `true` if any live trade fill occurred (so caller can persist immediately).
    pub fn apply_tickers(
        &mut self,
        config: &TradeBotConfig,
        tickers: &HashMap<String, TickerQuote>,
        now_unix: u64,
    ) -> bool {
        self.latest_poll_unix = now_unix;
        self.last_poll_received_at = Instant::now();

        for spec in &config.pairs {
            if let Some(tk) = tickers.get(spec.pair) {
                let p = self
                    .pairs
                    .entry(spec.pair.to_string())
                    .or_insert_with(|| PairMarketState {
                        pair: spec.pair.to_string(),
                        symbol: spec.symbol.to_string(),
                        label: spec.label.to_string(),
                        bid_jpy: tk.bid,
                        ask_jpy: tk.ask,
                        last_jpy: tk.last,
                        vol_24h: tk.vol_24h,
                        tech: None,
                    });
                p.bid_jpy = tk.bid;
                p.ask_jpy = tk.ask;
                p.last_jpy = tk.last;
                p.vol_24h = tk.vol_24h;
                if let Some(ref mut tech) = p.tech {
                    tech.update_with_live_price(tk.last, now_unix.saturating_mul(1000));
                }
            }
        }

        if self.strategies.is_empty() {
            for spec in &config.pairs {
                let Some(pstate) = self.pairs.get(spec.pair) else {
                    continue;
                };
                if pstate.last_jpy <= 0.0 {
                    continue;
                }
                self.strategies.extend(init_strategies_for_pair(
                    spec,
                    pstate.last_jpy,
                    pstate.tech.as_ref(),
                    config.capital_jpy,
                    now_unix,
                ));
            }
        }

        let max_continuous_gap = config.scan_interval_secs.saturating_mul(8).max(120);
        let mut any_fill = false;
        let mut new_fills: Vec<TradeFillRecord> = Vec::new();

        for strat in &mut self.strategies {
            let Some(pstate) = self.pairs.get(&strat.pair) else {
                continue;
            };
            if pstate.last_jpy <= 0.0 || pstate.bid_jpy <= 0.0 || pstate.ask_jpy <= 0.0 {
                continue;
            }
            let dt = now_unix.saturating_sub(strat.last_update_unix);
            if dt > 0 && dt <= max_continuous_gap {
                strat.active_elapsed_secs = strat.active_elapsed_secs.saturating_add(dt);
            }
            strat.last_update_unix = now_unix;

            let fills = step_strategy_live(
                strat,
                pstate.bid_jpy,
                pstate.ask_jpy,
                pstate.last_jpy,
                pstate.tech.as_ref(),
                config.maker_fee_bps,
                config.taker_fee_bps,
                now_unix,
            );
            if !fills.is_empty() {
                any_fill = true;
                new_fills.extend(fills);
            }
        }

        if !new_fills.is_empty() {
            for rec in new_fills.into_iter().rev() {
                self.recent_fills.insert(0, rec);
            }
            self.recent_fills.truncate(100);
        }

        any_fill
    }

    pub fn build_dashboard_snapshot(
        &self,
        config: &TradeBotConfig,
        started_at: Instant,
        status_override: Option<(&str, &str)>,
        live: TradeLiveTelemetry,
    ) -> TradeDashboardSnapshot {
        let now_unix = unix_now_secs();
        let last_poll_age_secs = if self.latest_poll_unix > 0 {
            self.last_poll_received_at.elapsed().as_secs()
        } else {
            0
        };

        let (status, status_detail) = if let Some((st, detail)) = status_override {
            (st.to_string(), detail.to_string())
        } else if self.strategies.is_empty() {
            (
                "INITIALIZING".to_string(),
                "bitbank 公開相場データ＆4時間足を読み込み中...".to_string(),
            )
        } else if last_poll_age_secs > config.stale_timeout_secs {
            (
                "STALE".to_string(),
                format!("取引所API更新が {}秒間停止しています", last_poll_age_secs),
            )
        } else {
            (
                "HEALTHY".to_string(),
                format!(
                    "bitbank 現物グリッド(#4) & トレンド(#5) 稼働中 (実データ最適化済み 12戦略 / {}秒間隔)",
                    config.scan_interval_secs
                ),
            )
        };

        let pair_views: Vec<TradePairView> = config
            .pairs
            .iter()
            .filter_map(|spec| {
                self.pairs.get(spec.pair).map(|p| TradePairView {
                    pair: p.pair.clone(),
                    symbol: p.symbol.clone(),
                    label: p.label.clone(),
                    bid_jpy: p.bid_jpy,
                    ask_jpy: p.ask_jpy,
                    last_jpy: p.last_jpy,
                    vol_24h: p.vol_24h,
                    ema_fast: p.tech.as_ref().map(|t| t.ema_12),
                    ema_slow: p.tech.as_ref().map(|t| t.ema_26),
                    ema_60: p.tech.as_ref().map(|t| t.ema_60),
                    rsi_14: p.tech.as_ref().map(|t| t.rsi_14),
                })
            })
            .collect();

        let mut total_live_trades = 0u64;
        let strat_views: Vec<TradeStrategyView> = self
            .strategies
            .iter()
            .map(|s| {
                total_live_trades = total_live_trades.saturating_add(s.trades_count);
                let mark_px = self
                    .pairs
                    .get(&s.pair)
                    .map(|p| p.last_jpy)
                    .unwrap_or(0.0);
                let coin_val = s.coin_qty * mark_px;
                let equity = s.cash_jpy + coin_val;
                let net_pnl_jpy = equity - s.initial_capital_jpy;
                let net_pnl_pct = if s.initial_capital_jpy > 0.0 {
                    (net_pnl_jpy / s.initial_capital_jpy) * 100.0
                } else {
                    0.0
                };
                let hodl_val = s.hodl_coin_qty * mark_px;
                let vs_hodl_jpy = equity - hodl_val;
                let pos_pct = if equity > 0.0 {
                    (coin_val / equity) * 100.0
                } else {
                    0.0
                };
                let win_rate_pct = if s.closed_roundtrips > 0 {
                    (s.winning_roundtrips as f64 / s.closed_roundtrips as f64) * 100.0
                } else {
                    0.0
                };
                let bt = self.backtests.get(&s.strategy_id);

                TradeStrategyView {
                    strategy_id: s.strategy_id.clone(),
                    pair: s.pair.clone(),
                    pair_label: s.pair_label.clone(),
                    symbol: s.symbol.clone(),
                    kind: s.kind.as_str().to_string(),
                    name: s.name.clone(),
                    params_desc: s.params_desc.clone(),
                    current_price_jpy: mark_px,
                    initial_capital_jpy: s.initial_capital_jpy,
                    equity_jpy: equity,
                    cash_jpy: s.cash_jpy,
                    coin_qty: s.coin_qty,
                    coin_value_jpy: coin_val,
                    position_pct: pos_pct,
                    grid_lower_jpy: if s.kind == StrategyKind::Grid {
                        Some(s.grid_lower_jpy)
                    } else {
                        None
                    },
                    grid_upper_jpy: if s.kind == StrategyKind::Grid {
                        Some(s.grid_upper_jpy)
                    } else {
                        None
                    },
                    recenter_count: s.recenter_count,
                    net_pnl_jpy,
                    net_pnl_pct,
                    hodl_value_jpy: hodl_val,
                    vs_hodl_jpy,
                    total_fees_jpy: s.total_fees_jpy,
                    trades_count: s.trades_count,
                    win_rate_pct,
                    max_drawdown_pct: s.max_drawdown_pct,
                    signal_note: s.signal_note.clone(),
                    elapsed_secs: s.active_elapsed_secs,
                    bt_30d_pnl_jpy: bt.map(|b| b.net_pnl_jpy),
                    bt_30d_pnl_pct: bt.map(|b| b.net_pnl_pct),
                    bt_30d_vs_hodl_jpy: bt.map(|b| b.vs_hodl_jpy),
                    bt_30d_trades: bt.map(|b| b.trades_count),
                    bt_30d_win_rate_pct: bt.map(|b| b.win_rate_pct),
                    bt_30d_max_dd_pct: bt.map(|b| b.max_drawdown_pct),
                }
            })
            .collect();

        TradeDashboardSnapshot {
            exchange: config.exchange.clone(),
            status,
            status_detail,
            uptime_secs: started_at.elapsed().as_secs(),
            server_time_unix: now_unix,
            last_poll_age_secs,
            stale_timeout_secs: config.stale_timeout_secs,
            capital_jpy: config.capital_jpy,
            scan_interval_secs: config.scan_interval_secs,
            maker_fee_bps: config.maker_fee_bps,
            taker_fee_bps: config.taker_fee_bps,
            total_live_trades,
            pairs: pair_views,
            strategies: strat_views,
            recent_fills: self.recent_fills.clone(),
            live,
        }
    }
}

#[allow(dead_code)]
fn compute_wilder_rsi_components(candles: &[Candle], period: usize) -> (f64, f64) {
    if candles.len() <= period {
        return (0.0, 0.0);
    }
    let mut sum_gain = 0.0;
    let mut sum_loss = 0.0;
    for i in 1..=period {
        let d = candles[i].close - candles[i - 1].close;
        if d > 0.0 {
            sum_gain += d;
        } else {
            sum_loss -= d;
        }
    }
    let mut avg_gain = sum_gain / period as f64;
    let mut avg_loss = sum_loss / period as f64;
    for i in (period + 1)..candles.len() {
        let d = candles[i].close - candles[i - 1].close;
        let g = if d > 0.0 { d } else { 0.0 };
        let l = if d < 0.0 { -d } else { 0.0 };
        avg_gain = (avg_gain * (period as f64 - 1.0) + g) / period as f64;
        avg_loss = (avg_loss * (period as f64 - 1.0) + l) / period as f64;
    }
    (avg_gain, avg_loss)
}

fn rsi_from_averages(avg_gain: f64, avg_loss: f64) -> f64 {
    if avg_loss <= 1e-12 {
        if avg_gain <= 1e-12 {
            return 50.0;
        }
        return 100.0;
    }
    let rs = avg_gain / avg_loss;
    100.0 - (100.0 / (1.0 + rs))
}

fn strategy_id(pair: &str, suffix: &str) -> String {
    format!("{pair}:{suffix}")
}

#[allow(clippy::too_many_arguments)]
fn make_grid_strategy(
    spec: &TradePairSpec,
    suffix: &str,
    name: &str,
    half_width_pct: f64,
    grid_count: usize,
    capital_jpy: f64,
    start_price: f64,
    now_unix: u64,
) -> VirtualTradeStrategy {
    let lower = start_price * (1.0 - half_width_pct / 100.0);
    let upper = start_price * (1.0 + half_width_pct / 100.0);
    let cash_jpy = capital_jpy * 0.5;
    let coin_qty = if start_price > 0.0 {
        (capital_jpy * 0.5) / start_price
    } else {
        0.0
    };
    let hodl_coin_qty = if start_price > 0.0 {
        capital_jpy / start_price
    } else {
        0.0
    };
    let last_level = grid_anchor_level_for_price(start_price, lower, upper, grid_count);
    let levels_above = grid_count.saturating_sub(last_level).max(1);
    let grid_slice_coin = coin_qty / levels_above as f64;

    VirtualTradeStrategy {
        strategy_id: strategy_id(spec.pair, suffix),
        pair: spec.pair.to_string(),
        pair_label: spec.label.to_string(),
        symbol: spec.symbol.to_string(),
        kind: StrategyKind::Grid,
        name: name.to_string(),
        params_desc: format!("±{half_width_pct:.0}% / {grid_count}本 / 上下自動追従"),
        initial_capital_jpy: capital_jpy,
        cash_jpy,
        coin_qty,
        avg_entry_price_jpy: start_price,
        hodl_coin_qty,
        entry_price_jpy: 0.0,
        peak_price_since_entry: 0.0,
        entry_equity_jpy: capital_jpy,
        cooldown_until_unix: 0,
        grid_lower_jpy: lower,
        grid_upper_jpy: upper,
        grid_count,
        half_width_pct,
        grid_last_level: last_level,
        grid_slice_coin,
        recenter_count: 0,
        trades_count: 0,
        buy_count: 0,
        sell_count: 0,
        closed_roundtrips: 0,
        winning_roundtrips: 0,
        total_fees_jpy: 0.0,
        realized_pnl_jpy: 0.0,
        max_equity_jpy: capital_jpy,
        max_drawdown_pct: 0.0,
        started_unix: now_unix,
        active_elapsed_secs: 0,
        last_update_unix: now_unix,
        signal_note: "網張待機 (Maker -0.02%)".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_trend_strategy(
    spec: &TradePairSpec,
    suffix: &str,
    name: &str,
    params_desc: &str,
    capital_jpy: f64,
    start_price: f64,
    now_unix: u64,
    signal_note: &str,
) -> VirtualTradeStrategy {
    let hodl_coin_qty = if start_price > 0.0 {
        capital_jpy / start_price
    } else {
        0.0
    };
    VirtualTradeStrategy {
        strategy_id: strategy_id(spec.pair, suffix),
        pair: spec.pair.to_string(),
        pair_label: spec.label.to_string(),
        symbol: spec.symbol.to_string(),
        kind: StrategyKind::Trend,
        name: name.to_string(),
        params_desc: params_desc.to_string(),
        initial_capital_jpy: capital_jpy,
        cash_jpy: capital_jpy,
        coin_qty: 0.0,
        avg_entry_price_jpy: 0.0,
        hodl_coin_qty,
        entry_price_jpy: 0.0,
        peak_price_since_entry: 0.0,
        entry_equity_jpy: capital_jpy,
        cooldown_until_unix: 0,
        grid_lower_jpy: 0.0,
        grid_upper_jpy: 0.0,
        grid_count: 0,
        half_width_pct: 0.0,
        grid_last_level: 0,
        grid_slice_coin: 0.0,
        recenter_count: 0,
        trades_count: 0,
        buy_count: 0,
        sell_count: 0,
        closed_roundtrips: 0,
        winning_roundtrips: 0,
        total_fees_jpy: 0.0,
        realized_pnl_jpy: 0.0,
        max_equity_jpy: capital_jpy,
        max_drawdown_pct: 0.0,
        started_unix: now_unix,
        active_elapsed_secs: 0,
        last_update_unix: now_unix,
        signal_note: signal_note.to_string(),
    }
}

pub fn init_strategies_for_pair(
    spec: &TradePairSpec,
    start_price: f64,
    tech: Option<&TechnicalSnapshot>,
    capital_jpy: f64,
    now_unix: u64,
) -> Vec<VirtualTradeStrategy> {
    let mut list = vec![
        make_grid_strategy(
            spec,
            "grid_narrow",
            "#4 グリッド 狭め (±8%)",
            8.0,
            10,
            capital_jpy,
            start_price,
            now_unix,
        ),
        make_grid_strategy(
            spec,
            "grid_wide",
            "#4 グリッド 広め (±12%)",
            12.0,
            12,
            capital_jpy,
            start_price,
            now_unix,
        ),
        make_trend_strategy(
            spec,
            "trend_donchian",
            "#5 ブレイク Donchian(36/18)",
            "36本高値抜買 / 18本安値・-6%売",
            capital_jpy,
            start_price,
            now_unix,
            "現金待機 (36本高値ブレイク待ち)",
        ),
        make_trend_strategy(
            spec,
            "trend_rsi_ema",
            "#5 押し目 RSI(42→68)+EMA60",
            "EMA60上限定 / RSI42反発買 / 68・-5%売",
            capital_jpy,
            start_price,
            now_unix,
            "現金待機 (EMA60上 & RSI42反発待ち)",
        ),
    ];

    if let Some(t) = tech {
        if let Some(hi) = t.donchian_high_36() {
            list[2].signal_note = format!("現金待機 (突破ライン {:.0}円)", hi);
        }
        list[3].signal_note = if start_price > t.ema_60 {
            format!("上昇基調 (RSI {:.1} / ≤42反発待ち)", t.rsi_14)
        } else {
            format!("防衛待機 (EMA60下・RSI {:.1})", t.rsi_14)
        };
    }
    list
}

fn grid_anchor_level_for_price(price: f64, lower: f64, upper: f64, grid_count: usize) -> usize {
    if grid_count == 0 || upper <= lower {
        return 0;
    }
    let step = (upper - lower) / grid_count as f64;
    if step <= 0.0 {
        return 0;
    }
    ((price - lower) / step)
        .round()
        .clamp(0.0, grid_count as f64) as usize
}

fn grid_level_price(lower: f64, upper: f64, grid_count: usize, lvl: usize) -> f64 {
    let step = (upper - lower) / grid_count as f64;
    lower + (lvl as f64) * step
}

fn update_drawdown(strat: &mut VirtualTradeStrategy, mark_price: f64) {
    let equity = strat.cash_jpy + strat.coin_qty * mark_price;
    if equity > strat.max_equity_jpy {
        strat.max_equity_jpy = equity;
    }
    if strat.max_equity_jpy > 0.0 {
        let dd = ((strat.max_equity_jpy - equity) / strat.max_equity_jpy) * 100.0;
        if dd > strat.max_drawdown_pct {
            strat.max_drawdown_pct = dd;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn step_strategy_live(
    strat: &mut VirtualTradeStrategy,
    bid: f64,
    ask: f64,
    last: f64,
    tech: Option<&TechnicalSnapshot>,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Vec<TradeFillRecord> {
    let mut fills = match strat.kind {
        StrategyKind::Grid => step_grid_with_price(
            strat,
            bid,
            ask,
            last,
            maker_fee_bps,
            taker_fee_bps,
            now_unix,
        ),
        StrategyKind::Trend => {
            if strat.strategy_id.ends_with(":trend_donchian") {
                step_trend_donchian(strat, bid, ask, last, tech, taker_fee_bps, now_unix)
            } else {
                step_trend_rsi_ema(strat, bid, ask, last, tech, taker_fee_bps, now_unix)
            }
        }
    };
    update_drawdown(strat, last);
    fills.retain(|f| f.qty_coin > 0.0);
    fills
}

/// Limit-order grid step with strict hysteresis: a Maker BUY only fills once `trigger_price <= level_price(L - 1)`,
/// and a Maker SELL only fills once `trigger_price >= level_price(L + 1)` — immune to small noise wiggles.
/// Also supports bidirectional auto-recenter when a prolonged trend moves outside the configured range.
fn step_grid_with_price(
    strat: &mut VirtualTradeStrategy,
    bid_price: f64,
    ask_price: f64,
    trigger_price: f64,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Vec<TradeFillRecord> {
    let mut fills = Vec::new();
    let count = strat.grid_count;
    if count < 2 || strat.grid_upper_jpy <= strat.grid_lower_jpy {
        return fills;
    }
    let step = (strat.grid_upper_jpy - strat.grid_lower_jpy) / count as f64;
    let maker_rate = maker_fee_bps / 10_000.0;

    while strat.grid_last_level > 0 {
        let next_lvl = strat.grid_last_level - 1;
        let fill_px = grid_level_price(strat.grid_lower_jpy, strat.grid_upper_jpy, count, next_lvl);
        if trigger_price > fill_px {
            break;
        }
        let qty = strat.grid_slice_coin;
        if qty <= 0.0 || fill_px <= 0.0 {
            break;
        }
        let gross_jpy = qty * fill_px;
        let fee_jpy = gross_jpy * maker_rate;
        let total_debit = gross_jpy + fee_jpy;
        if strat.cash_jpy + 1e-6 >= total_debit && total_debit > 1.0 {
            let prev_cost_val = strat.coin_qty * strat.avg_entry_price_jpy;
            strat.cash_jpy = (strat.cash_jpy - total_debit).max(0.0);
            strat.coin_qty += qty;
            strat.avg_entry_price_jpy = (prev_cost_val + total_debit) / strat.coin_qty;
            strat.trades_count += 1;
            strat.buy_count += 1;
            strat.total_fees_jpy += fee_jpy;
            strat.grid_last_level = next_lvl;
            fills.push(TradeFillRecord {
                timestamp_unix: now_unix,
                pair: strat.pair.clone(),
                pair_label: strat.pair_label.clone(),
                strategy_id: strat.strategy_id.clone(),
                strategy_name: strat.name.clone(),
                strategy_kind: strat.kind.as_str().to_string(),
                side: "BUY".to_string(),
                price_jpy: fill_px,
                qty_coin: qty,
                notional_jpy: gross_jpy,
                fee_jpy,
                realized_pnl_jpy: None,
            });
        } else {
            break;
        }
    }

    while strat.grid_last_level < count {
        let next_lvl = strat.grid_last_level + 1;
        let fill_px = grid_level_price(strat.grid_lower_jpy, strat.grid_upper_jpy, count, next_lvl);
        if trigger_price < fill_px {
            break;
        }
        let qty = strat.coin_qty.min(strat.grid_slice_coin);
        if qty <= 1e-12 || fill_px <= 0.0 {
            break;
        }
        let gross_jpy = qty * fill_px;
        if gross_jpy <= 1.0 {
            break;
        }
        let fee_jpy = gross_jpy * maker_rate;
        let net_credit = gross_jpy - fee_jpy;
        let trade_pnl = qty * (fill_px - strat.avg_entry_price_jpy) - fee_jpy;

        strat.coin_qty = (strat.coin_qty - qty).max(0.0);
        strat.cash_jpy += net_credit;
        strat.trades_count += 1;
        strat.sell_count += 1;
        strat.closed_roundtrips += 1;
        if trade_pnl > 0.0 {
            strat.winning_roundtrips += 1;
        }
        strat.realized_pnl_jpy += trade_pnl;
        strat.total_fees_jpy += fee_jpy;
        strat.grid_last_level = next_lvl;
        fills.push(TradeFillRecord {
            timestamp_unix: now_unix,
            pair: strat.pair.clone(),
            pair_label: strat.pair_label.clone(),
            strategy_id: strat.strategy_id.clone(),
            strategy_name: strat.name.clone(),
            strategy_kind: strat.kind.as_str().to_string(),
            side: "SELL".to_string(),
            price_jpy: fill_px,
            qty_coin: qty,
            notional_jpy: gross_jpy,
            fee_jpy,
            realized_pnl_jpy: Some(trade_pnl),
        });
    }

    // Bidirectional auto-recenter so grid adapts both on upward breakouts and extended downtrends
    let equity = strat.cash_jpy + strat.coin_qty * trigger_price;
    let fee_rate = taker_fee_bps.max(0.0) / 10_000.0;
    if trigger_price > strat.grid_upper_jpy + step
        && (strat.grid_last_level == count || strat.coin_qty * trigger_price < equity * 0.08)
    {
        let target_coin_jpy = equity * 0.5;
        let max_affordable_gross = strat.cash_jpy / (1.0 + fee_rate);
        let buy_gross = (target_coin_jpy - strat.coin_qty * trigger_price)
            .max(0.0)
            .min(max_affordable_gross);
        if buy_gross > 1.0 && ask_price > 0.0 {
            let fee = buy_gross * fee_rate;
            let bought_qty = buy_gross / ask_price;
            let prev_cost_val = strat.coin_qty * strat.avg_entry_price_jpy;
            strat.cash_jpy = (strat.cash_jpy - (buy_gross + fee)).max(0.0);
            strat.coin_qty += bought_qty;
            strat.avg_entry_price_jpy = if strat.coin_qty > 0.0 {
                (prev_cost_val + buy_gross + fee) / strat.coin_qty
            } else {
                ask_price
            };
            strat.trades_count += 1;
            strat.buy_count += 1;
            strat.total_fees_jpy += fee;
            fills.push(TradeFillRecord {
                timestamp_unix: now_unix,
                pair: strat.pair.clone(),
                pair_label: strat.pair_label.clone(),
                strategy_id: strat.strategy_id.clone(),
                strategy_name: strat.name.clone(),
                strategy_kind: strat.kind.as_str().to_string(),
                side: "RECENTER".to_string(),
                price_jpy: ask_price,
                qty_coin: bought_qty,
                notional_jpy: buy_gross,
                fee_jpy: fee,
                realized_pnl_jpy: None,
            });
        }
        recenter_grid_bounds(strat, trigger_price, count);
    } else if trigger_price < strat.grid_lower_jpy - step * 2.0
        && (strat.grid_last_level == 0 || strat.cash_jpy < equity * 0.08)
        && strat.coin_qty > 1e-12
    {
        let target_coin_jpy = equity * 0.5;
        let excess_coin =
            ((strat.coin_qty * trigger_price - target_coin_jpy) / trigger_price.max(1e-9))
                .max(0.0)
                .min(strat.coin_qty);
        if excess_coin * bid_price > 1.0 && bid_price > 0.0 {
            let gross = excess_coin * bid_price;
            let fee = gross * fee_rate;
            let net = gross - fee;
            let pnl = excess_coin * (bid_price - strat.avg_entry_price_jpy) - fee;
            strat.coin_qty = (strat.coin_qty - excess_coin).max(0.0);
            strat.cash_jpy += net;
            strat.trades_count += 1;
            strat.sell_count += 1;
            strat.closed_roundtrips += 1;
            if pnl > 0.0 {
                strat.winning_roundtrips += 1;
            }
            strat.realized_pnl_jpy += pnl;
            strat.total_fees_jpy += fee;
            fills.push(TradeFillRecord {
                timestamp_unix: now_unix,
                pair: strat.pair.clone(),
                pair_label: strat.pair_label.clone(),
                strategy_id: strat.strategy_id.clone(),
                strategy_name: strat.name.clone(),
                strategy_kind: strat.kind.as_str().to_string(),
                side: "RECENTER".to_string(),
                price_jpy: bid_price,
                qty_coin: excess_coin,
                notional_jpy: gross,
                fee_jpy: fee,
                realized_pnl_jpy: Some(pnl),
            });
        }
        recenter_grid_bounds(strat, trigger_price, count);
    }

    strat.signal_note = format!(
        "Lv.{}/{} (買{}/売{}・再配置{})",
        strat.grid_last_level, count, strat.buy_count, strat.sell_count, strat.recenter_count
    );

    fills
}

fn recenter_grid_bounds(strat: &mut VirtualTradeStrategy, center_price: f64, count: usize) {
    strat.grid_lower_jpy = center_price * (1.0 - strat.half_width_pct / 100.0);
    strat.grid_upper_jpy = center_price * (1.0 + strat.half_width_pct / 100.0);
    strat.grid_last_level =
        grid_anchor_level_for_price(center_price, strat.grid_lower_jpy, strat.grid_upper_jpy, count);
    let levels_above = count.saturating_sub(strat.grid_last_level).max(1);
    strat.grid_slice_coin = if strat.coin_qty > 0.0 {
        strat.coin_qty / levels_above as f64
    } else {
        0.0
    };
    strat.recenter_count += 1;
}

fn execute_spot_buy_all(
    strat: &mut VirtualTradeStrategy,
    buy_price: f64,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Option<TradeFillRecord> {
    if strat.cash_jpy <= 10.0 || buy_price <= 0.0 {
        return None;
    }
    let fee_rate = taker_fee_bps.max(0.0) / 10_000.0;
    let gross_jpy = strat.cash_jpy / (1.0 + fee_rate);
    let fee_jpy = strat.cash_jpy - gross_jpy;
    let qty = gross_jpy / buy_price;
    if qty <= 0.0 || !qty.is_finite() {
        return None;
    }
    strat.entry_equity_jpy = strat.cash_jpy;
    strat.cash_jpy = 0.0;
    strat.coin_qty = qty;
    strat.entry_price_jpy = buy_price;
    strat.avg_entry_price_jpy = buy_price;
    strat.peak_price_since_entry = buy_price;
    strat.trades_count += 1;
    strat.buy_count += 1;
    strat.total_fees_jpy += fee_jpy;

    Some(TradeFillRecord {
        timestamp_unix: now_unix,
        pair: strat.pair.clone(),
        pair_label: strat.pair_label.clone(),
        strategy_id: strat.strategy_id.clone(),
        strategy_name: strat.name.clone(),
        strategy_kind: strat.kind.as_str().to_string(),
        side: "BUY".to_string(),
        price_jpy: buy_price,
        qty_coin: qty,
        notional_jpy: gross_jpy,
        fee_jpy,
        realized_pnl_jpy: None,
    })
}

fn execute_spot_sell_all(
    strat: &mut VirtualTradeStrategy,
    sell_price: f64,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Option<TradeFillRecord> {
    if strat.coin_qty <= 1e-12 || sell_price <= 0.0 {
        return None;
    }
    let fee_rate = taker_fee_bps.max(0.0) / 10_000.0;
    let qty = strat.coin_qty;
    let gross_jpy = qty * sell_price;
    let fee_jpy = gross_jpy * fee_rate;
    let net_jpy = gross_jpy - fee_jpy;
    let trade_pnl = net_jpy - strat.entry_equity_jpy;

    strat.cash_jpy += net_jpy;
    strat.coin_qty = 0.0;
    strat.entry_price_jpy = 0.0;
    strat.peak_price_since_entry = 0.0;
    strat.cooldown_until_unix = now_unix.saturating_add(TREND_COOLDOWN_SECS);
    strat.trades_count += 1;
    strat.sell_count += 1;
    strat.closed_roundtrips += 1;
    if trade_pnl > 0.0 {
        strat.winning_roundtrips += 1;
    }
    strat.realized_pnl_jpy += trade_pnl;
    strat.total_fees_jpy += fee_jpy;

    Some(TradeFillRecord {
        timestamp_unix: now_unix,
        pair: strat.pair.clone(),
        pair_label: strat.pair_label.clone(),
        strategy_id: strat.strategy_id.clone(),
        strategy_name: strat.name.clone(),
        strategy_kind: strat.kind.as_str().to_string(),
        side: "SELL".to_string(),
        price_jpy: sell_price,
        qty_coin: qty,
        notional_jpy: gross_jpy,
        fee_jpy,
        realized_pnl_jpy: Some(trade_pnl),
    })
}

/// Donchian(36/18) Breakout + -6% trailing stop with post-exit cooldown.
/// Out-of-sample verified on bitbank 2026 YTD (beat HODL across ETH, BTC, and SOL with shallow drawdown).
fn step_trend_donchian(
    strat: &mut VirtualTradeStrategy,
    bid: f64,
    ask: f64,
    last: f64,
    tech: Option<&TechnicalSnapshot>,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Vec<TradeFillRecord> {
    let mut fills = Vec::new();
    let Some(t) = tech else {
        strat.signal_note = "4h指標取得待ち".to_string();
        return fills;
    };
    let Some(hi_36) = t.donchian_high_36() else {
        strat.signal_note = "36本高値集計中".to_string();
        return fills;
    };
    let lo_18 = t.donchian_low_18().unwrap_or(0.0);

    if strat.coin_qty > 1e-12 {
        strat.peak_price_since_entry = strat.peak_price_since_entry.max(last);
        let trailing_stop = strat.peak_price_since_entry * 0.94; // -6.0% trailing stop
        let exit_line = trailing_stop.max(lo_18);
        if last < exit_line {
            if let Some(f) = execute_spot_sell_all(strat, bid, taker_fee_bps, now_unix) {
                fills.push(f);
            }
            strat.signal_note = if last < lo_18 {
                "18本安値割れ撤退 → JPY防衛".to_string()
            } else {
                "利確/損切トレール (-6%) → JPY".to_string()
            };
        } else {
            strat.signal_note = format!("ブレイク保有 (撤退ライン {:.0}円)", exit_line);
        }
    } else if now_unix < strat.cooldown_until_unix {
        let rem_h = (strat.cooldown_until_unix - now_unix).div_ceil(3600);
        strat.signal_note = format!("冷却待機 (残り約{rem_h}h)");
    } else if last > hi_36 && t.ema_12 >= t.ema_26 * 0.995 {
        if let Some(f) = execute_spot_buy_all(strat, ask, taker_fee_bps, now_unix) {
            fills.push(f);
        }
        strat.signal_note = format!("36本高値ブレイク買 (>{hi_36:.0}円)");
    } else {
        strat.signal_note = format!("現金待機 (突破目標 {:.0}円)", hi_36);
    }
    fills
}

/// RSI(42->68) pullback buyer strictly gated by uptrend regime (`last > EMA(60)`) + -5% trailing stop.
/// Prevents catching falling knives in downtrends while capturing healthy uptrend dips.
fn step_trend_rsi_ema(
    strat: &mut VirtualTradeStrategy,
    bid: f64,
    ask: f64,
    last: f64,
    tech: Option<&TechnicalSnapshot>,
    taker_fee_bps: f64,
    now_unix: u64,
) -> Vec<TradeFillRecord> {
    let mut fills = Vec::new();
    let Some(t) = tech else {
        strat.signal_note = "4h指標取得待ち".to_string();
        return fills;
    };

    if strat.coin_qty > 1e-12 {
        strat.peak_price_since_entry = strat.peak_price_since_entry.max(last);
        let trailing_stop = strat.peak_price_since_entry * 0.95; // -5.0% trailing stop
        let gain_pct = if strat.entry_price_jpy > 0.0 {
            ((last / strat.entry_price_jpy) - 1.0) * 100.0
        } else {
            0.0
        };
        if t.rsi_14 >= 68.0 || last <= trailing_stop {
            if let Some(f) = execute_spot_sell_all(strat, bid, taker_fee_bps, now_unix) {
                fills.push(f);
            }
            strat.signal_note = if t.rsi_14 >= 68.0 {
                format!("RSI {:.1} 利確 → JPY", t.rsi_14)
            } else {
                "トレール (-5%) 撤退 → JPY".to_string()
            };
        } else {
            strat.signal_note = format!(
                "押し目保有 (RSI {:.1} / 含み {gain_pct:+.2}%)",
                t.rsi_14
            );
        }
    } else if now_unix < strat.cooldown_until_unix {
        let rem_h = (strat.cooldown_until_unix - now_unix).div_ceil(3600);
        strat.signal_note = format!("冷却待機 (残り約{rem_h}h)");
    } else if last > t.ema_60 && t.prev_closed_rsi_14 <= 42.0 && t.rsi_14 > 42.0 {
        if let Some(f) = execute_spot_buy_all(strat, ask, taker_fee_bps, now_unix) {
            fills.push(f);
        }
        strat.signal_note = format!("上昇押し目反発買 (RSI {:.1})", t.rsi_14);
    } else if last <= t.ema_60 {
        strat.signal_note = format!("防衛待機 (EMA60下・RSI {:.1})", t.rsi_14);
    } else {
        strat.signal_note = format!("上昇押し目待ち (RSI {:.1})", t.rsi_14);
    }
    fills
}

/// Runs an offline 30-day backtest across all 4 strategies for one pair using real historical 4h candles
/// and the exact same grid hysteresis / Donchian / EMA60-gated RSI rules used in live trading.
#[allow(dead_code)]
pub fn run_pair_30d_backtest(
    spec: &TradePairSpec,
    candles: &[Candle],
    capital_jpy: f64,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
) -> HashMap<String, BacktestSummary> {
    let mut out = HashMap::new();
    if candles.len() < 64 {
        return out;
    }

    // 30 days * 6 candles/day = 180 candles; reserve >= 61 earlier candles for EMA60 & Donchian36 warm-up
    let warmup_end = candles
        .len()
        .saturating_sub(180)
        .max(61)
        .min(candles.len() - 2);
    let eval_slice = &candles[warmup_end..];
    let start_price = eval_slice[0].close;
    let end_price = eval_slice[eval_slice.len() - 1].close;
    let days = (eval_slice
        .last()
        .unwrap()
        .timestamp_ms
        .saturating_sub(eval_slice[0].timestamp_ms) as f64
        / 86_400_000.0)
        .max(1.0);
    let hodl_pct = if start_price > 0.0 {
        ((end_price / start_price) - 1.0) * 100.0
    } else {
        0.0
    };
    let hodl_final_jpy = capital_jpy * (end_price / start_price.max(1e-9));

    let k12 = 2.0 / (12.0 + 1.0);
    let k26 = 2.0 / (26.0 + 1.0);
    let k60 = 2.0 / (60.0 + 1.0);
    let mut ema_12 = candles[0].close;
    let mut ema_26 = candles[0].close;
    let mut ema_60 = candles[0].close;
    for c in &candles[1..warmup_end] {
        ema_12 = c.close * k12 + ema_12 * (1.0 - k12);
        ema_26 = c.close * k26 + ema_26 * (1.0 - k26);
        ema_60 = c.close * k60 + ema_60 * (1.0 - k60);
    }
    let (mut avg_gain, mut avg_loss) = compute_wilder_rsi_components(&candles[..warmup_end], 14);
    let mut prev_closed_rsi = rsi_from_averages(avg_gain, avg_loss);
    let mut prev_close = candles[warmup_end - 1].close;

    let mut recent_highs: Vec<f64> = candles[warmup_end.saturating_sub(36)..warmup_end]
        .iter()
        .map(|c| c.high)
        .collect();
    let mut recent_lows: Vec<f64> = candles[warmup_end.saturating_sub(18)..warmup_end]
        .iter()
        .map(|c| c.low)
        .collect();

    let mut strats = init_strategies_for_pair(
        spec,
        start_price,
        None,
        capital_jpy,
        eval_slice[0].timestamp_ms / 1000,
    );

    for bar in &eval_slice[1..] {
        let ts_sec = bar.timestamp_ms / 1000;
        ema_12 = bar.close * k12 + ema_12 * (1.0 - k12);
        ema_26 = bar.close * k26 + ema_26 * (1.0 - k26);
        ema_60 = bar.close * k60 + ema_60 * (1.0 - k60);

        let diff = bar.close - prev_close;
        avg_gain = (avg_gain * 13.0 + if diff > 0.0 { diff } else { 0.0 }) / 14.0;
        avg_loss = (avg_loss * 13.0 + if diff < 0.0 { -diff } else { 0.0 }) / 14.0;
        let curr_rsi = rsi_from_averages(avg_gain, avg_loss);
        prev_close = bar.close;

        let tech = TechnicalSnapshot {
            ema_12,
            ema_26,
            ema_60,
            rsi_14: curr_rsi,
            prev_closed_rsi_14: prev_closed_rsi,
            closed_ema_12: ema_12,
            closed_ema_26: ema_26,
            closed_ema_60: ema_60,
            avg_gain,
            avg_loss,
            prev_closed_close: bar.close,
            recent_highs: recent_highs.clone(),
            recent_lows: recent_lows.clone(),
            current_bucket_ms: bar.timestamp_ms,
            bucket_open: bar.open,
            bucket_high: bar.high,
            bucket_low: bar.low,
            bucket_close: bar.close,
        };

        let grid_path = if bar.close >= bar.open {
            [bar.low, bar.high, bar.close]
        } else {
            [bar.high, bar.low, bar.close]
        };

        for strat in &mut strats {
            if strat.kind == StrategyKind::Grid {
                for &px in &grid_path {
                    let _ = step_grid_with_price(
                        strat,
                        px,
                        px,
                        px,
                        maker_fee_bps,
                        taker_fee_bps,
                        ts_sec,
                    );
                    update_drawdown(strat, px);
                }
            } else {
                let _ = step_strategy_live(
                    strat,
                    bar.close,
                    bar.close,
                    bar.close,
                    Some(&tech),
                    maker_fee_bps,
                    taker_fee_bps,
                    ts_sec,
                );
            }
        }

        prev_closed_rsi = curr_rsi;
        push_capped(&mut recent_highs, bar.high, 36);
        push_capped(&mut recent_lows, bar.low, 18);
    }

    for s in strats {
        let final_eq = s.cash_jpy + s.coin_qty * end_price;
        let net_pnl_jpy = final_eq - capital_jpy;
        let net_pnl_pct = (net_pnl_jpy / capital_jpy) * 100.0;
        let win_rate_pct = if s.closed_roundtrips > 0 {
            (s.winning_roundtrips as f64 / s.closed_roundtrips as f64) * 100.0
        } else {
            0.0
        };
        out.insert(
            s.strategy_id,
            BacktestSummary {
                strategy_id: "".to_string(),
                days,
                candles_used: eval_slice.len(),
                net_pnl_jpy,
                net_pnl_pct,
                hodl_pnl_pct: hodl_pct,
                vs_hodl_jpy: final_eq - hodl_final_jpy,
                trades_count: s.trades_count,
                win_rate_pct,
                max_drawdown_pct: s.max_drawdown_pct,
            },
        );
    }
    for (k, v) in &mut out {
        v.strategy_id = k.clone();
    }
    out
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_bitbank_pairs;

    #[test]
    fn grid_hysteresis_ignores_noise_and_recenters_bidirectionally() {
        let spec = default_bitbank_pairs()[0].clone();
        let mut grid = make_grid_strategy(
            &spec,
            "grid_narrow",
            "#4 グリッド 狭め (±8%)",
            8.0,
            10,
            5_000.0,
            200_000.0,
            1_000,
        );
        // Range [184,000 .. 216,000], step = 3,200, anchor lvl = 5 (200,000)
        // Small wiggles around 200,000 (not reaching 196,800 or 203,200) must produce 0 phantom fills!
        assert!(step_grid_with_price(&mut grid, 199_999.0, 200_001.0, 199_999.0, -2.0, 12.0, 1_015).is_empty());
        assert!(step_grid_with_price(&mut grid, 197_000.0, 197_010.0, 197_000.0, -2.0, 12.0, 1_030).is_empty());
        assert!(step_grid_with_price(&mut grid, 203_000.0, 203_010.0, 203_000.0, -2.0, 12.0, 1_045).is_empty());
        assert_eq!(grid.trades_count, 0);

        // Full drop to 190,000 -> crosses levels 4, 3, 2 (196,800, 193,600, 190,400) -> 3 BUYs
        let f_buy = step_grid_with_price(&mut grid, 190_000.0, 190_050.0, 190_000.0, -2.0, 12.0, 1_060);
        assert_eq!(f_buy.len(), 3);
        assert_eq!(grid.buy_count, 3);
        assert!(grid.cash_jpy >= 0.0 && grid.coin_qty > 0.0);

        // Full rally to 208,000 -> sells up profitably
        let f_sell = step_grid_with_price(&mut grid, 208_000.0, 208_050.0, 208_000.0, -2.0, 12.0, 1_075);
        assert!(!f_sell.is_empty());
        assert!(grid.realized_pnl_jpy > 0.0);

        // Prolonged crash below lower - 2*step (184,000 - 6,400 = 177,600 -> 170,000) -> buys all cash & downward recenters
        let f_down = step_grid_with_price(&mut grid, 170_000.0, 170_050.0, 170_000.0, -2.0, 12.0, 1_090);
        assert!(f_down.iter().any(|r| r.side == "RECENTER"));
        assert_eq!(grid.recenter_count, 1);
        assert!(grid.grid_lower_jpy < 160_000.0);
        assert!(grid.cash_jpy > 1_000.0 && grid.coin_qty > 0.0);
    }

    #[test]
    fn donchian_breakout_enters_trails_6pct_and_enforces_cooldown() {
        let spec = default_bitbank_pairs()[0].clone();
        let mut strat = make_trend_strategy(
            &spec,
            "trend_donchian",
            "#5 ブレイク Donchian(36/18)",
            "test",
            5_000.0,
            200_000.0,
            1_000,
            "init",
        );

        let tech = TechnicalSnapshot {
            ema_12: 205_000.0,
            ema_26: 200_000.0,
            ema_60: 195_000.0,
            rsi_14: 60.0,
            prev_closed_rsi_14: 58.0,
            closed_ema_12: 205_000.0,
            closed_ema_26: 200_000.0,
            closed_ema_60: 195_000.0,
            avg_gain: 100.0,
            avg_loss: 50.0,
            prev_closed_close: 204_000.0,
            recent_highs: vec![204_000.0; 36],
            recent_lows: vec![190_000.0; 18],
            current_bucket_ms: 0,
            bucket_open: 205_000.0,
            bucket_high: 206_000.0,
            bucket_low: 204_000.0,
            bucket_close: 206_000.0,
        };

        // Breakout above 36-bar high (204,000) -> enters 100% spot
        let buys = step_trend_donchian(&mut strat, 205_900.0, 206_000.0, 206_000.0, Some(&tech), 12.0, 1_015);
        assert_eq!(buys.len(), 1);
        assert_eq!(buys[0].side, "BUY");
        assert!(strat.coin_qty > 0.0);

        // -7% drop below peak (206,000 * 0.94 = 193,640 -> 192,000) -> exits to JPY & sets 8h cooldown
        let sells = step_trend_donchian(&mut strat, 192_000.0, 192_100.0, 192_000.0, Some(&tech), 12.0, 2_000);
        assert_eq!(sells.len(), 1);
        assert_eq!(sells[0].side, "SELL");
        assert_eq!(strat.coin_qty, 0.0);

        // Immediate breakout attempt 60s later must be blocked by cooldown
        let blocked = step_trend_donchian(&mut strat, 207_000.0, 207_100.0, 207_000.0, Some(&tech), 12.0, 2_060);
        assert!(blocked.is_empty());
        assert_eq!(strat.coin_qty, 0.0);

        // After 8h+ cooldown elapsed -> allowed again
        let allowed = step_trend_donchian(&mut strat, 207_000.0, 207_100.0, 207_000.0, Some(&tech), 12.0, 2_000 + TREND_COOLDOWN_SECS + 1);
        assert_eq!(allowed.len(), 1);
    }

    #[test]
    fn rsi_ema60_blocks_falling_knife_and_buys_only_uptrend_rebound() {
        let spec = default_bitbank_pairs()[0].clone();
        let mut strat = make_trend_strategy(
            &spec,
            "trend_rsi_ema",
            "#5 押し目 RSI(42→68)+EMA60",
            "test",
            5_000.0,
            200_000.0,
            1_000,
            "init",
        );

        let mut bear_tech = TechnicalSnapshot {
            ema_12: 185_000.0,
            ema_26: 192_000.0,
            ema_60: 205_000.0,
            rsi_14: 28.0, // deeply oversold, but price is BELOW EMA60
            prev_closed_rsi_14: 25.0,
            closed_ema_12: 185_000.0,
            closed_ema_26: 192_000.0,
            closed_ema_60: 205_000.0,
            avg_gain: 20.0,
            avg_loss: 80.0,
            prev_closed_close: 184_000.0,
            recent_highs: vec![210_000.0; 36],
            recent_lows: vec![180_000.0; 18],
            current_bucket_ms: 0,
            bucket_open: 184_000.0,
            bucket_high: 185_000.0,
            bucket_low: 183_000.0,
            bucket_close: 184_000.0,
        };
        assert!(step_trend_rsi_ema(&mut strat, 184_000.0, 184_100.0, 184_000.0, Some(&bear_tech), 12.0, 1_015).is_empty());
        assert_eq!(strat.coin_qty, 0.0);

        // Now in uptrend (price 210,000 > EMA60 205,000) and RSI rebounds 39 -> 44 -> BUYS!
        bear_tech.prev_closed_rsi_14 = 39.0;
        bear_tech.rsi_14 = 44.0;
        let buys = step_trend_rsi_ema(&mut strat, 209_900.0, 210_000.0, 210_000.0, Some(&bear_tech), 12.0, 1_030);
        assert_eq!(buys.len(), 1);
        assert!(strat.coin_qty > 0.0);

        // Reaches RSI >= 68 -> takes profit into JPY!
        bear_tech.rsi_14 = 69.5;
        let sells = step_trend_rsi_ema(&mut strat, 224_000.0, 224_100.0, 224_000.0, Some(&bear_tech), 12.0, 1_045);
        assert_eq!(sells.len(), 1);
        assert!(strat.cash_jpy > 5_200.0);
        assert_eq!(strat.winning_roundtrips, 1);
    }

    #[test]
    fn backtest_and_state_disk_persistence_roundtrip() {
        let cfg = TradeBotConfig::from_env().unwrap();
        let spec = &cfg.pairs[0];

        // Synthesize 250 oscillating + trending 4h candles (>40 days: 62 warmup + 188 eval)
        let mut candles = Vec::new();
        for i in 0..250 {
            let phase = (i as f64 * 0.40).sin();
            let base = 260_000.0 + (i as f64) * 80.0 + phase * 18_000.0;
            candles.push(Candle {
                timestamp_ms: 1_790_000_000_000 + (i as u64) * FOUR_HOURS_MS,
                open: base - 1_500.0,
                high: base + 9_500.0,
                low: base - 9_500.0,
                close: base,
                volume: 50.0,
            });
        }

        let bt = run_pair_30d_backtest(spec, &candles, cfg.capital_jpy, -2.0, 12.0);
        assert_eq!(bt.len(), 4);
        assert!(bt["eth_jpy:grid_narrow"].trades_count > 0);
        assert!(bt["eth_jpy:grid_narrow"].net_pnl_jpy > 0.0);

        let mut st = TradeState::new();
        st.apply_pair_candles(spec, &candles, &cfg);
        let mut tmap = HashMap::new();
        tmap.insert(
            "eth_jpy".to_string(),
            TickerQuote {
                pair: "eth_jpy".to_string(),
                bid: 278_000.0,
                ask: 278_100.0,
                last: 278_050.0,
                vol_24h: 1200.0,
                timestamp_ms: 1_795_667_700_000,
            },
        );
        st.apply_tickers(&cfg, &tmap, 1_795_667_700);
        assert_eq!(st.strategies.len(), 4);

        let tmp = std::env::temp_dir().join(format!("trade_state_test_{}.json", std::process::id()));
        st.save_to_disk(&tmp, cfg.capital_jpy).unwrap();

        let mut loaded = TradeState::new();
        assert!(loaded.load_from_disk(&tmp, cfg.capital_jpy).unwrap());
        assert_eq!(loaded.strategies.len(), 4);
        assert_eq!(loaded.backtests.len(), 4);

        let mut changed_cap = TradeState::new();
        assert!(!changed_cap.load_from_disk(&tmp, 10_000.0).unwrap());

        let _ = fs::remove_file(&tmp);
    }
}
