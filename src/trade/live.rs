use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::{
    bitbank_private::{AssetBalance, BitbankOrder, BitbankPrivateClient},
    config::{TradeBotConfig, TradeExecutionMode},
    engine::{unix_now_secs, TradeState},
    market::fetch_bitbank_tickers,
};

const MAX_MARKET_FALLBACK_SPREAD_PCT: f64 = 0.50;
const MAX_MARKET_FALLBACK_DRIFT_PCT: f64 = 0.80;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeLiveTelemetry {
    pub mode: String,
    pub can_go_live: bool,
    pub selected_pair: String,
    pub selected_pair_label: String,
    pub selected_preset_id: String,
    pub selected_preset_name: String,
    pub budget_jpy: f64,
    pub auto_recenter: bool,
    pub jpy_free: f64,
    pub jpy_locked: f64,
    pub coin_symbol: String,
    pub coin_free: f64,
    pub coin_locked: f64,
    pub account_pair_equity_jpy: f64,
    pub grid_lower_jpy: Option<f64>,
    pub grid_upper_jpy: Option<f64>,
    pub grid_step_jpy: Option<f64>,
    pub order_qty_coin: f64,
    pub open_buy_orders: usize,
    pub open_sell_orders: usize,
    pub active_order_ids_count: usize,
    pub live_fills_count: u64,
    pub live_realized_pnl_jpy: f64,
    pub initial_live_equity_jpy: Option<f64>,
    pub current_drawdown_pct: f64,
    pub max_drawdown_pct: f64,
    pub daily_orders_placed: u32,
    pub max_daily_orders: u32,
    pub consecutive_errors: u32,
    pub circuit_breaker_tripped: bool,
    pub circuit_breaker_reason: Option<String>,
    pub last_status_message: Option<String>,
}

