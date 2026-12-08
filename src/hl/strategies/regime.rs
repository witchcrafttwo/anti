use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::{
    client::HlCandle,
    config::{HlStrategyMode, MAX_HL_LEVERAGE, MAX_HL_MN_LEVERAGE, MONITORED_HL_COINS},
};

// =========================================================================
// Feature 1: Crash-Buy-Pause Shield (急落時の新規買い自動一時停止ガード)
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrashShieldConfig {
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    /// Symmetric upward squeeze sell-pause guard (pauses new SELLs on sharp V-rebounds when flat/short).
    #[serde(default = "default_true_bool")]
    pub squeeze_enabled: bool,
    #[serde(default = "default_btc_15m_pct")]
    pub btc_drop_15m_pct: f64,
    #[serde(default = "default_coin_15m_pct")]
    pub coin_drop_15m_pct: f64,
    #[serde(default = "default_coin_1h_pct")]
    pub coin_drop_1h_pct: f64,
    #[serde(default = "default_coin_4h_pct")]
    pub coin_drop_4h_pct: f64,
    #[serde(default = "default_hold_secs")]
    pub hold_secs: u64,
}

fn default_true_bool() -> bool {
    true
}
fn default_btc_15m_pct() -> f64 {
    1.2
}
fn default_coin_15m_pct() -> f64 {
    1.5
}
fn default_coin_1h_pct() -> f64 {
    2.5
}
fn default_coin_4h_pct() -> f64 {
    4.0
}
fn default_hold_secs() -> u64 {
    1800
}

impl Default for CrashShieldConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            squeeze_enabled: true,
            btc_drop_15m_pct: default_btc_15m_pct(),
            coin_drop_15m_pct: default_coin_15m_pct(),
            coin_drop_1h_pct: default_coin_1h_pct(),
            coin_drop_4h_pct: default_coin_4h_pct(),
            hold_secs: default_hold_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CrashShieldEval {
    pub active: bool,
    pub active_until_unix: u64,
    pub reason: Option<String>,
    pub squeeze_active: bool,
    pub squeeze_until_unix: u64,
    pub squeeze_reason: Option<String>,
    pub btc_chg_15m_pct: f64,
    pub coin_chg_15m_pct: f64,
    pub coin_chg_1h_pct: f64,
    pub coin_chg_4h_pct: f64,
    pub broad_drop_count: usize,
    pub broad_rally_count: usize,
}

