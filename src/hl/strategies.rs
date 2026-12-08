use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{
        HlStrategyMode, MAX_HL_CASH_CARRY_LEVERAGE, MAX_HL_LEVERAGE, MAX_HL_MN_LEVERAGE,
        MN_UNIVERSE_COINS, MONITORED_HL_COINS,
    },
};

#[derive(Debug, Clone, Copy)]
pub struct MmPresetSpec {
    pub label: &'static str,
    pub base_half_spread: f64,
    pub vol_mult: f64,
    pub max_half_spread: f64,
    pub skew_factor: f64,
    pub mom_pause_threshold: Option<f64>,
    pub requote_drift_bps: f64,
}

pub fn mm_preset_spec(id: &str) -> MmPresetSpec {
    match id.trim().to_ascii_lowercase().as_str() {
        "mm_defensive" | "defensive" => MmPresetSpec {
            label: "防御 MM (±0.35%・強スキュー＋急変回避)",
            base_half_spread: 0.0035,
            vol_mult: 1.2,
            max_half_spread: 0.015,
            skew_factor: 0.009,
            mom_pause_threshold: Some(0.006),
            requote_drift_bps: 15.0,
        },
        _ => MmPresetSpec {
            label: "標準 MM (±0.25%・バランス)",
            base_half_spread: 0.0025,
            vol_mult: 1.0,
            max_half_spread: 0.012,
            skew_factor: 0.005,
            mom_pause_threshold: None,
            requote_drift_bps: 12.0,
        },
    }
}

pub fn mn_preset_spec(id: &str) -> (u64, usize, &'static str) {
    match id.trim().to_ascii_lowercase().as_str() {
        "mn_48h" | "48h" => (48 * 3600, 2, "48h リバランス (超低回転)"),
        "rev_48h" => (48 * 3600, 1, "48h 回帰リバランス (低回転)"),
        "rev_24h" => (24 * 3600, 1, "24h 回帰リバランス (推奨)"),
        _ => (24 * 3600, 2, "24h リバランス (推奨・バランス)"),
    }
}

/// Computes ~1-minute return volatility (`vol_1m`) and ~10-minute price momentum (`mom_10m`)
/// from timestamped `(unix_secs, mid_px)` samples collected every ~15s.
pub fn compute_short_vol_and_mom(samples: &[(u64, f64)]) -> (f64, f64) {
    if samples.len() < 2 {
        return (0.002, 0.0);
    }
    let (latest_ts, latest_px) = *samples.last().unwrap();
    if !latest_px.is_finite() || latest_px <= 0.0 {
        return (0.002, 0.0);
    }

    // Downsample to ~60-second buckets to match 1-minute return volatility scale
    let mut minute_prices: Vec<f64> = Vec::with_capacity(20);
    let mut last_kept_ts = 0u64;
    for &(ts, px) in samples {
        if !px.is_finite() || px <= 0.0 {
            continue;
        }
        if minute_prices.is_empty() || ts.saturating_sub(last_kept_ts) >= 55 {
            minute_prices.push(px);
            last_kept_ts = ts;
        }
    }
    if minute_prices
        .last()
        .map(|&p| (p - latest_px).abs() > 1e-12)
        .unwrap_or(false)
        && latest_ts.saturating_sub(last_kept_ts) >= 25
    {
        minute_prices.push(latest_px);
    }

    let vol_1m = if minute_prices.len() >= 4 {
        let mut s2 = 0.0;
        let mut cnt = 0usize;
        for w in minute_prices.windows(2) {
            if w[0] > 0.0 {
                let r = (w[1] - w[0]) / w[0];
                s2 += r * r;
                cnt += 1;
            }
        }
        if cnt > 0 {
            (s2 / cnt as f64).sqrt().clamp(0.0005, 0.03)
        } else {
            0.002
        }
    } else {
        0.002
    };

    // 10-minute momentum: pick sample closest to 600s ago (at least 180s ago)
    let target_ts = latest_ts.saturating_sub(600);
    let mut best_old: Option<(u64, f64)> = None;
    for &(ts, px) in samples {
        if px <= 0.0 || latest_ts.saturating_sub(ts) < 180 {
            continue;
        }
        match best_old {
            None => best_old = Some((ts, px)),
            Some((prev_ts, _)) => {
                if ts.abs_diff(target_ts) < prev_ts.abs_diff(target_ts) {
                    best_old = Some((ts, px));
                }
            }
        }
    }
    let mom_10m = match best_old {
        Some((_, old_px)) if old_px > 0.0 => (latest_px - old_px) / old_px,
        _ => 0.0,
    };

    (vol_1m, mom_10m)
}

#[derive(Debug, Clone, Copy)]
pub struct MmQuoteDecision {
    pub bid_px: Option<f64>,
    pub ask_px: Option<f64>,
    pub half_spread_pct: f64,
    pub inventory_ratio: f64,
    pub vol_1m_pct: f64,
    pub paused_buy: bool,
    pub paused_sell: bool,
}

/// Computes Avellaneda-Stoikov style skewed bid/ask quotes with volatility widening,
/// 85% directional exposure cap, and optional fast-move adverse-selection pause.
pub fn compute_mm_quote(
    spec: MmPresetSpec,
    mid_px: f64,
    pos_szi: f64,
    max_notional_usd: f64,
    vol_1m: f64,
    mom_10m: f64,
) -> MmQuoteDecision {
    let q = if max_notional_usd > 0.0 && mid_px > 0.0 {
        ((pos_szi * mid_px) / max_notional_usd).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let hs = (spec.base_half_spread + spec.vol_mult * vol_1m.max(0.0))
        .clamp(0.0008, spec.max_half_spread);
    let r_px = mid_px * (1.0 - spec.skew_factor * q);

    let mut bid_px = Some((r_px * (1.0 - hs)).min(mid_px * 0.9994));
    let mut ask_px = Some((r_px * (1.0 + hs)).max(mid_px * 1.0006));
    let mut paused_buy = false;
    let mut paused_sell = false;

    if let Some(th) = spec.mom_pause_threshold {
        // Falling fast & flat or long => don't catch falling knife
        if mom_10m <= -th && pos_szi >= 0.0 {
            bid_px = None;
            paused_buy = true;
        }
        // Pumping fast & flat or short => don't step in front of squeeze
        if mom_10m >= th && pos_szi <= 0.0 {
            ask_px = None;
            paused_sell = true;
        }
    }

    // Hard directional inventory cap (85%): keep profit-taking / reducing side active
    if q >= 0.85 {
        bid_px = None;
    }
    if q <= -0.85 {
        ask_px = None;
    }

    MmQuoteDecision {
        bid_px,
        ask_px,
        half_spread_pct: hs * 100.0,
        inventory_ratio: q,
        vol_1m_pct: vol_1m * 100.0,
        paused_buy,
        paused_sell,
    }
}

pub fn needs_requote(current_px: Option<f64>, target_px: Option<f64>, drift_bps: f64) -> bool {
    match (current_px, target_px) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(cur), Some(tgt)) => {
            if cur <= 0.0 {
                true
            } else {
                ((tgt - cur).abs() / cur) * 10_000.0 >= drift_bps
            }
        }
    }
}

/// Validates and computes `(order_sz, max_notional_usd)` for Hyperliquid Dynamic MM,
/// guaranteeing every buy/sell order clears Hyperliquid's $10 minimum notional.
pub fn validate_hl_mm_order_size(
    coin: &str,
    effective_budget_usd: f64,
    leverage: u32,
    mark_px: f64,
    sz_decimals: u32,
) -> Result<(f64, f64)> {
    if !mark_px.is_finite() || mark_px <= 0.0 {
        return Err(anyhow!("{coin} の価格をまだ取得できていません"));
    }
    let safe_lev = leverage.clamp(1, MAX_HL_LEVERAGE);
    let max_notional = effective_budget_usd * (safe_lev as f64);
    if max_notional < 21.0 {
        let min_budget = (21.0 / safe_lev as f64).ceil();
        return Err(anyhow!(
            "動的 MM には最大建玉 $21 以上が必要です（現在 ${max_notional:.1}）。{}x なら証拠金 ${min_budget:.0} 以上に設定してください。",
            safe_lev
        ));
    }
    let per_order_usd = (max_notional / 8.0).max(10.50);
    let scale = 10_f64.powi(sz_decimals as i32);
    let step_sz = 1.0 / scale;
    let lowest_est_px = mark_px * 0.985;
    let mut sz = ((per_order_usd / mark_px) * scale).floor() / scale;
    if sz * lowest_est_px < 10.10 {
        sz += step_sz;
    }
    if sz * lowest_est_px < 10.05 || sz * mark_px > max_notional * 0.70 {
        return Err(anyhow!(
            "{coin} の動的 MM 注文サイズ（最小 $10）を安全に確保できません。証拠金予算またはレバレッジを少し上げてください。"
        ));
    }
    Ok((sz, max_notional))
}

#[derive(Debug, Clone)]
struct MnCoinScore {
    coin: String,
    score: f64,
    vol_48h: f64,
    funding_apr_pct: f64,
}

#[derive(Debug, Clone)]
pub struct MnTargetAllocation {
    pub coin: String,
    pub is_long: bool,
    pub target_notional_usd: f64,
    pub score: f64,
}

#[derive(Debug, Clone)]
pub struct MnPlan {
    pub top_k: usize,
    pub longs: Vec<MnTargetAllocation>,
    pub shorts: Vec<MnTargetAllocation>,
    pub summary_line: String,
}

#[derive(Debug, Clone, Copy)]
pub struct MnVolBrakeEval {
    pub realized_ann_vol_pct: f64,
    pub scale: f64,
    pub effective_leverage: f64,
    pub active: bool,
}

fn z_normalize(raw: &HashMap<String, f64>) -> HashMap<String, f64> {
    if raw.is_empty() {
        return HashMap::new();
    }
    let n = raw.len() as f64;
    let mean = raw.values().sum::<f64>() / n;
    let var = raw.values().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let std = var.sqrt();
    if std <= 1e-12 {
        return raw.keys().map(|k| (k.clone(), 0.0)).collect();
    }
    raw.iter()
        .map(|(k, v)| (k.clone(), (v - mean) / std))
        .collect()
}

fn completed_hourly_returns(candles: &[HlCandle]) -> Vec<f64> {
    if candles.len() < 3 {
        return Vec::new();
    }
    let comp = &candles[..candles.len() - 1];
    let mut rets = Vec::with_capacity(comp.len().saturating_sub(1));
    for w in comp.windows(2) {
        if w[0].close > 0.0 && w[1].close > 0.0 && w[0].close.is_finite() && w[1].close.is_finite()
        {
            rets.push(w[1].close / w[0].close - 1.0);
        } else {
            rets.push(f64::NAN);
        }
    }
    rets
}

/// Computes BTC-beta-stripped idiosyncratic residual momentum over `win` completed hours,
/// skipping the most recent `skip` hours to avoid short-term reversal noise.
fn compute_beta_residual_score(
    coin_rets: &[f64],
    btc_rets: &[f64],
    win: usize,
    skip: usize,
) -> Option<f64> {
    let avail = coin_rets.len().min(btc_rets.len());
    if avail < win || win <= skip + 8 {
        return None;
    }
    let c_slice = &coin_rets[coin_rets.len() - win..];
    let b_slice = &btc_rets[btc_rets.len() - win..];

    let mut mean_c = 0.0;
    let mut mean_b = 0.0;
    let mut cnt = 0usize;
    for (&rc, &rb) in c_slice.iter().zip(b_slice.iter()) {
        if rc.is_finite() && rb.is_finite() {
            mean_c += rc;
            mean_b += rb;
            cnt += 1;
        }
    }
    if cnt < (win * 65) / 100 {
        return None;
    }
    mean_c /= cnt as f64;
    mean_b /= cnt as f64;

    let mut cov = 0.0;
    let mut var_b = 0.0;
    for (&rc, &rb) in c_slice.iter().zip(b_slice.iter()) {
        if rc.is_finite() && rb.is_finite() {
            let dc = rc - mean_c;
            let db = rb - mean_b;
            cov += dc * db;
            var_b += db * db;
        }
    }
    let beta = if var_b > 1e-12 {
        (cov / var_b).clamp(0.2, 2.8)
    } else {
        1.0
    };

    let end_idx = win.saturating_sub(skip);
    let mut resid_sum = 0.0;
    let mut resid_sq = 0.0;
    let mut r_cnt = 0usize;
    for idx in 0..end_idx {
        let rc = c_slice[idx];
        let rb = b_slice[idx];
        if rc.is_finite() && rb.is_finite() {
            let eps = rc - beta * rb;
            resid_sum += eps;
            resid_sq += eps * eps;
            r_cnt += 1;
        }
    }
    if r_cnt < 8 {
        return None;
    }
    let resid_vol = (resid_sq / r_cnt as f64).sqrt().max(0.002);
    Some(resid_sum / resid_vol)
}

/// Evaluates the ex-ante 7-day (168h) realized annualized volatility of a planned MN basket
/// at `base_leverage`, returning an asymmetric brake scale (`<= 1.0`) that smoothly dials
/// exposure down toward `1.0x` ONLY during high-volatility storms (`> threshold_ann_vol_pct`).
pub fn compute_mn_vol_brake(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    plan: &MnPlan,
    target_gross_usd: f64,
    base_leverage: f64,
    threshold_ann_vol_pct: f64,
) -> MnVolBrakeEval {
    let base_lev = base_leverage.max(1.0);
    let fallback = MnVolBrakeEval {
        realized_ann_vol_pct: 0.0,
        scale: 1.0,
        effective_leverage: base_lev,
        active: false,
    };
    if target_gross_usd <= 1e-6 || threshold_ann_vol_pct <= 1.0 {
        return fallback;
    }

    let mut leg_series: Vec<(f64, Vec<f64>)> = Vec::with_capacity(plan.longs.len() + plan.shorts.len());
    let mut min_len = usize::MAX;
    for leg in plan.longs.iter().chain(plan.shorts.iter()) {
        let Some(bars) = candles_by_coin.get(&leg.coin) else {
            return fallback;
        };
        let rets = completed_hourly_returns(bars);
        if rets.len() < 48 {
            return fallback;
        }
        min_len = min_len.min(rets.len());
        let sign = if leg.is_long { 1.0 } else { -1.0 };
        // Weight as a fraction of equity at `base_leverage` (0.90 matches effective_budget cap)
        let weight = sign * (leg.target_notional_usd / target_gross_usd) * 0.90 * base_lev;
        leg_series.push((weight, rets));
    }

    let win = min_len.min(168);
    if win < 48 {
        return fallback;
    }

    let mut s2_sum = 0.0;
    let mut cnt = 0usize;
    for offset in 0..win {
        let mut port_ret = 0.0;
        let mut valid_bar = true;
        for (weight, rets) in &leg_series {
            let r = rets[rets.len() - win + offset];
            if !r.is_finite() {
                valid_bar = false;
                break;
            }
            port_ret += weight * r;
        }
        if valid_bar {
            s2_sum += port_ret * port_ret;
            cnt += 1;
        }
    }
    if cnt < 24 {
        return fallback;
    }

    let realized_ann_vol_pct = (s2_sum / cnt as f64).sqrt() * (8760.0_f64).sqrt() * 100.0;
    if realized_ann_vol_pct > threshold_ann_vol_pct {
        let min_scale = (1.0 / base_lev).clamp(0.33, 1.0);
        let scale = (threshold_ann_vol_pct / realized_ann_vol_pct).clamp(min_scale, 1.0);
        MnVolBrakeEval {
            realized_ann_vol_pct,
            scale,
            effective_leverage: base_lev * scale,
            active: scale < 0.999,
        }
    } else {
        MnVolBrakeEval {
            realized_ann_vol_pct,
            scale: 1.0,
            effective_leverage: base_lev,
            active: false,
        }
    }
}

/// Ex-ante 7-day annualized basket volatility threshold above which the MN Vol-Brake dials down leverage.
pub const DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT: f64 = 35.0;
pub const MN_BASKET_TRAIL_ACTIVATE_PCT: f64 = 2.0;
pub const MN_BASKET_TRAIL_PULLBACK_PCT: f64 = 0.7;
pub const MN_BASKET_STOP_LOSS_PCT: f64 = 2.5;

