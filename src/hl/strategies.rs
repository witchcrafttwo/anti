use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};

use crate::{
    client::HlCandle,
    config::{MAX_HL_LEVERAGE, MN_UNIVERSE_COINS},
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

fn z_normalize(raw: &HashMap<String, f64>) -> HashMap<String, f64> {
    if raw.is_empty() {
        return HashMap::new();
    }
    let n = raw.len() as f64;
    let mean = raw.values().sum::<f64>() / n;
    let var = raw.values().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let std = var.sqrt();
    let denom = if std > 1e-12 { std } else { 1.0 };
    raw.iter()
        .map(|(k, v)| (k.clone(), (v - mean) / denom))
        .collect()
}

/// Computes a dollar-neutral Multi-Skip-Momentum basket plan across the 12 core liquid coins.
///
/// - Uses completed 1h candles only (excludes last forming candle).
/// - Combines 72h (skip 4h), 168h (skip 12h), and 336h (skip 12h) volatility-adjusted momentum.
/// - Filters extreme funding headwinds (> +80% APR for longs, < -80% APR for shorts).
/// - Applies hysteresis buffer (`buffer_k`) to existing holdings to suppress turnover costs.
/// - Allocates inverse-volatility weights while guaranteeing >= $10.50 notional per leg.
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

    let mut raw_s1: HashMap<String, f64> = HashMap::new();
    let mut raw_s2: HashMap<String, f64> = HashMap::new();
    let mut raw_s3: HashMap<String, f64> = HashMap::new();
    let mut vols: HashMap<String, f64> = HashMap::new();
    let mut valid_coins: Vec<String> = Vec::new();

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

        // 48h hourly return volatility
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
            continue;
        }
        let vol_48h = (s2_sum / cnt as f64).sqrt().max(0.002);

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

        raw_s1.insert(coin.to_string(), s1);
        raw_s2.insert(coin.to_string(), s2);
        raw_s3.insert(coin.to_string(), s3);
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

    let mut combined_raw: HashMap<String, f64> = HashMap::new();
    for c in &valid_coins {
        let sc = 0.25 * z1.get(c).copied().unwrap_or(0.0)
            + 0.50 * z2.get(c).copied().unwrap_or(0.0)
            + 0.25 * z3.get(c).copied().unwrap_or(0.0);
        combined_raw.insert(c.clone(), sc);
    }
    let z_final = z_normalize(&combined_raw);

    let mut ranked: Vec<MnCoinScore> = valid_coins
        .iter()
        .map(|c| MnCoinScore {
            coin: c.clone(),
            score: z_final.get(c).copied().unwrap_or(0.0),
            vol_48h: vols.get(c).copied().unwrap_or(0.01),
            funding_apr_pct: funding_apr_by_coin.get(c).copied().unwrap_or(0.0),
        })
        .collect();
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

    // 1. Keep existing positions that still pass hysteresis buffer + FR filter
    let mut existing_long_candidates: Vec<(usize, String)> = Vec::new();
    let mut existing_short_candidates: Vec<(usize, String)> = Vec::new();
    for (coin, &szi) in current_positions_signed {
        let Some(&idx) = rank_index.get(coin) else {
            continue;
        };
        let fr = ranked[idx].funding_apr_pct;
        if szi > 1e-12 && idx < top_k + buffer_k && fr <= 80.0 {
            existing_long_candidates.push((idx, coin.clone()));
        } else if szi < -1e-12 && idx >= n_ranked.saturating_sub(top_k + buffer_k) && fr >= -80.0 {
            existing_short_candidates.push((idx, coin.clone()));
        }
    }
    existing_long_candidates.sort_by_key(|(idx, _)| *idx);
    existing_short_candidates.sort_by(|a, b| b.0.cmp(&a.0));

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

    // 2. Fill remaining long slots from top of ranked list (avoiding extreme positive FR > +80%)
    for item in &ranked {
        if chosen_longs.len() >= top_k {
            break;
        }
        if item.funding_apr_pct <= 80.0 && !used.contains(&item.coin) {
            used.insert(item.coin.clone());
            chosen_longs.push(item.coin.clone());
        }
    }
    // Fallback if FR filter excluded too many
    for item in &ranked {
        if chosen_longs.len() >= top_k {
            break;
        }
        if !used.contains(&item.coin) {
            used.insert(item.coin.clone());
            chosen_longs.push(item.coin.clone());
        }
    }

    // 3. Fill remaining short slots from bottom of ranked list (avoiding extreme negative FR < -80%)
    for item in ranked.iter().rev() {
        if chosen_shorts.len() >= top_k {
            break;
        }
        if item.funding_apr_pct >= -80.0 && !used.contains(&item.coin) {
            used.insert(item.coin.clone());
            chosen_shorts.push(item.coin.clone());
        }
    }
    for item in ranked.iter().rev() {
        if chosen_shorts.len() >= top_k {
            break;
        }
        if !used.contains(&item.coin) {
            used.insert(item.coin.clone());
            chosen_shorts.push(item.coin.clone());
        }
    }

    // 4. Inverse-volatility risk-parity weighting with strict $10.50 floor per leg
    let side_usd = target_gross_usd / 2.0;
    let allocate_side = |coins: &[String], is_long: bool| -> Vec<MnTargetAllocation> {
        let floor_usd = 10.50;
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

    let longs = allocate_side(&chosen_longs, true);
    let shorts = allocate_side(&chosen_shorts, false);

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
    let summary_line = format!("LONG: {l_str} | SHORT: {s_str}");

    Ok(MnPlan {
        top_k,
        longs,
        shorts,
        summary_line,
    })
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
}