/// Computes percentage price change over `window_secs` from a timestamped ring buffer.
/// Requires an anchor sample at least `min_age_secs` old to avoid spurious ticks on startup.
pub fn pct_change_over_window(
    ring: &VecDeque<(u64, f64)>,
    now_unix: u64,
    window_secs: u64,
    min_age_secs: u64,
) -> Option<f64> {
    let &(latest_ts, latest_px) = ring.back()?;
    if !latest_px.is_finite() || latest_px <= 0.0 || now_unix.saturating_sub(latest_ts) > 120 {
        return None;
    }
    let target_ts = latest_ts.saturating_sub(window_secs);
    let mut best: Option<(u64, f64)> = None;
    for &(ts, px) in ring {
        if !px.is_finite() || px <= 0.0 {
            continue;
        }
        let age = latest_ts.saturating_sub(ts);
        if age < min_age_secs || age > window_secs.saturating_mul(2) {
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

fn candle_change_pct(candles: &[HlCandle], lookback_hours: usize, current_px: f64) -> Option<f64> {
    if candles.len() < lookback_hours + 2 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let comp = &candles[..candles.len() - 1];
    let idx = comp.len().checked_sub(lookback_hours)?;
    let old_px = comp[idx].close;
    if !old_px.is_finite() || old_px <= 0.0 {
        return None;
    }
    Some(((current_px - old_px) / old_px) * 100.0)
}

/// Evaluates both downward Crash-Buy-Pause Shield and upward Squeeze-Sell-Pause Shield.
/// Calibrated on 30-day Hyperliquid crash data + 3.6-day range data + live V-rebound squeeze data.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_crash_shield(
    cfg: &CrashShieldConfig,
    now_unix: u64,
    active_coin: &str,
    current_px: f64,
    price_history: &HashMap<String, VecDeque<(u64, f64)>>,
    active_candles_1h: Option<&[HlCandle]>,
    currently_active: bool,
    current_until_unix: u64,
    currently_squeeze_active: bool,
    current_squeeze_until_unix: u64,
) -> CrashShieldEval {
    let btc_chg_15m = price_history
        .get("BTC")
        .and_then(|r| pct_change_over_window(r, now_unix, 900, 180))
        .unwrap_or(0.0);
    let coin_chg_15m = price_history
        .get(active_coin)
        .and_then(|r| pct_change_over_window(r, now_unix, 900, 180))
        .unwrap_or(0.0);
    let coin_chg_1h_ring = price_history
        .get(active_coin)
        .and_then(|r| pct_change_over_window(r, now_unix, 3600, 1500));
    let coin_chg_1h = coin_chg_1h_ring
        .or_else(|| active_candles_1h.and_then(|c| candle_change_pct(c, 1, current_px)))
        .unwrap_or(0.0);
    let coin_chg_4h = active_candles_1h
        .and_then(|c| candle_change_pct(c, 4, current_px))
        .unwrap_or(0.0);

    let mut broad_drop_count = 0usize;
    let mut broad_rally_count = 0usize;
    for &c in MONITORED_HL_COINS {
        if let Some(chg) = price_history
            .get(c)
            .and_then(|r| pct_change_over_window(r, now_unix, 900, 180))
        {
            if chg <= -1.0 {
                broad_drop_count += 1;
            } else if chg >= 1.0 {
                broad_rally_count += 1;
            }
        }
    }

    // 1. Downward Crash Shield (buy pause when flat/long)
    let mut drop_trigger: Option<String> = None;
    if btc_chg_15m <= -cfg.btc_drop_15m_pct {
        drop_trigger = Some(format!("BTC 15分急落 ({btc_chg_15m:+.2}%)"));
    } else if coin_chg_15m <= -cfg.coin_drop_15m_pct {
        drop_trigger = Some(format!("{active_coin} 15分急落 ({coin_chg_15m:+.2}%)"));
    } else if coin_chg_1h <= -cfg.coin_drop_1h_pct {
        drop_trigger = Some(format!("{active_coin} 1時間下落 ({coin_chg_1h:+.2}%)"));
    } else if coin_chg_4h <= -cfg.coin_drop_4h_pct && coin_chg_1h <= -0.5 {
        drop_trigger = Some(format!(
            "{active_coin} 4時間続落 ({coin_chg_4h:+.2}% / 1h {coin_chg_1h:+.2}%)"
        ));
    } else if broad_drop_count >= 5 {
        drop_trigger = Some(format!("全面安 {broad_drop_count}/7 銘柄 (-1.0%超/15分)"));
    }

    let (active, active_until_unix, reason) = if let Some(r) = drop_trigger {
        (
            true,
            current_until_unix.max(now_unix.saturating_add(cfg.hold_secs.max(300))),
            Some(r),
        )
    } else if currently_active {
        let stabilized = btc_chg_15m >= -0.3 && coin_chg_15m >= -0.3 && coin_chg_1h >= -1.0;
        if now_unix < current_until_unix {
            let rem_min = current_until_unix.saturating_sub(now_unix).div_ceil(60);
            (
                true,
                current_until_unix,
                Some(format!("急落後クールダウン中 (残り約{rem_min}分)")),
            )
        } else if !stabilized {
            (
                true,
                current_until_unix,
                Some(format!(
                    "下げ止まり確認待ち (BTC15m {btc_chg_15m:+.2}% / {active_coin}1h {coin_chg_1h:+.2}%)"
                )),
            )
        } else {
            (false, 0, None)
        }
    } else {
        (false, 0, None)
    };

    // 2. Upward Squeeze Shield (sell pause when flat/short on V-bottom short squeezes)
    let mut rally_trigger: Option<String> = None;
    if btc_chg_15m >= cfg.btc_drop_15m_pct {
        rally_trigger = Some(format!("BTC 15分急騰 ({btc_chg_15m:+.2}%)"));
    } else if coin_chg_15m >= cfg.coin_drop_15m_pct {
        rally_trigger = Some(format!("{active_coin} 15分急騰 ({coin_chg_15m:+.2}%)"));
    } else if coin_chg_1h >= cfg.coin_drop_1h_pct {
        rally_trigger = Some(format!("{active_coin} 1時間急反発 ({coin_chg_1h:+.2}%)"));
    } else if coin_chg_4h >= cfg.coin_drop_4h_pct && coin_chg_1h >= 0.5 {
        rally_trigger = Some(format!(
            "{active_coin} 4時間続伸 ({coin_chg_4h:+.2}% / 1h {coin_chg_1h:+.2}%)"
        ));
    } else if broad_rally_count >= 5 {
        rally_trigger = Some(format!("全面高 {broad_rally_count}/7 銘柄 (+1.0%超/15分)"));
    }

    let (squeeze_active, squeeze_until_unix, squeeze_reason) = if let Some(r) = rally_trigger {
        (
            true,
            current_squeeze_until_unix.max(now_unix.saturating_add(cfg.hold_secs.max(300))),
            Some(r),
        )
    } else if currently_squeeze_active {
        let cooled = btc_chg_15m <= 0.3 && coin_chg_15m <= 0.3 && coin_chg_1h <= 1.0;
        if now_unix < current_squeeze_until_unix {
            let rem_min = current_squeeze_until_unix.saturating_sub(now_unix).div_ceil(60);
            (
                true,
                current_squeeze_until_unix,
                Some(format!("急騰後クールダウン中 (残り約{rem_min}分)")),
            )
        } else if !cooled {
            (
                true,
                current_squeeze_until_unix,
                Some(format!(
                    "急反発の一服確認待ち (BTC15m {btc_chg_15m:+.2}% / {active_coin}1h {coin_chg_1h:+.2}%)"
                )),
            )
        } else {
            (false, 0, None)
        }
    } else {
        (false, 0, None)
    };

    CrashShieldEval {
        active,
        active_until_unix,
        reason,
        squeeze_active,
        squeeze_until_unix,
        squeeze_reason,
        btc_chg_15m_pct: btc_chg_15m,
        coin_chg_15m_pct: coin_chg_15m,
        coin_chg_1h_pct: coin_chg_1h,
        coin_chg_4h_pct: coin_chg_4h,
        broad_drop_count,
        broad_rally_count,
    }
}

// =========================================================================
// Feature 3: Market Regime Detector & Auto-Switch Advisor (レジーム自動切替)
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketRegime {
    Range,
    VolatileCrash,
    SustainedTrend,
}

impl MarketRegime {
    pub fn id(self) -> &'static str {
        match self {
            Self::Range => "RANGE",
            Self::VolatileCrash => "VOLATILE_CRASH",
            Self::SustainedTrend => "SUSTAINED_TREND",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Range => "レンジ安定 (グリッド向き)",
            Self::VolatileCrash => "急変・暴落/急騰警戒 (防御 MM 向き)",
            Self::SustainedTrend => "持続トレンド相場 (MN / 防御 MM 向き)",
        }
    }
}

pub const GRID_WIDTH_SWITCH_COOLDOWN_SECS: u64 = 4 * 3600;
pub const GRID_WIDTH_ATR_LOW_PCT: f64 = 1.0;
pub const GRID_WIDTH_ATR_HIGH_PCT: f64 = 2.0;
pub const GRID_WIDTH_ATR_DEADBAND_PCT: f64 = 0.15;
pub const DEFAULT_AUTO_REGIME_MAX_DAILY_SWITCHES: u32 = 2;

/// Selects a grid width preset (`grid_tight`, `grid_std`, `grid_wide`) from 1h ATR%
/// with hysteresis (`GRID_WIDTH_ATR_DEADBAND_PCT`) when transitioning from an active preset.
pub fn select_atr_grid_preset(
    atr_14_pct: Option<f64>,
    current_preset: Option<&str>,
) -> &'static str {
    let fallback = match current_preset.map(|s| s.trim()) {
        Some("grid_tight") => "grid_tight",
        Some("grid_wide") => "grid_wide",
        _ => "grid_std",
    };
    let Some(atr) = atr_14_pct.filter(|v| v.is_finite() && *v > 0.0) else {
        return fallback;
    };
    let Some(cur) = current_preset.map(|s| s.trim()) else {
        if atr < GRID_WIDTH_ATR_LOW_PCT {
            return "grid_tight";
        }
        if atr > GRID_WIDTH_ATR_HIGH_PCT {
            return "grid_wide";
        }
        return "grid_std";
    };
    match cur {
        "grid_tight" => {
            if atr >= GRID_WIDTH_ATR_HIGH_PCT + GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_wide"
            } else if atr >= GRID_WIDTH_ATR_LOW_PCT + GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_std"
            } else {
                "grid_tight"
            }
        }
        "grid_wide" => {
            if atr <= GRID_WIDTH_ATR_LOW_PCT - GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_tight"
            } else if atr <= GRID_WIDTH_ATR_HIGH_PCT - GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_std"
            } else {
                "grid_wide"
            }
        }
        _ => {
            if atr <= GRID_WIDTH_ATR_LOW_PCT - GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_tight"
            } else if atr >= GRID_WIDTH_ATR_HIGH_PCT + GRID_WIDTH_ATR_DEADBAND_PCT {
                "grid_wide"
            } else {
                "grid_std"
            }
        }
    }
}