/// User-customizable per-plan parameters for all Hyperliquid strategies.
/// Every field defaults to the battle-tested standard and is clamped safely via `sanitize()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HlStrategyParams {
    // 1. Market Neutral v2.5
    pub mn_vol_brake_threshold_pct: f64,
    pub mn_profit_lock_enabled: bool,
    pub mn_trail_activate_pct: f64,
    pub mn_trail_pullback_pct: f64,
    pub mn_basket_sl_pct: f64,
    // 2. Macro Trend (7d+14d TSMOM)
    pub macro_threshold_pct: f64,
    pub macro_hard_stop_pct: f64,
    pub macro_trailing_stop_pct: f64,
    pub macro_cooldown_hours: u64,
    // 3. Wick Catcher Sniper
    pub wick_drop_pct: f64,
    pub wick_tp_pct: f64,
    pub wick_sl_pct: f64,
    pub wick_timeout_hours: u64,
    // 4. Dip Buyer (EMA60 + RSI14)
    pub dip_entry_rsi: f64,
    pub dip_exit_rsi: f64,
    pub dip_trail_pct: f64,
    pub dip_sl_pct: f64,
    // 5. BB Reversion
    pub bb_sigma: f64,
    pub bb_max_4h_move_pct: f64,
    pub bb_sl_pct: f64,
    pub bb_timeout_hours: u64,
    // 6. Pair Trade (alt/BTC)
    pub pair_entry_z: f64,
    pub pair_exit_z: f64,
    pub pair_sl_z: f64,
    pub pair_timeout_hours: u64,
    // 7. Short Trend (20h Donchian)
    pub trend_trail_pct: f64,
    pub trend_sl_pct: f64,
    pub trend_cooldown_hours: u64,
    // 8. Funding Rate Short
    pub funding_entry_apr_pct: f64,
    pub funding_exit_apr_pct: f64,
    pub funding_sl_pct: f64,
    // 9. Predictive 7-Coin Auto-Switcher
    pub auto_predict_allow_calm_grid: bool,
    pub auto_predict_min_er: f64,
    pub auto_predict_calm_hours: u32,
    pub auto_predict_risk_pct: f64,
    pub auto_predict_sl_atr_mult: f64,
    pub auto_predict_trail_atr_mult: f64,
    pub auto_predict_grid_stop_pct: f64,
    pub auto_predict_cooldown_hours: u32,
    // 10. Directional / Biased Grid (EMA168)
    pub dir_grid_ema_band_pct: f64,
    // 11. Short-Term Reversal Basket (24-48h)
    pub rev_max_drop_24h_pct: f64,
    // 12. Cash & Carry (Spot Long + Perp Short Delta-Neutral FR)
    pub cc_entry_apr_pct: f64,
    pub cc_exit_apr_pct: f64,
    pub cc_max_basis_cost_pct: f64,
}

impl Default for HlStrategyParams {
    fn default() -> Self {
        Self {
            mn_vol_brake_threshold_pct: DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT,
            mn_profit_lock_enabled: true,
            mn_trail_activate_pct: MN_BASKET_TRAIL_ACTIVATE_PCT,
            mn_trail_pullback_pct: MN_BASKET_TRAIL_PULLBACK_PCT,
            mn_basket_sl_pct: MN_BASKET_STOP_LOSS_PCT,
            macro_threshold_pct: 6.0,
            macro_hard_stop_pct: MACRO_TREND_HARD_STOP_PCT,
            macro_trailing_stop_pct: MACRO_TREND_TRAILING_STOP_PCT,
            macro_cooldown_hours: 24,
            wick_drop_pct: 4.0,
            wick_tp_pct: 3.0,
            wick_sl_pct: 2.5,
            wick_timeout_hours: 6,
            dip_entry_rsi: 35.0,
            dip_exit_rsi: 68.0,
            dip_trail_pct: 4.0,
            dip_sl_pct: 3.5,
            bb_sigma: 2.2,
            bb_max_4h_move_pct: 6.0,
            bb_sl_pct: 2.5,
            bb_timeout_hours: 24,
            pair_entry_z: 2.3,
            pair_exit_z: 0.35,
            pair_sl_z: 4.2,
            pair_timeout_hours: 72,
            trend_trail_pct: 3.0,
            trend_sl_pct: 2.5,
            trend_cooldown_hours: 4,
            funding_entry_apr_pct: 25.0,
            funding_exit_apr_pct: 5.0,
            funding_sl_pct: 5.5,
            auto_predict_allow_calm_grid: true,
            auto_predict_min_er: 0.42,
            auto_predict_calm_hours: 8,
            auto_predict_risk_pct: 3.5,
            auto_predict_sl_atr_mult: 2.2,
            auto_predict_trail_atr_mult: 3.2,
            auto_predict_grid_stop_pct: 2.0,
            auto_predict_cooldown_hours: 4,
            dir_grid_ema_band_pct: 0.75,
            rev_max_drop_24h_pct: 15.0,
            cc_entry_apr_pct: 12.0,
            cc_exit_apr_pct: 2.0,
            cc_max_basis_cost_pct: 0.35,
        }
    }
}

fn clamp_finite(val: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        fallback
    }
}

impl HlStrategyParams {
    pub fn sanitize(&mut self) {
        let d = Self::default();
        self.mn_vol_brake_threshold_pct =
            clamp_finite(self.mn_vol_brake_threshold_pct, 15.0, 80.0, d.mn_vol_brake_threshold_pct);
        self.mn_trail_activate_pct =
            clamp_finite(self.mn_trail_activate_pct, 0.5, 10.0, d.mn_trail_activate_pct);
        self.mn_trail_pullback_pct =
            clamp_finite(self.mn_trail_pullback_pct, 0.2, 5.0, d.mn_trail_pullback_pct);
        self.mn_basket_sl_pct =
            clamp_finite(self.mn_basket_sl_pct, 0.5, 10.0, d.mn_basket_sl_pct);

        self.macro_threshold_pct =
            clamp_finite(self.macro_threshold_pct, 0.5, 15.0, d.macro_threshold_pct);
        self.macro_hard_stop_pct =
            clamp_finite(self.macro_hard_stop_pct, 2.0, 15.0, d.macro_hard_stop_pct);
        self.macro_trailing_stop_pct =
            clamp_finite(self.macro_trailing_stop_pct, 2.0, 18.0, d.macro_trailing_stop_pct);
        self.macro_cooldown_hours = self.macro_cooldown_hours.clamp(1, 24);

        self.wick_drop_pct = clamp_finite(self.wick_drop_pct, 1.5, 12.0, d.wick_drop_pct);
        self.wick_tp_pct = clamp_finite(self.wick_tp_pct, 0.8, 10.0, d.wick_tp_pct);
        self.wick_sl_pct = clamp_finite(self.wick_sl_pct, 1.0, 10.0, d.wick_sl_pct);
        self.wick_timeout_hours = self.wick_timeout_hours.clamp(1, 24);

        self.dip_entry_rsi = clamp_finite(self.dip_entry_rsi, 20.0, 48.0, d.dip_entry_rsi);
        self.dip_exit_rsi = clamp_finite(self.dip_exit_rsi, 55.0, 85.0, d.dip_exit_rsi);
        self.dip_trail_pct = clamp_finite(self.dip_trail_pct, 1.5, 10.0, d.dip_trail_pct);
        self.dip_sl_pct = clamp_finite(self.dip_sl_pct, 1.5, 10.0, d.dip_sl_pct);

        self.bb_sigma = clamp_finite(self.bb_sigma, 1.5, 3.5, d.bb_sigma);
        self.bb_max_4h_move_pct =
            clamp_finite(self.bb_max_4h_move_pct, 2.0, 15.0, d.bb_max_4h_move_pct);
        self.bb_sl_pct = clamp_finite(self.bb_sl_pct, 1.0, 8.0, d.bb_sl_pct);
        self.bb_timeout_hours = self.bb_timeout_hours.clamp(4, 72);

        self.pair_entry_z = clamp_finite(self.pair_entry_z, 1.2, 3.5, d.pair_entry_z);
        self.pair_exit_z = clamp_finite(self.pair_exit_z, 0.05, 1.0, d.pair_exit_z);
        self.pair_sl_z = clamp_finite(self.pair_sl_z, 2.5, 6.0, d.pair_sl_z);
        if self.pair_sl_z <= self.pair_entry_z + 0.5 {
            self.pair_sl_z = (self.pair_entry_z + 1.0).min(6.0);
        }
        self.pair_timeout_hours = self.pair_timeout_hours.clamp(12, 168);

        self.trend_trail_pct = clamp_finite(self.trend_trail_pct, 1.0, 10.0, d.trend_trail_pct);
        self.trend_sl_pct = clamp_finite(self.trend_sl_pct, 1.0, 8.0, d.trend_sl_pct);
        self.trend_cooldown_hours = self.trend_cooldown_hours.clamp(1, 12);

        self.funding_entry_apr_pct =
            clamp_finite(self.funding_entry_apr_pct, 10.0, 100.0, d.funding_entry_apr_pct);
        self.funding_exit_apr_pct =
            clamp_finite(self.funding_exit_apr_pct, 0.0, 30.0, d.funding_exit_apr_pct);
        if self.funding_exit_apr_pct >= self.funding_entry_apr_pct {
            self.funding_exit_apr_pct = (self.funding_entry_apr_pct - 5.0).max(0.0);
        }
        self.funding_sl_pct = clamp_finite(self.funding_sl_pct, 2.0, 15.0, d.funding_sl_pct);

        self.auto_predict_min_er =
            clamp_finite(self.auto_predict_min_er, 0.18, 0.65, d.auto_predict_min_er);
        self.auto_predict_calm_hours = self.auto_predict_calm_hours.clamp(4, 24);
        self.auto_predict_risk_pct =
            clamp_finite(self.auto_predict_risk_pct, 1.5, 6.0, d.auto_predict_risk_pct);
        self.auto_predict_sl_atr_mult = clamp_finite(
            self.auto_predict_sl_atr_mult,
            1.5,
            4.0,
            d.auto_predict_sl_atr_mult,
        );
        self.auto_predict_trail_atr_mult = clamp_finite(
            self.auto_predict_trail_atr_mult,
            2.0,
            6.0,
            d.auto_predict_trail_atr_mult,
        );
        self.auto_predict_grid_stop_pct = clamp_finite(
            self.auto_predict_grid_stop_pct,
            1.0,
            5.0,
            d.auto_predict_grid_stop_pct,
        );
        self.auto_predict_cooldown_hours = self.auto_predict_cooldown_hours.clamp(1, 12);

        self.dir_grid_ema_band_pct =
            clamp_finite(self.dir_grid_ema_band_pct, 0.0, 3.0, d.dir_grid_ema_band_pct);
        self.rev_max_drop_24h_pct =
            clamp_finite(self.rev_max_drop_24h_pct, 5.0, 35.0, d.rev_max_drop_24h_pct);
        self.cc_entry_apr_pct = clamp_finite(self.cc_entry_apr_pct, 3.0, 100.0, d.cc_entry_apr_pct);
        self.cc_exit_apr_pct = clamp_finite(self.cc_exit_apr_pct, -20.0, 50.0, d.cc_exit_apr_pct);
        if self.cc_exit_apr_pct >= self.cc_entry_apr_pct {
            self.cc_exit_apr_pct = (self.cc_entry_apr_pct - 3.0).max(-20.0);
        }
        self.cc_max_basis_cost_pct =
            clamp_finite(self.cc_max_basis_cost_pct, 0.05, 2.0, d.cc_max_basis_cost_pct);
    }
}

/// Evaluates MN basket intraday profit-lock & protective stop-loss using custom parameters.
pub fn check_mn_basket_exit_with_params(
    basket_pnl_pct: f64,
    peak_pnl_pct: f64,
    params: &HlStrategyParams,
) -> (bool, &'static str) {
    if !params.mn_profit_lock_enabled || !basket_pnl_pct.is_finite() || !peak_pnl_pct.is_finite() {
        return (false, "");
    }
    if basket_pnl_pct <= -params.mn_basket_sl_pct {
        return (true, "バスケット防御損切");
    }
    if peak_pnl_pct >= params.mn_trail_activate_pct
        && basket_pnl_pct <= peak_pnl_pct - params.mn_trail_pullback_pct
    {
        return (true, "バスケット勝ち逃げトレール利確");
    }
    (false, "")
}

/// Evaluates MN basket intraday profit-lock & protective stop-loss with standard defaults.
pub fn check_mn_basket_exit(basket_pnl_pct: f64, peak_pnl_pct: f64) -> (bool, &'static str) {
    check_mn_basket_exit_with_params(basket_pnl_pct, peak_pnl_pct, &HlStrategyParams::default())
}

#[derive(Debug, Clone, Copy)]
pub struct MnVolBrakeOpts {
    pub enabled: bool,
    pub base_leverage: f64,
    pub threshold_ann_vol_pct: f64,
}

#[derive(Debug, Clone)]
pub struct BrakedMnPlan {
    pub plan: MnPlan,
    pub vol_brake: MnVolBrakeEval,
    pub brake_active: bool,
    pub effective_leverage: f64,
    pub summary_with_brake: String,
}

fn compute_vol_48h_from_comp(comp: &[HlCandle]) -> Option<f64> {
    let n = comp.len();
    if n < 49 {
        return None;
    }
    let mut s2_sum = 0.0;
    let mut cnt = 0usize;
    for idx in (n - 48)..n {
        let prev = comp[idx - 1].close;
        let cur = comp[idx].close;
        if prev > 0.0 && cur > 0.0 {
            let r = (cur - prev) / prev;
            s2_sum += r * r;
            cnt += 1;
        }
    }
    if cnt < 24 {
        None
    } else {
        Some((s2_sum / cnt as f64).sqrt().max(0.002))
    }
}

