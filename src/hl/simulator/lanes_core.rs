use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{CASH_CARRY_ELIGIBLE_COINS, MAX_HL_CASH_CARRY_LEVERAGE, MAX_HL_MN_LEVERAGE},
    live::{evaluate_trend_breakout, evaluate_trend_exit_status, GridAdvice, TREND_TRAIL_ACTIVATE_PROFIT_PCT},
    strategies::{
        check_cash_carry_exit_with_params, check_funding_short_exit_with_params,
        check_mn_basket_exit, compute_cash_carry_leg_notional, compute_mm_quote,
        compute_mn_plan_with_vol_brake, compute_reversal_plan_with_vol_brake,
        evaluate_cash_carry_entry, evaluate_grid_ema168_bias, funding_short_entry_allowed,
        mm_preset_spec, needs_requote, GridDirectionBias, HlStrategyParams, MnVolBrakeOpts,
        CASH_CARRY_COOLDOWN_SECS, CASH_CARRY_MIN_SPOT_DAY_VLM_USD, FUNDING_SL_COOLDOWN_SECS,
        MN_BASKET_TRAIL_ACTIVATE_PCT, MN_BASKET_TRAIL_PULLBACK_PCT,
    },
};

use super::{
    account::{SimGridOrder, SimMnPosition, SimSingleAssetAccount, SIM_MAKER_FEE, SIM_MN_MAKER_CHASE_COST,
        SIM_SPOT_TAKER_FEE, SIM_STOP_LOSS_DD_PCT, SIM_TAKER_FEE, SIM_TAKER_SLIPPAGE},
    SimGridAdvice,
};

fn default_grid_half_pct() -> f64 {
    4.0
}
fn default_grid_rungs() -> usize {
    8
}

/// Custom serde helper for `BTreeMap<usize, V>` inside internally-tagged enums
/// (`#[serde(tag = "kind")]`), where serde buffers map keys as JSON strings (`"0"`, `"1"`, ...)
/// and standard `BTreeMap<usize, V>` deserialization fails on restart.
mod usize_key_map {
    use std::collections::BTreeMap;

