use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};

use crate::{
    client::HlCandle,
    config::MN_UNIVERSE_COINS,
};

use super::params::HlStrategyParams;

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