fn apply_vol_brake_with_builder<F>(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    base_target_gross_usd: f64,
    brake: MnVolBrakeOpts,
    build_plan: F,
) -> Result<BrakedMnPlan>
where
    F: Fn(f64) -> Result<MnPlan>,
{
    let base_lev = brake.base_leverage.max(1.0);
    let base_plan = build_plan(base_target_gross_usd)?;
    let vol_brake = compute_mn_vol_brake(
        candles_by_coin,
        &base_plan,
        base_target_gross_usd,
        base_lev,
        brake.threshold_ann_vol_pct,
    );
    let brake_active = brake.enabled && vol_brake.active;
    let effective_leverage = if brake.enabled {
        vol_brake.effective_leverage
    } else {
        base_lev
    };
    let plan = if brake_active {
        let braked_gross = (base_target_gross_usd * vol_brake.scale).max(48.0);
        build_plan(braked_gross).unwrap_or(base_plan)
    } else {
        base_plan
    };
    let summary_with_brake = if brake_active {
        format!(
            "{} | ⚡ボラ減速 {:.2}x (7dボラ {:.0}%)",
            plan.summary_line, effective_leverage, vol_brake.realized_ann_vol_pct
        )
    } else {
        plan.summary_line.clone()
    };

    Ok(BrakedMnPlan {
        plan,
        vol_brake,
        brake_active,
        effective_leverage,
        summary_with_brake,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_ls_basket_from_ranked(
    mut ranked: Vec<MnCoinScore>,
    allow_long: &dyn Fn(&str) -> bool,
    allow_short: &dyn Fn(&str) -> bool,
    current_positions_signed: &HashMap<String, f64>,
    target_gross_usd: f64,
    top_k: usize,
    buffer_k: usize,
    summary_prefix: &str,
) -> MnPlan {
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.coin.cmp(&b.coin))
    });

    let n_ranked = ranked.len();
    let rank_index: HashMap<String, usize> = ranked
        .iter()
        .enumerate()
        .map(|(idx, s)| (s.coin.clone(), idx))
        .collect();

    let mut chosen_longs: Vec<String> = Vec::new();
    let mut chosen_shorts: Vec<String> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();

    // 1. Keep existing positions that still pass hysteresis buffer + FR + eligibility filters
    let mut existing_long_candidates: Vec<(usize, String)> = Vec::new();
    let mut existing_short_candidates: Vec<(usize, String)> = Vec::new();
    for (coin, &szi) in current_positions_signed {
        let Some(&idx) = rank_index.get(coin) else {
            continue;
        };
        let fr = ranked[idx].funding_apr_pct;
        if szi > 1e-12 && idx < top_k + buffer_k && fr <= 80.0 && allow_long(coin) {
            existing_long_candidates.push((idx, coin.clone()));
        } else if szi < -1e-12
            && idx >= n_ranked.saturating_sub(top_k + buffer_k)
            && fr >= -80.0
            && allow_short(coin)
        {
            existing_short_candidates.push((idx, coin.clone()));
        }
    }
    existing_long_candidates.sort_by_key(|(idx, _)| *idx);
    existing_short_candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

    for (_, c) in existing_long_candidates {
        if chosen_longs.len() < top_k && used.insert(c.clone()) {
            chosen_longs.push(c);
        }
    }
    for (_, c) in existing_short_candidates {
        if chosen_shorts.len() < top_k && used.insert(c.clone()) {
            chosen_shorts.push(c);
        }
    }

    // 2. Fill remaining long slots (FR + side eligibility, then relaxed fallback)
    for pass in 0..3 {
        if chosen_longs.len() >= top_k {
            break;
        }
        for item in &ranked {
            if chosen_longs.len() >= top_k {
                break;
            }
            if used.contains(&item.coin) {
                continue;
            }
            let ok = match pass {
                0 => item.funding_apr_pct <= 80.0 && allow_long(&item.coin),
                1 => allow_long(&item.coin),
                _ => true,
            };
            if ok && used.insert(item.coin.clone()) {
                chosen_longs.push(item.coin.clone());
            }
        }
    }

    // 3. Fill remaining short slots (FR + side eligibility, then relaxed fallback)
    for pass in 0..3 {
        if chosen_shorts.len() >= top_k {
            break;
        }
        for item in ranked.iter().rev() {
            if chosen_shorts.len() >= top_k {
                break;
            }
            if used.contains(&item.coin) {
                continue;
            }
            let ok = match pass {
                0 => item.funding_apr_pct >= -80.0 && allow_short(&item.coin),
                1 => allow_short(&item.coin),
                _ => true,
            };
            if ok && used.insert(item.coin.clone()) {
                chosen_shorts.push(item.coin.clone());
            }
        }
    }

    // 4. Volatility-neutral L/S Risk Parity (40%..60% clamped) + within-side inverse-vol weighting
    //    with strict $10.50 floor per leg.
    let floor_usd = 10.50;
    let side_weighted_vol = |coins: &[String]| -> f64 {
        let inv_vols: Vec<(f64, f64)> = coins
            .iter()
            .map(|c| {
                let v = ranked[rank_index[c]].vol_48h.max(0.002);
                (1.0 / v, v)
            })
            .collect();
        let inv_sum: f64 = inv_vols.iter().map(|(iv, _)| *iv).sum::<f64>().max(1e-9);
        inv_vols.iter().map(|(iv, v)| (*iv / inv_sum) * *v).sum::<f64>()
    };
    let vol_long = side_weighted_vol(&chosen_longs);
    let vol_short = side_weighted_vol(&chosen_shorts);
    let min_side_frac = (floor_usd * (top_k as f64) / target_gross_usd).clamp(0.40, 0.50);
    let max_side_frac = 1.0 - min_side_frac;
    let raw_long_frac = if vol_long + vol_short > 1e-12 {
        vol_short / (vol_long + vol_short)
    } else {
        0.5
    };
    let long_frac = raw_long_frac.clamp(min_side_frac, max_side_frac);
    let long_side_usd = target_gross_usd * long_frac;
    let short_side_usd = target_gross_usd * (1.0 - long_frac);

    let allocate_side =
        |coins: &[String], is_long: bool, side_usd: f64| -> Vec<MnTargetAllocation> {
            let k = coins.len();
            let excess = (side_usd - floor_usd * k as f64).max(0.0);
            let inv_vols: Vec<f64> = coins
                .iter()
                .map(|c| {
                    let idx = rank_index[c];
                    1.0 / ranked[idx].vol_48h.max(0.002)
                })
                .collect();
            let inv_sum: f64 = inv_vols.iter().sum::<f64>().max(1e-9);
            coins
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let idx = rank_index[c];
                    let ntl = floor_usd + excess * (inv_vols[i] / inv_sum);
                    MnTargetAllocation {
                        coin: c.clone(),
                        is_long,
                        target_notional_usd: ntl,
                        score: ranked[idx].score,
                    }
                })
                .collect()
        };

    let longs = allocate_side(&chosen_longs, true, long_side_usd);
    let shorts = allocate_side(&chosen_shorts, false, short_side_usd);

    let l_pct = (long_frac * 100.0).round() as u32;
    let s_pct = 100u32.saturating_sub(l_pct);
    let l_str = longs
        .iter()
        .map(|a| format!("{}({:+.2})", a.coin, a.score))
        .collect::<Vec<_>>()
        .join(", ");
    let s_str = shorts
        .iter()
        .map(|a| format!("{}({:+.2})", a.coin, a.score))
        .collect::<Vec<_>>()
        .join(", ");
    let summary_line = format!("{summary_prefix}LONG({l_pct}%): {l_str} | SHORT({s_pct}%): {s_str}");

    MnPlan {
        top_k,
        longs,
        shorts,
        summary_line,
    }
}

/// Evaluates `compute_mn_plan` and applies the asymmetric 7-day basket Vol-Brake in a single shared
/// path used by both Live MN (`live.rs`) and Paper Simulator MN (`simulator.rs`).
pub fn compute_mn_plan_with_vol_brake(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    funding_apr_by_coin: &HashMap<String, f64>,
    current_positions_signed: &HashMap<String, f64>,
    base_target_gross_usd: f64,
    buffer_k: usize,
    brake: MnVolBrakeOpts,
) -> Result<BrakedMnPlan> {
    apply_vol_brake_with_builder(candles_by_coin, base_target_gross_usd, brake, |gross| {
        compute_mn_plan(
            candles_by_coin,
            funding_apr_by_coin,
            current_positions_signed,
            gross,
            buffer_k,
        )
    })
}

/// Evaluates `compute_reversal_plan` and applies the asymmetric 7-day basket Vol-Brake.
pub fn compute_reversal_plan_with_vol_brake(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    funding_apr_by_coin: &HashMap<String, f64>,
    current_positions_signed: &HashMap<String, f64>,
    base_target_gross_usd: f64,
    buffer_k: usize,
    max_drop_24h_pct: f64,
    brake: MnVolBrakeOpts,
) -> Result<BrakedMnPlan> {
    apply_vol_brake_with_builder(candles_by_coin, base_target_gross_usd, brake, |gross| {
        compute_reversal_plan(
            candles_by_coin,
            funding_apr_by_coin,
            current_positions_signed,
            gross,
            buffer_k,
            max_drop_24h_pct,
        )
    })
}

