use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{keccak256, Address},
    signers::local::PrivateKeySigner,
};
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, warn};

use crate::{
    ai_activity::{AiActivity, AiFeature, AiRunStatus},
    ai_committee::{
        build_gemini_http_client, compute_local_calibration, AiCalibrationStats,
        AiCommitteeJobResult, AiCommitteeRunBrief, AiCommitteeRunSummary, AiCommitteeSettings,
        AiCommitteeTelemetry, GridAiSettings, LocalAiOutcomeRecord, AI_MAX_DAILY_SWITCHES, AI_MAX_LEVERAGE,
    },
    client::{
        format_hl_price, format_hl_size, format_hl_spot_price, HlAccountState, HlAssetMarket,
        HlCandle, HlOpenOrder, HlOrderResult, HlOrderStatusInfo, HlOrderWire, HlPosition,
        HlSpotBalance, HlSpotMarket, HyperliquidClient,
    },
    config::{
        normalize_hl_preset_id, HlBotConfig, HlExecutionMode, HlStrategyMode,
        CASH_CARRY_ELIGIBLE_COINS, MAX_HL_CASH_CARRY_LEVERAGE, MAX_HL_LEVERAGE,
        MAX_HL_MACRO_TREND_LEVERAGE, MAX_HL_MN_LEVERAGE, MN_UNIVERSE_COINS, MONITORED_HL_COINS,
    },
    pg_store::{PgStoreHandle, PgSwitchEventRecord, PgWriteEvent},
    simulator::{AiCommitteeSimSignal, HlPaperSimulator, HlSimConfig, HlSimLiveTarget, HlSimSnapshot, SimGridPlacementMode},
    strategies::{
        auto_predict_effective_leverage, check_bb_reversion_exit_with_params,
        check_cash_carry_exit_with_params, check_dip_buyer_exit_with_params,
        check_funding_short_exit_with_params, check_macro_trend_exit_with_params,
        check_mn_basket_exit_with_params, check_pair_exit_with_params, check_wick_exit_with_params,
        compute_atr_14_pct, compute_cash_carry_leg_notional, compute_mm_quote, compute_mn_plan,
        compute_mn_plan_with_vol_brake, compute_reversal_plan,
        compute_reversal_plan_with_vol_brake, compute_short_vol_and_mom,
        decide_auto_regime_switch_with_opts, evaluate_auto_best, evaluate_auto_predict,
        evaluate_bb_reversion_with_params, evaluate_cash_carry_entry, evaluate_crash_shield,
        evaluate_dip_buyer_with_params, evaluate_grid_ema168_bias, evaluate_macro_tsmom_with_params,
        evaluate_market_regime_with_opts, evaluate_pair_spread_with_params,
        evaluate_portfolio_readiness, AutoRegimeDecisionInput,
        DEFAULT_AUTO_REGIME_MAX_DAILY_SWITCHES,
        evaluate_wick_catcher_with_params, funding_short_entry_allowed,
        mm_preset_spec,
        mn_preset_spec, needs_requote, resolve_calm_grid_atr_spec, resolve_pair_alt_coin,
        validate_hl_mm_order_size,
        AutoBestCandidate, AutoBestConfig, AutoBestEval, AutoBestLaneInput, AutoPredictAssessment,
        BrakedMnPlan, CrashShieldConfig, CrashShieldEval, GridDirectionBias, HlStrategyParams,
        MarketRegime, MnVolBrakeOpts, PortfolioConfig, PortfolioReadinessTelemetry,
        RangeReturnAction, RegimeAssessment, RegimeSwitchDecision, VolatileAction,
        CASH_CARRY_COOLDOWN_SECS, CASH_CARRY_MIN_SPOT_DAY_VLM_USD, FUNDING_SL_COOLDOWN_SECS,
    },
    ws::HlWsTelemetry,
};

const MN_REBAL_DEADBAND_PCT: f64 = 0.10;
const MN_MAKER_MAX_ATTEMPTS: usize = 3;
const MN_MAKER_WAIT_MS: u64 = 4_500;
pub const MAX_CONSECUTIVE_CRITICAL_EXEC_ERRORS: u32 = 3;
pub const MAX_CONSECUTIVE_DISK_SAVE_ERRORS: u32 = 3;

mod exec_ai_pg;
mod exec_directional;
mod exec_mm_mn;
mod grid_placement;
mod orders;
mod persistence;
mod risk;

#[allow(unused_imports)]
pub use orders::{assess_pair_hedge_fills, PairHedgeAssessment};
#[cfg(test)]
#[allow(unused_imports)]
pub use orders::{classify_pair_entry_outcome, PairEntryOutcome};
use persistence::{current_utc_day, derive_sim_state_path};
#[allow(unused_imports)]
pub use persistence::{
    build_hl_grid_levels, check_trend_exit, check_trend_exit_with_pcts,
    classify_missing_grid_order, compute_dynamic_grid_plan, compute_grid_inventory_skew,
    evaluate_soft_unwind_action, evaluate_trend_breakout, evaluate_trend_exit_status,
    grid_inventory_caps_reached, hl_grid_level_price, hl_preset_spec, is_ioc_fill_complete,
    plan_skip_fill_consolidated_tp, select_feasible_hl_grid_rungs, should_auto_resume_live,
    should_clear_shield_restore_flag,
    should_rebaseline_peak_on_start, unix_now_secs, update_grid_out_of_range_dwell,
    validate_hl_grid_feasibility, ConsolidatedTpOrder, DynamicGridPlan, GridOrderSkew,
    MissingOrderDisposition, SoftUnwindAction, TrendExitStatus,
    AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS, GRID_RECENTER_DWELL_SECS,
    TREND_TRAIL_ACTIVATE_PROFIT_PCT,
};
#[allow(unused_imports)]
pub use risk::should_trip_critical_error_breaker;
pub use grid_placement::GridPlacementMode;
pub(crate) use grid_placement::GridAdvice;
pub(crate) use grid_placement::auto_predict_entry_quote;
use grid_placement::{GridPlacement, GridPlacementTelemetry};

struct MnExecResult {
    filled: bool,
    used_maker: bool,
    used_ioc: bool,
}

fn default_true_live() -> bool {
    true
}

fn default_max_daily_auto_switches() -> u32 {
    DEFAULT_AUTO_REGIME_MAX_DAILY_SWITCHES
}