impl TradeLiveTelemetry {
    pub fn from_config(config: &TradeBotConfig) -> Self {
        let (coin_symbol, pair_label) = pair_symbol_and_label(&config.live_pair);
        let can_go_live =
            config.bitbank_api_key.is_some() && config.bitbank_api_secret.is_some();
        Self {
            mode: config.execution_mode.label().to_string(),
            can_go_live,
            selected_pair: config.live_pair.clone(),
            selected_pair_label: pair_label.to_string(),
            selected_preset_id: config.live_preset_id.clone(),
            selected_preset_name: preset_spec(&config.live_preset_id).2.to_string(),
            budget_jpy: config.live_budget_jpy,
            auto_recenter: config.live_auto_recenter,
            jpy_free: 0.0,
            jpy_locked: 0.0,
            coin_symbol: coin_symbol.to_string(),
            coin_free: 0.0,
            coin_locked: 0.0,
            account_pair_equity_jpy: 0.0,
            grid_lower_jpy: None,
            grid_upper_jpy: None,
            grid_step_jpy: None,
            order_qty_coin: 0.0,
            open_buy_orders: 0,
            open_sell_orders: 0,
            active_order_ids_count: 0,
            live_fills_count: 0,
            live_realized_pnl_jpy: 0.0,
            initial_live_equity_jpy: None,
            current_drawdown_pct: 0.0,
            max_drawdown_pct: config.live_max_drawdown_pct,
            daily_orders_placed: 0,
            max_daily_orders: config.live_max_daily_orders,
            consecutive_errors: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            last_status_message: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedGridOrder {
    pub order_id: u64,
    pub level_idx: usize,
    pub side: String, // "buy" | "sell"
    pub price_jpy: f64,
    pub qty_coin: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TradeLiveDiskState {
    selected_pair: String,
    selected_preset_id: String,
    budget_jpy: f64,
    grid_lower_jpy: Option<f64>,
    grid_upper_jpy: Option<f64>,
    grid_count: usize,
    order_qty_coin: f64,
    tracked_orders: BTreeMap<usize, TrackedGridOrder>,
    live_fills_count: u64,
    live_realized_pnl_jpy: f64,
    initial_live_equity_jpy: Option<f64>,
    peak_live_equity_jpy: f64,
    utc_day: u64,
    daily_orders_placed: u32,
    last_recenter_unix: u64,
    #[serde(default)]
    grid_breakout_since_unix: Option<u64>,
    #[serde(default)]
    circuit_breaker_tripped: bool,
    #[serde(default)]
    circuit_breaker_reason: Option<String>,
}

#[derive(Debug)]
pub enum TradeControlAction {
    SetMode(TradeExecutionMode),
    SelectConfig {
        pair: Option<String>,
        preset_id: Option<String>,
        budget_jpy: Option<f64>,
    },
    Verify,
    CancelAll,
    ResetBreaker,
}

#[derive(Debug)]
pub struct TradeModeCommand {
    pub action: TradeControlAction,
    pub reply_tx: oneshot::Sender<Result<TradeLiveTelemetry, String>>,
}

pub struct TradeLiveManager {
    http: Client,
    client: Option<BitbankPrivateClient>,
    mode: TradeExecutionMode,
    selected_pair: String,
    selected_preset_id: String,
    budget_jpy: f64,
    grid_lower_jpy: Option<f64>,
    grid_upper_jpy: Option<f64>,
    grid_count: usize,
    order_qty_coin: f64,
    tracked_orders: BTreeMap<usize, TrackedGridOrder>,
    live_fills_count: u64,
    live_realized_pnl_jpy: f64,
    initial_live_equity_jpy: Option<f64>,
    peak_live_equity_jpy: f64,
    utc_day: u64,
    daily_orders_placed: u32,
    last_recenter_unix: u64,
    grid_breakout_since_unix: Option<u64>,
    consecutive_errors: u32,
    circuit_breaker_tripped: bool,
    circuit_breaker_reason: Option<String>,
    last_status_message: Option<String>,
    last_balances: HashMap<String, AssetBalance>,
    last_active_orders: Vec<BitbankOrder>,
    last_sync_at: Instant,
}

impl TradeLiveManager {
    pub fn initialize(http: Client, config: &TradeBotConfig) -> Self {
        let client = match (
            config.bitbank_api_key.clone(),
            config.bitbank_api_secret.clone(),
        ) {
            (Some(k), Some(s)) => Some(BitbankPrivateClient::new(http.clone(), k, s)),
            _ => None,
        };

        let mut mgr = Self {
            http,
            client,
            mode: if config.execution_mode == TradeExecutionMode::Live
                && config.bitbank_api_key.is_some()
                && config.bitbank_api_secret.is_some()
            {
                TradeExecutionMode::Live
            } else {
                TradeExecutionMode::DryRun
            },
            selected_pair: config.live_pair.clone(),
            selected_preset_id: config.live_preset_id.clone(),
            budget_jpy: config.live_budget_jpy,
            grid_lower_jpy: None,
            grid_upper_jpy: None,
            grid_count: 10,
            order_qty_coin: 0.0,
            tracked_orders: BTreeMap::new(),
            live_fills_count: 0,
            live_realized_pnl_jpy: 0.0,
            initial_live_equity_jpy: None,
            peak_live_equity_jpy: 0.0,
            utc_day: current_utc_day(),
            daily_orders_placed: 0,
            last_recenter_unix: 0,
            grid_breakout_since_unix: None,
            consecutive_errors: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            last_status_message: None,
            last_balances: HashMap::new(),
            last_active_orders: Vec::new(),
            last_sync_at: Instant::now() - Duration::from_secs(120),
        };

        if let Err(err) = mgr.load_from_disk(&config.live_state_path, config) {
            warn!(
                path = %config.live_state_path.display(),
                error = %err,
                "Failed loading bitbank live state from disk; starting with defaults"
            );
        }
        if mgr.client.is_none() {
            mgr.mode = TradeExecutionMode::DryRun;
            mgr.last_status_message = Some(
                "未設定: .env.trade.bitbank に BITBANK_API_KEY / SECRET を設定するとワンボタンで bitbank 本番グリッドが稼働できます".to_string(),
            );
        } else {
            mgr.last_status_message = Some(match mgr.mode {
                TradeExecutionMode::Live => "本番 bitbank 現物グリッド (LIVE) 有効".to_string(),
                TradeExecutionMode::DryRun => {
                    "準備完了: 「API接続＆残高確認」または「本番グリッド開始」ボタンからすぐ起動できます".to_string()
                }
            });
        }
        mgr
    }

    pub fn build_telemetry(&self, config: &TradeBotConfig, sim: &TradeState) -> TradeLiveTelemetry {
        let mut t = TradeLiveTelemetry::from_config(config);
        let (coin_sym, pair_label) = pair_symbol_and_label(&self.selected_pair);
        let (_, _, preset_name) = preset_spec(&self.selected_preset_id);

        t.mode = if self.circuit_breaker_tripped {
            "CIRCUIT_BREAKER".to_string()
        } else {
            self.mode.label().to_string()
        };
        t.can_go_live = self.client.is_some();
        t.selected_pair = self.selected_pair.clone();
        t.selected_pair_label = pair_label.to_string();
        t.selected_preset_id = self.selected_preset_id.clone();
        t.selected_preset_name = preset_name.to_string();
        t.budget_jpy = self.budget_jpy;

        let jpy = self.last_balances.get("jpy");
        let coin = self.last_balances.get(&coin_sym.to_ascii_lowercase());
        t.jpy_free = jpy.map(|b| b.free_amount).unwrap_or(0.0);
        t.jpy_locked = jpy.map(|b| b.locked_amount).unwrap_or(0.0);
        t.coin_symbol = coin_sym.to_string();
        t.coin_free = coin.map(|b| b.free_amount).unwrap_or(0.0);
        t.coin_locked = coin.map(|b| b.locked_amount).unwrap_or(0.0);

        let last_px = sim
            .pairs
            .get(&self.selected_pair)
            .map(|p| p.last_jpy)
            .unwrap_or(0.0);
        let equity = (t.jpy_free + t.jpy_locked) + (t.coin_free + t.coin_locked) * last_px;
        t.account_pair_equity_jpy = equity;

        t.grid_lower_jpy = self.grid_lower_jpy;
        t.grid_upper_jpy = self.grid_upper_jpy;
        t.grid_step_jpy = match (self.grid_lower_jpy, self.grid_upper_jpy) {
            (Some(lo), Some(hi)) if self.grid_count > 0 && hi > lo => {
                Some((hi - lo) / self.grid_count as f64)
            }
            _ => None,
        };
        t.order_qty_coin = self.order_qty_coin;
        t.open_buy_orders = self
            .tracked_orders
            .values()
            .filter(|o| o.side == "buy")
            .count();
        t.open_sell_orders = self
            .tracked_orders
            .values()
            .filter(|o| o.side == "sell")
            .count();
        t.active_order_ids_count = self.last_active_orders.len();
        t.live_fills_count = self.live_fills_count;
        t.live_realized_pnl_jpy = self.live_realized_pnl_jpy;
        t.initial_live_equity_jpy = self.initial_live_equity_jpy;
        if self.peak_live_equity_jpy > 0.0 && equity > 0.0 {
            t.current_drawdown_pct =
                ((self.peak_live_equity_jpy - equity) / self.peak_live_equity_jpy * 100.0).max(0.0);
        }
        t.daily_orders_placed = self.daily_orders_placed;
        t.consecutive_errors = self.consecutive_errors;
        t.circuit_breaker_tripped = self.circuit_breaker_tripped;
        t.circuit_breaker_reason = self.circuit_breaker_reason.clone();
        t.last_status_message = self.last_status_message.clone();
        t
    }

    pub async fn handle_control_command(
        &mut self,
        config: &TradeBotConfig,
        sim: &TradeState,
        action: TradeControlAction,
    ) -> Result<TradeLiveTelemetry, String> {
        self.maybe_rollover_day();

        match action {
            TradeControlAction::SelectConfig {
                pair,
                preset_id,
                budget_jpy,
            } => {
                if self.mode == TradeExecutionMode::Live {
                    return Err(
                        "LIVE 稼働中は通貨ペアや設定を変更できません。先に「ドライラン (停止＆取消)」を押してください".to_string(),
                    );
                }
                if let Some(p) = pair {
                    let p_lc = p.trim().to_ascii_lowercase();
                    if config.pairs.iter().any(|spec| spec.pair == p_lc) {
                        self.selected_pair = p_lc;
                    } else {
                        return Err(format!("未対応のペア: {p}"));
                    }
                }
                if let Some(pid) = preset_id {
                    self.selected_preset_id = match pid.trim().to_ascii_lowercase().as_str() {
                        "grid_tight" => "grid_tight".to_string(),
                        "grid_wide" => "grid_wide".to_string(),
                        _ => "grid_std".to_string(),
                    };
                }
                if let Some(b) = budget_jpy {
                    if !b.is_finite() || b < 1_000.0 || b > 10_000_000.0 {
                        return Err("運用予算は 1,000円 〜 10,000,000円 の範囲で指定してください".to_string());
                    }
                    self.budget_jpy = b;
                }
                self.grid_breakout_since_unix = None;
                self.last_status_message = Some(format!(
                    "設定更新: {} / {} / 予算 {:.0}円",
                    pair_symbol_and_label(&self.selected_pair).1,
                    preset_spec(&self.selected_preset_id).2,
                    self.budget_jpy
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::ResetBreaker => {
                self.circuit_breaker_tripped = false;
                self.circuit_breaker_reason = None;
                self.consecutive_errors = 0;
                // Re-baseline equity & peak so post-withdrawal balance does not re-trip drawdown breaker
                let _ = self.sync_private_account().await;
                let (coin_sym, _) = pair_symbol_and_label(&self.selected_pair);
                let last_px = sim
                    .pairs
                    .get(&self.selected_pair)
                    .map(|p| p.last_jpy)
                    .unwrap_or(0.0);
                let eq_now = self.compute_pair_equity(coin_sym, last_px);
                self.initial_live_equity_jpy = if eq_now > 0.0 { Some(eq_now) } else { None };
                self.peak_live_equity_jpy = eq_now;
                if self.daily_orders_placed >= config.live_max_daily_orders {
                    self.daily_orders_placed = 0;
                }
                self.mode = TradeExecutionMode::DryRun;
                self.grid_breakout_since_unix = None;
                self.last_status_message = Some(format!(
                    "サーキットブレーカーを解除し、基準資産を現在残高 ({:.0}円) に再設定しました（DRY_RUN 待機中）",
                    eq_now
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::Verify => {
                self.sync_private_account().await.map_err(|e| format!("{e:#}"))?;
                let snap_pre = self.build_telemetry(config, sim);
                self.last_status_message = Some(format!(
                    "[API接続 OK] 日本円 フリー {:.0}円 (注文中 {:.0}円) | {} {:.4} | 発注中 {}件",
                    snap_pre.jpy_free,
                    snap_pre.jpy_locked,
                    snap_pre.coin_symbol,
                    snap_pre.coin_free + snap_pre.coin_locked,
                    snap_pre.active_order_ids_count
                ));
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::SetMode(TradeExecutionMode::DryRun) => {
                self.stop_and_cancel_grid(config).await;
                self.last_status_message = Some(
                    "DRY_RUN へ切り替え、Bot 管理中の全指値注文をキャンセルしました".to_string(),
                );
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::CancelAll => {
                let cancelled = self.cancel_all_pair_orders(config).await.map_err(|e| format!("{e:#}"))?;
                self.mode = TradeExecutionMode::DryRun;
                self.grid_breakout_since_unix = None;
                self.last_status_message = Some(format!(
                    "{} の未約定注文 {} 件をキャンセルし DRY_RUN へ停止しました",
                    pair_symbol_and_label(&self.selected_pair).1,
                    cancelled
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::SetMode(TradeExecutionMode::Live) => {
                if self.client.is_none() {
                    return Err(
                        ".env.trade.bitbank に BITBANK_API_KEY と BITBANK_API_SECRET を設定してから本番グリッドを開始してください".to_string(),
                    );
                }
                if self.circuit_breaker_tripped {
                    return Err(format!(
                        "サーキットブレーカー停止中のため LIVE 化できません: {}",
                        self.circuit_breaker_reason.as_deref().unwrap_or("上限到達")
                    ));
                }
                self.start_live_grid(config, sim)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
        }
    }

    pub async fn on_tick(&mut self, config: &TradeBotConfig, sim: &TradeState) {
        if self.client.is_none() {
            return;
        }
        self.maybe_rollover_day();

        let sync_interval = if self.mode == TradeExecutionMode::Live {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(60)
        };
        if self.last_sync_at.elapsed() < sync_interval {
            return;
        }

        if let Err(err) = self.sync_private_account().await {
            warn!(error = %err, "bitbank private account sync failed");
            if self.mode == TradeExecutionMode::Live && !self.circuit_breaker_tripped {
                self.consecutive_errors += 1;
                self.last_status_message = Some(format!(
                    "口座同期エラー ({}回目): {err:#}",
                    self.consecutive_errors
                ));
                if self.consecutive_errors >= 5 {
                    self.trip_breaker(
                        config,
                        format!("口座同期エラー {} 回連続により安全停止", self.consecutive_errors),
                    )
                    .await;
                }
            }
            return;
        }

        if self.mode != TradeExecutionMode::Live || self.circuit_breaker_tripped {
            return;
        }

        let Some(pair_mkt) = sim.pairs.get(&self.selected_pair) else {
            return;
        };
        let last_px = pair_mkt.last_jpy;
        let (coin_sym, _) = pair_symbol_and_label(&self.selected_pair);
        let equity = self.compute_pair_equity(coin_sym, last_px);
        if equity > self.peak_live_equity_jpy {
            self.peak_live_equity_jpy = equity;
        }

        if self.peak_live_equity_jpy > 0.0 && last_px > 0.0 && equity.is_finite() && equity >= 0.0 {
            let dd_pct =
                ((self.peak_live_equity_jpy - equity) / self.peak_live_equity_jpy) * 100.0;
            if dd_pct >= config.live_max_drawdown_pct {
                self.trip_breaker(
                    config,
                    format!(
                        "資産ドローダウン上限到達 (-{:.1}% >= 許容 -{:.1}%)",
                        dd_pct, config.live_max_drawdown_pct
                    ),
                )
                .await;
                return;
            }
        }

        if let Err(err) = self
            .process_filled_orders_and_recenter(config, pair_mkt.bid_jpy, pair_mkt.ask_jpy, last_px)
            .await
        {
            self.consecutive_errors += 1;
            error!(
                error = %err,
                consecutive_errors = self.consecutive_errors,
                "Live bitbank grid sync/counter-order error"
            );
            self.last_status_message = Some(format!(
                "グリッド同期エラー ({}回目): {err:#}",
                self.consecutive_errors
            ));
            if self.consecutive_errors >= 5 {
                self.trip_breaker(
                    config,
                    format!("API エラー {} 回連続により安全停止", self.consecutive_errors),
                )
                .await;
            }
        } else {
            self.consecutive_errors = 0;
        }
    }

    async fn sync_private_account(&mut self) -> Result<()> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow!("BITBANK_API_KEY / SECRET が未設定です"))?
            .clone();
        let (assets_res, orders_res) = tokio::join!(
            client.fetch_assets(),
            client.fetch_active_orders(&self.selected_pair)
        );
        self.last_balances = assets_res?;
        self.last_active_orders = orders_res?;
        self.last_sync_at = Instant::now();
        Ok(())
    }

    async fn start_live_grid(&mut self, config: &TradeBotConfig, sim: &TradeState) -> Result<()> {
        let pair_mkt = sim
            .pairs
            .get(&self.selected_pair)
            .ok_or_else(|| anyhow!("bitbank 相場データ ({}) を取得待ちです", self.selected_pair))?;
        let bid = pair_mkt.bid_jpy;
        let ask = pair_mkt.ask_jpy;
        let mid = (bid + ask) * 0.5;
        let (half_pct, grid_count, preset_name) = preset_spec(&self.selected_preset_id);

        // First check configured budget itself is feasible before touching orders
        let _ = validate_grid_feasibility(&self.selected_pair, self.budget_jpy, grid_count, mid)?;

        self.sync_private_account().await?;
        self.stop_existing_tracked_orders().await?;
        self.sync_private_account().await?;

        let (coin_sym, pair_label) = pair_symbol_and_label(&self.selected_pair);
        let jpy_free = self.last_balances.get("jpy").map(|b| b.free_amount).unwrap_or(0.0);
        let coin_free = self
            .last_balances
            .get(&coin_sym.to_ascii_lowercase())
            .map(|b| b.free_amount)
            .unwrap_or(0.0);

        let total_pair_avail_jpy = jpy_free + coin_free * mid;
        let effective_budget = self.budget_jpy.min(total_pair_avail_jpy * 0.98);
        let qty_per_rung = validate_grid_feasibility(
            &self.selected_pair,
            effective_budget,
            grid_count,
            mid,
        )
        .map_err(|_| {
            anyhow!(
                "bitbank 口座のフリー残高不足です（合計約 {:.0}円）。bitbank に日本円を入金してから再実行してください。",
                total_pair_avail_jpy
            )
        })?;

        let min_req = (qty_per_rung * mid) * 2.5;
        if total_pair_avail_jpy < min_req {
            return Err(anyhow!(
                "bitbank 口座のフリー残高不足です（合計約 {:.0}円 < 最小必要額 {:.0}円）。bitbank に日本円を入金してから再実行してください。",
                total_pair_avail_jpy, min_req
            ));
        }

        // Acquire ~48% base coin via Maker Post-Only limit first (-0.02% rebate), with quick fallback
        self.acquire_initial_coin_maker_first(effective_budget, coin_sym, bid, ask)
            .await?;

        let equity_now = self.compute_pair_equity(coin_sym, pair_mkt.last_jpy);
        // Only establish a baseline on first start (or zero peak); manual re-baselining uses ResetBreaker
        if should_rebaseline_trade_peak(self.initial_live_equity_jpy, self.peak_live_equity_jpy) {
            self.initial_live_equity_jpy = Some(equity_now);
            self.peak_live_equity_jpy = equity_now;
        } else if equity_now > self.peak_live_equity_jpy {
            self.peak_live_equity_jpy = equity_now;
        }

        let digits = pair_price_digits(&self.selected_pair);
        let lower = round_to_digits(mid * (1.0 - half_pct / 100.0), digits);
        let upper = round_to_digits(mid * (1.0 + half_pct / 100.0), digits);
        self.grid_lower_jpy = Some(lower);
        self.grid_upper_jpy = Some(upper);
        self.grid_count = grid_count;
        self.order_qty_coin = qty_per_rung;
        self.last_recenter_unix = unix_now_secs();
        self.grid_breakout_since_unix = None;

        let raw_qty = (effective_budget / grid_count.max(2) as f64) / mid;
        let waste_pct = grid_rounding_waste_pct(raw_qty, qty_per_rung);
        let waste_note = if waste_pct >= 20.0 {
            warn!(
                pair = %self.selected_pair,
                raw_qty,
                floored_qty = qty_per_rung,
                waste_pct,
                "High rounding waste on bitbank grid rung quantity; smaller-unit pairs (XRP/DOGE/SOL) recommended for small budgets"
            );
            format!(" | ※丸め余剰 {:.0}% (少額は XRP/DOGE/SOL 推奨)", waste_pct)
        } else {
            String::new()
        };

        let (placed_buys, placed_sells) = self
            .populate_grid_orders(config, lower, upper, grid_count, qty_per_rung, bid, ask)
            .await?;

        self.mode = TradeExecutionMode::Live;
        self.last_status_message = Some(format!(
            "[本番グリッド稼働中] {} {} | レンジ {}〜{}円 | 買{}本・売{}本 (Maker -0.02%){}",
            pair_label,
            preset_name,
            format_pair_price(lower, &self.selected_pair),
            format_pair_price(upper, &self.selected_pair),
            placed_buys,
            placed_sells,
            waste_note
        ));
        Ok(())
    }

    /// Acquires ~48% base coin using a Post-Only Maker limit order at best bid first (-0.02% rebate),
    /// polling briefly up to 6s and falling back to market only for any unfilled remainder.
    async fn acquire_initial_coin_maker_first(
        &mut self,
        effective_budget: f64,
        coin_sym: &str,
        bid: f64,
        ask: f64,
    ) -> Result<()> {
        let mid = (bid + ask) * 0.5;
        let jpy_free = self
            .last_balances
            .get("jpy")
            .map(|b| b.free_amount)
            .unwrap_or(0.0);
        let coin_free = self
            .last_balances
            .get(&coin_sym.to_ascii_lowercase())
            .map(|b| b.free_amount)
            .unwrap_or(0.0);
        let coin_val_jpy = coin_free * mid;
        if coin_val_jpy >= effective_budget * 0.35 || jpy_free <= effective_budget * 0.50 {
            return Ok(());
        }
        let target_buy_jpy = (effective_budget * 0.48 - coin_val_jpy).min(jpy_free * 0.90);
        let buy_qty = floor_4_decimals(target_buy_jpy / bid.max(0.001));
        if buy_qty < 0.0001 {
            return Ok(());
        }
        let Some(client) = self.client.clone() else {
            return Ok(());
        };

        let digits = pair_price_digits(&self.selected_pair);
        let maker_px = compute_safe_post_only_price("buy", bid, bid, ask, digits);
        let maker_px_str = format_pair_price(maker_px, &self.selected_pair);
        let mut remaining_qty = buy_qty;
        let mut maker_terminal = false;

        match client
            .place_limit_order(&self.selected_pair, "buy", &maker_px_str, buy_qty, true)
            .await
        {
            Ok(placed) => {
                self.daily_orders_placed += 1;
                let mut filled = false;
                for _ in 0..3 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Ok(status) = client.fetch_order(&self.selected_pair, placed.order_id).await {
                        remaining_qty = floor_4_decimals(status.remaining_amount);
                        if status.status == "FULLY_FILLED" || remaining_qty < 0.0001 {
                            filled = true;
                            maker_terminal = true;
                            remaining_qty = 0.0;
                            break;
                        }
                        if is_bitbank_order_terminal_for_fallback(&status.status) {
                            maker_terminal = true;
                            break;
                        }
                    }
                }
                if !filled && !maker_terminal {
                    if let Err(err) = client.cancel_order(&self.selected_pair, placed.order_id).await {
                        warn!(
                            pair = %self.selected_pair,
                            order_id = placed.order_id,
                            error = %err,
                            "Failed cancelling unfilled maker order before market fallback"
                        );
                    }
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        if let Ok(status) =
                            client.fetch_order(&self.selected_pair, placed.order_id).await
                        {
                            if is_bitbank_order_terminal_for_fallback(&status.status) {
                                remaining_qty = if status.status == "FULLY_FILLED" {
                                    0.0
                                } else {
                                    floor_4_decimals(status.remaining_amount)
                                };
                                maker_terminal = true;
                                break;
                            }
                        }
                    }
                    if !maker_terminal {
                        let msg = format!(
                            "初期 Maker 注文 (oid={}) の終了確認ができないため二重発注防止のため成行フォールバックを中止しました",
                            placed.order_id
                        );
                        warn!(pair = %self.selected_pair, order_id = placed.order_id, "{msg}");
                        self.last_status_message = Some(format!("⚠️ {msg}"));
                        return Err(anyhow!(msg));
                    }
                }
            }
            Err(err) => {
                warn!(
                    pair = %self.selected_pair,
                    error = %err,
                    "Initial maker limit order failed; verifying no active buy order remains before market fallback"
                );
                let active = client.fetch_active_orders(&self.selected_pair).await.map_err(|fe| {
                    let msg = format!(
                        "初期 Maker 注文失敗後の注文確認にも失敗したため成行フォールバックを中止しました: {fe:#}"
                    );
                    self.last_status_message = Some(format!("⚠️ {msg}"));
                    anyhow!(msg)
                })?;
                if active
                    .iter()
                    .any(|o| o.pair == self.selected_pair && o.side == "buy")
                {
                    let msg = "未約定の買い注文が残存しているため二重発注防止のため成行フォールバックを中止しました".to_string();
                    self.last_status_message = Some(format!("⚠️ {msg}"));
                    return Err(anyhow!(msg));
                }
            }
        }

        if remaining_qty >= 0.0001 {
            let tickers = fetch_bitbank_tickers(&self.http).await.map_err(|err| {
                warn!(pair = %self.selected_pair, error = %err, "Aborted market fallback: failed fetching fresh ticker");
                let msg = format!("板状況取得失敗のため成行フォールバックを中止しました: {err:#}");
                self.last_status_message = Some(format!("⚠️ 初期調達成行見送り: {msg}"));
                anyhow!(msg)
            })?;
            let quote = tickers.get(&self.selected_pair).ok_or_else(|| {
                let msg = format!("{} の最新板情報が見つからないため成行フォールバックを中止しました", self.selected_pair);
                warn!(pair = %self.selected_pair, "Aborted market fallback: pair ticker missing");
                self.last_status_message = Some(format!("⚠️ 初期調達成行見送り: {msg}"));
                anyhow!(msg)
            })?;
            let (spread_pct, drift_pct) = validate_market_fallback_slippage(
                ask,
                quote.bid,
                quote.ask,
                MAX_MARKET_FALLBACK_SPREAD_PCT,
                MAX_MARKET_FALLBACK_DRIFT_PCT,
            )
            .map_err(|err| {
                warn!(
                    pair = %self.selected_pair,
                    reference_ask = ask,
                    live_bid = quote.bid,
                    live_ask = quote.ask,
                    error = %err,
                    "Aborted bitbank market fallback due to slippage/spread guard"
                );
                self.last_status_message = Some(format!("⚠️ 初期調達成行見送り: {err:#}"));
                err
            })?;
            info!(
                pair = %self.selected_pair,
                remaining_qty,
                spread_pct,
                drift_pct,
                "Executing guarded bitbank market fallback for remaining initial coin"
            );
            client
                .place_market_order(&self.selected_pair, "buy", remaining_qty)
                .await?;
            self.daily_orders_placed += 1;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        self.sync_private_account().await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn populate_grid_orders(
        &mut self,
        config: &TradeBotConfig,
        lower: f64,
        upper: f64,
        grid_count: usize,
        qty_per_rung: f64,
        bid: f64,
        ask: f64,
    ) -> Result<(usize, usize)> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow!("No private client"))?
            .clone();
        let (coin_sym, _) = pair_symbol_and_label(&self.selected_pair);
        let mut avail_jpy = self
            .last_balances
            .get("jpy")
            .map(|b| b.free_amount)
            .unwrap_or(0.0)
            .min(self.budget_jpy);
        let mut avail_coin = self
            .last_balances
            .get(&coin_sym.to_ascii_lowercase())
            .map(|b| b.free_amount)
            .unwrap_or(0.0)
            .min(self.budget_jpy / ask.max(1.0));

        let order_qty = floor_4_decimals(qty_per_rung);
        if order_qty < 0.0001 {
            return Ok((0, 0));
        }
        let digits = pair_price_digits(&self.selected_pair);
        let levels = build_grid_levels(lower, upper, grid_count, (bid + ask) * 0.5, digits);
        let mut buys = 0usize;
        let mut sells = 0usize;

        for (lvl_idx, price_jpy) in levels {
            if self.daily_orders_placed >= config.live_max_daily_orders {
                break;
            }
            let px = price_jpy;
            let px_str = format_pair_price(px, &self.selected_pair);
            // Strict Post-Only margin from current top of book
            if px <= bid * 0.999 {
                let cost = px * order_qty;
                if avail_jpy >= cost * 1.005 {
                    match client
                        .place_limit_order(&self.selected_pair, "buy", &px_str, order_qty, true)
                        .await
                    {
                        Ok(ord) => {
                            avail_jpy -= cost;
                            self.daily_orders_placed += 1;
                            buys += 1;
                            self.tracked_orders.insert(
                                lvl_idx,
                                TrackedGridOrder {
                                    order_id: ord.order_id,
                                    level_idx: lvl_idx,
                                    side: "buy".to_string(),
                                    price_jpy,
                                    qty_coin: order_qty,
                                },
                            );
                        }
                        Err(err) => warn!(level = lvl_idx, price = %px_str, error = %err, "Failed placing live BUY rung"),
                    }
                }
            } else if px >= ask * 1.001 && avail_coin >= order_qty {
                match client
                    .place_limit_order(&self.selected_pair, "sell", &px_str, order_qty, true)
                    .await
                {
                    Ok(ord) => {
                        avail_coin -= order_qty;
                        self.daily_orders_placed += 1;
                        sells += 1;
                        self.tracked_orders.insert(
                            lvl_idx,
                            TrackedGridOrder {
                                order_id: ord.order_id,
                                level_idx: lvl_idx,
                                side: "sell".to_string(),
                                price_jpy,
                                qty_coin: order_qty,
                            },
                        );
                    }
                    Err(err) => warn!(level = lvl_idx, price = %px_str, error = %err, "Failed placing live SELL rung"),
                }
            }
        }
        Ok((buys, sells))
    }

    async fn process_filled_orders_and_recenter(
        &mut self,
        config: &TradeBotConfig,
        bid: f64,
        ask: f64,
        last_px: f64,
    ) -> Result<()> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow!("No private client"))?
            .clone();

        let active_ids: HashSet<u64> = self
            .last_active_orders
            .iter()
            .map(|o| o.order_id)
            .collect();

        let missing: Vec<(usize, TrackedGridOrder)> = self
            .tracked_orders
            .iter()
            .filter(|(_, ord)| !active_ids.contains(&ord.order_id))
            .map(|(lvl, ord)| (*lvl, ord.clone()))
            .collect();

        let mut changed = false;
        let mut fetch_errors = 0usize;

        for (lvl_idx, old_ord) in missing {
            let fetched = match client
                .fetch_order(&self.selected_pair, old_ord.order_id)
                .await
            {
                Ok(f) => f,
                Err(err) => {
                    warn!(
                        pair = %self.selected_pair,
                        order_id = old_ord.order_id,
                        level = lvl_idx,
                        error = %err,
                        "Failed fetching missing bitbank order; keeping order tracked"
                    );
                    fetch_errors += 1;
                    continue;
                }
            };
            if matches!(fetched.status.as_str(), "UNFILLED" | "PARTIALLY_FILLED") {
                continue;
            }
            self.tracked_orders.remove(&lvl_idx);
            changed = true;

            let filled_qty = floor_4_decimals(if fetched.executed_amount > 0.0 {
                fetched.executed_amount
            } else if fetched.status == "FULLY_FILLED" {
                old_ord.qty_coin
            } else {
                0.0
            });
            let is_partial_cancel =
                fetched.status == "CANCELED_PARTIALLY_FILLED" && filled_qty >= 0.0001;
            if (fetched.status != "FULLY_FILLED" && !is_partial_cancel) || filled_qty < 0.0001 {
                continue;
            }

            self.live_fills_count += 1;
            if self.daily_orders_placed >= config.live_max_daily_orders {
                warn!("Daily order cap reached; skipping counter-order placement");
                continue;
            }

            let digits = pair_price_digits(&self.selected_pair);
            let tick = 10_f64.powi(-(digits as i32));
            let Some((lo, hi)) = self.grid_lower_jpy.zip(self.grid_upper_jpy) else {
                continue;
            };
            let fill_px = if fetched.average_price > 0.0 {
                fetched.average_price
            } else {
                old_ord.price_jpy
            };
            let (counter_lvl, counter_side) = if old_ord.side == "buy" {
                (lvl_idx + 1, "sell")
            } else if lvl_idx > 0 {
                let buy_ref_px = level_price_jpy(lo, hi, self.grid_count, lvl_idx - 1, digits);
                self.live_realized_pnl_jpy += compute_bitbank_sell_pnl_jpy(
                    fill_px,
                    buy_ref_px,
                    filled_qty,
                    config.maker_fee_bps,
                );
                (lvl_idx - 1, "buy")
            } else {
                continue;
            };

            if counter_lvl > self.grid_count || self.tracked_orders.contains_key(&counter_lvl) {
                continue;
            }

            let raw_target_px = level_price_jpy(lo, hi, self.grid_count, counter_lvl, digits);
            let mut target_px =
                compute_safe_post_only_price(counter_side, raw_target_px, bid, ask, digits);
            let target_px_str = format_pair_price(target_px, &self.selected_pair);

            let mut placed_res = client
                .place_limit_order(
                    &self.selected_pair,
                    counter_side,
                    &target_px_str,
                    filled_qty,
                    true,
                )
                .await;

            // If top-of-book moved during HTTP transit (bitbank 70009), shift 0.05% away and retry once
            if let Err(ref err) = placed_res {
                if err.to_string().contains("70009") {
                    let bump = round_to_digits((target_px * 0.0005).max(tick), digits).max(tick);
                    target_px = if counter_side == "sell" {
                        round_to_digits(target_px + bump, digits)
                    } else {
                        round_to_digits((target_px - bump).max(tick), digits)
                    };
                    let retry_str = format_pair_price(target_px, &self.selected_pair);
                    placed_res = client
                        .place_limit_order(
                            &self.selected_pair,
                            counter_side,
                            &retry_str,
                            filled_qty,
                            true,
                        )
                        .await;
                }
            }

            match placed_res {
                Ok(new_ord) => {
                    self.daily_orders_placed += 1;
                    self.tracked_orders.insert(
                        counter_lvl,
                        TrackedGridOrder {
                            order_id: new_ord.order_id,
                            level_idx: counter_lvl,
                            side: counter_side.to_string(),
                            price_jpy: target_px,
                            qty_coin: filled_qty,
                        },
                    );
                    self.last_status_message = Some(format!(
                        "[約定＆反対注文完了] {} {} @ {}円 約定 → {} @ {}円 配置 (確定損益累計 {:+.1}円)",
                        old_ord.side.to_uppercase(),
                        filled_qty,
                        format_pair_price(fill_px, &self.selected_pair),
                        counter_side.to_uppercase(),
                        format_pair_price(target_px, &self.selected_pair),
                        self.live_realized_pnl_jpy
                    ));
                    info!(
                        filled_side = %old_ord.side,
                        filled_px = fill_px,
                        filled_qty,
                        counter_side,
                        counter_px = target_px,
                        slid = (target_px - raw_target_px).abs() > tick * 0.5,
                        "bitbank live grid counter-order placed"
                    );
                }
                Err(err) => warn!(error = %err, "Failed placing counter grid order"),
            }
        }

        // Smart Auto-Recenter:
        // - Upward breakout (> upper * 1.005 sustained >= 30m): pre-validate before cancelling, then rebuild grid
        // - Downward breakout (< lower * 0.995): HOLD open sell rungs to avoid selling low / whipsaw loss!
        if config.live_auto_recenter && self.daily_orders_placed + 4 < config.live_max_daily_orders {
            if let Some((lo, hi)) = self.grid_lower_jpy.zip(self.grid_upper_jpy) {
                let digits = pair_price_digits(&self.selected_pair);
                let now_unix = unix_now_secs();
                let broken_up = last_px > hi * 1.005;
                let (new_since, dwell_ready, dwell_changed) = update_trade_breakout_dwell(
                    self.grid_breakout_since_unix,
                    broken_up,
                    now_unix,
                    TRADE_RECENTER_DWELL_SECS,
                );
                self.grid_breakout_since_unix = new_since;
                if dwell_changed {
                    changed = true;
                }
                let cooldown_ok = now_unix.saturating_sub(self.last_recenter_unix) >= 1800;
                if broken_up && dwell_ready && cooldown_ok {
                    let (half_pct, grid_count, _) = preset_spec(&self.selected_preset_id);
                    let mid = (bid + ask) * 0.5;
                    let (coin_sym, pair_label) = pair_symbol_and_label(&self.selected_pair);
                    let est_jpy = self
                        .last_balances
                        .get("jpy")
                        .map(|b| b.free_amount + b.locked_amount)
                        .unwrap_or(0.0);
                    let est_coin = self
                        .last_balances
                        .get(&coin_sym.to_ascii_lowercase())
                        .map(|b| b.free_amount + b.locked_amount)
                        .unwrap_or(0.0);
                    let est_eff_budget = self.budget_jpy.min((est_jpy + est_coin * mid) * 0.98);
                    match validate_grid_feasibility(&self.selected_pair, est_eff_budget, grid_count, mid) {
                        Err(err) => {
                            warn!(
                                pair = %self.selected_pair,
                                mid,
                                est_eff_budget,
                                error = %err,
                                "Skipping bitbank recenter: pre-validation failed; keeping existing orders"
                            );
                        }
                        Ok(_) => {
                            info!(last_px, lo, hi, "Upward breakout confirmed (>=30m): auto-recentering & rebalancing live bitbank grid");
                            self.stop_existing_tracked_orders().await?;
                            self.sync_private_account().await?;
                            let avail_jpy = self
                                .last_balances
                                .get("jpy")
                                .map(|b| b.free_amount)
                                .unwrap_or(0.0);
                            let avail_coin = self
                                .last_balances
                                .get(&coin_sym.to_ascii_lowercase())
                                .map(|b| b.free_amount)
                                .unwrap_or(0.0);
                            let eff_budget = self.budget_jpy.min((avail_jpy + avail_coin * mid) * 0.98);
                            if let Ok(new_qty) = validate_grid_feasibility(
                                &self.selected_pair,
                                eff_budget,
                                grid_count,
                                mid,
                            ) {
                                if let Err(err) = self
                                    .acquire_initial_coin_maker_first(eff_budget, coin_sym, bid, ask)
                                    .await
                                {
                                    warn!(
                                        pair = %self.selected_pair,
                                        error = %err,
                                        "Initial coin acquisition during recenter aborted or failed"
                                    );
                                    self.last_status_message = Some(format!(
                                        "[上抜け再配置: 初期調達見送り] {err:#}"
                                    ));
                                }
                                let new_lo = round_to_digits(mid * (1.0 - half_pct / 100.0), digits);
                                let new_hi = round_to_digits(mid * (1.0 + half_pct / 100.0), digits);
                                self.grid_lower_jpy = Some(new_lo);
                                self.grid_upper_jpy = Some(new_hi);
                                self.grid_count = grid_count;
                                self.order_qty_coin = new_qty;
                                self.last_recenter_unix = now_unix;
                                self.grid_breakout_since_unix = None;
                                if let Ok((b_cnt, s_cnt)) = self
                                    .populate_grid_orders(config, new_lo, new_hi, grid_count, new_qty, bid, ask)
                                    .await
                                {
                                    self.last_status_message = Some(format!(
                                        "[上抜け自動再配置] {} 利確完了→新レンジ {}〜{}円 (買{}本・売{}本)",
                                        pair_label,
                                        format_pair_price(new_lo, &self.selected_pair),
                                        format_pair_price(new_hi, &self.selected_pair),
                                        b_cnt,
                                        s_cnt
                                    ));
                                }
                                changed = true;
                            }
                        }
                    }
                } else if last_px < lo * 0.995 && cooldown_ok {
                    // Preserve open sell rungs above current price; do not realize bottom loss
                    self.last_recenter_unix = now_unix;
                    self.last_status_message = Some(format!(
                        "[下抜け戻り待機] 現在 {}円 < 下限 {}円（安値売りを回避し保有現物の戻り利確を待機中）",
                        format_pair_price(last_px, &self.selected_pair),
                        format_pair_price(lo, &self.selected_pair)
                    ));
                    changed = true;
                }
            }
        }

        if changed {
            let _ = self.save_to_disk(&config.live_state_path);
        }
        if fetch_errors > 0 {
            return Err(anyhow!(
                "{fetch_errors} 件の注文ステータス取得に失敗しました（追跡継続中）"
            ));
        }
        Ok(())
    }

    async fn stop_and_cancel_grid(&mut self, _config: &TradeBotConfig) {
        self.mode = TradeExecutionMode::DryRun;
        if let Err(err) = self.stop_existing_tracked_orders().await {
            error!(pair = %self.selected_pair, error = %err, "Failed cancelling some tracked bitbank orders on stop");
        }
    }

    async fn cancel_order_ids_with_retry(&mut self, oids: HashSet<u64>) -> Result<usize> {
        let Some(client) = self.client.clone() else {
            self.tracked_orders.clear();
            return Ok(0);
        };
        let mut cancelled = 0usize;
        let mut failed_oids: HashSet<u64> = HashSet::new();
        for oid in oids {
            let mut ok = client.cancel_order(&self.selected_pair, oid).await.is_ok();
            if !ok {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Err(err) = client.cancel_order(&self.selected_pair, oid).await {
                    match client.fetch_order(&self.selected_pair, oid).await {
                        Ok(ord) if is_bitbank_order_terminal_for_fallback(&ord.status) => {
                            ok = true;
                        }
                        _ => {
                            error!(
                                pair = %self.selected_pair,
                                order_id = oid,
                                error = %err,
                                "Failed cancelling bitbank order after retry"
                            );
                            failed_oids.insert(oid);
                        }
                    }
                } else {
                    ok = true;
                }
            }
            if ok {
                cancelled += 1;
            }
        }
        self.tracked_orders
            .retain(|_, o| failed_oids.contains(&o.order_id));
        if !failed_oids.is_empty() {
            return Err(anyhow!(
                "{} 件の注文キャンセルに失敗しました",
                failed_oids.len()
            ));
        }
        Ok(cancelled)
    }

    async fn stop_existing_tracked_orders(&mut self) -> Result<usize> {
        let mut to_cancel: HashSet<u64> = self.tracked_orders.values().map(|o| o.order_id).collect();
        // Also cancel any orphaned exchange orders for the selected pair so funds never stay locked
        for ord in &self.last_active_orders {
            if ord.pair == self.selected_pair {
                to_cancel.insert(ord.order_id);
            }
        }
        self.cancel_order_ids_with_retry(to_cancel).await
    }

    async fn cancel_all_pair_orders(&mut self, _config: &TradeBotConfig) -> Result<usize> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow!("BITBANK_API_KEY / SECRET が未設定です"))?
            .clone();
        let active = client.fetch_active_orders(&self.selected_pair).await?;
        let mut to_cancel: HashSet<u64> = active.into_iter().map(|o| o.order_id).collect();
        for ord in self.tracked_orders.values() {
            to_cancel.insert(ord.order_id);
        }
        self.cancel_order_ids_with_retry(to_cancel).await
    }

    async fn trip_breaker(&mut self, config: &TradeBotConfig, reason: String) {
        self.circuit_breaker_tripped = true;
        self.circuit_breaker_reason = Some(reason.clone());
        self.mode = TradeExecutionMode::DryRun;
        match self.stop_existing_tracked_orders().await {
            Ok(_) => {
                self.last_status_message = Some(format!("安全装置発動（全注文取消済み）: {reason}"));
            }
            Err(err) => {
                error!(pair = %self.selected_pair, error = %err, "Partial cancel failure when tripping breaker");
                self.last_status_message = Some(format!(
                    "安全装置発動（一部注文取消失敗・手動確認要）: {reason}"
                ));
            }
        }
        let _ = self.save_to_disk(&config.live_state_path);
    }

    fn compute_pair_equity(&self, coin_sym: &str, coin_price_jpy: f64) -> f64 {
        let jpy = self
            .last_balances
            .get("jpy")
            .map(|b| b.free_amount + b.locked_amount)
            .unwrap_or(0.0);
        let coin = self
            .last_balances
            .get(&coin_sym.to_ascii_lowercase())
            .map(|b| b.free_amount + b.locked_amount)
            .unwrap_or(0.0);
        jpy + coin * coin_price_jpy
    }

    fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.utc_day {
            self.utc_day = today;
            self.daily_orders_placed = 0;
        }
    }

    fn load_from_disk(&mut self, path: &Path, config: &TradeBotConfig) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let d: TradeLiveDiskState = serde_json::from_str(&raw)?;
        if config.pairs.iter().any(|p| p.pair == d.selected_pair) {
            self.selected_pair = d.selected_pair;
        }
        self.selected_preset_id = d.selected_preset_id;
        self.budget_jpy = d.budget_jpy.max(1000.0);
        self.grid_lower_jpy = d.grid_lower_jpy;
        self.grid_upper_jpy = d.grid_upper_jpy;
        self.grid_count = d.grid_count.max(2);
        self.order_qty_coin = d.order_qty_coin;
        self.tracked_orders = d.tracked_orders;
        self.live_fills_count = d.live_fills_count;
        self.live_realized_pnl_jpy = d.live_realized_pnl_jpy;
        self.initial_live_equity_jpy = d.initial_live_equity_jpy;
        self.peak_live_equity_jpy = d.peak_live_equity_jpy;
        if d.utc_day == self.utc_day {
            self.daily_orders_placed = d.daily_orders_placed;
        }
        self.last_recenter_unix = d.last_recenter_unix;
        self.grid_breakout_since_unix = d.grid_breakout_since_unix;
        self.circuit_breaker_tripped = d.circuit_breaker_tripped;
        self.circuit_breaker_reason = d.circuit_breaker_reason;
        if self.circuit_breaker_tripped {
            self.mode = TradeExecutionMode::DryRun;
        }
        Ok(true)
    }

    fn save_to_disk(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = TradeLiveDiskState {
            selected_pair: self.selected_pair.clone(),
            selected_preset_id: self.selected_preset_id.clone(),
            budget_jpy: self.budget_jpy,
            grid_lower_jpy: self.grid_lower_jpy,
            grid_upper_jpy: self.grid_upper_jpy,
            grid_count: self.grid_count,
            order_qty_coin: self.order_qty_coin,
            tracked_orders: self.tracked_orders.clone(),
            live_fills_count: self.live_fills_count,
            live_realized_pnl_jpy: self.live_realized_pnl_jpy,
            initial_live_equity_jpy: self.initial_live_equity_jpy,
            peak_live_equity_jpy: self.peak_live_equity_jpy,
            utc_day: self.utc_day,
            daily_orders_placed: self.daily_orders_placed,
            last_recenter_unix: self.last_recenter_unix,
            grid_breakout_since_unix: self.grid_breakout_since_unix,
            circuit_breaker_tripped: self.circuit_breaker_tripped,
            circuit_breaker_reason: self.circuit_breaker_reason.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)?;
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
}

pub fn pair_symbol_and_label(pair: &str) -> (&'static str, &'static str) {
    match pair {
        "btc_jpy" => ("BTC", "BTC/JPY"),
        "sol_jpy" => ("SOL", "SOL/JPY"),
        "doge_jpy" => ("DOGE", "DOGE/JPY"),
        "xrp_jpy" => ("XRP", "XRP/JPY"),
        "sui_jpy" => ("SUI", "SUI/JPY"),
        "avax_jpy" => ("AVAX", "AVAX/JPY"),
        _ => ("ETH", "ETH/JPY"),
    }
}

/// Official bitbank `/v1/spot/pairs` `price_digits` precision per JPY pair.
pub fn pair_price_digits(pair: &str) -> u8 {
    match pair {
        "btc_jpy" | "eth_jpy" => 0,
        "sol_jpy" => 1,
        "doge_jpy" | "xrp_jpy" | "sui_jpy" | "avax_jpy" => 3,
        _ => 0,
    }
}

pub fn round_to_digits(val: f64, digits: u8) -> f64 {
    if !val.is_finite() {
        return 0.0;
    }
    let scale = 10_f64.powi(digits as i32);
    (val * scale).round() / scale
}

pub fn format_pair_price(val: f64, pair: &str) -> String {
    let digits = pair_price_digits(pair);
    let rounded = round_to_digits(val, digits);
    format!("{rounded:.prec$}", prec = digits as usize)
}

pub fn preset_spec(id: &str) -> (f64, usize, &'static str) {
    match id {
        "grid_tight" => (4.5, 10, "#4 攻め・狭め (±4.5% / 10本)"),
        "grid_wide" => (12.0, 12, "#4 広め (±12% / 12本)"),
        _ => (8.0, 10, "#4 標準 (±8% / 10本)"),
    }
}

pub fn floor_4_decimals(qty: f64) -> f64 {
    if !qty.is_finite() || qty <= 0.0 {
        return 0.0;
    }
    (qty * 10_000.0 + 1e-9).floor() / 10_000.0
}

pub fn should_rebaseline_trade_peak(
    initial_live_equity_jpy: Option<f64>,
    peak_live_equity_jpy: f64,
) -> bool {
    initial_live_equity_jpy.is_none() || peak_live_equity_jpy <= 0.0
}

pub fn is_bitbank_order_terminal_for_fallback(status: &str) -> bool {
    matches!(
        status,
        "FULLY_FILLED" | "CANCELED_UNFILLED" | "CANCELED_PARTIALLY_FILLED"
    )
}

pub fn compute_bitbank_sell_pnl_jpy(
    fill_px: f64,
    buy_ref_px: f64,
    filled_qty: f64,
    maker_fee_bps: f64,
) -> f64 {
    let spread_gain = (fill_px - buy_ref_px) * filled_qty;
    let fee_adjustment = fill_px * filled_qty * (-maker_fee_bps / 10_000.0);
    spread_gain + fee_adjustment
}

/// Validates that 1 grid slice >= bitbank's 0.0001 minimum order unit cleanly before risking orders.
pub fn validate_grid_feasibility(
    pair: &str,
    budget_jpy: f64,
    grid_count: usize,
    mid_price_jpy: f64,
) -> Result<f64> {
    if mid_price_jpy <= 0.0 || !mid_price_jpy.is_finite() {
        return Err(anyhow!("対象ペアの価格がまだ取得できていません"));
    }
    // Deploy up to half of budget on each side so each rung is budget / grid_count
    let per_rung_jpy = budget_jpy / (grid_count.max(2) as f64);
    let raw_qty = per_rung_jpy / mid_price_jpy;
    let qty = floor_4_decimals(raw_qty);
    if qty < 0.0001 {
        let min_budget = (0.0001 * mid_price_jpy * (grid_count as f64)).ceil();
        return Err(anyhow!(
            "{} の予算 {:.0}円 は最小注文単位 0.0001 未満になるため発注できません（最低必要予算 約 {:.0}円／少額 1,000円〜なら XRP/JPY・DOGE/JPY・SOL/JPY または ETH/JPY を選んでください）",
            pair_symbol_and_label(pair).1,
            budget_jpy,
            min_budget
        ));
    }
    Ok(qty)
}

/// Slides a counter-order price favorably when market moved past the nominal grid level
/// so `post_only: true` never crosses the book and no grid rung is ever dropped.
pub fn compute_safe_post_only_price(
    side: &str,
    target_px: f64,
    bid: f64,
    ask: f64,
    digits: u8,
) -> f64 {
    let scale = 10_f64.powi(digits as i32);
    let tick = 1.0 / scale;
    let bid_tick = (bid * scale).floor() / scale;
    let ask_tick = (ask * scale).ceil() / scale;
    let tgt = round_to_digits(target_px, digits);
    if side.eq_ignore_ascii_case("sell") {
        let min_safe = ask_tick.max(bid_tick + tick).max(tick);
        round_to_digits(tgt.max(min_safe), digits)
    } else {
        let max_safe = bid_tick.min((ask_tick - tick).max(tick)).max(tick);
        round_to_digits(tgt.min(max_safe).max(tick), digits)
    }
}

pub fn level_price_jpy(
    lower: f64,
    upper: f64,
    grid_count: usize,
    lvl: usize,
    digits: u8,
) -> f64 {
    let tick = 10_f64.powi(-(digits as i32));
    let count = grid_count.max(1) as f64;
    let raw = if lower.is_finite() && upper.is_finite() && lower > 0.0 && upper > lower {
        lower * (upper / lower).powf((lvl as f64) / count)
    } else {
        let step = (upper - lower) / count;
        lower + step * (lvl as f64)
    };
    round_to_digits(raw.max(tick), digits)
}

/// Builds geometric `(level_idx, price_jpy)` rungs skipping the single level closest to `mid_price`.
pub fn build_grid_levels(
    lower: f64,
    upper: f64,
    grid_count: usize,
    mid_price: f64,
    digits: u8,
) -> Vec<(usize, f64)> {
    let count = grid_count.max(1);
    let anchor = if lower.is_finite()
        && upper.is_finite()
        && mid_price.is_finite()
        && lower > 0.0
        && upper > lower
        && mid_price > 0.0
    {
        ((mid_price / lower).ln() / (upper / lower).ln() * (count as f64))
            .round()
            .clamp(0.0, count as f64) as usize
    } else {
        let step = (upper - lower) / count as f64;
        if step.abs() > 1e-12 {
            ((mid_price - lower) / step).round().clamp(0.0, count as f64) as usize
        } else {
            0
        }
    };
    (0..=count)
        .filter(|&lvl| lvl != anchor)
        .map(|lvl| (lvl, level_price_jpy(lower, upper, count, lvl, digits)))
        .collect()
}

pub const TRADE_RECENTER_DWELL_SECS: u64 = 1800;

/// Tracks continuous upward breakout dwell time before permitting an auto-recenter (wick filter).
/// Returns `(next_since_unix, dwell_confirmed, state_changed)`.
pub fn update_trade_breakout_dwell(
    prev_since_unix: Option<u64>,
    is_broken_up: bool,
    now_unix: u64,
    dwell_secs: u64,
) -> (Option<u64>, bool, bool) {
    if !is_broken_up {
        (None, false, prev_since_unix.is_some())
    } else if let Some(since) = prev_since_unix {
        (Some(since), now_unix.saturating_sub(since) >= dwell_secs, false)
    } else {
        (Some(now_unix), dwell_secs == 0, true)
    }
}

/// Returns the percentage of per-rung budget left unused due to bitbank's 0.0001 quantity floor.
pub fn grid_rounding_waste_pct(raw_qty: f64, floored_qty: f64) -> f64 {
    if !raw_qty.is_finite() || raw_qty <= 0.0 || !floored_qty.is_finite() || floored_qty < 0.0 {
        return 0.0;
    }
    (((raw_qty - floored_qty) / raw_qty) * 100.0).clamp(0.0, 100.0)
}

fn current_utc_day() -> u64 {
    unix_now_secs() / 86_400
}

/// Validates live bid/ask spread and upward price drift before falling back from Maker to a bitbank Market buy.
pub fn validate_market_fallback_slippage(
    reference_ask: f64,
    live_bid: f64,
    live_ask: f64,
    max_spread_pct: f64,
    max_drift_pct: f64,
) -> Result<(f64, f64)> {
    if !live_bid.is_finite() || !live_ask.is_finite() || live_bid <= 0.0 || live_ask < live_bid {
        return Err(anyhow!(
            "板価格が不正なため成行フォールバックを中止しました (bid={live_bid}, ask={live_ask})"
        ));
    }
    let spread_pct = ((live_ask - live_bid) / live_bid) * 100.0;
    let upward_drift_pct = if reference_ask.is_finite() && reference_ask > 0.0 {
        ((live_ask - reference_ask) / reference_ask) * 100.0
    } else {
        0.0
    };
    if spread_pct > max_spread_pct {
        return Err(anyhow!(
            "スプレッド拡大のため成行フォールバック中止 ({spread_pct:.2}% > 上限 {max_spread_pct:.2}%)"
        ));
    }
    if upward_drift_pct > max_drift_pct {
        return Err(anyhow!(
            "急騰・スリッページ超過のため成行フォールバック中止 (+{upward_drift_pct:.2}% > 上限 +{max_drift_pct:.2}%)"
        ));
    }
    Ok((spread_pct, upward_drift_pct))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_minimum_order_unit_across_pairs() {
        // 1,000 JPY budget works cleanly on SOL/JPY and ETH/JPY
        let sol_1k = validate_grid_feasibility("sol_jpy", 1000.0, 10, 20_000.0).unwrap();
        assert!((sol_1k - 0.0050).abs() < 1e-9);
        let eth_1k = validate_grid_feasibility("eth_jpy", 1000.0, 10, 270_000.0).unwrap();
        assert!((eth_1k - 0.0003).abs() < 1e-9);

        // ETH @ 270,000 JPY with 5,000 JPY / 10 rungs = 500 JPY -> 0.0018 ETH (>= 0.0001 OK!)
        let eth_qty = validate_grid_feasibility("eth_jpy", 5000.0, 10, 270_000.0).unwrap();
        assert!((eth_qty - 0.0018).abs() < 1e-9);

        // SOL @ 20,000 JPY with 5,000 JPY / 10 rungs = 500 JPY -> 0.0250 SOL (OK!)
        let sol_qty = validate_grid_feasibility("sol_jpy", 5000.0, 10, 20_000.0).unwrap();
        assert!((sol_qty - 0.0250).abs() < 1e-9);

        // BTC @ 10,000,000 JPY with 5,000 JPY / 10 rungs = 500 JPY -> 0.00005 BTC (< 0.0001 REJECTED cleanly!)
        let btc_err = validate_grid_feasibility("btc_jpy", 5000.0, 10, 10_000_000.0)
            .unwrap_err()
            .to_string();
        assert!(btc_err.contains("ETH/JPY"));

        // BTC @ 10,000,000 JPY with 15,000 JPY -> 0.0001 BTC (OK!)
        let btc_ok = validate_grid_feasibility("btc_jpy", 15000.0, 10, 10_000_000.0).unwrap();
        assert!((btc_ok - 0.0001).abs() < 1e-9);
    }

    #[test]
    fn builds_strictly_increasing_grid_levels_skipping_mid() {
        let levels = build_grid_levels(248_400.0, 291_600.0, 10, 270_000.0, 0);
        assert_eq!(levels.len(), 10); // 11 minus mid anchor level 5
        assert!(!levels.iter().any(|(idx, _)| *idx == 5));
        for w in levels.windows(2) {
            assert!(w[1].1 > w[0].1);
        }

        // High-vol decimal pair DOGE/JPY (~9.0 JPY, price_digits = 3, tight ±4.5%)
        let doge_lvls = build_grid_levels(8.595, 9.405, 10, 9.0, 3);
        assert_eq!(doge_lvls.len(), 10);
        for w in doge_lvls.windows(2) {
            assert!(w[1].1 > w[0].1);
        }
        assert_eq!(format_pair_price(9.1256, "doge_jpy"), "9.126");
        assert_eq!(format_pair_price(20_150.54, "sol_jpy"), "20150.5");
        assert_eq!(format_pair_price(270_000.4, "eth_jpy"), "270000");
    }

    #[test]
    fn slides_post_only_counter_order_prices_favorably_on_fast_moves() {
        // Normal placement (doesn't cross book) -> unchanged
        assert_eq!(
            compute_safe_post_only_price("sell", 275_000.0, 270_000.0, 270_100.0, 0),
            275_000.0
        );
        assert_eq!(
            compute_safe_post_only_price("buy", 265_000.0, 270_000.0, 270_100.0, 0),
            265_000.0
        );

        // Price surged above nominal sell target -> slides UP to best ask (extra profit + Maker safe)
        assert_eq!(
            compute_safe_post_only_price("sell", 272_000.0, 275_000.0, 275_100.0, 0),
            275_100.0
        );
        // Price dipped below nominal buy target -> slides DOWN to best bid (cheaper buy + Maker safe)
        assert_eq!(
            compute_safe_post_only_price("buy", 268_000.0, 264_900.0, 265_000.0, 0),
            264_900.0
        );
        // Tight 3-decimal DOGE/JPY spread stays strictly on passive side
        assert!((compute_safe_post_only_price("sell", 9.000, 9.000, 9.001, 3) - 9.001).abs() < 1e-9);
        assert!((compute_safe_post_only_price("buy", 9.001, 9.000, 9.001, 3) - 9.000).abs() < 1e-9);
    }

    #[test]
    fn checks_daily_rollover_and_equity_calculation() {
        let cfg = TradeBotConfig::from_env().unwrap();
        let http = Client::new();
        let mut mgr = TradeLiveManager::initialize(http, &cfg);
        mgr.daily_orders_placed = 42;
        mgr.last_balances.insert(
            "jpy".to_string(),
            AssetBalance {
                asset: "jpy".to_string(),
                free_amount: 2500.0,
                locked_amount: 500.0,
                onhand_amount: 3000.0,
            },
        );
        mgr.last_balances.insert(
            "eth".to_string(),
            AssetBalance {
                asset: "eth".to_string(),
                free_amount: 0.01,
                locked_amount: 0.0,
                onhand_amount: 0.01,
            },
        );
        let eq = mgr.compute_pair_equity("ETH", 270_000.0);
        assert!((eq - 5700.0).abs() < 1e-6);

        mgr.utc_day = mgr.utc_day.saturating_sub(1);
        mgr.maybe_rollover_day();
        assert_eq!(mgr.daily_orders_placed, 0);
    }

    #[test]
    fn guards_market_fallback_against_wide_spread_and_price_drift() {
        let ok = validate_market_fallback_slippage(270_000.0, 269_800.0, 270_200.0, 0.50, 0.80)
            .unwrap();
        assert!(ok.0 < 0.20);
        assert!(ok.1 < 0.10);

        // Spread 1.48% > 0.50% -> rejected
        let err_spread = validate_market_fallback_slippage(270_000.0, 270_000.0, 274_000.0, 0.50, 0.80)
            .unwrap_err()
            .to_string();
        assert!(err_spread.contains("スプレッド"));

        // Upward drift +1.2% > +0.80% -> rejected despite tight spread
        let err_drift = validate_market_fallback_slippage(270_000.0, 273_200.0, 273_300.0, 0.50, 0.80)
            .unwrap_err()
            .to_string();
        assert!(err_drift.contains("スリッページ"));
    }

    #[test]
    fn does_not_rebaseline_trade_peak_after_drawdown() {
        assert!(should_rebaseline_trade_peak(None, 0.0));
        assert!(should_rebaseline_trade_peak(Some(10_000.0), 0.0));
        assert!(!should_rebaseline_trade_peak(Some(10_000.0), 10_500.0));
    }

    #[test]
    fn computes_accurate_sell_pnl_without_step_inflation() {
        let loss = compute_bitbank_sell_pnl_jpy(269_000.0, 270_000.0, 0.001, -2.0);
        assert!((loss - (-1.0 + 269_000.0 * 0.001 * 0.0002)).abs() < 1e-9);
        let gain = compute_bitbank_sell_pnl_jpy(275_000.0, 270_000.0, 0.0005, -2.0);
        assert!((gain - (2.5 + 275_000.0 * 0.0005 * 0.0002)).abs() < 1e-9);
    }

    #[test]
    fn classifies_bitbank_terminal_order_statuses_for_fallback() {
        assert!(is_bitbank_order_terminal_for_fallback("FULLY_FILLED"));
        assert!(is_bitbank_order_terminal_for_fallback("CANCELED_UNFILLED"));
        assert!(is_bitbank_order_terminal_for_fallback("CANCELED_PARTIALLY_FILLED"));
        assert!(!is_bitbank_order_terminal_for_fallback("UNFILLED"));
        assert!(!is_bitbank_order_terminal_for_fallback("PARTIALLY_FILLED"));
    }

    #[test]
    fn persists_trade_breaker_state_with_legacy_defaults() {
        let cfg = TradeBotConfig::from_env().unwrap();
        let tmp_dir = std::env::temp_dir().join(format!("trade_live_test_{}", std::process::id()));
        let state_path = tmp_dir.join("trade_state.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        let mut mgr = TradeLiveManager::initialize(Client::new(), &cfg);
        mgr.circuit_breaker_tripped = true;
        mgr.circuit_breaker_reason = Some("test dd".to_string());
        mgr.save_to_disk(&state_path).unwrap();

        let mut loaded = TradeLiveManager::initialize(Client::new(), &cfg);
        loaded.mode = TradeExecutionMode::Live;
        assert!(loaded.load_from_disk(&state_path, &cfg).unwrap());
        assert!(loaded.circuit_breaker_tripped);
        assert_eq!(loaded.circuit_breaker_reason.as_deref(), Some("test dd"));
        assert_eq!(loaded.mode, TradeExecutionMode::DryRun);

        // Legacy JSON without circuit_breaker fields still deserializes cleanly
        let legacy_path = tmp_dir.join("legacy.json");
        fs::write(
            &legacy_path,
            r#"{
  "selected_pair": "eth_jpy",
  "selected_preset_id": "grid_std",
  "budget_jpy": 5000.0,
  "grid_lower_jpy": null,
  "grid_upper_jpy": null,
  "grid_count": 10,
  "order_qty_coin": 0.0018,
  "tracked_orders": {},
  "live_fills_count": 0,
  "live_realized_pnl_jpy": 0.0,
  "initial_live_equity_jpy": 5000.0,
  "peak_live_equity_jpy": 5000.0,
  "utc_day": 0,
  "daily_orders_placed": 0,
  "last_recenter_unix": 0
}"#,
        )
        .unwrap();
        let mut legacy = TradeLiveManager::initialize(Client::new(), &cfg);
        assert!(legacy.load_from_disk(&legacy_path, &cfg).unwrap());
        assert!(!legacy.circuit_breaker_tripped);
        assert!(legacy.circuit_breaker_reason.is_none());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn builds_uniform_percentage_geometric_bitbank_grid_levels() {
        let lo: f64 = 220_000.0;
        let hi: f64 = 280_000.0;
        let count = 10usize;
        let mut step_pcts = Vec::with_capacity(count);
        for i in 0..count {
            let p0 = level_price_jpy(lo, hi, count, i, 0);
            let p1 = level_price_jpy(lo, hi, count, i + 1, 0);
            step_pcts.push((p1 / p0 - 1.0) * 100.0);
        }
        let min_step = step_pcts.iter().copied().fold(f64::INFINITY, f64::min);
        let max_step = step_pcts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!((max_step - min_step) < 0.03);
    }

    #[test]
    fn enforces_continuous_breakout_dwell_and_persists_state() {
        let (s1, ready1, ch1) =
            update_trade_breakout_dwell(None, true, 1_000, TRADE_RECENTER_DWELL_SECS);
        assert_eq!(s1, Some(1_000));
        assert!(!ready1);
        assert!(ch1);

        let (s2, ready2, ch2) =
            update_trade_breakout_dwell(s1, true, 2_799, TRADE_RECENTER_DWELL_SECS);
        assert_eq!(s2, Some(1_000));
        assert!(!ready2);
        assert!(!ch2);

        let (s3, ready3, ch3) =
            update_trade_breakout_dwell(s2, false, 2_800, TRADE_RECENTER_DWELL_SECS);
        assert_eq!(s3, None);
        assert!(!ready3);
        assert!(ch3);

        let (s4, _, _) = update_trade_breakout_dwell(s3, true, 3_000, TRADE_RECENTER_DWELL_SECS);
        let (_, ready5, _) =
            update_trade_breakout_dwell(s4, true, 4_800, TRADE_RECENTER_DWELL_SECS);
        assert!(ready5);

        let cfg = TradeBotConfig::from_env().unwrap();
        let tmp_dir = std::env::temp_dir().join(format!(
            "trade_dwell_test_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let state_path = tmp_dir.join("trade_dwell.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        let mut mgr = TradeLiveManager::initialize(Client::new(), &cfg);
        mgr.grid_breakout_since_unix = Some(1_765_000_000);
        mgr.save_to_disk(&state_path).unwrap();

        let mut loaded = TradeLiveManager::initialize(Client::new(), &cfg);
        assert!(loaded.load_from_disk(&state_path, &cfg).unwrap());
        assert_eq!(loaded.grid_breakout_since_unix, Some(1_765_000_000));

        let raw = fs::read_to_string(&state_path).unwrap();
        let mut val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        val.as_object_mut().unwrap().remove("grid_breakout_since_unix");
        fs::write(&state_path, serde_json::to_string_pretty(&val).unwrap()).unwrap();

        let mut legacy = TradeLiveManager::initialize(Client::new(), &cfg);
        assert!(legacy.load_from_disk(&state_path, &cfg).unwrap());
        assert_eq!(legacy.grid_breakout_since_unix, None);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn computes_bitbank_rounding_waste_pct_accurately() {
        let waste_btc = grid_rounding_waste_pct(0.00015, floor_4_decimals(0.00015));
        assert!((waste_btc - 33.333333).abs() < 0.1);
        let waste_sol = grid_rounding_waste_pct(0.0250, floor_4_decimals(0.0250));
        assert!(waste_sol.abs() < 1e-9);
    }
}