/// Computes a volatility-neutral Multi-Factor Market Neutral basket plan across the 12 core liquid coins.
///
/// - Uses completed 1h candles only (excludes last forming candle).
/// - Combines 50% Multi-Skip Momentum (72h/168h/336h), 40% BTC-beta-stripped Residual Momentum
///   (168h/336h skip 12h), and 10% Low-Volatility Defensive Quality (`-ln(vol_48h)`).
/// - Filters extreme funding headwinds (> +80% APR for longs, < -80% APR for shorts).
/// - Applies hysteresis buffer (`buffer_k`) to existing holdings to suppress turnover costs.
/// - Allocates 40%..60% Volatility Risk Parity L/S split + within-side inverse-vol weights
///   while guaranteeing >= $10.50 notional per leg.
pub fn compute_mn_plan(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    funding_apr_by_coin: &HashMap<String, f64>,
    current_positions_signed: &HashMap<String, f64>,
    target_gross_usd: f64,
    buffer_k: usize,
) -> Result<MnPlan> {
    if !target_gross_usd.is_finite() || target_gross_usd < 46.0 {
        return Err(anyhow!(
            "マーケットニュートラル (2L/2S) は合計建玉 $46 以上が必要です（現在 ${target_gross_usd:.1}）。証拠金 $30 × 2x (= $60) 以上に設定してください。"
        ));
    }
    let top_k = if target_gross_usd >= 96.0 { 3 } else { 2 };

    let btc_rets = candles_by_coin
        .get("BTC")
        .map(|bars| completed_hourly_returns(bars))
        .unwrap_or_default();

    let mut raw_s1: HashMap<String, f64> = HashMap::new();
    let mut raw_s2: HashMap<String, f64> = HashMap::new();
    let mut raw_s3: HashMap<String, f64> = HashMap::new();
    let mut raw_resid: HashMap<String, f64> = HashMap::new();
    let mut raw_low_vol: HashMap<String, f64> = HashMap::new();
    let mut vols: HashMap<String, f64> = HashMap::new();
    let mut valid_coins: Vec<String> = Vec::new();
    let mut has_nonzero_resid = false;

    for &coin in MN_UNIVERSE_COINS {
        let Some(candles) = candles_by_coin.get(coin) else {
            continue;
        };
        // Exclude last forming candle; need at least 175 completed candles for 168h signal
        if candles.len() < 176 {
            continue;
        }
        let comp = &candles[..candles.len() - 1];
        let n = comp.len();
        let Some(vol_48h) = compute_vol_48h_from_comp(comp) else {
            continue;
        };

        let p_m4 = comp[n - 5].close;
        let p_m12 = comp[n - 13].close;
        let p_m72 = comp[n - 73].close;
        let p_m168 = comp[n - 169].close;
        if p_m4 <= 0.0 || p_m12 <= 0.0 || p_m72 <= 0.0 || p_m168 <= 0.0 {
            continue;
        }

        let s1 = (p_m4 / p_m72 - 1.0) / vol_48h;
        let s2 = (p_m12 / p_m168 - 1.0) / vol_48h;
        let s3 = if n >= 338 && comp[n - 337].close > 0.0 {
            (p_m12 / comp[n - 337].close - 1.0) / vol_48h
        } else {
            s2
        };

        // BTC-beta-stripped idiosyncratic residual momentum (average of 168h & 336h, skip 12h)
        let resid = if !btc_rets.is_empty() {
            let coin_rets = completed_hourly_returns(candles);
            let r168 = compute_beta_residual_score(&coin_rets, &btc_rets, 168, 12);
            let r336 = compute_beta_residual_score(&coin_rets, &btc_rets, 336, 12);
            match (r168, r336) {
                (Some(a), Some(b)) => 0.5 * (a + b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => 0.0,
            }
        } else {
            0.0
        };
        if resid.abs() > 1e-9 {
            has_nonzero_resid = true;
        }

        raw_s1.insert(coin.to_string(), s1);
        raw_s2.insert(coin.to_string(), s2);
        raw_s3.insert(coin.to_string(), s3);
        raw_resid.insert(coin.to_string(), resid);
        raw_low_vol.insert(coin.to_string(), -vol_48h.ln());
        vols.insert(coin.to_string(), vol_48h);
        valid_coins.push(coin.to_string());
    }

    if valid_coins.len() < top_k * 2 + 2 {
        return Err(anyhow!(
            "マーケットニュートラル計算用の 1 時間足データが不足しています（有効 {}/{} 銘柄）",
            valid_coins.len(),
            MN_UNIVERSE_COINS.len()
        ));
    }

    let z1 = z_normalize(&raw_s1);
    let z2 = z_normalize(&raw_s2);
    let z3 = z_normalize(&raw_s3);

    let mut mom_raw: HashMap<String, f64> = HashMap::new();
    for c in &valid_coins {
        let sc = 0.25 * z1.get(c).copied().unwrap_or(0.0)
            + 0.50 * z2.get(c).copied().unwrap_or(0.0)
            + 0.25 * z3.get(c).copied().unwrap_or(0.0);
        mom_raw.insert(c.clone(), sc);
    }
    let z_mom = z_normalize(&mom_raw);
    let z_res = z_normalize(&raw_resid);
    let z_lv = z_normalize(&raw_low_vol);

    let mut combined_raw: HashMap<String, f64> = HashMap::new();
    for c in &valid_coins {
        let sc = if has_nonzero_resid {
            0.50 * z_mom.get(c).copied().unwrap_or(0.0)
                + 0.40 * z_res.get(c).copied().unwrap_or(0.0)
                + 0.10 * z_lv.get(c).copied().unwrap_or(0.0)
        } else {
            0.90 * z_mom.get(c).copied().unwrap_or(0.0)
                + 0.10 * z_lv.get(c).copied().unwrap_or(0.0)
        };
        combined_raw.insert(c.clone(), sc);
    }
    let z_final = z_normalize(&combined_raw);

    let ranked: Vec<MnCoinScore> = valid_coins
        .iter()
        .map(|c| MnCoinScore {
            coin: c.clone(),
            score: z_final.get(c).copied().unwrap_or(0.0),
            vol_48h: vols.get(c).copied().unwrap_or(0.01),
            funding_apr_pct: funding_apr_by_coin.get(c).copied().unwrap_or(0.0),
        })
        .collect();

    Ok(build_ls_basket_from_ranked(
        ranked,
        &|_| true,
        &|_| true,
        current_positions_signed,
        target_gross_usd,
        top_k,
        buffer_k,
        "",
    ))
}

/// Computes a 24-48h Short-Term Reversal L/S basket across `MN_UNIVERSE_COINS` (short recent winners,
/// long recent oversold losers), stripped of BTC-beta and guarded against extreme falling knives.
pub fn compute_reversal_plan(
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    funding_apr_by_coin: &HashMap<String, f64>,
    current_positions_signed: &HashMap<String, f64>,
    target_gross_usd: f64,
    buffer_k: usize,
    max_drop_24h_pct: f64,
) -> Result<MnPlan> {
    if !target_gross_usd.is_finite() || target_gross_usd < 46.0 {
        return Err(anyhow!(
            "短期平均回帰バスケット (2L/2S) は合計建玉 $46 以上が必要です（現在 ${target_gross_usd:.1}）。証拠金 $30 × 2x (= $60) 以上に設定してください。"
        ));
    }
    let top_k = if target_gross_usd >= 96.0 { 3 } else { 2 };
    let btc_rets = candles_by_coin
        .get("BTC")
        .map(|bars| completed_hourly_returns(bars))
        .unwrap_or_default();

    let mut raw_ext: HashMap<String, f64> = HashMap::new();
    let mut raw_resid: HashMap<String, f64> = HashMap::new();
    let mut vols: HashMap<String, f64> = HashMap::new();
    let mut ret_24h_pct: HashMap<String, f64> = HashMap::new();
    let mut valid_coins: Vec<String> = Vec::new();
    let mut has_nonzero_resid = false;

    for &coin in MN_UNIVERSE_COINS {
        let Some(candles) = candles_by_coin.get(coin) else {
            continue;
        };
        if candles.len() < 53 {
            continue;
        }
        let comp = &candles[..candles.len() - 1];
        let n = comp.len();
        let Some(vol_48h) = compute_vol_48h_from_comp(comp) else {
            continue;
        };
        let p_now = comp[n - 1].close;
        let p_24 = comp[n - 25].close;
        let p_48 = comp[n - 49].close;
        if p_now <= 0.0 || p_24 <= 0.0 || p_48 <= 0.0 {
            continue;
        }
        let r24 = p_now / p_24 - 1.0;
        let r48 = p_now / p_48 - 1.0;
        let ext = (0.60 * r24 + 0.40 * r48) / vol_48h;
        let resid = if !btc_rets.is_empty() {
            let coin_rets = completed_hourly_returns(candles);
            compute_beta_residual_score(&coin_rets, &btc_rets, 48, 0).unwrap_or(0.0)
        } else {
            0.0
        };
        if resid.abs() > 1e-9 {
            has_nonzero_resid = true;
        }
        raw_ext.insert(coin.to_string(), ext);
        raw_resid.insert(coin.to_string(), resid);
        vols.insert(coin.to_string(), vol_48h);
        ret_24h_pct.insert(coin.to_string(), r24 * 100.0);
        valid_coins.push(coin.to_string());
    }

    if valid_coins.len() < top_k * 2 + 2 {
        return Err(anyhow!(
            "短期平均回帰バスケット用の 1 時間足データが不足しています（有効 {}/{} 銘柄）",
            valid_coins.len(),
            MN_UNIVERSE_COINS.len()
        ));
    }

    let z_ext = z_normalize(&raw_ext);
    let z_res = z_normalize(&raw_resid);
    let mut rev_raw: HashMap<String, f64> = HashMap::new();
    for c in &valid_coins {
        let overext = if has_nonzero_resid {
            0.50 * z_ext.get(c).copied().unwrap_or(0.0)
                + 0.50 * z_res.get(c).copied().unwrap_or(0.0)
        } else {
            z_ext.get(c).copied().unwrap_or(0.0)
        };
        // Negate: oversold losers get positive score (LONG), overbought winners get negative score (SHORT).
        rev_raw.insert(c.clone(), -overext);
    }
    let z_final = z_normalize(&rev_raw);
    let ranked: Vec<MnCoinScore> = valid_coins
        .iter()
        .map(|c| MnCoinScore {
            coin: c.clone(),
            score: z_final.get(c).copied().unwrap_or(0.0),
            vol_48h: vols.get(c).copied().unwrap_or(0.01),
            funding_apr_pct: funding_apr_by_coin.get(c).copied().unwrap_or(0.0),
        })
        .collect();

    let max_drop = max_drop_24h_pct.clamp(5.0, 35.0);
    Ok(build_ls_basket_from_ranked(
        ranked,
        &|coin| ret_24h_pct.get(coin).copied().unwrap_or(0.0) > -max_drop,
        &|coin| ret_24h_pct.get(coin).copied().unwrap_or(0.0) < 25.0,
        current_positions_signed,
        target_gross_usd,
        top_k,
        buffer_k,
        "短期回帰 ",
    ))
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolatileAction {
    PauseOnly,
    #[default]
    MmDefensive,
    MarketNeutral,
    CloseAndWait,
}

impl VolatileAction {
    pub fn id(self) -> &'static str {
        match self {
            Self::PauseOnly => "pause_only",
            Self::MmDefensive => "mm_defensive",
            Self::MarketNeutral => "market_neutral",
            Self::CloseAndWait => "close_and_wait",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PauseOnly => "片側停止のみ (現行戦略維持)",
            Self::MmDefensive => "防御 MM へ移行 (推奨)",
            Self::MarketNeutral => "マーケットニュートラル (12銘柄) へ移行",
            Self::CloseAndWait => "全決済して USDC 退避 (一時停止)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::PauseOnly => "片側停止のみ",
            Self::MmDefensive => "防御MM",
            Self::MarketNeutral => "MN 12銘柄",
            Self::CloseAndWait => "USDC退避",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "pause_only" | "pause" | "stay" | "keep" => Self::PauseOnly,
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
    SwitchToMmDefensive,
    SwitchToMarketNeutral { from_volatile: bool },
    EvacuateToUsdc,
}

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
    if !matches!(
        current_strategy,
        HlStrategyMode::Grid | HlStrategyMode::DynamicMm | HlStrategyMode::MarketNeutral
    ) {
        return RegimeSwitchDecision::NoChange;
    }

    // MarketNeutral is already dollar-neutral: never disturb on VolatileCrash or SustainedTrend.
    // On Range, only return to Grid if user opted into GridStd AND MN was auto-entered or allow_mn is enabled.
    if current_strategy == HlStrategyMode::MarketNeutral {
        if regime != MarketRegime::Range || range_return_action != RangeReturnAction::GridStd {
            return RegimeSwitchDecision::NoChange;
        }
        if !allow_mn && !auto_entered_mn {
            return RegimeSwitchDecision::NoChange;
        }
        if elapsed_since_last_switch_secs.is_some_and(|e| e < 21_600) {
            return RegimeSwitchDecision::NoChange;
        }
        return RegimeSwitchDecision::SwitchToGrid {
            preset_id: "grid_std",
        };
    }

    let switch_to_mm_defensive = || {
        let already_defensive =
            current_strategy == HlStrategyMode::DynamicMm && current_preset == "mm_defensive";
        if already_defensive || elapsed_since_last_switch_secs.is_some_and(|e| e < 300) {
            RegimeSwitchDecision::NoChange
        } else {
            RegimeSwitchDecision::SwitchToMmDefensive
        }
    };

    match regime {
        MarketRegime::VolatileCrash => match volatile_action {
            VolatileAction::PauseOnly => RegimeSwitchDecision::NoChange,
            VolatileAction::CloseAndWait => RegimeSwitchDecision::EvacuateToUsdc,
            VolatileAction::MarketNeutral => {
                if mn_feasible {
                    if elapsed_since_last_switch_secs.is_some_and(|e| e < 3_600) {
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
            if (allow_mn || volatile_action == VolatileAction::MarketNeutral) && mn_feasible {
                if elapsed_since_last_switch_secs.is_some_and(|e| e < 3_600) {
                    RegimeSwitchDecision::NoChange
                } else {
                    RegimeSwitchDecision::SwitchToMarketNeutral {
                        from_volatile: false,
                    }
                }
            } else if volatile_action == VolatileAction::PauseOnly {
                RegimeSwitchDecision::NoChange
            } else {
                switch_to_mm_defensive()
            }
        }
        MarketRegime::Range => {
            if range_return_action != RangeReturnAction::GridStd
                || current_strategy == HlStrategyMode::Grid
            {
                return RegimeSwitchDecision::NoChange;
            }
            if elapsed_since_last_switch_secs.is_some_and(|e| e < 3_600) {
                return RegimeSwitchDecision::NoChange;
            }
            RegimeSwitchDecision::SwitchToGrid {
                preset_id: "grid_std",
            }
        }
    }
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

    let (recommended_strategy, recommended_preset) = match regime {
        MarketRegime::Range => match range_return_action {
            RangeReturnAction::GridStd => (HlStrategyMode::Grid.id(), "grid_std"),
            RangeReturnAction::StayCurrent => ("stay_current", "stay_current"),
        },
        MarketRegime::VolatileCrash => match volatile_action {
            VolatileAction::PauseOnly => ("pause_only", "pause_only"),
            VolatileAction::MmDefensive => (HlStrategyMode::DynamicMm.id(), "mm_defensive"),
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
            if (allow_mn || volatile_action == VolatileAction::MarketNeutral) && mn_feasible {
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

// =========================================================================
// Feature 4: Simulator-Backed Auto-Best Strategy Selector (Meta-Selector)
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoBestConfig {
    /// When false (default), evaluates and displays the best candidate in recommend-only mode without switching.
    pub enabled: bool,
    /// Minimum simulator lane runtime (hours) before a lane qualifies as a candidate.
    pub min_elapsed_hours: u64,
    /// Minimum fills / rebalances before a lane qualifies (filters out lucky single-tick flukes).
    pub min_fills: u64,
    /// Required risk-adjusted score advantage (%) over the current live strategy before auto-switching.
    pub min_score_advantage_pct: f64,
    /// Minimum hold duration (hours) after an auto-switch before switching again.
    pub cooldown_hours: u64,
    /// Drawdown penalty weight in `score = pnl_pct - dd_penalty_weight * max_drawdown_pct`.
    pub dd_penalty_weight: f64,
    /// Require positive PnL (%) for a candidate to be eligible.
    pub require_positive_pnl: bool,
    /// Hard safety cap on leverage applied when auto-switching (1..=3).
    pub max_leverage: u32,
}

impl Default for AutoBestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_elapsed_hours: 12,
            min_fills: 2,
            min_score_advantage_pct: 1.5,
            cooldown_hours: 12,
            dd_penalty_weight: 0.5,
            require_positive_pnl: true,
            max_leverage: 2,
        }
    }
}

impl AutoBestConfig {
    pub fn sanitize(&mut self) {
        let d = Self::default();
        self.min_elapsed_hours = self.min_elapsed_hours.clamp(1, 168);
        self.min_fills = self.min_fills.clamp(1, 50);
        self.min_score_advantage_pct =
            clamp_finite(self.min_score_advantage_pct, 0.3, 10.0, d.min_score_advantage_pct);
        self.cooldown_hours = self.cooldown_hours.clamp(1, 72);
        self.dd_penalty_weight =
            clamp_finite(self.dd_penalty_weight, 0.0, 2.0, d.dd_penalty_weight);
        self.max_leverage = self.max_leverage.clamp(1, 3);
    }
}

#[derive(Debug, Clone)]
pub struct AutoBestLaneInput {
    pub lane_id: String,
    pub display_name: String,
    pub sim_strategy: String,
    pub sim_symbol: String,
    pub pnl_pct: f64,
    pub max_drawdown_pct: f64,
    pub fills_count: u64,
    pub elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoBestCandidate {
    pub lane_id: String,
    pub display_name: String,
    pub sim_strategy: String,
    pub strategy_mode: String,
    pub preset_id: String,
    pub symbol: String,
    pub pnl_pct: f64,
    pub max_drawdown_pct: f64,
    pub score: f64,
    pub fills_count: u64,
    pub elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct AutoBestEval {
    pub best_candidate: Option<AutoBestCandidate>,
    pub current_score: Option<f64>,
    pub qualified_count: usize,
    pub is_same_as_current: bool,
    pub cooldown_remaining_secs: u64,
    pub should_switch: bool,
    pub reason: String,
}

/// Maps a simulator strategy + display symbol to live `(strategy_mode_id, preset_id, symbol)`.
pub fn map_sim_strategy_to_live(
    sim_strategy: &str,
    sim_symbol: &str,
) -> (&'static str, &'static str, String) {
    let base_sym = sim_symbol
        .split('/')
        .next()
        .unwrap_or(sim_symbol)
        .trim()
        .to_ascii_uppercase();
    let norm_sym = if sim_strategy == "market_neutral"
        || sim_strategy == "short_term_reversal"
        || sim_strategy == "auto_predict"
        || base_sym.is_empty()
        || base_sym == "12銘柄"
        || base_sym == "7銘柄"
    {
        "BTC".to_string()
    } else {
        base_sym
    };
    match sim_strategy {
        "market_neutral" => ("market_neutral", "mn_24h", "BTC".to_string()),
        "short_term_reversal" => ("short_term_reversal", "rev_24h", "BTC".to_string()),
        "auto_predict" => ("auto_predict", "grid_std", "BTC".to_string()),
        "grid_tight" => ("grid", "grid_tight", norm_sym),
        "grid_std" => ("grid", "grid_std", norm_sym),
        "grid_wide" => ("grid", "grid_wide", norm_sym),
        "directional_grid" => ("directional_grid", "grid_std", norm_sym),
        "mm_std" => ("mm", "mm_std", norm_sym),
        "mm_defensive" => ("mm", "mm_defensive", norm_sym),
        "macro_trend" => ("macro_trend", "grid_std", norm_sym),
        "trend" => ("trend", "grid_std", norm_sym),
        "wick_catcher" => ("wick_catcher", "grid_std", norm_sym),
        "dip_buyer" => ("dip_buyer", "grid_std", norm_sym),
        "bb_reversion" => ("bb_reversion", "grid_std", norm_sym),
        "pair_trade" => ("pair_trade", "grid_std", norm_sym),
        "funding" => ("funding", "grid_std", norm_sym),
        "cash_carry" => ("cash_carry", "cc_std", norm_sym),
        _ => ("grid", "grid_std", norm_sym),
    }
}

fn live_matches_candidate(
    cur_mode: HlStrategyMode,
    cur_preset: &str,
    cur_symbol: &str,
    cand_mode: &str,
    cand_preset: &str,
    cand_symbol: &str,
) -> bool {
    if cur_mode.id() != cand_mode {
        return false;
    }
    match cur_mode {
        HlStrategyMode::MarketNeutral
        | HlStrategyMode::ShortTermReversal
        | HlStrategyMode::AutoPredict => true,
        HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid | HlStrategyMode::DynamicMm => {
            cur_preset == cand_preset && cur_symbol.eq_ignore_ascii_case(cand_symbol)
        }
        HlStrategyMode::PairTrade => {
            resolve_pair_alt_coin(cur_symbol).eq_ignore_ascii_case(resolve_pair_alt_coin(cand_symbol))
        }
        _ => cur_symbol.eq_ignore_ascii_case(cand_symbol),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_auto_best(
    cfg: &AutoBestConfig,
    lanes: &[AutoBestLaneInput],
    cur_mode: HlStrategyMode,
    cur_preset: &str,
    cur_symbol: &str,
    now_unix: u64,
    last_switch_unix: u64,
) -> AutoBestEval {
    let min_secs = cfg.min_elapsed_hours.saturating_mul(3600);
    let cd_secs = cfg.cooldown_hours.saturating_mul(3600);
    let cooldown_remaining_secs = if last_switch_unix > 0 {
        cd_secs.saturating_sub(now_unix.saturating_sub(last_switch_unix))
    } else {
        0
    };

    let mut current_score: Option<f64> = None;
    let mut qualified: Vec<AutoBestCandidate> = Vec::new();

    for lane in lanes {
        if !lane.pnl_pct.is_finite() || !lane.max_drawdown_pct.is_finite() {
            continue;
        }
        let (mode_id, preset_id, sym) =
            map_sim_strategy_to_live(&lane.sim_strategy, &lane.sim_symbol);
        let score = lane.pnl_pct - cfg.dd_penalty_weight * lane.max_drawdown_pct.max(0.0);

        if live_matches_candidate(cur_mode, cur_preset, cur_symbol, mode_id, preset_id, &sym) {
            current_score = Some(match current_score {
                Some(prev) => prev.max(score),
                None => score,
            });
        }

        if lane.elapsed_secs < min_secs || lane.fills_count < cfg.min_fills {
            continue;
        }
        if cfg.require_positive_pnl && lane.pnl_pct <= 0.0 {
            continue;
        }

        qualified.push(AutoBestCandidate {
            lane_id: lane.lane_id.clone(),
            display_name: lane.display_name.clone(),
            sim_strategy: lane.sim_strategy.clone(),
            strategy_mode: mode_id.to_string(),
            preset_id: preset_id.to_string(),
            symbol: sym,
            pnl_pct: lane.pnl_pct,
            max_drawdown_pct: lane.max_drawdown_pct,
            score,
            fills_count: lane.fills_count,
            elapsed_secs: lane.elapsed_secs,
        });
    }

    qualified.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.pnl_pct
                    .partial_cmp(&a.pnl_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let qualified_count = qualified.len();
    let Some(best) = qualified.into_iter().next() else {
        return AutoBestEval {
            best_candidate: None,
            current_score,
            qualified_count: 0,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "条件（稼働≥{}h・約定≥{}回{}）を満たす候補を計測中",
                cfg.min_elapsed_hours,
                cfg.min_fills,
                if cfg.require_positive_pnl {
                    "・プラス圏"
                } else {
                    ""
                }
            ),
        };
    };

    let is_same = live_matches_candidate(
        cur_mode,
        cur_preset,
        cur_symbol,
        &best.strategy_mode,
        &best.preset_id,
        &best.symbol,
    );
    if is_same {
        return AutoBestEval {
            best_candidate: Some(best.clone()),
            current_score,
            qualified_count,
            is_same_as_current: true,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "現在の運用がベスト1位を維持中 (スコア {:+.2} / 損益 {:+.2}%)",
                best.score, best.pnl_pct
            ),
        };
    }

    let base_cur = current_score.unwrap_or(0.0);
    let advantage = best.score - base_cur;
    if advantage < cfg.min_score_advantage_pct {
        return AutoBestEval {
            best_candidate: Some(best),
            current_score,
            qualified_count,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "1位とのスコア差 {:+.2}% < 乗換基準 +{:.1}%（現行維持）",
                advantage, cfg.min_score_advantage_pct
            ),
        };
    }

    if cooldown_remaining_secs > 0 {
        return AutoBestEval {
            best_candidate: Some(best),
            current_score,
            qualified_count,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "乗換候補あり（差 {:+.2}%）| 切替クールダウン残り {}h{:02}m",
                advantage,
                cooldown_remaining_secs / 3600,
                (cooldown_remaining_secs % 3600) / 60
            ),
        };
    }

    let reason = if cfg.enabled {
        format!(
            "自動乗換条件達成: {} (スコア {:+.2} / 現行差 {:+.2}%)",
            best.display_name, best.score, advantage
        )
    } else {
        format!(
            "おすすめ1位: {} (スコア {:+.2} / 現行差 {:+.2}% | 提案モード中)",
            best.display_name, best.score, advantage
        )
    };

    AutoBestEval {
        best_candidate: Some(best),
        current_score,
        qualified_count,
        is_same_as_current: false,
        cooldown_remaining_secs: 0,
        should_switch: cfg.enabled,
        reason,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AutoPredictCoinScan {
    pub coin: String,
    pub mark_px: f64,
    pub macro_dir: String,
    pub er_12: f64,
    pub er_24: f64,
    pub atr_14_pct: f64,
    pub pos_20h_pct: f64,
    pub zigzag_24_pct: f64,
    pub ret_24h_pct: f64,
    pub signal: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AutoPredictTrendCandidate {
    pub coin: String,
    pub is_long: bool,
    pub score: f64,
    pub entry_px: f64,
    pub atr_14_pct: f64,
    pub sl_pct: f64,
    pub trail_pct: f64,
    pub er_12: f64,
    pub er_24: f64,
    pub ema_20: f64,
    pub ema_168: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AutoPredictGridCandidate {
    pub coin: String,
    pub grid_score: f64,
    pub zigzag_24_pct: f64,
    pub er_24: f64,
    pub mark_px: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoPredictAssessment {
    pub phase: String,
    pub phase_label: String,
    pub calm_hours: u32,
    pub calm_hours_required: u32,
    pub avg_er_24: f64,
    pub btc_calm: bool,
    pub best_trend: Option<AutoPredictTrendCandidate>,
    pub best_grid: Option<AutoPredictGridCandidate>,
    pub reason: String,
    pub coins: Vec<AutoPredictCoinScan>,
}

impl Default for AutoPredictAssessment {
    fn default() -> Self {
        Self {
            phase: "CASH_WAIT".to_string(),
            phase_label: "🛡️ 方向感待ち (現金待機)".to_string(),
            calm_hours: 0,
            calm_hours_required: 8,
            avg_er_24: 0.0,
            btc_calm: false,
            best_trend: None,
            best_grid: None,
            reason: "7銘柄の1h足データを取得中...".to_string(),
            coins: Vec::new(),
        }
    }
}

/// Computes vol-targeted effective leverage capped by `max_lev`.
pub fn auto_predict_effective_leverage(risk_pct: f64, sl_pct: f64, max_lev: u32) -> f64 {
    let cap = max_lev.max(1) as f64;
    (risk_pct / sl_pct.max(0.5)).clamp(0.6, cap)
}

fn bar_er_and_path(completed: &[HlCandle], end_idx: usize, win: usize) -> Option<(f64, f64)> {
    if end_idx < win || end_idx >= completed.len() {
        return None;
    }
    let mut path = 0.0;
    for k in (end_idx - win + 1)..=end_idx {
        path += (completed[k].close - completed[k - 1].close).abs();
    }
    let net = (completed[end_idx].close - completed[end_idx - win].close).abs();
    let er = if path > 0.0 { net / path } else { 0.0 };
    Some((er, path))
}

fn bar_ret_pct(completed: &[HlCandle], end_idx: usize, lookback: usize) -> Option<f64> {
    if end_idx < lookback || end_idx >= completed.len() {
        return None;
    }
    let base = completed[end_idx - lookback].close;
    let cur = completed[end_idx].close;
    if base > 0.0 && cur > 0.0 {
        Some((cur - base) / base * 100.0)
    } else {
        None
    }
}

/// Computes 14-bar 1h ATR as a percentage of previous close over completed candles
/// (excluding the currently forming final candle).
pub fn compute_atr_14_pct(candles: &[HlCandle]) -> Option<f64> {
    if candles.len() < 16 {
        return None;
    }
    let completed = &candles[..candles.len() - 1];
    let mut atr_sum = 0.0;
    let mut atr_cnt = 0usize;
    for k in (completed.len() - 14)..completed.len() {
        let prev_c = completed[k - 1].close;
        if prev_c.is_finite() && prev_c > 0.0 {
            let c = &completed[k];
            let tr = (c.high - c.low)
                .max((c.high - prev_c).abs())
                .max((c.low - prev_c).abs());
            if tr.is_finite() {
                atr_sum += tr / prev_c * 100.0;
                atr_cnt += 1;
            }
        }
    }
    if atr_cnt > 0 {
        Some(atr_sum / atr_cnt as f64)
    } else {
        None
    }
}

/// Evaluates all 7 monitored coins to detect early trend breakouts aligned with 7d EMA168
/// or sustained calm market conditions suitable for conservative range grids.
pub fn evaluate_auto_predict(
    markets: &HashMap<String, HlAssetMarket>,
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    params: &HlStrategyParams,
) -> AutoPredictAssessment {
    let mut p = params.clone();
    p.sanitize();

    let mut coins_out = Vec::with_capacity(MONITORED_HL_COINS.len());
    let mut best_trend: Option<AutoPredictTrendCandidate> = None;
    let mut best_grid: Option<AutoPredictGridCandidate> = None;
    let mut er24_sum = 0.0;
    let mut er24_cnt = 0usize;

    for &coin in MONITORED_HL_COINS {
        let mark_px = markets.get(coin).map(|m| m.mark_px).unwrap_or(0.0);
        let Some(bars) = candles_by_coin.get(coin) else {
            coins_out.push(AutoPredictCoinScan {
                coin: coin.to_string(),
                mark_px,
                macro_dir: "N/A".to_string(),
                signal: "WAIT".to_string(),
                ..Default::default()
            });
            continue;
        };
        if mark_px <= 0.0 || bars.len() < 175 {
            coins_out.push(AutoPredictCoinScan {
                coin: coin.to_string(),
                mark_px,
                macro_dir: "N/A".to_string(),
                signal: "WAIT".to_string(),
                ..Default::default()
            });
            continue;
        }

        let completed = &bars[..bars.len() - 1];
        let last_idx = completed.len() - 1;
        let last_close = completed[last_idx].close;

        let alpha_20 = 2.0 / 21.0;
        let alpha_168 = 2.0 / 169.0;
        let mut ema_20 = completed[0].close;
        let mut ema_168 = completed[0].close;
        for c in &completed[1..] {
            ema_20 = c.close * alpha_20 + ema_20 * (1.0 - alpha_20);
            ema_168 = c.close * alpha_168 + ema_168 * (1.0 - alpha_168);
        }

        let mut hi_20h = f64::NEG_INFINITY;
        let mut lo_20h = f64::INFINITY;
        // Compare the newly closed 1h bar against the prior 20 completed bars to avoid wick-only fakeouts.
        for c in &completed[completed.len() - 21..completed.len() - 1] {
            if c.high > hi_20h {
                hi_20h = c.high;
            }
            if c.low < lo_20h {
                lo_20h = c.low;
            }
        }
        let pos_20h_pct = ((mark_px - lo_20h) / (hi_20h - lo_20h).max(1e-9) * 100.0)
            .clamp(-50.0, 150.0);

        let atr_14_pct = compute_atr_14_pct(bars).unwrap_or(0.0);

        let er_12 = bar_er_and_path(completed, last_idx, 12)
            .map(|(er, _)| er)
            .unwrap_or(0.0);
        let (er_24, path_24) = bar_er_and_path(completed, last_idx, 24).unwrap_or((0.0, 0.0));
        let zigzag_24_pct = if last_close > 0.0 {
            path_24 / last_close * 100.0
        } else {
            0.0
        };
        let ret_24h_pct = bar_ret_pct(completed, last_idx, 24).unwrap_or(0.0);

        er24_sum += er_24;
        er24_cnt += 1;

        let macro_dir = if mark_px >= ema_168 {
            "UP".to_string()
        } else {
            "DOWN".to_string()
        };

        let mut coin_signal = "WAIT".to_string();
        if atr_14_pct > 0.0 && er_12 >= p.auto_predict_min_er && ema_20 > 0.0 && ema_168 > 0.0 {
            let long_ext = (last_close - ema_20) / ema_20 * 100.0;
            let live_long_ext = (mark_px - ema_20) / ema_20 * 100.0;
            let short_ext = (ema_20 - last_close) / ema_20 * 100.0;
            let live_short_ext = (ema_20 - mark_px) / ema_20 * 100.0;
            let cand_dir = if last_close > hi_20h
                && mark_px > hi_20h
                && last_close > ema_20 * 1.002
                && ema_20 > ema_168
                && last_close > ema_168
                && mark_px > ema_168
                && long_ext <= 5.0
                && live_long_ext <= 5.5
            {
                Some((true, long_ext))
            } else if last_close < lo_20h
                && mark_px < lo_20h
                && last_close < ema_20 * 0.998
                && ema_20 < ema_168
                && last_close < ema_168
                && mark_px < ema_168
                && short_ext <= 5.0
                && live_short_ext <= 5.5
            {
                Some((false, short_ext))
            } else {
                None
            };

            if let Some((is_long, ext_pct)) = cand_dir {
                coin_signal = if is_long {
                    "LONG_BREAK".to_string()
                } else {
                    "SHORT_BREAK".to_string()
                };
                let score = er_24 * 2.0 + er_12 + 1.0 / (1.0 + ext_pct.max(0.0));
                let sl_pct = (atr_14_pct * p.auto_predict_sl_atr_mult).clamp(2.0, 4.5);
                let trail_pct = (atr_14_pct * p.auto_predict_trail_atr_mult).clamp(2.5, 6.5);
                if best_trend.as_ref().is_none_or(|b| score > b.score) {
                    best_trend = Some(AutoPredictTrendCandidate {
                        coin: coin.to_string(),
                        is_long,
                        score,
                        entry_px: mark_px,
                        atr_14_pct,
                        sl_pct,
                        trail_pct,
                        er_12,
                        er_24,
                        ema_20,
                        ema_168,
                    });
                }
            }
        }

        if coin_signal == "WAIT" && er_24 <= 0.25 && ret_24h_pct.abs() < 3.5 {
            coin_signal = "RANGE_OK".to_string();
            let grid_score = zigzag_24_pct * (1.0 - er_24);
            if best_grid.as_ref().is_none_or(|g| grid_score > g.grid_score) {
                best_grid = Some(AutoPredictGridCandidate {
                    coin: coin.to_string(),
                    grid_score,
                    zigzag_24_pct,
                    er_24,
                    mark_px,
                });
            }
        }

        coins_out.push(AutoPredictCoinScan {
            coin: coin.to_string(),
            mark_px,
            macro_dir,
            er_12,
            er_24,
            atr_14_pct,
            pos_20h_pct,
            zigzag_24_pct,
            ret_24h_pct,
            signal: coin_signal,
        });
    }

    let avg_er_24 = if er24_cnt > 0 {
        er24_sum / er24_cnt as f64
    } else {
        0.0
    };

    let mut calm_hours = 0u32;
    let mut btc_calm = false;
    for offset in 0..48usize {
        let Some(btc_bars) = candles_by_coin.get("BTC").filter(|v| v.len() >= 175) else {
            break;
        };
        let btc_comp = &btc_bars[..btc_bars.len() - 1];
        if btc_comp.len() <= offset + 73 {
            break;
        }
        let b_idx = btc_comp.len() - 1 - offset;
        let b_r24 = bar_ret_pct(btc_comp, b_idx, 24).unwrap_or(99.0);
        let b_r72 = bar_ret_pct(btc_comp, b_idx, 72).unwrap_or(99.0);
        let b_er24 = bar_er_and_path(btc_comp, b_idx, 24)
            .map(|(er, _)| er)
            .unwrap_or(1.0);
        let btc_ok = b_r24.abs() < 3.0 && b_r72.abs() < 5.5 && b_er24 < 0.28;
        if offset == 0 {
            btc_calm = btc_ok;
        }
        if !btc_ok {
            break;
        }

        let mut s_er = 0.0;
        let mut c_er = 0usize;
        for &c in MONITORED_HL_COINS {
            if let Some(bars) = candles_by_coin.get(c).filter(|v| v.len() >= 175) {
                let comp = &bars[..bars.len() - 1];
                if comp.len() > offset + 24 {
                    if let Some((er, _)) = bar_er_and_path(comp, comp.len() - 1 - offset, 24) {
                        s_er += er;
                        c_er += 1;
                    }
                }
            }
        }
        if c_er >= 4 && (s_er / c_er as f64) < 0.26 {
            calm_hours += 1;
        } else {
            break;
        }
    }

    let (phase, phase_label, reason) = if let Some(ref bt) = best_trend {
        let dir_str = if bt.is_long { "ロング" } else { "ショート" };
        (
            "TREND_SIGNAL".to_string(),
            "🚀 トレンド初動検知".to_string(),
            format!(
                "{} {dir_str}確定ブレイク (1h終値 / ER12 {:.2} ≥ {:.2} / EMA20・168順行 / SL -{:.1}%・トレール -{:.1}%)",
                bt.coin, bt.er_12, p.auto_predict_min_er, bt.sl_pct, bt.trail_pct
            ),
        )
    } else if let Some(bg) = best_grid
        .as_ref()
        .filter(|_| p.auto_predict_allow_calm_grid && calm_hours >= p.auto_predict_calm_hours)
    {
        (
            "CALM_GRID".to_string(),
            "🔄 静穏レンジ (グリッド向き)".to_string(),
            format!(
                "市場全体静穏 ({calm_hours}/{}h・BTC平静) → {} 往復トップ (24h揺れ {:.1}% / ER24 {:.2})",
                p.auto_predict_calm_hours, bg.coin, bg.zigzag_24_pct, bg.er_24
            ),
        )
    } else {
        let grid_hint = best_grid
            .as_ref()
            .map(|g| format!(" | レンジ候補: {}", g.coin))
            .unwrap_or_default();
        (
            "CASH_WAIT".to_string(),
            "🛡️ 方向感待ち (現金待機)".to_string(),
            format!(
                "明確な7d順行ブレイク待ち (平均ER24 {:.2} / 静穏 {calm_hours}/{}h{grid_hint})",
                avg_er_24, p.auto_predict_calm_hours
            ),
        )
    };

    AutoPredictAssessment {
        phase,
        phase_label,
        calm_hours,
        calm_hours_required: p.auto_predict_calm_hours,
        avg_er_24,
        btc_calm,
        best_trend,
        best_grid,
        reason,
        coins: coins_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mm_inventory_skew_shifts_quotes_to_unwind_position() {
        let spec = mm_preset_spec("mm_std");
        // Flat inventory => symmetric around mid
        let flat = compute_mm_quote(spec, 100.0, 0.0, 150.0, 0.002, 0.0);
        let flat_bid = flat.bid_px.unwrap();
        let flat_ask = flat.ask_px.unwrap();
        assert!((100.0 - flat_bid - (flat_ask - 100.0)).abs() < 1e-6);

        // Long inventory (q = +0.5) => lowers both bid & ask so ask gets closer to mid to take profit
        let long = compute_mm_quote(spec, 100.0, 0.75, 150.0, 0.002, 0.0);
        assert!(long.bid_px.unwrap() < flat_bid);
        assert!(long.ask_px.unwrap() < flat_ask);
        assert!(long.ask_px.unwrap() > 100.0);

        // Hard 85% long cap => stops bidding, keeps asking
        let capped = compute_mm_quote(spec, 100.0, 1.30, 150.0, 0.002, 0.0);
        assert!(capped.bid_px.is_none());
        assert!(capped.ask_px.is_some());
    }

    #[test]
    fn mm_defensive_pauses_knife_catching_on_sharp_drop() {
        let spec = mm_preset_spec("mm_defensive");
        // Sharp -0.8% drop while flat => pauses buy side, keeps sell side
        let q = compute_mm_quote(spec, 100.0, 0.0, 150.0, 0.003, -0.008);
        assert!(q.bid_px.is_none());
        assert!(q.paused_buy);
        assert!(q.ask_px.is_some());

        // Same drop while already short => allows buy side so we can take profit on short!
        let q_short = compute_mm_quote(spec, 100.0, -0.4, 150.0, 0.003, -0.008);
        assert!(q_short.bid_px.is_some());
        assert!(!q_short.paused_buy);
    }

    #[test]
    fn mm_requote_deadband_suppresses_tiny_jitter() {
        assert!(!needs_requote(Some(100.0), Some(100.05), 12.0)); // 5 bps < 12 bps
        assert!(needs_requote(Some(100.0), Some(100.15), 12.0)); // 15 bps >= 12 bps
        assert!(needs_requote(None, Some(100.0), 12.0));
        assert!(!needs_requote(None, None, 12.0));
    }

    #[test]
    fn mn_plan_ranks_momentum_and_enforces_dollar_neutral_floor() {
        let mut candles_by_coin = HashMap::new();
        let mut fr_map = HashMap::new();
        for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
            // Give each coin a distinct steady drift so ranking is deterministic
            let drift = (idx as f64 - 5.5) * 0.0008;
            let mut px = 100.0;
            let mut vec = Vec::with_capacity(360);
            for step in 0..360 {
                // Tiny deterministic oscillation so vol_48h > 0
                let osc = if step % 2 == 0 { 0.004 } else { -0.004 };
                px *= 1.0 + drift + osc;
                vec.push(HlCandle {
                    open_time_ms: 0,
                    high: px * 1.005,
                    low: px * 0.995,
                    close: px,
                });
            }
            candles_by_coin.insert(coin.to_string(), vec);
            fr_map.insert(coin.to_string(), 10.0);
        }

        // $60 gross => 2L / 2S, each >= $10.50, total long == total short == $30
        let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 60.0, 2).unwrap();
        assert_eq!(plan.top_k, 2);
        assert_eq!(plan.longs.len(), 2);
        assert_eq!(plan.shorts.len(), 2);
        assert_eq!(plan.longs[0].coin, "NEAR"); // highest idx drift
        assert_eq!(plan.shorts[0].coin, "BTC"); // lowest idx drift
        let sum_l: f64 = plan.longs.iter().map(|a| a.target_notional_usd).sum();
        let sum_s: f64 = plan.shorts.iter().map(|a| a.target_notional_usd).sum();
        assert!((sum_l - 30.0).abs() < 1e-6);
        assert!((sum_s - 30.0).abs() < 1e-6);
        assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
        assert!(plan.shorts.iter().all(|a| a.target_notional_usd >= 10.50));

        // $120 gross => automatically scales up to 3L / 3S
        let plan3 = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 120.0, 2).unwrap();
        assert_eq!(plan3.top_k, 3);
        assert_eq!(plan3.longs.len(), 3);
        assert_eq!(plan3.shorts.len(), 3);

        // Under $46 gross => clean error
        assert!(compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 30.0, 2).is_err());
    }

    #[test]
    fn mn_plan_balances_volatile_longs_vs_calm_shorts_within_40_60_risk_parity() {
        let mut candles_by_coin = HashMap::new();
        let mut fr_map = HashMap::new();
        for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
            // Top coins (longs) have positive drift AND 3x higher volatility than bottom coins (shorts)
            let is_top = idx >= 6;
            let drift = (idx as f64 - 5.5) * 0.0015;
            let amp = if is_top { 0.015 } else { 0.004 };
            let mut px = 100.0;
            let mut vec = Vec::with_capacity(360);
            for step in 0..360 {
                let osc = if step % 2 == 0 { amp } else { -amp };
                px *= 1.0 + drift + osc;
                vec.push(HlCandle {
                    open_time_ms: 0,
                    high: px * (1.0 + amp),
                    low: px * (1.0 - amp),
                    close: px,
                });
            }
            candles_by_coin.insert(coin.to_string(), vec);
            fr_map.insert(coin.to_string(), 10.0);
        }

        // $350 gross (3L/3S): high-vol longs should be scaled down to 40% ($140), calm shorts up to 60% ($210)
        let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 350.0, 2).unwrap();
        let sum_l: f64 = plan.longs.iter().map(|a| a.target_notional_usd).sum();
        let sum_s: f64 = plan.shorts.iter().map(|a| a.target_notional_usd).sum();
        assert!((sum_l + sum_s - 350.0).abs() < 1e-6);
        assert!(sum_l < sum_s);
        assert!((350.0 * 0.399..=350.0 * 0.45).contains(&sum_l));
        assert!((350.0 * 0.55..=350.0 * 0.601).contains(&sum_s));
        assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
        assert!(plan.shorts.iter().all(|a| a.target_notional_usd >= 10.50));

        // Small $48 gross (2L/2S): respects strict $10.50 floor per leg even under vol skew
        let plan_sm = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 48.0, 2).unwrap();
        assert!(plan_sm.longs.iter().all(|a| a.target_notional_usd >= 10.50 - 1e-9));
        assert!(plan_sm.shorts.iter().all(|a| a.target_notional_usd >= 10.50 - 1e-9));
    }

    #[test]
    fn mn_plan_rewards_btc_beta_residual_alpha_and_vol_brake_triggers_only_in_storms() {
        let mut candles_by_coin = HashMap::new();
        let mut fr_map = HashMap::new();
        // Build BTC with a strong cyclic wave so beta regression is well-conditioned
        let mut btc_rets = Vec::with_capacity(360);
        for step in 0..360 {
            let wave = ((step as f64) * 0.25).sin() * 0.008;
            btc_rets.push(wave);
        }
        for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
            let mut px = 100.0;
            let mut vec = Vec::with_capacity(360);
            // Give NEAR strong idiosyncratic alpha (+0.002/h above beta*BTC),
            // while ADA has strong negative idiosyncratic alpha (-0.002/h below beta*BTC).
            let (beta, idio) = match coin {
                "BTC" => (1.0, 0.0),
                "NEAR" => (1.0, 0.0022),
                "SOL" => (1.2, 0.0014),
                "UNI" => (1.1, 0.0010),
                "ADA" => (1.0, -0.0022),
                "XRP" => (1.1, -0.0014),
                "LINK" => (1.0, -0.0010),
                _ => (1.0, (idx as f64 - 5.5) * 0.0001),
            };
            for &rb in &btc_rets {
                let r = beta * rb + idio;
                px *= 1.0 + r;
                vec.push(HlCandle {
                    open_time_ms: 0,
                    high: px * 1.005,
                    low: px * 0.995,
                    close: px,
                });
            }
            candles_by_coin.insert(coin.to_string(), vec);
            fr_map.insert(coin.to_string(), 8.0);
        }

        let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 350.0, 2).unwrap();
        assert_eq!(plan.longs[0].coin, "NEAR");
        assert_eq!(plan.shorts[0].coin, "ADA");

        // Calm basket (wave cancels out across L/S) => Vol-Brake must stay inactive (scale == 1.0)
        let vb_calm = compute_mn_vol_brake(&candles_by_coin, &plan, 350.0, 2.0, 35.0);
        assert!(!vb_calm.active);
        assert!((vb_calm.scale - 1.0).abs() < 1e-9);
        assert!((vb_calm.effective_leverage - 2.0).abs() < 1e-9);

        // Inject extreme diverging storm into NEAR (+3%/-3% opposite to ADA) => Vol-Brake must scale down toward 1.0x
        let mut storm_candles = candles_by_coin.clone();
        for (coin, sign) in [("NEAR", 1.0_f64), ("SOL", 1.0), ("UNI", 1.0), ("ADA", -1.0), ("XRP", -1.0), ("LINK", -1.0)] {
            let mut px = 100.0;
            let mut vec = Vec::with_capacity(360);
            for step in 0..360 {
                let shock = if step % 2 == 0 { 0.014 * sign } else { -0.014 * sign };
                let drift = 0.0020 * sign;
                px *= 1.0 + drift + shock;
                vec.push(HlCandle {
                    open_time_ms: 0,
                    high: px * 1.02,
                    low: px * 0.98,
                    close: px,
                });
            }
            storm_candles.insert(coin.to_string(), vec);
        }
        let vb_storm = compute_mn_vol_brake(&storm_candles, &plan, 350.0, 2.0, 35.0);
        assert!(vb_storm.active);
        assert!(vb_storm.realized_ann_vol_pct > 35.0);
        assert!(vb_storm.scale >= 0.5 && vb_storm.scale < 0.95);
        assert!(vb_storm.effective_leverage >= 1.0 - 1e-9 && vb_storm.effective_leverage < 2.0);

        // Unified wrapper: enabled=true scales gross down & decorates summary; enabled=false preserves vol telemetry without braking
        let braked_on = compute_mn_plan_with_vol_brake(
            &storm_candles,
            &fr_map,
            &HashMap::new(),
            350.0,
            2,
            MnVolBrakeOpts {
                enabled: true,
                base_leverage: 2.0,
                threshold_ann_vol_pct: DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT,
            },
        )
        .unwrap();
        assert!(braked_on.brake_active);
        assert!(braked_on.effective_leverage < 2.0);
        assert!(braked_on.summary_with_brake.contains("ボラ減速"));
        let gross_on: f64 = braked_on
            .plan
            .longs
            .iter()
            .chain(braked_on.plan.shorts.iter())
            .map(|l| l.target_notional_usd)
            .sum();
        assert!(gross_on < 340.0);

        let braked_off = compute_mn_plan_with_vol_brake(
            &storm_candles,
            &fr_map,
            &HashMap::new(),
            350.0,
            2,
            MnVolBrakeOpts {
                enabled: false,
                base_leverage: 2.0,
                threshold_ann_vol_pct: DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT,
            },
        )
        .unwrap();
        assert!(!braked_off.brake_active);
        assert!((braked_off.effective_leverage - 2.0).abs() < 1e-9);
        assert!(braked_off.vol_brake.realized_ann_vol_pct > 35.0);
    }

    #[test]
    fn auto_best_selector_filters_ranks_and_enforces_hysteresis_and_cooldown() {
        let mut cfg = AutoBestConfig {
            enabled: true,
            min_elapsed_hours: 12,
            min_fills: 2,
            min_score_advantage_pct: 1.5,
            cooldown_hours: 12,
            dd_penalty_weight: 0.5,
            require_positive_pnl: true,
            max_leverage: 2,
        };
        cfg.sanitize();

        let lanes = vec![
            // Too young (2h) -> filtered out even with huge PnL
            AutoBestLaneInput {
                lane_id: "l_young".into(),
                display_name: "young".into(),
                sim_strategy: "grid_tight".into(),
                sim_symbol: "HYPE".into(),
                pnl_pct: 10.0,
                max_drawdown_pct: 0.5,
                fills_count: 5,
                elapsed_secs: 2 * 3600,
            },
            // Current strategy: grid_std SOL -> score = 1.0 - 0.5*0.4 = 0.8
            AutoBestLaneInput {
                lane_id: "l_cur".into(),
                display_name: "標準グリッド SOL".into(),
                sim_strategy: "grid_std".into(),
                sim_symbol: "SOL".into(),
                pnl_pct: 1.0,
                max_drawdown_pct: 0.4,
                fills_count: 6,
                elapsed_secs: 20 * 3600,
            },
            // High PnL but huge DD -> score = 4.0 - 0.5*6.0 = 1.0
            AutoBestLaneInput {
                lane_id: "l_risky".into(),
                display_name: "ハイリスク".into(),
                sim_strategy: "macro_trend".into(),
                sim_symbol: "BTC".into(),
                pnl_pct: 4.0,
                max_drawdown_pct: 6.0,
                fills_count: 4,
                elapsed_secs: 24 * 3600,
            },
            // Stable winner: MN -> score = 3.2 - 0.5*0.8 = 2.8 (advantage +2.0 >= 1.5!)
            AutoBestLaneInput {
                lane_id: "l_mn".into(),
                display_name: "MN v2.5".into(),
                sim_strategy: "market_neutral".into(),
                sim_symbol: "12銘柄".into(),
                pnl_pct: 3.2,
                max_drawdown_pct: 0.8,
                fills_count: 3,
                elapsed_secs: 24 * 3600,
            },
        ];

        // 1. Enabled + no cooldown -> picks MN over risky BTC & triggers switch
        let ev1 = evaluate_auto_best(
            &cfg,
            &lanes,
            HlStrategyMode::Grid,
            "grid_std",
            "SOL",
            100_000,
            0,
        );
        assert!(ev1.should_switch);
        assert_eq!(ev1.qualified_count, 3);
        let best = ev1.best_candidate.as_ref().unwrap();
        assert_eq!(best.strategy_mode, "market_neutral");
        assert_eq!(best.preset_id, "mn_24h");

        // 2. Active cooldown (switched 2h ago) -> blocks switch
        let ev2 = evaluate_auto_best(
            &cfg,
            &lanes,
            HlStrategyMode::Grid,
            "grid_std",
            "SOL",
            100_000,
            100_000 - 2 * 3600,
        );
        assert!(!ev2.should_switch);
        assert!(ev2.cooldown_remaining_secs > 9 * 3600);

        // 3. Already running MN -> no switch
        let ev3 = evaluate_auto_best(
            &cfg,
            &lanes,
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            "BTC",
            100_000,
            0,
        );
        assert!(!ev3.should_switch);
        assert!(ev3.is_same_as_current);

        // 4. Disabled (recommend-only mode) -> still returns best candidate, should_switch=false
        let mut cfg_off = cfg.clone();
        cfg_off.enabled = false;
        let ev4 = evaluate_auto_best(
            &cfg_off,
            &lanes,
            HlStrategyMode::Grid,
            "grid_std",
            "SOL",
            100_000,
            0,
        );
        assert!(!ev4.should_switch);
        assert_eq!(ev4.best_candidate.unwrap().strategy_mode, "market_neutral");
    }

    #[test]
    fn mn_basket_profit_lock_and_stop_loss_behave_cleanly() {
        assert!(!check_mn_basket_exit(1.5, 1.5).0);
        assert!(!check_mn_basket_exit(2.4, 2.4).0); // still at peak
        assert!(!check_mn_basket_exit(1.85, 2.4).0); // pullback 0.55% < 0.7%
        let (hit_tp, reason_tp) = check_mn_basket_exit(1.65, 2.4); // pullback 0.75% >= 0.7%
        assert!(hit_tp && reason_tp.contains("トレール"));
        let (hit_sl, reason_sl) = check_mn_basket_exit(-2.6, 0.5);
        assert!(hit_sl && reason_sl.contains("損切"));
        assert!(!check_mn_basket_exit(f64::NAN, 3.0).0);

        // Custom params sanitize & disable behavior
        let mut custom = HlStrategyParams {
            mn_profit_lock_enabled: false,
            mn_vol_brake_threshold_pct: 999.0,
            macro_cooldown_hours: 0,
            pair_entry_z: 3.0,
            pair_sl_z: 2.0,
            funding_entry_apr_pct: 20.0,
            funding_exit_apr_pct: 25.0,
            ..HlStrategyParams::default()
        };
        custom.sanitize();
        assert!((custom.mn_vol_brake_threshold_pct - 80.0).abs() < 1e-9);
        assert_eq!(custom.macro_cooldown_hours, 1);
        assert!(custom.pair_sl_z > custom.pair_entry_z);
        assert!(custom.funding_exit_apr_pct < custom.funding_entry_apr_pct);
        assert!(!check_mn_basket_exit_with_params(-5.0, 4.0, &custom).0);
    }

    #[test]
    fn macro_tsmom_detects_sustained_trends_and_holds_in_chop() {
        // Too short -> None
        let short_bars: Vec<HlCandle> = (0..100)
            .map(|_| HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 })
            .collect();
        assert!(evaluate_macro_tsmom(&short_bars, 100.0).is_none());

        // Sustained downtrend (-0.05%/hr over 350h => ~-8% 7d / -16% 14d) -> SHORT (-1)
        let mut down_bars = Vec::with_capacity(350);
        let mut px = 100.0;
        for _ in 0..350 {
            px *= 0.9995;
            down_bars.push(HlCandle { open_time_ms: 0, high: px * 1.005, low: px * 0.995, close: px });
        }
        let sig_down = evaluate_macro_tsmom(&down_bars, px).unwrap();
        assert_eq!(sig_down.signal_dir, Some(-1));
        assert!(sig_down.ret_7d_pct < -2.0 && sig_down.ret_14d_pct < -2.0);

        // Sustained uptrend (+0.05%/hr) -> LONG (+1)
        let mut up_bars = Vec::with_capacity(350);
        let mut px_u = 100.0;
        for _ in 0..350 {
            px_u *= 1.0005;
            up_bars.push(HlCandle { open_time_ms: 0, high: px_u * 1.005, low: px_u * 0.995, close: px_u });
        }
        let sig_up = evaluate_macro_tsmom(&up_bars, px_u).unwrap();
        assert_eq!(sig_up.signal_dir, Some(1));
        assert!(sig_up.ret_7d_pct > 2.0 && sig_up.ret_14d_pct > 2.0);

        // Flat / choppy -> None (hold)
        let flat_bars: Vec<HlCandle> = (0..350)
            .map(|i| {
                let p = if i % 2 == 0 { 100.4 } else { 99.6 };
                HlCandle { open_time_ms: 0, high: p + 0.5, low: p - 0.5, close: p }
            })
            .collect();
        let sig_flat = evaluate_macro_tsmom(&flat_bars, 100.0).unwrap();
        assert_eq!(sig_flat.signal_dir, None);

        // Mild +3.0% 7d/14d move (< ±6.0% threshold) must stay neutral, and EMA20 bounce against downtrend stays None
        let mut mild_up = Vec::with_capacity(350);
        let mut px_m = 100.0;
        for _ in 0..350 {
            px_m *= 1.00018;
            mild_up.push(HlCandle { open_time_ms: 0, high: px_m * 1.003, low: px_m * 0.997, close: px_m });
        }
        assert_eq!(evaluate_macro_tsmom(&mild_up, px_m).unwrap().signal_dir, None);
        assert_eq!(evaluate_macro_tsmom(&down_bars, 120.0).unwrap().signal_dir, None);

        // Protective brake: SHORT squeeze hard stop (+6%) & wide trailing stop (+7% from trough)
        let (hold_s, _, stop_s) = check_macro_trend_exit(false, 50_000.0, 50_000.0, 52_000.0);
        assert!(!hold_s);
        assert!((stop_s - 53_000.0).abs() < 1e-6);

        let (sl_s, reason_sl_s, _) = check_macro_trend_exit(false, 50_000.0, 50_000.0, 53_100.0);
        assert!(sl_s && reason_sl_s.contains("損切"));

        // Profitable SHORT from 50k -> 40k trough -> bounces to 42.9k (>= 42.8k) => trailing profit exit!
        let (tr_s, reason_tr_s, stop_tr_s) =
            check_macro_trend_exit(false, 50_000.0, 40_000.0, 42_900.0);
        assert!(tr_s && reason_tr_s.contains("トレーリング"));
        assert!((stop_tr_s - 42_800.0).abs() < 1e-6);

        // Protective brake: LONG flash crash hard stop (-6%) & trailing stop (-7% from peak)
        let (sl_l, reason_sl_l, _) = check_macro_trend_exit(true, 100.0, 100.0, 93.5);
        assert!(sl_l && reason_sl_l.contains("損切"));
        let (tr_l, reason_tr_l, _) = check_macro_trend_exit(true, 100.0, 130.0, 120.5);
        assert!(tr_l && reason_tr_l.contains("トレーリング"));
    }

    #[test]
    fn wick_catcher_triggers_only_on_4pct_plunge_and_respects_exits() {
        let bars = vec![
            HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
            HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
            HlCandle { open_time_ms: 0, high: 100.0, low: 95.0, close: 95.5 },
        ];
        let mild = evaluate_wick_catcher(&bars, 97.5).unwrap();
        assert!(!mild.trigger_buy);
        // Falling knife still pinned at wick low (0% bounce) must NOT trigger
        let falling = evaluate_wick_catcher(&bars, 95.0).unwrap();
        assert!(!falling.trigger_buy);
        // Plunge <= -4% followed by +0.84% bounce off 95.0 wick low triggers LONG
        let crash = evaluate_wick_catcher(&bars, 95.8).unwrap();
        assert!(crash.trigger_buy);

        // Inverted R:R: TP +3.0% / SL -2.5%
        assert!(!check_wick_exit(95.8, 95.8 * 1.026, 600).0);
        assert!(check_wick_exit(95.8, 95.8 * 1.031, 600).0);
        assert!(check_wick_exit(95.8, 95.8 * 0.974, 600).0);
        assert!(check_wick_exit(95.8, 96.0, 6 * 3600).0);
        assert!(!check_wick_exit(95.8, 96.5, 3600).0);
    }

    #[test]
    fn dip_buyer_blocks_downtrend_and_fires_on_uptrend_rsi_rebound() {
        // Steady uptrend to 150, then brief pullback dipping RSI <= 35, then 1 green bounce bar still > EMA60
        let mut bars = Vec::new();
        let mut px = 100.0;
        for _ in 0..70 {
            px += 0.9; // rises smoothly to ~163
            bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });
        }
        // Pull back gently for 14 bars (still above EMA60 ~140) so RSI drops below 35
        for _ in 0..14 {
            px -= 1.0;
            bars.push(HlCandle { open_time_ms: 0, high: px + 0.3, low: px - 0.3, close: px });
        }
        // Rebound bar (+8.0) pushing RSI from 0.0 above 35 (~38.1) while staying > EMA60
        px += 8.0;
        bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });
        // Forming candle
        bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });

        let sig_up = evaluate_dip_buyer(&bars, px).unwrap();
        assert!(sig_up.uptrend);
        assert!(sig_up.rsi_14 > 35.0);
        assert!(sig_up.trigger_buy);

        // Same candle history evaluated BELOW EMA60 must NOT buy falling knives!
        let sig_below = evaluate_dip_buyer(&bars, 110.0).unwrap();
        assert!(!sig_below.uptrend);
        assert!(!sig_below.trigger_buy);

        // +2.0% peak activates breakeven floor (entry * 1.001)
        assert!(!check_dip_buyer_exit(100.0, 101.5, 100.05, 50.0).0);
        let (be_exit, be_reason, be_px, _) = check_dip_buyer_exit(100.0, 102.2, 100.05, 50.0);
        assert!(be_exit);
        assert_eq!(be_reason, "建値撤退");
        assert!((be_px - 100.1).abs() < 1e-9);
    }

    #[test]
    fn bb_reversion_and_pair_spread_signals_behave_symmetrically() {
        // Monotonic downward band-walk (ER24 = 1.0 >= 0.35) must be suppressed
        let mut bw_bars = Vec::new();
        for _ in 0..12 {
            bw_bars.push(HlCandle { open_time_ms: 0, high: 100.3, low: 99.7, close: 100.0 });
        }
        for k in 1..=14 {
            let p = 100.0 - (k as f64) * 0.18;
            bw_bars.push(HlCandle { open_time_ms: 0, high: p + 0.2, low: p - 0.2, close: p });
        }
        bw_bars.push(HlCandle { open_time_ms: 0, high: 97.5, low: 96.8, close: 97.0 });
        assert_eq!(evaluate_bb_reversion(&bw_bars, 96.2).unwrap().entry_dir, None);

        // Choppy range (15 alternating 100.5/99.5 + 10 small dips -0.25 -> ER24 ~0.18 < 0.35, RSI ~28.6 <= 32, px < lower_bb)
        let mut bb_bars = Vec::new();
        for i in 0..15 {
            let p = if i % 2 == 0 { 100.5 } else { 99.5 };
            bb_bars.push(HlCandle { open_time_ms: 0, high: p + 0.3, low: p - 0.3, close: p });
        }
        for k in 1..=10 {
            let p = 100.0 - (k as f64) * 0.25;
            bb_bars.push(HlCandle { open_time_ms: 0, high: p + 0.2, low: p - 0.2, close: p });
        }
        bb_bars.push(HlCandle { open_time_ms: 0, high: 97.5, low: 96.8, close: 97.0 }); // forming
        let bb_sig = evaluate_bb_reversion(&bb_bars, 96.2).unwrap();
        assert_eq!(bb_sig.entry_dir, Some(1));
        assert!(check_bb_reversion_exit(true, 96.2, bb_sig.sma_20 + 0.1, bb_sig.sma_20, 1200).0);

        // Pair trade: timestamp-aligned and OLS-beta-hedged (missing middle BTC bar + 2x beta alt)
        let mut alt_c = Vec::new();
        let mut btc_c = Vec::new();
        for i in 0..80u64 {
            let b = 50_000.0 * (1.0 + 0.01 * ((i as f64) * 0.3).sin());
            let osc = if i % 2 == 0 { 1.004 } else { 0.996 };
            // 2.0x beta sensitivity to BTC move around 0.03 * 50k ratio
            let a = 1500.0 * (b / 50_000.0).powf(2.0) * osc;
            let ts = 1_700_000_000_000u64 + i * 3_600_000;
            alt_c.push(HlCandle { open_time_ms: ts, high: a + 5.0, low: a - 5.0, close: a });
            if i != 35 {
                btc_c.push(HlCandle { open_time_ms: ts, high: b + 100.0, low: b - 100.0, close: b });
            }
        }
        // BTC rallied +4% at entry, 2x-beta alt unchanged -> spread underperformed steeply -> LONG ALT (z <= -2.3)
        let pair_sig = evaluate_pair_spread(&alt_c, &btc_c, 1500.0, 52_000.0).unwrap();
        assert_eq!(pair_sig.entry_dir, Some(1));
        assert!(pair_sig.z_score < -2.3);
        assert!(check_pair_exit(true, -0.2, 3600).0);
        assert!(check_pair_exit(true, -4.5, 3600).0);
        assert!(!check_pair_exit(true, -1.5, 3600).0);
        assert_eq!(resolve_pair_alt_coin("BTC"), "ETH");
        assert_eq!(resolve_pair_alt_coin("SOL"), "SOL");
    }

    #[test]
    fn funding_short_requires_ema20_peak_out_and_enforces_hard_sl() {
        let mut bars = Vec::new();
        for i in 0..25 {
            let p = 100.0 + (i as f64) * 0.5;
            bars.push(HlCandle { open_time_ms: 0, high: p + 0.3, low: p - 0.3, close: p });
        }
        // Uptrend still above EMA20 -> must NOT enter naked FR short
        assert!(!funding_short_entry_allowed(Some(&bars), 115.0));
        // Peaked out below EMA20 -> allowed
        assert!(funding_short_entry_allowed(Some(&bars), 102.0));
        assert!(!funding_short_entry_allowed(None, 102.0));

        let params = HlStrategyParams::default();
        // +5.6% squeeze from 100.0 triggers hard SL even if FR is still high (+40%)
        let (sl_exit, sl_reason, sl_px) = check_funding_short_exit_with_params(100.0, 105.6, 40.0, &params);
        assert!(sl_exit);
        assert!(sl_reason.contains("損切"));
        assert!((sl_px - 105.5).abs() < 1e-9);

        // FR cooling below 5% triggers clean exit
        let (fr_exit, fr_reason, _) = check_funding_short_exit_with_params(100.0, 100.5, 4.2, &params);
        assert!(fr_exit);
        assert!(fr_reason.contains("FR低下"));
    }

    #[test]
    fn crash_shield_triggers_on_btc_drop_and_respects_hold_and_recovery() {
        let cfg = CrashShieldConfig::default();
        let mut hist: HashMap<String, VecDeque<(u64, f64)>> = HashMap::new();
        let mut btc = VecDeque::new();
        btc.push_back((1000, 60_000.0));
        btc.push_back((1900, 59_100.0)); // -1.5% in 15m -> triggers BTC 1.2% guard
        hist.insert("BTC".to_string(), btc);
        let mut eth = VecDeque::new();
        eth.push_back((1000, 1650.0));
        eth.push_back((1900, 1638.0));
        hist.insert("ETH".to_string(), eth);

        let ev = evaluate_crash_shield(&cfg, 1900, "ETH", 1638.0, &hist, None, false, 0, false, 0);
        assert!(ev.active);
        assert!(!ev.squeeze_active);
        assert!(ev.active_until_unix >= 1900 + cfg.hold_secs);
        assert!(ev.reason.as_deref().unwrap_or("").contains("BTC"));

        // Stabilized prices BEFORE hold expires -> still paused
        hist.get_mut("BTC").unwrap().push_back((2500, 59_200.0));
        hist.get_mut("ETH").unwrap().push_back((2500, 1640.0));
        let ev_hold = evaluate_crash_shield(
            &cfg,
            2500,
            "ETH",
            1640.0,
            &hist,
            None,
            true,
            ev.active_until_unix,
            false,
            0,
        );
        assert!(ev_hold.active);

        // After hold expires with flat/rebounding prices -> resumes cleanly
        let resume_ts = ev.active_until_unix + 60;
        hist.get_mut("BTC").unwrap().push_back((resume_ts - 900, 59_200.0));
        hist.get_mut("BTC").unwrap().push_back((resume_ts, 59_350.0));
        hist.get_mut("ETH").unwrap().push_back((resume_ts - 900, 1640.0));
        hist.get_mut("ETH").unwrap().push_back((resume_ts, 1645.0));
        let ev_resumed = evaluate_crash_shield(
            &cfg,
            resume_ts,
            "ETH",
            1645.0,
            &hist,
            None,
            true,
            ev.active_until_unix,
            false,
            0,
        );
        assert!(!ev_resumed.active);
    }

    #[test]
    fn squeeze_shield_triggers_on_sharp_rally_and_recovers_cleanly() {
        let cfg = CrashShieldConfig::default();
        let mut hist: HashMap<String, VecDeque<(u64, f64)>> = HashMap::new();
        let mut btc = VecDeque::new();
        btc.push_back((1000, 52_000.0));
        btc.push_back((1900, 52_200.0));
        hist.insert("BTC".to_string(), btc);
        let mut eth = VecDeque::new();
        eth.push_back((1000, 1500.0));
        eth.push_back((1900, 1527.0)); // +1.8% in 15m -> triggers ETH 1.5% squeeze sell-pause
        hist.insert("ETH".to_string(), eth);

        let ev = evaluate_crash_shield(&cfg, 1900, "ETH", 1527.0, &hist, None, false, 0, false, 0);
        assert!(!ev.active);
        assert!(ev.squeeze_active);
        assert!(ev.squeeze_until_unix >= 1900 + cfg.hold_secs);
        assert!(ev.squeeze_reason.as_deref().unwrap_or("").contains("ETH"));

        // At +31m, 1h return is still +1.73% (> +1.0%) -> stays protected until 1h momentum cools
        let mid_ts = ev.squeeze_until_unix + 60;
        hist.get_mut("BTC").unwrap().push_back((mid_ts - 900, 52_200.0));
        hist.get_mut("BTC").unwrap().push_back((mid_ts, 52_220.0));
        hist.get_mut("ETH").unwrap().push_back((mid_ts - 900, 1527.0));
        hist.get_mut("ETH").unwrap().push_back((mid_ts, 1526.0));
        let ev_still_hot = evaluate_crash_shield(
            &cfg,
            mid_ts,
            "ETH",
            1526.0,
            &hist,
            None,
            false,
            0,
            true,
            ev.squeeze_until_unix,
        );
        assert!(ev_still_hot.squeeze_active);

        // Once 1h price stabilizes (no longer > +1.0%/1h) -> squeeze clears cleanly
        let resume_ts = mid_ts + 2200;
        hist.get_mut("BTC").unwrap().push_back((resume_ts - 900, 52_220.0));
        hist.get_mut("BTC").unwrap().push_back((resume_ts, 52_230.0));
        hist.get_mut("ETH").unwrap().push_back((resume_ts - 900, 1526.0));
        hist.get_mut("ETH").unwrap().push_back((resume_ts, 1525.0));
        let ev_done = evaluate_crash_shield(
            &cfg,
            resume_ts,
            "ETH",
            1525.0,
            &hist,
            None,
            false,
            0,
            true,
            ev.squeeze_until_unix,
        );
        assert!(!ev_done.squeeze_active);
    }

    #[test]
    fn market_regime_and_portfolio_readiness_work_consistently() {
        let calm_shield = CrashShieldEval {
            active: false,
            active_until_unix: 0,
            reason: None,
            squeeze_active: false,
            squeeze_until_unix: 0,
            squeeze_reason: None,
            btc_chg_15m_pct: 0.1,
            coin_chg_15m_pct: 0.2,
            coin_chg_1h_pct: 0.4,
            coin_chg_4h_pct: 0.6,
            broad_drop_count: 0,
            broad_rally_count: 0,
        };
        let r_calm = evaluate_market_regime(
            MarketRegime::Range,
            &calm_shield,
            0.15,
            1650.0,
            None,
            true,
            true,
            VolatileAction::MmDefensive,
            RangeReturnAction::GridStd,
        );
        assert_eq!(r_calm.regime, MarketRegime::Range);
        assert_eq!(r_calm.recommended_strategy, "grid");

        let r_calm_stay = evaluate_market_regime(
            MarketRegime::Range,
            &calm_shield,
            0.15,
            1650.0,
            None,
            true,
            true,
            VolatileAction::MmDefensive,
            RangeReturnAction::StayCurrent,
        );
        assert_eq!(r_calm_stay.recommended_strategy, "stay_current");

        let crash_shield = CrashShieldEval {
            active: true,
            active_until_unix: 9999,
            reason: Some("BTC急落".to_string()),
            squeeze_active: false,
            squeeze_until_unix: 0,
            squeeze_reason: None,
            btc_chg_15m_pct: -1.6,
            coin_chg_15m_pct: -2.0,
            coin_chg_1h_pct: -3.0,
            coin_chg_4h_pct: -4.5,
            broad_drop_count: 6,
            broad_rally_count: 0,
        };
        let r_crash = evaluate_market_regime(
            MarketRegime::Range,
            &crash_shield,
            0.55,
            1600.0,
            None,
            true,
            true,
            VolatileAction::MmDefensive,
            RangeReturnAction::GridStd,
        );
        assert_eq!(r_crash.regime, MarketRegime::VolatileCrash);
        assert_eq!(r_crash.recommended_strategy, "mm");
        assert_eq!(r_crash.recommended_preset, "mm_defensive");

        let r_crash_evac = evaluate_market_regime(
            MarketRegime::Range,
            &crash_shield,
            0.55,
            1600.0,
            None,
            false,
            true,
            VolatileAction::CloseAndWait,
            RangeReturnAction::GridStd,
        );
        assert_eq!(r_crash_evac.recommended_strategy, "close_and_wait");

        let p_cfg = PortfolioConfig::default(); // 60% Grid / 40% MN
        let p_small = evaluate_portfolio_readiness(&p_cfg, 50.0, 3, 2);
        assert!(!p_small.ready_for_parallel);
        let p_ready = evaluate_portfolio_readiness(&p_cfg, 200.0, 3, 2);
        assert!(p_ready.ready_for_parallel);
    }

    #[test]
    fn auto_regime_switch_respects_volatile_action_range_return_and_manual_mn() {
        // 1. PauseOnly never switches out of Grid on VolatileCrash
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::Grid,
                "grid_std",
                MarketRegime::VolatileCrash,
                VolatileAction::PauseOnly,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                None,
            ),
            RegimeSwitchDecision::NoChange
        );

        // 2. MmDefensive switches Grid -> Defensive MM
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::Grid,
                "grid_std",
                MarketRegime::VolatileCrash,
                VolatileAction::MmDefensive,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                None,
            ),
            RegimeSwitchDecision::SwitchToMmDefensive
        );

        // 3. MarketNeutral switches Grid -> MN when feasible, and falls back to MmDefensive when not
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::Grid,
                "grid_std",
                MarketRegime::VolatileCrash,
                VolatileAction::MarketNeutral,
                RangeReturnAction::StayCurrent,
                false,
                false,
                true,
                None,
            ),
            RegimeSwitchDecision::SwitchToMarketNeutral {
                from_volatile: true
            }
        );
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::Grid,
                "grid_std",
                MarketRegime::VolatileCrash,
                VolatileAction::MarketNeutral,
                RangeReturnAction::StayCurrent,
                false,
                false,
                false,
                None,
            ),
            RegimeSwitchDecision::SwitchToMmDefensive
        );

        // 4. CloseAndWait evacuates Grid/MM immediately on VolatileCrash, but NEVER disturbs manual MN!
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::Grid,
                "grid_std",
                MarketRegime::VolatileCrash,
                VolatileAction::CloseAndWait,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                None,
            ),
            RegimeSwitchDecision::EvacuateToUsdc
        );
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::MarketNeutral,
                "mn_24h",
                MarketRegime::VolatileCrash,
                VolatileAction::CloseAndWait,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                None,
            ),
            RegimeSwitchDecision::NoChange
        );

        // 5. Manual MN (allow_mn=false, auto_entered_mn=false) is NEVER kicked out on Range
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::MarketNeutral,
                "mn_24h",
                MarketRegime::Range,
                VolatileAction::MmDefensive,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                Some(30_000),
            ),
            RegimeSwitchDecision::NoChange
        );

        // 6. Auto-entered MN returns to Grid after 6h when RangeReturnAction::GridStd,
        //    but stays in MN when RangeReturnAction::StayCurrent or before 6h cooldown
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::MarketNeutral,
                "mn_24h",
                MarketRegime::Range,
                VolatileAction::MarketNeutral,
                RangeReturnAction::GridStd,
                false,
                true,
                true,
                Some(3_600),
            ),
            RegimeSwitchDecision::NoChange
        );
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::MarketNeutral,
                "mn_24h",
                MarketRegime::Range,
                VolatileAction::MarketNeutral,
                RangeReturnAction::GridStd,
                false,
                true,
                true,
                Some(22_000),
            ),
            RegimeSwitchDecision::SwitchToGrid {
                preset_id: "grid_std"
            }
        );
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::MarketNeutral,
                "mn_24h",
                MarketRegime::Range,
                VolatileAction::MarketNeutral,
                RangeReturnAction::StayCurrent,
                false,
                true,
                true,
                Some(22_000),
            ),
            RegimeSwitchDecision::NoChange
        );

        // 7. DynamicMm stays on DynamicMm in Range when RangeReturnAction::StayCurrent
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::DynamicMm,
                "mm_defensive",
                MarketRegime::Range,
                VolatileAction::MmDefensive,
                RangeReturnAction::StayCurrent,
                false,
                false,
                true,
                Some(7_200),
            ),
            RegimeSwitchDecision::NoChange
        );
        assert_eq!(
            decide_auto_regime_switch(
                HlStrategyMode::DynamicMm,
                "mm_defensive",
                MarketRegime::Range,
                VolatileAction::MmDefensive,
                RangeReturnAction::GridStd,
                false,
                false,
                true,
                Some(7_200),
            ),
            RegimeSwitchDecision::SwitchToGrid {
                preset_id: "grid_std"
            }
        );
    }

    #[test]
    fn auto_predict_detects_macro_aligned_breakout_and_calm_grid_coin() {
        let mut markets = HashMap::new();
        let mut candles = HashMap::new();

        for &coin in MONITORED_HL_COINS {
            let mut bars = Vec::with_capacity(185);
            for i in 0..185 {
                let close = if coin == "SOL" {
                    if i < 170 {
                        100.0 + (i as f64) * 0.03
                    } else {
                        105.1 + ((i - 170) as f64) * 0.45
                    }
                } else {
                    100.0 + if i % 2 == 0 { 0.8 } else { -0.8 }
                };
                bars.push(HlCandle {
                    open_time_ms: 0,
                    high: close + 0.25,
                    low: close - 0.25,
                    close,
                });
            }
            let last_c = bars.last().unwrap().close;
            let mark_px = if coin == "SOL" { last_c + 0.2 } else { last_c };
            candles.insert(coin.to_string(), bars);
            markets.insert(
                coin.to_string(),
                HlAssetMarket {
                    coin: coin.to_string(),
                    asset_index: 0,
                    sz_decimals: 2,
                    max_leverage: 20,
                    mark_px,
                    mid_px: mark_px,
                    funding_1h: 0.0,
                    funding_apr_pct: 5.0,
                    day_ntl_vlm: 100_000_000.0,
                },
            );
        }

        let params = HlStrategyParams::default();
        assert!((params.auto_predict_min_er - 0.42).abs() < 1e-9);
        let eval_break = evaluate_auto_predict(&markets, &candles, &params);
        assert_eq!(eval_break.coins.len(), MONITORED_HL_COINS.len());
        assert_eq!(eval_break.phase, "TREND_SIGNAL");
        let bt = eval_break.best_trend.as_ref().unwrap();
        assert_eq!(bt.coin, "SOL");
        assert!(bt.is_long);
        assert!(bt.er_12 >= 0.42);

        let mut calm_candles = HashMap::new();
        let mut calm_markets = HashMap::new();
        for &coin in MONITORED_HL_COINS {
            let mut bars = Vec::with_capacity(185);
            for i in 0..185 {
                let amp = if coin == "HYPE" { 1.4 } else { 0.4 };
                let close = 100.0 + if i % 2 == 0 { amp } else { -amp };
                bars.push(HlCandle {
                    open_time_ms: 0,
                    high: 100.0 + amp + 0.1,
                    low: 100.0 - amp - 0.1,
                    close,
                });
            }
            calm_candles.insert(coin.to_string(), bars);
            calm_markets.insert(
                coin.to_string(),
                HlAssetMarket {
                    coin: coin.to_string(),
                    asset_index: 0,
                    sz_decimals: 2,
                    max_leverage: 20,
                    mark_px: 100.0,
                    mid_px: 100.0,
                    funding_1h: 0.0,
                    funding_apr_pct: 5.0,
                    day_ntl_vlm: 100_000_000.0,
                },
            );
        }
        let eval_calm = evaluate_auto_predict(&calm_markets, &calm_candles, &params);
        assert_eq!(eval_calm.phase, "CALM_GRID");
        assert!(eval_calm.calm_hours >= params.auto_predict_calm_hours);
        let bg = eval_calm.best_grid.as_ref().unwrap();
        assert_eq!(bg.coin, "HYPE");
    }

    #[test]
    fn auto_predict_rejects_wick_only_breakout_counter_trend_and_low_er() {
        let mut candles = HashMap::new();
        let mut markets = HashMap::new();
        for &coin in MONITORED_HL_COINS {
            let mut bars = Vec::with_capacity(185);
            for i in 0..185 {
                let close = if coin == "BTC" {
                    // Counter-trend bounce: long downtrend where last_close rallies above 20h high while EMA20 < EMA168
                    if i < 170 {
                        200.0 - (i as f64) * 0.25
                    } else {
                        157.5 + ((i - 170) as f64) * 0.35
                    }
                } else if coin == "ETH" {
                    // Wick-only breakout: prior completed bar had high spike, current closed bar is inside 20h high even though live mark_px poked above
                    100.0
                } else {
                    100.0
                };
                let high = if coin == "ETH" && i == 180 {
                    103.0
                } else {
                    close + 0.2
                };
                bars.push(HlCandle {
                    open_time_ms: 0,
                    high,
                    low: close - 0.2,
                    close,
                });
            }
            let mark_px = if coin == "ETH" {
                104.5
            } else {
                bars.last().unwrap().close + 0.3
            };
            candles.insert(coin.to_string(), bars);
            markets.insert(
                coin.to_string(),
                HlAssetMarket {
                    coin: coin.to_string(),
                    asset_index: 0,
                    sz_decimals: 2,
                    max_leverage: 20,
                    mark_px,
                    mid_px: mark_px,
                    funding_1h: 0.0,
                    funding_apr_pct: 5.0,
                    day_ntl_vlm: 100_000_000.0,
                },
            );
        }
        let params = HlStrategyParams {
            auto_predict_allow_calm_grid: false,
            ..Default::default()
        };
        let eval = evaluate_auto_predict(&markets, &candles, &params);
        assert_eq!(eval.phase, "CASH_WAIT");
        assert!(eval.best_trend.is_none());
    }

    #[test]
    fn directional_grid_ema168_bias_enforces_hysteresis_band() {
        let mut candles: Vec<HlCandle> = (0..180)
            .map(|_| HlCandle {
                open_time_ms: 0,
                high: 100.5,
                low: 99.5,
                close: 100.0,
            })
            .collect();
        // Forming bar at end doesn't distort completed EMA(168)=100.0
        candles.push(HlCandle {
            open_time_ms: 0,
            high: 110.0,
            low: 95.0,
            close: 105.0,
        });
        let up = evaluate_grid_ema168_bias(&candles, 101.2, None, 0.75).unwrap();
        assert_eq!(up.bias, GridDirectionBias::LongOnly);
        // Inside ±0.75% deadband holds previous LongOnly bias
        let hold = evaluate_grid_ema168_bias(&candles, 99.5, Some(GridDirectionBias::LongOnly), 0.75).unwrap();
        assert_eq!(hold.bias, GridDirectionBias::LongOnly);
        // Below -0.75% flips to ShortOnly
        let down = evaluate_grid_ema168_bias(&candles, 99.0, Some(GridDirectionBias::LongOnly), 0.75).unwrap();
        assert_eq!(down.bias, GridDirectionBias::ShortOnly);
    }

    #[test]
    fn reversal_basket_longs_losers_shorts_winners_and_guards_falling_knives() {
        let mut candles = HashMap::new();
        let mut fr_map = HashMap::new();
        for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
            fr_map.insert(coin.to_string(), 5.0);
            let mut bars = Vec::with_capacity(60);
            for h in 0..60 {
                // First 35 bars gently oscillating around 100 so 48h vol >= 0.002;
                // final 24h diverges per coin.
                let osc = if h % 2 == 0 { 0.4 } else { -0.4 };
                let drift = if h < 36 {
                    0.0
                } else {
                    let frac = (h - 35) as f64 / 23.0;
                    if coin == "DOGE" {
                        -22.0 * frac // Falling knife (-22% 24h) -> must be excluded from LONGS!
                    } else if idx < 3 {
                        -6.0 * frac // Oversold moderate losers -> should be LONGS
                    } else if idx >= MN_UNIVERSE_COINS.len() - 3 {
                        8.0 * frac // Overbought winners -> should be SHORTS
                    } else {
                        0.0
                    }
                };
                let c = 100.0 + osc + drift;
                bars.push(HlCandle {
                    open_time_ms: h as u64 * 3_600_000,
                    high: c + 0.5,
                    low: c - 0.5,
                    close: c,
                });
            }
            candles.insert(coin.to_string(), bars);
        }
        let plan = compute_reversal_plan(&candles, &fr_map, &HashMap::new(), 120.0, 1, 15.0).unwrap();
        assert_eq!(plan.top_k, 3);
        assert!(!plan.longs.iter().any(|a| a.coin == "DOGE"));
        assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
        assert!(plan.shorts.iter().any(|a| ["BNB", "UNI", "NEAR"].contains(&a.coin.as_str())));
    }

    #[test]
    fn cash_carry_entry_and_6h_low_fr_exit_work_safely() {
        let params = HlStrategyParams::default();
        let ok = evaluate_cash_carry_entry(18.0, 58.10, 58.00, 10_000_000.0, &params);
        assert!(ok.allow);
        let bad_basis = evaluate_cash_carry_entry(18.0, 58.50, 58.00, 10_000_000.0, &params);
        assert!(!bad_basis.allow);
        let bad_vlm = evaluate_cash_carry_entry(18.0, 58.00, 58.00, 100_000.0, &params);
        assert!(!bad_vlm.allow);

        let leg_ntl = compute_cash_carry_leg_notional(162.0, 2);
        assert!((leg_ntl - 162.0 / 1.625).abs() < 1e-6);

        let (ex1, _, since1) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), None, 1_000, &params);
        assert!(!ex1);
        assert_eq!(since1, Some(1_000));
        // Still holding below 6h
        let (ex2, _, _) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), since1, 1_000 + 5 * 3600, &params);
        assert!(!ex2);
        // Exit after 6h continuous low FR
        let (ex3, r3, _) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), since1, 1_000 + 6 * 3600, &params);
        assert!(ex3);
        assert!(r3.contains("6h"));
        // Recovery resets timer
        let (ex4, _, since4) = check_cash_carry_exit_with_params(10.0, 58.0, Some(100.0), since1, 2_000, &params);
        assert!(!ex4);
        assert!(since4.is_none());
        // Hard negative FR exits immediately
        let (ex5, r5, _) = check_cash_carry_exit_with_params(-6.0, 58.0, Some(100.0), None, 2_000, &params);
        assert!(ex5);
        assert!(r5.contains("マイナス"));
    }
}
