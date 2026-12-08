use anyhow::{anyhow, Result};

use crate::config::MAX_HL_LEVERAGE;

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
