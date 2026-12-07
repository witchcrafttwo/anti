use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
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
    config::{
        normalize_hl_preset_id, HlBotConfig, HlExecutionMode, HlStrategyMode, MAX_HL_LEVERAGE,
        MAX_HL_MACRO_TREND_LEVERAGE, MAX_HL_MN_LEVERAGE, MN_UNIVERSE_COINS, MONITORED_HL_COINS,
    },
    simulator::{HlPaperSimulator, HlSimConfig, HlSimSnapshot},
    strategies::{
        check_bb_reversion_exit_with_params, check_dip_buyer_exit_with_params,
        check_macro_trend_exit_with_params, check_mn_basket_exit_with_params,
        check_pair_exit_with_params, check_wick_exit_with_params, compute_mm_quote,
        compute_mn_plan, compute_mn_plan_with_vol_brake, compute_short_vol_and_mom,
        auto_predict_effective_leverage, decide_auto_regime_switch, evaluate_auto_best,
        evaluate_auto_predict, evaluate_bb_reversion_with_params, evaluate_crash_shield,
        evaluate_dip_buyer_with_params, evaluate_macro_tsmom_with_params, evaluate_market_regime,
        evaluate_pair_spread_with_params, evaluate_portfolio_readiness,
        evaluate_wick_catcher_with_params, mm_preset_spec, mn_preset_spec, needs_requote,
        resolve_pair_alt_coin, validate_hl_mm_order_size, AutoBestCandidate, AutoBestConfig,
        AutoBestEval, AutoBestLaneInput, AutoPredictAssessment, BrakedMnPlan, CrashShieldConfig,
        CrashShieldEval, HlStrategyParams, MarketRegime, MnVolBrakeOpts, PortfolioConfig,
        PortfolioReadinessTelemetry, RangeReturnAction, RegimeAssessment, RegimeSwitchDecision,
        VolatileAction,
    },
    ws::HlWsTelemetry,
};

const MN_REBAL_DEADBAND_PCT: f64 = 0.10;
const MN_MAKER_MAX_ATTEMPTS: usize = 3;
const MN_MAKER_WAIT_MS: u64 = 4_500;

struct MnExecResult {
    filled: bool,
    used_maker: bool,
    used_ioc: bool,
}

fn default_true_live() -> bool {
    true
}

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
    #[serde(default)]
    strategy_entry_unix: u64,
    #[serde(default)]
    mm_bid_order: Option<HlTrackedOrder>,
    #[serde(default)]
    mm_ask_order: Option<HlTrackedOrder>,
    #[serde(default)]
    mn_last_rebal_unix: u64,
    #[serde(default)]
    mn_basket_base_equity_usd: f64,
    #[serde(default)]
    mn_basket_peak_pnl_pct: f64,
    #[serde(default)]
    mn_locked_until_rebal_unix: u64,
    #[serde(default)]
    mn_target_longs: Vec<String>,
    #[serde(default)]
    mn_target_shorts: Vec<String>,
    #[serde(default)]
    crash_shield_config: CrashShieldConfig,
    #[serde(default = "default_true_live")]
    ws_enabled: bool,
    #[serde(default)]
    auto_regime_enabled: bool,
    #[serde(default)]
    auto_regime_allow_mn: bool,
    #[serde(default)]
    volatile_action: VolatileAction,
    #[serde(default)]
    range_return_action: RangeReturnAction,
    #[serde(default)]
    auto_entered_mn: bool,
    #[serde(default)]
    portfolio_config: PortfolioConfig,
    #[serde(default)]
    max_daily_orders_override: Option<u32>,
    #[serde(default)]
    auto_resume_live: bool,
    #[serde(default)]
    was_live: bool,
    #[serde(default)]
    last_breaker_tripped: bool,
    #[serde(default = "default_true_live")]
    mn_vol_brake_enabled: bool,
    #[serde(default)]
    mn_maker_fills_count: u64,
    #[serde(default)]
    mn_ioc_fills_count: u64,
    #[serde(default)]
    stop_loss_pct_override: Option<f64>,
    #[serde(default)]
    strategy_params: HlStrategyParams,
    #[serde(default)]
    auto_best_config: AutoBestConfig,
    #[serde(default)]
    last_auto_best_switch_unix: u64,
    #[serde(default)]
    auto_best_switches: u64,
    #[serde(default)]
    auto_predict_sub_mode: String,
    #[serde(default)]
    auto_predict_active_coin: String,
    #[serde(default)]
    auto_predict_sl_pct: f64,
    #[serde(default)]
    auto_predict_trail_pct: f64,
    #[serde(default)]
    auto_predict_grid_center: f64,
    #[serde(default)]
    auto_predict_grid_start_equity_usd: f64,
    #[serde(default)]
    auto_predict_last_switch_unix: u64,
    #[serde(default)]
    auto_predict_switches: u64,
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
    pub mm_bid_usd: Option<f64>,
    pub mm_ask_usd: Option<f64>,
    pub mm_inventory_ratio: f64,
    pub mm_half_spread_pct: f64,
    pub mm_vol_pct: f64,
    pub mn_target_longs: Vec<String>,
    pub mn_target_shorts: Vec<String>,
    pub mn_next_rebal_secs: Option<u64>,
    pub mn_preview_summary: Option<String>,
    pub mn_vol_brake_enabled: bool,
    pub mn_vol_brake_active: bool,
    pub mn_basket_ann_vol_pct: f64,
    pub mn_effective_leverage: f64,
    pub mn_maker_fills_count: u64,
    pub mn_ioc_fills_count: u64,
    // Feature 1: Crash-Buy-Pause & Squeeze-Sell-Pause Shield
    pub crash_shield_enabled: bool,
    pub crash_shield_active: bool,
    pub crash_shield_reason: Option<String>,
    pub squeeze_shield_enabled: bool,
    pub squeeze_shield_active: bool,
    pub squeeze_shield_reason: Option<String>,
    pub squeeze_shield_activations: u64,
    pub crash_shield_btc_15m_pct: f64,
    pub crash_shield_coin_15m_pct: f64,
    pub crash_shield_coin_1h_pct: f64,
    pub crash_shield_coin_4h_pct: f64,
    pub crash_shield_broad_drops: usize,
    pub crash_shield_activations: u64,
    pub crash_btc_15m_threshold_pct: f64,
    pub crash_coin_15m_threshold_pct: f64,
    pub crash_coin_1h_threshold_pct: f64,
    // Feature 2: Hyperliquid WebSocket
    pub ws: HlWsTelemetry,
    // Feature 3: Market Regime & Auto-Switch
    pub auto_regime_enabled: bool,
    pub auto_regime_allow_mn: bool,
    pub volatile_action: String,
    pub volatile_action_label: String,
    pub range_return_action: String,
    pub range_return_action_label: String,
    pub last_auto_evacuate_unix: u64,
    pub last_auto_evacuate_reason: Option<String>,
    pub regime_id: String,
    pub regime_label: String,
    pub regime_recommended_strategy: String,
    pub regime_recommended_preset: String,
    pub regime_reason: String,
    pub auto_regime_switches: u64,
    // Future-ready Multi-Strategy Portfolio Config
    pub portfolio: PortfolioReadinessTelemetry,
    // Auto-Resume LIVE after container/PC restart
    pub auto_resume_live: bool,
    // Per-plan customizable parameters
    pub strategy_params: HlStrategyParams,
    // Feature 4: Simulator-backed Auto-Best Strategy Selector
    pub auto_best_config: AutoBestConfig,
    pub auto_best_eval: AutoBestEval,
    pub auto_best_switches: u64,
    pub last_auto_best_switch_unix: u64,
    // Feature 5: 7-Coin Predictive Regime Auto-Switcher
    pub auto_predict_eval: AutoPredictAssessment,
    pub auto_predict_sub_mode: String,
    pub auto_predict_active_coin: String,
    pub auto_predict_switches: u64,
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
    pub sim: HlSimSnapshot,
}

