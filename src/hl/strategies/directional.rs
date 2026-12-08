use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{
    client::HlCandle,
    config::MAX_HL_CASH_CARRY_LEVERAGE,
};

use super::{
    auto::bar_er_and_path,
    params::HlStrategyParams,
};

#[derive(Debug, Clone, Copy)]
pub struct MacroTsmomSignal {
    pub ret_7d_pct: f64,
    pub ret_14d_pct: f64,
    /// `Some(1)` = confirmed uptrend (LONG), `Some(-1)` = confirmed downtrend (SHORT), `None` = neutral/hold.
    pub signal_dir: Option<i8>,
}

pub const MACRO_TREND_HARD_STOP_PCT: f64 = 6.0;
pub const MACRO_TREND_TRAILING_STOP_PCT: f64 = 7.0;
pub const MACRO_TREND_COOLDOWN_SECS: u64 = 24 * 3600;

/// Evaluates the MacroTrend protective brake using custom parameters.
pub fn check_macro_trend_exit_with_params(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    params: &HlStrategyParams,
) -> (bool, &'static str, f64) {
    if !entry_px.is_finite()
        || entry_px <= 0.0
        || !current_px.is_finite()
        || current_px <= 0.0
    {
        return (false, "", 0.0);
    }
    let best_px = if peak_px.is_finite() && peak_px > 0.0 {
        if is_long {
            peak_px.max(entry_px)
        } else {
            peak_px.min(entry_px)
        }
    } else {
        entry_px
    };

    if is_long {
        let hard_stop = entry_px * (1.0 - params.macro_hard_stop_pct / 100.0);
        let trail_stop = best_px * (1.0 - params.macro_trailing_stop_pct / 100.0);
        let active_stop = hard_stop.max(trail_stop);
        if current_px <= hard_stop && hard_stop >= trail_stop {
            (true, "急落ブレーキ損切", hard_stop)
        } else if current_px <= trail_stop {
            (true, "トレーリング急反転ブレーキ", trail_stop)
        } else {
            (false, "", active_stop)
        }
    } else {
        let hard_stop = entry_px * (1.0 + params.macro_hard_stop_pct / 100.0);
        let trail_stop = best_px * (1.0 + params.macro_trailing_stop_pct / 100.0);
        let active_stop = hard_stop.min(trail_stop);
        if current_px >= hard_stop && hard_stop <= trail_stop {
            (true, "急騰ブレーキ損切", hard_stop)
        } else if current_px >= trail_stop {
            (true, "トレーリング急騰ブレーキ", trail_stop)
        } else {
            (false, "", active_stop)
        }
    }
}

/// Evaluates the MacroTrend protective brake using standard defaults.
pub fn check_macro_trend_exit(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
) -> (bool, &'static str, f64) {
    check_macro_trend_exit_with_params(
        is_long,
        entry_px,
        peak_px,
        current_px,
        &HlStrategyParams::default(),
    )
}

/// Evaluates a dual-horizon 7-day (168h) + 14-day (336h) TSMOM signal gated by EMA-20 alignment.
pub fn evaluate_macro_tsmom_with_params(
    candles: &[HlCandle],
    current_px: f64,
    params: &HlStrategyParams,
) -> Option<MacroTsmomSignal> {
    if candles.len() < 338 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let comp = &candles[..candles.len() - 1];
    let n = comp.len();
    let p_now = comp[n - 1].close;
    let p_7d = comp[n - 169].close;
    let p_14d = comp[n - 337].close;
    if p_now <= 0.0 || p_7d <= 0.0 || p_14d <= 0.0 {
        return None;
    }
    let closes: Vec<f64> = comp.iter().map(|c| c.close).collect();
    let ema_20 = compute_ema_series(&closes, 20)?;
    let ret_7d_pct = (p_now / p_7d - 1.0) * 100.0;
    let ret_14d_pct = (p_now / p_14d - 1.0) * 100.0;
    let th = params.macro_threshold_pct;
    let signal_dir = if ret_7d_pct >= th && ret_14d_pct >= th && current_px > ema_20 {
        Some(1)
    } else if ret_7d_pct <= -th && ret_14d_pct <= -th && current_px < ema_20 {
        Some(-1)
    } else {
        None
    };
    Some(MacroTsmomSignal {
        ret_7d_pct,
        ret_14d_pct,
        signal_dir,
    })
}