/// Evaluates whether the active Grid preset should change based on 1h ATR% and a 4h cooldown.
pub fn decide_auto_grid_width_switch(
    current_preset: &str,
    atr_14_pct: Option<f64>,
    elapsed_since_last_width_switch_secs: Option<u64>,
) -> Option<&'static str> {
    if elapsed_since_last_width_switch_secs.is_some_and(|e| e < GRID_WIDTH_SWITCH_COOLDOWN_SECS) {
        return None;
    }
    let next = select_atr_grid_preset(atr_14_pct, Some(current_preset));
    if next != current_preset {
        Some(next)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolatileAction {
    PauseOnly,
    #[default]
    MmDefensive,
    DirectionalGrid,
    MarketNeutral,
    CloseAndWait,
}

impl VolatileAction {
    pub fn id(self) -> &'static str {
        match self {
            Self::PauseOnly => "pause_only",
            Self::MmDefensive => "mm_defensive",
            Self::DirectionalGrid => "directional_grid",
            Self::MarketNeutral => "market_neutral",
            Self::CloseAndWait => "close_and_wait",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PauseOnly => "片側停止のみ (現行戦略維持)",
            Self::MmDefensive => "防御 MM へ移行 (推奨)",
            Self::DirectionalGrid => "方向限定グリッド (EMA168順方向のみ) へ移行",
            Self::MarketNeutral => "マーケットニュートラル (12銘柄) へ移行",
            Self::CloseAndWait => "全決済して USDC 退避 (一時停止)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::PauseOnly => "片側停止のみ",
            Self::MmDefensive => "防御MM",
            Self::DirectionalGrid => "方向限定グリッド",
            Self::MarketNeutral => "MN 12銘柄",
            Self::CloseAndWait => "USDC退避",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "pause_only" | "pause" | "stay" | "keep" => Self::PauseOnly,
            "directional_grid" | "dir_grid" | "biased_grid" => Self::DirectionalGrid,
            "market_neutral" | "mn" | "mn_24h" => Self::MarketNeutral,
            "close_and_wait" | "close" | "usdc" | "evacuate" | "stop" => Self::CloseAndWait,
            _ => Self::MmDefensive,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeReturnAction {
    #[default]
    GridStd,
    StayCurrent,
}

impl RangeReturnAction {
    pub fn id(self) -> &'static str {
        match self {
            Self::GridStd => "grid_std",
            Self::StayCurrent => "stay_current",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GridStd => "標準グリッド (±7%) に戻す",
            Self::StayCurrent => "そのまま維持 (自動で戻さない)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::GridStd => "標準グリッド復帰",
            Self::StayCurrent => "そのまま維持",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "stay_current" | "stay" | "keep" | "none" => Self::StayCurrent,
            _ => Self::GridStd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegimeSwitchDecision {
    NoChange,
    SwitchToGrid { preset_id: &'static str },
    AdjustGridWidth { preset_id: &'static str },
    SwitchToDirectionalGrid,
    SwitchToMmDefensive,
    SwitchToMarketNeutral { from_volatile: bool },
    EvacuateToUsdc,
}

#[derive(Debug, Clone, Copy)]
pub struct AutoRegimeDecisionInput<'a> {
    pub current_strategy: HlStrategyMode,
    pub current_preset: &'a str,
    pub regime: MarketRegime,
    pub volatile_action: VolatileAction,
    pub range_return_action: RangeReturnAction,
    pub allow_mn: bool,
    pub auto_entered_mn: bool,
    pub mn_feasible: bool,
    pub elapsed_since_last_switch_secs: Option<u64>,
    pub trend_to_directional_grid: bool,
    pub auto_grid_width: bool,
    pub atr_14_pct: Option<f64>,
    pub elapsed_since_last_grid_width_switch_secs: Option<u64>,
    pub daily_switches_used: u32,
    pub max_daily_switches: u32,
}

pub fn decide_auto_regime_switch_with_opts(
    input: &AutoRegimeDecisionInput<'_>,
) -> RegimeSwitchDecision {
    if !matches!(
        input.current_strategy,
        HlStrategyMode::Grid
            | HlStrategyMode::DirectionalGrid
            | HlStrategyMode::DynamicMm
            | HlStrategyMode::MarketNeutral
    ) {
        return RegimeSwitchDecision::NoChange;
    }

    let daily_cap_hit =
        input.max_daily_switches > 0 && input.daily_switches_used >= input.max_daily_switches;

    // MarketNeutral is already dollar-neutral: never disturb on VolatileCrash or SustainedTrend.
    // On Range, only return to Grid if user opted into GridStd AND MN was auto-entered or allow_mn is enabled.
    if input.current_strategy == HlStrategyMode::MarketNeutral {
        if input.regime != MarketRegime::Range
            || input.range_return_action != RangeReturnAction::GridStd
            || daily_cap_hit
        {
            return RegimeSwitchDecision::NoChange;
        }
        if !input.allow_mn && !input.auto_entered_mn {
            return RegimeSwitchDecision::NoChange;
        }
        if input
            .elapsed_since_last_switch_secs
            .is_some_and(|e| e < 21_600)
        {
            return RegimeSwitchDecision::NoChange;
        }
        let preset_id = if input.auto_grid_width {
            select_atr_grid_preset(input.atr_14_pct, None)
        } else {
            "grid_std"
        };
        return RegimeSwitchDecision::SwitchToGrid { preset_id };
    }

    let switch_to_mm_defensive = || {
        let already_defensive = input.current_strategy == HlStrategyMode::DynamicMm
            && input.current_preset == "mm_defensive";
        if daily_cap_hit
            || already_defensive
            || input
                .elapsed_since_last_switch_secs
                .is_some_and(|e| e < 300)
        {
            RegimeSwitchDecision::NoChange
        } else {
            RegimeSwitchDecision::SwitchToMmDefensive
        }
    };

    let switch_to_directional_grid = || {
        if daily_cap_hit
            || input.current_strategy == HlStrategyMode::DirectionalGrid
            || input
                .elapsed_since_last_switch_secs
                .is_some_and(|e| e < 300)
        {
            RegimeSwitchDecision::NoChange
        } else {
            RegimeSwitchDecision::SwitchToDirectionalGrid
        }
    };

    match input.regime {
        MarketRegime::VolatileCrash => match input.volatile_action {
            VolatileAction::PauseOnly => RegimeSwitchDecision::NoChange,
            VolatileAction::CloseAndWait => RegimeSwitchDecision::EvacuateToUsdc,
            VolatileAction::DirectionalGrid => switch_to_directional_grid(),
            VolatileAction::MarketNeutral => {
                if daily_cap_hit {
                    RegimeSwitchDecision::NoChange
                } else if input.mn_feasible {
                    if input
                        .elapsed_since_last_switch_secs
                        .is_some_and(|e| e < 3_600)
                    {
                        RegimeSwitchDecision::NoChange
                    } else {
                        RegimeSwitchDecision::SwitchToMarketNeutral {
                            from_volatile: true,
                        }
                    }
                } else {
                    switch_to_mm_defensive()
                }
            }
            VolatileAction::MmDefensive => switch_to_mm_defensive(),
        },
        MarketRegime::SustainedTrend => {
            if daily_cap_hit {
                return RegimeSwitchDecision::NoChange;
            }
            if input.volatile_action == VolatileAction::DirectionalGrid
                || input.trend_to_directional_grid
            {
                switch_to_directional_grid()
            } else if (input.allow_mn || input.volatile_action == VolatileAction::MarketNeutral)
                && input.mn_feasible
            {
                if input
                    .elapsed_since_last_switch_secs
                    .is_some_and(|e| e < 3_600)
                {
                    RegimeSwitchDecision::NoChange
                } else {
                    RegimeSwitchDecision::SwitchToMarketNeutral {
                        from_volatile: false,
                    }
                }
            } else if input.volatile_action == VolatileAction::PauseOnly {
                RegimeSwitchDecision::NoChange
            } else {
                switch_to_mm_defensive()
            }
        }
        MarketRegime::Range => {
            if input.current_strategy == HlStrategyMode::Grid {
                if input.auto_grid_width && !daily_cap_hit {
                    if let Some(next_preset) = decide_auto_grid_width_switch(
                        input.current_preset,
                        input.atr_14_pct,
                        input.elapsed_since_last_grid_width_switch_secs,
                    ) {
                        return RegimeSwitchDecision::AdjustGridWidth {
                            preset_id: next_preset,
                        };
                    }
                }
                return RegimeSwitchDecision::NoChange;
            }
            if daily_cap_hit
                || input.range_return_action != RangeReturnAction::GridStd
                || input
                    .elapsed_since_last_switch_secs
                    .is_some_and(|e| e < 3_600)
            {
                return RegimeSwitchDecision::NoChange;
            }
            let preset_id = if input.auto_grid_width {
                select_atr_grid_preset(input.atr_14_pct, None)
            } else {
                "grid_std"
            };
            RegimeSwitchDecision::SwitchToGrid { preset_id }
        }
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn decide_auto_regime_switch(
    current_strategy: HlStrategyMode,
    current_preset: &str,
    regime: MarketRegime,
    volatile_action: VolatileAction,
    range_return_action: RangeReturnAction,
    allow_mn: bool,
    auto_entered_mn: bool,
    mn_feasible: bool,
    elapsed_since_last_switch_secs: Option<u64>,
) -> RegimeSwitchDecision {
    decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
        current_strategy,
        current_preset,
        regime,
        volatile_action,
        range_return_action,
        allow_mn,
        auto_entered_mn,
        mn_feasible,
        elapsed_since_last_switch_secs,
        trend_to_directional_grid: false,
        auto_grid_width: false,
        atr_14_pct: None,
        elapsed_since_last_grid_width_switch_secs: None,
        daily_switches_used: 0,
        max_daily_switches: 0,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct RegimeAssessment {
    pub regime: MarketRegime,
    pub regime_id: String,
    pub regime_label: String,
    pub recommended_strategy: String,
    pub recommended_preset: String,
    pub reason: String,
    pub coin_chg_24h_pct: f64,
    pub vol_1m_pct: f64,
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_market_regime_with_opts(
    prev_regime: MarketRegime,
    shield: &CrashShieldEval,
    vol_1m_pct: f64,
    current_px: f64,
    active_candles_1h: Option<&[HlCandle]>,
    allow_mn: bool,
    mn_feasible: bool,
    volatile_action: VolatileAction,
    range_return_action: RangeReturnAction,
    auto_grid_width: bool,
    atr_14_pct: Option<f64>,
    current_preset: Option<&str>,
    trend_to_directional_grid: bool,
) -> RegimeAssessment {
    let coin_chg_24h = active_candles_1h
        .and_then(|c| candle_change_pct(c, 24, current_px))
        .unwrap_or(0.0);

    let below_ema20 = active_candles_1h
        .filter(|c| c.len() >= 22 && current_px > 0.0)
        .map(|candles| {
            let comp = &candles[..candles.len() - 1];
            let alpha = 2.0 / 21.0;
            let mut ema = comp[0].close;
            for c in &comp[1..] {
                ema = c.close * alpha + ema * (1.0 - alpha);
            }
            current_px < ema * 0.985
        })
        .unwrap_or(false);

    // Determine next regime with deadband hysteresis to prevent whipsaw switching
    let (regime, reason) = if shield.active
        || shield.squeeze_active
        || shield.btc_chg_15m_pct.abs() >= 1.2
        || shield.coin_chg_1h_pct.abs() >= 2.2
        || vol_1m_pct >= 0.45
    {
        let r = shield
            .reason
            .clone()
            .or_else(|| shield.squeeze_reason.clone())
            .unwrap_or_else(|| {
                format!(
                    "急変/高ボラ検知 (1h {:+.2}% / ボラ {:.2}%)",
                    shield.coin_chg_1h_pct, vol_1m_pct
                )
            });
        (MarketRegime::VolatileCrash, r)
    } else if coin_chg_24h.abs() >= 6.0 || (shield.coin_chg_4h_pct <= -4.2 && below_ema20) {
        (
            MarketRegime::SustainedTrend,
            format!(
                "持続トレンド検知 (24h {coin_chg_24h:+.1}% / 4h {:+.1}%)",
                shield.coin_chg_4h_pct
            ),
        )
    } else if shield.coin_chg_1h_pct.abs() < 1.2
        && shield.coin_chg_4h_pct.abs() < 2.5
        && coin_chg_24h.abs() < 4.5
        && vol_1m_pct < 0.28
        && !shield.active
        && !shield.squeeze_active
    {
        (
            MarketRegime::Range,
            format!(
                "レンジ安定 (1h {:+.2}% / 4h {:+.2}% / ボラ {:.2}%)",
                shield.coin_chg_1h_pct, shield.coin_chg_4h_pct, vol_1m_pct
            ),
        )
    } else {
        (
            prev_regime,
            format!(
                "現行レジーム維持 (1h {:+.2}% / 4h {:+.2}% / 24h {coin_chg_24h:+.1}%)",
                shield.coin_chg_1h_pct, shield.coin_chg_4h_pct
            ),
        )
    };

    let range_preset = if auto_grid_width {
        select_atr_grid_preset(atr_14_pct, current_preset)
    } else {
        "grid_std"
    };
    let (recommended_strategy, recommended_preset) = match regime {
        MarketRegime::Range => match range_return_action {
            RangeReturnAction::GridStd => (HlStrategyMode::Grid.id(), range_preset),
            RangeReturnAction::StayCurrent => ("stay_current", "stay_current"),
        },
        MarketRegime::VolatileCrash => match volatile_action {
            VolatileAction::PauseOnly => ("pause_only", "pause_only"),
            VolatileAction::MmDefensive => (HlStrategyMode::DynamicMm.id(), "mm_defensive"),
            VolatileAction::DirectionalGrid => (HlStrategyMode::DirectionalGrid.id(), "grid_std"),
            VolatileAction::MarketNeutral => {
                if mn_feasible {
                    (HlStrategyMode::MarketNeutral.id(), "mn_24h")
                } else {
                    (HlStrategyMode::DynamicMm.id(), "mm_defensive")
                }
            }
            VolatileAction::CloseAndWait => ("close_and_wait", "close_and_wait"),
        },
        MarketRegime::SustainedTrend => {
            if volatile_action == VolatileAction::DirectionalGrid || trend_to_directional_grid {
                (HlStrategyMode::DirectionalGrid.id(), "grid_std")
            } else if (allow_mn || volatile_action == VolatileAction::MarketNeutral) && mn_feasible
            {
                (HlStrategyMode::MarketNeutral.id(), "mn_24h")
            } else if volatile_action == VolatileAction::PauseOnly {
                ("pause_only", "pause_only")
            } else {
                (HlStrategyMode::DynamicMm.id(), "mm_defensive")
            }
        }
    };

    RegimeAssessment {
        regime,
        regime_id: regime.id().to_string(),
        regime_label: regime.label().to_string(),
        recommended_strategy: recommended_strategy.to_string(),
        recommended_preset: recommended_preset.to_string(),
        reason,
        coin_chg_24h_pct: coin_chg_24h,
        vol_1m_pct,
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_market_regime(
    prev_regime: MarketRegime,
    shield: &CrashShieldEval,
    vol_1m_pct: f64,
    current_px: f64,
    active_candles_1h: Option<&[HlCandle]>,
    allow_mn: bool,
    mn_feasible: bool,
    volatile_action: VolatileAction,
    range_return_action: RangeReturnAction,
) -> RegimeAssessment {
    evaluate_market_regime_with_opts(
        prev_regime,
        shield,
        vol_1m_pct,
        current_px,
        active_candles_1h,
        allow_mn,
        mn_feasible,
        volatile_action,
        range_return_action,
        false,
        None,
        None,
        false,
    )
}

// =========================================================================
// Future-Ready Multi-Strategy Portfolio Config (同時並列稼働・将来準備枠)
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortfolioConfig {
    /// Kept false while operating in single-strategy mode; persisted & ready for future multi-lane activation.
    #[serde(default)]
    pub parallel_enabled: bool,
    #[serde(default = "default_primary_strategy")]
    pub primary_strategy: String,
    #[serde(default = "default_secondary_strategy")]
    pub secondary_strategy: String,
    #[serde(default = "default_primary_alloc_pct")]
    pub primary_alloc_pct: u32,
}

fn default_primary_strategy() -> String {
    "grid".to_string()
}
fn default_secondary_strategy() -> String {
    "market_neutral".to_string()
}
fn default_primary_alloc_pct() -> u32 {
    60
}

impl Default for PortfolioConfig {
    fn default() -> Self {
        Self {
            parallel_enabled: false,
            primary_strategy: default_primary_strategy(),
            secondary_strategy: default_secondary_strategy(),
            primary_alloc_pct: default_primary_alloc_pct(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioReadinessTelemetry {
    pub parallel_enabled: bool,
    pub primary_strategy: String,
    pub secondary_strategy: String,
    pub primary_alloc_pct: u32,
    pub secondary_alloc_pct: u32,
    pub primary_budget_usd: f64,
    pub secondary_budget_usd: f64,
    pub ready_for_parallel: bool,
    pub min_recommended_budget_usd: f64,
    pub status_note: String,
}

pub fn evaluate_portfolio_readiness(
    cfg: &PortfolioConfig,
    total_budget_usd: f64,
    primary_lev: u32,
    mn_lev: u32,
) -> PortfolioReadinessTelemetry {
    let p_pct = cfg.primary_alloc_pct.clamp(20, 80);
    let s_pct = 100 - p_pct;
    let p_budget = total_budget_usd * (p_pct as f64 / 100.0);
    let s_budget = total_budget_usd * (s_pct as f64 / 100.0);

    let safe_p_lev = primary_lev.clamp(1, MAX_HL_LEVERAGE) as f64;
    let safe_mn_lev = mn_lev.clamp(1, MAX_HL_MN_LEVERAGE) as f64;

    // Grid(10本) needs >= $105 notional; MM needs >= $21; MN (2L/2S) needs >= $48 gross notional
    let p_min_notional = if cfg.primary_strategy == "mm" {
        25.0
    } else {
        110.0
    };
    let s_min_notional = if cfg.secondary_strategy == "market_neutral" {
        50.0
    } else {
        25.0
    };

    let p_min_budget = p_min_notional / safe_p_lev;
    let s_min_budget = s_min_notional / safe_mn_lev;
    let min_recommended_budget_usd = (p_min_budget / (p_pct as f64 / 100.0))
        .max(s_min_budget / (s_pct as f64 / 100.0))
        .ceil();

    let p_ok = p_budget * safe_p_lev >= p_min_notional;
    let s_ok = s_budget * safe_mn_lev >= s_min_notional;
    let ready_for_parallel = p_ok && s_ok;

    let status_note = if ready_for_parallel {
        format!(
            "準備完了（現在: 単一戦略モード / 予算 ${total_budget_usd:.0} で 2戦略同時稼働の資金条件クリア: 主 ${p_budget:.0} + 副 ${s_budget:.0}）"
        )
    } else {
        format!(
            "待機準備中（現在: 単一戦略モード / 2戦略同時稼働の推奨予算 ${min_recommended_budget_usd:.0}+｜配分 {p_pct}%=${p_budget:.0} + {s_pct}%=${s_budget:.0}）"
        )
    };

    PortfolioReadinessTelemetry {
        parallel_enabled: cfg.parallel_enabled,
        primary_strategy: cfg.primary_strategy.clone(),
        secondary_strategy: cfg.secondary_strategy.clone(),
        primary_alloc_pct: p_pct,
        secondary_alloc_pct: s_pct,
        primary_budget_usd: p_budget,
        secondary_budget_usd: s_budget,
        ready_for_parallel,
        min_recommended_budget_usd,
        status_note,
    }
}