impl HlDashboardSnapshot {
    pub fn initializing(
        config: &HlBotConfig,
        detail: &str,
        live: HlLiveTelemetry,
        sim: HlSimSnapshot,
    ) -> Self {
        Self {
            exchange: "hyperliquid".to_string(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.to_string(),
            uptime_secs: 0,
            scan_interval_secs: config.scan_interval_secs,
            last_poll_age_secs: 0,
            markets: Vec::new(),
            live,
            sim,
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
    TakeProfit,
    ResetBreaker,
    UpdateStrategyParams {
        params: HlStrategyParams,
        preset_id: Option<String>,
        mn_vol_brake_enabled: Option<bool>,
    },
    UpdateAutoBest(AutoBestConfig),
    ApplyAutoBestNow,
    UpdateSim {
        capital_usd: f64,
        symbol: Option<String>,
        mm_leverage: Option<u32>,
        mn_leverage: Option<u32>,
    },
    SimAddLane {
        strategy: String,
        symbol: String,
        capital_usd: f64,
        leverage: u32,
        shields_enabled: bool,
        custom_name: Option<String>,
    },
    SimUpdateLane {
        lane_id: String,
        strategy: Option<String>,
        symbol: Option<String>,
        capital_usd: Option<f64>,
        leverage: Option<u32>,
        shields_enabled: Option<bool>,
        custom_name: Option<String>,
    },
    SimResetLane {
        lane_id: String,
    },
    SimRemoveLane {
        lane_id: String,
    },
    SimPopulateAll {
        capital_usd: f64,
        leverage: u32,
    },
    SetInitialEquity {
        initial_equity_usd: Option<f64>,
        reset_pnl_stats: bool,
    },
    UpdateAutomation {
        crash_shield_enabled: Option<bool>,
        squeeze_shield_enabled: Option<bool>,
        crash_btc_15m_pct: Option<f64>,
        crash_coin_15m_pct: Option<f64>,
        crash_coin_1h_pct: Option<f64>,
        ws_enabled: Option<bool>,
        auto_regime_enabled: Option<bool>,
        auto_regime_allow_mn: Option<bool>,
        volatile_action: Option<String>,
        range_return_action: Option<String>,
        portfolio_primary_strategy: Option<String>,
        portfolio_secondary_strategy: Option<String>,
        portfolio_primary_alloc_pct: Option<u32>,
        max_daily_orders: Option<u32>,
        reset_daily_orders: Option<bool>,
        auto_resume_live: Option<bool>,
        mn_vol_brake_enabled: Option<bool>,
        stop_loss_pct: Option<f64>,
    },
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
    strategy_entry_unix: u64,
    cached_candles: Vec<HlCandle>,
    cached_candles_coin: String,
    last_candles_at: Instant,
    // Dynamic MM state
    mm_bid_order: Option<HlTrackedOrder>,
    mm_ask_order: Option<HlTrackedOrder>,
    mm_preview_bid_usd: Option<f64>,
    mm_preview_ask_usd: Option<f64>,
    mm_inventory_ratio: f64,
    mm_half_spread_pct: f64,
    mm_vol_pct: f64,
    price_history: HashMap<String, VecDeque<(u64, f64)>>,
    // Market Neutral (12-coin Multi-Factor + Vol-Parity + Vol-Brake + Basket Profit-Lock) state
    mn_last_rebal_unix: u64,
    mn_basket_base_equity_usd: f64,
    mn_basket_peak_pnl_pct: f64,
    mn_locked_until_rebal_unix: u64,
    mn_target_longs: Vec<String>,
    strategy_params: HlStrategyParams,
    // Feature 4: Simulator-backed Auto-Best Strategy Selector
    auto_best_config: AutoBestConfig,
    last_auto_best_eval: AutoBestEval,
    last_auto_best_switch_unix: u64,
    auto_best_switches: u64,
    // Feature 5: 7-Coin Predictive Regime Auto-Switcher
    last_auto_predict_eval: AutoPredictAssessment,
    auto_predict_sub_mode: String,
    auto_predict_active_coin: String,
    auto_predict_sl_pct: f64,
    auto_predict_trail_pct: f64,
    auto_predict_grid_center: f64,
    auto_predict_grid_start_equity_usd: f64,
    auto_predict_last_switch_unix: u64,
    auto_predict_switches: u64,
    mn_target_shorts: Vec<String>,
    mn_preview_summary: Option<String>,
    mn_vol_brake_enabled: bool,
    mn_vol_brake_active: bool,
    mn_basket_ann_vol_pct: f64,
    mn_effective_leverage: f64,
    mn_maker_fills_count: u64,
    mn_ioc_fills_count: u64,
    mn_candles: HashMap<String, Vec<HlCandle>>,
    last_mn_candles_at: Instant,
    last_active_candles_at: Instant,
    // Parallel real-time paper simulator
    simulator: HlPaperSimulator,
    sim_state_path: PathBuf,
    last_sim_save_at: Instant,
    last_ws_sim_tick_at: Instant,
    // Feature 1: Crash-Buy-Pause & Squeeze-Sell-Pause Shield
    crash_shield_config: CrashShieldConfig,
    crash_shield_eval: CrashShieldEval,
    crash_shield_activations: u64,
    crash_shield_cancelled_buys: bool,
    squeeze_shield_activations: u64,
    squeeze_shield_cancelled_sells: bool,
    // Feature 2: Hyperliquid WebSocket
    ws_enabled: bool,
    ws_telemetry: HlWsTelemetry,
    last_ws_fast_tick_at: Instant,
    // Feature 3: Market Regime & Auto-Switch
    auto_regime_enabled: bool,
    auto_regime_allow_mn: bool,
    volatile_action: VolatileAction,
    range_return_action: RangeReturnAction,
    auto_entered_mn: bool,
    last_auto_evacuate_unix: u64,
    last_auto_evacuate_reason: Option<String>,
    current_regime: MarketRegime,
    last_regime_eval: RegimeAssessment,
    last_regime_switch_unix: u64,
    auto_regime_switches: u64,
    // Future-ready Multi-Strategy Portfolio Config
    portfolio_config: PortfolioConfig,
    max_daily_orders_override: Option<u32>,
    stop_loss_pct_override: Option<f64>,
    auto_resume_live: bool,
    was_live: bool,
    pending_auto_resume: bool,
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

        let sim_path = derive_sim_state_path(&config.live_state_path);
        let default_sim_cfg = HlSimConfig {
            capital_usd: config.budget_usd.clamp(10.0, 100_000.0),
            symbol: config.symbol.clone(),
            mm_leverage: config.leverage.clamp(1, 10),
            mn_leverage: 2,
        };
        let simulator = HlPaperSimulator::load_or_default(&sim_path, default_sim_cfg, unix_now_secs());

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
            strategy_entry_unix: 0,
            cached_candles: Vec::new(),
            cached_candles_coin: String::new(),
            last_candles_at: Instant::now() - Duration::from_secs(300),
            mm_bid_order: None,
            mm_ask_order: None,
            mm_preview_bid_usd: None,
            mm_preview_ask_usd: None,
            mm_inventory_ratio: 0.0,
            mm_half_spread_pct: 0.0,
            mm_vol_pct: 0.0,
            price_history: HashMap::new(),
            mn_last_rebal_unix: 0,
            mn_basket_base_equity_usd: 0.0,
            mn_basket_peak_pnl_pct: 0.0,
            mn_locked_until_rebal_unix: 0,
            mn_target_longs: Vec::new(),
            strategy_params: HlStrategyParams::default(),
            auto_best_config: AutoBestConfig::default(),
            last_auto_best_eval: AutoBestEval::default(),
            last_auto_best_switch_unix: 0,
            auto_best_switches: 0,
            last_auto_predict_eval: AutoPredictAssessment::default(),
            auto_predict_sub_mode: "cash".to_string(),
            auto_predict_active_coin: String::new(),
            auto_predict_sl_pct: 2.5,
            auto_predict_trail_pct: 3.2,
            auto_predict_grid_center: 0.0,
            auto_predict_grid_start_equity_usd: 0.0,
            auto_predict_last_switch_unix: 0,
            auto_predict_switches: 0,
            mn_target_shorts: Vec::new(),
            mn_preview_summary: None,
            mn_vol_brake_enabled: true,
            mn_vol_brake_active: false,
            mn_basket_ann_vol_pct: 0.0,
            mn_effective_leverage: config.leverage.clamp(1, MAX_HL_MN_LEVERAGE) as f64,
            mn_maker_fills_count: 0,
            mn_ioc_fills_count: 0,
            mn_candles: HashMap::new(),
            last_mn_candles_at: Instant::now() - Duration::from_secs(7200),
            last_active_candles_at: Instant::now() - Duration::from_secs(600),
            simulator,
            sim_state_path: sim_path,
            last_sim_save_at: Instant::now(),
            last_ws_sim_tick_at: Instant::now() - Duration::from_secs(10),
            crash_shield_config: CrashShieldConfig::default(),
            crash_shield_eval: CrashShieldEval {
                active: false,
                active_until_unix: 0,
                reason: None,
                squeeze_active: false,
                squeeze_until_unix: 0,
                squeeze_reason: None,
                btc_chg_15m_pct: 0.0,
                coin_chg_15m_pct: 0.0,
                coin_chg_1h_pct: 0.0,
                coin_chg_4h_pct: 0.0,
                broad_drop_count: 0,
                broad_rally_count: 0,
            },
            crash_shield_activations: 0,
            crash_shield_cancelled_buys: false,
            squeeze_shield_activations: 0,
            squeeze_shield_cancelled_sells: false,
            ws_enabled: true,
            ws_telemetry: HlWsTelemetry::default(),
            last_ws_fast_tick_at: Instant::now() - Duration::from_secs(30),
            auto_regime_enabled: false,
            auto_regime_allow_mn: false,
            volatile_action: VolatileAction::default(),
            range_return_action: RangeReturnAction::default(),
            auto_entered_mn: false,
            last_auto_evacuate_unix: 0,
            last_auto_evacuate_reason: None,
            current_regime: MarketRegime::Range,
            last_regime_eval: RegimeAssessment {
                regime: MarketRegime::Range,
                regime_id: MarketRegime::Range.id().to_string(),
                regime_label: MarketRegime::Range.label().to_string(),
                recommended_strategy: HlStrategyMode::Grid.id().to_string(),
                recommended_preset: "grid_std".to_string(),
                reason: "価格データ収集中...".to_string(),
                coin_chg_24h_pct: 0.0,
                vol_1m_pct: 0.2,
            },
            last_regime_switch_unix: 0,
            auto_regime_switches: 0,
            portfolio_config: PortfolioConfig::default(),
            max_daily_orders_override: None,
            stop_loss_pct_override: None,
            auto_resume_live: false,
            was_live: false,
            pending_auto_resume: false,
        };

        let _ = mgr.load_from_disk(&config.live_state_path);
        if mgr.signer.is_none() {
            mgr.mode = HlExecutionMode::DryRun;
            mgr.last_status_message = Some(
                "未設定: .env.hl に HL_PRIVATE_KEY (取引専用 API Wallet 推奨) を設定するとワンボタンで Hyperliquid 本番運用ができます".to_string(),
            );
        } else if should_auto_resume_live(
            mgr.auto_resume_live,
            mgr.was_live,
            mgr.circuit_breaker_tripped,
        ) {
            mgr.mode = HlExecutionMode::Live;
            mgr.pending_auto_resume = true;
            mgr.last_status_message = Some(format!(
                "[自動LIVE復帰] 再起動前の本番運用 ({} / {} {}x) を自動再開中...",
                mgr.strategy_mode.label(),
                mgr.symbol,
                mgr.leverage
            ));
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

    pub fn account_address(&self) -> Option<Address> {
        self.account_address
    }

    pub fn ws_enabled(&self) -> bool {
        self.ws_enabled
    }

    pub fn set_ws_telemetry(&mut self, telemetry: HlWsTelemetry) {
        self.ws_telemetry = telemetry;
    }

    pub fn is_live(&self) -> bool {
        self.mode == HlExecutionMode::Live && !self.circuit_breaker_tripped
    }

    pub fn needs_immediate_mn_rebalance(&self) -> bool {
        self.is_live()
            && self.strategy_mode == HlStrategyMode::MarketNeutral
            && self.mn_last_rebal_unix == 0
    }

    pub fn selected_symbol(&self) -> &str {
        &self.symbol
    }

    fn effective_max_daily_orders(&self, config: &HlBotConfig) -> u32 {
        match self.max_daily_orders_override {
            Some(v) => v.clamp(20, 2000),
            None => {
                let base = config.max_daily_orders.max(300).clamp(20, 2000);
                if self.strategy_mode == HlStrategyMode::DynamicMm {
                    base.max(400)
                } else {
                    base
                }
            }
        }
    }

    fn effective_stop_loss_pct(&self, config: &HlBotConfig) -> f64 {
        self.stop_loss_pct_override
            .unwrap_or(config.stop_loss_pct)
            .clamp(3.0, 25.0)
    }

    pub fn build_sim_snapshot(&self, markets: &HashMap<String, HlAssetMarket>) -> HlSimSnapshot {
        self.simulator.build_snapshot(unix_now_secs(), markets)
    }

    pub fn build_telemetry(&self, config: &HlBotConfig) -> HlLiveTelemetry {
        let preset_name = match self.strategy_mode {
            HlStrategyMode::DynamicMm => mm_preset_spec(&self.preset_id).label,
            HlStrategyMode::MarketNeutral => mn_preset_spec(&self.preset_id).2,
            _ => hl_preset_spec(&self.preset_id).2,
        };
        let drawdown_pct = if self.peak_equity_usd > 0.0 && self.last_account.account_value_usd > 0.0 {
            ((self.peak_equity_usd - self.last_account.account_value_usd) / self.peak_equity_usd
                * 100.0)
                .max(0.0)
        } else {
            0.0
        };
        let (open_buy_orders, open_sell_orders) = match self.strategy_mode {
            HlStrategyMode::Grid => (
                self.tracked_orders.values().filter(|o| o.is_buy).count(),
                self.tracked_orders.values().filter(|o| !o.is_buy).count(),
            ),
            HlStrategyMode::AutoPredict if self.auto_predict_sub_mode == "grid" => (
                self.tracked_orders.values().filter(|o| o.is_buy).count(),
                self.tracked_orders.values().filter(|o| !o.is_buy).count(),
            ),
            HlStrategyMode::DynamicMm => (
                usize::from(self.mm_bid_order.is_some()),
                usize::from(self.mm_ask_order.is_some()),
            ),
            _ => (
                self.last_open_orders.iter().filter(|o| o.side == "B").count(),
                self.last_open_orders.iter().filter(|o| o.side != "B").count(),
            ),
        };
        let effective_max_daily = self.effective_max_daily_orders(config);
        let mn_next_rebal_secs = if self.strategy_mode == HlStrategyMode::MarketNeutral
            && self.mn_last_rebal_unix > 0
        {
            let (rebal_secs, _, _) = mn_preset_spec(&self.preset_id);
            Some(rebal_secs.saturating_sub(unix_now_secs().saturating_sub(self.mn_last_rebal_unix)))
        } else {
            None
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
            stop_loss_pct: self.effective_stop_loss_pct(config),
            fr_min_apr_pct: config.fr_min_apr_pct,
            account_value_usd: self.last_account.account_value_usd,
            withdrawable_usd: self.last_account.withdrawable_usd,
            total_margin_used_usd: self.last_account.total_margin_used_usd,
            open_positions: self.last_account.positions.clone(),
            grid_lower_usd: self.grid_lower_usd,
            grid_upper_usd: self.grid_upper_usd,
            open_buy_orders,
            open_sell_orders,
            active_open_orders_count: self.last_open_orders.len(),
            live_fills_count: self.live_fills_count,
            live_realized_pnl_usd: self.live_realized_pnl_usd,
            initial_equity_usd: self.initial_equity_usd,
            current_drawdown_pct: drawdown_pct,
            daily_orders_placed: self.daily_orders_placed,
            max_daily_orders: effective_max_daily,
            circuit_breaker_tripped: self.circuit_breaker_tripped,
            circuit_breaker_reason: self.circuit_breaker_reason.clone(),
            last_status_message: self.last_status_message.clone(),
            mm_bid_usd: self
                .mm_bid_order
                .as_ref()
                .map(|o| o.price_usd)
                .or(self.mm_preview_bid_usd),
            mm_ask_usd: self
                .mm_ask_order
                .as_ref()
                .map(|o| o.price_usd)
                .or(self.mm_preview_ask_usd),
            mm_inventory_ratio: self.mm_inventory_ratio,
            mm_half_spread_pct: self.mm_half_spread_pct,
            mm_vol_pct: self.mm_vol_pct,
            mn_target_longs: self.mn_target_longs.clone(),
            mn_target_shorts: self.mn_target_shorts.clone(),
            mn_next_rebal_secs,
            mn_preview_summary: self.mn_preview_summary.clone(),
            mn_vol_brake_enabled: self.mn_vol_brake_enabled,
            mn_vol_brake_active: self.mn_vol_brake_active,
            mn_basket_ann_vol_pct: self.mn_basket_ann_vol_pct,
            mn_effective_leverage: self.mn_effective_leverage,
            mn_maker_fills_count: self.mn_maker_fills_count,
            mn_ioc_fills_count: self.mn_ioc_fills_count,
            crash_shield_enabled: self.crash_shield_config.enabled,
            crash_shield_active: self.crash_shield_config.enabled && self.crash_shield_eval.active,
            crash_shield_reason: self.crash_shield_eval.reason.clone(),
            squeeze_shield_enabled: self.crash_shield_config.squeeze_enabled,
            squeeze_shield_active: self.crash_shield_config.squeeze_enabled
                && self.crash_shield_eval.squeeze_active,
            squeeze_shield_reason: self.crash_shield_eval.squeeze_reason.clone(),
            squeeze_shield_activations: self.squeeze_shield_activations,
            crash_shield_btc_15m_pct: self.crash_shield_eval.btc_chg_15m_pct,
            crash_shield_coin_15m_pct: self.crash_shield_eval.coin_chg_15m_pct,
            crash_shield_coin_1h_pct: self.crash_shield_eval.coin_chg_1h_pct,
            crash_shield_coin_4h_pct: self.crash_shield_eval.coin_chg_4h_pct,
            crash_shield_broad_drops: self.crash_shield_eval.broad_drop_count,
            crash_shield_activations: self.crash_shield_activations,
            crash_btc_15m_threshold_pct: self.crash_shield_config.btc_drop_15m_pct,
            crash_coin_15m_threshold_pct: self.crash_shield_config.coin_drop_15m_pct,
            crash_coin_1h_threshold_pct: self.crash_shield_config.coin_drop_1h_pct,
            ws: self.ws_telemetry.clone(),
            auto_regime_enabled: self.auto_regime_enabled,
            auto_regime_allow_mn: self.auto_regime_allow_mn,
            volatile_action: self.volatile_action.id().to_string(),
            volatile_action_label: self.volatile_action.label().to_string(),
            range_return_action: self.range_return_action.id().to_string(),
            range_return_action_label: self.range_return_action.label().to_string(),
            last_auto_evacuate_unix: self.last_auto_evacuate_unix,
            last_auto_evacuate_reason: self.last_auto_evacuate_reason.clone(),
            regime_id: self.last_regime_eval.regime_id.clone(),
            regime_label: self.last_regime_eval.regime_label.clone(),
            regime_recommended_strategy: self.last_regime_eval.recommended_strategy.clone(),
            regime_recommended_preset: self.last_regime_eval.recommended_preset.clone(),
            regime_reason: self.last_regime_eval.reason.clone(),
            auto_regime_switches: self.auto_regime_switches,
            portfolio: evaluate_portfolio_readiness(
                &self.portfolio_config,
                self.budget_usd,
                self.leverage,
                self.leverage.min(MAX_HL_MN_LEVERAGE),
            ),
            auto_resume_live: self.auto_resume_live,
            strategy_params: self.strategy_params.clone(),
            auto_best_config: self.auto_best_config.clone(),
            auto_best_eval: self.last_auto_best_eval.clone(),
            auto_best_switches: self.auto_best_switches,
            last_auto_best_switch_unix: self.last_auto_best_switch_unix,
            auto_predict_eval: self.last_auto_predict_eval.clone(),
            auto_predict_sub_mode: self.auto_predict_sub_mode.clone(),
            auto_predict_active_coin: self.auto_predict_active_coin.clone(),
            auto_predict_switches: self.auto_predict_switches,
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
                    self.auto_entered_mn = false;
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
                    self.preset_id = normalize_hl_preset_id(&pid, self.strategy_mode);
                } else {
                    self.preset_id = normalize_hl_preset_id(&self.preset_id, self.strategy_mode);
                }
                self.refresh_dry_run_preview(markets);
                let target_desc = match self.strategy_mode {
                    HlStrategyMode::MarketNeutral => format!(
                        "12銘柄 (最大{}x)",
                        self.leverage.min(MAX_HL_MN_LEVERAGE)
                    ),
                    HlStrategyMode::AutoPredict => format!(
                        "7銘柄・自動予測 (最大{}x)",
                        self.leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    ),
                    HlStrategyMode::PairTrade => format!(
                        "{}/BTC サヤ取り (最大{}x)",
                        resolve_pair_alt_coin(&self.symbol),
                        self.leverage.min(MAX_HL_MACRO_TREND_LEVERAGE)
                    ),
                    HlStrategyMode::MacroTrend
                    | HlStrategyMode::WickCatcher
                    | HlStrategyMode::DipBuyer
                    | HlStrategyMode::BbReversion => format!(
                        "{} | 最大{}x",
                        self.symbol,
                        self.leverage.min(MAX_HL_MACRO_TREND_LEVERAGE)
                    ),
                    _ => format!("{} | {}x", self.symbol, self.leverage),
                };
                self.last_status_message = Some(format!(
                    "設定更新: {} | {target_desc} | 予算 ${:.0}",
                    self.strategy_mode.label(),
                    self.budget_usd
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateSim {
                capital_usd,
                symbol,
                mm_leverage,
                mn_leverage,
            } => {
                if !capital_usd.is_finite() || !(10.0..=100_000.0).contains(&capital_usd) {
                    return Err(
                        "シミュレーション元本は $10 〜 $100,000 の範囲で指定してください"
                            .to_string(),
                    );
                }
                let sym = match symbol {
                    Some(raw) => {
                        let s = raw.trim().to_ascii_uppercase();
                        if MONITORED_HL_COINS.contains(&s.as_str()) {
                            s
                        } else {
                            return Err(format!("未対応のシミュレーション銘柄: {raw}"));
                        }
                    }
                    None => self.simulator.config.symbol.clone(),
                };
                let mm_lev = mm_leverage
                    .unwrap_or(self.simulator.config.mm_leverage)
                    .clamp(1, 20);
                let mn_lev = mn_leverage
                    .unwrap_or(self.simulator.config.mn_leverage)
                    .clamp(1, MAX_HL_MN_LEVERAGE);
                let now_unix = unix_now_secs();
                self.simulator.reset_with(
                    HlSimConfig {
                        capital_usd,
                        symbol: sym,
                        mm_leverage: mm_lev,
                        mn_leverage: mn_lev,
                    },
                    now_unix,
                );
                let _ = self.tick_simulator(now_unix, markets);
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimAddLane {
                strategy,
                symbol,
                capital_usd,
                leverage,
                shields_enabled,
                custom_name,
            } => {
                let now_unix = unix_now_secs();
                self.simulator
                    .add_lane(
                        &strategy,
                        &symbol,
                        capital_usd,
                        leverage,
                        shields_enabled,
                        custom_name,
                        now_unix,
                    )
                    .map_err(|e| format!("{e:#}"))?;
                self.refresh_active_candles_if_needed().await;
                let _ = self.tick_simulator(now_unix, markets);
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimUpdateLane {
                lane_id,
                strategy,
                symbol,
                capital_usd,
                leverage,
                shields_enabled,
                custom_name,
            } => {
                let now_unix = unix_now_secs();
                self.simulator
                    .update_lane(
                        &lane_id,
                        strategy,
                        symbol,
                        capital_usd,
                        leverage,
                        shields_enabled,
                        custom_name,
                        now_unix,
                    )
                    .map_err(|e| format!("{e:#}"))?;
                self.refresh_active_candles_if_needed().await;
                let _ = self.tick_simulator(now_unix, markets);
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimResetLane { lane_id } => {
                let now_unix = unix_now_secs();
                self.simulator
                    .reset_lane(&lane_id, now_unix)
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.tick_simulator(now_unix, markets);
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimRemoveLane { lane_id } => {
                self.simulator
                    .remove_lane(&lane_id)
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimPopulateAll {
                capital_usd,
                leverage,
            } => {
                let now_unix = unix_now_secs();
                let added = self
                    .simulator
                    .populate_all_plans(capital_usd, leverage, now_unix)
                    .map_err(|e| format!("{e:#}"))?;
                if added > 0 {
                    self.refresh_active_candles_if_needed().await;
                    let _ = self.tick_simulator(now_unix, markets);
                }
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
                self.last_status_message = Some(format!(
                    "[シミュレーター全プラン一括追加] 新規 {added} レーンを追加しました（既存レーンはそのまま保持 / 合計 {} レーン稼働中）",
                    self.simulator.lane_count()
                ));
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SetInitialEquity {
                initial_equity_usd,
                reset_pnl_stats,
            } => {
                // Allowed even during LIVE without cancelling orders or touching positions.
                // Never raise peak_equity_usd above live account balance so manual initial-value input
                // cannot accidentally trip the -12% stop-loss breaker.
                let eq_now = self.last_account.account_value_usd;
                let target = match initial_equity_usd {
                    Some(v) => {
                        if !v.is_finite() || !(1.0..=10_000_000.0).contains(&v) {
                            return Err(
                                "初期値（開始時元本）は $1 〜 $10,000,000 の範囲で入力してください"
                                    .to_string(),
                            );
                        }
                        v
                    }
                    None => {
                        if eq_now > 0.0 {
                            eq_now
                        } else {
                            return Err(
                                "現在の口座評価額を取得できていません。金額を手入力してください"
                                    .to_string(),
                            );
                        }
                    }
                };
                self.initial_equity_usd = Some(target);
                if reset_pnl_stats {
                    self.live_fills_count = 0;
                    self.live_realized_pnl_usd = 0.0;
                    if eq_now > 0.0 {
                        self.peak_equity_usd = eq_now;
                    }
                }
                self.last_status_message = Some(format!(
                    "開始時元本（初期値）を ${:.2} に登録しました{}",
                    target,
                    if reset_pnl_stats {
                        "（約定回数・累計確定益も 0 にリセット済み）"
                    } else {
                        ""
                    }
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateAutomation {
                crash_shield_enabled,
                squeeze_shield_enabled,
                crash_btc_15m_pct,
                crash_coin_15m_pct,
                crash_coin_1h_pct,
                ws_enabled,
                auto_regime_enabled,
                auto_regime_allow_mn,
                volatile_action,
                range_return_action,
                portfolio_primary_strategy,
                portfolio_secondary_strategy,
                portfolio_primary_alloc_pct,
                max_daily_orders,
                reset_daily_orders,
                auto_resume_live,
                mn_vol_brake_enabled,
                stop_loss_pct,
            } => {
                // Allowed even during LIVE without stopping trading or cancelling orders.
                if let Some(en) = crash_shield_enabled {
                    self.crash_shield_config.enabled = en;
                    if !en {
                        self.crash_shield_eval.active = false;
                        self.crash_shield_eval.active_until_unix = 0;
                        self.crash_shield_eval.reason = None;
                    }
                }
                if let Some(en) = squeeze_shield_enabled {
                    self.crash_shield_config.squeeze_enabled = en;
                    if !en {
                        self.crash_shield_eval.squeeze_active = false;
                        self.crash_shield_eval.squeeze_until_unix = 0;
                        self.crash_shield_eval.squeeze_reason = None;
                    }
                }
                if let Some(v) = crash_btc_15m_pct {
                    if v.is_finite() {
                        self.crash_shield_config.btc_drop_15m_pct = v.clamp(0.5, 10.0);
                    }
                }
                if let Some(v) = crash_coin_15m_pct {
                    if v.is_finite() {
                        self.crash_shield_config.coin_drop_15m_pct = v.clamp(0.5, 15.0);
                    }
                }
                if let Some(v) = crash_coin_1h_pct {
                    if v.is_finite() {
                        self.crash_shield_config.coin_drop_1h_pct = v.clamp(1.0, 20.0);
                    }
                }
                if let Some(en) = ws_enabled {
                    self.ws_enabled = en;
                    self.ws_telemetry.enabled = en;
                    if !en {
                        self.ws_telemetry.connected = false;
                        self.ws_telemetry.state = "DISABLED".to_string();
                    }
                }
                if let Some(en) = auto_regime_enabled {
                    self.auto_regime_enabled = en;
                }
                if let Some(en) = auto_regime_allow_mn {
                    self.auto_regime_allow_mn = en;
                }
                if let Some(va) = volatile_action {
                    self.volatile_action = VolatileAction::from_str_loose(&va);
                }
                if let Some(ra) = range_return_action {
                    self.range_return_action = RangeReturnAction::from_str_loose(&ra);
                }
                if let Some(p) = portfolio_primary_strategy {
                    let norm = match p.trim().to_ascii_lowercase().as_str() {
                        "mm" | "dynamic_mm" => "mm",
                        _ => "grid",
                    };
                    self.portfolio_config.primary_strategy = norm.to_string();
                }
                if let Some(s) = portfolio_secondary_strategy {
                    let norm = match s.trim().to_ascii_lowercase().as_str() {
                        "mm" | "dynamic_mm" => "mm",
                        "funding" => "funding",
                        _ => "market_neutral",
                    };
                    self.portfolio_config.secondary_strategy = norm.to_string();
                }
                if let Some(pct) = portfolio_primary_alloc_pct {
                    self.portfolio_config.primary_alloc_pct = pct.clamp(20, 80);
                }
                if let Some(limit) = max_daily_orders {
                    self.max_daily_orders_override = Some(limit.clamp(20, 2000));
                }
                if reset_daily_orders.unwrap_or(false) {
                    self.daily_orders_placed = 0;
                }
                if let Some(en) = auto_resume_live {
                    self.auto_resume_live = en;
                }
                if let Some(en) = mn_vol_brake_enabled {
                    self.mn_vol_brake_enabled = en;
                    if !en {
                        self.mn_vol_brake_active = false;
                        self.mn_effective_leverage =
                            self.leverage.clamp(1, MAX_HL_MN_LEVERAGE) as f64;
                    }
                }
                if let Some(sl) = stop_loss_pct {
                    if sl.is_finite() {
                        self.stop_loss_pct_override = Some(sl.clamp(3.0, 25.0));
                    }
                }
                // Keep parallel_enabled false until multi-lane execution is explicitly activated
                self.portfolio_config.parallel_enabled = false;

                // Recompute regime recommendation & MN preview immediately so UI reflects updated actions
                self.evaluate_guards_and_regime(unix_now_secs(), markets);
                self.refresh_dry_run_preview(markets);

                let eff_daily = self.effective_max_daily_orders(config);
                let eff_sl = self.effective_stop_loss_pct(config);
                self.last_status_message = Some(format!(
                    "高度防御・最適化を更新: 急落買停止={} / 急騰売停止={} | WS={} | 自動切替={} (急変→{} / 復帰→{}) | MNボラ減速={} | 損切CB=-{eff_sl:.0}% | 再起動復帰={} | 上限 {}/日",
                    if self.crash_shield_config.enabled { "ON" } else { "OFF" },
                    if self.crash_shield_config.squeeze_enabled { "ON" } else { "OFF" },
                    if self.ws_enabled { "ON" } else { "OFF" },
                    if self.auto_regime_enabled { "ON" } else { "OFF" },
                    self.volatile_action.short_label(),
                    self.range_return_action.short_label(),
                    if self.mn_vol_brake_enabled { "ON" } else { "OFF" },
                    if self.auto_resume_live { "ON" } else { "OFF" },
                    eff_daily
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
                if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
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
            HlControlAction::TakeProfit => {
                let _ = self.sync_account().await;
                let open_positions = self.last_account.positions.clone();
                if open_positions.is_empty() && self.last_open_orders.is_empty() {
                    return Err("現在保有中の建玉がありません".to_string());
                }
                let upnl_before: f64 = open_positions.iter().map(|p| p.unrealized_pnl_usd).sum();
                let was_live = self.mode == HlExecutionMode::Live;
                let now_unix = unix_now_secs();

                let (cancelled, closed) = if was_live
                    && self.strategy_mode == HlStrategyMode::MarketNeutral
                    && self.signer.is_some()
                {
                    let signer = self.signer.clone().unwrap();
                    let cancelled = self.cancel_all_open_orders(markets).await.unwrap_or(0);
                    let max_daily = self.effective_max_daily_orders(config);
                    let mut closed_cnt = 0usize;
                    for pos in &open_positions {
                        let Some(mkt) = markets.get(&pos.coin).cloned() else {
                            continue;
                        };
                        let is_buy = pos.szi < 0.0;
                        match self
                            .execute_mn_maker_chase_order(
                                &signer,
                                &mkt,
                                is_buy,
                                pos.szi.abs(),
                                true,
                                max_daily,
                            )
                            .await
                        {
                            Ok(res) if res.filled => {
                                self.live_fills_count += 1;
                                self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                                if res.used_maker {
                                    self.mn_maker_fills_count += 1;
                                }
                                if res.used_ioc {
                                    self.mn_ioc_fills_count += 1;
                                }
                                closed_cnt += 1;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(coin = %pos.coin, error = %err, "Manual MN take-profit close failed");
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    // Fallback sweep in case any residual leg remains
                    let _ = self.sync_account().await;
                    if !self.last_account.positions.is_empty() {
                        let (_, rem_closed) = self
                            .close_all_orders_and_positions(markets)
                            .await
                            .unwrap_or((0, 0));
                        closed_cnt += rem_closed;
                    }
                    (cancelled, closed_cnt)
                } else {
                    self.close_all_orders_and_positions(markets)
                        .await
                        .map_err(|e| format!("{e:#}"))?
                };

                let _ = self.sync_account().await;
                if was_live {
                    match self.strategy_mode {
                        HlStrategyMode::MarketNeutral => {
                            let (rebal_secs, _, _) = mn_preset_spec(&self.preset_id);
                            self.mn_locked_until_rebal_unix = if self.mn_last_rebal_unix > 0 {
                                self.mn_last_rebal_unix.saturating_add(rebal_secs)
                            } else {
                                now_unix.saturating_add(rebal_secs)
                            };
                            self.mn_basket_peak_pnl_pct = 0.0;
                            let rem = self.mn_locked_until_rebal_unix.saturating_sub(now_unix);
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] {closed}件決済 (目安 {:+.2}$) → 次回リバランス ({}h{:02}m後) まで現金100%待機 (LIVE継続)",
                                upnl_before,
                                rem / 3600,
                                (rem % 3600) / 60
                            ));
                        }
                        HlStrategyMode::MacroTrend
                        | HlStrategyMode::Trend
                        | HlStrategyMode::WickCatcher
                        | HlStrategyMode::DipBuyer
                        | HlStrategyMode::BbReversion
                        | HlStrategyMode::PairTrade => {
                            self.trend_last_exit_unix = now_unix;
                            self.trend_peak_px = 0.0;
                            self.strategy_entry_unix = 0;
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] {closed}件決済 (目安 {:+.2}$) → 冷却後に次回チャンス待機 (LIVE継続)",
                                upnl_before
                            ));
                        }
                        HlStrategyMode::AutoPredict => {
                            self.auto_predict_sub_mode = "cash".to_string();
                            self.auto_predict_active_coin.clear();
                            self.auto_predict_last_switch_unix = now_unix;
                            self.trend_peak_px = 0.0;
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.tracked_orders.clear();
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] 注文 {cancelled}件取消 / {closed}件決済 (目安 {:+.2}$) → 現金待機・冷却後に次回予測 (LIVE継続)",
                                upnl_before
                            ));
                        }
                        HlStrategyMode::Grid
                        | HlStrategyMode::DynamicMm
                        | HlStrategyMode::Funding => {
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.mm_bid_order = None;
                            self.mm_ask_order = None;
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] 注文 {cancelled}件取消 / {closed}件決済 (目安 {:+.2}$) → LIVE 継続",
                                upnl_before
                            ));
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[手動決済・利確完了] 注文 {cancelled}件取消 / ポジション {closed}件決済 (目安 {:+.2}$ / DRY_RUN維持)",
                        upnl_before
                    ));
                }
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateStrategyParams {
                mut params,
                preset_id,
                mn_vol_brake_enabled,
            } => {
                params.sanitize();
                self.strategy_params = params;
                if let Some(vb) = mn_vol_brake_enabled {
                    self.mn_vol_brake_enabled = vb;
                }
                if let Some(pid) = preset_id {
                    self.preset_id = normalize_hl_preset_id(&pid, self.strategy_mode);
                }
                self.refresh_dry_run_preview(markets);
                self.last_status_message = Some(format!(
                    "[プラン別パラメータ保存完了] {} の設定を反映しました（無停止適用・再起動後も保持）",
                    self.strategy_mode.label()
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateAutoBest(mut cfg) => {
                cfg.sanitize();
                self.auto_best_config = cfg;
                self.refresh_auto_best_eval(unix_now_secs(), markets);
                self.last_status_message = Some(format!(
                    "[自動ベスト切替設定を更新] 状態={} | 稼働≥{}h・約定≥{}回・差≥+{:.1}%・冷却{}h・最大{}x",
                    if self.auto_best_config.enabled {
                        "ON (全自動)"
                    } else {
                        "OFF (提案のみ)"
                    },
                    self.auto_best_config.min_elapsed_hours,
                    self.auto_best_config.min_fills,
                    self.auto_best_config.min_score_advantage_pct,
                    self.auto_best_config.cooldown_hours,
                    self.auto_best_config.max_leverage
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
            HlControlAction::ApplyAutoBestNow => {
                let now_unix = unix_now_secs();
                self.refresh_auto_best_eval(now_unix, markets);
                let Some(cand) = self.last_auto_best_eval.best_candidate.clone() else {
                    return Err(format!(
                        "現在適用できるベスト候補がありません: {}",
                        self.last_auto_best_eval.reason
                    ));
                };
                if self.last_auto_best_eval.is_same_as_current {
                    return Err("すでに現在のおすすめ1位プランで運用中です".to_string());
                }
                self.apply_auto_best_candidate(&cand, now_unix, config, markets, true)
                    .await?;
                self.refresh_auto_best_eval(now_unix, markets);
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
                self.auto_entered_mn = false;
                self.last_auto_evacuate_unix = 0;
                self.last_auto_evacuate_reason = None;
                self.start_live_strategy(config, markets)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config))
            }
        }
    }

    /// Called when Hyperliquid WebSocket delivers live `allMids` updates.
    /// Records 5s high-resolution samples, ticks the 4-lane simulator every 3s, and
    /// returns `true` if a newly activated crash shield warrants an immediate fast tick.
    pub fn on_ws_mids_update(&mut self, markets: &HashMap<String, HlAssetMarket>) -> bool {
        let now_unix = unix_now_secs();
        self.record_price_samples(now_unix, markets);
        let prev_active = self.crash_shield_config.enabled && self.crash_shield_eval.active;
        let prev_squeeze =
            self.crash_shield_config.squeeze_enabled && self.crash_shield_eval.squeeze_active;
        self.evaluate_guards_and_regime(now_unix, markets);
        let now_active = self.crash_shield_config.enabled && self.crash_shield_eval.active;
        let now_squeeze =
            self.crash_shield_config.squeeze_enabled && self.crash_shield_eval.squeeze_active;

        // Tick multi-lane real-time paper simulator every 3s on live WS prices so rapid wicks are captured
        if self.last_ws_sim_tick_at.elapsed() >= Duration::from_secs(3) {
            self.last_ws_sim_tick_at = Instant::now();
            let sim_changed = self.tick_simulator(now_unix, markets);
            if sim_changed || self.last_sim_save_at.elapsed() >= Duration::from_secs(60) {
                let _ = self.simulator.save_to_disk(&self.sim_state_path);
                self.last_sim_save_at = Instant::now();
            }
        }

        // Trigger immediate live reaction if Crash Shield OR Squeeze Shield JUST engaged while LIVE!
        self.is_live() && ((!prev_active && now_active) || (!prev_squeeze && now_squeeze))
    }

    /// Event-driven fast tick invoked by WebSocket fills/orderUpdates or sudden crash triggers.
    /// Throttled to at most once every `min_gap_ms` milliseconds so we stay responsive without spamming REST.
    pub async fn on_fast_ws_tick(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        reason: &str,
        min_gap_ms: u64,
    ) -> bool {
        if !self.is_live()
            || self.last_ws_fast_tick_at.elapsed() < Duration::from_millis(min_gap_ms)
        {
            return false;
        }
        self.last_ws_fast_tick_at = Instant::now();
        // Force fresh account sync by bypassing the 12s REST throttle
        self.last_sync_at = Instant::now() - Duration::from_secs(60);
        tracing::info!(reason, symbol = %self.symbol, "Hyperliquid WS fast-tick triggered");
        self.on_tick(config, markets).await;
        true
    }

    pub async fn on_tick(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let now_unix = unix_now_secs();
        self.record_price_samples(now_unix, markets);
        self.refresh_mn_candles_if_needed(false).await;
        self.refresh_active_candles_if_needed().await;
        self.evaluate_guards_and_regime(now_unix, markets);

        let sim_changed = self.tick_simulator(now_unix, markets);
        if sim_changed || self.last_sim_save_at.elapsed() >= Duration::from_secs(60) {
            let _ = self.simulator.save_to_disk(&self.sim_state_path);
            self.last_sim_save_at = Instant::now();
        }
        self.refresh_auto_best_eval(now_unix, markets);

        if self.account_address.is_none() {
            self.refresh_dry_run_preview(markets);
            return;
        }
        self.maybe_rollover_day();

        let sync_interval = if self.mode == HlExecutionMode::Live {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(60)
        };
        if self.last_sync_at.elapsed() < sync_interval {
            if self.mode != HlExecutionMode::Live {
                self.refresh_dry_run_preview(markets);
            }
            return;
        }

        if let Err(err) = self.sync_account().await {
            warn!(error = %err, "Hyperliquid account sync failed");
            return;
        }

        if self.mode != HlExecutionMode::Live || self.circuit_breaker_tripped {
            self.refresh_dry_run_preview(markets);
            return;
        }

        // Complete seamless LIVE auto-resume after container/PC restart (preserving existing exchange orders!)
        if self.pending_auto_resume {
            self.pending_auto_resume = false;
            let needs_grid_init = self.strategy_mode == HlStrategyMode::Grid
                && (self.grid_lower_usd.is_none()
                    || self.grid_upper_usd.is_none()
                    || (self.tracked_orders.is_empty() && self.last_open_orders.is_empty()));
            if needs_grid_init {
                if let Err(err) = self.start_live_strategy(config, markets).await {
                    warn!(error = %err, "Auto-resume start_live_strategy failed; falling back to DRY_RUN");
                    self.mode = HlExecutionMode::DryRun;
                    self.last_status_message = Some(format!(
                        "[自動LIVE復帰失敗 → DRY_RUN] {err:#}"
                    ));
                    let _ = self.save_to_disk(&config.live_state_path);
                    return;
                }
            } else {
                self.last_status_message = Some(format!(
                    "[自動LIVE復帰完了] 再起動前の {} ({} {}x / 既存注文 {}件) を無停止で引き継ぎました",
                    self.strategy_mode.label(),
                    self.symbol,
                    self.leverage,
                    self.last_open_orders.len()
                ));
            }
            let _ = self.save_to_disk(&config.live_state_path);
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
        let eff_stop_loss = self.effective_stop_loss_pct(config);
        if self.peak_equity_usd > 0.0 && equity > 0.0 {
            let dd_pct = ((self.peak_equity_usd - equity) / self.peak_equity_usd) * 100.0;
            if dd_pct >= eff_stop_loss {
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
                            "自動損切り発動: ドローダウン -{dd_pct:.1}% >= 許容 -{eff_stop_loss:.1}%"
                        ),
                    )
                    .await;
                    return;
                }
            } else {
                self.dd_breach_streak = 0;
            }
        }

        // Feature 3: Optional Auto-Regime strategy switch (only active when user explicitly enabled it)
        self.maybe_auto_switch_regime(now_unix, config, markets).await;
        if self.mode != HlExecutionMode::Live || self.circuit_breaker_tripped {
            return;
        }

        // Feature 4: Optional Simulator-Backed Auto-Best strategy switch (only active when explicitly enabled)
        self.maybe_auto_switch_best(now_unix, config, markets).await;
        if self.mode != HlExecutionMode::Live || self.circuit_breaker_tripped {
            return;
        }

        let res = match self.strategy_mode {
            HlStrategyMode::Grid => self.tick_live_grid(config, markets).await,
            HlStrategyMode::DynamicMm => self.tick_live_dynamic_mm(config, markets).await,
            HlStrategyMode::MarketNeutral => self.tick_live_market_neutral(config, markets).await,
            HlStrategyMode::MacroTrend => self.tick_live_macro_trend(config, markets).await,
            HlStrategyMode::WickCatcher => self.tick_live_wick_catcher(config, markets).await,
            HlStrategyMode::DipBuyer => self.tick_live_dip_buyer(config, markets).await,
            HlStrategyMode::BbReversion => self.tick_live_bb_reversion(config, markets).await,
            HlStrategyMode::PairTrade => self.tick_live_pair_trade(config, markets).await,
            HlStrategyMode::AutoPredict => self.tick_live_auto_predict(config, markets).await,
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

    fn evaluate_guards_and_regime(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let current_px = markets
            .get(&self.symbol)
            .map(|m| m.mid_px)
            .unwrap_or(0.0);
        let active_candles = self.mn_candles.get(&self.symbol).map(|v| v.as_slice());

        let prev_active = self.crash_shield_eval.active;
        let prev_squeeze = self.crash_shield_eval.squeeze_active;
        let eval = evaluate_crash_shield(
            &self.crash_shield_config,
            now_unix,
            &self.symbol,
            current_px,
            &self.price_history,
            active_candles,
            prev_active,
            self.crash_shield_eval.active_until_unix,
            prev_squeeze,
            self.crash_shield_eval.squeeze_until_unix,
        );
        if self.crash_shield_config.enabled && !prev_active && eval.active {
            self.crash_shield_activations = self.crash_shield_activations.saturating_add(1);
        }
        if self.crash_shield_config.squeeze_enabled && !prev_squeeze && eval.squeeze_active {
            self.squeeze_shield_activations = self.squeeze_shield_activations.saturating_add(1);
        }
        self.crash_shield_eval = eval;

        let (vol_1m, _) = self.short_vol_and_mom(&self.symbol);
        let safe_mn_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };
        let mn_feasible = base_eq * (safe_mn_lev as f64) >= 48.0 && self.mn_candles.len() >= 8;

        let assessment = evaluate_market_regime(
            self.current_regime,
            &self.crash_shield_eval,
            vol_1m * 100.0,
            current_px,
            active_candles,
            self.auto_regime_allow_mn,
            mn_feasible,
            self.volatile_action,
            self.range_return_action,
        );
        self.current_regime = assessment.regime;
        self.last_regime_eval = assessment;
        self.last_auto_predict_eval =
            evaluate_auto_predict(markets, &self.mn_candles, &self.strategy_params);
    }

    fn crash_buy_pause_effective(&self, pos_szi: f64) -> bool {
        // Short-aware rule: NEVER block buy orders when holding a short (those buys are take-profit!)
        self.crash_shield_config.enabled && self.crash_shield_eval.active && pos_szi >= -1e-12
    }

    fn squeeze_sell_pause_effective(&self, pos_szi: f64) -> bool {
        // Long-aware rule: NEVER block sell orders when holding a long (those sells are take-profit!)
        self.crash_shield_config.squeeze_enabled
            && self.crash_shield_eval.squeeze_active
            && pos_szi <= 1e-12
    }

    fn refresh_auto_best_eval(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let snap = self.simulator.build_snapshot(now_unix, markets);
        let inputs: Vec<AutoBestLaneInput> = snap
            .lanes
            .into_iter()
            .map(|l| AutoBestLaneInput {
                lane_id: l.id,
                display_name: l.name,
                sim_strategy: l.strategy,
                sim_symbol: l.symbol,
                pnl_pct: l.pnl_pct,
                max_drawdown_pct: l.max_drawdown_pct,
                fills_count: l.fills_count,
                elapsed_secs: l.elapsed_secs,
            })
            .collect();
        self.last_auto_best_eval = evaluate_auto_best(
            &self.auto_best_config,
            &inputs,
            self.strategy_mode,
            &self.preset_id,
            &self.symbol,
            now_unix,
            self.last_auto_best_switch_unix,
        );
    }

    async fn maybe_auto_switch_best(
        &mut self,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if self.mode != HlExecutionMode::Live
            || self.circuit_breaker_tripped
            || !self.auto_best_config.enabled
            || !self.last_auto_best_eval.should_switch
        {
            return;
        }
        let Some(cand) = self.last_auto_best_eval.best_candidate.clone() else {
            return;
        };
        if let Err(err) = self
            .apply_auto_best_candidate(&cand, now_unix, config, markets, false)
            .await
        {
            warn!(error = %err, target = %cand.display_name, "Auto-Best switch failed");
        }
    }

    async fn apply_auto_best_candidate(
        &mut self,
        cand: &AutoBestCandidate,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        is_manual: bool,
    ) -> Result<(), String> {
        let was_live = self.mode == HlExecutionMode::Live;
        let next_mode = HlStrategyMode::from_str_loose(&cand.strategy_mode);
        let next_preset = normalize_hl_preset_id(&cand.preset_id, next_mode);
        let next_symbol = if matches!(
            next_mode,
            HlStrategyMode::MarketNeutral | HlStrategyMode::AutoPredict
        ) {
            self.symbol.clone()
        } else {
            cand.symbol.clone()
        };
        let safe_lev = self
            .leverage
            .clamp(1, self.auto_best_config.max_leverage.clamp(1, 3));

        if was_live {
            let _ = self.close_all_orders_and_positions(markets).await;
            let _ = self.sync_account().await;
        }

        self.strategy_mode = next_mode;
        self.preset_id = next_preset;
        self.symbol = next_symbol;
        self.leverage = safe_lev;
        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.mm_bid_order = None;
        self.mm_ask_order = None;
        self.mn_last_rebal_unix = 0;
        self.mn_basket_base_equity_usd = 0.0;
        self.mn_basket_peak_pnl_pct = 0.0;
        self.mn_locked_until_rebal_unix = 0;
        self.trend_peak_px = 0.0;
        self.trend_last_exit_unix = 0;
        self.strategy_entry_unix = 0;
        self.auto_entered_mn = false;
        self.auto_predict_sub_mode = "cash".to_string();
        self.auto_predict_active_coin.clear();
        self.auto_predict_last_switch_unix = 0;

        let tag = if is_manual {
            "手動1クリック・ベスト切替"
        } else {
            "自動ベスト戦略切替"
        };

        if was_live {
            if let Err(err) = self.start_live_strategy(config, markets).await {
                self.mode = HlExecutionMode::DryRun;
                let msg = format!(
                    "[{tag} 開始失敗 → DRY_RUN] {} への切替失敗: {err:#}",
                    cand.display_name
                );
                self.last_status_message = Some(msg.clone());
                let _ = self.save_to_disk(&config.live_state_path);
                return Err(msg);
            }
        } else {
            self.refresh_dry_run_preview(markets);
        }

        self.last_auto_best_switch_unix = now_unix;
        self.auto_best_switches = self.auto_best_switches.saturating_add(1);
        self.last_status_message = Some(format!(
            "[{tag}完了] {} ({} {}x / スコア {:+.2}・損益 {:+.2}%) へ移行しました{}",
            cand.display_name,
            self.symbol,
            self.leverage,
            cand.score,
            cand.pnl_pct,
            if was_live { " (LIVE継続)" } else { " (DRY_RUN設定反映)" }
        ));
        let _ = self.save_to_disk(&config.live_state_path);
        Ok(())
    }

    async fn maybe_auto_switch_regime(
        &mut self,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if !self.auto_regime_enabled || self.mode != HlExecutionMode::Live {
            return;
        }
        let safe_mn_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };
        let mn_feasible = base_eq * (safe_mn_lev as f64) >= 48.0 && self.mn_candles.len() >= 8;
        let elapsed_since_last = if self.last_regime_switch_unix > 0 {
            Some(now_unix.saturating_sub(self.last_regime_switch_unix))
        } else {
            None
        };

        let decision = decide_auto_regime_switch(
            self.strategy_mode,
            &self.preset_id,
            self.current_regime,
            self.volatile_action,
            self.range_return_action,
            self.auto_regime_allow_mn,
            self.auto_entered_mn,
            mn_feasible,
            elapsed_since_last,
        );
        if decision == RegimeSwitchDecision::NoChange {
            return;
        }

        let reason = self.last_regime_eval.reason.clone();
        match decision {
            RegimeSwitchDecision::NoChange => {}
            RegimeSwitchDecision::EvacuateToUsdc => {
                let (cancelled, closed) = self
                    .close_all_orders_and_positions(markets)
                    .await
                    .unwrap_or((0, 0));
                let _ = self.sync_account().await;
                self.mode = HlExecutionMode::DryRun;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                self.auto_entered_mn = false;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                self.last_auto_evacuate_unix = now_unix;
                self.last_auto_evacuate_reason = Some(reason.clone());
                self.last_status_message = Some(format!(
                    "[急変退避 → USDC待機] 急変検知のため注文 {cancelled}件取消・建玉 {closed}件決済し DRY_RUN へ安全停止 ({reason})"
                ));
                let _ = self.save_to_disk(&config.live_state_path);
            }
            RegimeSwitchDecision::SwitchToMmDefensive => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                // Validate MM feasibility BEFORE cancelling existing grid orders
                if validate_hl_mm_order_size(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                )
                .is_err()
                {
                    return;
                }
                let _ = self.cancel_all_open_orders(markets).await;
                if let Some(signer) = self.signer.clone() {
                    let _ = self
                        .client
                        .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                        .await;
                }
                self.strategy_mode = HlStrategyMode::DynamicMm;
                self.preset_id = "mm_defensive".to_string();
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                self.auto_entered_mn = false;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                let _ = self.sync_account().await;
                self.last_status_message = Some(format!(
                    "[自動レジーム切替 → 防御 MM] 既存建玉を保持したまま動的防御へ移行 ({reason})"
                ));
                let _ = self.save_to_disk(&config.live_state_path);
            }
            RegimeSwitchDecision::SwitchToMarketNeutral { from_volatile } => {
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let target_gross = effective_budget * (safe_mn_lev as f64);
                if self.mn_candles.len() < 8 || target_gross < 48.0 {
                    return;
                }
                let (_, buffer_k, _) = mn_preset_spec("mn_24h");
                let fr_map: HashMap<String, f64> = markets
                    .iter()
                    .map(|(k, m)| (k.clone(), m.funding_apr_pct))
                    .collect();
                let cur_signed: HashMap<String, f64> = self
                    .last_account
                    .positions
                    .iter()
                    .map(|p| (p.coin.clone(), p.szi))
                    .collect();
                // Pre-validate MN basket plan BEFORE cancelling existing orders
                if compute_mn_plan(&self.mn_candles, &fr_map, &cur_signed, target_gross, buffer_k)
                    .is_err()
                {
                    return;
                }
                let _ = self.cancel_all_open_orders(markets).await;
                let _ = self.sync_account().await;
                self.strategy_mode = HlStrategyMode::MarketNeutral;
                self.preset_id = "mn_24h".to_string();
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                self.auto_entered_mn = true;
                self.mn_last_rebal_unix = 0;
                self.mn_basket_base_equity_usd = 0.0;
                self.mn_basket_peak_pnl_pct = 0.0;
                self.mn_locked_until_rebal_unix = 0;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                let trigger_label = if from_volatile {
                    "急変検知により"
                } else {
                    "持続トレンド検知により"
                };
                self.last_status_message = Some(format!(
                    "[自動レジーム切替 → マーケットニュートラル] {trigger_label}12銘柄MNへ移行 ({reason})"
                ));
                let _ = self.save_to_disk(&config.live_state_path);
            }
            RegimeSwitchDecision::SwitchToGrid { preset_id } => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let (half_pct, grid_count, _) = hl_preset_spec(preset_id);
                let Ok(order_sz) = validate_hl_grid_feasibility(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    grid_count,
                    half_pct,
                    mkt.mark_px,
                    mkt.sz_decimals,
                ) else {
                    return;
                };
                if self.strategy_mode == HlStrategyMode::MarketNeutral {
                    let _ = self.close_all_orders_and_positions(markets).await;
                    let _ = self.sync_account().await;
                    self.strategy_mode = HlStrategyMode::Grid;
                    self.preset_id = preset_id.to_string();
                    self.mm_bid_order = None;
                    self.mm_ask_order = None;
                    self.auto_entered_mn = false;
                    if let Err(err) = self.start_live_strategy(config, markets).await {
                        warn!(error = %err, "Failed transitioning MN -> Grid on Range");
                        self.mode = HlExecutionMode::DryRun;
                        self.last_status_message = Some(format!(
                            "[自動レジーム切替エラー] MN 決済後のグリッド再配置に失敗したため DRY_RUN 停止: {err:#}"
                        ));
                        let _ = self.save_to_disk(&config.live_state_path);
                        return;
                    }
                    self.last_regime_switch_unix = now_unix;
                    self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                    self.last_status_message = Some(format!(
                        "[自動レジーム切替 → 固定グリッド] レンジ安定を検知し MN から標準グリッドへ復帰 ({reason})"
                    ));
                    let _ = self.save_to_disk(&config.live_state_path);
                } else {
                    let _ = self.cancel_all_open_orders(markets).await;
                    let lo = mkt.mark_px * (1.0 - half_pct / 100.0);
                    let hi = mkt.mark_px * (1.0 + half_pct / 100.0);
                    self.strategy_mode = HlStrategyMode::Grid;
                    self.preset_id = preset_id.to_string();
                    self.grid_lower_usd = Some(lo);
                    self.grid_upper_usd = Some(hi);
                    self.grid_count = grid_count;
                    self.order_size = order_sz;
                    self.crash_shield_cancelled_buys = false;
                    self.squeeze_shield_cancelled_sells = false;
                    self.auto_entered_mn = false;
                    let _ = self
                        .populate_grid_orders(config, &mkt, lo, hi, grid_count, order_sz)
                        .await;
                    let _ = self.sync_account().await;
                    self.last_regime_switch_unix = now_unix;
                    self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                    self.last_status_message = Some(format!(
                        "[自動レジーム切替 → 固定グリッド] レンジ安定を検知し標準グリッドへ復帰 ({reason})"
                    ));
                    let _ = self.save_to_disk(&config.live_state_path);
                }
            }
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
        self.sync_account().await?;

        if self.last_account.account_value_usd < 10.0 {
            return Err(anyhow!(
                "Hyperliquid 口座残高不足です（現在 ${:.2} < 最小 $10.00）。Arbitrum 等から USDC を入金してください。",
                self.last_account.account_value_usd
            ));
        }

        let equity = self.last_account.account_value_usd;
        let eff_stop_loss = self.effective_stop_loss_pct(config);
        if self.initial_equity_usd.is_none()
            || (self.peak_equity_usd > 0.0
                && equity < self.peak_equity_usd * (1.0 - eff_stop_loss / 100.0))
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

        if self.strategy_mode == HlStrategyMode::AutoPredict {
            let effective_budget = self.budget_usd.min(equity * 0.90);
            if effective_budget < 12.0 {
                return Err(anyhow!(
                    "運用予算が不足しています（実質証拠金 ${effective_budget:.1} < $12）"
                ));
            }
            for &coin in MONITORED_HL_COINS {
                self.ensure_coin_candles(coin, 200, 360).await?;
            }
            let _ = self.cancel_all_open_orders(markets).await;
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.tracked_orders.clear();
            self.trend_peak_px = 0.0;
            self.auto_predict_sub_mode = "cash".to_string();
            self.auto_predict_active_coin.clear();
            self.auto_predict_last_switch_unix = 0;
            self.mode = HlExecutionMode::Live;
            self.tick_live_auto_predict(config, markets).await?;
            let _ = self.save_to_disk(&config.live_state_path);
            return Ok(());
        }

        if self.strategy_mode == HlStrategyMode::MarketNeutral {
            self.refresh_mn_candles_if_needed(true).await;
            let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
            let effective_budget = self.budget_usd.min(equity * 0.90);
            let target_gross = effective_budget * (safe_lev as f64);
            let (_, buffer_k, _) = mn_preset_spec(&self.preset_id);
            let (fr_map, cur_pos) = self.build_mn_inputs(markets);
            // Validate feasibility BEFORE switching to LIVE
            let _ = compute_mn_plan(&self.mn_candles, &fr_map, &cur_pos, target_gross, buffer_k)?;

            let _ = self.cancel_all_open_orders(markets).await;
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.mn_last_rebal_unix = 0;
            self.mn_basket_base_equity_usd = 0.0;
            self.mn_basket_peak_pnl_pct = 0.0;
            self.mn_locked_until_rebal_unix = 0;
            self.mode = HlExecutionMode::Live;
            self.last_status_message = Some(
                "[LIVE マーケットニュートラル開始] Post-Only Maker 追従リバランスを実行中..."
                    .to_string(),
            );
            let _ = self.save_to_disk(&config.live_state_path);
            return Ok(());
        }

        let mkt = markets
            .get(&self.symbol)
            .ok_or_else(|| anyhow!("{} の Hyperliquid マーケットデータを取得待ちです", self.symbol))?
            .clone();
        let max_strategy_lev = match self.strategy_mode {
            HlStrategyMode::Funding => 2,
            HlStrategyMode::MacroTrend
            | HlStrategyMode::WickCatcher
            | HlStrategyMode::DipBuyer
            | HlStrategyMode::BbReversion
            | HlStrategyMode::PairTrade => MAX_HL_MACRO_TREND_LEVERAGE,
            _ => MAX_HL_LEVERAGE,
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
            HlStrategyMode::DynamicMm => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                let (order_sz, _) = validate_hl_mm_order_size(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                )?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.order_size = order_sz;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.mode = HlExecutionMode::Live;
                self.tick_live_dynamic_mm(config, markets).await?;
            }
            HlStrategyMode::MarketNeutral | HlStrategyMode::AutoPredict => {}
            HlStrategyMode::MacroTrend => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "長期マクロ順張りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 338, 360).await?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.trend_peak_px = 0.0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_macro_trend(config, markets).await?;
            }
            HlStrategyMode::WickCatcher => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "暴落ヒゲ刈りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 3, 48).await?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_wick_catcher(config, markets).await?;
            }
            HlStrategyMode::DipBuyer => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "上昇押し目買いは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 65, 96).await?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.trend_peak_px = 0.0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_dip_buyer(config, markets).await?;
            }
            HlStrategyMode::BbReversion => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "ボリンジャー逆張りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 26, 48).await?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_bb_reversion(config, markets).await?;
            }
            HlStrategyMode::PairTrade => {
                let alt_coin = resolve_pair_alt_coin(&self.symbol).to_string();
                let alt_mkt = markets
                    .get(&alt_coin)
                    .ok_or_else(|| anyhow!("{alt_coin} のマーケットデータ取得待ちです"))?
                    .clone();
                let btc_mkt = markets
                    .get("BTC")
                    .ok_or_else(|| anyhow!("BTC のマーケットデータ取得待ちです"))?
                    .clone();
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 22.0 {
                    return Err(anyhow!(
                        "ペアトレード ({alt_coin}/BTC 両建て) は合計建玉 $22 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&alt_coin, 74, 96).await?;
                self.ensure_coin_candles("BTC", 74, 96).await?;
                let alt_lev = safe_lev.min(alt_mkt.max_leverage.max(1));
                let btc_lev = safe_lev.min(btc_mkt.max_leverage.max(1));
                self.client
                    .update_leverage(&signer, alt_mkt.asset_index, true, alt_lev)
                    .await
                    .context("Failed setting PairTrade alt leverage")?;
                self.client
                    .update_leverage(&signer, btc_mkt.asset_index, true, btc_lev)
                    .await
                    .context("Failed setting PairTrade BTC leverage")?;
                let _ = self.cancel_all_open_orders(markets).await;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_pair_trade(config, markets).await?;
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
        let pause_buys = self.crash_buy_pause_effective(cur_pos_szi);
        let pause_sells = self.squeeze_sell_pause_effective(cur_pos_szi);

        let mut buys = 0usize;
        let mut sells = 0usize;
        let mut last_err: Option<String> = None;

        for (lvl_idx, px) in levels {
            if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
                break;
            }
            let is_buy = px < mkt.mid_px * 0.999;
            let is_sell = px > mkt.mid_px * 1.001;
            if !is_buy && !is_sell {
                continue;
            }
            // Enforce strict max exposure cap & bidirectional Crash/Squeeze Shield
            if (is_buy && (at_max_long || pause_buys)) || (is_sell && (at_max_short || pause_sells)) {
                if is_buy && pause_buys {
                    self.crash_shield_cancelled_buys = true;
                }
                if is_sell && pause_sells {
                    self.squeeze_shield_cancelled_sells = true;
                }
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
        let pos_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);
        let pause_buys = self.crash_buy_pause_effective(pos_szi);
        let pause_sells = self.squeeze_sell_pause_effective(pos_szi);

        // Feature 1: Crash-Buy-Pause Shield — cancel resting BUY rungs while keeping SELL take-profits intact
        if pause_buys {
            let buy_rungs: Vec<(usize, HlTrackedOrder)> = self
                .tracked_orders
                .iter()
                .filter(|(_, o)| o.is_buy)
                .map(|(lvl, o)| (*lvl, o.clone()))
                .collect();
            if !buy_rungs.is_empty() {
                let mut cancelled_cnt = 0usize;
                for (lvl_idx, ord) in buy_rungs {
                    let mut res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                    if res.is_err() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                    }
                    if res.is_ok() || !open_oids.contains(&ord.oid) {
                        self.tracked_orders.remove(&lvl_idx);
                        cancelled_cnt += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
                if cancelled_cnt > 0 {
                    self.crash_shield_cancelled_buys = true;
                    changed = true;
                    let reason = self
                        .crash_shield_eval
                        .reason
                        .as_deref()
                        .unwrap_or("急落検知");
                    let sell_left = self.tracked_orders.values().filter(|o| !o.is_buy).count();
                    self.last_status_message = Some(format!(
                        "[急落買停止ガード発動] {} 買指値 {}本を一時取消（売利確 {}本は維持）| 理由: {reason}",
                        mkt.coin, cancelled_cnt, sell_left
                    ));
                }
            }
        } else if self.crash_shield_cancelled_buys && mkt.mid_px >= lo && mkt.mid_px <= hi {
            // Crash shield cleared — restore missing BUY rungs cleanly below current mid
            let safe_lev = self
                .leverage
                .clamp(1, MAX_HL_LEVERAGE)
                .min(mkt.max_leverage.max(1));
            let max_notional = self
                .budget_usd
                .min(self.last_account.account_value_usd * 0.90)
                * (safe_lev as f64);
            let at_max_long = pos_szi > 0.0 && (pos_szi * mkt.mid_px) >= max_notional * 0.85;
            let mut restored = 0usize;
            if !at_max_long && self.order_size > 0.0 {
                let levels = build_hl_grid_levels(lo, hi, self.grid_count, mkt.mid_px);
                let sz_str = format_hl_size(self.order_size, mkt.sz_decimals);
                for (lvl_idx, px) in levels {
                    if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
                        break;
                    }
                    if px >= mkt.mid_px * 0.9985 || self.tracked_orders.contains_key(&lvl_idx) {
                        continue;
                    }
                    let wire = HlOrderWire {
                        asset: mkt.asset_index,
                        is_buy: true,
                        price: format_hl_price(px, mkt.sz_decimals),
                        size: sz_str.clone(),
                        reduce_only: false,
                        tif: "Alo",
                    };
                    if let Ok(HlOrderResult::Resting { oid }) =
                        self.client.place_order(&signer, &wire).await
                    {
                        self.daily_orders_placed += 1;
                        self.tracked_orders.insert(
                            lvl_idx,
                            HlTrackedOrder {
                                oid,
                                level_idx: lvl_idx,
                                is_buy: true,
                                price_usd: px,
                                size: self.order_size,
                            },
                        );
                        restored += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
            }
            self.crash_shield_cancelled_buys = false;
            if restored > 0 {
                changed = true;
                self.last_status_message = Some(format!(
                    "[急落買停止解除] {} の下げ止まり確認 → 買指値 {}本を自動復旧しました",
                    mkt.coin, restored
                ));
            }
        }

        // Feature 1b: Upward Squeeze-Sell-Pause Shield — cancel resting SELL rungs when flat/short on V-rebounds
        if pause_sells {
            let sell_rungs: Vec<(usize, HlTrackedOrder)> = self
                .tracked_orders
                .iter()
                .filter(|(_, o)| !o.is_buy)
                .map(|(lvl, o)| (*lvl, o.clone()))
                .collect();
            if !sell_rungs.is_empty() {
                let mut cancelled_cnt = 0usize;
                for (lvl_idx, ord) in sell_rungs {
                    let mut res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                    if res.is_err() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        res = self.client.cancel_order(&signer, mkt.asset_index, ord.oid).await;
                    }
                    if res.is_ok() || !open_oids.contains(&ord.oid) {
                        self.tracked_orders.remove(&lvl_idx);
                        cancelled_cnt += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
                if cancelled_cnt > 0 {
                    self.squeeze_shield_cancelled_sells = true;
                    changed = true;
                    let reason = self
                        .crash_shield_eval
                        .squeeze_reason
                        .as_deref()
                        .unwrap_or("急反発検知");
                    let buy_left = self.tracked_orders.values().filter(|o| o.is_buy).count();
                    self.last_status_message = Some(format!(
                        "[急騰売停止ガード発動] {} 売指値 {}本を一時取消（買指値 {}本は維持）| 理由: {reason}",
                        mkt.coin, cancelled_cnt, buy_left
                    ));
                }
            }
        } else if self.squeeze_shield_cancelled_sells && mkt.mid_px >= lo && mkt.mid_px <= hi {
            let safe_lev = self
                .leverage
                .clamp(1, MAX_HL_LEVERAGE)
                .min(mkt.max_leverage.max(1));
            let max_notional = self
                .budget_usd
                .min(self.last_account.account_value_usd * 0.90)
                * (safe_lev as f64);
            let at_max_short = pos_szi < 0.0 && (pos_szi.abs() * mkt.mid_px) >= max_notional * 0.85;
            let mut restored = 0usize;
            if !at_max_short && self.order_size > 0.0 {
                let levels = build_hl_grid_levels(lo, hi, self.grid_count, mkt.mid_px);
                let sz_str = format_hl_size(self.order_size, mkt.sz_decimals);
                for (lvl_idx, px) in levels {
                    if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
                        break;
                    }
                    if px <= mkt.mid_px * 1.0015 || self.tracked_orders.contains_key(&lvl_idx) {
                        continue;
                    }
                    let wire = HlOrderWire {
                        asset: mkt.asset_index,
                        is_buy: false,
                        price: format_hl_price(px, mkt.sz_decimals),
                        size: sz_str.clone(),
                        reduce_only: false,
                        tif: "Alo",
                    };
                    if let Ok(HlOrderResult::Resting { oid }) =
                        self.client.place_order(&signer, &wire).await
                    {
                        self.daily_orders_placed += 1;
                        self.tracked_orders.insert(
                            lvl_idx,
                            HlTrackedOrder {
                                oid,
                                level_idx: lvl_idx,
                                is_buy: false,
                                price_usd: px,
                                size: self.order_size,
                            },
                        );
                        restored += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
            }
            self.squeeze_shield_cancelled_sells = false;
            if restored > 0 {
                changed = true;
                self.last_status_message = Some(format!(
                    "[急騰売停止解除] {} の急反発一服確認 → 売指値 {}本を自動復旧しました",
                    mkt.coin, restored
                ));
            }
        }

        for (lvl_idx, old_ord) in missing {
            self.tracked_orders.remove(&lvl_idx);
            changed = true;
            self.live_fills_count += 1;

            if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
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
            if counter_is_buy && pause_buys {
                self.crash_shield_cancelled_buys = true;
                continue;
            }
            if !counter_is_buy && pause_sells {
                self.squeeze_shield_cancelled_sells = true;
                continue;
            }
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

        // Auto-recenter grid if price broke > 1.5% past the outer edge and daily order budget allows.
        // Suppress downward recentering during crash buy-pause & upward recentering during squeeze sell-pause.
        let broke_down = mkt.mid_px < lo * 0.985;
        let broke_up = mkt.mid_px > hi * 1.015;
        if ((broke_down && !pause_buys) || (broke_up && !pause_sells))
            && self.daily_orders_placed.saturating_add(self.grid_count as u32) <= self.effective_max_daily_orders(config)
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

    async fn tick_live_dynamic_mm(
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
        let spec = mm_preset_spec(&self.preset_id);
        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let equity = self.last_account.account_value_usd;
        let effective_budget = self.budget_usd.min(equity * 0.90);
        let (order_sz, max_notional) = validate_hl_mm_order_size(
            &mkt.coin,
            effective_budget,
            safe_lev,
            mkt.mark_px,
            mkt.sz_decimals,
        )?;
        self.order_size = order_sz;

        let pos_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);

        let open_oids: HashSet<u64> = self.last_open_orders.iter().map(|o| o.oid).collect();
        let mut changed = false;

        if let Some(old_bid) = self.mm_bid_order.clone() {
            if !open_oids.contains(&old_bid.oid) {
                self.live_fills_count += 1;
                if pos_szi <= 0.0 && self.mm_half_spread_pct > 0.0 {
                    self.live_realized_pnl_usd +=
                        old_bid.size * old_bid.price_usd * (self.mm_half_spread_pct / 100.0);
                }
                self.mm_bid_order = None;
                changed = true;
            }
        }
        if let Some(old_ask) = self.mm_ask_order.clone() {
            if !open_oids.contains(&old_ask.oid) {
                self.live_fills_count += 1;
                if pos_szi >= 0.0 && self.mm_half_spread_pct > 0.0 {
                    self.live_realized_pnl_usd +=
                        old_ask.size * old_ask.price_usd * (self.mm_half_spread_pct / 100.0);
                }
                self.mm_ask_order = None;
                changed = true;
            }
        }

        let (vol_1m, mom_10m) = self.short_vol_and_mom(&mkt.coin);
        let mut dec = compute_mm_quote(spec, mkt.mid_px, pos_szi, max_notional, vol_1m, mom_10m);
        // Apply Feature 1 Crash-Buy-Pause (short-aware) & Squeeze-Sell-Pause (long-aware) to Dynamic MM
        if self.crash_buy_pause_effective(pos_szi) {
            dec.bid_px = None;
            dec.paused_buy = true;
        }
        if self.squeeze_sell_pause_effective(pos_szi) {
            dec.ask_px = None;
            dec.paused_sell = true;
        }
        self.mm_preview_bid_usd = dec.bid_px;
        self.mm_preview_ask_usd = dec.ask_px;
        self.mm_inventory_ratio = dec.inventory_ratio;
        self.mm_half_spread_pct = dec.half_spread_pct;
        self.mm_vol_pct = dec.vol_1m_pct;

        let mm_daily_limit = self.effective_max_daily_orders(config);
        let sz_str = format_hl_size(order_sz, mkt.sz_decimals);

        // Update Bid side if drifted beyond deadband or missing
        let cur_bid_px = self.mm_bid_order.as_ref().map(|o| o.price_usd);
        if needs_requote(cur_bid_px, dec.bid_px, spec.requote_drift_bps) {
            if let Some(old) = self.mm_bid_order.take() {
                let mut res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                if res.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                }
                if res.is_err() {
                    warn!(coin = %mkt.coin, oid = old.oid, "MM bid cancel failed");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                changed = true;
            }
            if let Some(tgt_px) = dec.bid_px {
                let is_reducing = pos_szi < -1e-12;
                if self.daily_orders_placed < mm_daily_limit || is_reducing {
                    let mut safe_px = tgt_px.min(mkt.mid_px * 0.9994);
                    let mut placed = self
                        .client
                        .place_order(
                            &signer,
                            &HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: true,
                                price: format_hl_price(safe_px, mkt.sz_decimals),
                                size: sz_str.clone(),
                                reduce_only: false,
                                tif: "Alo",
                            },
                        )
                        .await;
                    if placed.is_err() {
                        safe_px = safe_px.min(mkt.mid_px * 0.9980);
                        placed = self
                            .client
                            .place_order(
                                &signer,
                                &HlOrderWire {
                                    asset: mkt.asset_index,
                                    is_buy: true,
                                    price: format_hl_price(safe_px, mkt.sz_decimals),
                                    size: sz_str.clone(),
                                    reduce_only: false,
                                    tif: "Alo",
                                },
                            )
                            .await;
                    }
                    if let Ok(HlOrderResult::Resting { oid }) = placed {
                        self.daily_orders_placed += 1;
                        self.mm_bid_order = Some(HlTrackedOrder {
                            oid,
                            level_idx: 0,
                            is_buy: true,
                            price_usd: safe_px,
                            size: order_sz,
                        });
                        changed = true;
                    }
                }
            }
        }

        // Update Ask side if drifted beyond deadband or missing
        let cur_ask_px = self.mm_ask_order.as_ref().map(|o| o.price_usd);
        if needs_requote(cur_ask_px, dec.ask_px, spec.requote_drift_bps) {
            if let Some(old) = self.mm_ask_order.take() {
                let mut res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                if res.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                }
                if res.is_err() {
                    warn!(coin = %mkt.coin, oid = old.oid, "MM ask cancel failed");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                changed = true;
            }
            if let Some(tgt_px) = dec.ask_px {
                let is_reducing = pos_szi > 1e-12;
                if self.daily_orders_placed < mm_daily_limit || is_reducing {
                    let mut safe_px = tgt_px.max(mkt.mid_px * 1.0006);
                    let mut placed = self
                        .client
                        .place_order(
                            &signer,
                            &HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: false,
                                price: format_hl_price(safe_px, mkt.sz_decimals),
                                size: sz_str.clone(),
                                reduce_only: false,
                                tif: "Alo",
                            },
                        )
                        .await;
                    if placed.is_err() {
                        safe_px = safe_px.max(mkt.mid_px * 1.0020);
                        placed = self
                            .client
                            .place_order(
                                &signer,
                                &HlOrderWire {
                                    asset: mkt.asset_index,
                                    is_buy: false,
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
                        self.mm_ask_order = Some(HlTrackedOrder {
                            oid,
                            level_idx: 1,
                            is_buy: false,
                            price_usd: safe_px,
                            size: order_sz,
                        });
                        changed = true;
                    }
                }
            }
        }

        let bid_disp = self
            .mm_bid_order
            .as_ref()
            .map(|o| format!("${:.4}", o.price_usd))
            .unwrap_or_else(|| if dec.paused_buy { "急落停止".to_string() } else { "休止".to_string() });
        let ask_disp = self
            .mm_ask_order
            .as_ref()
            .map(|o| format!("${:.4}", o.price_usd))
            .unwrap_or_else(|| if dec.paused_sell { "急騰停止".to_string() } else { "休止".to_string() });
        self.last_status_message = Some(format!(
            "[LIVE 動的 MM] {} {}x {} | Bid {bid_disp} / Ask {ask_disp} | 幅±{:.2}% | 在庫 {:+.0}% | ボラ {:.2}%",
            mkt.coin,
            safe_lev,
            spec.label,
            dec.half_spread_pct,
            dec.inventory_ratio * 100.0,
            dec.vol_1m_pct
        ));

        if changed {
            let _ = self.sync_account().await;
            let _ = self.save_to_disk(&config.live_state_path);
        }
        Ok(())
    }

    /// Executes a single Market Neutral leg via Post-Only Maker (`Alo`) top-of-book chase
    /// (up to 3 attempts × 4.5s) with authoritative position verification after every cancel
    /// to prevent double-fills, falling back to `Ioc` only for any meaningful unfilled remainder.
    async fn execute_mn_maker_chase_order(
        &mut self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        is_buy: bool,
        target_sz: f64,
        reduce_only: bool,
        max_daily_orders: u32,
    ) -> Result<MnExecResult> {
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("No account address configured"))?;
        let scale = 10_f64.powi(mkt.sz_decimals as i32);
        let step_sz = 1.0 / scale;
        let mut remaining_sz = (target_sz * scale).floor() / scale;
        if remaining_sz < step_sz {
            return Ok(MnExecResult {
                filled: false,
                used_maker: false,
                used_ioc: false,
            });
        }

        let start_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);

        let mut used_maker = false;
        let mut used_ioc = false;
        let mut filled_any = false;

        for attempt in 0..MN_MAKER_MAX_ATTEMPTS {
            if !reduce_only && self.daily_orders_placed >= max_daily_orders {
                break;
            }
            if remaining_sz < step_sz {
                break;
            }
            if !reduce_only && remaining_sz * mkt.mark_px < 10.10 {
                break;
            }
            let Ok((best_bid, best_ask)) = self.client.fetch_l2_best_bid_ask(&mkt.coin).await else {
                break;
            };
            let maker_px = if is_buy { best_bid } else { best_ask };
            let sz_str = format_hl_size(remaining_sz, mkt.sz_decimals);
            if sz_str == "0" {
                break;
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price: format_hl_price(maker_px, mkt.sz_decimals),
                size: sz_str,
                reduce_only,
                tif: "Alo",
            };
            match self.client.place_order(signer, &wire).await {
                Ok(HlOrderResult::Filled { .. }) => {
                    self.daily_orders_placed += 1;
                    used_maker = true;
                    filled_any = true;
                    remaining_sz = 0.0;
                    break;
                }
                Ok(HlOrderResult::Resting { oid }) => {
                    self.daily_orders_placed += 1;
                    tokio::time::sleep(Duration::from_millis(MN_MAKER_WAIT_MS)).await;
                    let still_open = match self.client.fetch_open_orders(user).await {
                        Ok(orders) => orders.iter().any(|o| o.oid == oid),
                        Err(_) => true,
                    };
                    if !still_open {
                        used_maker = true;
                        filled_any = true;
                        remaining_sz = 0.0;
                        break;
                    }
                    // Cancel unfilled remainder before next chase attempt or IOC fallback
                    if self.client.cancel_order(signer, mkt.asset_index, oid).await.is_err() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let _ = self.client.cancel_order(signer, mkt.asset_index, oid).await;
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    // Authoritative exchange position check prevents race-condition double fills
                    if self.sync_account().await.is_ok() {
                        let cur_szi = self
                            .last_account
                            .positions
                            .iter()
                            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
                            .map(|p| p.szi)
                            .unwrap_or(0.0);
                        let progress = if is_buy {
                            (cur_szi - start_szi).max(0.0)
                        } else {
                            (start_szi - cur_szi).max(0.0)
                        };
                        if progress >= step_sz * 0.5 {
                            used_maker = true;
                            filled_any = true;
                        }
                        remaining_sz = ((target_sz - progress).max(0.0) * scale).floor() / scale;
                        if reduce_only {
                            let max_close = (cur_szi.abs() * scale).floor() / scale;
                            remaining_sz = remaining_sz.min(max_close);
                        }
                        if remaining_sz < step_sz {
                            break;
                        }
                    }
                }
                Err(err) => {
                    if attempt + 1 == MN_MAKER_MAX_ATTEMPTS {
                        warn!(coin = %mkt.coin, attempt, error = %err, "MN Maker Alo attempt rejected; falling back to IOC");
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }

        // IOC fallback ONLY for actionable unfilled remainder so hedge is never left one-sided
        let need_ioc = remaining_sz >= step_sz
            && (reduce_only || remaining_sz * mkt.mark_px >= 10.05)
            && (reduce_only || self.daily_orders_placed < max_daily_orders);
        if need_ioc {
            let sz_str = format_hl_size(remaining_sz, mkt.sz_decimals);
            if sz_str != "0" {
                let ref_px = match self.client.fetch_l2_best_bid_ask(&mkt.coin).await {
                    Ok((bid, ask)) => {
                        if is_buy {
                            ask
                        } else {
                            bid
                        }
                    }
                    Err(_) => mkt.mark_px,
                };
                let slip = if reduce_only { 0.008 } else { 0.006 };
                let px = if is_buy {
                    ref_px * (1.0 + slip)
                } else {
                    ref_px * (1.0 - slip)
                };
                let wire = HlOrderWire {
                    asset: mkt.asset_index,
                    is_buy,
                    price: format_hl_price(px, mkt.sz_decimals),
                    size: sz_str,
                    reduce_only,
                    tif: "Ioc",
                };
                match self.client.place_order(signer, &wire).await {
                    Ok(_) => {
                        self.daily_orders_placed += 1;
                        used_ioc = true;
                        filled_any = true;
                    }
                    Err(err) => {
                        if !filled_any {
                            return Err(err);
                        }
                        warn!(coin = %mkt.coin, error = %err, "MN IOC remainder fallback failed after partial maker fill");
                    }
                }
            }
        }

        Ok(MnExecResult {
            filled: filled_any,
            used_maker,
            used_ioc,
        })
    }

    fn build_mn_inputs(
        &self,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> (HashMap<String, f64>, HashMap<String, f64>) {
        let fr_map = markets
            .iter()
            .map(|(k, m)| (k.clone(), m.funding_apr_pct))
            .collect();
        let cur_signed = self
            .last_account
            .positions
            .iter()
            .map(|p| (p.coin.clone(), p.szi))
            .collect();
        (fr_map, cur_signed)
    }

    fn evaluate_and_apply_mn_plan(
        &mut self,
        markets: &HashMap<String, HlAssetMarket>,
        base_target_gross: f64,
        safe_lev: u32,
        buffer_k: usize,
    ) -> Result<BrakedMnPlan> {
        let (fr_map, cur_signed) = self.build_mn_inputs(markets);
        let braked = compute_mn_plan_with_vol_brake(
            &self.mn_candles,
            &fr_map,
            &cur_signed,
            base_target_gross,
            buffer_k,
            MnVolBrakeOpts {
                enabled: self.mn_vol_brake_enabled,
                base_leverage: safe_lev as f64,
                threshold_ann_vol_pct: self.strategy_params.mn_vol_brake_threshold_pct,
            },
        )?;
        self.mn_basket_ann_vol_pct = braked.vol_brake.realized_ann_vol_pct;
        self.mn_vol_brake_active = braked.brake_active;
        self.mn_effective_leverage = braked.effective_leverage;
        self.mn_preview_summary = Some(braked.summary_with_brake.clone());
        Ok(braked)
    }

    async fn tick_live_market_neutral(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let (rebal_secs, buffer_k, preset_label) = mn_preset_spec(&self.preset_id);
        let due = self.mn_last_rebal_unix == 0
            || now_unix.saturating_sub(self.mn_last_rebal_unix) >= rebal_secs;

        if !due {
            // Keep 12-coin 1h candles fresh (<= 1x/hr) so live 7d basket vol & Vol-Brake telemetry stay up to date
            self.refresh_mn_candles_if_needed(false).await;
            if self.mn_candles.len() >= 8 {
                let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
                let base_eq = self
                    .budget_usd
                    .min(self.last_account.account_value_usd * 0.90)
                    .max(10.0);
                let target_gross = (base_eq * safe_lev as f64).max(48.0);
                let _ = self.evaluate_and_apply_mn_plan(markets, target_gross, safe_lev, buffer_k);
            }
            let rem = rebal_secs.saturating_sub(now_unix.saturating_sub(self.mn_last_rebal_unix));

            // If profit-lock or basket SL already triggered in this cycle, stay 100% cash until next scheduled rebalance
            if self.mn_locked_until_rebal_unix > now_unix && self.last_account.positions.is_empty() {
                self.last_status_message = Some(format!(
                    "[LIVE MN 勝ち逃げ/防御 現金待機中] {} | 建玉 0件 (現金100%待機) | 次回リバランス {}h{:02}m後",
                    preset_label,
                    rem / 3600,
                    (rem % 3600) / 60
                ));
                return Ok(());
            }

            let mn_positions: Vec<_> = self
                .last_account
                .positions
                .iter()
                .filter(|p| {
                    MN_UNIVERSE_COINS
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&p.coin))
                })
                .cloned()
                .collect();
            let pos_count = mn_positions.len();
            let upnl: f64 = mn_positions.iter().map(|p| p.unrealized_pnl_usd).sum();

            // Check intraday basket trailing profit-lock (+2.0% -> -0.7% pullback) & hard SL (-2.5%)
            if pos_count > 0 {
                let cycle_base_eq = if self.mn_basket_base_equity_usd > 1.0 {
                    self.mn_basket_base_equity_usd
                } else {
                    self.last_account.account_value_usd.max(1.0)
                };
                let basket_pnl_pct = (upnl / cycle_base_eq) * 100.0;
                if basket_pnl_pct > self.mn_basket_peak_pnl_pct {
                    self.mn_basket_peak_pnl_pct = basket_pnl_pct;
                }
                let (should_lock, lock_reason) = check_mn_basket_exit_with_params(
                    basket_pnl_pct,
                    self.mn_basket_peak_pnl_pct,
                    &self.strategy_params,
                );
                if should_lock {
                    if !self.last_open_orders.is_empty() {
                        let _ = self.cancel_all_open_orders(markets).await;
                    }
                    let max_daily = self.effective_max_daily_orders(config);
                    let mut closed_legs = 0usize;
                    for pos in mn_positions {
                        let Some(mkt) = markets.get(&pos.coin).cloned() else {
                            continue;
                        };
                        let is_buy = pos.szi < 0.0;
                        match self
                            .execute_mn_maker_chase_order(
                                &signer,
                                &mkt,
                                is_buy,
                                pos.szi.abs(),
                                true,
                                max_daily,
                            )
                            .await
                        {
                            Ok(res) if res.filled => {
                                self.live_fills_count += 1;
                                self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                                if res.used_maker {
                                    self.mn_maker_fills_count += 1;
                                }
                                if res.used_ioc {
                                    self.mn_ioc_fills_count += 1;
                                }
                                closed_legs += 1;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(coin = %pos.coin, error = %err, "MN basket lock close failed");
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    self.mn_locked_until_rebal_unix = self.mn_last_rebal_unix.saturating_add(rebal_secs);
                    self.mn_basket_peak_pnl_pct = 0.0;
                    let _ = self.sync_account().await;
                    if !self.last_open_orders.is_empty() {
                        let _ = self.cancel_all_open_orders(markets).await;
                        let _ = self.sync_account().await;
                    }
                    self.last_status_message = Some(format!(
                        "[LIVE MN {lock_reason}] 確定 {:+.2}$ ({:+.2}%) | 決済 {closed_legs}件 → 次回リバランス ({}h{:02}m後) まで現金待機",
                        upnl,
                        basket_pnl_pct,
                        rem / 3600,
                        (rem % 3600) / 60
                    ));
                    let _ = self.save_to_disk(&config.live_state_path);
                    return Ok(());
                }
            }

            let brake_tag = if self.mn_vol_brake_active {
                format!(
                    " | ボラ減速 {:.2}x (7d {:.0}%)",
                    self.mn_effective_leverage, self.mn_basket_ann_vol_pct
                )
            } else {
                String::new()
            };
            let lock_tag = if self.strategy_params.mn_profit_lock_enabled
                && self.mn_basket_peak_pnl_pct >= self.strategy_params.mn_trail_activate_pct
            {
                format!(
                    " | 🎯トレール稼働 (最高 {:+.2}% / 利確 {:+.2}%)",
                    self.mn_basket_peak_pnl_pct,
                    self.mn_basket_peak_pnl_pct - self.strategy_params.mn_trail_pullback_pct
                )
            } else {
                String::new()
            };
            self.last_status_message = Some(format!(
                "[LIVE マーケットニュートラル] {} | L:[{}] / S:[{}] | 建玉 {}件 (含み {:+.2}$){}{} | 次回リバランス {}h{}m後",
                preset_label,
                self.mn_target_longs.join(","),
                self.mn_target_shorts.join(","),
                pos_count,
                upnl,
                brake_tag,
                lock_tag,
                rem / 3600,
                (rem % 3600) / 60
            ));
            return Ok(());
        }

        // Refresh 12-coin 1h candles before rebalancing
        self.refresh_mn_candles_if_needed(true).await;

        let equity = self.last_account.account_value_usd;
        let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let effective_budget = self.budget_usd.min(equity * 0.90);
        let base_target_gross = effective_budget * (safe_lev as f64);

        let braked =
            self.evaluate_and_apply_mn_plan(markets, base_target_gross, safe_lev, buffer_k)?;
        let plan = braked.plan;
        let summary_with_brake = braked.summary_with_brake;

        let mut desired: HashMap<String, f64> = HashMap::new();
        for a in &plan.longs {
            desired.insert(a.coin.clone(), a.target_notional_usd);
        }
        for a in &plan.shorts {
            desired.insert(a.coin.clone(), -a.target_notional_usd);
        }

        // Clear any stray open orders first
        if !self.last_open_orders.is_empty() {
            let _ = self.cancel_all_open_orders(markets).await;
        }

        let max_daily = self.effective_max_daily_orders(config);
        let mut executed = 0usize;
        let mut maker_legs = 0usize;
        let mut ioc_legs = 0usize;

        // Step 1: Close positions dropped from basket or flipped in direction (Post-Only Maker chase + IOC fallback)
        let existing_positions = self.last_account.positions.clone();
        for pos in existing_positions {
            let target_signed = desired.get(&pos.coin).copied().unwrap_or(0.0);
            let should_close = target_signed == 0.0 || target_signed.signum() != pos.szi.signum();
            if !should_close {
                continue;
            }
            let Some(mkt) = markets.get(&pos.coin).cloned() else {
                continue;
            };
            let is_buy = pos.szi < 0.0;
            match self
                .execute_mn_maker_chase_order(&signer, &mkt, is_buy, pos.szi.abs(), true, max_daily)
                .await
            {
                Ok(res) if res.filled => {
                    self.live_fills_count += 1;
                    self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                    if res.used_maker {
                        self.mn_maker_fills_count += 1;
                        maker_legs += 1;
                    }
                    if res.used_ioc {
                        self.mn_ioc_fills_count += 1;
                        ioc_legs += 1;
                    }
                    executed += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin = %pos.coin, error = %err, "MN close position failed");
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let _ = self.sync_account().await;

        // Step 2: Interleave Long & Short allocations (L0, S0, L1, S1, ...) to prevent one-sided exposure
        let max_pairs = plan.longs.len().max(plan.shorts.len());
        let mut ordered_legs = Vec::with_capacity(plan.longs.len() + plan.shorts.len());
        for idx in 0..max_pairs {
            if let Some(a) = plan.longs.get(idx) {
                ordered_legs.push(a.clone());
            }
            if let Some(a) = plan.shorts.get(idx) {
                ordered_legs.push(a.clone());
            }
        }

        for leg in ordered_legs {
            if self.daily_orders_placed >= max_daily {
                break;
            }
            let Some(mkt) = markets.get(&leg.coin).cloned() else {
                continue;
            };
            let coin_lev = safe_lev.min(mkt.max_leverage.max(1));
            let _ = self
                .client
                .update_leverage(&signer, mkt.asset_index, true, coin_lev)
                .await;
            tokio::time::sleep(Duration::from_millis(100)).await;

            let target_signed = if leg.is_long {
                leg.target_notional_usd
            } else {
                -leg.target_notional_usd
            };
            let cur_ntl = self
                .last_account
                .positions
                .iter()
                .find(|p| p.coin.eq_ignore_ascii_case(&leg.coin))
                .map(|p| p.szi * mkt.mark_px)
                .unwrap_or(0.0);
            let delta_usd = target_signed - cur_ntl;

            // Skip tiny adjustments below Hyperliquid $10.50 minimum or < 10% deadband of target leg
            if delta_usd.abs() < 10.50
                || (cur_ntl.abs() > 1.0 && delta_usd.abs() < target_signed.abs() * MN_REBAL_DEADBAND_PCT)
            {
                continue;
            }

            let scale = 10_f64.powi(mkt.sz_decimals as i32);
            let step_sz = 1.0 / scale;
            let mut sz = ((delta_usd.abs() / mkt.mark_px) * scale).floor() / scale;
            if sz * mkt.mark_px < 10.10 {
                sz += step_sz;
            }
            if sz * mkt.mark_px < 10.05 {
                continue;
            }

            let is_buy = delta_usd > 0.0;
            match self
                .execute_mn_maker_chase_order(&signer, &mkt, is_buy, sz, false, max_daily)
                .await
            {
                Ok(res) if res.filled => {
                    self.live_fills_count += 1;
                    if res.used_maker {
                        self.mn_maker_fills_count += 1;
                        maker_legs += 1;
                    }
                    if res.used_ioc {
                        self.mn_ioc_fills_count += 1;
                        ioc_legs += 1;
                    }
                    executed += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin = %leg.coin, error = %err, "MN leg order failed");
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        self.mn_last_rebal_unix = now_unix;
        self.mn_target_longs = plan.longs.iter().map(|a| a.coin.clone()).collect();
        self.mn_target_shorts = plan.shorts.iter().map(|a| a.coin.clone()).collect();
        let _ = self.sync_account().await;
        // Defensive cleanup: never leave any stray open limit order after rebalance finishes
        if !self.last_open_orders.is_empty() {
            let _ = self.cancel_all_open_orders(markets).await;
            let _ = self.sync_account().await;
        }
        self.mn_basket_base_equity_usd = self.last_account.account_value_usd.max(1.0);
        self.mn_basket_peak_pnl_pct = 0.0;
        self.mn_locked_until_rebal_unix = 0;
        self.last_status_message = Some(format!(
            "[LIVE マーケットニュートラル リバランス完了] {} ({}L/{}S, 実効{:.2}x, 執行{}件: Maker {}/IOC {}) | {}",
            preset_label,
            plan.top_k,
            plan.top_k,
            self.mn_effective_leverage,
            executed,
            maker_legs,
            ioc_legs,
            summary_with_brake
        ));
        let _ = self.save_to_disk(&config.live_state_path);
        Ok(())
    }

    fn record_price_samples(&mut self, now_unix: u64, markets: &HashMap<String, HlAssetMarket>) {
        for &coin in MONITORED_HL_COINS {
            let Some(mkt) = markets.get(coin) else {
                continue;
            };
            if !mkt.mid_px.is_finite() || mkt.mid_px <= 0.0 {
                continue;
            }
            let ring = self
                .price_history
                .entry(coin.to_string())
                .or_insert_with(|| VecDeque::with_capacity(910));
            // Keep high-resolution 5s spacing on WS frames so 900 samples span ~75 full minutes
            if let Some(&(last_ts, _)) = ring.back() {
                if now_unix.saturating_sub(last_ts) < 5 {
                    continue;
                }
            }
            ring.push_back((now_unix, mkt.mid_px));
            while ring.len() > 900 {
                ring.pop_front();
            }
        }
    }

    fn tick_simulator(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> bool {
        let mut vol_mom_by_coin = HashMap::new();
        for &coin in MONITORED_HL_COINS {
            vol_mom_by_coin.insert(coin.to_string(), self.short_vol_and_mom(coin));
        }
        self.simulator.on_tick(
            now_unix,
            markets,
            &vol_mom_by_coin,
            &self.price_history,
            &self.crash_shield_config,
            &self.mn_candles,
        )
    }

    /// Keeps 1h candles for the active symbol (including HYPE), BTC, and any custom simulator coins
    /// fresh within 5 minutes so Crash Shield, Regime, and Trend lanes always have up-to-date bars.
    async fn refresh_active_candles_if_needed(&mut self) {
        let mut targets: Vec<String> = vec![self.symbol.clone()];
        if self.strategy_mode == HlStrategyMode::PairTrade {
            let alt = resolve_pair_alt_coin(&self.symbol).to_string();
            if !targets.iter().any(|c| c == &alt) {
                targets.push(alt);
            }
        }
        if !targets.iter().any(|c| c == "BTC") {
            targets.push("BTC".to_string());
        }
        for &coin in MONITORED_HL_COINS {
            if !targets.iter().any(|c| c == coin) {
                targets.push(coin.to_string());
            }
        }
        for coin in self.simulator.required_candle_coins() {
            if !targets.iter().any(|c| c == &coin) {
                targets.push(coin);
            }
        }
        let min_bars_for = |coin: &str| -> usize {
            let mut min_b = self.simulator.required_candle_min_bars(coin);
            if MONITORED_HL_COINS.contains(&coin) {
                min_b = min_b.max(220);
            }
            if MN_UNIVERSE_COINS.contains(&coin) {
                min_b = min_b.max(338);
            }
            if coin.eq_ignore_ascii_case(&self.symbol) {
                match self.strategy_mode {
                    HlStrategyMode::MacroTrend => min_b = min_b.max(338),
                    HlStrategyMode::DipBuyer | HlStrategyMode::PairTrade => min_b = min_b.max(74),
                    _ => {}
                }
            }
            if self.strategy_mode == HlStrategyMode::PairTrade
                && (coin == "BTC" || coin.eq_ignore_ascii_case(resolve_pair_alt_coin(&self.symbol)))
            {
                min_b = min_b.max(74);
            }
            min_b
        };
        let missing_any = targets.iter().any(|c| {
            let need = min_bars_for(c);
            match self.mn_candles.get(c) {
                None => true,
                Some(bars) => bars.len() < need,
            }
        });
        if !missing_any && self.last_active_candles_at.elapsed() < Duration::from_secs(300) {
            return;
        }
        let mut ok_any = false;
        for coin in targets {
            let need = min_bars_for(&coin);
            let fetch_bars = if need >= 200 {
                360
            } else if need >= 65 {
                96
            } else {
                48
            };
            if let Ok(bars) = self.client.fetch_candles_1h(&coin, fetch_bars).await {
                if bars.len() >= 26 {
                    self.mn_candles.insert(coin, bars);
                    ok_any = true;
                }
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        if ok_any {
            self.last_active_candles_at = Instant::now();
        }
    }

    async fn ensure_coin_candles(
        &mut self,
        coin: &str,
        min_bars: usize,
        fetch_bars: u64,
    ) -> Result<()> {
        if self.mn_candles.get(coin).is_some_and(|v| v.len() >= min_bars) {
            return Ok(());
        }
        let bars = self
            .client
            .fetch_candles_1h(coin, fetch_bars)
            .await
            .with_context(|| format!("{coin} の 1時間足 ({fetch_bars}本) 取得に失敗しました"))?;
        if bars.len() < min_bars {
            return Err(anyhow!(
                "{coin} の 1時間足履歴が不足しています ({}/{}本)",
                bars.len(),
                min_bars
            ));
        }
        self.mn_candles.insert(coin.to_string(), bars);
        Ok(())
    }

    fn short_vol_and_mom(&self, coin: &str) -> (f64, f64) {
        let Some(ring) = self.price_history.get(coin) else {
            return (0.002, 0.0);
        };
        let slice: Vec<(u64, f64)> = ring.iter().copied().collect();
        compute_short_vol_and_mom(&slice)
    }

    async fn refresh_mn_candles_if_needed(&mut self, force: bool) {
        if !force
            && self.mn_candles.len() >= 10
            && self.last_mn_candles_at.elapsed() < Duration::from_secs(3600)
        {
            return;
        }
        let mut updated = 0usize;
        for &coin in MN_UNIVERSE_COINS {
            match self.client.fetch_candles_1h(coin, 360).await {
                Ok(bars) if bars.len() >= 176 => {
                    self.mn_candles.insert(coin.to_string(), bars);
                    updated += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin, error = %err, "Failed fetching MN 1h candles");
                }
            }
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        if updated >= 8 {
            self.last_mn_candles_at = Instant::now();
        }
    }

    fn refresh_dry_run_preview(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        match self.strategy_mode {
            HlStrategyMode::DynamicMm => {
                let Some(mkt) = markets.get(&self.symbol) else {
                    return;
                };
                let spec = mm_preset_spec(&self.preset_id);
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let base_eq = if self.last_account.account_value_usd > 0.0 {
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                } else {
                    self.budget_usd
                };
                let max_ntl = (base_eq * safe_lev as f64).max(21.0);
                let pos_szi = self
                    .last_account
                    .positions
                    .iter()
                    .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
                    .map(|p| p.szi)
                    .unwrap_or(0.0);
                let (vol_1m, mom_10m) = self.short_vol_and_mom(&mkt.coin);
                let dec = compute_mm_quote(spec, mkt.mid_px, pos_szi, max_ntl, vol_1m, mom_10m);
                self.mm_preview_bid_usd = dec.bid_px;
                self.mm_preview_ask_usd = dec.ask_px;
                self.mm_inventory_ratio = dec.inventory_ratio;
                self.mm_half_spread_pct = dec.half_spread_pct;
                self.mm_vol_pct = dec.vol_1m_pct;
            }
            HlStrategyMode::AutoPredict => {
                let ev = &self.last_auto_predict_eval;
                if self.mode != HlExecutionMode::Live {
                    self.last_status_message = Some(format!(
                        "[7銘柄・相場予測] {} | {}",
                        ev.phase_label, ev.reason
                    ));
                }
            }
            HlStrategyMode::MarketNeutral => {
                if self.mn_candles.len() < 8 {
                    return;
                }
                let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
                let base_eq = if self.last_account.account_value_usd > 0.0 {
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                } else {
                    self.budget_usd
                };
                let target_gross = (base_eq * safe_lev as f64).max(48.0);
                let (_, buffer_k, _) = mn_preset_spec(&self.preset_id);
                if let Ok(braked) =
                    self.evaluate_and_apply_mn_plan(markets, target_gross, safe_lev, buffer_k)
                {
                    self.mn_target_longs =
                        braked.plan.longs.iter().map(|a| a.coin.clone()).collect();
                    self.mn_target_shorts =
                        braked.plan.shorts.iter().map(|a| a.coin.clone()).collect();
                }
            }
            _ => {}
        }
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
                let entry_apr = self.strategy_params.funding_entry_apr_pct;
                if mkt.funding_apr_pct >= entry_apr {
                    let safe_lev = self.leverage.clamp(1, 2);
                    let notional = (self.budget_usd * safe_lev as f64)
                        .min(self.last_account.account_value_usd * safe_lev as f64 * 0.90);
                    if notional >= 10.5 && self.daily_orders_placed < self.effective_max_daily_orders(config) {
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
                                mkt.coin, mkt.funding_apr_pct, entry_apr, safe_lev, notional
                            ));
                            let _ = self.sync_account().await;
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[FR待機中] {} 現在 FR年率 {:+.1}% < 参入基準 +{:.0}%（高金利発生を待機中）",
                        mkt.coin, mkt.funding_apr_pct, entry_apr
                    ));
                }
            }
            Some(pos) => {
                let exit_apr = self.strategy_params.funding_exit_apr_pct;
                if pos.szi < 0.0 && mkt.funding_apr_pct < exit_apr {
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
                            "[FR低下→自動決済] {} FR年率 {:+.1}% < {:.1}% となったためショートを安全決済しました",
                            mkt.coin, mkt.funding_apr_pct, exit_apr
                        ));
                        let _ = self.sync_account().await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[FR金利獲得中] {} ショート {:.4} | 現在FR年率 {:+.1}% (決済<{:.1}%) | 含み損益 {:+.2}$",
                        mkt.coin, pos.szi.abs(), mkt.funding_apr_pct, exit_apr, pos.unrealized_pnl_usd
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
                let cd_secs = self.strategy_params.trend_cooldown_hours.saturating_mul(3600);
                let cooldown_left = cd_secs.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cooldown_left > 0 {
                    self.last_status_message = Some(format!(
                        "[トレンド冷却中 {}分] {} ${:.4} | 上抜 ${:.4} / 下抜 ${:.4}",
                        cooldown_left.div_ceil(60),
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
                    if notional >= 10.5 && self.daily_orders_placed < self.effective_max_daily_orders(config) {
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
                                "[トレンド{}突入] {} {}x @ ${:.4} (${:.1}) | トレーリング {:.1}% / 損切 {:.1}%",
                                if is_long { "ロング" } else { "ショート" },
                                mkt.coin,
                                safe_lev,
                                mkt.mark_px,
                                notional,
                                self.strategy_params.trend_trail_pct,
                                self.strategy_params.trend_sl_pct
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
                if (is_long && mkt.mark_px > self.trend_peak_px)
                    || (!is_long && mkt.mark_px < self.trend_peak_px)
                {
                    self.trend_peak_px = mkt.mark_px;
                    let _ = self.save_to_disk(&config.live_state_path);
                }

                let (should_exit, reason, trail_stop_px, hard_stop_px) = check_trend_exit_with_pcts(
                    is_long,
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    self.strategy_params.trend_trail_pct,
                    self.strategy_params.trend_sl_pct,
                );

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

    async fn tick_live_auto_predict(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let eval = evaluate_auto_predict(markets, &self.mn_candles, &self.strategy_params);
        self.last_auto_predict_eval = eval.clone();

        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd
                .min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };

        if self.auto_predict_sub_mode == "trend" {
            let active_coin = self.auto_predict_active_coin.clone();
            let existing = if active_coin.is_empty() {
                None
            } else {
                self.last_account
                    .positions
                    .iter()
                    .find(|p| p.coin.eq_ignore_ascii_case(&active_coin) && p.szi.abs() > 1e-8)
                    .cloned()
            };
            if let Some(pos) = existing {
                if let Some(mkt) = markets.get(&pos.coin).cloned() {
                    let is_long = pos.szi > 0.0;
                    if self.trend_peak_px <= 0.0 {
                        self.trend_peak_px = if is_long {
                            pos.entry_px.max(mkt.mark_px)
                        } else {
                            pos.entry_px.min(mkt.mark_px)
                        };
                    }
                    if (is_long && mkt.mark_px > self.trend_peak_px)
                        || (!is_long && mkt.mark_px < self.trend_peak_px)
                    {
                        self.trend_peak_px = mkt.mark_px;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                    let sl_pct = if self.auto_predict_sl_pct > 0.0 {
                        self.auto_predict_sl_pct
                    } else {
                        2.5
                    };
                    let trail_pct = if self.auto_predict_trail_pct > 0.0 {
                        self.auto_predict_trail_pct
                    } else {
                        3.2
                    };
                    let (should_exit, reason, trail_stop_px, hard_stop_px) =
                        check_trend_exit_with_pcts(
                            is_long,
                            pos.entry_px,
                            self.trend_peak_px,
                            mkt.mark_px,
                            trail_pct,
                            sl_pct,
                        );
                    if should_exit {
                        let closed = self.close_single_position_ioc(&signer, &mkt, &pos).await?;
                        if closed {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.live_realized_pnl_usd +=
                                pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                        }
                        self.trend_peak_px = 0.0;
                        self.auto_predict_sub_mode = "cash".to_string();
                        self.auto_predict_active_coin.clear();
                        self.auto_predict_last_switch_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[予測・トレンド決済: {reason}] {} {} @ ${:.4} (確定目安 {:+.2}$) → 現金待機へ",
                            mkt.coin,
                            if is_long { "LONG" } else { "SHORT" },
                            mkt.mark_px,
                            pos.unrealized_pnl_usd
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    } else {
                        self.last_status_message = Some(format!(
                            "[予測・トレンド{}保有中] {} {:.4} | 現在 ${:.4} (含み {:+.2}$) | 利確 ${:.4} / 損切 ${:.4}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            pos.szi.abs(),
                            mkt.mark_px,
                            pos.unrealized_pnl_usd,
                            trail_stop_px,
                            hard_stop_px
                        ));
                    }
                    return Ok(());
                }
            } else {
                self.trend_peak_px = 0.0;
                self.auto_predict_sub_mode = "cash".to_string();
                self.auto_predict_active_coin.clear();
                self.auto_predict_last_switch_unix = now_unix;
                let _ = self.save_to_disk(&config.live_state_path);
            }
        }

        let cd_secs = (self.strategy_params.auto_predict_cooldown_hours as u64).saturating_mul(3600);
        let can_switch = self.auto_predict_last_switch_unix == 0
            || now_unix.saturating_sub(self.auto_predict_last_switch_unix) >= cd_secs;

        if let (Some(cand), true) = (eval.best_trend.as_ref(), can_switch) {
            if let Some(mkt) = markets.get(&cand.coin).cloned() {
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let eff_lev = auto_predict_effective_leverage(
                    self.strategy_params.auto_predict_risk_pct,
                    cand.sl_pct,
                    safe_lev,
                );
                let target_notional = base_eq * eff_lev * 0.92;
                if target_notional >= 10.5
                    && self.daily_orders_placed < self.effective_max_daily_orders(config)
                {
                    if self.auto_predict_sub_mode == "grid" {
                        let _ = self.close_all_orders_and_positions(markets).await;
                        let _ = self.sync_account().await;
                    }
                    let sz_str = format_hl_size(target_notional / mkt.mark_px, mkt.sz_decimals);
                    if sz_str != "0" {
                        self.client
                            .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                            .await
                            .context("Failed setting AutoPredict trend leverage")?;
                        let exec_px = if cand.is_long {
                            mkt.mark_px * 1.006
                        } else {
                            mkt.mark_px * 0.994
                        };
                        let wire = HlOrderWire {
                            asset: mkt.asset_index,
                            is_buy: cand.is_long,
                            price: format_hl_price(exec_px, mkt.sz_decimals),
                            size: sz_str,
                            reduce_only: false,
                            tif: "Ioc",
                        };
                        self.client.place_order(&signer, &wire).await?;
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.auto_predict_sub_mode = "trend".to_string();
                        self.auto_predict_active_coin = cand.coin.clone();
                        self.symbol = cand.coin.clone();
                        self.trend_peak_px = mkt.mark_px;
                        self.auto_predict_sl_pct = cand.sl_pct;
                        self.auto_predict_trail_pct = cand.trail_pct;
                        self.grid_lower_usd = None;
                        self.grid_upper_usd = None;
                        self.tracked_orders.clear();
                        self.auto_predict_last_switch_unix = now_unix;
                        self.auto_predict_switches = self.auto_predict_switches.saturating_add(1);
                        self.last_status_message = Some(format!(
                            "[予測・トレンド{}突入] {} 実効{:.2}x (${:.1}) | ATR損切 -{:.1}%・トレール -{:.1}%",
                            if cand.is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            eff_lev,
                            target_notional,
                            cand.sl_pct,
                            cand.trail_pct
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                        return Ok(());
                    }
                }
            }
        } else if eval.phase == "CALM_GRID" && self.strategy_params.auto_predict_allow_calm_grid {
            if let Some(bg) = eval.best_grid.as_ref() {
                if self.auto_predict_sub_mode != "grid" && can_switch {
                    if let Some(mkt) = markets.get(&bg.coin).cloned() {
                        let grid_lev = self
                            .leverage
                            .clamp(1, 2)
                            .min(mkt.max_leverage.max(1));
                        let half_pct = 4.5;
                        let mut chosen: Option<(usize, f64)> = None;
                        for rungs in [8usize, 6, 4] {
                            if let Ok(sz) = validate_hl_grid_feasibility(
                                &mkt.coin,
                                base_eq,
                                grid_lev,
                                rungs,
                                half_pct,
                                mkt.mid_px,
                                mkt.sz_decimals,
                            ) {
                                chosen = Some((rungs, sz));
                                break;
                            }
                        }
                        if let Some((rungs, order_sz)) = chosen {
                            let _ = self.cancel_all_open_orders(markets).await;
                            self.client
                                .update_leverage(&signer, mkt.asset_index, true, grid_lev)
                                .await
                                .context("Failed setting AutoPredict grid leverage")?;
                            self.symbol = mkt.coin.clone();
                            let lower = mkt.mid_px * (1.0 - half_pct / 100.0);
                            let upper = mkt.mid_px * (1.0 + half_pct / 100.0);
                            self.grid_lower_usd = Some(lower);
                            self.grid_upper_usd = Some(upper);
                            self.grid_count = rungs;
                            self.order_size = order_sz;
                            let (buys, sells) = self
                                .populate_grid_orders(config, &mkt, lower, upper, rungs, order_sz)
                                .await?;
                            let _ = self.sync_account().await;
                            self.auto_predict_sub_mode = "grid".to_string();
                            self.auto_predict_active_coin = mkt.coin.clone();
                            self.auto_predict_grid_center = mkt.mark_px;
                            self.auto_predict_grid_start_equity_usd =
                                self.last_account.account_value_usd;
                            self.auto_predict_last_switch_unix = now_unix;
                            self.auto_predict_switches = self.auto_predict_switches.saturating_add(1);
                            self.last_status_message = Some(format!(
                                "[予測・静穏グリッド開始] {} {}x ±4.5% ({rungs}本 / 買{buys}・売{sells}本 | 安全SL -{:.1}%)",
                                mkt.coin,
                                grid_lev,
                                self.strategy_params.auto_predict_grid_stop_pct
                            ));
                            let _ = self.save_to_disk(&config.live_state_path);
                            return Ok(());
                        } else {
                            self.last_status_message = Some(format!(
                                "[予測・静穏レンジ] {} 候補も運用予算 ${:.0} が4本グリッド最小額未満のため現金待機",
                                mkt.coin, base_eq
                            ));
                            return Ok(());
                        }
                    }
                } else if self.auto_predict_sub_mode == "grid" {
                    if !self.auto_predict_active_coin.is_empty() {
                        self.symbol = self.auto_predict_active_coin.clone();
                    }
                    let eq_now = self.last_account.account_value_usd;
                    let eq_chg_pct = if self.auto_predict_grid_start_equity_usd > 0.0 && eq_now > 0.0
                    {
                        (eq_now - self.auto_predict_grid_start_equity_usd)
                            / self.auto_predict_grid_start_equity_usd
                            * 100.0
                    } else {
                        0.0
                    };
                    let mark_px = markets
                        .get(&self.symbol)
                        .map(|m| m.mark_px)
                        .unwrap_or(0.0);
                    let drift_pct = if self.auto_predict_grid_center > 0.0 && mark_px > 0.0 {
                        ((mark_px - self.auto_predict_grid_center) / self.auto_predict_grid_center)
                            .abs()
                            * 100.0
                    } else {
                        0.0
                    };
                    if eq_chg_pct <= -self.strategy_params.auto_predict_grid_stop_pct
                        || drift_pct > 4.5
                    {
                        let _ = self.close_all_orders_and_positions(markets).await;
                        let _ = self.sync_account().await;
                        let exited_coin = self.symbol.clone();
                        self.auto_predict_sub_mode = "cash".to_string();
                        self.auto_predict_active_coin.clear();
                        self.grid_lower_usd = None;
                        self.grid_upper_usd = None;
                        self.tracked_orders.clear();
                        self.auto_predict_last_switch_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[予測・静穏グリッド撤退] {exited_coin} 損益 {eq_chg_pct:+.1}% / 中心乖離 {drift_pct:.1}% → 現金待機"
                        ));
                        let _ = self.save_to_disk(&config.live_state_path);
                    } else {
                        self.tick_live_grid(config, markets).await?;
                    }
                    return Ok(());
                }
            }
        } else if self.auto_predict_sub_mode == "grid" {
            let _ = self.close_all_orders_and_positions(markets).await;
            let _ = self.sync_account().await;
            self.auto_predict_sub_mode = "cash".to_string();
            self.auto_predict_active_coin.clear();
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.tracked_orders.clear();
            self.auto_predict_last_switch_unix = now_unix;
            let _ = self.save_to_disk(&config.live_state_path);
        }

        self.last_status_message = Some(format!(
            "[予測モード: {}] {}",
            eval.phase_label, eval.reason
        ));
        Ok(())
    }

    async fn tick_live_macro_trend(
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

        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message = Some(format!(
                "[長期マクロ順張り 準備中] {} の 1時間足 (338本) を取得中...",
                mkt.coin
            ));
            return Ok(());
        };
        let Some(sig) =
            evaluate_macro_tsmom_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            self.last_status_message = Some(format!(
                "[長期マクロ順張り 準備中] {} の 1時間足履歴が不足しています",
                mkt.coin
            ));
            return Ok(());
        };

        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let now_unix = unix_now_secs();
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let cd_secs = self.strategy_params.macro_cooldown_hours.saturating_mul(3600);
                let cd_left = cd_secs.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    let hrs = cd_left / 3600;
                    let mins = (cd_left % 3600) / 60;
                    self.last_status_message = Some(format!(
                        "[長期マクロ順張り ブレーキ冷却中 {}h{:02}m] {} ${:.4} | 7d {:+.1}% / 14d {:+.1}%",
                        hrs, mins, mkt.coin, mkt.mark_px, sig.ret_7d_pct, sig.ret_14d_pct
                    ));
                    return Ok(());
                }
                if let Some(dir) = sig.signal_dir {
                    let is_long = dir > 0;
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, is_long, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.trend_peak_px = mkt.mark_px;
                        let (_, _, stop_px) = check_macro_trend_exit_with_params(
                            is_long,
                            mkt.mark_px,
                            mkt.mark_px,
                            mkt.mark_px,
                            &self.strategy_params,
                        );
                        self.last_status_message = Some(format!(
                            "[長期マクロ順張り {}開始] {} {}x @ ${:.4} (${:.1}) | 7d {:+.1}% / 14d {:+.1}% | 防御SL ${:.4}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            safe_lev,
                            mkt.mark_px,
                            notional,
                            sig.ret_7d_pct,
                            sig.ret_14d_pct,
                            stop_px
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[長期マクロ順張り 待機中] {} ${:.4} | 7d {:+.1}% / 14d {:+.1}% (両指標 ±{:.1}%超で突入)",
                        mkt.coin, mkt.mark_px, sig.ret_7d_pct, sig.ret_14d_pct, self.strategy_params.macro_threshold_pct
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                let cur_dir: i8 = if is_long { 1 } else { -1 };
                if self.trend_peak_px <= 0.0 {
                    self.trend_peak_px = if is_long {
                        pos.entry_px.max(mkt.mark_px)
                    } else {
                        pos.entry_px.min(mkt.mark_px)
                    };
                }
                if (is_long && mkt.mark_px > self.trend_peak_px)
                    || (!is_long && mkt.mark_px < self.trend_peak_px)
                {
                    self.trend_peak_px = mkt.mark_px;
                }

                // 1. Protective brake: custom hard SL or wide trailing stop
                let (should_brake, brake_reason, stop_px) = check_macro_trend_exit_with_params(
                    is_long,
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    &self.strategy_params,
                );
                if should_brake {
                    if self
                        .close_single_position_ioc(&signer, &mkt, &pos)
                        .await?
                    {
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[長期マクロ順張り {brake_reason}] {} @ ${:.4} (確定 {:+.2}$ / {}h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd, self.strategy_params.macro_cooldown_hours
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                    return Ok(());
                }

                // 2. Normal 7d + 14d macro reversal flip
                if let Some(target_dir) = sig.signal_dir {
                    if target_dir != cur_dir
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                    {
                        let _ = self
                            .close_single_position_ioc(&signer, &mkt, &pos)
                            .await?;
                        let _ = self.sync_account().await;
                        let new_is_long = target_dir > 0;
                        let notional =
                            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                                * (safe_lev as f64);
                        if notional >= 10.5
                            && self.daily_orders_placed < self.effective_max_daily_orders(config)
                            && self
                                .place_macro_ioc_order(&signer, &mkt, new_is_long, notional)
                                .await?
                        {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.trend_peak_px = mkt.mark_px;
                        } else {
                            self.trend_peak_px = 0.0;
                        }
                        self.last_status_message = Some(format!(
                            "[長期マクロ順張り 反転→{}] {} {}x @ ${:.4} | 7d {:+.1}% / 14d {:+.1}%",
                            if new_is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            safe_lev,
                            mkt.mark_px,
                            sig.ret_7d_pct,
                            sig.ret_14d_pct
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                        return Ok(());
                    }
                }
                self.last_status_message = Some(format!(
                    "[長期マクロ順張り {}保有中] {} {:.4} (含み {:+.2}$) | 7d {:+.1}% / 14d {:+.1}% | 防御ストップ ${:.4}",
                    if cur_dir > 0 { "ロング" } else { "ショート" },
                    mkt.coin,
                    pos.szi.abs(),
                    pos.unrealized_pnl_usd,
                    sig.ret_7d_pct,
                    sig.ret_14d_pct,
                    stop_px
                ));
            }
        }
        Ok(())
    }

    async fn place_macro_ioc_order(
        &self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        is_long: bool,
        notional_usd: f64,
    ) -> Result<bool> {
        let sz_str = format_hl_size(notional_usd / mkt.mark_px, mkt.sz_decimals);
        if sz_str == "0" {
            return Ok(false);
        }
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
        self.client.place_order(signer, &wire).await?;
        Ok(true)
    }

    async fn close_single_position_ioc(
        &self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        pos: &HlPosition,
    ) -> Result<bool> {
        let sz_str = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
        if sz_str == "0" {
            return Ok(false);
        }
        let is_buy = pos.szi < 0.0;
        let close_px = if is_buy {
            mkt.mark_px * 1.015
        } else {
            mkt.mark_px * 0.985
        };
        let wire = HlOrderWire {
            asset: mkt.asset_index,
            is_buy,
            price: format_hl_price(close_px, mkt.sz_decimals),
            size: sz_str,
            reduce_only: true,
            tif: "Ioc",
        };
        self.client.place_order(signer, &wire).await?;
        Ok(true)
    }

    async fn tick_live_wick_catcher(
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
        let now_unix = unix_now_secs();
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                let Some(bars) = self.mn_candles.get(&mkt.coin) else {
                    self.last_status_message =
                        Some(format!("[ヒゲ刈り準備中] {} の 1時間足取得待ち...", mkt.coin));
                    return Ok(());
                };
                let Some(sig) =
                    evaluate_wick_catcher_with_params(bars, mkt.mark_px, &self.strategy_params)
                else {
                    return Ok(());
                };
                let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り冷却中 {}分] {} ${:.4} (1h前比 {:+.2}%)",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.drop_pct
                    ));
                    return Ok(());
                }
                if sig.trigger_buy {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, true, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.strategy_entry_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[ヒゲ刈り突入] {} LONG {}x @ ${:.4} (急落 {:+.2}% 検知 | 利確+2.5% / 損切-3.0% / 6h撤退)",
                            mkt.coin, safe_lev, mkt.mark_px, sig.drop_pct
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り待ち伏せ中 (現金100%)] {} ${:.4} (1h前比 {:+.2}% / 発動条件 ≤ -{:.1}%)",
                        mkt.coin, mkt.mark_px, sig.drop_pct, self.strategy_params.wick_drop_pct
                    ));
                }
            }
            Some(pos) => {
                if self.strategy_entry_unix == 0 {
                    self.strategy_entry_unix = now_unix;
                }
                let held = now_unix.saturating_sub(self.strategy_entry_unix);
                let (should_exit, reason, tp_px, sl_px) = check_wick_exit_with_params(
                    pos.entry_px,
                    mkt.mark_px,
                    held,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.strategy_entry_unix = 0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[ヒゲ刈り決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 2h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り保有中 {}分] {} LONG (含み {:+.2}$) | 利確 ${:.4} / 損切 ${:.4}",
                        held / 60,
                        mkt.coin,
                        pos.unrealized_pnl_usd,
                        tp_px,
                        sl_px
                    ));
                }
            }
        }
        Ok(())
    }

    async fn tick_live_dip_buyer(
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
        let now_unix = unix_now_secs();
        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message = Some(format!(
                "[上昇押し目買い 準備中] {} の 1時間足 (65本) 取得待ち...",
                mkt.coin
            ));
            return Ok(());
        };
        let Some(sig) =
            evaluate_dip_buyer_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            return Ok(());
        };
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[押し目買い冷却中 {}分] {} ${:.4} | EMA60 ${:.4} / RSI {:.1}",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.ema_60,
                        sig.rsi_14
                    ));
                    return Ok(());
                }
                if sig.trigger_buy {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, true, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.trend_peak_px = mkt.mark_px;
                        self.last_status_message = Some(format!(
                            "[上昇押し目買い突入] {} LONG {}x @ ${:.4} | EMA60 ${:.4} / RSI {:.1}",
                            mkt.coin, safe_lev, mkt.mark_px, sig.ema_60, sig.rsi_14
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else if !sig.uptrend {
                    self.last_status_message = Some(format!(
                        "[押し目買い 防衛待機 (下落相場)] {} ${:.4} ≤ EMA60 ${:.4} (RSI {:.1})",
                        mkt.coin, mkt.mark_px, sig.ema_60, sig.rsi_14
                    ));
                } else {
                    self.last_status_message = Some(format!(
                        "[上昇押し目待ち] {} ${:.4} > EMA60 ${:.4} | RSI {:.1} (≤35反発で突入)",
                        mkt.coin, mkt.mark_px, sig.ema_60, sig.rsi_14
                    ));
                }
            }
            Some(pos) => {
                if self.trend_peak_px <= 0.0 || mkt.mark_px > self.trend_peak_px {
                    self.trend_peak_px = pos.entry_px.max(mkt.mark_px);
                }
                let (should_exit, reason, trail_px, hard_px) = check_dip_buyer_exit_with_params(
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    sig.rsi_14,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[押し目買い決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 2h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[押し目買い保有中] {} LONG (含み {:+.2}$) | RSI {:.1} (≥68利確) / トレール ${:.4} / 損切 ${:.4}",
                        mkt.coin, pos.unrealized_pnl_usd, sig.rsi_14, trail_px, hard_px
                    ));
                }
            }
        }
        Ok(())
    }

    async fn tick_live_bb_reversion(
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
        let now_unix = unix_now_secs();
        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message =
                Some(format!("[BB逆張り準備中] {} の 1時間足取得待ち...", mkt.coin));
            return Ok(());
        };
        let Some(sig) =
            evaluate_bb_reversion_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            return Ok(());
        };
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                let cd_left = 3600u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[BB逆張り冷却中 {}分] {} ${:.4} | 下限 ${:.4} / 中央 ${:.4} / 上限 ${:.4}",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.lower_bb,
                        sig.sma_20,
                        sig.upper_bb
                    ));
                    return Ok(());
                }
                if let Some(dir) = sig.entry_dir {
                    let is_long = dir > 0;
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, is_long, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.strategy_entry_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[BB 2.2σ 逆張り{}突入] {} {}x @ ${:.4} | 目標SMA20 ${:.4} / RSI {:.1}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            safe_lev,
                            mkt.mark_px,
                            sig.sma_20,
                            sig.rsi_14
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[BB 2.2σ 監視中] {} ${:.4} | L<${:.4} / 中央 ${:.4} / S>${:.4} (RSI {:.1})",
                        mkt.coin, mkt.mark_px, sig.lower_bb, sig.sma_20, sig.upper_bb, sig.rsi_14
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                if self.strategy_entry_unix == 0 {
                    self.strategy_entry_unix = now_unix;
                }
                let held = now_unix.saturating_sub(self.strategy_entry_unix);
                let (should_exit, reason) = check_bb_reversion_exit_with_params(
                    is_long,
                    pos.entry_px,
                    mkt.mark_px,
                    sig.sma_20,
                    held,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.strategy_entry_unix = 0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[BB逆張り決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 1h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _ = self.sync_account().await;
                        let _ = self.save_to_disk(&config.live_state_path);
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[BB逆張り{}保有中] {} (含み {:+.2}$) | 回帰目標 SMA20 ${:.4} / 損切 2.5%",
                        if is_long { "L" } else { "S" },
                        mkt.coin,
                        pos.unrealized_pnl_usd,
                        sig.sma_20
                    ));
                }
            }
        }
        Ok(())
    }

    async fn tick_live_pair_trade(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let alt_coin = resolve_pair_alt_coin(&self.symbol).to_string();
        let (Some(alt_mkt), Some(btc_mkt)) =
            (markets.get(&alt_coin).cloned(), markets.get("BTC").cloned())
        else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let (Some(alt_bars), Some(btc_bars)) =
            (self.mn_candles.get(&alt_coin), self.mn_candles.get("BTC"))
        else {
            self.last_status_message = Some(format!(
                "[ペアトレード準備中] {alt_coin}/BTC の 72h 履歴取得待ち..."
            ));
            return Ok(());
        };
        let Some(sig) = evaluate_pair_spread_with_params(
            alt_bars,
            btc_bars,
            alt_mkt.mark_px,
            btc_mkt.mark_px,
            &self.strategy_params,
        ) else {
            return Ok(());
        };

        let alt_pos = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&alt_coin))
            .cloned();
        let btc_pos = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case("BTC"))
            .cloned();

        if alt_pos.is_none() && btc_pos.is_none() {
            let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
            if cd_left > 0 {
                self.last_status_message = Some(format!(
                    "[ペアトレード冷却中 {}分] {alt_coin}/BTC z={:+.2}",
                    cd_left.div_ceil(60),
                    sig.z_score
                ));
                return Ok(());
            }
            if let Some(dir) = sig.entry_dir {
                let is_long_alt = dir > 0;
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    .min(alt_mkt.max_leverage.max(1))
                    .min(btc_mkt.max_leverage.max(1));
                let leg_ntl = (self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                    * (safe_lev as f64))
                    * 0.5;
                if leg_ntl >= 10.5
                    && self.daily_orders_placed + 1 < self.effective_max_daily_orders(config)
                {
                    let alt_ok = self
                        .place_macro_ioc_order(&signer, &alt_mkt, is_long_alt, leg_ntl)
                        .await?;
                    let btc_ok = self
                        .place_macro_ioc_order(&signer, &btc_mkt, !is_long_alt, leg_ntl)
                        .await?;
                    if alt_ok {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                    }
                    if btc_ok {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                    }
                    self.strategy_entry_unix = now_unix;
                    self.last_status_message = Some(format!(
                        "[ペアトレード突入] {alt_coin}{} / BTC{} (各${leg_ntl:.1}) | z={:+.2}",
                        if is_long_alt { "ロング" } else { "ショート" },
                        if is_long_alt { "ショート" } else { "ロング" },
                        sig.z_score
                    ));
                    let _ = self.sync_account().await;
                    let _ = self.save_to_disk(&config.live_state_path);
                }
            } else {
                self.last_status_message = Some(format!(
                    "[ペアトレード監視中] {alt_coin}/BTC z={:+.2} (|z|≥2.0 で両建てサヤ取り突入)",
                    sig.z_score
                ));
            }
        } else {
            let is_long_alt = alt_pos
                .as_ref()
                .map(|p| p.szi > 0.0)
                .unwrap_or_else(|| btc_pos.as_ref().is_some_and(|p| p.szi < 0.0));
            if self.strategy_entry_unix == 0 {
                self.strategy_entry_unix = now_unix;
            }
            let held = now_unix.saturating_sub(self.strategy_entry_unix);
            let (should_exit, reason) = check_pair_exit_with_params(
                is_long_alt,
                sig.z_score,
                held,
                &self.strategy_params,
            );
            let pair_upnl = alt_pos.as_ref().map(|p| p.unrealized_pnl_usd).unwrap_or(0.0)
                + btc_pos.as_ref().map(|p| p.unrealized_pnl_usd).unwrap_or(0.0);
            if should_exit {
                if let Some(p) = &alt_pos {
                    if self.close_single_position_ioc(&signer, &alt_mkt, p).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                    }
                }
                if let Some(p) = &btc_pos {
                    if self.close_single_position_ioc(&signer, &btc_mkt, p).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                    }
                }
                self.live_realized_pnl_usd += pair_upnl;
                self.strategy_entry_unix = 0;
                self.trend_last_exit_unix = now_unix;
                self.last_status_message = Some(format!(
                    "[ペアトレード決済: {reason}] {alt_coin}/BTC z={:+.2} (確定 {:+.2}$ / 2h冷却)",
                    sig.z_score, pair_upnl
                ));
                let _ = self.sync_account().await;
                let _ = self.save_to_disk(&config.live_state_path);
            } else {
                self.last_status_message = Some(format!(
                    "[ペアトレード保有中] {alt_coin}{} / BTC{} | z={:+.2} (含み {:+.2}$ / |z|≤0.35 で利確)",
                    if is_long_alt { "L" } else { "S" },
                    if is_long_alt { "S" } else { "L" },
                    sig.z_score,
                    pair_upnl
                ));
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
        self.mm_bid_order = None;
        self.mm_ask_order = None;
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
        self.preset_id = normalize_hl_preset_id(&d.preset_id, self.strategy_mode);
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
        self.strategy_entry_unix = d.strategy_entry_unix;
        self.mm_bid_order = d.mm_bid_order;
        self.mm_ask_order = d.mm_ask_order;
        self.mn_last_rebal_unix = d.mn_last_rebal_unix;
        self.mn_basket_base_equity_usd = d.mn_basket_base_equity_usd;
        self.mn_basket_peak_pnl_pct = d.mn_basket_peak_pnl_pct;
        self.mn_locked_until_rebal_unix = d.mn_locked_until_rebal_unix;
        self.mn_target_longs = d.mn_target_longs;
        self.mn_target_shorts = d.mn_target_shorts;
        self.crash_shield_config = d.crash_shield_config;
        self.ws_enabled = d.ws_enabled;
        self.ws_telemetry.enabled = d.ws_enabled;
        self.auto_regime_enabled = d.auto_regime_enabled;
        self.auto_regime_allow_mn = d.auto_regime_allow_mn;
        self.volatile_action = d.volatile_action;
        self.range_return_action = d.range_return_action;
        self.auto_entered_mn = d.auto_entered_mn;
        self.portfolio_config = d.portfolio_config;
        self.portfolio_config.parallel_enabled = false;
        self.max_daily_orders_override = d.max_daily_orders_override;
        self.stop_loss_pct_override = d.stop_loss_pct_override.map(|v| v.clamp(3.0, 25.0));
        self.strategy_params = d.strategy_params;
        self.strategy_params.sanitize();
        self.auto_best_config = d.auto_best_config;
        self.auto_best_config.sanitize();
        self.last_auto_best_switch_unix = d.last_auto_best_switch_unix;
        self.auto_best_switches = d.auto_best_switches;
        self.auto_predict_sub_mode = if d.auto_predict_sub_mode.is_empty() {
            "cash".to_string()
        } else {
            d.auto_predict_sub_mode
        };
        self.auto_predict_active_coin = d.auto_predict_active_coin;
        self.auto_predict_sl_pct = if d.auto_predict_sl_pct > 0.0 {
            d.auto_predict_sl_pct
        } else {
            2.5
        };
        self.auto_predict_trail_pct = if d.auto_predict_trail_pct > 0.0 {
            d.auto_predict_trail_pct
        } else {
            3.2
        };
        self.auto_predict_grid_center = d.auto_predict_grid_center;
        self.auto_predict_grid_start_equity_usd = d.auto_predict_grid_start_equity_usd;
        self.auto_predict_last_switch_unix = d.auto_predict_last_switch_unix;
        self.auto_predict_switches = d.auto_predict_switches;
        self.mn_vol_brake_enabled = d.mn_vol_brake_enabled;
        self.mn_maker_fills_count = d.mn_maker_fills_count;
        self.mn_ioc_fills_count = d.mn_ioc_fills_count;
        self.auto_resume_live = d.auto_resume_live;
        // Never auto-resume if the previous session stopped due to circuit breaker
        self.was_live = d.was_live && !d.last_breaker_tripped;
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
            strategy_entry_unix: self.strategy_entry_unix,
            mm_bid_order: self.mm_bid_order.clone(),
            mm_ask_order: self.mm_ask_order.clone(),
            mn_last_rebal_unix: self.mn_last_rebal_unix,
            mn_basket_base_equity_usd: self.mn_basket_base_equity_usd,
            mn_basket_peak_pnl_pct: self.mn_basket_peak_pnl_pct,
            mn_locked_until_rebal_unix: self.mn_locked_until_rebal_unix,
            mn_target_longs: self.mn_target_longs.clone(),
            mn_target_shorts: self.mn_target_shorts.clone(),
            crash_shield_config: self.crash_shield_config.clone(),
            ws_enabled: self.ws_enabled,
            auto_regime_enabled: self.auto_regime_enabled,
            auto_regime_allow_mn: self.auto_regime_allow_mn,
            volatile_action: self.volatile_action,
            range_return_action: self.range_return_action,
            auto_entered_mn: self.auto_entered_mn,
            portfolio_config: self.portfolio_config.clone(),
            max_daily_orders_override: self.max_daily_orders_override,
            stop_loss_pct_override: self.stop_loss_pct_override,
            strategy_params: self.strategy_params.clone(),
            auto_best_config: self.auto_best_config.clone(),
            last_auto_best_switch_unix: self.last_auto_best_switch_unix,
            auto_best_switches: self.auto_best_switches,
            auto_predict_sub_mode: self.auto_predict_sub_mode.clone(),
            auto_predict_active_coin: self.auto_predict_active_coin.clone(),
            auto_predict_sl_pct: self.auto_predict_sl_pct,
            auto_predict_trail_pct: self.auto_predict_trail_pct,
            auto_predict_grid_center: self.auto_predict_grid_center,
            auto_predict_grid_start_equity_usd: self.auto_predict_grid_start_equity_usd,
            auto_predict_last_switch_unix: self.auto_predict_last_switch_unix,
            auto_predict_switches: self.auto_predict_switches,
            mn_vol_brake_enabled: self.mn_vol_brake_enabled,
            mn_maker_fills_count: self.mn_maker_fills_count,
            mn_ioc_fills_count: self.mn_ioc_fills_count,
            auto_resume_live: self.auto_resume_live,
            was_live: self.mode == HlExecutionMode::Live && !self.circuit_breaker_tripped,
            last_breaker_tripped: self.circuit_breaker_tripped,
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

pub fn should_auto_resume_live(
    auto_resume_live: bool,
    was_live: bool,
    breaker_tripped: bool,
) -> bool {
    auto_resume_live && was_live && !breaker_tripped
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

/// Evaluates trailing take-profit and hard stop-loss with custom percentage thresholds.
pub fn check_trend_exit_with_pcts(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    trail_pct: f64,
    sl_pct: f64,
) -> (bool, &'static str, f64, f64) {
    let tr = trail_pct / 100.0;
    let sl = sl_pct / 100.0;
    if is_long {
        let trail_stop = peak_px * (1.0 - tr);
        let hard_stop = entry_px * (1.0 - sl);
        if current_px <= hard_stop {
            (true, "損切", trail_stop, hard_stop)
        } else if current_px <= trail_stop {
            (true, "トレーリング利確", trail_stop, hard_stop)
        } else {
            (false, "", trail_stop, hard_stop)
        }
    } else {
        let trail_stop = peak_px * (1.0 + tr);
        let hard_stop = entry_px * (1.0 + sl);
        if current_px >= hard_stop {
            (true, "損切", trail_stop, hard_stop)
        } else if current_px >= trail_stop {
            (true, "トレーリング利確", trail_stop, hard_stop)
        } else {
            (false, "", trail_stop, hard_stop)
        }
    }
}

/// Evaluates trailing take-profit (3.0% from peak/trough) and hard stop-loss (2.5% from entry).
pub fn check_trend_exit(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
) -> (bool, &'static str, f64, f64) {
    check_trend_exit_with_pcts(is_long, entry_px, peak_px, current_px, 3.0, 2.5)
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

fn derive_sim_state_path(live_state_path: &Path) -> PathBuf {
    match live_state_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("hyperliquid_sim_state.json"),
        _ => PathBuf::from("data/hl/hyperliquid_sim_state.json"),
    }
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

    #[test]
    fn auto_resume_live_guards_against_manual_stop_and_breaker() {
        assert!(should_auto_resume_live(true, true, false));
        assert!(!should_auto_resume_live(false, true, false));
        assert!(!should_auto_resume_live(true, false, false));
        assert!(!should_auto_resume_live(true, true, true));
    }
}