/// Evaluates a dual-horizon 7-day + 14-day TSMOM signal with standard ±6.0% threshold.
pub fn evaluate_macro_tsmom(candles: &[HlCandle], current_px: f64) -> Option<MacroTsmomSignal> {
    evaluate_macro_tsmom_with_params(candles, current_px, &HlStrategyParams::default())
}

fn compute_ema_series(closes: &[f64], period: usize) -> Option<f64> {
    if closes.len() < period || period == 0 {
        return None;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut ema = closes[0];
    for &c in &closes[1..] {
        ema = c * alpha + ema * (1.0 - alpha);
    }
    Some(ema)
}

fn compute_rsi_series(closes: &[f64], period: usize) -> Option<f64> {
    if closes.len() <= period || period == 0 {
        return None;
    }
    let start = closes.len() - period;
    let mut gains = 0.0;
    let mut losses = 0.0;
    for i in start..closes.len() {
        let diff = closes[i] - closes[i - 1];
        if diff >= 0.0 {
            gains += diff;
        } else {
            losses += -diff;
        }
    }
    if losses <= 1e-12 {
        return Some(if gains > 1e-12 { 100.0 } else { 50.0 });
    }
    let rs = (gains / period as f64) / (losses / period as f64);
    Some(100.0 - (100.0 / (1.0 + rs)))
}

#[derive(Debug, Clone, Copy)]
pub struct WickCatcherSignal {
    pub drop_pct: f64,
    pub trigger_buy: bool,
}

/// Liquidation cascade wick catcher: triggers LONG after a `wick_drop_pct` plunge AND >= +0.45% rebound off the wick low.
pub fn evaluate_wick_catcher_with_params(
    candles: &[HlCandle],
    current_px: f64,
    params: &HlStrategyParams,
) -> Option<WickCatcherSignal> {
    if candles.len() < 3 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let prev_close = candles[candles.len() - 2].close;
    let cur_bar = &candles[candles.len() - 1];
    if prev_close <= 0.0 {
        return None;
    }
    let drop_pct = (current_px / prev_close - 1.0) * 100.0;
    let wick_low = if cur_bar.low.is_finite() && cur_bar.low > 0.0 {
        cur_bar.low.min(current_px)
    } else {
        current_px
    };
    let low_drop_pct = (wick_low / prev_close - 1.0) * 100.0;
    let bounce_from_low_pct = if wick_low > 0.0 && current_px > wick_low {
        (current_px / wick_low - 1.0) * 100.0
    } else {
        0.0
    };
    let max_entry_drop_pct = (params.wick_drop_pct - 0.8).max(2.0);
    let trigger_buy = low_drop_pct <= -params.wick_drop_pct
        && drop_pct <= -max_entry_drop_pct
        && bounce_from_low_pct >= 0.45;
    Some(WickCatcherSignal {
        drop_pct,
        trigger_buy,
    })
}

/// Liquidation cascade wick catcher: triggers LONG ONLY on >= 4.0% flash plunge vs prior 1h close.
pub fn evaluate_wick_catcher(candles: &[HlCandle], current_px: f64) -> Option<WickCatcherSignal> {
    evaluate_wick_catcher_with_params(candles, current_px, &HlStrategyParams::default())
}

/// Evaluates Wick Catcher exit with custom TP / SL / timeout parameters.
pub fn check_wick_exit_with_params(
    entry_px: f64,
    current_px: f64,
    held_secs: u64,
    params: &HlStrategyParams,
) -> (bool, &'static str, f64, f64) {
    let tp_px = entry_px * (1.0 + params.wick_tp_pct / 100.0);
    let sl_px = entry_px * (1.0 - params.wick_sl_pct / 100.0);
    if current_px >= tp_px {
        (true, "ヒゲ反発利確", tp_px, sl_px)
    } else if current_px <= sl_px {
        (true, "ヒゲ損切", tp_px, sl_px)
    } else if held_secs >= params.wick_timeout_hours.saturating_mul(3600) {
        (true, "時間切れ撤退", tp_px, sl_px)
    } else {
        (false, "", tp_px, sl_px)
    }
}

/// Evaluates Wick Catcher exit: +2.5% TP, -3.0% hard SL, or 6h time stop.
pub fn check_wick_exit(
    entry_px: f64,
    current_px: f64,
    held_secs: u64,
) -> (bool, &'static str, f64, f64) {
    check_wick_exit_with_params(entry_px, current_px, held_secs, &HlStrategyParams::default())
}

#[derive(Debug, Clone, Copy)]
pub struct DipBuyerSignal {
    pub ema_60: f64,
    pub rsi_14: f64,
    pub uptrend: bool,
    pub trigger_buy: bool,
}

/// Trend-gated RSI(14) pullback buyer with custom entry RSI threshold.
pub fn evaluate_dip_buyer_with_params(
    candles: &[HlCandle],
    current_px: f64,
    params: &HlStrategyParams,
) -> Option<DipBuyerSignal> {
    if candles.len() < 65 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let comp: Vec<f64> = candles[..candles.len() - 1]
        .iter()
        .map(|c| c.close)
        .collect();
    if comp.len() < 64 {
        return None;
    }
    let ema_60 = compute_ema_series(&comp, 60)?;
    let prev_rsi_14 = compute_rsi_series(&comp[..comp.len() - 1], 14)?;
    let rsi_14 = compute_rsi_series(&comp, 14)?;
    let uptrend = current_px > ema_60;
    let trigger_buy = uptrend && prev_rsi_14 <= params.dip_entry_rsi && rsi_14 > params.dip_entry_rsi;
    Some(DipBuyerSignal {
        ema_60,
        rsi_14,
        uptrend,
        trigger_buy,
    })
}

/// Trend-gated RSI(14) pullback buyer: enters LONG ONLY when `current_px > EMA(60)` and RSI rebounds above 35.
pub fn evaluate_dip_buyer(candles: &[HlCandle], current_px: f64) -> Option<DipBuyerSignal> {
    evaluate_dip_buyer_with_params(candles, current_px, &HlStrategyParams::default())
}

/// Evaluates Dip Buyer exit with +2.0% breakeven floor, RSI TP, trailing stop, and hard SL.
pub fn check_dip_buyer_exit_with_params(
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    rsi_14: f64,
    params: &HlStrategyParams,
) -> (bool, &'static str, f64, f64) {
    let raw_trail_px = peak_px * (1.0 - params.dip_trail_pct / 100.0);
    let hard_px = entry_px * (1.0 - params.dip_sl_pct / 100.0);
    let breakeven_active = entry_px.is_finite()
        && entry_px > 0.0
        && peak_px.is_finite()
        && peak_px >= entry_px * 1.02;
    let breakeven_px = entry_px * 1.001;
    let trail_px = if breakeven_active {
        raw_trail_px.max(breakeven_px)
    } else {
        raw_trail_px
    };
    if current_px <= hard_px {
        (true, "押し目損切", trail_px, hard_px)
    } else if rsi_14 >= params.dip_exit_rsi {
        (true, "RSI利確", trail_px, hard_px)
    } else if current_px <= trail_px {
        let reason = if breakeven_active && raw_trail_px <= breakeven_px {
            "建値撤退"
        } else {
            "トレール利確"
        };
        (true, reason, trail_px, hard_px)
    } else {
        (false, "", trail_px, hard_px)
    }
}

/// Evaluates Dip Buyer exit: RSI >= 68 TP, -4.0% trailing stop from peak, or -3.5% hard SL.
pub fn check_dip_buyer_exit(
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    rsi_14: f64,
) -> (bool, &'static str, f64, f64) {
    check_dip_buyer_exit_with_params(
        entry_px,
        peak_px,
        current_px,
        rsi_14,
        &HlStrategyParams::default(),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct BbReversionSignal {
    pub sma_20: f64,
    pub upper_bb: f64,
    pub lower_bb: f64,
    pub rsi_14: f64,
    pub ret_4h_pct: f64,
    /// `Some(1)` = oversold LONG, `Some(-1)` = overbought SHORT, `None` = wait.
    pub entry_dir: Option<i8>,
}

/// Two-sided Bollinger Band + RSI(14) mean reversion gated by 4h runaway guard and 24h range filter (ER24 < 0.35).
pub fn evaluate_bb_reversion_with_params(
    candles: &[HlCandle],
    current_px: f64,
    params: &HlStrategyParams,
) -> Option<BbReversionSignal> {
    if candles.len() < 26 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let completed_bars = &candles[..candles.len() - 1];
    let comp: Vec<f64> = completed_bars.iter().map(|c| c.close).collect();
    let n = comp.len();
    if n < 25 {
        return None;
    }
    let win = &comp[n - 20..];
    let sma_20 = win.iter().sum::<f64>() / 20.0;
    let var = win.iter().map(|&x| (x - sma_20).powi(2)).sum::<f64>() / 20.0;
    let std = var.sqrt();
    if std <= 1e-12 {
        return None;
    }
    let upper_bb = sma_20 + params.bb_sigma * std;
    let lower_bb = sma_20 - params.bb_sigma * std;
    let rsi_14 = compute_rsi_series(&comp, 14)?;
    let p_4h = comp[n - 5];
    let ret_4h_pct = if p_4h > 0.0 {
        (current_px / p_4h - 1.0) * 100.0
    } else {
        0.0
    };
    let er_24 = bar_er_and_path(completed_bars, n - 1, 24)
        .map(|(er, _)| er)
        .unwrap_or(1.0);
    let calm_4h = ret_4h_pct.abs() < params.bb_max_4h_move_pct;
    let range_ok = er_24 < 0.35;
    let entry_dir = if calm_4h && range_ok && current_px < lower_bb && rsi_14 <= 32.0 {
        Some(1)
    } else if calm_4h && range_ok && current_px > upper_bb && rsi_14 >= 68.0 {
        Some(-1)
    } else {
        None
    };
    Some(BbReversionSignal {
        sma_20,
        upper_bb,
        lower_bb,
        rsi_14,
        ret_4h_pct,
        entry_dir,
    })
}

/// Two-sided Bollinger Band (20h, 2.2σ) + RSI(14) mean reversion gated against runaway 4h crashes/squeezes.
pub fn evaluate_bb_reversion(candles: &[HlCandle], current_px: f64) -> Option<BbReversionSignal> {
    evaluate_bb_reversion_with_params(candles, current_px, &HlStrategyParams::default())
}

/// Evaluates BB Reversion exit with custom hard SL and timeout.
pub fn check_bb_reversion_exit_with_params(
    is_long: bool,
    entry_px: f64,
    current_px: f64,
    sma_20: f64,
    held_secs: u64,
    params: &HlStrategyParams,
) -> (bool, &'static str) {
    let sl_frac = params.bb_sl_pct / 100.0;
    let timeout_secs = params.bb_timeout_hours.saturating_mul(3600);
    if is_long {
        if current_px <= entry_px * (1.0 - sl_frac) {
            (true, "BB損切")
        } else if current_px >= sma_20 {
            (true, "中央線(SMA20)回帰利確")
        } else if held_secs >= timeout_secs {
            (true, "時間切れ撤退")
        } else {
            (false, "")
        }
    } else if current_px >= entry_px * (1.0 + sl_frac) {
        (true, "BB損切")
    } else if current_px <= sma_20 {
        (true, "中央線(SMA20)回帰利確")
    } else if held_secs >= timeout_secs {
        (true, "時間切れ撤退")
    } else {
        (false, "")
    }
}

/// Evaluates BB Reversion exit: center-band SMA20 take profit, 2.5% hard SL, or 24h time stop.
pub fn check_bb_reversion_exit(
    is_long: bool,
    entry_px: f64,
    current_px: f64,
    sma_20: f64,
    held_secs: u64,
) -> (bool, &'static str) {
    check_bb_reversion_exit_with_params(
        is_long,
        entry_px,
        current_px,
        sma_20,
        held_secs,
        &HlStrategyParams::default(),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct PairTradeSignal {
    pub z_score: f64,
    /// `Some(1)` = LONG alt + SHORT BTC, `Some(-1)` = SHORT alt + LONG BTC, `None` = wait.
    pub entry_dir: Option<i8>,
}

/// Resolves the paired altcoin for Pair Trade vs BTC (defaults BTC selection to ETH/BTC).
pub fn resolve_pair_alt_coin(selected_symbol: &str) -> &str {
    if selected_symbol.eq_ignore_ascii_case("BTC") {
        "ETH"
    } else {
        selected_symbol
    }
}

/// Evaluates timestamp-aligned, OLS-beta-hedged 72h log spread z-score between `alt` and `BTC`.
pub fn evaluate_pair_spread_with_params(
    alt_candles: &[HlCandle],
    btc_candles: &[HlCandle],
    alt_px: f64,
    btc_px: f64,
    params: &HlStrategyParams,
) -> Option<PairTradeSignal> {
    if alt_candles.len() < 74
        || btc_candles.len() < 74
        || !alt_px.is_finite()
        || !btc_px.is_finite()
        || alt_px <= 0.0
        || btc_px <= 0.0
    {
        return None;
    }
    let a_comp = &alt_candles[..alt_candles.len() - 1];
    let b_comp = &btc_candles[..btc_candles.len() - 1];

    let use_timestamps = a_comp.iter().any(|c| c.open_time_ms > 0)
        && b_comp.iter().any(|c| c.open_time_ms > 0);
    let pairs: Vec<(f64, f64)> = if use_timestamps {
        let btc_by_ts: HashMap<u64, f64> = b_comp
            .iter()
            .filter(|c| c.open_time_ms > 0 && c.close > 0.0)
            .map(|c| (c.open_time_ms, c.close))
            .collect();
        let mut matched: Vec<(f64, f64)> = a_comp
            .iter()
            .filter_map(|ac| {
                (ac.open_time_ms > 0 && ac.close > 0.0)
                    .then(|| btc_by_ts.get(&ac.open_time_ms).copied().map(|bc| (ac.close, bc)))
                    .flatten()
            })
            .collect();
        if matched.len() > 72 {
            matched.drain(..matched.len() - 72);
        }
        matched
    } else {
        let a_win = &a_comp[a_comp.len() - 72..];
        let b_win = &b_comp[b_comp.len() - 72..];
        a_win
            .iter()
            .zip(b_win.iter())
            .filter(|(ac, bc)| ac.close > 0.0 && bc.close > 0.0)
            .map(|(ac, bc)| (ac.close, bc.close))
            .collect()
    };
    if pairs.len() < 48 {
        return None;
    }

    // Estimate OLS beta of alt hourly log-returns on BTC hourly log-returns.
    let mut ra = Vec::with_capacity(pairs.len().saturating_sub(1));
    let mut rb = Vec::with_capacity(pairs.len().saturating_sub(1));
    for w in pairs.windows(2) {
        ra.push((w[1].0 / w[0].0).ln());
        rb.push((w[1].1 / w[0].1).ln());
    }
    let beta = if ra.len() >= 12 {
        let n_ret = ra.len() as f64;
        let mean_a = ra.iter().sum::<f64>() / n_ret;
        let mean_b = rb.iter().sum::<f64>() / n_ret;
        let cov: f64 = ra
            .iter()
            .zip(rb.iter())
            .map(|(&a, &b)| (a - mean_a) * (b - mean_b))
            .sum();
        let var_b: f64 = rb.iter().map(|&b| (b - mean_b).powi(2)).sum();
        if var_b > 1e-10 {
            (cov / var_b).clamp(0.5, 2.0)
        } else {
            1.0
        }
    } else {
        1.0
    };

    let spreads: Vec<f64> = pairs.iter().map(|&(a, b)| a.ln() - beta * b.ln()).collect();
    let mean = spreads.iter().sum::<f64>() / spreads.len() as f64;
    let var = spreads
        .iter()
        .map(|&r| (r - mean).powi(2))
        .sum::<f64>()
        / spreads.len() as f64;
    let std = var.sqrt();
    if std <= 1e-6 {
        return None;
    }
    let z_score = (alt_px.ln() - beta * btc_px.ln() - mean) / std;
    let entry_dir = if z_score <= -params.pair_entry_z {
        Some(1)
    } else if z_score >= params.pair_entry_z {
        Some(-1)
    } else {
        None
    };
    Some(PairTradeSignal {
        z_score,
        entry_dir,
    })
}

/// Evaluates 72h log-ratio spread z-score between `alt` and `BTC` for statistical arbitrage.
pub fn evaluate_pair_spread(
    alt_candles: &[HlCandle],
    btc_candles: &[HlCandle],
    alt_px: f64,
    btc_px: f64,
) -> Option<PairTradeSignal> {
    evaluate_pair_spread_with_params(
        alt_candles,
        btc_candles,
        alt_px,
        btc_px,
        &HlStrategyParams::default(),
    )
}

/// Evaluates Pair Trade exit with custom convergence z, stop-loss z, and timeout.
pub fn check_pair_exit_with_params(
    is_long_alt: bool,
    z_score: f64,
    held_secs: u64,
    params: &HlStrategyParams,
) -> (bool, &'static str) {
    let timeout_secs = params.pair_timeout_hours.saturating_mul(3600);
    if is_long_alt {
        if z_score <= -params.pair_sl_z {
            (true, "相関崩壊損切")
        } else if z_score >= -params.pair_exit_z {
            (true, "サヤ収束利確")
        } else if held_secs >= timeout_secs {
            (true, "時間切れ撤退")
        } else {
            (false, "")
        }
    } else if z_score >= params.pair_sl_z {
        (true, "相関崩壊損切")
    } else if z_score <= params.pair_exit_z {
        (true, "サヤ収束利確")
    } else if held_secs >= timeout_secs {
        (true, "時間切れ撤退")
    } else {
        (false, "")
    }
}

/// Evaluates Pair Trade exit: spread convergence (|z| <= 0.35), cointegration break (|z| >= 4.2), or 72h timeout.
pub fn check_pair_exit(is_long_alt: bool, z_score: f64, held_secs: u64) -> (bool, &'static str) {
    check_pair_exit_with_params(is_long_alt, z_score, held_secs, &HlStrategyParams::default())
}

pub const FUNDING_SL_COOLDOWN_SECS: u64 = 4 * 3600;

/// Allows entering a naked FR short only after 1h price has peaked out below EMA(20).
pub fn funding_short_entry_allowed(candles_1h: Option<&[HlCandle]>, current_px: f64) -> bool {
    let Some(candles) = candles_1h else {
        return false;
    };
    if candles.len() < 22 || !current_px.is_finite() || current_px <= 0.0 {
        return false;
    }
    let closes: Vec<f64> = candles[..candles.len() - 1]
        .iter()
        .map(|c| c.close)
        .collect();
    let Some(ema_20) = compute_ema_series(&closes, 20) else {
        return false;
    };
    current_px < ema_20
}

/// Evaluates Funding Short exit: hard squeeze SL (`+funding_sl_pct` above entry) or FR cooling below `funding_exit_apr_pct`.
pub fn check_funding_short_exit_with_params(
    entry_px: f64,
    current_px: f64,
    funding_apr_pct: f64,
    params: &HlStrategyParams,
) -> (bool, &'static str, f64) {
    let sl_px = if entry_px.is_finite() && entry_px > 0.0 {
        entry_px * (1.0 + params.funding_sl_pct / 100.0)
    } else {
        f64::INFINITY
    };
    if current_px.is_finite() && current_px > 0.0 && current_px >= sl_px {
        (true, "FRショート急騰損切", sl_px)
    } else if funding_apr_pct < params.funding_exit_apr_pct {
        (true, "FR低下決済", sl_px)
    } else {
        (false, "", sl_px)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GridDirectionBias {
    Neutral,
    LongOnly,
    ShortOnly,
}

impl GridDirectionBias {
    pub fn id(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::LongOnly => "long_only",
            Self::ShortOnly => "short_only",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Neutral => "両建て",
            Self::LongOnly => "ロング限定 (上昇トレンド)",
            Self::ShortOnly => "ショート限定 (下落トレンド)",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GridBiasEval {
    pub bias: GridDirectionBias,
    pub ema_168: f64,
    pub dist_pct: f64,
}

/// Evaluates EMA(168) direction filter with hysteresis band (`±band_pct`) for Directional Grid.
pub fn evaluate_grid_ema168_bias(
    candles_1h: &[HlCandle],
    current_px: f64,
    prev_bias: Option<GridDirectionBias>,
    band_pct: f64,
) -> Option<GridBiasEval> {
    if candles_1h.len() < 170 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    let closes: Vec<f64> = candles_1h[..candles_1h.len() - 1]
        .iter()
        .map(|c| c.close)
        .filter(|px| px.is_finite() && *px > 0.0)
        .collect();
    let ema_168 = compute_ema_series(&closes, 168)?;
    if !ema_168.is_finite() || ema_168 <= 0.0 {
        return None;
    }
    let dist_pct = ((current_px - ema_168) / ema_168) * 100.0;
    let band = band_pct.clamp(0.0, 3.0);
    let bias = if dist_pct >= band {
        GridDirectionBias::LongOnly
    } else if dist_pct <= -band {
        GridDirectionBias::ShortOnly
    } else {
        match prev_bias {
            Some(b @ (GridDirectionBias::LongOnly | GridDirectionBias::ShortOnly)) => b,
            _ => {
                if dist_pct >= 0.0 {
                    GridDirectionBias::LongOnly
                } else {
                    GridDirectionBias::ShortOnly
                }
            }
        }
    };
    Some(GridBiasEval {
        bias,
        ema_168,
        dist_pct,
    })
}

pub const CASH_CARRY_LOW_FR_DWELL_SECS: u64 = 6 * 3600;
pub const CASH_CARRY_HARD_NEG_FR_APR: f64 = -5.0;
pub const CASH_CARRY_MIN_SPOT_DAY_VLM_USD: f64 = 500_000.0;
pub const CASH_CARRY_COOLDOWN_SECS: u64 = 4 * 3600;

/// Reserves Spot 1x notional + Perp short initial margin with a 25% safety buffer (`budget / (1 + 1.25 / lev)`).
pub fn compute_cash_carry_leg_notional(effective_budget_usd: f64, leverage: u32) -> f64 {
    if !effective_budget_usd.is_finite() || effective_budget_usd <= 0.0 {
        return 0.0;
    }
    let safe_lev = leverage.clamp(1, MAX_HL_CASH_CARRY_LEVERAGE) as f64;
    effective_budget_usd / (1.0 + 1.25 / safe_lev)
}

#[derive(Debug, Clone)]
pub struct CashCarryEntryEval {
    pub allow: bool,
    pub basis_cost_pct: f64,
    pub reason: String,
}

/// Checks whether a delta-neutral Spot-Long + Perp-Short Cash & Carry entry clears FR, basis, and liquidity gates.
pub fn evaluate_cash_carry_entry(
    funding_apr_pct: f64,
    spot_ask_or_mid: f64,
    perp_bid_or_mid: f64,
    spot_day_vlm: f64,
    params: &HlStrategyParams,
) -> CashCarryEntryEval {
    if !spot_ask_or_mid.is_finite()
        || spot_ask_or_mid <= 0.0
        || !perp_bid_or_mid.is_finite()
        || perp_bid_or_mid <= 0.0
    {
        return CashCarryEntryEval {
            allow: false,
            basis_cost_pct: 0.0,
            reason: "Spot/Perp価格未取得".to_string(),
        };
    }
    if !spot_day_vlm.is_finite() || spot_day_vlm < CASH_CARRY_MIN_SPOT_DAY_VLM_USD {
        return CashCarryEntryEval {
            allow: false,
            basis_cost_pct: 0.0,
            reason: format!(
                "現物24h出来高不足 (${:.0}k < ${:.0}k)",
                spot_day_vlm / 1000.0,
                CASH_CARRY_MIN_SPOT_DAY_VLM_USD / 1000.0
            ),
        };
    }
    let basis_cost_pct = ((spot_ask_or_mid - perp_bid_or_mid) / perp_bid_or_mid) * 100.0;
    if funding_apr_pct < params.cc_entry_apr_pct {
        return CashCarryEntryEval {
            allow: false,
            basis_cost_pct,
            reason: format!(
                "FR年率 {:+.1}% < 参入基準 +{:.1}%",
                funding_apr_pct, params.cc_entry_apr_pct
            ),
        };
    }
    if basis_cost_pct > params.cc_max_basis_cost_pct {
        return CashCarryEntryEval {
            allow: false,
            basis_cost_pct,
            reason: format!(
                "現先スプレッド不利 ({:+.3}% > 許容 +{:.2}%)",
                basis_cost_pct, params.cc_max_basis_cost_pct
            ),
        };
    }
    CashCarryEntryEval {
        allow: true,
        basis_cost_pct,
        reason: format!(
            "参入条件達成 (FR {:+.1}% ≥ +{:.1}% / ベーシス {:+.3}%)",
            funding_apr_pct, params.cc_entry_apr_pct, basis_cost_pct
        ),
    }
}

/// Evaluates Cash & Carry exit: liquidation proximity, immediate deeply-negative FR, or 6h continuous low-FR dwell.
pub fn check_cash_carry_exit_with_params(
    funding_apr_pct: f64,
    mark_px: f64,
    perp_liq_px: Option<f64>,
    low_fr_since_unix: Option<u64>,
    now_unix: u64,
    params: &HlStrategyParams,
) -> (bool, &'static str, Option<u64>) {
    if mark_px.is_finite()
        && mark_px > 0.0
        && perp_liq_px.is_some_and(|liq| liq.is_finite() && liq > 0.0 && mark_px >= liq * 0.78)
    {
        return (true, "Perp清算接近防御決済", low_fr_since_unix);
    }
    if funding_apr_pct < CASH_CARRY_HARD_NEG_FR_APR {
        return (true, "FRマイナス転換緊急撤退", low_fr_since_unix);
    }
    if funding_apr_pct < params.cc_exit_apr_pct {
        let since = low_fr_since_unix.unwrap_or(now_unix);
        if now_unix.saturating_sub(since) >= CASH_CARRY_LOW_FR_DWELL_SECS {
            return (true, "FR低下6h継続決済", Some(since));
        }
        return (false, "", Some(since));
    }
    (false, "", None)
}