    use serde::{de, ser::SerializeMap, Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S, V>(map: &BTreeMap<usize, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        V: Serialize,
    {
        let mut s = serializer.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            s.serialize_entry(&k.to_string(), v)?;
        }
        s.end()
    }

    pub fn deserialize<'de, D, V>(deserializer: D) -> Result<BTreeMap<usize, V>, D::Error>
    where
        D: Deserializer<'de>,
        V: Deserialize<'de>,
    {
        let raw = BTreeMap::<String, V>::deserialize(deserializer)?;
        let mut out = BTreeMap::new();
        for (k, v) in raw {
            let idx = k.parse::<usize>().map_err(de::Error::custom)?;
            out.insert(idx, v);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimGridLane {
    pub(super) acc: SimSingleAssetAccount,
    #[serde(default = "default_grid_half_pct")]
    pub(super) half_pct: f64,
    #[serde(default = "default_grid_rungs")]
    pub(super) rungs: usize,
    pub(super) lower_usd: Option<f64>,
    pub(super) upper_usd: Option<f64>,
    pub(super) step_usd: f64,
    pub(super) order_usd: f64,
    #[serde(default, with = "usize_key_map")]
    pub(super) orders: BTreeMap<usize, SimGridOrder>,
    #[serde(default)]
    pub(super) directional_ema168: bool,
    #[serde(default)]
    pub(super) active_bias: Option<GridDirectionBias>,
    pub(super) note: String,
}

impl SimGridLane {
    pub(super) fn new(capital_usd: f64, half_pct: f64, rungs: usize) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            half_pct: half_pct.clamp(2.0, 25.0),
            rungs: rungs.clamp(4, 20),
            lower_usd: None,
            upper_usd: None,
            step_usd: 0.0,
            order_usd: 0.0,
            orders: BTreeMap::new(),
            directional_ema168: false,
            active_bias: None,
            note: "価格受信待ち".to_string(),
        }
    }

    pub(super) fn new_directional(capital_usd: f64, half_pct: f64, rungs: usize) -> Self {
        let mut s = Self::new(capital_usd, half_pct, rungs);
        s.directional_ema168 = true;
        s.note = "EMA168 1h足読込待ち".to_string();
        s
    }

    pub(super) fn init_grid(&mut self, mid_px: f64, capital_usd: f64, leverage: u32, bias: GridDirectionBias, advice: Option<GridAdvice>) {
        let rungs = self.rungs.max(4);
        let max_ntl = (capital_usd * 0.90) * (leverage as f64);
        let order_usd = (max_ntl / (rungs as f64)).max(10.50);
        if max_ntl < 21.0 {
            self.note = format!("元本×レバ ${max_ntl:.0} < 最小 $21 (増額すると稼働)");
            return;
        }
        let lo = mid_px * (1.0 - self.half_pct / 100.0);
        let hi = mid_px * (1.0 + self.half_pct / 100.0);
        let (lo, hi) = advice.map_or((lo, hi), |advice| advice.adjust(mid_px, lo, hi, false));
        let step = (hi - lo) / (rungs as f64);
        let anchor = ((mid_px - lo) / step)
            .round()
            .clamp(0.0, rungs as f64) as usize;
        let mut orders = BTreeMap::new();
        for lvl in 0..=rungs {
            if lvl == anchor {
                continue;
            }
            let px = lo + step * (lvl as f64);
            let is_buy = px < mid_px;
            let allow = match bias {
                GridDirectionBias::Neutral => true,
                GridDirectionBias::LongOnly => is_buy || self.acc.qty > 1e-12,
                GridDirectionBias::ShortOnly => !is_buy || self.acc.qty < -1e-12,
            };
            if allow {
                orders.insert(lvl, SimGridOrder { is_buy, px });
            }
        }
        self.lower_usd = Some(lo);
        self.upper_usd = Some(hi);
        self.step_usd = step;
        self.order_usd = order_usd;
        self.orders = orders;
        self.note = format!("±{:.0}% / {}本 (1本 ${order_usd:.1})", self.half_pct, rungs);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_price(
        &mut self,
        mid_px: f64,
        capital_usd: f64,
        leverage: u32,
        crash_pause: bool,
        squeeze_pause: bool,
        candles_1h: Option<&[HlCandle]>,
        params: &HlStrategyParams,
        advice: Option<GridAdvice>,
    ) -> bool {
        if mid_px <= 0.0 {
            return false;
        }
        let mut bias = GridDirectionBias::Neutral;
        let mut bias_desc = String::new();
        if self.directional_ema168 {
            let Some(bars) = candles_1h else {
                self.note = "EMA168 1h足データ収集中...".to_string();
                return false;
            };
            let Some(ev) = evaluate_grid_ema168_bias(
                bars,
                mid_px,
                self.active_bias,
                params.dir_grid_ema_band_pct,
            ) else {
                self.note = format!("EMA168 データ不足 ({}/170本)", bars.len());
                return false;
            };
            let prev = self.active_bias;
            bias = ev.bias;
            self.active_bias = Some(bias);
            bias_desc = format!(
                "EMA168 ${:.2} ({:+.1}%) {} | ",
                ev.ema_168,
                ev.dist_pct,
                bias.label()
            );
            if prev.is_some() && prev != Some(bias) {
                // Trim counter-trend entry orders on flip while keeping reduce-only unwinds
                let pos_qty = self.acc.qty;
                self.orders.retain(|_, o| match bias {
                    GridDirectionBias::LongOnly => o.is_buy || pos_qty > 1e-12,
                    GridDirectionBias::ShortOnly => !o.is_buy || pos_qty < -1e-12,
                    GridDirectionBias::Neutral => true,
                });
                let eq_base = self.acc.equity_at(mid_px).max(10.0);
                self.init_grid(mid_px, eq_base, leverage, bias, advice);
                self.note = format!("{bias_desc}反転再配置 ±{:.0}%", self.half_pct);
                return true;
            }
        }
        if self.lower_usd.is_none() {
            self.init_grid(mid_px, capital_usd, leverage, bias, advice);
            if self.lower_usd.is_some() && !bias_desc.is_empty() {
                self.note = format!("{bias_desc}{}", self.note);
            }
            return self.lower_usd.is_some();
        }
        let max_ntl = self.acc.equity_at(mid_px).max(0.0) * 0.90 * (leverage as f64);
        if max_ntl < 21.0 {
            return false;
        }
        let rungs = self.rungs.max(4);
        let block_buy = crash_pause && self.acc.qty >= -1e-12;
        let block_sell = squeeze_pause && self.acc.qty <= 1e-12;
        let mut changed = false;
        let mut filled: Vec<(usize, SimGridOrder)> = Vec::new();
        for (&lvl, ord) in &self.orders {
            let hit = (ord.is_buy && !block_buy && mid_px <= ord.px)
                || (!ord.is_buy && !block_sell && mid_px >= ord.px);
            if hit {
                filled.push((lvl, ord.clone()));
            }
        }
        for (lvl, ord) in filled {
            let cur_ntl = self.acc.qty * mid_px;
            let allowed = if ord.is_buy {
                match bias {
                    GridDirectionBias::ShortOnly => self.acc.qty < -1e-12,
                    _ => cur_ntl + self.order_usd <= max_ntl * 0.85 || cur_ntl < 0.0,
                }
            } else {
                match bias {
                    GridDirectionBias::LongOnly => self.acc.qty > 1e-12,
                    _ => -(cur_ntl - self.order_usd) <= max_ntl * 0.85 || cur_ntl > 0.0,
                }
            };
            if !allowed {
                continue;
            }
            self.orders.remove(&lvl);
            let fill_qty = if (bias == GridDirectionBias::LongOnly && !ord.is_buy)
                || (bias == GridDirectionBias::ShortOnly && ord.is_buy)
            {
                // Reduce-only TP: never flip past flat into counter-trend side
                (self.order_usd / ord.px).min(self.acc.qty.abs())
            } else {
                self.order_usd / ord.px
            };
            if fill_qty > 1e-12 {
                self.acc.fill(ord.is_buy, fill_qty, ord.px, false);
                changed = true;
            }

            let (next_lvl, next_buy) = if ord.is_buy {
                (lvl + 1, false)
            } else if lvl > 0 {
                (lvl - 1, true)
            } else {
                continue;
            };
            let place_counter = match bias {
                GridDirectionBias::Neutral => true,
                GridDirectionBias::LongOnly => next_buy || self.acc.qty > 1e-12,
                GridDirectionBias::ShortOnly => !next_buy || self.acc.qty < -1e-12,
            };
            if place_counter && next_lvl <= rungs && !self.orders.contains_key(&next_lvl) {
                if let Some(lo) = self.lower_usd {
                    let px = lo + self.step_usd * (next_lvl as f64);
                    self.orders.insert(
                        next_lvl,
                        SimGridOrder {
                            is_buy: next_buy,
                            px,
                        },
                    );
                }
            }
        }

        if let (Some(lo), Some(hi)) = (self.lower_usd, self.upper_usd) {
            if mid_px < lo * 0.985 || mid_px > hi * 1.015 {
                let eq_base = self.acc.equity_at(mid_px).max(10.0);
                self.init_grid(mid_px, eq_base, leverage, bias, advice);
                changed = true;
            }
        }
        if self.acc.mark_and_check_sl(mid_px) {
            changed = true;
        }
        let guard_tag = if block_buy {
            " | 急落買停止中"
        } else if block_sell {
            " | 急騰売停止中"
        } else {
            ""
        };
        self.note = format!(
            "{bias_desc}±{:.0}% / {}本 (1本 ${:.1}){guard_tag}",
            self.half_pct, rungs, self.order_usd
        );
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimMmLane {
    pub(super) preset_id: String,
    pub(super) acc: SimSingleAssetAccount,
    pub(super) bid_px: Option<f64>,
    pub(super) ask_px: Option<f64>,
    pub(super) last_inv_ratio: f64,
    pub(super) last_half_spread_pct: f64,
    pub(super) note: String,
}

impl SimMmLane {
    pub(super) fn new(preset_id: &str, capital_usd: f64) -> Self {
        Self {
            preset_id: preset_id.to_string(),
            acc: SimSingleAssetAccount::new(capital_usd),
            bid_px: None,
            ask_px: None,
            last_inv_ratio: 0.0,
            last_half_spread_pct: 0.0,
            note: "価格受信待ち".to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_price(
        &mut self,
        mid_px: f64,
        leverage: u32,
        vol_1m: f64,
        mom_10m: f64,
        crash_pause: bool,
        squeeze_pause: bool,
        advice: Option<GridAdvice>,
    ) -> bool {
        if mid_px <= 0.0 {
            return false;
        }
        let spec = mm_preset_spec(&self.preset_id);
        let max_ntl = self.acc.equity_at(mid_px).max(0.0) * 0.90 * (leverage as f64);
        if max_ntl < 21.0 {
            self.bid_px = None;
            self.ask_px = None;
            self.note = format!("最大建玉 ${max_ntl:.0} < 最小 $21");
            return false;
        }
        let order_usd = (max_ntl / 8.0).max(10.50);
        let mut changed = false;

        let block_buy = crash_pause && self.acc.qty >= -1e-12;
        let block_sell = squeeze_pause && self.acc.qty <= 1e-12;

        // 1. Check fills against resting virtual quotes
        if let Some(bid) = self.bid_px {
            if !block_buy && mid_px <= bid {
                let cur_ntl = self.acc.qty * mid_px;
                if cur_ntl + order_usd <= max_ntl * 0.85 || cur_ntl < 0.0 {
                    self.acc.fill(true, order_usd / bid, bid, false);
                    self.bid_px = None;
                    changed = true;
                }
            }
        }
        if let Some(ask) = self.ask_px {
            if !block_sell && mid_px >= ask {
                let cur_ntl = self.acc.qty * mid_px;
                if -(cur_ntl - order_usd) <= max_ntl * 0.85 || cur_ntl > 0.0 {
                    self.acc.fill(false, order_usd / ask, ask, false);
                    self.ask_px = None;
                    changed = true;
                }
            }
        }

        if self.acc.mark_and_check_sl(mid_px) {
            self.bid_px = None;
            self.ask_px = None;
            changed = true;
        }

        // 2. Recompute skewed quotes using shared production strategy function
        let mut q = compute_mm_quote(spec, mid_px, self.acc.qty, max_ntl, vol_1m, mom_10m);
        if let Some(advice) = advice {
            advice.adjust_mm_quote(&mut q, mid_px, 0.0);
        }
        if block_buy {
            q.bid_px = None;
            q.paused_buy = true;
        }
        if block_sell {
            q.ask_px = None;
            q.paused_sell = true;
        }
        self.last_inv_ratio = q.inventory_ratio;
        self.last_half_spread_pct = q.half_spread_pct;

        if needs_requote(self.bid_px, q.bid_px, spec.requote_drift_bps) {
            self.bid_px = q.bid_px;
        }
        if needs_requote(self.ask_px, q.ask_px, spec.requote_drift_bps) {
            self.ask_px = q.ask_px;
        }

        let pause_tag = if q.paused_buy {
            " | 急落買停止"
        } else if q.paused_sell {
            " | 急騰売停止"
        } else {
            ""
        };
        self.note = format!(
            "幅 ±{:.2}% | 在庫 {:+.0}%{pause_tag}",
            q.half_spread_pct,
            q.inventory_ratio * 100.0
        );
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimTrendLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) peak_px: f64,
    pub(super) last_exit_unix: u64,
    pub(super) last_funding_unix: u64,
    pub(super) funding_pnl_usd: f64,
    pub(super) last_high_20h: f64,
    pub(super) last_low_20h: f64,
    pub(super) note: String,
}

impl SimTrendLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            peak_px: 0.0,
            last_exit_unix: 0,
            last_funding_unix: 0,
            funding_pnl_usd: 0.0,
            last_high_20h: 0.0,
            last_low_20h: 0.0,
            note: "1h足20本データ待機中".to_string(),
        }
    }

    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        mkt: &HlAssetMarket,
        leverage: u32,
        candles_1h: Option<&[HlCandle]>,
    ) -> bool {
        let px = mkt.mark_px;
        if px <= 0.0 {
            return false;
        }
        // Accrue hourly funding while holding a position
        if self.acc.qty.abs() > 1e-12 {
            if self.last_funding_unix == 0 {
                self.last_funding_unix = now_unix;
            } else {
                let elapsed = now_unix.saturating_sub(self.last_funding_unix);
                if elapsed >= 3600 {
                    let hours = (elapsed / 3600) as f64;
                    self.last_funding_unix += (elapsed / 3600) * 3600;
                    let fr_delta = -(self.acc.qty * px) * mkt.funding_1h * hours;
                    self.acc.cash_usd += fr_delta;
                    self.funding_pnl_usd += fr_delta;
                }
            }
        } else {
            self.last_funding_unix = now_unix;
        }

        let mut changed = false;
        if self.acc.qty.abs() < 1e-12 {
            self.peak_px = 0.0;
            let Some(candles) = candles_1h else {
                self.note = "1h足データ取得待ち...".to_string();
                return false;
            };
            let Some(sig) = evaluate_trend_breakout(candles, px) else {
                self.note = "1h足20本データ待機中".to_string();
                return false;
            };
            self.last_high_20h = sig.high_20h;
            self.last_low_20h = sig.low_20h;

            let cd = if self.last_exit_unix > 0 {
                (4 * 3600u64).saturating_sub(now_unix.saturating_sub(self.last_exit_unix))
            } else {
                0
            };
            if cd > 0 {
                self.note = format!("冷却中 (残り{}分) | 上>${:.2} / 下<${:.2}", cd.div_ceil(60), sig.high_20h, sig.low_20h);
                return false;
            }
            if let Some(is_long) = sig.entry_is_long {
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (leverage as f64);
                if ntl >= 10.5 {
                    self.acc.fill(is_long, ntl / px, px, true);
                    self.peak_px = px;
                    self.note = format!(
                        "{}突入 @ ${:.3} | トレール 3% / 損切 2.5%",
                        if is_long { "ロング" } else { "ショート" },
                        px
                    );
                    changed = true;
                }
            } else {
                self.note = format!(
                    "監視中 | 上抜>${:.2} / 下抜<${:.2}",
                    sig.high_20h, sig.low_20h
                );
            }
        } else {
            let is_long = self.acc.qty > 0.0;
            if self.peak_px <= 0.0
                || (is_long && px > self.peak_px)
                || (!is_long && px < self.peak_px)
            {
                self.peak_px = px;
            }
            let st = evaluate_trend_exit_status(is_long, self.acc.avg_entry, self.peak_px, px, 3.0, 2.5);
            if st.should_exit {
                self.acc.fill(!is_long, self.acc.qty.abs(), px, true);
                self.peak_px = 0.0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({}) @ ${px:.3} → 1h冷却", st.reason);
                changed = true;
            } else if let Some(trail_px) = st.trail_stop_px {
                self.note = format!(
                    "{}保有 | トレール ${:.2} / 建値SL ${:.2}",
                    if is_long { "L" } else { "S" },
                    trail_px,
                    st.effective_sl_px
                );
            } else {
                self.note = format!(
                    "{}保有 | 損切 ${:.2} (+{:.1}%到達 ${:.2} で建値SL+)",
                    if is_long { "L" } else { "S" },
                    st.effective_sl_px,
                    TREND_TRAIL_ACTIVATE_PROFIT_PCT,
                    st.activation_px
                );
            }
        }

        if self.acc.mark_and_check_sl(px) {
            self.peak_px = 0.0;
            self.last_exit_unix = now_unix;
            changed = true;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimFundingLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) last_funding_unix: u64,
    pub(super) funding_pnl_usd: f64,
    #[serde(default)]
    pub(super) last_sl_exit_unix: u64,
    pub(super) note: String,
}

impl SimFundingLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            last_funding_unix: 0,
            funding_pnl_usd: 0.0,
            last_sl_exit_unix: 0,
            note: "FR年率 ≥ +25% 待機中".to_string(),
        }
    }

    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        mkt: &HlAssetMarket,
        leverage: u32,
        candles_1h: Option<&[HlCandle]>,
        params: &HlStrategyParams,
    ) -> bool {
        let px = mkt.mark_px;
        if px <= 0.0 {
            return false;
        }
        let safe_lev = leverage.clamp(1, 2);
        let mut changed = false;

        if self.acc.qty.abs() > 1e-12 {
            if self.last_funding_unix == 0 {
                self.last_funding_unix = now_unix;
            } else {
                let elapsed = now_unix.saturating_sub(self.last_funding_unix);
                if elapsed >= 3600 {
                    let hours = (elapsed / 3600) as f64;
                    self.last_funding_unix += (elapsed / 3600) * 3600;
                    let fr_delta = -(self.acc.qty * px) * mkt.funding_1h * hours;
                    self.acc.cash_usd += fr_delta;
                    self.funding_pnl_usd += fr_delta;
                    changed = true;
                }
            }
            let (should_exit, reason, sl_px) =
                check_funding_short_exit_with_params(self.acc.avg_entry, px, mkt.funding_apr_pct, params);
            if should_exit {
                self.acc.fill(true, self.acc.qty.abs(), px, true);
                if reason.contains("損切") {
                    self.last_sl_exit_unix = now_unix;
                }
                self.note = format!("{reason} ({:+.1}%) @ ${px:.2}", mkt.funding_apr_pct);
                changed = true;
            } else {
                self.note = format!(
                    "FR受取中 ({:+.1}% / SL ${sl_px:.2} / 累計FR {:+.2}$)",
                    mkt.funding_apr_pct, self.funding_pnl_usd
                );
            }
        } else {
            self.last_funding_unix = now_unix;
            let cd = if self.last_sl_exit_unix > 0 {
                FUNDING_SL_COOLDOWN_SECS.saturating_sub(now_unix.saturating_sub(self.last_sl_exit_unix))
            } else {
                0
            };
            let peak_out_ok = funding_short_entry_allowed(candles_1h, px);
            if cd > 0 {
                self.note = format!("損切冷却中 (残り{}分)", cd.div_ceil(60));
            } else if mkt.funding_apr_pct >= params.funding_entry_apr_pct && peak_out_ok {
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                if ntl >= 10.5 {
                    self.acc.fill(false, ntl / px, px, true);
                    self.note = format!("FR {:+.1}% (EMA20下抜け) でショート開始", mkt.funding_apr_pct);
                    changed = true;
                }
            } else if mkt.funding_apr_pct >= params.funding_entry_apr_pct {
                self.note = format!(
                    "過熱待機 (FR {:+.1}% ≥ +{:.0}% / ピークアウト待ち)",
                    mkt.funding_apr_pct, params.funding_entry_apr_pct
                );
            } else {
                self.note = format!(
                    "待機中 (現在FR {:+.1}% < +{:.0}% / 累計FR {:+.2}$)",
                    mkt.funding_apr_pct, params.funding_entry_apr_pct, self.funding_pnl_usd
                );
            }
        }

        if self.acc.mark_and_check_sl(px) {
            self.last_sl_exit_unix = now_unix;
            changed = true;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimCashCarryLane {
    pub(super) cash_usd: f64,
    pub(super) initial_capital_usd: f64,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) spot_qty: f64,
    pub(super) spot_entry_px: f64,
    pub(super) perp_qty: f64,
    pub(super) perp_entry_px: f64,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) funding_pnl_usd: f64,
    pub(super) fills_count: u64,
    pub(super) stop_loss_count: u32,
    pub(super) last_funding_unix: u64,
    #[serde(default)]
    pub(super) low_fr_since_unix: Option<u64>,
    #[serde(default)]
    pub(super) last_exit_unix: u64,
    pub(super) note: String,
}

impl SimCashCarryLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            cash_usd: capital_usd,
            initial_capital_usd: capital_usd,
            peak_equity_usd: capital_usd,
            max_drawdown_pct: 0.0,
            spot_qty: 0.0,
            spot_entry_px: 0.0,
            perp_qty: 0.0,
            perp_entry_px: 0.0,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            funding_pnl_usd: 0.0,
            fills_count: 0,
            stop_loss_count: 0,
            last_funding_unix: 0,
            low_fr_since_unix: None,
            last_exit_unix: 0,
            note: "Spot+Perp FR参入待機中".to_string(),
        }
    }

    pub(super) fn unrealized_pnl(&self, px: f64) -> f64 {
        if self.spot_qty <= 1e-12 && self.perp_qty.abs() <= 1e-12 || !px.is_finite() || px <= 0.0 {
            return 0.0;
        }
        let spot_upnl = self.spot_qty * (px - self.spot_entry_px);
        let perp_upnl = self.perp_qty * (px - self.perp_entry_px);
        spot_upnl + perp_upnl
    }

    pub(super) fn equity_at(&self, px: f64) -> f64 {
        if !px.is_finite() || px <= 0.0 {
            return self.cash_usd + self.spot_qty * self.spot_entry_px;
        }
        let spot_val = self.spot_qty * px;
        let perp_upnl = self.perp_qty * (px - self.perp_entry_px);
        self.cash_usd + spot_val + perp_upnl
    }

    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        mkt: &HlAssetMarket,
        leverage: u32,
        params: &HlStrategyParams,
    ) -> bool {
        let px = mkt.mark_px;
        if !px.is_finite() || px <= 0.0 {
            return false;
        }
        if !CASH_CARRY_ELIGIBLE_COINS
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&mkt.coin))
        {
            self.note = format!("{} は Spot 未対応 (HYPE/BTC/ETH/SOL で利用可)", mkt.coin);
            return false;
        }
        let safe_lev = leverage.clamp(1, MAX_HL_CASH_CARRY_LEVERAGE);
        let mut changed = false;

        if self.spot_qty > 1e-12 && self.perp_qty < -1e-12 {
            let cur_hour_start = (now_unix / 3600) * 3600;
            if self.last_funding_unix == 0 {
                self.last_funding_unix = cur_hour_start;
            } else {
                let prev_hour = self.last_funding_unix / 3600;
                let cur_hour = now_unix / 3600;
                if cur_hour > prev_hour {
                    let hours = (cur_hour - prev_hour) as f64;
                    self.last_funding_unix = cur_hour_start;
                    let fr_delta = -(self.perp_qty * px) * mkt.funding_1h * hours;
                    self.cash_usd += fr_delta;
                    self.funding_pnl_usd += fr_delta;
                    changed = true;
                }
            }

            let (should_exit, reason, next_low_since) = check_cash_carry_exit_with_params(
                mkt.funding_apr_pct,
                px,
                None,
                self.low_fr_since_unix,
                now_unix,
                params,
            );
            if next_low_since != self.low_fr_since_unix {
                self.low_fr_since_unix = next_low_since;
                changed = true;
            }
            if should_exit {
                let spot_exit_px = px * (1.0 - SIM_TAKER_SLIPPAGE);
                let perp_exit_px = px * (1.0 + SIM_TAKER_SLIPPAGE);
                let spot_fee = self.spot_qty * spot_exit_px * SIM_SPOT_TAKER_FEE;
                let perp_fee = self.perp_qty.abs() * perp_exit_px * SIM_TAKER_FEE;
                let spot_pnl = self.spot_qty * (spot_exit_px - self.spot_entry_px);
                let perp_pnl = self.perp_qty * (perp_exit_px - self.perp_entry_px);
                self.cash_usd += self.spot_qty * spot_exit_px + perp_pnl - spot_fee - perp_fee;
                self.realized_pnl_usd += spot_pnl + perp_pnl;
                self.fees_usd += spot_fee + perp_fee;
                self.fills_count += 2;
                self.spot_qty = 0.0;
                self.spot_entry_px = 0.0;
                self.perp_qty = 0.0;
                self.perp_entry_px = 0.0;
                self.low_fr_since_unix = None;
                self.last_exit_unix = now_unix;
                self.note = format!("{reason} ({:+.1}%) @ ${px:.2}", mkt.funding_apr_pct);
                changed = true;
            } else {
                self.note = format!(
                    "両建てFR受取中 (FR {:+.1}% / 累計FR {:+.2}$)",
                    mkt.funding_apr_pct, self.funding_pnl_usd
                );
            }
        } else {
            self.last_funding_unix = (now_unix / 3600) * 3600;
            self.low_fr_since_unix = None;
            let cd = if self.last_exit_unix > 0 {
                CASH_CARRY_COOLDOWN_SECS.saturating_sub(now_unix.saturating_sub(self.last_exit_unix))
            } else {
                0
            };
            if cd > 0 {
                self.note = format!("決済後冷却中 (残り{}分)", cd.div_ceil(60));
            } else {
                let eval = evaluate_cash_carry_entry(
                    mkt.funding_apr_pct,
                    px,
                    px,
                    CASH_CARRY_MIN_SPOT_DAY_VLM_USD,
                    params,
                );
                if eval.allow {
                    let eq = self.equity_at(px).max(0.0) * 0.90;
                    let leg_ntl = compute_cash_carry_leg_notional(eq, safe_lev);
                    if leg_ntl >= 10.5 {
                        let spot_exec_px = px * (1.0 + SIM_TAKER_SLIPPAGE);
                        let perp_exec_px = px * (1.0 - SIM_TAKER_SLIPPAGE);
                        let qty = leg_ntl / px;
                        let spot_fee = qty * spot_exec_px * SIM_SPOT_TAKER_FEE;
                        let perp_fee = qty * perp_exec_px * SIM_TAKER_FEE;
                        self.cash_usd -= qty * spot_exec_px + spot_fee + perp_fee;
                        self.fees_usd += spot_fee + perp_fee;
                        self.spot_qty = qty;
                        self.spot_entry_px = spot_exec_px;
                        self.perp_qty = -qty;
                        self.perp_entry_px = perp_exec_px;
                        self.fills_count += 2;
                        self.note = format!(
                            "Spot買い+Perpショート開始 (FR {:+.1}% / 片足 ${leg_ntl:.1})",
                            mkt.funding_apr_pct
                        );
                        changed = true;
                    } else {
                        self.note = format!(
                            "片足 ${leg_ntl:.1} < 最小 $10.5 (証拠金 $20以上推奨)"
                        );
                    }
                } else {
                    self.note = format!("待機: {}", eval.reason);
                }
            }
        }

        let eq = self.equity_at(px);
        if eq > self.peak_equity_usd {
            self.peak_equity_usd = eq;
        }
        let dd = if self.peak_equity_usd > 0.0 {
            ((self.peak_equity_usd - eq) / self.peak_equity_usd * 100.0).max(0.0)
        } else {
            0.0
        };
        if dd > self.max_drawdown_pct {
            self.max_drawdown_pct = dd;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimMnLane {
    pub(super) cash_usd: f64,
    pub(super) positions: BTreeMap<String, SimMnPosition>,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) funding_pnl_usd: f64,
    pub(super) rebalance_count: u64,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) stop_loss_count: u32,
    pub(super) dd_streak: u32,
    pub(super) last_rebal_unix: u64,
    pub(super) last_funding_unix: u64,
    #[serde(default)]
    pub(super) basket_base_eq_usd: f64,
    #[serde(default)]
    pub(super) basket_peak_pnl_pct: f64,
    #[serde(default)]
    pub(super) locked_until_rebal_unix: u64,
    #[serde(default)]
    pub(super) is_reversal: bool,
    pub(super) target_longs: Vec<String>,
    pub(super) target_shorts: Vec<String>,
    pub(super) note: String,
}