fn default_one_f64_live() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub(super) struct AiCommitteePendingSwitch {
    pub target_plan: String,
    pub target_symbol: String,
    pub budget_scale: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct PendingSpotUnwindOrder {
    pub coin: String,
    pub pair_name: String,
    pub base_token: String,
    pub base_token_index: u64,
    pub cloid: String,
    pub requested_sz: f64,
    pub sent_at_ms: u64,
    pub pre_spot_total: f64,
    pub pre_last_fill_tid: Option<u64>,
}

impl Default for PendingSpotUnwindOrder {
    fn default() -> Self {
        Self {
            coin: String::new(),
            pair_name: String::new(),
            base_token: String::new(),
            base_token_index: 0,
            cloid: String::new(),
            requested_sz: 0.0,
            sent_at_ms: 0,
            pre_spot_total: 0.0,
            pre_last_fill_tid: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct PairTradePendingReconcile {
    pub alt_coin: String,
    pub is_long_alt: bool,
    pub target_alt_notional_usd: f64,
    pub actual_alt_notional_usd: f64,
    pub actual_btc_notional_usd: f64,
    pub reason: String,
}

impl Default for PairTradePendingReconcile {
    fn default() -> Self {
        Self {
            alt_coin: String::new(),
            is_long_alt: true,
            target_alt_notional_usd: 0.0,
            actual_alt_notional_usd: 0.0,
            actual_btc_notional_usd: 0.0,
            reason: String::new(),
        }
    }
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
    #[serde(default)]
    grid_placement_mode: GridPlacementMode,
    #[serde(default = "default_true_live")]
    ai_enabled: bool,
    #[serde(default = "default_true_live")]
    ai_debate_enabled: bool,
    #[serde(default)]
    grid_ai_settings: Option<GridAiSettings>,
    grid_lower_usd: Option<f64>,
    grid_upper_usd: Option<f64>,
    #[serde(default)]
    grid_out_of_range_since_unix: Option<u64>,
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
    auto_regime_auto_grid_width: bool,
    #[serde(default)]
    auto_regime_trend_directional_grid: bool,
    #[serde(default = "default_max_daily_auto_switches")]
    auto_regime_max_daily_switches: u32,
    #[serde(default)]
    daily_auto_regime_switches: u32,
    #[serde(default)]
    last_grid_width_switch_unix: u64,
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
    #[serde(default)]
    circuit_breaker_reason: Option<String>,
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
    auto_predict_grid_half_pct: f64,
    #[serde(default)]
    auto_predict_grid_start_equity_usd: f64,
    #[serde(default)]
    auto_predict_last_switch_unix: u64,
    #[serde(default)]
    auto_predict_switches: u64,
    #[serde(default)]
    auto_predict_unwind_started_unix: u64,
    #[serde(default)]
    auto_predict_unwind_order_oid: Option<u64>,
    #[serde(default)]
    auto_predict_unwind_order_px: f64,
    #[serde(default)]
    directional_grid_bias: Option<GridDirectionBias>,
    #[serde(default)]
    cash_carry_coin: Option<String>,
    #[serde(default)]
    cash_carry_spot_base_token: Option<String>,
    #[serde(default)]
    cash_carry_spot_qty: f64,
    #[serde(default)]
    cash_carry_spot_entry_px: f64,
    #[serde(default)]
    cash_carry_perp_entry_px: f64,
    #[serde(default)]
    cash_carry_entry_unix: u64,
    #[serde(default)]
    cash_carry_low_fr_since_unix: Option<u64>,
    #[serde(default)]
    pending_cash_carry_spot_unwind: Option<PendingSpotUnwindOrder>,
    #[serde(default)]
    pair_trade_pending_reconcile: Option<PairTradePendingReconcile>,
    #[serde(default)]
    ai_committee_auto_execute: Option<bool>,
    #[serde(default)]
    ai_committee_settings_override: Option<AiCommitteeSettings>,
    #[serde(default)]
    ai_committee_sub_plan: String,
    #[serde(default = "default_one_f64_live")]
    ai_committee_budget_scale: f64,
    #[serde(default)]
    ai_committee_last_run_unix: u64,
    #[serde(default)]
    ai_committee_retry_after_unix: u64,
    #[serde(default)]
    ai_committee_last_switch_unix: u64,
    #[serde(default)]
    ai_committee_daily_switches: u32,
    #[serde(default)]
    ai_committee_total_runs: u64,
    #[serde(default)]
    ai_committee_total_cost_usd: f64,
    #[serde(default)]
    ai_committee_last_error: Option<String>,
    #[serde(default)]
    ai_committee_last_error_unix: u64,
    #[serde(default)]
    ai_committee_latest_run: Option<AiCommitteeRunSummary>,
    #[serde(default)]
    ai_committee_recent_runs: Vec<AiCommitteeRunBrief>,
    #[serde(default)]
    ai_committee_local_outcomes: Vec<LocalAiOutcomeRecord>,
    #[serde(default)]
    ai_committee_pending_switch: Option<AiCommitteePendingSwitch>,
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
    pub grid_placement: GridPlacementTelemetry,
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
    pub auto_regime_auto_grid_width: bool,
    pub auto_regime_trend_directional_grid: bool,
    pub auto_regime_max_daily_switches: u32,
    pub daily_auto_regime_switches: u32,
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
    pub auto_predict_unwind_remaining_secs: Option<u64>,
    // Unified Spot + Directional Grid + Cash & Carry Telemetry
    pub spot_balances: Vec<HlSpotBalance>,
    pub spot_non_usdc_value_usd: f64,
    pub is_unified_account: bool,
    pub directional_grid_bias: Option<String>,
    pub directional_grid_ema168: Option<f64>,
    pub cash_carry_coin: Option<String>,
    pub cash_carry_spot_qty: f64,
    pub cash_carry_spot_entry_px: f64,
    pub cash_carry_perp_entry_px: f64,
    // Feature 6: AI Committee + PostgreSQL Unified Store
    pub ai_committee: AiCommitteeTelemetry,
    pub(crate) ai_activity: AiActivity,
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
        grid_placement: Option<SimGridPlacementMode>,
    },
    SimUpdateLane {
        lane_id: String,
        strategy: Option<String>,
        symbol: Option<String>,
        capital_usd: Option<f64>,
        leverage: Option<u32>,
        shields_enabled: Option<bool>,
        custom_name: Option<String>,
        grid_placement: Option<SimGridPlacementMode>,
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
        auto_regime_auto_grid_width: Option<bool>,
        auto_regime_trend_directional_grid: Option<bool>,
        auto_regime_max_daily_switches: Option<u32>,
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
    UpdateAiCommittee {
        auto_execute: Option<bool>,
        settings: Option<AiCommitteeSettings>,
        reset_settings: bool,
    },
    RunAiCommitteeNow,
    AiPreference(HlAiPreference),
    UpdateGridPlacement(GridPlacementMode),
    SwitchAndStartLive {
        strategy_mode: String,
        preset_id: Option<String>,
        symbol: Option<String>,
        leverage: Option<u32>,
        budget_usd: Option<f64>,
        ai_committee_auto_execute: Option<bool>,
    },
    SimApplyToLive {
        lane_id: String,
        budget_usd: Option<f64>,
        ai_committee_auto_execute: Option<bool>,
        expected_live_target: Option<HlSimLiveTarget>,
        expected_current_mode: Option<String>,
    },
}

struct LiveSwitchRequest {
    strategy_mode: String,
    preset_id: Option<String>,
    symbol: Option<String>,
    leverage: Option<u32>,
    budget_usd: Option<f64>,
    ai_committee_auto_execute: Option<bool>,
    switch_source: &'static str,
    note: String,
}

#[derive(Debug)]
pub struct HlModeCommand {
    pub action: HlControlAction,
    pub reply_tx: oneshot::Sender<Result<HlLiveTelemetry, String>>,
}

#[derive(Debug)]
pub enum HlAiPreference {
    MasterEnabled(bool),
    DebateEnabled(bool),
    PlacementSettings(GridAiSettings),
}

pub struct HlLiveManager {
    client: HyperliquidClient,
    gemini_http: Client,
    signer: Option<PrivateKeySigner>,
    account_address: Option<Address>,
    mode: HlExecutionMode,
    strategy_mode: HlStrategyMode,
    symbol: String,
    leverage: u32,
    budget_usd: f64,
    preset_id: String,
    grid_placement: GridPlacement,
    ai_enabled: bool,
    ai_debate_enabled: bool,
    grid_ai_settings: GridAiSettings,
    ai_activity: AiActivity,
    grid_lower_usd: Option<f64>,
    grid_upper_usd: Option<f64>,
    grid_out_of_range_since_unix: Option<u64>,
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
    critical_exec_error_streak: u32,
    disk_save_error_streak: u32,
    sync_error_streak: u32,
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
    auto_predict_grid_half_pct: f64,
    auto_predict_grid_start_equity_usd: f64,
    auto_predict_last_switch_unix: u64,
    auto_predict_switches: u64,
    auto_predict_unwind_started_unix: u64,
    auto_predict_unwind_order_oid: Option<u64>,
    auto_predict_unwind_order_px: f64,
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
    auto_regime_auto_grid_width: bool,
    auto_regime_trend_directional_grid: bool,
    auto_regime_max_daily_switches: u32,
    daily_auto_regime_switches: u32,
    last_grid_width_switch_unix: u64,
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
    // Spot & New Strategies Runtime/Persisted State
    spot_markets: HashMap<String, HlSpotMarket>,
    spot_px_by_base: HashMap<String, f64>,
    perp_px_cache: HashMap<String, f64>,
    directional_grid_bias: Option<GridDirectionBias>,
    directional_grid_ema168: Option<f64>,
    cash_carry_coin: Option<String>,
    cash_carry_spot_base_token: Option<String>,
    cash_carry_spot_qty: f64,
    cash_carry_spot_entry_px: f64,
    cash_carry_perp_entry_px: f64,
    cash_carry_entry_unix: u64,
    cash_carry_low_fr_since_unix: Option<u64>,
    // Feature 6: AI Committee & PostgreSQL Unified Store
    ai_committee_auto_execute: bool,
    ai_committee_settings_override: Option<AiCommitteeSettings>,
    ai_committee_sub_plan: String,
    ai_committee_budget_scale: f64,
    ai_committee_last_run_unix: u64,
    ai_committee_retry_after_unix: u64,
    ai_committee_last_switch_unix: u64,
    ai_committee_daily_switches: u32,
    ai_committee_total_runs: u64,
    ai_committee_total_cost_usd: f64,
    ai_committee_last_error: Option<String>,
    ai_committee_last_error_unix: u64,
    ai_committee_latest_run: Option<AiCommitteeRunSummary>,
    ai_committee_recent_runs: Vec<AiCommitteeRunBrief>,
    ai_committee_local_outcomes: Vec<LocalAiOutcomeRecord>,
    ai_committee_pending_switch: Option<AiCommitteePendingSwitch>,
    ai_debate_job: Option<tokio::task::JoinHandle<()>>,
    ai_debate_job_id: u64,
    ai_result_tx: mpsc::UnboundedSender<AiCommitteeJobResult>,
    ai_result_rx: Option<mpsc::UnboundedReceiver<AiCommitteeJobResult>>,
    pg_store: PgStoreHandle,
    last_pg_equity_snap_unix: u64,
    last_pg_sim_snap_unix: u64,
    last_pg_fills_poll_at: Instant,
    seen_fill_keys: HashSet<String>,
    last_fear_greed_value: Option<i32>,
    live_state_path: PathBuf,
    retry_delay: Duration,
    pending_cash_carry_spot_unwind: Option<PendingSpotUnwindOrder>,
    pair_trade_pending_reconcile: Option<PairTradePendingReconcile>,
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
        let (ai_result_tx, ai_result_rx) = mpsc::unbounded_channel();
        let pg_store = PgStoreHandle::start(config.database_url.clone());
        let gemini_http = build_gemini_http_client(config.gemini_timeout_secs)
            .context("Failed to initialize dedicated HTTP client for Gemini")?;

        let mut mgr = Self {
            client: HyperliquidClient::new(http),
            gemini_http,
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
            grid_placement: GridPlacement::default(),
            ai_enabled: true,
            ai_debate_enabled: true,
            grid_ai_settings: GridAiSettings::from_judge(&config.ai_committee_settings),
            ai_activity: AiActivity::default(),
            grid_lower_usd: None,
            grid_upper_usd: None,
            grid_out_of_range_since_unix: None,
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
            critical_exec_error_streak: 0,
            disk_save_error_streak: 0,
            sync_error_streak: 0,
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
            auto_predict_grid_half_pct: 0.0,
            auto_predict_grid_start_equity_usd: 0.0,
            auto_predict_last_switch_unix: 0,
            auto_predict_switches: 0,
            auto_predict_unwind_started_unix: 0,
            auto_predict_unwind_order_oid: None,
            auto_predict_unwind_order_px: 0.0,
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
            auto_regime_auto_grid_width: false,
            auto_regime_trend_directional_grid: false,
            auto_regime_max_daily_switches: DEFAULT_AUTO_REGIME_MAX_DAILY_SWITCHES,
            daily_auto_regime_switches: 0,
            last_grid_width_switch_unix: 0,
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
            spot_markets: HashMap::new(),
            spot_px_by_base: HashMap::new(),
            perp_px_cache: HashMap::new(),
            directional_grid_bias: None,
            directional_grid_ema168: None,
            cash_carry_coin: None,
            cash_carry_spot_base_token: None,
            cash_carry_spot_qty: 0.0,
            cash_carry_spot_entry_px: 0.0,
            cash_carry_perp_entry_px: 0.0,
            cash_carry_entry_unix: 0,
            cash_carry_low_fr_since_unix: None,
            ai_committee_auto_execute: config.ai_committee_auto_execute,
            ai_committee_settings_override: None,
            ai_committee_sub_plan: "cash_wait".to_string(),
            ai_committee_budget_scale: 1.0,
            ai_committee_last_run_unix: 0,
            ai_committee_retry_after_unix: 0,
            ai_committee_last_switch_unix: 0,
            ai_committee_daily_switches: 0,
            ai_committee_total_runs: 0,
            ai_committee_total_cost_usd: 0.0,
            ai_committee_last_error: None,
            ai_committee_last_error_unix: 0,
            ai_committee_latest_run: None,
            ai_committee_recent_runs: Vec::new(),
            ai_committee_local_outcomes: Vec::new(),
            ai_committee_pending_switch: None,
            ai_debate_job: None,
            ai_debate_job_id: 0,
            ai_result_tx,
            ai_result_rx: Some(ai_result_rx),
            pg_store,
            last_pg_equity_snap_unix: 0,
            last_pg_sim_snap_unix: 0,
            last_pg_fills_poll_at: Instant::now() - Duration::from_secs(120),
            seen_fill_keys: HashSet::new(),
            last_fear_greed_value: None,
            live_state_path: config.live_state_path.clone(),
            retry_delay: Duration::from_millis(250),
            pending_cash_carry_spot_unwind: None,
            pair_trade_pending_reconcile: None,
        };

        if let Err(err) = mgr.load_from_disk(&config.live_state_path) {
            warn!(
                path = %config.live_state_path.display(),
                error = %err,
                "Failed loading HL live state from disk; starting with defaults"
            );
        }
        if config.gemini_api_key.is_some()
            && !mgr.simulator.has_ai_committee_lane()
            && mgr
                .simulator
                .ensure_ai_committee_lane(mgr.simulator.config.capital_usd.max(100.0), unix_now_secs())
        {
            mgr.save_sim_state_logged("ensure_ai_committee_lane");
        }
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

    pub fn take_ai_result_rx(&mut self) -> mpsc::UnboundedReceiver<AiCommitteeJobResult> {
        self.ai_result_rx
            .take()
            .expect("ai_result_rx already taken")
    }

    pub(super) fn effective_trading_budget_usd(&self) -> f64 {
        let cap = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd
                .min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };
        if self.strategy_mode == HlStrategyMode::AiCommittee {
            cap * self.ai_committee_budget_scale.clamp(0.0, 1.0)
        } else {
            cap
        }
    }

    pub(super) fn effective_trading_leverage(&self, market_max: u32) -> u32 {
        let cap = if self.strategy_mode == HlStrategyMode::AiCommittee {
            AI_MAX_LEVERAGE
        } else {
            MAX_HL_LEVERAGE
        };
        self.leverage.clamp(1, cap).min(market_max.max(1))
    }

    pub(super) fn effective_calibration_stats(&self) -> AiCalibrationStats {
        let pg = self.pg_store.snapshot_stats();
        if pg.connected && pg.calibration.resolved_count > 0 {
            pg.calibration
        } else {
            compute_local_calibration(&self.ai_committee_local_outcomes)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_switch_event(
        &self,
        event_type: &str,
        from_strategy: &str,
        from_preset: &str,
        from_symbol: &str,
        to_strategy: &str,
        to_preset: &str,
        to_symbol: &str,
        reason: &str,
    ) {
        self.pg_store.enqueue(PgWriteEvent::SwitchEvent(PgSwitchEventRecord {
            event_unix: unix_now_secs(),
            event_type: event_type.to_string(),
            from_strategy: from_strategy.to_string(),
            from_preset: from_preset.to_string(),
            from_symbol: from_symbol.to_string(),
            to_strategy: to_strategy.to_string(),
            to_preset: to_preset.to_string(),
            to_symbol: to_symbol.to_string(),
            reason: reason.to_string(),
            equity_usd: self.last_account.account_value_usd,
        }));
    }

    #[cfg(test)]
    pub(super) fn configure_test_transport(&mut self, client: HyperliquidClient, retry_delay: Duration) {
        self.client = client;
        self.retry_delay = retry_delay;
    }

    pub fn client(&self) -> &HyperliquidClient {
        &self.client
    }

    pub fn update_spot_markets(
        &mut self,
        spot_markets: HashMap<String, HlSpotMarket>,
        spot_px_by_base: HashMap<String, f64>,
    ) {
        self.spot_markets = spot_markets;
        self.spot_px_by_base = spot_px_by_base;
    }

    pub fn update_perp_px_cache(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        self.perp_px_cache = markets
            .iter()
            .filter(|(_, m)| m.mark_px.is_finite() && m.mark_px > 0.0)
            .map(|(k, m)| (k.clone(), m.mark_px))
            .collect();
    }

    pub(super) fn spot_asset_id_for_order_coin(&self, coin: &str) -> Option<u32> {
        self.spot_markets
            .values()
            .find(|s| s.pair_name.eq_ignore_ascii_case(coin))
            .map(|s| s.asset_id)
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
            && matches!(
                self.strategy_mode,
                HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal
            )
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

    fn dashboard_mode(&self) -> &'static str {
        if self.circuit_breaker_tripped {
            "CIRCUIT_BREAKER"
        } else {
            self.mode.label()
        }
    }

    pub fn build_telemetry(&self, config: &HlBotConfig) -> HlLiveTelemetry {
        let preset_name = match self.strategy_mode {
            HlStrategyMode::DynamicMm => mm_preset_spec(&self.preset_id).label,
            HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal => {
                mn_preset_spec(&self.preset_id).2
            }
            HlStrategyMode::CashCarry => "Spot買い + Perpショート (1x〜2x)",
            HlStrategyMode::AiCommittee => match self.ai_committee_sub_plan.as_str() {
                "grid_tight" | "grid_std" | "grid_wide" => hl_preset_spec(&self.preset_id).2,
                "directional_grid" => "方向限定グリッド (Maker)",
                "bb_reversion" => "BB 2.2σ 逆張り",
                "auto_predict" => "7銘柄 相場予測",
                _ => "AI 現金待機 (cash_wait)",
            },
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
            HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid => (
                self.tracked_orders.values().filter(|o| o.is_buy).count(),
                self.tracked_orders.values().filter(|o| !o.is_buy).count(),
            ),
            HlStrategyMode::AutoPredict
                if matches!(
                    self.auto_predict_sub_mode.as_str(),
                    "grid" | "directional_grid"
                ) =>
            (
                self.tracked_orders.values().filter(|o| o.is_buy).count(),
                self.tracked_orders.values().filter(|o| !o.is_buy).count(),
            ),
            HlStrategyMode::AiCommittee
                if matches!(
                    self.ai_committee_sub_plan.as_str(),
                    "grid_tight" | "grid_std" | "grid_wide" | "directional_grid"
                ) || (self.ai_committee_sub_plan == "auto_predict"
                    && matches!(
                        self.auto_predict_sub_mode.as_str(),
                        "grid" | "directional_grid"
                    )) =>
            (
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
        let mn_next_rebal_secs = if matches!(
            self.strategy_mode,
            HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal
        ) && self.mn_last_rebal_unix > 0
        {
            let (rebal_secs, _, _) = mn_preset_spec(&self.preset_id);
            Some(rebal_secs.saturating_sub(unix_now_secs().saturating_sub(self.mn_last_rebal_unix)))
        } else {
            None
        };

        HlLiveTelemetry {
            mode: self.dashboard_mode().to_string(),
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
            grid_placement: self.grid_placement.telemetry(self.ai_enabled, &self.grid_ai_settings),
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
            auto_regime_auto_grid_width: self.auto_regime_auto_grid_width,
            auto_regime_trend_directional_grid: self.auto_regime_trend_directional_grid,
            auto_regime_max_daily_switches: self.auto_regime_max_daily_switches,
            daily_auto_regime_switches: self.daily_auto_regime_switches,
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
            auto_predict_unwind_remaining_secs: if self.auto_predict_sub_mode == "unwinding"
                && self.auto_predict_unwind_started_unix > 0
            {
                Some(AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS.saturating_sub(
                    unix_now_secs().saturating_sub(self.auto_predict_unwind_started_unix),
                ))
            } else {
                None
            },
            spot_balances: self.last_account.spot_balances.clone(),
            spot_non_usdc_value_usd: self.last_account.spot_non_usdc_value_usd,
            is_unified_account: self.last_account.is_unified_account,
            directional_grid_bias: self.directional_grid_bias.map(|b| b.id().to_string()),
            directional_grid_ema168: self.directional_grid_ema168,
            cash_carry_coin: self.cash_carry_coin.clone(),
            cash_carry_spot_qty: self.cash_carry_spot_qty,
            cash_carry_spot_entry_px: self.cash_carry_spot_entry_px,
            cash_carry_perp_entry_px: self.cash_carry_perp_entry_px,
            ai_committee: self.build_ai_committee_telemetry(config),
            ai_activity: self.ai_activity.clone(),
        }
    }

    fn ai_committee_settings<'a>(&'a self, config: &'a HlBotConfig) -> &'a AiCommitteeSettings {
        self.ai_committee_settings_override
            .as_ref()
            .unwrap_or(&config.ai_committee_settings)
    }

    pub(crate) fn apply_ai_preference(
        &mut self,
        config: &HlBotConfig,
        preference: HlAiPreference,
    ) -> Result<(), String> {
        match preference {
            HlAiPreference::MasterEnabled(enabled) => self.set_ai_enabled(config, enabled),
            HlAiPreference::DebateEnabled(enabled) => self.set_ai_debate_enabled(config, enabled),
            HlAiPreference::PlacementSettings(settings) => self.set_grid_ai_settings(config, settings),
        }
    }

    fn ai_debate_disabled_reason(&self) -> Option<&'static str> {
        if !self.ai_enabled {
            Some("AI機能がOFFのため議論は停止中です。")
        } else if !self.ai_debate_enabled {
            Some("AI議論がOFFです。AI設定から議論をONにしてください。")
        } else {
            None
        }
    }

    fn stop_ai_debate(&mut self) {
        if let Some(job) = self.ai_debate_job.take() {
            job.abort();
            self.ai_activity.finish(AiFeature::Debate, AiRunStatus::Stopped, "設定変更により議論を停止しました。");
        }
    }

    fn set_ai_enabled(&mut self, config: &HlBotConfig, enabled: bool) -> Result<(), String> {
        if self.ai_enabled == enabled {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.ai_enabled, enabled);
        if let Err(err) = self.save_to_disk(&config.live_state_path) {
            self.ai_enabled = previous;
            return Err(format!("AI機能の設定を保存できませんでした（{err:#}）"));
        }
        self.disk_save_error_streak = 0;
        if !enabled {
            self.stop_ai_debate();
            self.grid_placement.stop_ai();
            self.ai_activity.finish(AiFeature::Placement, AiRunStatus::Stopped, "AI機能のOFFにより配置案の計算を停止しました。");
        }
        Ok(())
    }

    fn set_ai_debate_enabled(&mut self, config: &HlBotConfig, enabled: bool) -> Result<(), String> {
        if self.ai_debate_enabled == enabled {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.ai_debate_enabled, enabled);
        if let Err(err) = self.save_to_disk(&config.live_state_path) {
            self.ai_debate_enabled = previous;
            return Err(format!("AI議論の設定を保存できませんでした（{err:#}）"));
        }
        self.disk_save_error_streak = 0;
        if !enabled {
            self.stop_ai_debate();
        }
        Ok(())
    }

    fn build_ai_committee_telemetry(&self, config: &HlBotConfig) -> AiCommitteeTelemetry {
        let settings = self.ai_committee_settings(config);
        let now_unix = unix_now_secs();
        let pg_stats = self.pg_store.snapshot_stats();
        let calibration = self.effective_calibration_stats();
        let debate_in_progress = self.ai_debate_job.is_some();
        let next_debate_in_secs = if debate_in_progress {
            Some(0)
        } else if self.ai_debate_disabled_reason().is_none() && config.gemini_api_key.is_some()
            && (self.strategy_mode == HlStrategyMode::AiCommittee
                || self.simulator.has_ai_committee_lane())
        {
            next_ai_debate_due_unix(
                self.ai_committee_last_run_unix,
                self.ai_committee_retry_after_unix,
                settings.debate_interval_secs,
            )
            .map(|due| due.saturating_sub(now_unix))
        } else {
            None
        };
        AiCommitteeTelemetry {
            enabled: self.ai_enabled,
            debate_enabled: self.ai_debate_enabled,
            gemini_configured: config.gemini_api_key.is_some(),
            auto_execute: self.ai_committee_auto_execute,
            debate_in_progress,
            active_sub_plan: self.ai_committee_sub_plan.clone(),
            active_symbol: self.symbol.clone(),
            budget_scale: self.ai_committee_budget_scale,
            pending_switch_plan: self
                .ai_committee_pending_switch
                .as_ref()
                .map(|p| format!("{} ({})", p.target_plan, p.target_symbol)),
            debate_interval_secs: settings.debate_interval_secs,
            settings_overridden: self.ai_committee_settings_override.is_some(),
            next_debate_in_secs,
            last_run_unix: self.ai_committee_last_run_unix,
            total_runs: self.ai_committee_total_runs,
            daily_switches_used: self.ai_committee_daily_switches,
            max_daily_switches: AI_MAX_DAILY_SWITCHES,
            total_estimated_cost_usd: self.ai_committee_total_cost_usd,
            last_error: self.ai_committee_last_error.clone(),
            last_error_unix: self.ai_committee_last_error_unix,
            models: settings.models.clone(),
            thinking: settings.thinking,
            pg_configured: pg_stats.configured,
            pg_connected: pg_stats.connected,
            pg_last_error: pg_stats.last_error,
            pg_dropped_events: pg_stats.dropped_events,
            calibration,
            latest_run: self.ai_committee_latest_run.clone(),
            recent_runs: self.ai_committee_recent_runs.clone(),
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
                    HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal => format!(
                        "12銘柄 (最大{}x)",
                        self.leverage.min(MAX_HL_MN_LEVERAGE)
                    ),
                    HlStrategyMode::AutoPredict => format!(
                        "7銘柄・自動予測 (最大{}x)",
                        self.leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    ),
                    HlStrategyMode::AiCommittee => format!(
                        "4段階 Gemini 議論 (最大{}x)",
                        self.leverage.clamp(1, AI_MAX_LEVERAGE)
                    ),
                    HlStrategyMode::CashCarry => format!(
                        "{} Spot+Perp (最大{}x)",
                        self.symbol,
                        self.leverage.min(MAX_HL_CASH_CARRY_LEVERAGE)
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
                let _sim_changed = self.tick_simulator(now_unix, markets);
                self.save_sim_state_logged("control_or_tick");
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
                grid_placement,
            } => {
                if grid_placement == Some(SimGridPlacementMode::Ai) && !self.ai_enabled {
                    return Err("AI機能をONにしてからAI判断を選んでください。".to_string());
                }
                if grid_placement == Some(SimGridPlacementMode::Ai) && config.gemini_api_key.is_none() {
                    return Err("AI判断を使うには Gemini API の設定が必要です。".to_string());
                }
                let now_unix = unix_now_secs();
                self.simulator
                    .add_lane(
                        &strategy,
                        &symbol,
                        capital_usd,
                        leverage,
                        shields_enabled,
                        custom_name,
                        grid_placement.unwrap_or_default(),
                        now_unix,
                    )
                    .map_err(|e| format!("{e:#}"))?;
                self.refresh_active_candles_if_needed().await;
                let _sim_changed = self.tick_simulator(now_unix, markets);
                self.save_sim_state_logged("control_or_tick");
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
                grid_placement,
            } => {
                let changing_to_ai = grid_placement == Some(SimGridPlacementMode::Ai)
                    && self.simulator.get_lane_spec(&lane_id).is_none_or(|lane| lane.grid_placement != SimGridPlacementMode::Ai);
                if changing_to_ai && !self.ai_enabled {
                    return Err("AI機能をONにしてからAI判断を選んでください。".to_string());
                }
                if changing_to_ai && config.gemini_api_key.is_none() {
                    return Err("AI判断を使うには Gemini API の設定が必要です。".to_string());
                }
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
                        grid_placement,
                        now_unix,
                    )
                    .map_err(|e| format!("{e:#}"))?;
                self.refresh_active_candles_if_needed().await;
                let _sim_changed = self.tick_simulator(now_unix, markets);
                self.save_sim_state_logged("control_or_tick");
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimResetLane { lane_id } => {
                let now_unix = unix_now_secs();
                self.simulator
                    .reset_lane(&lane_id, now_unix)
                    .map_err(|e| format!("{e:#}"))?;
                let _sim_changed = self.tick_simulator(now_unix, markets);
                self.save_sim_state_logged("control_or_tick");
                self.last_sim_save_at = Instant::now();
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimRemoveLane { lane_id } => {
                self.simulator
                    .remove_lane(&lane_id)
                    .map_err(|e| format!("{e:#}"))?;
                self.save_sim_state_logged("control_or_tick");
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
                    let _sim_changed = self.tick_simulator(now_unix, markets);
                }
                self.save_sim_state_logged("control_or_tick");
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
                auto_regime_auto_grid_width,
                auto_regime_trend_directional_grid,
                auto_regime_max_daily_switches,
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
                if let Some(en) = auto_regime_auto_grid_width {
                    self.auto_regime_auto_grid_width = en;
                }
                if let Some(en) = auto_regime_trend_directional_grid {
                    self.auto_regime_trend_directional_grid = en;
                }
                if let Some(max_sw) = auto_regime_max_daily_switches {
                    self.auto_regime_max_daily_switches = max_sw.clamp(1, 10);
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::ResetBreaker => {
                self.circuit_breaker_tripped = false;
                self.circuit_breaker_reason = None;
                self.consecutive_errors = 0;
                self.critical_exec_error_streak = 0;
                self.disk_save_error_streak = 0;
                self.sync_error_streak = 0;
                self.dd_breach_streak = 0;
                // Re-baseline equity & peak so post-withdrawal balance does not re-trip stop-loss breaker
                let _synced = self.sync_account_checked(config, markets, "control_or_tick").await;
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
                let (cancelled, cancel_err) = match self.cancel_all_open_orders(markets).await {
                    Ok(n) => {
                        self.critical_exec_error_streak = 0;
                        (n, None)
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        self.record_critical_exec_error(config, markets, "set_mode_dry_run", &msg)
                            .await;
                        (0, Some(msg))
                    }
                };
                let _synced = self
                    .sync_account_checked(config, markets, "set_mode_dry_run")
                    .await;
                self.last_status_message = Some(match cancel_err {
                    Some(err_msg) => format!(
                        "⚠️ DRY_RUN へ停止しましたが未約定注文の取消に一部失敗しました: {err_msg}"
                    ),
                    None => format!(
                        "DRY_RUN へ停止し、未約定注文 {cancelled} 件をキャンセルしました（保有ポジションがある場合は「全決済＆取消」で決済できます）"
                    ),
                });
                self.persist_live_state_checked(config, markets, "set_mode_dry_run")
                    .await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::CloseAll => {
                self.mode = HlExecutionMode::DryRun;
                let (cancelled, closed) = self
                    .close_all_orders_and_positions(markets)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let _synced = self.sync_account_checked(config, markets, "control_or_tick").await;
                self.last_status_message = Some(format!(
                    "[全決済＆取消完了] 注文 {cancelled}件取消 / ポジション {closed}件決済 → DRY_RUN 停止"
                ));
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::TakeProfit => {
                let _synced = self.sync_account_checked(config, markets, "control_or_tick").await;
                let open_positions = self.last_account.positions.clone();
                if open_positions.is_empty()
                    && self.last_open_orders.is_empty()
                    && self.cash_carry_spot_qty <= 1e-8
                {
                    return Err("現在保有中の建玉がありません".to_string());
                }
                let upnl_before: f64 = open_positions.iter().map(|p| p.unrealized_pnl_usd).sum();
                let was_live = self.mode == HlExecutionMode::Live;
                let now_unix = unix_now_secs();

                let (cancelled, closed) = if was_live
                    && matches!(
                        self.strategy_mode,
                        HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal
                    )
                    && self.signer.is_some()
                {
                    let signer = self.signer.clone().unwrap();
                    let cancelled = self
                        .cancel_all_open_orders(markets)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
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
                    let _synced = self
                        .sync_account_checked(config, markets, "take_profit_mn_resync")
                        .await;
                    if !self.last_account.positions.is_empty() {
                        let (_, rem_closed) = self
                            .close_all_orders_and_positions_checked(
                                config,
                                markets,
                                "take_profit_mn_fallback",
                            )
                            .await;
                        closed_cnt += rem_closed;
                    }
                    (cancelled, closed_cnt)
                } else {
                    self.close_all_orders_and_positions(markets)
                        .await
                        .map_err(|e| format!("{e:#}"))?
                };

                let _synced = self.sync_account_checked(config, markets, "control_or_tick").await;
                if was_live {
                    match self.strategy_mode {
                        HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal => {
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
                        HlStrategyMode::CashCarry => {
                            self.cash_carry_coin = None;
                            self.cash_carry_spot_base_token = None;
                            self.cash_carry_spot_qty = 0.0;
                            self.cash_carry_spot_entry_px = 0.0;
                            self.cash_carry_perp_entry_px = 0.0;
                            self.cash_carry_entry_unix = 0;
                            self.cash_carry_low_fr_since_unix = None;
                            self.pending_cash_carry_spot_unwind = None;
                            self.trend_last_exit_unix = now_unix;
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] {closed}件決済 (目安 {:+.2}$) → 冷却後に次回FR機会待機 (LIVE継続)",
                                upnl_before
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
                            self.pair_trade_pending_reconcile = None;
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] {closed}件決済 (目安 {:+.2}$) → 冷却後に次回チャンス待機 (LIVE継続)",
                                upnl_before
                            ));
                        }
                        HlStrategyMode::AutoPredict => {
                            self.auto_predict_sub_mode = "cash".to_string();
                            self.auto_predict_active_coin.clear();
                            self.auto_predict_grid_half_pct = 0.0;
                            self.auto_predict_last_switch_unix = now_unix;
                            self.auto_predict_unwind_started_unix = 0;
                            self.auto_predict_unwind_order_oid = None;
                            self.auto_predict_unwind_order_px = 0.0;
                            self.directional_grid_bias = None;
                            self.directional_grid_ema168 = None;
                            self.trend_peak_px = 0.0;
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.grid_out_of_range_since_unix = None;
                            self.tracked_orders.clear();
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] 注文 {cancelled}件取消 / {closed}件決済 (目安 {:+.2}$) → 現金待機・冷却後に次回予測 (LIVE継続)",
                                upnl_before
                            ));
                        }
                        HlStrategyMode::AiCommittee => {
                            self.ai_committee_sub_plan = "cash_wait".to_string();
                            self.ai_committee_budget_scale = 1.0;
                            self.ai_committee_pending_switch = None;
                            self.ai_committee_last_switch_unix = now_unix;
                            self.auto_predict_sub_mode = "cash".to_string();
                            self.auto_predict_active_coin.clear();
                            self.auto_predict_grid_half_pct = 0.0;
                            self.auto_predict_unwind_started_unix = 0;
                            self.auto_predict_unwind_order_oid = None;
                            self.auto_predict_unwind_order_px = 0.0;
                            self.directional_grid_bias = None;
                            self.directional_grid_ema168 = None;
                            self.trend_peak_px = 0.0;
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.grid_out_of_range_since_unix = None;
                            self.tracked_orders.clear();
                            self.last_status_message = Some(format!(
                                "[手動利益確定完了] 注文 {cancelled}件取消 / {closed}件決済 (目安 {:+.2}$) → AI 現金待機 (cash_wait / LIVE継続)",
                                upnl_before
                            ));
                        }
                        HlStrategyMode::Grid
                        | HlStrategyMode::DirectionalGrid
                        | HlStrategyMode::DynamicMm
                        | HlStrategyMode::Funding => {
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.grid_out_of_range_since_unix = None;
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateAiCommittee {
                auto_execute,
                settings,
                reset_settings,
            } => {
                let next_override = match (settings, reset_settings) {
                    (Some(_), true) => {
                        return Err("AI 設定の保存と初期値への復元は別々に実行してください。".to_string());
                    }
                    (Some(settings), false) => Some(settings.validated()?),
                    (None, true) => None,
                    (None, false) => self.ai_committee_settings_override.clone(),
                };
                let previous =
                    std::mem::replace(&mut self.ai_committee_settings_override, next_override);
                let previous_auto_execute = self.ai_committee_auto_execute;
                if let Some(enabled) = auto_execute {
                    self.ai_committee_auto_execute = enabled;
                }
                if let Err(err) = self.save_to_disk(&config.live_state_path) {
                    self.ai_committee_settings_override = previous;
                    self.ai_committee_auto_execute = previous_auto_execute;
                    return Err(format!("AI 議論の設定を保存できませんでした（{err:#}）"));
                }
                self.disk_save_error_streak = 0;
                self.last_status_message = Some(format!(
                    "AI 議論の設定を保存しました（{}）",
                    if self.ai_committee_auto_execute {
                        "自動切替 ON"
                    } else {
                        "提案と記録"
                    }
                ));
                Ok(self.build_telemetry(config))
            }
            HlControlAction::RunAiCommitteeNow => {
                self.trigger_ai_committee_debate(config, markets, true)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                self.persist_live_state_checked(config, markets, "run_ai_committee_now")
                    .await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::AiPreference(preference) => {
                self.apply_ai_preference(config, preference)?;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::UpdateGridPlacement(mode) => {
                self.update_grid_placement(config, mode)?;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SwitchAndStartLive {
                strategy_mode,
                preset_id,
                symbol,
                leverage,
                budget_usd,
                ai_committee_auto_execute,
            } => {
                let req = LiveSwitchRequest {
                    note: format!("管理画面 1クリック実弾切替 -> {strategy_mode}"),
                    strategy_mode,
                    preset_id,
                    symbol,
                    leverage,
                    budget_usd,
                    ai_committee_auto_execute,
                    switch_source: "manual_live_switch",
                };
                self.switch_and_start_live(config, markets, req).await?;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::SimApplyToLive {
                lane_id,
                budget_usd,
                ai_committee_auto_execute,
                expected_live_target,
                expected_current_mode,
            } => {
                if expected_current_mode.is_some_and(|mode| mode != self.dashboard_mode()) {
                    return Err("本番モードが変わりました。最新の状態を確認してから再度実行してください。".to_string());
                }
                let spec = self
                    .simulator
                    .get_lane_spec(&lane_id)
                    .ok_or_else(|| format!("指定された仮想レーン ({lane_id}) が見つかりません"))?;
                let target = spec.live_target();
                if expected_live_target.is_some_and(|expected| expected != target) {
                    return Err("仮想レーンの設定が変わりました。設定を確認してから再度実行してください。".to_string());
                }
                let req = LiveSwitchRequest {
                    note: format!("シミュレーター実弾適用: {}", spec.display_name()),
                    strategy_mode: target.strategy_mode,
                    preset_id: Some(target.preset_id),
                    symbol: Some(target.symbol),
                    leverage: Some(spec.leverage),
                    budget_usd: Some(budget_usd.unwrap_or(spec.capital_usd)),
                    ai_committee_auto_execute,
                    switch_source: "sim_apply_to_live",
                };
                self.switch_and_start_live(config, markets, req).await?;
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
                        "OFF"
                    },
                    self.auto_best_config.min_elapsed_hours,
                    self.auto_best_config.min_fills,
                    self.auto_best_config.min_score_advantage_pct,
                    self.auto_best_config.cooldown_hours,
                    self.auto_best_config.max_leverage
                ));
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
                Ok(self.build_telemetry(config))
            }
            HlControlAction::ApplyAutoBestNow => {
                if !self.auto_best_config.enabled {
                    return Err("自動ベストはOFFです".to_string());
                }
                let now_unix = unix_now_secs();
                self.refresh_auto_best_eval(now_unix, markets);
                let Some(cand) = self.last_auto_best_eval.best_candidate.clone() else {
                    return Err(format!(
                        "現在適用できるベスト候補がありません: {}",
                        self.last_auto_best_eval.reason
                    ));
                };
                if self.last_auto_best_eval.is_same_as_current {
                    return Err("すでに現在の1位プランで運用中です".to_string());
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
                self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
                self.save_sim_state_logged("control_or_tick");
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

        self.refresh_grid_advice(now_unix, config, markets).await;
        let sim_changed = self.tick_simulator(now_unix, markets);
        if sim_changed || self.last_sim_save_at.elapsed() >= Duration::from_secs(60) {
            self.save_sim_state_logged("control_or_tick");
            self.last_sim_save_at = Instant::now();
        }
        self.refresh_auto_best_eval(now_unix, markets);
        self.emit_pg_periodic_snapshots(now_unix, config, markets).await;

        if self.ai_debate_disabled_reason().is_none() && (self.strategy_mode == HlStrategyMode::AiCommittee
            || self.simulator.has_ai_committee_lane())
            && config.gemini_api_key.is_some()
            && self.ai_debate_job.is_none()
            && next_ai_debate_due_unix(
                self.ai_committee_last_run_unix,
                self.ai_committee_retry_after_unix,
                self.ai_committee_settings(config).debate_interval_secs,
            )
            .is_none_or(|due| now_unix >= due)
        {
            if let Err(err) = self.trigger_ai_committee_debate(config, markets, false).await {
                warn!(error = %err, "Scheduled AI committee debate launch skipped");
            }
        }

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

        if !self.sync_account_checked(config, markets, "on_tick_sync").await {
            return;
        }

        if self.mode != HlExecutionMode::Live || self.circuit_breaker_tripped {
            self.refresh_dry_run_preview(markets);
            return;
        }

        // Complete seamless LIVE auto-resume after container/PC restart (preserving existing exchange orders!)
        if self.pending_auto_resume {
            self.pending_auto_resume = false;
            let needs_grid_init = matches!(
                self.strategy_mode,
                HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid
            ) && (self.grid_lower_usd.is_none()
                || self.grid_upper_usd.is_none()
                || (self.tracked_orders.is_empty() && self.last_open_orders.is_empty()));
            if needs_grid_init {
                if let Err(err) = self.start_live_strategy(config, markets).await {
                    warn!(error = %err, "Auto-resume start_live_strategy failed; falling back to DRY_RUN");
                    self.mode = HlExecutionMode::DryRun;
                    self.last_status_message = Some(format!(
                        "[自動LIVE復帰失敗 → DRY_RUN] {err:#}"
                    ));
                    self.persist_live_state_checked(config, markets, "control_or_tick").await;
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
            self.persist_live_state_checked(config, markets, "control_or_tick").await;
        }

        let equity = self.last_account.account_value_usd;
        // Self-heal stale peak_equity_usd (e.g. after external withdrawal or prior unified-account upgrade)
        // when no fills or open positions have occurred yet.
        if self.live_fills_count == 0
            && self.last_account.positions.is_empty()
            && self.cash_carry_spot_qty <= 1e-8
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
            HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid => {
                self.tick_live_grid(config, markets).await
            }
            HlStrategyMode::DynamicMm => self.tick_live_dynamic_mm(config, markets).await,
            HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal => {
                self.tick_live_market_neutral(config, markets).await
            }
            HlStrategyMode::MacroTrend => self.tick_live_macro_trend(config, markets).await,
            HlStrategyMode::WickCatcher => self.tick_live_wick_catcher(config, markets).await,
            HlStrategyMode::DipBuyer => self.tick_live_dip_buyer(config, markets).await,
            HlStrategyMode::BbReversion => self.tick_live_bb_reversion(config, markets).await,
            HlStrategyMode::PairTrade => self.tick_live_pair_trade(config, markets).await,
            HlStrategyMode::AutoPredict => self.tick_live_auto_predict(config, markets).await,
            HlStrategyMode::AiCommittee => self.tick_live_ai_committee(config, markets).await,
            HlStrategyMode::Funding => self.tick_live_funding(config, markets).await,
            HlStrategyMode::CashCarry => self.tick_live_cash_carry(config, markets).await,
            HlStrategyMode::Trend => self.tick_live_trend(config, markets).await,
        };
        if res.is_ok() {
            self.apply_requested_grid_placement(config, markets).await;
        }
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

    pub(super) fn reset_strategy_runtime_fields(&mut self) {
        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.grid_out_of_range_since_unix = None;
        self.mm_bid_order = None;
        self.mm_ask_order = None;
        self.mn_last_rebal_unix = 0;
        self.mn_basket_base_equity_usd = 0.0;
        self.mn_basket_peak_pnl_pct = 0.0;
        self.mn_locked_until_rebal_unix = 0;
        self.trend_peak_px = 0.0;
        self.trend_last_exit_unix = 0;
        self.strategy_entry_unix = 0;
        self.auto_predict_sub_mode = "cash".to_string();
        self.auto_predict_active_coin.clear();
        self.auto_predict_grid_half_pct = 0.0;
        self.auto_predict_last_switch_unix = 0;
        self.auto_predict_unwind_started_unix = 0;
        self.auto_predict_unwind_order_oid = None;
        self.auto_predict_unwind_order_px = 0.0;
        self.directional_grid_bias = None;
        self.directional_grid_ema168 = None;
        self.cash_carry_coin = None;
        self.cash_carry_spot_base_token = None;
        self.cash_carry_spot_qty = 0.0;
        self.cash_carry_spot_entry_px = 0.0;
        self.cash_carry_perp_entry_px = 0.0;
        self.cash_carry_entry_unix = 0;
        self.cash_carry_low_fr_since_unix = None;
        self.pending_cash_carry_spot_unwind = None;
        self.pair_trade_pending_reconcile = None;
        self.ai_committee_pending_switch = None;
        self.ai_committee_sub_plan = "cash_wait".to_string();
        self.ai_committee_budget_scale = 1.0;
    }

    async fn switch_and_start_live(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        req: LiveSwitchRequest,
    ) -> Result<(), String> {
        if self.signer.is_none() {
            return Err(
                ".env.hl に HL_PRIVATE_KEY (取引専用 API Wallet 推奨) を設定してから本番開始してください"
                    .to_string(),
            );
        }
        if self.circuit_breaker_tripped {
            return Err(format!(
                "サーキットブレーカー停止中のため LIVE 化できません: {}",
                self.circuit_breaker_reason.as_deref().unwrap_or("上限到達")
            ));
        }
        let next_mode = HlStrategyMode::from_str_loose(&req.strategy_mode);
        if next_mode == HlStrategyMode::AiCommittee {
            if let Some(reason) = self.ai_debate_disabled_reason() {
                return Err(reason.to_string());
            }
        }
        if next_mode == HlStrategyMode::AiCommittee && config.gemini_api_key.is_none() {
            return Err(
                "GEMINI_API_KEY が未設定のため 🧠 AI 議論・自動切替モードを LIVE 開始できません。.env.hl に GEMINI_API_KEY を設定してください"
                    .to_string(),
            );
        }
        let next_budget = if let Some(b) = req.budget_usd {
            if !b.is_finite() || !(10.0..=100_000.0).contains(&b) {
                return Err("運用予算は $10 〜 $100,000 の範囲で指定してください".to_string());
            }
            b
        } else {
            self.budget_usd
        };
        let raw_lev = req.leverage.unwrap_or(self.leverage);
        if !(1..=MAX_HL_LEVERAGE).contains(&raw_lev) {
            return Err(format!(
                "レバレッジは 1x 〜 {}x の範囲で指定してください",
                MAX_HL_LEVERAGE
            ));
        }
        let safe_lev = raw_lev.clamp(1, next_mode.live_leverage_limit());
        let next_symbol = if let Some(ref sym) = req.symbol {
            let s = sym.trim().to_ascii_uppercase();
            if MONITORED_HL_COINS.contains(&s.as_str()) {
                s
            } else {
                return Err(format!("未対応の銘柄: {sym}"));
            }
        } else {
            self.symbol.clone()
        };
        let next_preset = normalize_hl_preset_id(
            req.preset_id.as_deref().unwrap_or(&self.preset_id),
            next_mode,
        );
        if next_mode == HlStrategyMode::CashCarry
            && !CASH_CARRY_ELIGIBLE_COINS.contains(&next_symbol.as_str())
        {
            return Err(
                "Cash & Carry は Hyperliquid Spot 対応銘柄のみ利用できます (HYPE / BTC / ETH / SOL)"
                    .to_string(),
            );
        }
        if !matches!(
            next_mode,
            HlStrategyMode::MarketNeutral
                | HlStrategyMode::ShortTermReversal
                | HlStrategyMode::AutoPredict
                | HlStrategyMode::AiCommittee
        ) && !markets.contains_key(&next_symbol)
        {
            return Err(format!(
                "{next_symbol} の Hyperliquid マーケットデータを取得待ちです"
            ));
        }

        let prev_strategy = self.strategy_mode.id().to_string();
        let prev_preset = self.preset_id.clone();
        let prev_symbol = self.symbol.clone();
        let was_live = self.mode == HlExecutionMode::Live;

        if was_live {
            if let Err(err) = self.close_all_orders_and_positions(markets).await {
                let msg = format!("{err:#}");
                self.record_critical_exec_error(config, markets, req.switch_source, &msg)
                    .await;
                return Err(format!(
                    "既存建玉の決済・注文取消に失敗したため実弾切替を中断しました: {msg}"
                ));
            }
            self.critical_exec_error_streak = 0;
            let synced = self
                .sync_account_checked(config, markets, req.switch_source)
                .await;
            if !synced
                || self.last_account.positions.iter().any(|p| p.szi.abs() > 1e-8)
                || self.cash_carry_spot_qty > 1e-8
            {
                return Err(
                    "決済後の口座同期失敗または建玉が残留しているため実弾切替を中断しました"
                        .to_string(),
                );
            }
        }

        self.strategy_mode = next_mode;
        self.preset_id = next_preset;
        self.symbol = next_symbol;
        self.leverage = safe_lev;
        self.budget_usd = next_budget;
        if let Some(ae) = req.ai_committee_auto_execute {
            self.ai_committee_auto_execute = ae;
        }
        self.auto_entered_mn = false;
        self.last_auto_evacuate_unix = 0;
        self.last_auto_evacuate_reason = None;
        self.reset_strategy_runtime_fields();

        if let Err(err) = self.start_live_strategy(config, markets).await {
            self.mode = HlExecutionMode::DryRun;
            let msg = format!(
                "[実弾開始失敗 → DRY_RUN] {} への切替失敗: {err:#}",
                self.strategy_mode.label()
            );
            self.last_status_message = Some(msg.clone());
            self.persist_live_state_checked(config, markets, "switch_and_start_live_err")
                .await;
            return Err(msg);
        }

        self.record_switch_event(
            req.switch_source,
            &prev_strategy,
            &prev_preset,
            &prev_symbol,
            self.strategy_mode.id(),
            &self.preset_id,
            &self.symbol,
            &req.note,
        );
        self.persist_live_state_checked(config, markets, "switch_and_start_live")
            .await;
        Ok(())
    }

}

pub(super) fn next_ai_debate_due_unix(
    last_run_unix: u64,
    retry_after_unix: u64,
    interval_secs: u64,
) -> Option<u64> {
    if retry_after_unix > 0 {
        Some(retry_after_unix)
    } else if last_run_unix > 0 {
        Some(last_run_unix.saturating_add(interval_secs))
    } else {
        None
    }
}
