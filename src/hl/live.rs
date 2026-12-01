use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{primitives::Address, signers::local::PrivateKeySigner};
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{error, warn};

use crate::{
    client::{
        format_hl_price, format_hl_size, HlAccountState, HlAssetMarket, HlCandle, HlOpenOrder,
        HlOrderResult, HlOrderWire, HlPosition, HyperliquidClient,
    },
    config::{HlBotConfig, HlExecutionMode, HlStrategyMode, MAX_HL_LEVERAGE, MONITORED_HL_COINS},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlTrackedOrder {
    pub oid: u64,
    pub level_idx: usize,
    pub is_buy: bool,
    pub price_usd: f64,
    pub size: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HlLiveDiskState {
    strategy_mode: String,
    symbol: String,
    leverage: u32,
    budget_usd: f64,
    preset_id: String,
    grid_lower_usd: Option<f64>,
    grid_upper_usd: Option<f64>,
    grid_count: usize,
    order_size: f64,
    tracked_orders: BTreeMap<usize, HlTrackedOrder>,
    live_fills_count: u64,
    live_realized_pnl_usd: f64,
    initial_equity_usd: Option<f64>,
    peak_equity_usd: f64,
    utc_day: u64,
    daily_orders_placed: u32,
    #[serde(default)]
    trend_peak_px: f64,
    #[serde(default)]
    trend_last_exit_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlLiveTelemetry {
    pub mode: String,
    pub can_go_live: bool,
    pub account_address: Option<String>,
    pub strategy_mode: String,
    pub strategy_label: String,
    pub selected_symbol: String,
    pub leverage: u32,
    pub budget_usd: f64,
    pub preset_id: String,
    pub preset_name: String,
    pub stop_loss_pct: f64,
    pub fr_min_apr_pct: f64,
    pub account_value_usd: f64,
    pub withdrawable_usd: f64,
    pub total_margin_used_usd: f64,
    pub open_positions: Vec<HlPosition>,
    pub grid_lower_usd: Option<f64>,
    pub grid_upper_usd: Option<f64>,
    pub open_buy_orders: usize,
    pub open_sell_orders: usize,
    pub active_open_orders_count: usize,
    pub live_fills_count: u64,
    pub live_realized_pnl_usd: f64,
    pub initial_equity_usd: Option<f64>,
    pub current_drawdown_pct: f64,
    pub daily_orders_placed: u32,
    pub max_daily_orders: u32,
    pub circuit_breaker_tripped: bool,
    pub circuit_breaker_reason: Option<String>,
    pub last_status_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlDashboardSnapshot {
    pub exchange: String,
    pub status: String,
    pub status_detail: String,
    pub uptime_secs: u64,
    pub scan_interval_secs: u64,
    pub last_poll_age_secs: u64,
    pub markets: Vec<HlAssetMarket>,
    pub live: HlLiveTelemetry,
}

impl HlDashboardSnapshot {
    pub fn initializing(config: &HlBotConfig, detail: &str, live: HlLiveTelemetry) -> Self {
        Self {
            exchange: "hyperliquid".to_string(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.to_string(),
            uptime_secs: 0,
            scan_interval_secs: config.scan_interval_secs,
            last_poll_age_secs: 0,
            markets: Vec::new(),
            live,
        }
    }
}

#[derive(Debug)]
pub enum HlControlAction {
    SetMode(HlExecutionMode),
    SelectConfig {
        strategy_mode: Option<String>,
        symbol: Option<String>,
        leverage: Option<u32>,
        budget_usd: Option<f64>,
        preset_id: Option<String>,
    },
    Verify,
    CloseAll,
    ResetBreaker,
}

#[derive(Debug)]
pub struct HlModeCommand {
    pub action: HlControlAction,
    pub reply_tx: oneshot::Sender<Result<HlLiveTelemetry, String>>,
}

pub struct HlLiveManager {
    client: HyperliquidClient,
    signer: Option<PrivateKeySigner>,
    account_address: Option<Address>,
    mode: HlExecutionMode,
    strategy_mode: HlStrategyMode,
    symbol: String,
    leverage: u32,
    budget_usd: f64,
    preset_id: String,
    grid_lower_usd: Option<f64>,
    grid_upper_usd: Option<f64>,
    grid_count: usize,
    order_size: f64,
    tracked_orders: BTreeMap<usize, HlTrackedOrder>,
    live_fills_count: u64,
    live_realized_pnl_usd: f64,
    initial_equity_usd: Option<f64>,
    peak_equity_usd: f64,
    utc_day: u64,
    daily_orders_placed: u32,
    consecutive_errors: u32,
    dd_breach_streak: u32,
    circuit_breaker_tripped: bool,
    circuit_breaker_reason: Option<String>,
    last_status_message: Option<String>,
    last_account: HlAccountState,
    last_open_orders: Vec<HlOpenOrder>,
    last_sync_at: Instant,
    trend_peak_px: f64,
    trend_last_exit_unix: u64,
    cached_candles: Vec<HlCandle>,
    cached_candles_coin: String,
    last_candles_at: Instant,
}

impl HlLiveManager {
    pub fn initialize(http: Client, config: &HlBotConfig) -> Result<Self> {
        let signer = match config.private_key.as_deref() {
            Some(pk) => Some(
                PrivateKeySigner::from_str(pk)
                    .context("Failed to parse HL_PRIVATE_KEY")?,
            ),
            None => None,
        };
        let account_address = config
            .account_address
            .or_else(|| signer.as_ref().map(|s| s.address()));

        let mut mgr = Self {
            client: HyperliquidClient::new(http),
            signer,
            account_address,
            mode: if config.execution_mode == HlExecutionMode::Live && config.private_key.is_some()
            {
                HlExecutionMode::Live
            } else {
                HlExecutionMode::DryRun
            },
            strategy_mode: config.strategy_mode,
            symbol: config.symbol.clone(),
            leverage: config.leverage.clamp(1, MAX_HL_LEVERAGE),
            budget_usd: config.budget_usd,
            preset_id: config.preset_id.clone(),
            grid_lower_usd: None,
            grid_upper_usd: None,
            grid_count: 10,
            order_size: 0.0,
            tracked_orders: BTreeMap::new(),
            live_fills_count: 0,
            live_realized_pnl_usd: 0.0,
            initial_equity_usd: None,
            peak_equity_usd: 0.0,
            utc_day: current_utc_day(),
            daily_orders_placed: 0,
            consecutive_errors: 0,
            dd_breach_streak: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            last_status_message: None,
            last_account: HlAccountState::default(),
            last_open_orders: Vec::new(),
            last_sync_at: Instant::now() - Duration::from_secs(120),
            trend_peak_px: 0.0,
            trend_last_exit_unix: 0,
            cached_candles: Vec::new(),
            cached_candles_coin: String::new(),
            last_candles_at: Instant::now() - Duration::from_secs(300),
        };

        let _ = mgr.load_from_disk(&config.live_state_path);
        if mgr.signer.is_none() {
            mgr.mode = HlExecutionMode::DryRun;
            mgr.last_status_message = Some(
                "未設定: .env.hl に HL_PRIVATE_KEY (取引専用 API Wallet 推奨) を設定するとワンボタンで Hyperliquid 本番運用ができます".to_string(),
            );
        } else {
            mgr.last_status_message = Some(match mgr.mode {
                HlExecutionMode::Live => format!(
                    "本番 Hyperliquid ({}) 有効",
                    mgr.strategy_mode.label()
                ),
                HlExecutionMode::DryRun => {
                    "準備完了: 「残高＆FR確認」または「本番開始 (LIVE)」ボタンからすぐ起動できます".to_string()
                }
            });
        }
        Ok(mgr)
    }

    pub fn client(&self) -> &HyperliquidClient {
        &self.client
    }

    pub fn build_telemetry(&self, config: &HlBotConfig) -> HlLiveTelemetry {
        let (_, _, preset_name) = hl_preset_spec(&self.preset_id);
        let drawdown_pct = if self.peak_equity_usd > 0.0 && self.last_account.account_value_usd > 0.0 {
            ((self.peak_equity_usd - self.last_account.account_value_usd) / self.peak_equity_usd
                * 100.0)
                .max(0.0)
        } else {
            0.0
        };

        HlLiveTelemetry {
            mode: if self.circuit_breaker_tripped {
                "CIRCUIT_BREAKER".to_string()
            } else {
                self.mode.label().to_string()
            },
            can_go_live: self.signer.is_some(),
            account_address: self.account_address.map(|a| format!("{a:#x}")),
            strategy_mode: self.strategy_mode.id().to_string(),
            strategy_label: self.strategy_mode.label().to_string(),
            selected_symbol: self.symbol.clone(),
            leverage: self.leverage,
            budget_usd: self.budget_usd,
            preset_id: self.preset_id.clone(),
            preset_name: preset_name.to_string(),
            stop_loss_pct: config.stop_loss_pct,
            fr_min_apr_pct: config.fr_min_apr_pct,
            account_value_usd: self.last_account.account_value_usd,
            withdrawable_usd: self.last_account.withdrawable_usd,
            total_margin_used_usd: self.last_account.total_margin_used_usd,
            open_positions: self.last_account.positions.clone(),
            grid_lower_usd: self.grid_lower_usd,
            grid_upper_usd: self.grid_upper_usd,
            open_buy_orders: self.tracked_orders.values().filter(|o| o.is_buy).count(),
            open_sell_orders: self.tracked_orders.values().filter(|o| !o.is_buy).count(),
            active_open_orders_count: self.last_open_orders.len(),
            live_fills_count: self.live_fills_count,
            live_realized_pnl_usd: self.live_realized_pnl_usd,
            initial_equity_usd: self.initial_equity_usd,
            current_drawdown_pct: drawdown_pct,
            daily_orders_placed: self.daily_orders_placed,
            max_daily_orders: config.max_daily_orders,
            circuit_breaker_tripped: self.circuit_breaker_tripped,
            circuit_breaker_reason: self.circuit_breaker_reason.clone(),
            last_status_message: self.last_status_message.clone(),
        }
    }

    pub async fn handle_control_command(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        action: HlControlAction,
    ) -> Result<HlLiveTelemetry, String> {
        self.maybe_rollover_day();

        match action {
            HlControlAction::SelectConfig {
                strategy_mode,
                symbol,
                leverage,
                budget_usd,
                preset_id,
            } => {
                if self.mode == HlExecutionMode::Live {
                    return Err(
                        "LIVE 稼働中は設定を変更できません。先に「ドライラン (停止)」を押してください".to_string(),
                    );
                }
                if let Some(sm) = strategy_mode {
                    self.strategy_mode = HlStrategyMode::from_str_loose(&sm);
                }
                if let Some(sym) = symbol {
                    let s = sym.trim().to_ascii_uppercase();
                    if MONITORED_HL_COINS.contains(&s.as_str()) {
                        self.symbol = s;
                    } else {
                        return Err(format!("未対応の銘柄: {sym}"));
                    }
                }
                if let Some(lev) = leverage {
                    if !(1..=MAX_HL_LEVERAGE).contains(&lev) {
                        return Err(format!(
                            "レバレッジは 1x 〜 {}x の範囲で指定してください（銘柄の取引所上限を超える場合は自動調整）",
                            MAX_HL_LEVERAGE
                        ));
                    }
                    self.leverage = lev;
                }
                if let Some(b) = budget_usd {
                    if !b.is_finite() || !(10.0..=100_000.0).contains(&b) {
                        return Err("運用予算は $10 〜 $100,000 の範囲で指定してください".to_string());
                    }
                    self.budget_usd = b;
                }
                if let Some(pid) = preset_id {
                    self.preset_id = match pid.trim().to_ascii_lowercase().as_str() {
                        "grid_tight" => "grid_tight".to_string(),
                        _ => "grid_std".to_string(),
                    };
                }
                self.last_status_message = Some(format!(
                    "設定更新: {} | {} | {}x | 予算 ${:.0}",
                    self.strategy_mode.label(),
                    self.symbol,
                    self.leverage,
                    self.budget_usd
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::ResetBreaker => {
                self.circuit_breaker_tripped = false;
                self.circuit_breaker_reason = None;
                self.consecutive_errors = 0;
                self.dd_breach_streak = 0;
                // Re-baseline equity & peak so post-withdrawal balance does not re-trip stop-loss breaker
                let _ = self.sync_account().await;
                let eq_now = self.last_account.account_value_usd;
                self.initial_equity_usd = if eq_now > 0.0 { Some(eq_now) } else { None };
                self.peak_equity_usd = eq_now;
                if self.daily_orders_placed >= config.max_daily_orders {
                    self.daily_orders_placed = 0;
                }
                self.mode = HlExecutionMode::DryRun;
                self.last_status_message = Some(format!(
                    "サーキットブレーカーを解除し、基準資産を現在残高 (${:.2}) に再設定しました（DRY_RUN 待機中）",
                    eq_now
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::Verify => {
                self.sync_account().await.map_err(|e| format!("{e:#}"))?;
                let fr_info = markets
                    .get(&self.symbol)
                    .map(|m| {
                        format!(
                            "{} ${:.4} (FR年率 {:+.1}%)",
                            m.coin, m.mark_px, m.funding_apr_pct
                        )
                    })
                    .unwrap_or_else(|| self.symbol.clone());
                self.last_status_message = Some(format!(
                    "[API接続 OK] 口座評価 ${:.2} (出金可能 ${:.2}) | ポジション {}件 / 注文 {}件 | {fr_info}",
                    self.last_account.account_value_usd,
                    self.last_account.withdrawable_usd,
                    self.last_account.positions.len(),
                    self.last_open_orders.len(),
                ));
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SetMode(HlExecutionMode::DryRun) => {
                self.mode = HlExecutionMode::DryRun;
                let cancelled = self.cancel_all_open_orders(markets).await.unwrap_or(0);
                let _ = self.sync_account().await;
                self.last_status_message = Some(format!(
                    "DRY_RUN へ停止し、未約定注文 {cancelled} 件をキャンセルしました（保有ポジションがある場合は「全決済＆取消」で決済できます）"
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::CloseAll => {
                self.mode = HlExecutionMode::DryRun;
                let (cancelled, closed) = self
                    .close_all_orders_and_positions(markets)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.sync_account().await;
                self.last_status_message = Some(format!(
                    "[全決済＆取消完了] 注文 {cancelled}件取消 / ポジション {closed}件決済 → DRY_RUN 停止"
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SetMode(HlExecutionMode::Live) => {
                if self.signer.is_none() {
                    return Err(
                        ".env.hl に HL_PRIVATE_KEY (API Wallet 秘密鍵) を設定してから本番開始してください".to_string(),
                    );
                }
                if self.circuit_breaker_tripped {
                    return Err(format!(
                        "サーキットブレーカー停止中のため LIVE 化できません: {}",
                        self.circuit_breaker_reason.as_deref().unwrap_or("上限到達")
                    ));
                }
                self.start_live_strategy(config, markets)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
        }
    }

    pub async fn on_tick(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if self.account_address.is_none() {
            return;
        }
        self.maybe_rollover_day();

        let sync_interval = if self.mode == HlExecutionMode::Live {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(60)
        };
        if self.last_sync_at.elapsed() < sync_interval {
            return;
        }

        if let Err(err) = self.sync_account().await {
            warn!(error = %err, "Hyperliquid account sync failed");
            return;
        }

        if self.mode != HlExecutionMode::Live || self.circuit_breaker_tripped {
            return;
        }

        let equity = self.last_account.account_value_usd;
        // Self-heal stale peak_equity_usd (e.g. after external withdrawal or prior unified-account upgrade)
        // when no fills or open positions have occurred yet.
        if self.live_fills_count == 0
            && self.last_account.positions.is_empty()
            && equity > 0.0
            && self.peak_equity_usd > equity * 1.20
        {
            self.initial_equity_usd = Some(equity);
            self.peak_equity_usd = equity;
        }
        if equity > self.peak_equity_usd {
            self.peak_equity_usd = equity;
        }
        if self.peak_equity_usd > 0.0 && equity > 0.0 {
            let dd_pct = ((self.peak_equity_usd - equity) / self.peak_equity_usd) * 100.0;
            if dd_pct >= config.stop_loss_pct {
                self.dd_breach_streak += 1;
                warn!(
                    dd_pct = format!("{dd_pct:.2}"),
                    streak = self.dd_breach_streak,
                    equity = format!("{equity:.2}"),
                    peak = format!("{:.2}", self.peak_equity_usd),
                    "Hyperliquid drawdown threshold breached; requiring 2 consecutive ticks"
                );
                if self.dd_breach_streak >= 2 {
                    self.trip_breaker_and_close_all(
                        config,
                        markets,
                        format!(
                            "自動損切り発動: ドローダウン -{dd_pct:.1}% >= 許容 -{:.1}%",
                            config.stop_loss_pct
                        ),
                    )
                    .await;
                    return;
                }
            } else {
                self.dd_breach_streak = 0;
            }
        }

        let res = match self.strategy_mode {
            HlStrategyMode::Grid => self.tick_live_grid(config, markets).await,
            HlStrategyMode::Funding => self.tick_live_funding(config, markets).await,
            HlStrategyMode::Trend => self.tick_live_trend(config, markets).await,
        };
        if let Err(err) = res {
            self.consecutive_errors += 1;
            error!(error = %err, consecutive_errors = self.consecutive_errors, "Hyperliquid live tick error");
            self.last_status_message = Some(format!(
                "Hyperliquid 同期エラー ({}回目): {err:#}",
                self.consecutive_errors
            ));
            if self.consecutive_errors >= 5 {
                self.trip_breaker_and_close_all(
                    config,
                    markets,
                    format!("API エラー {} 回連続により安全停止", self.consecutive_errors),
                )
                .await;
            }
        } else {
            self.consecutive_errors = 0;
        }
    }

    async fn sync_account(&mut self) -> Result<()> {
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("HL_PRIVATE_KEY / HL_ACCOUNT_ADDRESS が未設定です"))?;
        let (acc_res, ord_res) = tokio::join!(
            self.client.fetch_clearinghouse_state(user),
            self.client.fetch_open_orders(user),
        );
        self.last_account = acc_res?;
        self.last_open_orders = ord_res?;
        self.last_sync_at = Instant::now();
        Ok(())
    }

    async fn start_live_strategy(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let mkt = markets
            .get(&self.symbol)
            .ok_or_else(|| anyhow!("{} の Hyperliquid マーケットデータを取得待ちです", self.symbol))?
            .clone();
        self.sync_account().await?;

        if self.last_account.account_value_usd < 10.0 {
            return Err(anyhow!(
                "Hyperliquid 口座残高不足です（現在 ${:.2} < 最小 $10.00）。Arbitrum 等から USDC を入金してください。",
                self.last_account.account_value_usd
            ));
        }

        let equity = self.last_account.account_value_usd;
        if self.initial_equity_usd.is_none()
            || (self.peak_equity_usd > 0.0
                && equity < self.peak_equity_usd * (1.0 - config.stop_loss_pct / 100.0))
        {
            self.initial_equity_usd = Some(equity);
            self.peak_equity_usd = equity;
        } else if equity > self.peak_equity_usd {
            self.peak_equity_usd = equity;
        }

        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let max_strategy_lev = if self.strategy_mode == HlStrategyMode::Funding {
            2
        } else {
            MAX_HL_LEVERAGE
        };
        let safe_lev = self
            .leverage
            .clamp(1, max_strategy_lev)
            .min(mkt.max_leverage.max(1));
        self.client
            .update_leverage(&signer, mkt.asset_index, true, safe_lev)
            .await
            .context("Failed setting Hyperliquid leverage")?;

        match self.strategy_mode {
            HlStrategyMode::Grid => {
                let (half_pct, grid_count, preset_name) = hl_preset_spec(&self.preset_id);
                // Always keep >= 10% free margin cushion above grid margin allocation
                let effective_budget = self.budget_usd.min(equity * 0.90);
                let order_sz = validate_hl_grid_feasibility(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    grid_count,
                    half_pct,
                    mkt.mark_px,
                    mkt.sz_decimals,
                )?;
                let _ = self.cancel_all_open_orders(markets).await;
                let lower = mkt.mark_px * (1.0 - half_pct / 100.0);
                let upper = mkt.mark_px * (1.0 + half_pct / 100.0);
                self.grid_lower_usd = Some(lower);
                self.grid_upper_usd = Some(upper);
                self.grid_count = grid_count;
                self.order_size = order_sz;
                let (buys, sells) = self
                    .populate_grid_orders(config, &mkt, lower, upper, grid_count, order_sz)
                    .await?;
                let _ = self.sync_account().await;
                self.mode = HlExecutionMode::Live;
                self.last_status_message = Some(format!(
                    "[LIVE {}] {} {}x {} | ${:.4}〜${:.4} | 買{}・売{}本 (Post-Only)",
                    self.strategy_mode.label(),
                    mkt.coin,
                    safe_lev,
                    preset_name,
                    lower,
                    upper,
                    buys,
                    sells
                ));
            }
            HlStrategyMode::Funding => {
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.mode = HlExecutionMode::Live;
                self.tick_live_funding(config, markets).await?;
            }
            HlStrategyMode::Trend => {
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.trend_peak_px = 0.0;
                self.last_candles_at = Instant::now() - Duration::from_secs(300);
                self.mode = HlExecutionMode::Live;
                self.tick_live_trend(config, markets).await?;
            }
        }
        Ok(())
    }

    async fn populate_grid_orders(
        &mut self,
        config: &HlBotConfig,
        mkt: &HlAssetMarket,
        lower: f64,
        upper: f64,
        grid_count: usize,
        order_sz: f64,
    ) -> Result<(usize, usize)> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let levels = build_hl_grid_levels(lower, upper, grid_count, mkt.mid_px);
        let sz_str = format_hl_size(order_sz, mkt.sz_decimals);
        let cur_pos_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);
        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let max_notional = self.budget_usd.min(self.last_account.account_value_usd * 0.90)
            * (safe_lev as f64);
        let at_max_long = cur_pos_szi > 0.0 && (cur_pos_szi * mkt.mid_px) >= max_notional * 0.85;
        let at_max_short = cur_pos_szi < 0.0 && (cur_pos_szi.abs() * mkt.mid_px) >= max_notional * 0.85;

        let mut buys = 0usize;
        let mut sells = 0usize;
        let mut last_err: Option<String> = None;

        for (lvl_idx, px) in levels {
            if self.daily_orders_placed >= config.max_daily_orders {
                break;
            }
            let is_buy = px < mkt.mid_px * 0.999;
            let is_sell = px > mkt.mid_px * 1.001;
            if !is_buy && !is_sell {
                continue;
            }
            // Enforce strict max exposure cap: never add to a maxed-out directional position
            if (is_buy && at_max_long) || (is_sell && at_max_short) {
                continue;
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price: format_hl_price(px, mkt.sz_decimals),
                size: sz_str.clone(),
                reduce_only: false,
                tif: "Alo",
            };
            match self.client.place_order(&signer, &wire).await {
                Ok(HlOrderResult::Resting { oid }) => {
                    self.daily_orders_placed += 1;
                    if is_buy {
                        buys += 1;
                    } else {
                        sells += 1;
                    }
                    self.tracked_orders.insert(
                        lvl_idx,
                        HlTrackedOrder {
                            oid,
                            level_idx: lvl_idx,
                            is_buy,
                            price_usd: px,
                            size: order_sz,
                        },
                    );
                }
                Ok(HlOrderResult::Filled { .. }) => {
                    self.daily_orders_placed += 1;
                }
                Err(err) => {
                    warn!(level = lvl_idx, coin = %mkt.coin, error = %err, "Failed placing HL grid rung");
                    last_err = Some(format!("{err:#}"));
                }
            }
        }
        if buys == 0 && sells == 0 {
            return Err(anyhow!(
                "Hyperliquid グリッド注文の配置に失敗しました (0本): {}",
                last_err.unwrap_or_else(|| "有効な注文レベルがありません".to_string())
            ));
        }
        Ok((buys, sells))
    }

    async fn tick_live_grid(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let open_oids: HashSet<u64> = self.last_open_orders.iter().map(|o| o.oid).collect();
        let missing: Vec<(usize, HlTrackedOrder)> = self
            .tracked_orders
            .iter()
            .filter(|(_, o)| !open_oids.contains(&o.oid))
            .map(|(lvl, o)| (*lvl, o.clone()))
            .collect();

        let mut changed = false;
        let Some((lo, hi)) = self.grid_lower_usd.zip(self.grid_upper_usd) else {
            return Ok(());
        };
        let step = (hi - lo) / self.grid_count.max(1) as f64;

        for (lvl_idx, old_ord) in missing {
            self.tracked_orders.remove(&lvl_idx);
            changed = true;
            self.live_fills_count += 1;

            if self.daily_orders_placed >= config.max_daily_orders {
                continue;
            }
            let (counter_lvl, counter_is_buy) = if old_ord.is_buy {
                (lvl_idx + 1, false)
            } else if lvl_idx > 0 {
                self.live_realized_pnl_usd += step * old_ord.size;
                (lvl_idx - 1, true)
            } else {
                continue;
            };
            if counter_lvl > self.grid_count || self.tracked_orders.contains_key(&counter_lvl) {
                continue;
            }

            let raw_px = lo + step * (counter_lvl as f64);
            let mut safe_px = if counter_is_buy {
                raw_px.min(mkt.mid_px * 0.9992)
            } else {
                raw_px.max(mkt.mid_px * 1.0008)
            };
            let sz_str = format_hl_size(old_ord.size, mkt.sz_decimals);
            let mut placed = self
                .client
                .place_order(
                    &signer,
                    &HlOrderWire {
                        asset: mkt.asset_index,
                        is_buy: counter_is_buy,
                        price: format_hl_price(safe_px, mkt.sz_decimals),
                        size: sz_str.clone(),
                        reduce_only: false,
                        tif: "Alo",
                    },
                )
                .await;
            // If price moved during HTTP transit and Post-Only (Alo) crossed the book, back off 0.15% and retry once
            if placed.is_err() {
                safe_px = if counter_is_buy {
                    safe_px.min(mkt.mid_px * 0.9980)
                } else {
                    safe_px.max(mkt.mid_px * 1.0020)
                };
                placed = self
                    .client
                    .place_order(
                        &signer,
                        &HlOrderWire {
                            asset: mkt.asset_index,
                            is_buy: counter_is_buy,
                            price: format_hl_price(safe_px, mkt.sz_decimals),
                            size: sz_str,
                            reduce_only: false,
                            tif: "Alo",
                        },
                    )
                    .await;
            }
            if let Ok(HlOrderResult::Resting { oid }) = placed {
                self.daily_orders_placed += 1;
                self.tracked_orders.insert(
                    counter_lvl,
                    HlTrackedOrder {
                        oid,
                        level_idx: counter_lvl,
                        is_buy: counter_is_buy,
                        price_usd: safe_px,
                        size: old_ord.size,
                    },
                );
                self.last_status_message = Some(format!(
                    "[HL約定＆反対注文] {} {} @ ${:.4} → {} @ ${:.4} (累計確定 {:+.2}$)",
                    mkt.coin,
                    if old_ord.is_buy { "BUY" } else { "SELL" },
                    old_ord.price_usd,
                    if counter_is_buy { "BUY" } else { "SELL" },
                    safe_px,
                    self.live_realized_pnl_usd
                ));
            }
        }

        // Auto-recenter grid if price broke > 1.5% past the outer edge and daily order budget allows
        if (mkt.mid_px < lo * 0.985 || mkt.mid_px > hi * 1.015)
            && self.daily_orders_placed.saturating_add(self.grid_count as u32) <= config.max_daily_orders
        {
            let (half_pct, grid_count, preset_name) = hl_preset_spec(&self.preset_id);
            let new_lo = mkt.mid_px * (1.0 - half_pct / 100.0);
            let new_hi = mkt.mid_px * (1.0 + half_pct / 100.0);
            let _ = self.cancel_all_open_orders(markets).await;
            if let Ok((buys, sells)) = self
                .populate_grid_orders(config, &mkt, new_lo, new_hi, grid_count, self.order_size)
                .await
            {
                self.grid_lower_usd = Some(new_lo);
                self.grid_upper_usd = Some(new_hi);
                self.grid_count = grid_count;
                changed = true;
                self.last_status_message = Some(format!(
                    "[HL自動リセンター] {} {} | 新レンジ ${:.4}〜${:.4} (買{}・売{}本)",
                    mkt.coin, preset_name, new_lo, new_hi, buys, sells
                ));
            }
        }

        if changed {
            let _ = self.save_to_disk(&config.live_state_path);
        }
        Ok(())
    }

    async fn tick_live_funding(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                if mkt.funding_apr_pct >= config.fr_min_apr_pct {
                    let safe_lev = self.leverage.clamp(1, 2);
                    let notional = (self.budget_usd * safe_lev as f64)
                        .min(self.last_account.account_value_usd * safe_lev as f64 * 0.90);
                    if notional >= 10.5 && self.daily_orders_placed < config.max_daily_orders {
                        let sz = notional / mkt.mark_px;
                        let sz_str = format_hl_size(sz, mkt.sz_decimals);
                        if sz_str != "0" {
                            let wire = HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: false, // SHORT to collect positive funding
                                price: format_hl_price(mkt.mark_px * 0.994, mkt.sz_decimals),
                                size: sz_str,
                                reduce_only: false,
                                tif: "Ioc",
                            };
                            self.client.place_order(&signer, &wire).await?;
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.last_status_message = Some(format!(
                                "[FRショート構築] {} FR年率 {:+.1}% ≥ {:.0}% → {}x ショート (${:.1}) で金利獲得開始",
                                mkt.coin, mkt.funding_apr_pct, config.fr_min_apr_pct, safe_lev, notional
                            ));
                            let _ = self.sync_account().await;
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[FR待機中] {} 現在 FR年率 {:+.1}% < 参入基準 +{:.0}%（高金利発生を待機中）",
                        mkt.coin, mkt.funding_apr_pct, config.fr_min_apr_pct
                    ));
                }
            }
            Some(pos) => {
                // If funding flipped negative while holding a short, close cleanly to avoid paying funding
                if pos.szi < 0.0 && mkt.funding_apr_pct < 0.0 {
                    let close_sz = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
                    if close_sz != "0" {
                        let wire = HlOrderWire {
                            asset: mkt.asset_index,
                            is_buy: true,
                            price: format_hl_price(mkt.mark_px * 1.006, mkt.sz_decimals),
                            size: close_sz,
                            reduce_only: true,
                            tif: "Ioc",
                        };
                        self.client.place_order(&signer, &wire).await?;
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                        self.last_status_message = Some(format!(
                            "[FRマイナス転換→自動決済] {} FR年率 {:+.1}% となったためショートを安全決済しました",
                            mkt.coin, mkt.funding_apr_pct
                        ));
                        let _ = self.sync_account().await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[FR金利獲得中] {} ショート {:.4} | 現在FR年率 {:+.1}% | 含み損益 {:+.2}$",
                        mkt.coin, pos.szi.abs(), mkt.funding_apr_pct, pos.unrealized_pnl_usd
                    ));
                }
            }
        }
        Ok(())
    }

    async fn tick_live_trend(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        // Refresh 1h candles at most once per 60s (or when symbol changes)
        if self.cached_candles_coin != mkt.coin
            || self.cached_candles.len() < 22
            || self.last_candles_at.elapsed() >= Duration::from_secs(60)
        {
            self.cached_candles = self.client.fetch_candles_1h(&mkt.coin, 48).await?;
            self.cached_candles_coin = mkt.coin.clone();
            self.last_candles_at = Instant::now();
        }

        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let Some(sig) = evaluate_trend_breakout(&self.cached_candles, mkt.mark_px) else {
                    self.last_status_message = Some(format!(
                        "[トレンド準備中] {} の 1時間足データを収集中...",
                        mkt.coin
                    ));
                    return Ok(());
                };
                let now_unix = unix_now_secs();
                let cooldown_left = 3600u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cooldown_left > 0 {
                    self.last_status_message = Some(format!(
                        "[トレンド冷却中 {}分] {} ${:.4} | 上抜 ${:.4} / 下抜 ${:.4}",
                        (cooldown_left + 59) / 60,
                        mkt.coin,
                        mkt.mark_px,
                        sig.high_20h,
                        sig.low_20h
                    ));
                    return Ok(());
                }

                if let Some(is_long) = sig.entry_is_long {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional = (self.budget_usd.min(self.last_account.account_value_usd * 0.90))
                        * (safe_lev as f64);
                    if notional >= 10.5 && self.daily_orders_placed < config.max_daily_orders {
                        let sz = notional / mkt.mark_px;
                        let sz_str = format_hl_size(sz, mkt.sz_decimals);
                        if sz_str != "0" {
                            let exec_px = if is_long {
                                mkt.mark_px * 1.006
                            } else {
                                mkt.mark_px * 0.994
                            };
                            let wire = HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: is_long,
                                price: format_hl_price(exec_px, mkt.sz_decimals),
                                size: sz_str,
                                reduce_only: false,
                                tif: "Ioc",
                            };
                            self.client.place_order(&signer, &wire).await?;
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.trend_peak_px = mkt.mark_px;
                            self.last_status_message = Some(format!(
                                "[トレンド{}突入] {} {}x @ ${:.4} (${:.1}) | トレーリング 3.0% / 損切 2.5%",
                                if is_long { "ロング" } else { "ショート" },
                                mkt.coin,
                                safe_lev,
                                mkt.mark_px,
                                notional
                            ));
                            let _ = self.sync_account().await;
                            let _ = self.save_to_disk(&config.live_state_path);
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[トレンド監視中] {} ${:.4} | 上抜ロング > ${:.4} / 下抜ショート < ${:.4} (EMA20 ${:.4})",
                        mkt.coin, mkt.mark_px, sig.high_20h, sig.low_20h, sig.ema_20
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                if self.trend_peak_px <= 0.0 {
                    self.trend_peak_px = pos.entry_px.max(mkt.mark_px);
                    if !is_long {
                        self.trend_peak_px = pos.entry_px.min(mkt.mark_px);
                    }
                }
                if is_long && mkt.mark_px > self.trend_peak_px {
                    self.trend_peak_px = mkt.mark_px;
                    let _ = self.save_to_disk(&config.live_state_path);
                } else if !is_long && mkt.mark_px < self.trend_peak_px {
                    self.trend_peak_px = mkt.mark_px;
                    let _ = self.save_to_disk(&config.live_state_path);
                }

                let (should_exit, reason, trail_stop_px, hard_stop_px) =
                    check_trend_exit(is_long, pos.entry_px, self.trend_peak_px, mkt.mark_px);

                if should_exit {
                    let close_sz = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
                    if close_sz != "0" {
                        let close_px = if is_long {
                            mkt.mark_px * 0.985
                        } else {
                            mkt.mark_px * 1.015
                        };
                        let wire = HlOrderWire {
                            asset: mkt.asset_index,
                            is_buy: !is_long,
                            price: format_hl_price(close_px, mkt.sz_decimals),
                            size: close_sz,
                            reduce_only: true,
                            tif: "Ioc",
                        };
                        self.client.place_order(&signer, &wire).await?;
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = unix_now_secs();
                        self.last_status_message = Some(format!(
                            "[トレンド決済: {reason}] {} {} @ ${:.4} (確定 {:+.2}$ / 1時間冷却)",
                            mkt.coin,
                            if is_long { "LONG" } else { "SHORT" },
                            mkt.mark_px,
                            pos.unrealized_pnl_usd
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[トレンド{}保有中] {} {:.4} | 現在 ${:.4} (含み {:+.2}$) | 利確ライン ${:.4} / 損切 ${:.4}",
                        if is_long { "ロング" } else { "ショート" },
                        mkt.coin,
                        pos.szi.abs(),
                        mkt.mark_px,
                        pos.unrealized_pnl_usd,
                        trail_stop_px,
                        hard_stop_px
                    ));
                }
            }
        }
        Ok(())
    }

    async fn cancel_all_open_orders(&mut self, markets: &HashMap<String, HlAssetMarket>) -> Result<usize> {
        let Some(signer) = self.signer.clone() else {
            self.tracked_orders.clear();
            return Ok(0);
        };
        let _ = self.sync_account().await;
        let orders = self.last_open_orders.clone();
        let mut count = 0usize;
        for ord in orders {
            if let Some(mkt) = markets.get(&ord.coin) {
                let mut res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                if res.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                }
                match res {
                    Ok(()) => count += 1,
                    Err(err) => {
                        warn!(coin = %ord.coin, oid = ord.oid, error = %err, "Failed cancelling Hyperliquid order");
                    }
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        }
        self.tracked_orders.clear();
        Ok(count)
    }

    async fn close_all_orders_and_positions(
        &mut self,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<(usize, usize)> {
        let cancelled = self.cancel_all_open_orders(markets).await.unwrap_or(0);
        let Some(signer) = self.signer.clone() else {
            return Ok((cancelled, 0));
        };
        let _ = self.sync_account().await;
        let positions = self.last_account.positions.clone();
        let mut closed = 0usize;
        for pos in positions {
            let Some(mkt) = markets.get(&pos.coin) else {
                continue;
            };
            let is_buy = pos.szi < 0.0;
            // Use 3% IOC slippage envelope on emergency close-all so stop-loss fills reliably even in fast moves
            let px = if is_buy {
                mkt.mark_px * 1.03
            } else {
                mkt.mark_px * 0.97
            };
            let sz_str = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
            if sz_str == "0" {
                continue;
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price: format_hl_price(px, mkt.sz_decimals),
                size: sz_str,
                reduce_only: true,
                tif: "Ioc",
            };
            if self.client.place_order(&signer, &wire).await.is_ok() {
                closed += 1;
            }
        }
        Ok((cancelled, closed))
    }

    async fn trip_breaker_and_close_all(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        reason: String,
    ) {
        self.circuit_breaker_tripped = true;
        self.circuit_breaker_reason = Some(reason.clone());
        self.mode = HlExecutionMode::DryRun;
        let _ = self.close_all_orders_and_positions(markets).await;
        self.last_status_message = Some(format!("安全装置発動（全決済・取消済み）: {reason}"));
        let _ = self.save_to_disk(&config.live_state_path);
    }

    fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.utc_day {
            self.utc_day = today;
            self.daily_orders_placed = 0;
        }
    }

    fn load_from_disk(&mut self, path: &Path) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let d: HlLiveDiskState = serde_json::from_str(&raw)?;
        self.strategy_mode = HlStrategyMode::from_str_loose(&d.strategy_mode);
        if MONITORED_HL_COINS.contains(&d.symbol.as_str()) {
            self.symbol = d.symbol;
        }
        self.leverage = d.leverage.clamp(1, MAX_HL_LEVERAGE);
        self.budget_usd = d.budget_usd.max(10.0);
        self.preset_id = d.preset_id;
        self.grid_lower_usd = d.grid_lower_usd;
        self.grid_upper_usd = d.grid_upper_usd;
        self.grid_count = d.grid_count.max(2);
        self.order_size = d.order_size;
        self.tracked_orders = d.tracked_orders;
        self.live_fills_count = d.live_fills_count;
        self.live_realized_pnl_usd = d.live_realized_pnl_usd;
        self.initial_equity_usd = d.initial_equity_usd;
        self.peak_equity_usd = d.peak_equity_usd;
        if d.utc_day == self.utc_day {
            self.daily_orders_placed = d.daily_orders_placed;
        }
        self.trend_peak_px = d.trend_peak_px;
        self.trend_last_exit_unix = d.trend_last_exit_unix;
        Ok(true)
    }

    fn save_to_disk(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = HlLiveDiskState {
            strategy_mode: self.strategy_mode.id().to_string(),
            symbol: self.symbol.clone(),
            leverage: self.leverage,
            budget_usd: self.budget_usd,
            preset_id: self.preset_id.clone(),
            grid_lower_usd: self.grid_lower_usd,
            grid_upper_usd: self.grid_upper_usd,
            grid_count: self.grid_count,
            order_size: self.order_size,
            tracked_orders: self.tracked_orders.clone(),
            live_fills_count: self.live_fills_count,
            live_realized_pnl_usd: self.live_realized_pnl_usd,
            initial_equity_usd: self.initial_equity_usd,
            peak_equity_usd: self.peak_equity_usd,
            utc_day: self.utc_day,
            daily_orders_placed: self.daily_orders_placed,
            trend_peak_px: self.trend_peak_px,
            trend_last_exit_unix: self.trend_last_exit_unix,
        };
        let json = serde_json::to_string_pretty(&payload)?;
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_err() || fs::rename(&tmp, path).is_err() {
            fs::write(path, &json)?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }
}

pub fn hl_preset_spec(id: &str) -> (f64, usize, &'static str) {
    match id {
        "grid_tight" => (4.0, 8, "攻め・狭め (±4% / 8本)"),
        _ => (7.0, 10, "標準 (±7% / 10本)"),
    }
}

/// Validates that every Hyperliquid grid rung (including the lowest buy rung at `-half_pct`)
/// satisfies Hyperliquid's >= $10 minimum notional and rounds cleanly to `sz_decimals`.
pub fn validate_hl_grid_feasibility(
    coin: &str,
    budget_usd: f64,
    leverage: u32,
    grid_count: usize,
    half_pct: f64,
    mark_px: f64,
    sz_decimals: u32,
) -> Result<f64> {
    if !mark_px.is_finite() || mark_px <= 0.0 {
        return Err(anyhow!("{coin} の価格をまだ取得できていません"));
    }
    let safe_lev = leverage.clamp(1, MAX_HL_LEVERAGE);
    let total_notional = budget_usd * (safe_lev as f64);
    let per_rung_usd = total_notional / (grid_count.max(2) as f64);
    if per_rung_usd < 10.5 {
        let min_budget = ((10.5 * grid_count as f64) / (safe_lev as f64)).ceil();
        return Err(anyhow!(
            "Hyperliquid は 1 注文あたり $10 以上必要です（現在 1本 ${per_rung_usd:.2}）。{}x / {}本なら証拠金 ${min_budget:.0} 以上（口座残高は10%余力含む）、または「FR金利獲得」モード（$10〜可）を選んでください。",
            safe_lev,
            grid_count
        ));
    }
    let scale = 10_f64.powi(sz_decimals as i32);
    let step_sz = 1.0 / scale;
    let lowest_px = mark_px * (1.0 - half_pct / 100.0);
    let mut sz = ((per_rung_usd / mark_px) * scale).floor() / scale;
    // Ensure even the lowest buy rung clears Hyperliquid's strict $10 minimum notional
    if sz * lowest_px < 10.10 {
        let bumped = sz + step_sz;
        if bumped * mark_px * (grid_count as f64) <= total_notional * 1.15 {
            sz = bumped;
        }
    }
    if sz * lowest_px < 10.05 {
        return Err(anyhow!(
            "{coin} の最安値買い注文が最小 $10 未満になるため、証拠金予算を少し上げるか銘柄を変更してください"
        ));
    }
    Ok(sz)
}

#[derive(Debug, Clone, Copy)]
pub struct TrendSignal {
    pub high_20h: f64,
    pub low_20h: f64,
    pub ema_20: f64,
    pub entry_is_long: Option<bool>,
}

/// Evaluates a 20-hour Donchian channel breakout confirmed by EMA-20 on completed 1h candles.
pub fn evaluate_trend_breakout(candles: &[HlCandle], current_px: f64) -> Option<TrendSignal> {
    if candles.len() < 22 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    // Exclude the currently forming last candle
    let completed = &candles[..candles.len() - 1];
    let window = &completed[completed.len() - 20..];
    let mut high_20h = f64::NEG_INFINITY;
    let mut low_20h = f64::INFINITY;
    for c in window {
        if c.high > high_20h {
            high_20h = c.high;
        }
        if c.low < low_20h {
            low_20h = c.low;
        }
    }
    let alpha = 2.0 / (20.0 + 1.0);
    let mut ema = completed[0].close;
    for c in &completed[1..] {
        ema = c.close * alpha + ema * (1.0 - alpha);
    }
    let entry_is_long = if current_px > high_20h && current_px > ema * 1.002 {
        Some(true)
    } else if current_px < low_20h && current_px < ema * 0.998 {
        Some(false)
    } else {
        None
    };
    Some(TrendSignal {
        high_20h,
        low_20h,
        ema_20: ema,
        entry_is_long,
    })
}

/// Evaluates trailing take-profit (3.0% from peak/trough) and hard stop-loss (2.5% from entry).
pub fn check_trend_exit(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
) -> (bool, &'static str, f64, f64) {
    if is_long {
        let trail_stop = peak_px * 0.97;
        let hard_stop = entry_px * 0.975;
        if current_px <= hard_stop {
            (true, "損切 -2.5%", trail_stop, hard_stop)
        } else if current_px <= trail_stop {
            (true, "トレーリング利確 -3.0%", trail_stop, hard_stop)
        } else {
            (false, "", trail_stop, hard_stop)
        }
    } else {
        let trail_stop = peak_px * 1.03;
        let hard_stop = entry_px * 1.025;
        if current_px >= hard_stop {
            (true, "損切 +2.5%", trail_stop, hard_stop)
        } else if current_px >= trail_stop {
            (true, "トレーリング利確 +3.0%", trail_stop, hard_stop)
        } else {
            (false, "", trail_stop, hard_stop)
        }
    }
}

pub fn build_hl_grid_levels(
    lower: f64,
    upper: f64,
    grid_count: usize,
    mid_px: f64,
) -> Vec<(usize, f64)> {
    let step = (upper - lower) / grid_count.max(1) as f64;
    let anchor = ((mid_px - lower) / step).round().clamp(0.0, grid_count as f64) as usize;
    (0..=grid_count)
        .filter(|&lvl| lvl != anchor)
        .map(|lvl| (lvl, lower + step * (lvl as f64)))
        .collect()
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn current_utc_day() -> u64 {
    unix_now_secs() / 86_400
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_hyperliquid_10_usd_min_notional_per_grid_rung() {
        // $30 * 3x = $90 / 8 rungs = $11.25/rung >= $10.5 -> OK even at lowest -4% buy rung!
        let sz = validate_hl_grid_feasibility("SOL", 30.0, 3, 8, 4.0, 70.0, 2).unwrap();
        assert!((sz - 0.16).abs() < 1e-9);
        assert!(sz * (70.0 * 0.96) >= 10.10);

        // Edge case where floor at mark_px is $10.50 -> lowest -4% rung is $10.08 -> bumps by 0.01 SOL to clear $10.10
        let sz_edge = validate_hl_grid_feasibility("SOL", 30.0, 3, 8, 4.0, 105.0, 2).unwrap();
        assert!(sz_edge * (105.0 * 0.96) >= 10.10);

        // High leverage up to MAX_HL_LEVERAGE (40x) scales per-rung notional cleanly
        let sz_high = validate_hl_grid_feasibility("BTC", 30.0, 40, 8, 4.0, 60_000.0, 5).unwrap();
        assert!((sz_high - 0.0025).abs() < 1e-6);

        // $20 * 2x = $40 / 8 rungs = $5/rung < $10.5 -> Rejected cleanly with hint
        let err = validate_hl_grid_feasibility("SOL", 20.0, 2, 8, 4.0, 70.0, 2)
            .unwrap_err()
            .to_string();
        assert!(err.contains("$10"));
        assert!(err.contains("FR金利獲得"));
    }

    #[test]
    fn builds_strictly_increasing_hl_grid_levels() {
        let lvls = build_hl_grid_levels(67.2, 72.8, 8, 70.0);
        assert_eq!(lvls.len(), 8);
        assert!(!lvls.iter().any(|(i, _)| *i == 4));
        for w in lvls.windows(2) {
            assert!(w[1].1 > w[0].1);
        }
    }

    #[test]
    fn detects_trend_breakout_and_trailing_stop_cleanly() {
        let mut candles = Vec::new();
        for _ in 0..25 {
            candles.push(HlCandle {
                high: 72.0,
                low: 68.0,
                close: 70.0,
            });
        }
        // Inside channel -> no signal
        let s_none = evaluate_trend_breakout(&candles, 71.0).unwrap();
        assert_eq!(s_none.entry_is_long, None);
        // Upward breakout above 72.0 & EMA20 -> LONG
        let s_long = evaluate_trend_breakout(&candles, 72.5).unwrap();
        assert_eq!(s_long.entry_is_long, Some(true));
        // Downward breakdown below 68.0 & EMA20 -> SHORT
        let s_short = evaluate_trend_breakout(&candles, 67.5).unwrap();
        assert_eq!(s_short.entry_is_long, Some(false));

        // Long entered at 72.5, rallied to 80.0, pulled back to 77.5 (<= 77.6) -> trailing exit!
        let (exit_trail, reason_t, _, _) = check_trend_exit(true, 72.5, 80.0, 77.5);
        assert!(exit_trail);
        assert!(reason_t.contains("トレーリング"));
        // Long entered at 72.5, dropped to 70.5 (<= 70.6875) -> hard stop!
        let (exit_sl, reason_s, _, _) = check_trend_exit(true, 72.5, 72.5, 70.5);
        assert!(exit_sl);
        assert!(reason_s.contains("損切"));
    }
}