impl SimMnLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            cash_usd: capital_usd,
            positions: BTreeMap::new(),
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            funding_pnl_usd: 0.0,
            rebalance_count: 0,
            peak_equity_usd: capital_usd,
            max_drawdown_pct: 0.0,
            stop_loss_count: 0,
            dd_streak: 0,
            last_rebal_unix: 0,
            last_funding_unix: 0,
            basket_base_eq_usd: capital_usd,
            basket_peak_pnl_pct: 0.0,
            locked_until_rebal_unix: 0,
            is_reversal: false,
            target_longs: Vec::new(),
            target_shorts: Vec::new(),
            note: "12銘柄 1h足スキャン待機中".to_string(),
        }
    }

    pub(super) fn new_reversal(capital_usd: f64) -> Self {
        let mut s = Self::new(capital_usd);
        s.is_reversal = true;
        s.note = "短期回帰 12銘柄 1h足スキャン待機中".to_string();
        s
    }

    pub(super) fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.positions
            .iter()
            .map(|(coin, pos)| {
                let px = markets.get(coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
                pos.qty * (px - pos.entry_px)
            })
            .sum()
    }

    pub(super) fn equity_at(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.cash_usd + self.unrealized_pnl(markets)
    }

    pub(super) fn apply_hourly_funding(&mut self, now_unix: u64, markets: &HashMap<String, HlAssetMarket>) {
        let cur_hour_start = (now_unix / 3600) * 3600;
        if self.positions.is_empty() || self.last_funding_unix == 0 {
            self.last_funding_unix = cur_hour_start;
            return;
        }
        let prev_hour = self.last_funding_unix / 3600;
        let cur_hour = now_unix / 3600;
        if cur_hour <= prev_hour {
            return;
        }
        self.last_funding_unix = cur_hour_start;
        let mut fr_delta = 0.0;
        for (coin, pos) in &self.positions {
            if let Some(mkt) = markets.get(coin) {
                if mkt.mark_px.is_finite() && mkt.mark_px > 0.0 && mkt.funding_1h.is_finite() {
                    let notional_signed = pos.qty * mkt.mark_px;
                    fr_delta += -notional_signed * mkt.funding_1h;
                }
            }
        }
        self.cash_usd += fr_delta;
        self.funding_pnl_usd += fr_delta;
    }

    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        mn_leverage: u32,
        markets: &HashMap<String, HlAssetMarket>,
        candles_by_coin: &HashMap<String, Vec<HlCandle>>,
        params: &HlStrategyParams,
        grid_advice: SimGridAdvice<'_>,
    ) -> bool {
        self.apply_hourly_funding(now_unix, markets);

        let eq = self.equity_at(markets);
        if eq > self.peak_equity_usd {
            self.peak_equity_usd = eq;
        }
        let dd = if self.peak_equity_usd > 0.0 {
            ((self.peak_equity_usd - eq) / self.peak_equity_usd * 100.0).max(0.0)
        } else {
            0.0
        };
        if dd > self.max_drawdown_pct {
            self.max_drawdown_pct = dd;
        }
        if dd >= SIM_STOP_LOSS_DD_PCT && !self.positions.is_empty() {
            self.dd_streak += 1;
            if self.dd_streak >= 2 {
                self.close_all(markets);
                self.stop_loss_count += 1;
                self.dd_streak = 0;
                self.peak_equity_usd = self.cash_usd.max(0.0);
                self.last_rebal_unix = now_unix;
                self.basket_peak_pnl_pct = 0.0;
                self.locked_until_rebal_unix = now_unix.saturating_add(86_400);
                self.note = "仮想損切 (-12%) 発動→次回 24h 後再構築".to_string();
                return true;
            }
        } else {
            self.dd_streak = 0;
        }

        let due =
            self.last_rebal_unix == 0 || now_unix.saturating_sub(self.last_rebal_unix) >= 86_400;
        if !due {
            if self.locked_until_rebal_unix > now_unix && self.positions.is_empty() {
                let rem = self.locked_until_rebal_unix.saturating_sub(now_unix);
                self.note = format!(
                    "勝ち逃げ/防御 現金待機中 (次回24h枠まで {}h{:02}m)",
                    rem / 3600,
                    (rem % 3600) / 60
                );
                return false;
            }
            if !self.positions.is_empty() {
                let upnl = self.unrealized_pnl(markets);
                let base_eq = if self.basket_base_eq_usd > 1.0 {
                    self.basket_base_eq_usd
                } else {
                    self.cash_usd.max(1.0)
                };
                let basket_pnl_pct = (upnl / base_eq) * 100.0;
                if basket_pnl_pct > self.basket_peak_pnl_pct {
                    self.basket_peak_pnl_pct = basket_pnl_pct;
                }
                let (should_lock, lock_reason) =
                    check_mn_basket_exit(basket_pnl_pct, self.basket_peak_pnl_pct);
                if should_lock {
                    self.close_all(markets);
                    self.locked_until_rebal_unix = self.last_rebal_unix.saturating_add(86_400);
                    self.basket_peak_pnl_pct = 0.0;
                    let rem = self.locked_until_rebal_unix.saturating_sub(now_unix);
                    self.note = format!(
                        "{lock_reason} ({:+.2}%) → 次回24hまで現金待機 ({}h{:02}m)",
                        basket_pnl_pct,
                        rem / 3600,
                        (rem % 3600) / 60
                    );
                    return true;
                }
                if self.basket_peak_pnl_pct >= MN_BASKET_TRAIL_ACTIVATE_PCT {
                    let trigger = self.basket_peak_pnl_pct - MN_BASKET_TRAIL_PULLBACK_PCT;
                    if !self.note.contains("🎯トレール") {
                        self.note = format!(
                            "{} | 🎯トレール稼働 (最高 {:+.1}% / 利確 {:+.1}%)",
                            self.note, self.basket_peak_pnl_pct, trigger
                        );
                    }
                }
            }
            return false;
        }
        if candles_by_coin.len() < 8 {
            return false;
        }

        let safe_lev = mn_leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let base_target_gross = (eq * 0.90) * (safe_lev as f64);
        let fr_map: HashMap<String, f64> = markets
            .iter()
            .map(|(k, m)| (k.clone(), m.funding_apr_pct))
            .collect();
        let cur_signed: HashMap<String, f64> = self
            .positions
            .iter()
            .map(|(k, p)| (k.clone(), p.qty))
            .collect();

        let brake_opts = MnVolBrakeOpts {
            enabled: true,
            base_leverage: safe_lev as f64,
            threshold_ann_vol_pct: params.mn_vol_brake_threshold_pct,
        };
        let braked = match if self.is_reversal {
            compute_reversal_plan_with_vol_brake(
                candles_by_coin,
                &fr_map,
                &cur_signed,
                base_target_gross,
                1,
                params.rev_max_drop_24h_pct,
                brake_opts,
            )
        } else {
            compute_mn_plan_with_vol_brake(
                candles_by_coin,
                &fr_map,
                &cur_signed,
                base_target_gross,
                2,
                brake_opts,
            )
        } {
            Ok(b) => b,
            Err(err) => {
                self.note = err.to_string();
                return false;
            }
        };
        let plan = braked.plan;

        let mut desired: HashMap<String, f64> = HashMap::new();
        for a in &plan.longs {
            desired.insert(a.coin.clone(), a.target_notional_usd);
        }
        for a in &plan.shorts {
            desired.insert(a.coin.clone(), -a.target_notional_usd);
        }

        if self.last_rebal_unix == 0 && desired.keys().any(|coin| grid_advice.waiting_for(coin)) {
            self.note = "AIの初回指値案を待機中".to_string();
            return false;
        }

        let cost_rate = SIM_MN_MAKER_CHASE_COST;

        let existing_coins: Vec<String> = self.positions.keys().cloned().collect();
        for coin in existing_coins {
            let Some(pos) = self.positions.get(&coin).cloned() else {
                continue;
            };
            let px = markets.get(&coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
            let target_signed = desired.get(&coin).copied().unwrap_or(0.0);
            if target_signed == 0.0 || target_signed.signum() != pos.qty.signum() {
                let pnl = pos.qty * (px - pos.entry_px);
                let fee = pos.qty.abs() * px * cost_rate;
                self.cash_usd += pnl - fee;
                self.realized_pnl_usd += pnl;
                self.fees_usd += fee;
                self.positions.remove(&coin);
            }
        }

        for (coin, target_signed) in &desired {
            let Some(mkt) = markets.get(coin) else {
                continue;
            };
            let px = mkt.mark_px;
            if px <= 0.0 {
                continue;
            }
            let cur_ntl = self
                .positions
                .get(coin)
                .map(|p| p.qty * px)
                .unwrap_or(0.0);
            let delta = target_signed - cur_ntl;
            if delta.abs() < 5.0 || (cur_ntl != 0.0 && delta.abs() < target_signed.abs() * 0.10) {
                continue;
            }
            let delta_qty = delta / px;
            // The paper basket uses a fixed chase cost in lieu of an order book. Moving
            // the first quote inwards adds the same fraction of its assumed spread cost.
            let extra_chase_cost = grid_advice.for_coin(coin)
                .filter(|_| cur_ntl == 0.0 || cur_ntl.signum() == delta.signum())
                .map_or(0.0, |advice| (1.0 - advice.maker_chase_width(delta > 0.0)) * (cost_rate - SIM_MAKER_FEE));
            let fee = delta.abs() * (cost_rate + extra_chase_cost);
            self.cash_usd -= fee;
            self.fees_usd += fee;

            match self.positions.get_mut(coin) {
                None => {
                    self.positions.insert(
                        coin.clone(),
                        SimMnPosition {
                            qty: delta_qty,
                            entry_px: px,
                        },
                    );
                }
                Some(pos) => {
                    if pos.qty.signum() == delta_qty.signum() {
                        let new_qty = pos.qty + delta_qty;
                        pos.entry_px =
                            (pos.qty.abs() * pos.entry_px + delta_qty.abs() * px) / new_qty.abs();
                        pos.qty = new_qty;
                    } else {
                        let close_qty = pos.qty.abs().min(delta_qty.abs());
                        let pnl = pos.qty.signum() * close_qty * (px - pos.entry_px);
                        self.cash_usd += pnl;
                        self.realized_pnl_usd += pnl;
                        pos.qty += delta_qty;
                        if pos.qty.abs() < 1e-10 {
                            self.positions.remove(coin);
                        }
                    }
                }
            }
        }

        self.target_longs = plan.longs.iter().map(|a| a.coin.clone()).collect();
        self.target_shorts = plan.shorts.iter().map(|a| a.coin.clone()).collect();
        self.rebalance_count += 1;
        self.last_rebal_unix = now_unix;
        self.basket_base_eq_usd = self.equity_at(markets).max(1.0);
        self.basket_peak_pnl_pct = 0.0;
        self.locked_until_rebal_unix = 0;
        self.note = format!(
            "{}L/{}S 稼働 | {}",
            plan.top_k, plan.top_k, braked.summary_with_brake
        );
        true
    }

    pub(super) fn close_all(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        let cost_rate = SIM_MN_MAKER_CHASE_COST;
        let coins: Vec<String> = self.positions.keys().cloned().collect();
        for coin in coins {
            if let Some(pos) = self.positions.remove(&coin) {
                let px = markets.get(&coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
                let pnl = pos.qty * (px - pos.entry_px);
                let fee = pos.qty.abs() * px * cost_rate;
                self.cash_usd += pnl - fee;
                self.realized_pnl_usd += pnl;
                self.fees_usd += fee;
            }
        }
    }
}
