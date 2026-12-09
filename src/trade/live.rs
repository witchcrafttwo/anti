use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::Write as _,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::{
    bitbank_private::{
        is_definite_rejection_error, AssetBalance, BitbankOrder, BitbankPrivateClient,
    },
    config::{TradeBotConfig, TradeExecutionMode},
    engine::{unix_now_secs, TradeState},
    market::fetch_bitbank_tickers_from_base,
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
    #[serde(default)]
    pub unconfirmed_cancel_count: usize,
    #[serde(default)]
    pub unconfirmed_cancel_order_ids: Vec<u64>,
    #[serde(default)]
    pub pending_initial_acquisition_active: bool,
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
            unconfirmed_cancel_count: 0,
            unconfirmed_cancel_order_ids: Vec::new(),
            pending_initial_acquisition_active: false,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnconfirmedCancelOrder {
    pub pair: String,
    pub order_id: u64,
    #[serde(default)]
    pub bot_owned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInitialAcquisition {
    pub pair: String,
    pub coin_symbol: String,
    pub target_qty: f64,
    pub limit_price_jpy: f64,
    pub started_at_ms: u64,
    pub pre_coin_total: f64,
    pub pre_jpy_total: f64,
    #[serde(default)]
    pub pre_known_order_ids: Vec<u64>,
    #[serde(default)]
    pub pre_last_trade_id: Option<u64>,
    #[serde(default)]
    pub order_id: Option<u64>,
    #[serde(default)]
    pub resolved_deficit_qty: Option<f64>,
}

enum InitialAcqResolution {
    Resolved { deficit_qty: f64 },
    HoldUnknown(String),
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
    #[serde(default)]
    owned_order_ids: BTreeMap<String, BTreeSet<u64>>,
    #[serde(default)]
    unconfirmed_cancel_orders: Vec<UnconfirmedCancelOrder>,
    #[serde(default)]
    pending_initial_acquisition: Option<PendingInitialAcquisition>,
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
    owned_order_ids: BTreeMap<String, BTreeSet<u64>>,
    unconfirmed_cancel_orders: Vec<UnconfirmedCancelOrder>,
    pending_initial_acquisition: Option<PendingInitialAcquisition>,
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
    public_api_base: String,
    maker_poll_interval: Duration,
    retry_delay: Duration,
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
        Self::initialize_with_client(
            http,
            config,
            client,
            "https://public.bitbank.cc".to_string(),
            Duration::from_secs(2),
            Duration::from_millis(200),
        )
    }

    fn initialize_with_client(
        http: Client,
        config: &TradeBotConfig,
        client: Option<BitbankPrivateClient>,
        public_api_base: String,
        maker_poll_interval: Duration,
        retry_delay: Duration,
    ) -> Self {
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
            owned_order_ids: BTreeMap::new(),
            unconfirmed_cancel_orders: Vec::new(),
            pending_initial_acquisition: None,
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
            public_api_base,
            maker_poll_interval,
            retry_delay,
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
        } else if !mgr.unconfirmed_cancel_orders.is_empty() {
            mgr.last_status_message = Some(format!(
                "新規発注停止・取消未確認{}件（再起動後に取引所照会を継続中）",
                mgr.unconfirmed_cancel_orders.len()
            ));
        } else if mgr.pending_initial_acquisition.is_some() {
            mgr.last_status_message = Some(
                "初期調達保留中（再起動後に元の買い注文・約定・残高照合待ち）".to_string(),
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
        t.unconfirmed_cancel_count = self.unconfirmed_cancel_orders.len();
        t.unconfirmed_cancel_order_ids = self
            .unconfirmed_cancel_orders
            .iter()
            .map(|u| u.order_id)
            .collect();
        t.pending_initial_acquisition_active = self.pending_initial_acquisition.is_some();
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
                self.pending_initial_acquisition = None;
                // Re-baseline equity & peak so post-withdrawal balance does not re-trip drawdown breaker
                let _ = self.sync_private_account().await;
                let _ = self.reconcile_unconfirmed_cancels(config).await;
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
                self.last_status_message = Some(if !self.unconfirmed_cancel_orders.is_empty() {
                    format!(
                        "新規発注停止・取消未確認{}件（ブレーカー解除済み・残高 {:.0}円 / DRY_RUN 待機中）",
                        self.unconfirmed_cancel_orders.len(),
                        eq_now
                    )
                } else {
                    format!(
                        "サーキットブレーカーを解除し、基準資産を現在残高 ({:.0}円) に再設定しました（DRY_RUN 待機中）",
                        eq_now
                    )
                });
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::Verify => {
                self.sync_private_account().await.map_err(|e| format!("{e:#}"))?;
                let _ = self.reconcile_unconfirmed_cancels(config).await;
                let snap_pre = self.build_telemetry(config, sim);
                self.last_status_message = Some(if !self.unconfirmed_cancel_orders.is_empty() {
                    format!(
                        "新規発注停止・取消未確認{}件 | 日本円 フリー {:.0}円 (注文中 {:.0}円) | {} {:.4}",
                        self.unconfirmed_cancel_orders.len(),
                        snap_pre.jpy_free,
                        snap_pre.jpy_locked,
                        snap_pre.coin_symbol,
                        snap_pre.coin_free + snap_pre.coin_locked,
                    )
                } else {
                    format!(
                        "[API接続 OK] 日本円 フリー {:.0}円 (注文中 {:.0}円) | {} {:.4} | 発注中 {}件",
                        snap_pre.jpy_free,
                        snap_pre.jpy_locked,
                        snap_pre.coin_symbol,
                        snap_pre.coin_free + snap_pre.coin_locked,
                        snap_pre.active_order_ids_count
                    )
                });
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::SetMode(TradeExecutionMode::DryRun) => {
                self.mode = TradeExecutionMode::DryRun;
                self.grid_breakout_since_unix = None;
                let cancel_res = self.stop_existing_tracked_orders(config).await;
                let _ = self.save_to_disk(&config.live_state_path);
                self.last_status_message = Some(match cancel_res {
                    Ok(confirmed) if self.unconfirmed_cancel_orders.is_empty() => format!(
                        "DRY_RUN 停止・全注文取消済み（Bot管理注文 {confirmed} 件の終了を確認）"
                    ),
                    _ => format!(
                        "新規発注停止・取消未確認{}件（Bot管理注文の終了を取引所で再照会中）",
                        self.unconfirmed_cancel_orders.len().max(1)
                    ),
                });
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            TradeControlAction::CancelAll => {
                self.mode = TradeExecutionMode::DryRun;
                self.grid_breakout_since_unix = None;
                let pair_label = pair_symbol_and_label(&self.selected_pair).1;
                let outcome = self.cancel_all_pair_orders(config).await;
                let _ = self.save_to_disk(&config.live_state_path);
                match outcome {
                    Ok(confirmed) => {
                        self.last_status_message = Some(if self.unconfirmed_cancel_orders.is_empty() {
                            format!(
                                "全注文取消済み（{pair_label} の未約定注文 {confirmed} 件を終了確認・DRY_RUN 停止）"
                            )
                        } else {
                            format!(
                                "新規発注停止・取消未確認{}件（{pair_label} の注文終了を再照会中）",
                                self.unconfirmed_cancel_orders.len()
                            )
                        });
                        let _ = self.save_to_disk(&config.live_state_path);
                        Ok(self.build_telemetry(config, sim))
                    }
                    Err(err) => {
                        self.last_status_message = Some(if !self.unconfirmed_cancel_orders.is_empty() {
                            format!(
                                "新規発注停止・取消未確認{}件（{pair_label} の注文一覧取得エラー: {err:#}）",
                                self.unconfirmed_cancel_orders.len()
                            )
                        } else {
                            format!(
                                "新規発注停止・{pair_label} の未約定注文一覧照会に失敗しました（要再試行）: {err:#}"
                            )
                        });
                        let _ = self.save_to_disk(&config.live_state_path);
                        Err(format!("{err:#}"))
                    }
                }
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

        let sync_interval = if self.mode == TradeExecutionMode::Live
            || !self.unconfirmed_cancel_orders.is_empty()
        {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(60)
        };
        if self.last_sync_at.elapsed() < sync_interval {
            return;
        }

        if let Err(err) = self.sync_private_account().await {
            warn!(error = %err, "bitbank private account sync failed");
            if !self.unconfirmed_cancel_orders.is_empty() {
                let _ = self.reconcile_unconfirmed_cancels(config).await;
            }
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

        if !self.unconfirmed_cancel_orders.is_empty() {
            let _ = self.reconcile_unconfirmed_cancels(config).await;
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

    fn register_owned_order(&mut self, pair: &str, order_id: u64) {
        self.owned_order_ids
            .entry(pair.to_string())
            .or_default()
            .insert(order_id);
    }

    fn register_selected_owned_order(&mut self, order_id: u64) {
        let pair = self.selected_pair.clone();
        self.register_owned_order(&pair, order_id);
    }

    fn unregister_owned_order(&mut self, pair: &str, order_id: u64) {
        if let Some(set) = self.owned_order_ids.get_mut(pair) {
            set.remove(&order_id);
            if set.is_empty() {
                self.owned_order_ids.remove(pair);
            }
        }
    }

    fn unregister_selected_owned_order(&mut self, order_id: u64) {
        let pair = self.selected_pair.clone();
        self.unregister_owned_order(&pair, order_id);
    }

    fn is_owned_order(&self, pair: &str, order_id: u64) -> bool {
        (pair == self.selected_pair && self.tracked_orders.values().any(|o| o.order_id == order_id))
            || self
                .owned_order_ids
                .get(pair)
                .is_some_and(|set| set.contains(&order_id))
            || self
                .unconfirmed_cancel_orders
                .iter()
                .any(|u| u.pair == pair && u.order_id == order_id && u.bot_owned)
            || self
                .pending_initial_acquisition
                .as_ref()
                .is_some_and(|p| p.pair == pair && p.order_id == Some(order_id))
    }

    fn upsert_unconfirmed_cancel(&mut self, pair: &str, order_id: u64, bot_owned: bool) {
        if let Some(existing) = self
            .unconfirmed_cancel_orders
            .iter_mut()
            .find(|u| u.pair == pair && u.order_id == order_id)
        {
            existing.bot_owned |= bot_owned;
        } else {
            self.unconfirmed_cancel_orders.push(UnconfirmedCancelOrder {
                pair: pair.to_string(),
                order_id,
                bot_owned,
            });
        }
    }

    fn clear_confirmed_terminal_order(&mut self, pair: &str, order_id: u64) {
        self.tracked_orders.retain(|_, o| o.order_id != order_id);
        self.unregister_owned_order(pair, order_id);
        self.unconfirmed_cancel_orders
            .retain(|u| !(u.pair == pair && u.order_id == order_id));
    }

    async fn confirm_single_order_cancelled(
        &self,
        client: &BitbankPrivateClient,
        pair: &str,
        order_id: u64,
    ) -> bool {
        match client.cancel_order(pair, order_id).await {
            Ok(Some(ord)) if is_bitbank_order_terminal_for_fallback(&ord.status) => {
                return true;
            }
            Ok(_) | Err(_) => {}
        }
        if let Ok(ord) = client.fetch_order(pair, order_id).await {
            if is_bitbank_order_terminal_for_fallback(&ord.status) {
                return true;
            }
        }
        tokio::time::sleep(self.retry_delay).await;
        match client.cancel_order(pair, order_id).await {
            Ok(Some(ord)) if is_bitbank_order_terminal_for_fallback(&ord.status) => return true,
            Ok(_) => {}
            Err(err) => {
                error!(
                    pair,
                    order_id,
                    error = %err,
                    "Failed cancelling bitbank order after retry"
                );
            }
        }
        matches!(
            client.fetch_order(pair, order_id).await,
            Ok(ord) if is_bitbank_order_terminal_for_fallback(&ord.status)
        )
    }

    async fn reconcile_unconfirmed_cancels(&mut self, config: &TradeBotConfig) -> bool {
        if self.unconfirmed_cancel_orders.is_empty() {
            return true;
        }
        let Some(client) = self.client.clone() else {
            return false;
        };
        let initial_len = self.unconfirmed_cancel_orders.len();
        let snapshot = self.unconfirmed_cancel_orders.clone();
        let mut resolved_ids: Vec<(String, u64)> = Vec::new();

        for entry in snapshot {
            match client.fetch_order(&entry.pair, entry.order_id).await {
                Ok(ord) if is_bitbank_order_terminal_for_fallback(&ord.status) => {
                    resolved_ids.push((entry.pair, entry.order_id));
                }
                Ok(_) => {
                    if self
                        .confirm_single_order_cancelled(&client, &entry.pair, entry.order_id)
                        .await
                    {
                        resolved_ids.push((entry.pair, entry.order_id));
                    }
                }
                Err(err) => {
                    warn!(
                        pair = %entry.pair,
                        order_id = entry.order_id,
                        error = %err,
                        "Unconfirmed cancel order query still failed; continuing tracking"
                    );
                }
            }
        }

        let changed = !resolved_ids.is_empty();
        for (pair, oid) in resolved_ids {
            self.clear_confirmed_terminal_order(&pair, oid);
        }

        if self.unconfirmed_cancel_orders.is_empty() {
            self.last_status_message = Some(
                "新規発注停止・全注文取消済み（取消未確認注文の終了を取引所で確認しました）"
                    .to_string(),
            );
            let _ = self.save_to_disk(&config.live_state_path);
            true
        } else {
            self.last_status_message = Some(format!(
                "新規発注停止・取消未確認{}件（再照会を継続中）",
                self.unconfirmed_cancel_orders.len()
            ));
            if changed || self.unconfirmed_cancel_orders.len() != initial_len {
                let _ = self.save_to_disk(&config.live_state_path);
            }
            false
        }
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
        if !self.reconcile_unconfirmed_cancels(config).await {
            return Err(anyhow!(
                "新規発注停止・取消未確認{}件 が解消されるまで本番グリッドを開始できません",
                self.unconfirmed_cancel_orders.len()
            ));
        }

        if let Some(pending) = self.pending_initial_acquisition.clone() {
            if pending.pair != self.selected_pair {
                return Err(anyhow!(
                    "別ペア ({}) の初期調達状態が未解決のため {} を開始できません（ResetBreaker または同ペアで再試行してください）",
                    pending.pair,
                    self.selected_pair
                ));
            }
            if pending.resolved_deficit_qty.is_none() {
                match self.reconcile_pending_initial_acquisition(config, true).await {
                    InitialAcqResolution::Resolved { deficit_qty } => {
                        if let Some(ref mut p) = self.pending_initial_acquisition {
                            p.order_id = None;
                            p.resolved_deficit_qty = Some(deficit_qty);
                        }
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                    InitialAcqResolution::HoldUnknown(msg) => {
                        self.last_status_message = Some(format!("⚠️ {msg}"));
                        let _ = self.save_to_disk(&config.live_state_path);
                        return Err(anyhow!(msg));
                    }
                }
            }
        }

        self.stop_existing_tracked_orders(config).await?;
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
        self.acquire_initial_coin_maker_first(config, effective_budget, coin_sym, bid, ask)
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

    async fn reconcile_pending_initial_acquisition(
        &mut self,
        config: &TradeBotConfig,
        allow_cancel_active: bool,
    ) -> InitialAcqResolution {
        let Some(mut pending) = self.pending_initial_acquisition.clone() else {
            return InitialAcqResolution::Resolved { deficit_qty: 0.0 };
        };
        if let Some(deficit) = pending.resolved_deficit_qty {
            return InitialAcqResolution::Resolved {
                deficit_qty: floor_4_decimals(deficit.max(0.0)),
            };
        }
        let Some(client) = self.client.clone() else {
            return InitialAcqResolution::HoldUnknown(
                "初期調達照会用の取引所クライアントが未初期化のため調達を保留しました".to_string(),
            );
        };

        let since_ms = Some(pending.started_at_ms.saturating_sub(5_000));
        let (assets_res, active_res, trades_res) = tokio::join!(
            client.fetch_assets(),
            client.fetch_active_orders(&pending.pair),
            client.fetch_trade_history(&pending.pair, since_ms, Some(100))
        );

        let Ok(assets) = assets_res else {
            return InitialAcqResolution::HoldUnknown(
                "初期調達照会: 残高取得に失敗したため二重発注防止のため調達を保留しました"
                    .to_string(),
            );
        };
        let Ok(active_orders) = active_res else {
            return InitialAcqResolution::HoldUnknown(
                "初期調達照会: 未約定注文取得に失敗したため二重発注防止のため調達を保留しました"
                    .to_string(),
            );
        };
        let Ok(trades) = trades_res else {
            return InitialAcqResolution::HoldUnknown(
                "初期調達照会: 約定履歴取得に失敗したため二重発注防止のため調達を保留しました"
                    .to_string(),
            );
        };

        self.last_balances = assets;
        self.last_active_orders = active_orders.clone();
        self.last_sync_at = Instant::now();

        if pending.order_id.is_none() {
            // Check active orders first for our newly created buy order
            if let Some(found_active) = active_orders.iter().find(|o| {
                o.pair == pending.pair
                    && o.side == "buy"
                    && !pending.pre_known_order_ids.contains(&o.order_id)
                    && (o.ordered_at_ms == 0
                        || o.ordered_at_ms.saturating_add(5_000) >= pending.started_at_ms)
                    && ((o.start_amount - pending.target_qty).abs()
                        <= (pending.target_qty * 0.05).max(0.001)
                        || (o.price - pending.limit_price_jpy).abs()
                            <= pending.limit_price_jpy * 0.02)
            }) {
                pending.order_id = Some(found_active.order_id);
                self.register_owned_order(&pending.pair, found_active.order_id);
            } else {
                // Check recent buy trade history for an order ID not present before this acquisition
                let mut matched_oid: Option<u64> = None;
                for t in &trades {
                    if t.pair == pending.pair
                        && t.side == "buy"
                        && !pending.pre_known_order_ids.contains(&t.order_id)
                        && pending
                            .pre_last_trade_id
                            .is_none_or(|prev| t.trade_id > prev)
                        && (t.executed_at_ms == 0
                            || t.executed_at_ms.saturating_add(5_000) >= pending.started_at_ms)
                    {
                        matched_oid = Some(t.order_id);
                        break;
                    }
                }
                if let Some(cand_oid) = matched_oid {
                    if let Ok(ord) = client.fetch_order(&pending.pair, cand_oid).await {
                        if ord.side == "buy" {
                            pending.order_id = Some(cand_oid);
                            self.register_owned_order(&pending.pair, cand_oid);
                        }
                    } else {
                        self.pending_initial_acquisition = Some(pending);
                        let _ = self.save_to_disk(&config.live_state_path);
                        return InitialAcqResolution::HoldUnknown(
                            "初期調達照会: 約定履歴から注文IDを検出しましたが注文詳細の取得に失敗したため調達を保留しました"
                                .to_string(),
                        );
                    }
                }
            }
            if pending.order_id.is_some() {
                self.pending_initial_acquisition = Some(pending.clone());
                let _ = self.save_to_disk(&config.live_state_path);
            }
        }

        if let Some(oid) = pending.order_id {
            let mut ord = match client.fetch_order(&pending.pair, oid).await {
                Ok(o) => o,
                Err(err) => {
                    return InitialAcqResolution::HoldUnknown(format!(
                        "初期調達注文 (oid={oid}) の状態照会に失敗したため二重発注防止のため調達を保留しました: {err:#}"
                    ));
                }
            };

            if !is_bitbank_order_terminal_for_fallback(&ord.status) {
                if !allow_cancel_active {
                    return InitialAcqResolution::HoldUnknown(format!(
                        "初期調達注文 (oid={oid}, status={}) の終了未確定のため調達を保留中です",
                        ord.status
                    ));
                }
                let _ = client.cancel_order(&pending.pair, oid).await;
                let mut confirmed_ord = None;
                for _ in 0..2 {
                    tokio::time::sleep(self.retry_delay).await;
                    if let Ok(o) = client.fetch_order(&pending.pair, oid).await {
                        if is_bitbank_order_terminal_for_fallback(&o.status) {
                            confirmed_ord = Some(o);
                            break;
                        }
                    }
                }
                let Some(term_ord) = confirmed_ord else {
                    return InitialAcqResolution::HoldUnknown(format!(
                        "初期調達注文 (oid={oid}) の取消・終了確認ができないため二重発注防止のため成行補填を保留しました"
                    ));
                };
                ord = term_ord;
            }

            self.unregister_owned_order(&pending.pair, oid);

            // Re-fetch assets & trades after terminal confirmation if the order had filled or was cancelled just now
            let (post_assets, post_trades) = tokio::join!(
                client.fetch_assets(),
                client.fetch_trade_history(&pending.pair, since_ms, Some(100))
            );
            if let Ok(a) = post_assets {
                self.last_balances = a;
            }
            let final_trades = post_trades.unwrap_or(trades);

            let order_filled = if ord.executed_amount > 0.0 {
                ord.executed_amount
            } else if ord.status == "FULLY_FILLED" {
                if ord.start_amount > 0.0 {
                    ord.start_amount
                } else {
                    pending.target_qty
                }
            } else {
                0.0
            };
            let trades_filled: f64 = final_trades
                .iter()
                .filter(|t| t.order_id == oid)
                .map(|t| t.amount)
                .sum();
            let coin_now = self
                .last_balances
                .get(&pending.coin_symbol.to_ascii_lowercase())
                .map(|b| b.free_amount + b.locked_amount)
                .unwrap_or(0.0);
            let balance_delta = (coin_now - pending.pre_coin_total).max(0.0);

            let confirmed_filled = floor_4_decimals(
                order_filled
                    .max(trades_filled)
                    .max(balance_delta)
                    .min(pending.target_qty),
            );
            let deficit_qty = floor_4_decimals((pending.target_qty - confirmed_filled).max(0.0));
            return InitialAcqResolution::Resolved { deficit_qty };
        }

        // Order ID is still unknown: only conclude 0 deficit if balance increase already proves full fill.
        let coin_now = self
            .last_balances
            .get(&pending.coin_symbol.to_ascii_lowercase())
            .map(|b| b.free_amount + b.locked_amount)
            .unwrap_or(0.0);
        let balance_delta = (coin_now - pending.pre_coin_total).max(0.0);
        if balance_delta >= pending.target_qty - 0.0001 {
            return InitialAcqResolution::Resolved { deficit_qty: 0.0 };
        }

        InitialAcqResolution::HoldUnknown(
            "初期調達指値の約定結果が未確認（未約定・約定履歴・残高の照合で終了未確定）のため二重発注防止のため調達を保留しました"
                .to_string(),
        )
    }

    /// Acquires ~48% base coin using a Post-Only Maker limit order at best bid first (-0.02% rebate),
    /// polling briefly and reconciling order/trades/balances before any market fallback for the deficit.
    async fn acquire_initial_coin_maker_first(
        &mut self,
        config: &TradeBotConfig,
        effective_budget: f64,
        coin_sym: &str,
        bid: f64,
        ask: f64,
    ) -> Result<()> {
        let Some(client) = self.client.clone() else {
            return Ok(());
        };

        let mut deficit_qty = 0.0;
        let mut need_reconcile_only = false;

        if self.pending_initial_acquisition.is_some() {
            need_reconcile_only = true;
        } else {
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

            let digits = pair_price_digits(&self.selected_pair);
            let maker_px = compute_safe_post_only_price("buy", bid, bid, ask, digits);
            let maker_px_str = format_pair_price(maker_px, &self.selected_pair);

            let pre_coin_total = self
                .last_balances
                .get(&coin_sym.to_ascii_lowercase())
                .map(|b| b.free_amount + b.locked_amount)
                .unwrap_or(0.0);
            let pre_jpy_total = self
                .last_balances
                .get("jpy")
                .map(|b| b.free_amount + b.locked_amount)
                .unwrap_or(0.0);
            let pre_known_order_ids: Vec<u64> = self
                .last_active_orders
                .iter()
                .filter(|o| o.pair == self.selected_pair && o.side == "buy")
                .map(|o| o.order_id)
                .collect();
            let pre_last_trade_id = client
                .fetch_trade_history(&self.selected_pair, None, Some(20))
                .await
                .ok()
                .and_then(|ts| ts.iter().map(|t| t.trade_id).max());
            let started_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            self.pending_initial_acquisition = Some(PendingInitialAcquisition {
                pair: self.selected_pair.clone(),
                coin_symbol: coin_sym.to_string(),
                target_qty: buy_qty,
                limit_price_jpy: maker_px,
                started_at_ms,
                pre_coin_total,
                pre_jpy_total,
                pre_known_order_ids,
                pre_last_trade_id,
                order_id: None,
                resolved_deficit_qty: None,
            });
            let _ = self.save_to_disk(&config.live_state_path);

            match client
                .place_limit_order(&self.selected_pair, "buy", &maker_px_str, buy_qty, true)
                .await
            {
                Ok(placed) => {
                    self.daily_orders_placed += 1;
                    self.register_selected_owned_order(placed.order_id);
                    if let Some(ref mut p) = self.pending_initial_acquisition {
                        p.order_id = Some(placed.order_id);
                    }
                    let _ = self.save_to_disk(&config.live_state_path);

                    let mut terminal_ord = None;
                    for _ in 0..3 {
                        tokio::time::sleep(self.maker_poll_interval).await;
                        if let Ok(status) =
                            client.fetch_order(&self.selected_pair, placed.order_id).await
                        {
                            if status.status == "FULLY_FILLED"
                                || is_bitbank_order_terminal_for_fallback(&status.status)
                                || floor_4_decimals(status.remaining_amount) < 0.0001
                            {
                                terminal_ord = Some(status);
                                break;
                            }
                        }
                    }

                    if terminal_ord.is_none() {
                        if let Err(err) =
                            client.cancel_order(&self.selected_pair, placed.order_id).await
                        {
                            warn!(
                                pair = %self.selected_pair,
                                order_id = placed.order_id,
                                error = %err,
                                "Failed cancelling unfilled maker order before market fallback"
                            );
                        }
                        for _ in 0..2 {
                            tokio::time::sleep(self.retry_delay).await;
                            if let Ok(status) =
                                client.fetch_order(&self.selected_pair, placed.order_id).await
                            {
                                if is_bitbank_order_terminal_for_fallback(&status.status) {
                                    terminal_ord = Some(status);
                                    break;
                                }
                            }
                        }
                    }

                    let Some(ord) = terminal_ord else {
                        let msg = format!(
                            "初期 Maker 注文 (oid={}) の終了確認ができないため二重発注防止のため成行フォールバックを保留しました",
                            placed.order_id
                        );
                        warn!(pair = %self.selected_pair, order_id = placed.order_id, "{msg}");
                        self.last_status_message = Some(format!("⚠️ {msg}"));
                        let _ = self.save_to_disk(&config.live_state_path);
                        return Err(anyhow!(msg));
                    };

                    self.unregister_selected_owned_order(placed.order_id);
                    let filled_qty = floor_4_decimals(if ord.executed_amount > 0.0 {
                        ord.executed_amount
                    } else if ord.status == "FULLY_FILLED" {
                        buy_qty
                    } else {
                        0.0
                    });
                    deficit_qty = floor_4_decimals((buy_qty - filled_qty).max(0.0));
                    if let Some(ref mut p) = self.pending_initial_acquisition {
                        p.order_id = None;
                        p.resolved_deficit_qty = Some(deficit_qty);
                    }
                    let _ = self.save_to_disk(&config.live_state_path);
                }
                Err(err) => {
                    if let Some(code) = is_definite_rejection_error(&err) {
                        if code == 70009 {
                            deficit_qty = buy_qty;
                            if let Some(ref mut p) = self.pending_initial_acquisition {
                                p.resolved_deficit_qty = Some(deficit_qty);
                            }
                            let _ = self.save_to_disk(&config.live_state_path);
                        } else {
                            self.pending_initial_acquisition = None;
                            let _ = self.save_to_disk(&config.live_state_path);
                            return Err(err);
                        }
                    } else {
                        warn!(
                            pair = %self.selected_pair,
                            error = %err,
                            "Initial maker limit buy lost response or hit ambiguous error; reconciling orders, trades and balances"
                        );
                        need_reconcile_only = true;
                    }
                }
            }
        }

        if need_reconcile_only {
            match self.reconcile_pending_initial_acquisition(config, true).await {
                InitialAcqResolution::Resolved { deficit_qty: d } => {
                    deficit_qty = d;
                    if let Some(ref mut p) = self.pending_initial_acquisition {
                        p.order_id = None;
                        p.resolved_deficit_qty = Some(deficit_qty);
                    }
                    let _ = self.save_to_disk(&config.live_state_path);
                }
                InitialAcqResolution::HoldUnknown(msg) => {
                    warn!(pair = %self.selected_pair, "{msg}");
                    self.last_status_message = Some(format!("⚠️ {msg}"));
                    let _ = self.save_to_disk(&config.live_state_path);
                    return Err(anyhow!(msg));
                }
            }
        }

        if deficit_qty >= 0.0001 {
            let tickers =
                fetch_bitbank_tickers_from_base(&self.http, &self.public_api_base)
                    .await
                    .map_err(|err| {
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
                self.pending_initial_acquisition = None;
                let _ = self.save_to_disk(&config.live_state_path);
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
                deficit_qty,
                spread_pct,
                drift_pct,
                "Executing guarded bitbank market fallback for remaining initial coin"
            );

            let coin_before_mkt = self
                .last_balances
                .get(&coin_sym.to_ascii_lowercase())
                .map(|b| b.free_amount + b.locked_amount)
                .unwrap_or(0.0);
            let jpy_before_mkt = self
                .last_balances
                .get("jpy")
                .map(|b| b.free_amount + b.locked_amount)
                .unwrap_or(0.0);
            let pre_mkt_trade_id = client
                .fetch_trade_history(&self.selected_pair, None, Some(20))
                .await
                .ok()
                .and_then(|ts| ts.iter().map(|t| t.trade_id).max());
            let mkt_started_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            match client
                .place_market_order(&self.selected_pair, "buy", deficit_qty)
                .await
            {
                Ok(_) => {
                    self.daily_orders_placed += 1;
                    self.pending_initial_acquisition = None;
                    let _ = self.save_to_disk(&config.live_state_path);
                    tokio::time::sleep(self.retry_delay).await;
                }
                Err(err) => {
                    if is_definite_rejection_error(&err).is_some() {
                        self.pending_initial_acquisition = None;
                    } else {
                        self.pending_initial_acquisition = Some(PendingInitialAcquisition {
                            pair: self.selected_pair.clone(),
                            coin_symbol: coin_sym.to_string(),
                            target_qty: deficit_qty,
                            limit_price_jpy: quote.ask,
                            started_at_ms: mkt_started_ms,
                            pre_coin_total: coin_before_mkt,
                            pre_jpy_total: jpy_before_mkt,
                            pre_known_order_ids: self
                                .last_active_orders
                                .iter()
                                .filter(|o| o.pair == self.selected_pair && o.side == "buy")
                                .map(|o| o.order_id)
                                .collect(),
                            pre_last_trade_id: pre_mkt_trade_id,
                            order_id: None,
                            resolved_deficit_qty: None,
                        });
                    }
                    let _ = self.save_to_disk(&config.live_state_path);
                    return Err(err);
                }
            }
        } else {
            self.pending_initial_acquisition = None;
            let _ = self.save_to_disk(&config.live_state_path);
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
                            self.register_selected_owned_order(ord.order_id);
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
                        self.register_selected_owned_order(ord.order_id);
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
            self.unregister_selected_owned_order(old_ord.order_id);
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
                    self.register_selected_owned_order(new_ord.order_id);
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
                            self.stop_existing_tracked_orders(config).await?;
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
                                    .acquire_initial_coin_maker_first(config, eff_budget, coin_sym, bid, ask)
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

    async fn cancel_order_ids_with_retry(
        &mut self,
        config: &TradeBotConfig,
        pair: &str,
        targets: BTreeMap<u64, bool>,
    ) -> Result<usize> {
        let Some(client) = self.client.clone() else {
            self.tracked_orders.clear();
            self.owned_order_ids.clear();
            self.unconfirmed_cancel_orders.clear();
            return Ok(0);
        };
        let mut confirmed = 0usize;
        let mut failed: Vec<UnconfirmedCancelOrder> = Vec::new();
        for (oid, bot_owned) in targets {
            if self
                .confirm_single_order_cancelled(&client, pair, oid)
                .await
            {
                confirmed += 1;
                self.clear_confirmed_terminal_order(pair, oid);
            } else {
                self.upsert_unconfirmed_cancel(pair, oid, bot_owned);
                failed.push(UnconfirmedCancelOrder {
                    pair: pair.to_string(),
                    order_id: oid,
                    bot_owned,
                });
            }
        }
        let _ = self.save_to_disk(&config.live_state_path);
        if !failed.is_empty() {
            return Err(anyhow!(
                "{} 件の注文キャンセルが未確認です",
                failed.len()
            ));
        }
        Ok(confirmed)
    }

    /// Cancels strictly bot-owned orders on `self.selected_pair`, protecting any manual orders on the same pair.
    async fn stop_existing_tracked_orders(&mut self, config: &TradeBotConfig) -> Result<usize> {
        let pair = self.selected_pair.clone();
        let mut targets: BTreeMap<u64, bool> = BTreeMap::new();
        for ord in self.tracked_orders.values() {
            targets.insert(ord.order_id, true);
        }
        if let Some(owned) = self.owned_order_ids.get(&pair) {
            for &oid in owned {
                targets.insert(oid, true);
            }
        }
        for u in &self.unconfirmed_cancel_orders {
            if u.pair == pair && u.bot_owned {
                targets.insert(u.order_id, true);
            }
        }
        if let Some(ref pending) = self.pending_initial_acquisition {
            if pending.pair == pair {
                if let Some(oid) = pending.order_id {
                    targets.insert(oid, true);
                }
            }
        }
        self.cancel_order_ids_with_retry(config, &pair, targets).await
    }

    /// Explicitly cancels ALL active orders on `self.selected_pair` (both bot-owned and manual orders).
    async fn cancel_all_pair_orders(&mut self, config: &TradeBotConfig) -> Result<usize> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow!("BITBANK_API_KEY / SECRET が未設定です"))?
            .clone();
        let pair = self.selected_pair.clone();
        let active = match client.fetch_active_orders(&pair).await {
            Ok(list) => list,
            Err(err) => {
                // Even if listing active orders fails, still attempt cancelling all known bot-owned orders.
                let _ = self.stop_existing_tracked_orders(config).await;
                return Err(err);
            }
        };
        let mut targets: BTreeMap<u64, bool> = BTreeMap::new();
        for ord in active {
            if ord.pair == pair {
                let owned = self.is_owned_order(&pair, ord.order_id);
                targets.insert(ord.order_id, owned);
            }
        }
        for ord in self.tracked_orders.values() {
            targets.insert(ord.order_id, true);
        }
        if let Some(owned) = self.owned_order_ids.get(&pair) {
            for &oid in owned {
                targets.insert(oid, true);
            }
        }
        for u in &self.unconfirmed_cancel_orders {
            if u.pair == pair {
                targets
                    .entry(u.order_id)
                    .and_modify(|b| *b |= u.bot_owned)
                    .or_insert(u.bot_owned);
            }
        }
        self.cancel_order_ids_with_retry(config, &pair, targets).await
    }

    async fn trip_breaker(&mut self, config: &TradeBotConfig, reason: String) {
        self.circuit_breaker_tripped = true;
        self.circuit_breaker_reason = Some(reason.clone());
        self.mode = TradeExecutionMode::DryRun;
        match self.stop_existing_tracked_orders(config).await {
            Ok(_) if self.unconfirmed_cancel_orders.is_empty() => {
                self.last_status_message = Some(format!("安全装置発動（全注文取消済み）: {reason}"));
            }
            Ok(_) | Err(_) => {
                let unconf = self.unconfirmed_cancel_orders.len().max(1);
                error!(
                    pair = %self.selected_pair,
                    unconfirmed_count = unconf,
                    "Partial cancel failure when tripping breaker"
                );
                self.last_status_message = Some(format!(
                    "安全装置発動（新規発注停止・取消未確認{unconf}件）: {reason}"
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
        self.owned_order_ids = d.owned_order_ids;
        self.unconfirmed_cancel_orders = d.unconfirmed_cancel_orders;
        self.pending_initial_acquisition = d.pending_initial_acquisition;
        // Carry forward legacy tracked_orders ownership so manual orders remain protected across upgrades
        for ord in self.tracked_orders.values() {
            self.owned_order_ids
                .entry(self.selected_pair.clone())
                .or_default()
                .insert(ord.order_id);
        }
        for u in &self.unconfirmed_cancel_orders {
            if u.bot_owned {
                self.owned_order_ids
                    .entry(u.pair.clone())
                    .or_default()
                    .insert(u.order_id);
            }
        }
        if let Some(ref p) = self.pending_initial_acquisition {
            if let Some(oid) = p.order_id {
                self.owned_order_ids
                    .entry(p.pair.clone())
                    .or_default()
                    .insert(oid);
            }
        }
        if self.circuit_breaker_tripped
            || !self.unconfirmed_cancel_orders.is_empty()
            || self.pending_initial_acquisition.is_some()
        {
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
            owned_order_ids: self.owned_order_ids.clone(),
            unconfirmed_cancel_orders: self.unconfirmed_cancel_orders.clone(),
            pending_initial_acquisition: self.pending_initial_acquisition.clone(),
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

    // ---- Mock bitbank Exchange Harness for Tests #1, #2, #3 ----

    #[derive(Clone)]
    struct MockBitbankState {
        jpy_free: f64,
        jpy_locked: f64,
        coin_symbol: String,
        coin_free: f64,
        coin_locked: f64,
        orders: BTreeMap<u64, BitbankOrder>,
        active_ids: BTreeSet<u64>,
        trades: Vec<crate::bitbank_private::BitbankTrade>,
        next_order_id: u64,
        next_trade_id: u64,
        fail_cancel_oids: HashSet<u64>,
        fail_fetch_order_oids: HashSet<u64>,
        /// Next limit buy attempt behavior: "ok" | "lost_full" | "lost_partial_4" | "lost_unknown"
        limit_buy_script: Vec<String>,
        placed_limit_orders: Vec<(String, f64)>,
        placed_market_orders: Vec<(String, f64)>,
        cancelled_oids: Vec<u64>,
        queried_oids: Vec<u64>,
        bid_jpy: f64,
        ask_jpy: f64,
    }

    impl MockBitbankState {
        fn new(pair: &str, coin_symbol: &str, jpy_free: f64, bid_jpy: f64, ask_jpy: f64) -> Self {
            let _ = pair;
            Self {
                jpy_free,
                jpy_locked: 0.0,
                coin_symbol: coin_symbol.to_string(),
                coin_free: 0.0,
                coin_locked: 0.0,
                orders: BTreeMap::new(),
                active_ids: BTreeSet::new(),
                trades: Vec::new(),
                next_order_id: 500,
                next_trade_id: 9000,
                fail_cancel_oids: HashSet::new(),
                fail_fetch_order_oids: HashSet::new(),
                limit_buy_script: Vec::new(),
                placed_limit_orders: Vec::new(),
                placed_market_orders: Vec::new(),
                cancelled_oids: Vec::new(),
                queried_oids: Vec::new(),
                bid_jpy,
                ask_jpy,
            }
        }
    }

    async fn spawn_mock_bitbank_server(
        shared: std::sync::Arc<std::sync::Mutex<MockBitbankState>>,
        pair: &'static str,
    ) -> String {
        use axum::{
            extract::State,
            http::{StatusCode, Uri},
            response::IntoResponse,
            routing::{get, post},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};

        fn parse_query_params(uri: &Uri) -> HashMap<String, String> {
            let mut map = HashMap::new();
            if let Some(q) = uri.query() {
                for kv in q.split('&') {
                    if let Some((k, v)) = kv.split_once('=') {
                        map.insert(k.to_string(), v.to_string());
                    }
                }
            }
            map
        }

        type Shared = Arc<Mutex<MockBitbankState>>;

        async fn tickers_handler(
            State(st): State<Shared>,
            axum::extract::Extension(pair): axum::extract::Extension<&'static str>,
        ) -> impl IntoResponse {
            let s = st.lock().unwrap();
            Json(serde_json::json!({
                "success": 1,
                "data": [{
                    "pair": pair,
                    "buy": s.bid_jpy.to_string(),
                    "sell": s.ask_jpy.to_string(),
                    "last": ((s.bid_jpy + s.ask_jpy) * 0.5).to_string(),
                    "vol": "10000",
                    "timestamp": 1_765_000_000_000u64
                }]
            }))
        }

        async fn btc_clock_handler() -> impl IntoResponse {
            Json(serde_json::json!({
                "success": 1,
                "data": { "timestamp": 1_765_000_000_000u64 }
            }))
        }

        async fn assets_handler(State(st): State<Shared>) -> impl IntoResponse {
            let s = st.lock().unwrap();
            let sym = s.coin_symbol.to_ascii_lowercase();
            Json(serde_json::json!({
                "success": 1,
                "data": {
                    "assets": [
                        {
                            "asset": "jpy",
                            "free_amount": s.jpy_free.to_string(),
                            "locked_amount": s.jpy_locked.to_string(),
                            "onhand_amount": (s.jpy_free + s.jpy_locked).to_string()
                        },
                        {
                            "asset": sym,
                            "free_amount": format!("{:.4}", s.coin_free),
                            "locked_amount": format!("{:.4}", s.coin_locked),
                            "onhand_amount": format!("{:.4}", s.coin_free + s.coin_locked)
                        }
                    ]
                }
            }))
        }

        async fn active_orders_handler(State(st): State<Shared>, uri: Uri) -> impl IntoResponse {
            let params = parse_query_params(&uri);
            let req_pair = params.get("pair").cloned().unwrap_or_default();
            let s = st.lock().unwrap();
            let orders: Vec<serde_json::Value> = s
                .active_ids
                .iter()
                .filter_map(|id| s.orders.get(id))
                .filter(|o| req_pair.is_empty() || o.pair == req_pair)
                .map(|o| {
                    serde_json::json!({
                        "order_id": o.order_id,
                        "pair": o.pair,
                        "side": o.side,
                        "type": o.order_type,
                        "status": o.status,
                        "price": o.price.to_string(),
                        "start_amount": format!("{:.4}", o.start_amount),
                        "executed_amount": format!("{:.4}", o.executed_amount),
                        "remaining_amount": format!("{:.4}", o.remaining_amount),
                        "average_price": o.average_price.to_string(),
                        "ordered_at": o.ordered_at_ms
                    })
                })
                .collect();
            Json(serde_json::json!({ "success": 1, "data": { "orders": orders } }))
        }

        async fn fetch_order_handler(State(st): State<Shared>, uri: Uri) -> impl IntoResponse {
            let params = parse_query_params(&uri);
            let oid: u64 = params
                .get("order_id")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut s = st.lock().unwrap();
            s.queried_oids.push(oid);
            if s.fail_fetch_order_oids.contains(&oid) {
                return (StatusCode::BAD_GATEWAY, "upstream error").into_response();
            }
            if let Some(o) = s.orders.get(&oid) {
                return Json(serde_json::json!({
                    "success": 1,
                    "data": {
                        "order_id": o.order_id,
                        "pair": o.pair,
                        "side": o.side,
                        "type": o.order_type,
                        "status": o.status,
                        "price": o.price.to_string(),
                        "start_amount": format!("{:.4}", o.start_amount),
                        "executed_amount": format!("{:.4}", o.executed_amount),
                        "remaining_amount": format!("{:.4}", o.remaining_amount),
                        "average_price": o.average_price.to_string(),
                        "ordered_at": o.ordered_at_ms
                    }
                }))
                .into_response();
            }
            Json(serde_json::json!({ "success": 0, "data": { "code": 50026 } })).into_response()
        }

        async fn trade_history_handler(State(st): State<Shared>) -> impl IntoResponse {
            let s = st.lock().unwrap();
            let trades: Vec<serde_json::Value> = s
                .trades
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "trade_id": t.trade_id,
                        "pair": t.pair,
                        "order_id": t.order_id,
                        "side": t.side,
                        "type": t.order_type,
                        "amount": format!("{:.4}", t.amount),
                        "price": t.price.to_string(),
                        "maker_taker": t.maker_taker,
                        "executed_at": t.executed_at_ms
                    })
                })
                .collect();
            Json(serde_json::json!({ "success": 1, "data": { "trades": trades } }))
        }

        async fn place_order_handler(
            State(st): State<Shared>,
            Json(body): Json<serde_json::Value>,
        ) -> impl IntoResponse {
            let pair = body.get("pair").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let side = body.get("side").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ord_type = body.get("type").and_then(|v| v.as_str()).unwrap_or("limit").to_string();
            let amount: f64 = body
                .get("amount")
                .and_then(|v| v.as_str().and_then(|x| x.parse().ok()).or_else(|| v.as_f64()))
                .unwrap_or(0.0);
            let price: f64 = body
                .get("price")
                .and_then(|v| v.as_str().and_then(|x| x.parse().ok()).or_else(|| v.as_f64()))
                .unwrap_or(0.0);

            let mut s = st.lock().unwrap();
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1_765_000_000_000);

            if ord_type == "market" {
                s.placed_market_orders.push((side.clone(), amount));
                s.next_order_id += 1;
                let oid = s.next_order_id;
                let px = if s.ask_jpy > 0.0 { s.ask_jpy } else { 100.0 };
                if side == "buy" {
                    s.coin_free += amount;
                    s.jpy_free = (s.jpy_free - amount * px).max(0.0);
                }
                let ord = BitbankOrder {
                    order_id: oid,
                    pair: pair.clone(),
                    side: side.clone(),
                    order_type: "market".to_string(),
                    status: "FULLY_FILLED".to_string(),
                    price: px,
                    start_amount: amount,
                    executed_amount: amount,
                    remaining_amount: 0.0,
                    average_price: px,
                    ordered_at_ms: now_ms,
                };
                s.orders.insert(oid, ord);
                return Json(serde_json::json!({
                    "success": 1,
                    "data": {
                        "order_id": oid,
                        "pair": pair,
                        "side": side,
                        "type": "market",
                        "status": "FULLY_FILLED",
                        "price": px.to_string(),
                        "start_amount": format!("{:.4}", amount),
                        "executed_amount": format!("{:.4}", amount),
                        "remaining_amount": "0.0000",
                        "average_price": px.to_string(),
                        "ordered_at": now_ms
                    }
                }))
                .into_response();
            }

            s.placed_limit_orders.push((side.clone(), amount));
            let script = if !s.limit_buy_script.is_empty() && side == "buy" {
                s.limit_buy_script.remove(0)
            } else {
                "ok".to_string()
            };

            s.next_order_id += 1;
            let oid = s.next_order_id;
            match script.as_str() {
                "lost_full" => {
                    let px = if price > 0.0 { price } else { s.bid_jpy };
                    s.coin_free += amount;
                    s.jpy_free = (s.jpy_free - amount * px).max(0.0);
                    s.next_trade_id += 1;
                    let tid = s.next_trade_id;
                    s.orders.insert(
                        oid,
                        BitbankOrder {
                            order_id: oid,
                            pair: pair.clone(),
                            side: side.clone(),
                            order_type: "limit".to_string(),
                            status: "FULLY_FILLED".to_string(),
                            price: px,
                            start_amount: amount,
                            executed_amount: amount,
                            remaining_amount: 0.0,
                            average_price: px,
                            ordered_at_ms: now_ms,
                        },
                    );
                    s.trades.push(crate::bitbank_private::BitbankTrade {
                        trade_id: tid,
                        pair,
                        order_id: oid,
                        side,
                        order_type: "limit".to_string(),
                        amount,
                        price: px,
                        maker_taker: "maker".to_string(),
                        executed_at_ms: now_ms,
                    });
                    (StatusCode::BAD_GATEWAY, "connection reset").into_response()
                }
                "lost_partial_4" => {
                    let px = if price > 0.0 { price } else { s.bid_jpy };
                    let filled = 4.0_f64.min(amount);
                    let rem = (amount - filled).max(0.0);
                    s.coin_free += filled;
                    s.jpy_free = (s.jpy_free - filled * px).max(0.0);
                    s.next_trade_id += 1;
                    let tid = s.next_trade_id;
                    s.orders.insert(
                        oid,
                        BitbankOrder {
                            order_id: oid,
                            pair: pair.clone(),
                            side: side.clone(),
                            order_type: "limit".to_string(),
                            status: "CANCELED_PARTIALLY_FILLED".to_string(),
                            price: px,
                            start_amount: amount,
                            executed_amount: filled,
                            remaining_amount: rem,
                            average_price: px,
                            ordered_at_ms: now_ms,
                        },
                    );
                    s.trades.push(crate::bitbank_private::BitbankTrade {
                        trade_id: tid,
                        pair,
                        order_id: oid,
                        side,
                        order_type: "limit".to_string(),
                        amount: filled,
                        price: px,
                        maker_taker: "maker".to_string(),
                        executed_at_ms: now_ms,
                    });
                    (StatusCode::BAD_GATEWAY, "connection reset").into_response()
                }
                "lost_unknown" => (StatusCode::BAD_GATEWAY, "timeout").into_response(),
                _ => {
                    let ord = BitbankOrder {
                        order_id: oid,
                        pair: pair.clone(),
                        side: side.clone(),
                        order_type: "limit".to_string(),
                        status: "UNFILLED".to_string(),
                        price,
                        start_amount: amount,
                        executed_amount: 0.0,
                        remaining_amount: amount,
                        average_price: 0.0,
                        ordered_at_ms: now_ms,
                    };
                    s.orders.insert(oid, ord);
                    s.active_ids.insert(oid);
                    Json(serde_json::json!({
                        "success": 1,
                        "data": {
                            "order_id": oid,
                            "pair": pair,
                            "side": side,
                            "type": "limit",
                            "status": "UNFILLED",
                            "price": price.to_string(),
                            "start_amount": format!("{:.4}", amount),
                            "executed_amount": "0.0000",
                            "remaining_amount": format!("{:.4}", amount),
                            "average_price": "0",
                            "ordered_at": now_ms
                        }
                    }))
                    .into_response()
                }
            }
        }

        async fn cancel_order_handler(
            State(st): State<Shared>,
            Json(body): Json<serde_json::Value>,
        ) -> impl IntoResponse {
            let oid = body.get("order_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let mut s = st.lock().unwrap();
            if s.fail_cancel_oids.contains(&oid) {
                return (StatusCode::BAD_GATEWAY, "cancel failed").into_response();
            }
            s.cancelled_oids.push(oid);
            s.active_ids.remove(&oid);
            if let Some(ord) = s.orders.get_mut(&oid) {
                ord.status = "CANCELED_UNFILLED".to_string();
                return Json(serde_json::json!({
                    "success": 1,
                    "data": {
                        "order_id": ord.order_id,
                        "pair": ord.pair,
                        "side": ord.side,
                        "type": ord.order_type,
                        "status": ord.status,
                        "price": ord.price.to_string(),
                        "start_amount": format!("{:.4}", ord.start_amount),
                        "executed_amount": format!("{:.4}", ord.executed_amount),
                        "remaining_amount": format!("{:.4}", ord.remaining_amount),
                        "average_price": ord.average_price.to_string(),
                        "ordered_at": ord.ordered_at_ms
                    }
                }))
                .into_response();
            }
            Json(serde_json::json!({ "success": 0, "data": { "code": 50026 } })).into_response()
        }

        let app = Router::new()
            .route("/tickers_jpy", get(tickers_handler))
            .route("/btc_jpy/ticker", get(btc_clock_handler))
            .route("/v1/user/assets", get(assets_handler))
            .route("/v1/user/spot/active_orders", get(active_orders_handler))
            .route("/v1/user/spot/order", get(fetch_order_handler).post(place_order_handler))
            .route("/v1/user/spot/trade_history", get(trade_history_handler))
            .route("/v1/user/spot/cancel_order", post(cancel_order_handler))
            .layer(axum::extract::Extension(pair))
            .with_state(shared);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn make_test_trade_config(state_path: std::path::PathBuf, pair: &str, budget_jpy: f64) -> TradeBotConfig {
        let mut cfg = TradeBotConfig::from_env().unwrap();
        cfg.live_state_path = state_path;
        cfg.bitbank_api_key = Some("test_key".to_string());
        cfg.bitbank_api_secret = Some("test_secret".to_string());
        cfg.live_pair = pair.to_string();
        cfg.live_budget_jpy = budget_jpy;
        cfg.execution_mode = TradeExecutionMode::DryRun;
        cfg
    }

    fn make_test_trade_sim(pair: &str, sym: &str, bid: f64, ask: f64) -> TradeState {
        let mut sim = TradeState::new();
        sim.pairs.insert(
            pair.to_string(),
            crate::engine::PairMarketState {
                pair: pair.to_string(),
                symbol: sym.to_string(),
                label: pair_symbol_and_label(pair).1.to_string(),
                bid_jpy: bid,
                ask_jpy: ask,
                last_jpy: (bid + ask) * 0.5,
                vol_24h: 1000.0,
                tech: None,
            },
        );
        sim
    }

    fn make_test_bitbank_mgr(
        base_url: &str,
        cfg: &TradeBotConfig,
    ) -> TradeLiveManager {
        let http = Client::new();
        let client = BitbankPrivateClient::with_base_urls(
            http.clone(),
            "k".to_string(),
            "s".to_string(),
            base_url.to_string(),
            base_url.to_string(),
        );
        TradeLiveManager::initialize_with_client(
            http,
            cfg,
            Some(client),
            base_url.to_string(),
            Duration::from_millis(5),
            Duration::from_millis(5),
        )
    }

    #[tokio::test]
    async fn stop_reflects_unconfirmed_cancel_halts_new_orders_and_tracks_across_restart() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "trade_fix1_test_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let state_path = tmp_dir.join("state.json");
        let cfg = make_test_trade_config(state_path.clone(), "sol_jpy", 5_000.0);
        let sim = make_test_trade_sim("sol_jpy", "SOL", 20_000.0, 20_010.0);

        let st = std::sync::Arc::new(std::sync::Mutex::new(MockBitbankState::new(
            "sol_jpy", "SOL", 10_000.0, 20_000.0, 20_010.0,
        )));
        {
            let mut s = st.lock().unwrap();
            for (oid, px) in [(101u64, 19_000.0), (102, 19_200.0), (103, 19_400.0)] {
                s.orders.insert(
                    oid,
                    BitbankOrder {
                        order_id: oid,
                        pair: "sol_jpy".to_string(),
                        side: "buy".to_string(),
                        order_type: "limit".to_string(),
                        status: "UNFILLED".to_string(),
                        price: px,
                        start_amount: 0.01,
                        executed_amount: 0.0,
                        remaining_amount: 0.01,
                        average_price: 0.0,
                        ordered_at_ms: 1_765_000_000_000,
                    },
                );
                s.active_ids.insert(oid);
            }
            s.fail_cancel_oids.insert(103);
            s.fail_fetch_order_oids.insert(103);
        }
        let base_url = spawn_mock_bitbank_server(st.clone(), "sol_jpy").await;

        let mut mgr = make_test_bitbank_mgr(&base_url, &cfg);
        mgr.mode = TradeExecutionMode::Live;
        mgr.grid_lower_jpy = Some(18_400.0);
        mgr.grid_upper_jpy = Some(21_600.0);
        for (lvl, (oid, px)) in [(0usize, (101u64, 19_000.0)), (1, (102, 19_200.0)), (2, (103, 19_400.0))] {
            mgr.register_owned_order("sol_jpy", oid);
            mgr.tracked_orders.insert(
                lvl,
                TrackedGridOrder {
                    order_id: oid,
                    level_idx: lvl,
                    side: "buy".to_string(),
                    price_jpy: px,
                    qty_coin: 0.01,
                },
            );
        }

        // Stop while order 103 fails both cancel and fetch_order
        let tel = mgr
            .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::DryRun))
            .await
            .expect("stop command must succeed and report unconfirmed state");
        assert_eq!(tel.mode, "DRY_RUN");
        assert_eq!(tel.unconfirmed_cancel_count, 1);
        assert_eq!(tel.unconfirmed_cancel_order_ids, vec![103]);
        let msg = tel.last_status_message.as_deref().unwrap_or("");
        assert!(msg.contains("新規発注停止・取消未確認1件"), "got: {msg}");
        assert!(!msg.contains("全注文取消済み"), "must not claim all cancelled: {msg}");

        // Tick must not place any new orders
        mgr.last_sync_at = Instant::now() - Duration::from_secs(120);
        mgr.on_tick(&cfg, &sim).await;
        {
            let s = st.lock().unwrap();
            assert!(s.placed_limit_orders.is_empty());
            assert!(s.placed_market_orders.is_empty());
        }

        // Restart from disk: still DryRun, still tracks 103, queries 103 on tick
        let mut restarted = make_test_bitbank_mgr(&base_url, &cfg);
        assert_eq!(restarted.mode, TradeExecutionMode::DryRun);
        let tel_r = restarted.build_telemetry(&cfg, &sim);
        assert_eq!(tel_r.unconfirmed_cancel_count, 1);
        assert_eq!(tel_r.unconfirmed_cancel_order_ids, vec![103]);
        assert!(tel_r
            .last_status_message
            .as_deref()
            .unwrap_or("")
            .contains("新規発注停止・取消未確認1件"));

        {
            let mut s = st.lock().unwrap();
            s.queried_oids.clear();
            s.fail_fetch_order_oids.remove(&103);
            s.active_ids.remove(&103);
            s.orders.get_mut(&103).unwrap().status = "CANCELED_UNFILLED".to_string();
        }
        restarted.last_sync_at = Instant::now() - Duration::from_secs(120);
        restarted.on_tick(&cfg, &sim).await;
        {
            let s = st.lock().unwrap();
            assert!(s.queried_oids.contains(&103));
            assert!(s.placed_limit_orders.is_empty());
        }
        let tel_done = restarted.build_telemetry(&cfg, &sim);
        assert_eq!(tel_done.unconfirmed_cancel_count, 0);
        assert!(tel_done
            .last_status_message
            .as_deref()
            .unwrap_or("")
            .contains("全注文取消済み"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn initial_acquisition_lost_response_prevents_double_buy_across_all_three_outcomes() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "trade_fix2_test_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);

        // 2083.34 * 0.48 / 100.0 = 10.000032 -> floor_4_decimals = 10.0000 units of XRP!
        let sim = make_test_trade_sim("xrp_jpy", "XRP", 100.0, 100.0);

        // Case A: 10 limit buy loses response, actually fully filled -> 0 market buys
        {
            let state_a = tmp_dir.join("case_a.json");
            let cfg = make_test_trade_config(state_a, "xrp_jpy", 2_083.34);
            let st = std::sync::Arc::new(std::sync::Mutex::new(MockBitbankState::new(
                "xrp_jpy", "XRP", 10_000.0, 100.0, 100.0,
            )));
            st.lock().unwrap().limit_buy_script.push("lost_full".to_string());
            let base_url = spawn_mock_bitbank_server(st.clone(), "xrp_jpy").await;
            let mut mgr = make_test_bitbank_mgr(&base_url, &cfg);
            let tel = mgr
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await
                .expect("case A should complete cleanly using filled limit buy");
            assert_eq!(tel.mode, "LIVE");
            assert!(!tel.pending_initial_acquisition_active);
            let s = st.lock().unwrap();
            assert!(s.placed_market_orders.is_empty(), "must not market buy after full fill");
        }

        // Case B: 10 limit buy loses response, 4 filled and cancelled -> exactly 1 market buy of 6.0
        {
            let state_b = tmp_dir.join("case_b.json");
            let cfg = make_test_trade_config(state_b, "xrp_jpy", 2_083.34);
            let st = std::sync::Arc::new(std::sync::Mutex::new(MockBitbankState::new(
                "xrp_jpy", "XRP", 10_000.0, 100.0, 100.0,
            )));
            st.lock().unwrap().limit_buy_script.push("lost_partial_4".to_string());
            let base_url = spawn_mock_bitbank_server(st.clone(), "xrp_jpy").await;
            let mut mgr = make_test_bitbank_mgr(&base_url, &cfg);
            let tel = mgr
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await
                .expect("case B should top up only the unfilled 6.0 deficit");
            assert_eq!(tel.mode, "LIVE");
            let s = st.lock().unwrap();
            assert_eq!(s.placed_market_orders.len(), 1);
            assert!((s.placed_market_orders[0].1 - 6.0).abs() < 1e-6);
        }

        // Case C: 10 limit buy loses response, state unknown (empty active_orders, empty trades, 0 coin delta)
        // -> 0 additional orders, even across restart AND repeated Start clicks!
        {
            let state_c = tmp_dir.join("case_c.json");
            let cfg = make_test_trade_config(state_c.clone(), "xrp_jpy", 2_083.34);
            let st = std::sync::Arc::new(std::sync::Mutex::new(MockBitbankState::new(
                "xrp_jpy", "XRP", 10_000.0, 100.0, 100.0,
            )));
            st.lock().unwrap().limit_buy_script.push("lost_unknown".to_string());
            let base_url = spawn_mock_bitbank_server(st.clone(), "xrp_jpy").await;
            let mut mgr = make_test_bitbank_mgr(&base_url, &cfg);
            let res1 = mgr
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await;
            assert!(res1.is_err());
            assert_eq!(mgr.mode, TradeExecutionMode::DryRun);
            assert!(mgr.pending_initial_acquisition.is_some());
            {
                let s = st.lock().unwrap();
                assert_eq!(s.placed_limit_orders.len(), 1);
                assert!(s.placed_market_orders.is_empty());
            }

            // Restart from disk AND click Start twice while state remains unknown -> still 0 additional orders!
            let mut restarted = make_test_bitbank_mgr(&base_url, &cfg);
            assert!(restarted.pending_initial_acquisition.is_some());
            let res2 = restarted
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await;
            assert!(res2.is_err());
            let res3 = restarted
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await;
            assert!(res3.is_err());
            {
                let s = st.lock().unwrap();
                assert_eq!(s.placed_limit_orders.len(), 1, "must never re-submit initial limit buy");
                assert!(s.placed_market_orders.is_empty(), "must never market buy while state unknown");
            }

            // Now exchange reveals the lost order filled 4.0 and cancelled -> Start completes with 6.0 market buy only
            {
                let mut s = st.lock().unwrap();
                s.coin_free += 4.0;
                s.jpy_free -= 400.0;
                s.orders.insert(
                    777,
                    BitbankOrder {
                        order_id: 777,
                        pair: "xrp_jpy".to_string(),
                        side: "buy".to_string(),
                        order_type: "limit".to_string(),
                        status: "CANCELED_PARTIALLY_FILLED".to_string(),
                        price: 100.0,
                        start_amount: 10.0,
                        executed_amount: 4.0,
                        remaining_amount: 6.0,
                        average_price: 100.0,
                        ordered_at_ms: 1_765_000_000_000,
                    },
                );
                s.trades.push(crate::bitbank_private::BitbankTrade {
                    trade_id: 9001,
                    pair: "xrp_jpy".to_string(),
                    order_id: 777,
                    side: "buy".to_string(),
                    order_type: "limit".to_string(),
                    amount: 4.0,
                    price: 100.0,
                    maker_taker: "maker".to_string(),
                    executed_at_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(1_765_000_000_000),
                });
            }
            let tel_ok = restarted
                .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::Live))
                .await
                .expect("should resolve partial fill and market buy exact 6.0");
            assert_eq!(tel_ok.mode, "LIVE");
            let s = st.lock().unwrap();
            assert_eq!(s.placed_limit_orders.iter().filter(|(side, q)| side == "buy" && (*q - 10.0).abs() < 1e-6).count(), 1);
            assert_eq!(s.placed_market_orders.len(), 1);
            assert!((s.placed_market_orders[0].1 - 6.0).abs() < 1e-6);
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn normal_grid_stop_protects_manual_order_while_explicit_cancel_all_cancels_both() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "trade_fix3_test_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let state_path = tmp_dir.join("legacy_owned.json");

        // Write legacy state JSON with persisted tracked bot order #2001 and NO `owned_order_ids` field
        fs::write(
            &state_path,
            r#"{
  "selected_pair": "eth_jpy",
  "selected_preset_id": "grid_std",
  "budget_jpy": 5000.0,
  "grid_lower_jpy": 250000.0,
  "grid_upper_jpy": 290000.0,
  "grid_count": 10,
  "order_qty_coin": 0.0018,
  "tracked_orders": {
    "2": {
      "order_id": 2001,
      "level_idx": 2,
      "side": "buy",
      "price_jpy": 260000.0,
      "qty_coin": 0.0018
    }
  },
  "live_fills_count": 0,
  "live_realized_pnl_jpy": 0.0,
  "initial_live_equity_jpy": 5000.0,
  "peak_live_equity_jpy": 5000.0,
  "utc_day": 0,
  "daily_orders_placed": 1,
  "last_recenter_unix": 0
}"#,
        )
        .unwrap();

        let cfg = make_test_trade_config(state_path, "eth_jpy", 5_000.0);
        let sim = make_test_trade_sim("eth_jpy", "ETH", 270_000.0, 270_100.0);

        let st = std::sync::Arc::new(std::sync::Mutex::new(MockBitbankState::new(
            "eth_jpy", "ETH", 10_000.0, 270_000.0, 270_100.0,
        )));
        {
            let mut s = st.lock().unwrap();
            for (oid, px) in [(2001u64, 260_000.0), (9001u64, 255_000.0)] {
                s.orders.insert(
                    oid,
                    BitbankOrder {
                        order_id: oid,
                        pair: "eth_jpy".to_string(),
                        side: "buy".to_string(),
                        order_type: "limit".to_string(),
                        status: "UNFILLED".to_string(),
                        price: px,
                        start_amount: 0.0018,
                        executed_amount: 0.0,
                        remaining_amount: 0.0018,
                        average_price: 0.0,
                        ordered_at_ms: 1_765_000_000_000,
                    },
                );
                s.active_ids.insert(oid);
            }
        }
        let base_url = spawn_mock_bitbank_server(st.clone(), "eth_jpy").await;

        let mut mgr = make_test_bitbank_mgr(&base_url, &cfg);
        mgr.mode = TradeExecutionMode::Live;

        // Sync first so manual order 9001 is inside last_active_orders
        mgr.sync_private_account().await.unwrap();
        assert_eq!(mgr.last_active_orders.len(), 2);

        // Normal Stop (DryRun): must cancel ONLY bot order 2001, keeping manual order 9001 alive
        let tel_stop = mgr
            .handle_control_command(&cfg, &sim, TradeControlAction::SetMode(TradeExecutionMode::DryRun))
            .await
            .unwrap();
        assert_eq!(tel_stop.unconfirmed_cancel_count, 0);
        {
            let s = st.lock().unwrap();
            assert_eq!(s.cancelled_oids, vec![2001]);
            assert!(s.active_ids.contains(&9001), "manual order 9001 must stay untouched");
            assert!(!s.active_ids.contains(&2001));
        }

        // Now add another bot order 2002 alongside manual order 9001 and invoke explicit CancelAll
        {
            let mut s = st.lock().unwrap();
            s.cancelled_oids.clear();
            s.orders.insert(
                2002,
                BitbankOrder {
                    order_id: 2002,
                    pair: "eth_jpy".to_string(),
                    side: "buy".to_string(),
                    order_type: "limit".to_string(),
                    status: "UNFILLED".to_string(),
                    price: 262_000.0,
                    start_amount: 0.0018,
                    executed_amount: 0.0,
                    remaining_amount: 0.0018,
                    average_price: 0.0,
                    ordered_at_ms: 1_765_000_000_000,
                },
            );
            s.active_ids.insert(2002);
        }
        mgr.register_owned_order("eth_jpy", 2002);
        mgr.tracked_orders.insert(
            3,
            TrackedGridOrder {
                order_id: 2002,
                level_idx: 3,
                side: "buy".to_string(),
                price_jpy: 262_000.0,
                qty_coin: 0.0018,
            },
        );

        let tel_all = mgr
            .handle_control_command(&cfg, &sim, TradeControlAction::CancelAll)
            .await
            .unwrap();
        assert_eq!(tel_all.unconfirmed_cancel_count, 0);
        assert!(tel_all
            .last_status_message
            .as_deref()
            .unwrap_or("")
            .contains("全注文取消済み"));
        {
            let s = st.lock().unwrap();
            assert!(s.active_ids.is_empty(), "explicit CancelAll must cancel both manual & bot orders");
            assert!(s.cancelled_oids.contains(&2002));
            assert!(s.cancelled_oids.contains(&9001));
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
