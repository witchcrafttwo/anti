use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    path::Path,
};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{
        CASH_CARRY_ELIGIBLE_COINS, MAX_HL_CASH_CARRY_LEVERAGE, MAX_HL_MACRO_TREND_LEVERAGE,
        MAX_HL_MN_LEVERAGE, MONITORED_HL_COINS,
    },
    live::{check_trend_exit, check_trend_exit_with_pcts, evaluate_trend_breakout},
    strategies::{
        auto_predict_effective_leverage, check_bb_reversion_exit, check_cash_carry_exit_with_params,
        check_dip_buyer_exit, check_funding_short_exit_with_params, check_macro_trend_exit,
        check_mn_basket_exit, check_pair_exit, check_wick_exit, compute_cash_carry_leg_notional,
        compute_mm_quote, compute_mn_plan_with_vol_brake, compute_reversal_plan_with_vol_brake,
        evaluate_auto_predict, evaluate_bb_reversion, evaluate_cash_carry_entry,
        evaluate_crash_shield, evaluate_dip_buyer, evaluate_grid_ema168_bias, evaluate_macro_tsmom,
        evaluate_pair_spread, evaluate_wick_catcher, funding_short_entry_allowed, mm_preset_spec,
        needs_requote, resolve_pair_alt_coin, CrashShieldConfig, GridDirectionBias,
        HlStrategyParams, MnVolBrakeOpts, CASH_CARRY_COOLDOWN_SECS, CASH_CARRY_MIN_SPOT_DAY_VLM_USD,
        FUNDING_SL_COOLDOWN_SECS, MACRO_TREND_COOLDOWN_SECS, MN_BASKET_TRAIL_ACTIVATE_PCT,
        MN_BASKET_TRAIL_PULLBACK_PCT,
    },
};

const SIM_MAKER_FEE: f64 = 0.00015; // 0.015% Hyperliquid base maker
const SIM_TAKER_FEE: f64 = 0.00045; // 0.045% Hyperliquid base taker
const SIM_SPOT_TAKER_FEE: f64 = 0.00070; // 0.070% Hyperliquid base spot taker
const SIM_TAKER_SLIPPAGE: f64 = 0.0005; // 5 bps market impact / slippage for simulated Taker orders
const SIM_MN_MAKER_CHASE_COST: f64 = 0.00020; // 0.015% maker + 0.005% chase adverse selection
const SIM_STOP_LOSS_DD_PCT: f64 = 12.0;
pub const MAX_SIM_LANES: usize = 128;

fn default_true_sim() -> bool {
    true
}
fn default_grid_half_pct() -> f64 {
    4.0
}
fn default_grid_rungs() -> usize {
    8
}
fn default_next_seq() -> u64 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlSimConfig {
    pub capital_usd: f64,
    pub symbol: String,
    pub mm_leverage: u32,
    pub mn_leverage: u32,
}

impl Default for HlSimConfig {
    fn default() -> Self {
        Self {
            capital_usd: 50.0,
            symbol: "SOL".to_string(),
            mm_leverage: 5,
            mn_leverage: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimStrategyKind {
    GridTight,
    GridStd,
    GridWide,
    DirectionalGrid,
    MmStd,
    MmDefensive,
    MarketNeutral,
    ShortTermReversal,
    MacroTrend,
    WickCatcher,
    DipBuyer,
    BbReversion,
    PairTrade,
    AutoPredict,
    Trend,
    Funding,
    CashCarry,
}

impl SimStrategyKind {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "grid_tight" | "tight" => Self::GridTight,
            "grid_std" | "grid" | "std" => Self::GridStd,
            "grid_wide" | "wide" => Self::GridWide,
            "directional_grid" | "directional-grid" | "biased_grid" | "dir_grid" => {
                Self::DirectionalGrid
            }
            "mm_std" | "mm" => Self::MmStd,
            "mm_defensive" | "mm_def" | "defensive" => Self::MmDefensive,
            "market_neutral" | "mn" | "mn_24h" => Self::MarketNeutral,
            "short_term_reversal" | "short-term-reversal" | "reversal" | "mn_rev"
            | "rev_24h" | "rev_48h" => Self::ShortTermReversal,
            "macro_trend" | "macro-trend" | "tsmom" | "long_trend" => Self::MacroTrend,
            "wick_catcher" | "wick-catcher" | "wick" | "cascade" => Self::WickCatcher,
            "dip_buyer" | "dip-buyer" | "dip" | "rsi_ema" => Self::DipBuyer,
            "bb_reversion" | "bb-reversion" | "bb" | "bollinger" => Self::BbReversion,
            "pair_trade" | "pair-trade" | "pair" | "stat_arb" => Self::PairTrade,
            "auto_predict" | "auto-predict" | "predict" | "ai_predict" | "autopilot" => {
                Self::AutoPredict
            }
            "trend" | "breakout" => Self::Trend,
            "funding" | "fr" => Self::Funding,
            "cash_carry" | "cash-carry" | "carry" | "dn_fr" | "spot_perp" => Self::CashCarry,
            _ => Self::GridStd,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::GridTight => "grid_tight",
            Self::GridStd => "grid_std",
            Self::GridWide => "grid_wide",
            Self::DirectionalGrid => "directional_grid",
            Self::MmStd => "mm_std",
            Self::MmDefensive => "mm_defensive",
            Self::MarketNeutral => "market_neutral",
            Self::ShortTermReversal => "short_term_reversal",
            Self::MacroTrend => "macro_trend",
            Self::WickCatcher => "wick_catcher",
            Self::DipBuyer => "dip_buyer",
            Self::BbReversion => "bb_reversion",
            Self::PairTrade => "pair_trade",
            Self::AutoPredict => "auto_predict",
            Self::Trend => "trend",
            Self::Funding => "funding",
            Self::CashCarry => "cash_carry",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GridTight => "固定グリッド ±4%",
            Self::GridStd => "標準グリッド ±7%",
            Self::GridWide => "広幅グリッド ±12%",
            Self::DirectionalGrid => "🧭 方向限定グリッド (EMA168)",
            Self::MmStd => "動的 MM 標準",
            Self::MmDefensive => "動的 MM 防御",
            Self::MarketNeutral => "マーケットニュートラル 12銘柄",
            Self::ShortTermReversal => "🔄 短期平均回帰 (12銘柄 24h)",
            Self::MacroTrend => "長期マクロ順張り (7日+14日)",
            Self::WickCatcher => "暴落ヒゲ刈りスナイパー",
            Self::DipBuyer => "上昇押し目買い (RSI+EMA60)",
            Self::BbReversion => "ボリンジャー逆張り (BB 2.2σ)",
            Self::PairTrade => "ペアトレード (対BTC両建て)",
            Self::AutoPredict => "🤖 相場予測・自動切替 7銘柄",
            Self::Trend => "トレンド順張り (20h)",
            Self::Funding => "FR 金利ショート",
            Self::CashCarry => "🛡️ 現物+Perp FR刈り (Cash&Carry)",
        }
    }

    pub fn max_leverage(self) -> u32 {
        match self {
            Self::MarketNeutral | Self::ShortTermReversal => MAX_HL_MN_LEVERAGE,
            Self::MacroTrend
            | Self::WickCatcher
            | Self::DipBuyer
            | Self::BbReversion
            | Self::PairTrade
            | Self::AutoPredict => MAX_HL_MACRO_TREND_LEVERAGE,
            Self::Funding => 2,
            Self::CashCarry => MAX_HL_CASH_CARRY_LEVERAGE,
            _ => 20,
        }
    }

    pub fn supports_shields(self) -> bool {
        matches!(
            self,
            Self::GridTight
                | Self::GridStd
                | Self::GridWide
                | Self::DirectionalGrid
                | Self::MmStd
                | Self::MmDefensive
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimLaneSpec {
    pub id: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    pub strategy: String,
    pub symbol: String,
    pub capital_usd: f64,
    pub leverage: u32,
    #[serde(default = "default_true_sim")]
    pub shields_enabled: bool,
    pub started_at_unix: u64,
}

impl SimLaneSpec {
    pub fn display_name(&self) -> String {
        if let Some(lbl) = self.custom_name.as_deref() {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let kind = SimStrategyKind::from_str_loose(&self.strategy);
        let guard_suffix = if kind.supports_shields() && !self.shields_enabled {
            "・ガードOFF"
        } else {
            ""
        };
        if kind == SimStrategyKind::MarketNeutral || kind == SimStrategyKind::AutoPredict {
            format!("{} ({}x / ${:.0})", kind.label(), self.leverage, self.capital_usd)
        } else if kind == SimStrategyKind::PairTrade {
            format!(
                "{} ({}/BTC {}x / ${:.0})",
                kind.label(),
                resolve_pair_alt_coin(&self.symbol),
                self.leverage,
                self.capital_usd
            )
        } else {
            format!(
                "{} ({} {}x / ${:.0}{})",
                kind.label(),
                self.symbol,
                self.leverage,
                self.capital_usd,
                guard_suffix
            )
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimGridOrder {
    is_buy: bool,
    px: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimSingleAssetAccount {
    cash_usd: f64,
    qty: f64, // signed
    avg_entry: f64,
    realized_pnl_usd: f64,
    fees_usd: f64,
    fills_count: u64,
    peak_equity_usd: f64,
    max_drawdown_pct: f64,
    stop_loss_count: u32,
    dd_streak: u32,
}

impl SimSingleAssetAccount {
    fn new(capital_usd: f64) -> Self {
        Self {
            cash_usd: capital_usd,
            qty: 0.0,
            avg_entry: 0.0,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            fills_count: 0,
            peak_equity_usd: capital_usd,
            max_drawdown_pct: 0.0,
            stop_loss_count: 0,
            dd_streak: 0,
        }
    }

    fn unrealized_pnl(&self, px: f64) -> f64 {
        if self.qty.abs() < 1e-12 || px <= 0.0 {
            0.0
        } else {
            self.qty * (px - self.avg_entry)
        }
    }

    fn equity_at(&self, px: f64) -> f64 {
        self.cash_usd + self.unrealized_pnl(px)
    }

    fn fill(&mut self, is_buy: bool, qty_abs: f64, px: f64, is_taker: bool) {
        if !qty_abs.is_finite() || qty_abs <= 0.0 || !px.is_finite() || px <= 0.0 {
            return;
        }
        let exec_px = if is_taker {
            if is_buy {
                px * (1.0 + SIM_TAKER_SLIPPAGE)
            } else {
                px * (1.0 - SIM_TAKER_SLIPPAGE)
            }
        } else {
            px
        };
        let signed = if is_buy { qty_abs } else { -qty_abs };
        let fee = qty_abs * exec_px * if is_taker { SIM_TAKER_FEE } else { SIM_MAKER_FEE };
        self.cash_usd -= fee;
        self.fees_usd += fee;
        self.fills_count += 1;

        if self.qty.abs() < 1e-12 || self.qty.signum() == signed.signum() {
            let new_qty = self.qty + signed;
            if new_qty.abs() > 1e-12 {
                self.avg_entry =
                    (self.qty.abs() * self.avg_entry + qty_abs * exec_px) / new_qty.abs();
            }
            self.qty = new_qty;
        } else {
            let close_qty = self.qty.abs().min(qty_abs);
            let pnl = self.qty.signum() * close_qty * (exec_px - self.avg_entry);
            self.cash_usd += pnl;
            self.realized_pnl_usd += pnl;
            let rem = self.qty + signed;
            if rem.abs() < 1e-10 {
                self.qty = 0.0;
                self.avg_entry = 0.0;
            } else if rem.signum() != self.qty.signum() {
                self.qty = rem;
                self.avg_entry = exec_px;
            } else {
                self.qty = rem;
            }
        }
    }

    fn mark_and_check_sl(&mut self, px: f64) -> bool {
        if !px.is_finite() || px <= 0.0 {
            return false;
        }
        let eq = self.equity_at(px);
        if eq <= 0.0 && self.qty.abs() > 1e-12 {
            let is_buy = self.qty < 0.0;
            self.fill(is_buy, self.qty.abs(), px, true);
            self.cash_usd = self.cash_usd.max(0.0);
            self.stop_loss_count += 1;
            self.dd_streak = 0;
            self.max_drawdown_pct = 100.0;
            self.peak_equity_usd = 0.0;
            return true;
        }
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
        if dd >= SIM_STOP_LOSS_DD_PCT && self.qty.abs() > 1e-12 {
            self.dd_streak += 1;
            if self.dd_streak >= 2 {
                let is_buy = self.qty < 0.0;
                self.fill(is_buy, self.qty.abs(), px, true);
                self.stop_loss_count += 1;
                self.dd_streak = 0;
                self.peak_equity_usd = self.equity_at(px).max(0.0);
                return true;
            }
        } else {
            self.dd_streak = 0;
        }
        false
    }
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
struct SimGridLane {
    acc: SimSingleAssetAccount,
    #[serde(default = "default_grid_half_pct")]
    half_pct: f64,
    #[serde(default = "default_grid_rungs")]
    rungs: usize,
    lower_usd: Option<f64>,
    upper_usd: Option<f64>,
    step_usd: f64,
    order_usd: f64,
    #[serde(default, with = "usize_key_map")]
    orders: BTreeMap<usize, SimGridOrder>,
    #[serde(default)]
    directional_ema168: bool,
    #[serde(default)]
    active_bias: Option<GridDirectionBias>,
    note: String,
}

impl SimGridLane {
    fn new(capital_usd: f64, half_pct: f64, rungs: usize) -> Self {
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

    fn new_directional(capital_usd: f64, half_pct: f64, rungs: usize) -> Self {
        let mut s = Self::new(capital_usd, half_pct, rungs);
        s.directional_ema168 = true;
        s.note = "EMA168 1h足読込待ち".to_string();
        s
    }

    fn init_grid(&mut self, mid_px: f64, capital_usd: f64, leverage: u32, bias: GridDirectionBias) {
        let rungs = self.rungs.max(4);
        let max_ntl = (capital_usd * 0.90) * (leverage as f64);
        let order_usd = (max_ntl / (rungs as f64)).max(10.50);
        if max_ntl < 21.0 {
            self.note = format!("元本×レバ ${max_ntl:.0} < 最小 $21 (増額すると稼働)");
            return;
        }
        let lo = mid_px * (1.0 - self.half_pct / 100.0);
        let hi = mid_px * (1.0 + self.half_pct / 100.0);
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
    fn on_price(
        &mut self,
        mid_px: f64,
        capital_usd: f64,
        leverage: u32,
        crash_pause: bool,
        squeeze_pause: bool,
        candles_1h: Option<&[HlCandle]>,
        params: &HlStrategyParams,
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
                self.init_grid(mid_px, eq_base, leverage, bias);
                self.note = format!("{bias_desc}反転再配置 ±{:.0}%", self.half_pct);
                return true;
            }
        }
        if self.lower_usd.is_none() {
            self.init_grid(mid_px, capital_usd, leverage, bias);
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
                self.init_grid(mid_px, eq_base, leverage, bias);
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
struct SimMmLane {
    preset_id: String,
    acc: SimSingleAssetAccount,
    bid_px: Option<f64>,
    ask_px: Option<f64>,
    last_inv_ratio: f64,
    last_half_spread_pct: f64,
    note: String,
}

impl SimMmLane {
    fn new(preset_id: &str, capital_usd: f64) -> Self {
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
    fn on_price(
        &mut self,
        mid_px: f64,
        leverage: u32,
        vol_1m: f64,
        mom_10m: f64,
        crash_pause: bool,
        squeeze_pause: bool,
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
struct SimTrendLane {
    acc: SimSingleAssetAccount,
    peak_px: f64,
    last_exit_unix: u64,
    last_funding_unix: u64,
    funding_pnl_usd: f64,
    last_high_20h: f64,
    last_low_20h: f64,
    note: String,
}

impl SimTrendLane {
    fn new(capital_usd: f64) -> Self {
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

    fn on_tick(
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
            let (should_exit, reason, trail_px, hard_px) =
                check_trend_exit(is_long, self.acc.avg_entry, self.peak_px, px);
            if should_exit {
                self.acc.fill(!is_long, self.acc.qty.abs(), px, true);
                self.peak_px = 0.0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({reason}) @ ${px:.3} → 1h冷却");
                changed = true;
            } else {
                self.note = format!(
                    "{}保有 | 利確 ${:.2} / 損切 ${:.2}",
                    if is_long { "L" } else { "S" },
                    trail_px,
                    hard_px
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
struct SimFundingLane {
    acc: SimSingleAssetAccount,
    last_funding_unix: u64,
    funding_pnl_usd: f64,
    #[serde(default)]
    last_sl_exit_unix: u64,
    note: String,
}

impl SimFundingLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            last_funding_unix: 0,
            funding_pnl_usd: 0.0,
            last_sl_exit_unix: 0,
            note: "FR年率 ≥ +25% 待機中".to_string(),
        }
    }

    fn on_tick(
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
struct SimMnPosition {
    qty: f64, // signed
    entry_px: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimCashCarryLane {
    cash_usd: f64,
    initial_capital_usd: f64,
    peak_equity_usd: f64,
    max_drawdown_pct: f64,
    spot_qty: f64,
    spot_entry_px: f64,
    perp_qty: f64,
    perp_entry_px: f64,
    realized_pnl_usd: f64,
    fees_usd: f64,
    funding_pnl_usd: f64,
    fills_count: u64,
    stop_loss_count: u32,
    last_funding_unix: u64,
    #[serde(default)]
    low_fr_since_unix: Option<u64>,
    #[serde(default)]
    last_exit_unix: u64,
    note: String,
}

impl SimCashCarryLane {
    fn new(capital_usd: f64) -> Self {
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

    fn unrealized_pnl(&self, px: f64) -> f64 {
        if self.spot_qty <= 1e-12 && self.perp_qty.abs() <= 1e-12 || !px.is_finite() || px <= 0.0 {
            return 0.0;
        }
        let spot_upnl = self.spot_qty * (px - self.spot_entry_px);
        let perp_upnl = self.perp_qty * (px - self.perp_entry_px);
        spot_upnl + perp_upnl
    }

    fn equity_at(&self, px: f64) -> f64 {
        if !px.is_finite() || px <= 0.0 {
            return self.cash_usd + self.spot_qty * self.spot_entry_px;
        }
        let spot_val = self.spot_qty * px;
        let perp_upnl = self.perp_qty * (px - self.perp_entry_px);
        self.cash_usd + spot_val + perp_upnl
    }

    fn on_tick(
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
struct SimMnLane {
    cash_usd: f64,
    positions: BTreeMap<String, SimMnPosition>,
    realized_pnl_usd: f64,
    fees_usd: f64,
    funding_pnl_usd: f64,
    rebalance_count: u64,
    peak_equity_usd: f64,
    max_drawdown_pct: f64,
    stop_loss_count: u32,
    dd_streak: u32,
    last_rebal_unix: u64,
    last_funding_unix: u64,
    #[serde(default)]
    basket_base_eq_usd: f64,
    #[serde(default)]
    basket_peak_pnl_pct: f64,
    #[serde(default)]
    locked_until_rebal_unix: u64,
    #[serde(default)]
    is_reversal: bool,
    target_longs: Vec<String>,
    target_shorts: Vec<String>,
    note: String,
}

impl SimMnLane {
    fn new(capital_usd: f64) -> Self {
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

    fn new_reversal(capital_usd: f64) -> Self {
        let mut s = Self::new(capital_usd);
        s.is_reversal = true;
        s.note = "短期回帰 12銘柄 1h足スキャン待機中".to_string();
        s
    }

    fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.positions
            .iter()
            .map(|(coin, pos)| {
                let px = markets.get(coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
                pos.qty * (px - pos.entry_px)
            })
            .sum()
    }

    fn equity_at(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.cash_usd + self.unrealized_pnl(markets)
    }

    fn apply_hourly_funding(&mut self, now_unix: u64, markets: &HashMap<String, HlAssetMarket>) {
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

    fn on_tick(
        &mut self,
        now_unix: u64,
        mn_leverage: u32,
        markets: &HashMap<String, HlAssetMarket>,
        candles_by_coin: &HashMap<String, Vec<HlCandle>>,
        params: &HlStrategyParams,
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
            let fee = delta.abs() * cost_rate;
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

    fn close_all(&mut self, markets: &HashMap<String, HlAssetMarket>) {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimMacroTrendLane {
    acc: SimSingleAssetAccount,
    last_funding_unix: u64,
    funding_pnl_usd: f64,
    last_ret_7d_pct: f64,
    last_ret_14d_pct: f64,
    #[serde(default)]
    peak_px: f64,
    #[serde(default)]
    last_exit_unix: u64,
    note: String,
}

impl SimMacroTrendLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            last_funding_unix: 0,
            funding_pnl_usd: 0.0,
            last_ret_7d_pct: 0.0,
            last_ret_14d_pct: 0.0,
            peak_px: 0.0,
            last_exit_unix: 0,
            note: "1h足338本データ待機中".to_string(),
        }
    }

    fn on_tick(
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
        let safe_lev = leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);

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

        let Some(candles) = candles_1h else {
            self.note = "1h足データ取得待ち...".to_string();
            return false;
        };
        let Some(sig) = evaluate_macro_tsmom(candles, px) else {
            self.note = "1h足338本(14日分)データ待機中".to_string();
            return false;
        };
        self.last_ret_7d_pct = sig.ret_7d_pct;
        self.last_ret_14d_pct = sig.ret_14d_pct;

        let mut changed = false;
        if self.acc.qty.abs() < 1e-12 {
            self.peak_px = 0.0;
            let cd_left = if self.last_exit_unix > 0 {
                MACRO_TREND_COOLDOWN_SECS.saturating_sub(now_unix.saturating_sub(self.last_exit_unix))
            } else {
                0
            };
            if cd_left > 0 {
                let hrs = cd_left / 3600;
                let mins = (cd_left % 3600) / 60;
                self.note = format!(
                    "ブレーキ冷却中 {}h{:02}m | 7d {:+.1}% / 14d {:+.1}%",
                    hrs, mins, sig.ret_7d_pct, sig.ret_14d_pct
                );
            } else if let Some(dir) = sig.signal_dir {
                let is_long = dir > 0;
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                if ntl >= 10.5 {
                    self.acc.fill(is_long, ntl / px, px, true);
                    self.peak_px = px;
                    let (_, _, stop_px) = check_macro_trend_exit(is_long, px, px, px);
                    self.note = format!(
                        "{}開始 @ ${:.2} | 7d {:+.1}% / 14d {:+.1}% | 防御SL ${:.1}",
                        if is_long { "ロング" } else { "ショート" },
                        px,
                        sig.ret_7d_pct,
                        sig.ret_14d_pct,
                        stop_px
                    );
                    changed = true;
                }
            } else {
                self.note = format!(
                    "待機中 (7d {:+.1}% / 14d {:+.1}% | 両方±6%超で突入)",
                    sig.ret_7d_pct, sig.ret_14d_pct
                );
            }
        } else {
            let is_long = self.acc.qty > 0.0;
            let cur_dir: i8 = if is_long { 1 } else { -1 };
            let entry_px = if self.acc.avg_entry > 0.0 {
                self.acc.avg_entry
            } else {
                px
            };
            if self.peak_px <= 0.0 {
                self.peak_px = if is_long {
                    entry_px.max(px)
                } else {
                    entry_px.min(px)
                };
            }
            if (is_long && px > self.peak_px) || (!is_long && px < self.peak_px) {
                self.peak_px = px;
            }

            let (should_brake, brake_reason, stop_px) =
                check_macro_trend_exit(is_long, entry_px, self.peak_px, px);
            if should_brake {
                self.acc.fill(!is_long, self.acc.qty.abs(), px, true);
                self.peak_px = 0.0;
                self.last_exit_unix = now_unix;
                self.note = format!("{brake_reason} @ ${:.2} (24h冷却)", px);
                changed = true;
            } else if let Some(target_dir) = sig.signal_dir {
                if target_dir != cur_dir {
                    self.acc.fill(cur_dir < 0, self.acc.qty.abs(), px, true);
                    let new_is_long = target_dir > 0;
                    let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                    if ntl >= 10.5 {
                        self.acc.fill(new_is_long, ntl / px, px, true);
                        self.peak_px = px;
                    } else {
                        self.peak_px = 0.0;
                    }
                    self.note = format!(
                        "反転→{} @ ${:.2} | 7d {:+.1}% / 14d {:+.1}%",
                        if new_is_long { "ロング" } else { "ショート" },
                        px,
                        sig.ret_7d_pct,
                        sig.ret_14d_pct
                    );
                    changed = true;
                } else {
                    self.note = format!(
                        "{}追従中 | 7d {:+.1}% / 14d {:+.1}% | 防御SL ${:.1} (FR {:+.2}$)",
                        if cur_dir > 0 { "L" } else { "S" },
                        sig.ret_7d_pct,
                        sig.ret_14d_pct,
                        stop_px,
                        self.funding_pnl_usd
                    );
                }
            } else {
                self.note = format!(
                    "{}維持中 | 7d {:+.1}% / 14d {:+.1}% | 防御SL ${:.1}",
                    if cur_dir > 0 { "L" } else { "S" },
                    sig.ret_7d_pct,
                    sig.ret_14d_pct,
                    stop_px
                );
            }
        }

        if self.acc.mark_and_check_sl(px) {
            changed = true;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimWickCatcherLane {
    acc: SimSingleAssetAccount,
    entry_unix: u64,
    last_exit_unix: u64,
    last_drop_pct: f64,
    note: String,
}

impl SimWickCatcherLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            entry_unix: 0,
            last_exit_unix: 0,
            last_drop_pct: 0.0,
            note: "急落 -4% 待ち伏せ中 (現金100%)".to_string(),
        }
    }

    fn on_tick(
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
        let safe_lev = leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);
        let mut changed = false;

        if self.acc.qty.abs() < 1e-12 {
            let Some(candles) = candles_1h else {
                self.note = "1h足取得待ち...".to_string();
                return false;
            };
            let Some(sig) = evaluate_wick_catcher(candles, px) else {
                return false;
            };
            self.last_drop_pct = sig.drop_pct;
            let cd = 7200u64.saturating_sub(now_unix.saturating_sub(self.last_exit_unix));
            if cd > 0 {
                self.note = format!("冷却中 (残り{}分) | 1h比 {:+.2}%", cd.div_ceil(60), sig.drop_pct);
                return false;
            }
            if sig.trigger_buy {
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                if ntl >= 10.5 {
                    self.acc.fill(true, ntl / px, px, true);
                    self.entry_unix = now_unix;
                    self.note = format!("急落ヒゲ突入 ({:+.2}%) @ ${px:.3}", sig.drop_pct);
                    changed = true;
                }
            } else {
                self.note = format!("現金待機 | 1h比 {:+.2}% (≤-4.0%で突入)", sig.drop_pct);
            }
        } else {
            if self.entry_unix == 0 {
                self.entry_unix = now_unix;
            }
            let held = now_unix.saturating_sub(self.entry_unix);
            let (should_exit, reason, tp_px, sl_px) = check_wick_exit(self.acc.avg_entry, px, held);
            if should_exit {
                self.acc.fill(false, self.acc.qty.abs(), px, true);
                self.entry_unix = 0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({reason}) @ ${px:.3} → 2h冷却");
                changed = true;
            } else {
                self.note = format!("L保有 {}分 | 利確 ${tp_px:.2} / 損切 ${sl_px:.2}", held / 60);
            }
        }

        if self.acc.mark_and_check_sl(px) {
            self.entry_unix = 0;
            self.last_exit_unix = now_unix;
            changed = true;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimDipBuyerLane {
    acc: SimSingleAssetAccount,
    peak_px: f64,
    last_exit_unix: u64,
    last_funding_unix: u64,
    funding_pnl_usd: f64,
    last_ema_60: f64,
    last_rsi_14: f64,
    note: String,
}

impl SimDipBuyerLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            peak_px: 0.0,
            last_exit_unix: 0,
            last_funding_unix: 0,
            funding_pnl_usd: 0.0,
            last_ema_60: 0.0,
            last_rsi_14: 50.0,
            note: "1h足65本データ待機中".to_string(),
        }
    }

    fn on_tick(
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
        let safe_lev = leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);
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

        let Some(candles) = candles_1h else {
            self.note = "1h足取得待ち...".to_string();
            return false;
        };
        let Some(sig) = evaluate_dip_buyer(candles, px) else {
            self.note = "1h足65本データ待機中".to_string();
            return false;
        };
        self.last_ema_60 = sig.ema_60;
        self.last_rsi_14 = sig.rsi_14;

        let mut changed = false;
        if self.acc.qty.abs() < 1e-12 {
            self.peak_px = 0.0;
            let cd = 7200u64.saturating_sub(now_unix.saturating_sub(self.last_exit_unix));
            if cd > 0 {
                self.note = format!("冷却中 ({}分) | RSI {:.1}", cd.div_ceil(60), sig.rsi_14);
                return false;
            }
            if sig.trigger_buy {
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                if ntl >= 10.5 {
                    self.acc.fill(true, ntl / px, px, true);
                    self.peak_px = px;
                    self.note = format!("上昇押し目突入 @ ${px:.2} (RSI {:.1})", sig.rsi_14);
                    changed = true;
                }
            } else if !sig.uptrend {
                self.note = format!("防衛待機 (EMA60 ${:.2} 以下 / RSI {:.1})", sig.ema_60, sig.rsi_14);
            } else {
                self.note = format!("上昇押し目待ち (RSI {:.1} / ≤35反発狙い)", sig.rsi_14);
            }
        } else {
            if self.peak_px <= 0.0 || px > self.peak_px {
                self.peak_px = px;
            }
            let (should_exit, reason, trail_px, hard_px) =
                check_dip_buyer_exit(self.acc.avg_entry, self.peak_px, px, sig.rsi_14);
            if should_exit {
                self.acc.fill(false, self.acc.qty.abs(), px, true);
                self.peak_px = 0.0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({reason}) @ ${px:.2} → 2h冷却");
                changed = true;
            } else {
                self.note = format!("L保有 | RSI {:.1} / トレール ${trail_px:.2} / 損切 ${hard_px:.2}", sig.rsi_14);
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
struct SimBbReversionLane {
    acc: SimSingleAssetAccount,
    entry_unix: u64,
    last_exit_unix: u64,
    last_sma_20: f64,
    last_lower_bb: f64,
    last_upper_bb: f64,
    note: String,
}

impl SimBbReversionLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            entry_unix: 0,
            last_exit_unix: 0,
            last_sma_20: 0.0,
            last_lower_bb: 0.0,
            last_upper_bb: 0.0,
            note: "BB 2.2σ 計算待機中".to_string(),
        }
    }

    fn on_tick(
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
        let safe_lev = leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);
        let Some(candles) = candles_1h else {
            self.note = "1h足取得待ち...".to_string();
            return false;
        };
        let Some(sig) = evaluate_bb_reversion(candles, px) else {
            self.note = "1h足26本データ待機中".to_string();
            return false;
        };
        self.last_sma_20 = sig.sma_20;
        self.last_lower_bb = sig.lower_bb;
        self.last_upper_bb = sig.upper_bb;

        let mut changed = false;
        if self.acc.qty.abs() < 1e-12 {
            let cd = 3600u64.saturating_sub(now_unix.saturating_sub(self.last_exit_unix));
            if cd > 0 {
                self.note = format!("冷却中 ({}分) | RSI {:.1}", cd.div_ceil(60), sig.rsi_14);
                return false;
            }
            if let Some(dir) = sig.entry_dir {
                let is_long = dir > 0;
                let ntl = self.acc.equity_at(px).max(0.0) * 0.90 * (safe_lev as f64);
                if ntl >= 10.5 {
                    self.acc.fill(is_long, ntl / px, px, true);
                    self.entry_unix = now_unix;
                    self.note = format!(
                        "BB逆張り{} @ ${px:.2} (目標SMA ${:.2})",
                        if is_long { "L" } else { "S" },
                        sig.sma_20
                    );
                    changed = true;
                }
            } else {
                self.note = format!("監視中 | RSI {:.1} / 4h {:+.1}%", sig.rsi_14, sig.ret_4h_pct);
            }
        } else {
            let is_long = self.acc.qty > 0.0;
            if self.entry_unix == 0 {
                self.entry_unix = now_unix;
            }
            let held = now_unix.saturating_sub(self.entry_unix);
            let (should_exit, reason) =
                check_bb_reversion_exit(is_long, self.acc.avg_entry, px, sig.sma_20, held);
            if should_exit {
                self.acc.fill(!is_long, self.acc.qty.abs(), px, true);
                self.entry_unix = 0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({reason}) @ ${px:.2} → 1h冷却");
                changed = true;
            } else {
                self.note = format!(
                    "{}保有 | 回帰目標 SMA ${:.2}",
                    if is_long { "L" } else { "S" },
                    sig.sma_20
                );
            }
        }

        if self.acc.mark_and_check_sl(px) {
            self.entry_unix = 0;
            self.last_exit_unix = now_unix;
            changed = true;
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimPairTradeLane {
    cash_usd: f64,
    positions: BTreeMap<String, SimMnPosition>,
    realized_pnl_usd: f64,
    fees_usd: f64,
    funding_pnl_usd: f64,
    fills_count: u64,
    peak_equity_usd: f64,
    max_drawdown_pct: f64,
    stop_loss_count: u32,
    dd_streak: u32,
    entry_unix: u64,
    last_exit_unix: u64,
    last_funding_unix: u64,
    last_z_score: f64,
    note: String,
}

impl SimPairTradeLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            cash_usd: capital_usd,
            positions: BTreeMap::new(),
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            funding_pnl_usd: 0.0,
            fills_count: 0,
            peak_equity_usd: capital_usd,
            max_drawdown_pct: 0.0,
            stop_loss_count: 0,
            dd_streak: 0,
            entry_unix: 0,
            last_exit_unix: 0,
            last_funding_unix: 0,
            last_z_score: 0.0,
            note: "72h ペア相関データ待機中".to_string(),
        }
    }

    fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.positions
            .iter()
            .map(|(coin, pos)| {
                let px = markets.get(coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
                pos.qty * (px - pos.entry_px)
            })
            .sum()
    }

    fn equity_at(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.cash_usd + self.unrealized_pnl(markets)
    }

    fn close_all(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        let coins: Vec<String> = self.positions.keys().cloned().collect();
        for coin in coins {
            if let Some(pos) = self.positions.remove(&coin) {
                let px = markets.get(&coin).map(|m| m.mark_px).unwrap_or(pos.entry_px);
                let pnl = pos.qty * (px - pos.entry_px);
                let fee = pos.qty.abs() * px * SIM_TAKER_FEE;
                self.cash_usd += pnl - fee;
                self.realized_pnl_usd += pnl;
                self.fees_usd += fee;
                self.fills_count += 1;
            }
        }
    }

    fn on_tick(
        &mut self,
        now_unix: u64,
        selected_sym: &str,
        leverage: u32,
        markets: &HashMap<String, HlAssetMarket>,
        candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    ) -> bool {
        let alt_coin = resolve_pair_alt_coin(selected_sym).to_string();
        let (Some(alt_mkt), Some(btc_mkt)) = (markets.get(&alt_coin), markets.get("BTC")) else {
            return false;
        };
        let safe_lev = leverage.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);

        if !self.positions.is_empty() {
            if self.last_funding_unix == 0 {
                self.last_funding_unix = now_unix;
            } else {
                let elapsed = now_unix.saturating_sub(self.last_funding_unix);
                if elapsed >= 3600 {
                    let hours = (elapsed / 3600) as f64;
                    self.last_funding_unix += (elapsed / 3600) * 3600;
                    let mut fr = 0.0;
                    for (coin, pos) in &self.positions {
                        if let Some(m) = markets.get(coin) {
                            fr += -(pos.qty * m.mark_px) * m.funding_1h * hours;
                        }
                    }
                    self.cash_usd += fr;
                    self.funding_pnl_usd += fr;
                }
            }
        } else {
            self.last_funding_unix = now_unix;
        }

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
                self.entry_unix = 0;
                self.last_exit_unix = now_unix;
                self.note = "仮想損切 (-12%) 発動→2h冷却".to_string();
                return true;
            }
        } else {
            self.dd_streak = 0;
        }

        let (Some(alt_c), Some(btc_c)) =
            (candles_by_coin.get(&alt_coin), candles_by_coin.get("BTC"))
        else {
            self.note = format!("{alt_coin}/BTC 1h足74本取得待ち...");
            return false;
        };
        let Some(sig) = evaluate_pair_spread(alt_c, btc_c, alt_mkt.mark_px, btc_mkt.mark_px) else {
            self.note = format!("{alt_coin}/BTC 72h履歴待機中");
            return false;
        };
        self.last_z_score = sig.z_score;

        let mut changed = false;
        if self.positions.is_empty() {
            let cd = 7200u64.saturating_sub(now_unix.saturating_sub(self.last_exit_unix));
            if cd > 0 {
                self.note = format!("冷却中 ({}分) | z={:+.2}", cd.div_ceil(60), sig.z_score);
                return false;
            }
            if let Some(dir) = sig.entry_dir {
                let is_long_alt = dir > 0;
                let leg_ntl = eq.max(0.0) * 0.90 * (safe_lev as f64) * 0.5;
                if leg_ntl >= 10.5 {
                    let alt_qty = if is_long_alt {
                        leg_ntl / alt_mkt.mark_px
                    } else {
                        -leg_ntl / alt_mkt.mark_px
                    };
                    let btc_qty = if is_long_alt {
                        -leg_ntl / btc_mkt.mark_px
                    } else {
                        leg_ntl / btc_mkt.mark_px
                    };
                    let fee = leg_ntl * 2.0 * SIM_TAKER_FEE;
                    self.cash_usd -= fee;
                    self.fees_usd += fee;
                    self.positions.insert(
                        alt_coin.clone(),
                        SimMnPosition {
                            qty: alt_qty,
                            entry_px: alt_mkt.mark_px,
                        },
                    );
                    self.positions.insert(
                        "BTC".to_string(),
                        SimMnPosition {
                            qty: btc_qty,
                            entry_px: btc_mkt.mark_px,
                        },
                    );
                    self.fills_count += 2;
                    self.entry_unix = now_unix;
                    self.note = format!(
                        "{alt_coin}{}/BTC{} 突入 (z={:+.2})",
                        if is_long_alt { "L" } else { "S" },
                        if is_long_alt { "S" } else { "L" },
                        sig.z_score
                    );
                    changed = true;
                }
            } else {
                self.note = format!("監視中 | {alt_coin}/BTC z={:+.2} (|z|≥2.0で突入)", sig.z_score);
            }
        } else {
            let is_long_alt = self
                .positions
                .get(&alt_coin)
                .map(|p| p.qty > 0.0)
                .unwrap_or(true);
            if self.entry_unix == 0 {
                self.entry_unix = now_unix;
            }
            let held = now_unix.saturating_sub(self.entry_unix);
            let (should_exit, reason) = check_pair_exit(is_long_alt, sig.z_score, held);
            if should_exit {
                self.close_all(markets);
                self.entry_unix = 0;
                self.last_exit_unix = now_unix;
                self.note = format!("決済 ({reason}) → 2h冷却");
                changed = true;
            } else {
                self.note = format!(
                    "{alt_coin}{}/BTC{} 保有 | z={:+.2} (|z|≤0.35利確)",
                    if is_long_alt { "L" } else { "S" },
                    if is_long_alt { "S" } else { "L" },
                    sig.z_score
                );
            }
        }
        changed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimAutoPredictLane {
    cash_usd: f64,
    active_sub_mode: String, // "cash" | "trend" | "grid"
    active_coin: Option<String>,
    qty: f64,
    avg_entry: f64,
    peak_px: f64,
    sl_pct: f64,
    trail_pct: f64,
    grid_center: f64,
    grid_levels: Vec<SimGridOrder>,
    #[serde(default)]
    grid_rungs: usize,
    grid_start_equity: f64,
    last_switch_unix: u64,
    realized_pnl_usd: f64,
    fees_usd: f64,
    fills_count: u64,
    peak_equity_usd: f64,
    max_drawdown_pct: f64,
    stop_loss_count: u32,
    switches_count: u64,
    quote_summary: String,
    status_note: String,
}

impl SimAutoPredictLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            cash_usd: capital_usd,
            active_sub_mode: "cash".to_string(),
            active_coin: None,
            qty: 0.0,
            avg_entry: 0.0,
            peak_px: 0.0,
            sl_pct: 2.5,
            trail_pct: 3.2,
            grid_center: 0.0,
            grid_levels: Vec::new(),
            grid_rungs: 0,
            grid_start_equity: capital_usd,
            last_switch_unix: 0,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            fills_count: 0,
            peak_equity_usd: capital_usd,
            max_drawdown_pct: 0.0,
            stop_loss_count: 0,
            switches_count: 0,
            quote_summary: "7銘柄 1h足読込待ち".to_string(),
            status_note: "現金待機 | 初回予測待機中".to_string(),
        }
    }

    fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        let Some(coin) = self.active_coin.as_deref() else {
            return 0.0;
        };
        if self.qty.abs() < 1e-12 {
            return 0.0;
        }
        let px = markets.get(coin).map(|m| m.mark_px).unwrap_or(0.0);
        if px <= 0.0 {
            0.0
        } else {
            self.qty * (px - self.avg_entry)
        }
    }

    fn equity(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.cash_usd + self.unrealized_pnl(markets)
    }

    fn apply_fill(&mut self, is_buy: bool, qty_abs: f64, px: f64, is_taker: bool) {
        if !qty_abs.is_finite() || qty_abs <= 0.0 || !px.is_finite() || px <= 0.0 {
            return;
        }
        let exec_px = if is_taker {
            if is_buy {
                px * (1.0 + SIM_TAKER_SLIPPAGE)
            } else {
                px * (1.0 - SIM_TAKER_SLIPPAGE)
            }
        } else {
            px
        };
        let signed = if is_buy { qty_abs } else { -qty_abs };
        let fee = qty_abs * exec_px * if is_taker { SIM_TAKER_FEE } else { SIM_MAKER_FEE };
        self.cash_usd -= fee;
        self.fees_usd += fee;
        self.fills_count += 1;

        if self.qty.abs() < 1e-12 || self.qty.signum() == signed.signum() {
            let new_qty = self.qty + signed;
            if new_qty.abs() > 1e-12 {
                self.avg_entry =
                    (self.qty.abs() * self.avg_entry + qty_abs * exec_px) / new_qty.abs();
            }
            self.qty = new_qty;
        } else {
            let close_qty = self.qty.abs().min(qty_abs);
            let pnl = self.qty.signum() * close_qty * (exec_px - self.avg_entry);
            self.cash_usd += pnl;
            self.realized_pnl_usd += pnl;
            let rem = self.qty + signed;
            if rem.abs() < 1e-10 {
                self.qty = 0.0;
                self.avg_entry = 0.0;
            } else if rem.signum() != self.qty.signum() {
                self.qty = rem;
                self.avg_entry = exec_px;
            } else {
                self.qty = rem;
            }
        }
    }

    fn close_active(&mut self, px: f64) -> bool {
        if self.qty.abs() > 1e-12 {
            if !px.is_finite() || px <= 0.0 {
                return false;
            }
            let is_buy = self.qty < 0.0;
            self.apply_fill(is_buy, self.qty.abs(), px, true);
        }
        self.qty = 0.0;
        self.avg_entry = 0.0;
        self.grid_levels.clear();
        self.grid_rungs = 0;
        true
    }

    fn init_calm_grid(&mut self, center_px: f64, eq_base: f64) {
        let rungs = if eq_base * 1.5 * 0.85 >= 84.0 {
            8usize
        } else {
            4usize
        };
        let lo = center_px * 0.955;
        let hi = center_px * 1.045;
        let step = (hi - lo) / (rungs as f64);
        let anchor = ((center_px - lo) / step).round().clamp(0.0, rungs as f64) as usize;
        let mut levels = Vec::with_capacity(rungs);
        for k in 0..=rungs {
            if k == anchor {
                continue;
            }
            let px = lo + step * (k as f64);
            levels.push(SimGridOrder {
                is_buy: px < center_px,
                px,
            });
        }
        self.grid_center = center_px;
        self.grid_levels = levels;
        self.grid_rungs = rungs;
        self.grid_start_equity = eq_base;
    }

    fn on_tick(
        &mut self,
        now_unix: u64,
        max_lev: u32,
        markets: &HashMap<String, HlAssetMarket>,
        mn_candles: &HashMap<String, Vec<HlCandle>>,
        params: &HlStrategyParams,
    ) -> bool {
        let eval = evaluate_auto_predict(markets, mn_candles, params);
        let ready_count = eval.coins.iter().filter(|c| c.macro_dir != "N/A").count();
        self.quote_summary = format!(
            "{} | 静穏 {}/{}h | ER平均 {:.2}",
            eval.phase_label, eval.calm_hours, eval.calm_hours_required, eval.avg_er_24
        );

        let mut changed = false;
        let safe_max_lev = max_lev.clamp(1, MAX_HL_MACRO_TREND_LEVERAGE);

        if self.active_sub_mode == "trend" && self.qty.abs() > 1e-10 {
            if let Some(coin) = self.active_coin.clone() {
                if let Some(mkt) = markets.get(&coin) {
                    let px = mkt.mark_px;
                    let is_long = self.qty > 0.0;
                    if px > 0.0 {
                        if (is_long && px > self.peak_px) || (!is_long && px < self.peak_px) {
                            self.peak_px = px;
                        }
                        let (should_exit, reason, trail_stop, hard_stop) =
                            check_trend_exit_with_pcts(
                                is_long,
                                self.avg_entry,
                                self.peak_px,
                                px,
                                self.trail_pct,
                                self.sl_pct,
                            );
                        if should_exit && self.close_active(px) {
                            self.active_sub_mode = "cash".to_string();
                            self.active_coin = None;
                            self.last_switch_unix = now_unix;
                            self.status_note = format!(
                                "[トレンド{reason}] {coin} {} 決済 → 現金待機へ",
                                if is_long { "L" } else { "S" }
                            );
                            changed = true;
                        } else {
                            self.status_note = format!(
                                "[トレンド{}運用] {coin} @ ${:.3} | 利確 ${:.3} / 損切 ${:.3}",
                                if is_long { "L" } else { "S" },
                                self.avg_entry,
                                trail_stop,
                                hard_stop
                            );
                        }
                    }
                }
            } else {
                self.active_sub_mode = "cash".to_string();
            }
        } else {
            let can_switch = self.last_switch_unix == 0
                || now_unix.saturating_sub(self.last_switch_unix)
                    >= (params.auto_predict_cooldown_hours as u64) * 3600;

            if let (Some(cand), true) = (eval.best_trend.as_ref(), can_switch) {
                if self.active_sub_mode == "grid" {
                    let close_px = self
                        .active_coin
                        .as_deref()
                        .and_then(|c| markets.get(c))
                        .map(|m| m.mark_px)
                        .unwrap_or(self.avg_entry);
                    if !self.close_active(close_px) {
                        return changed;
                    }
                    self.active_sub_mode = "cash".to_string();
                    self.active_coin = None;
                    self.last_switch_unix = now_unix;
                    changed = true;
                }
                let eq = self.equity(markets).max(0.0);
                let eff_lev = auto_predict_effective_leverage(
                    params.auto_predict_risk_pct,
                    cand.sl_pct,
                    safe_max_lev,
                );
                let notional = eq * eff_lev * 0.92;
                if notional >= 10.5 && cand.entry_px > 0.0 {
                    let sz = notional / cand.entry_px;
                    self.apply_fill(cand.is_long, sz, cand.entry_px, false);
                    self.active_sub_mode = "trend".to_string();
                    self.active_coin = Some(cand.coin.clone());
                    self.peak_px = cand.entry_px;
                    self.sl_pct = cand.sl_pct;
                    self.trail_pct = cand.trail_pct;
                    self.last_switch_unix = now_unix;
                    self.switches_count += 1;
                    self.status_note = format!(
                        "🚀 トレンド切替: {} {} ({:.2}x / SL -{:.1}%・トレール -{:.1}%)",
                        cand.coin,
                        if cand.is_long { "L" } else { "S" },
                        eff_lev,
                        cand.sl_pct,
                        cand.trail_pct
                    );
                    changed = true;
                }
            } else if eval.phase == "CALM_GRID" {
                if let Some(bg) = eval.best_grid.as_ref() {
                    if self.active_sub_mode != "grid" && can_switch {
                        let eq_now = self.equity(markets).max(10.0);
                        if eq_now * 1.5 * 0.85 >= 42.0 && bg.mark_px > 0.0 {
                            self.active_sub_mode = "grid".to_string();
                            self.active_coin = Some(bg.coin.clone());
                            self.init_calm_grid(bg.mark_px, eq_now);
                            self.last_switch_unix = now_unix;
                            self.switches_count += 1;
                            self.status_note = format!(
                                "🔄 静穏グリッド切替: {} (±4.5% / {}本 / 1.5x)",
                                bg.coin,
                                self.grid_levels.len()
                            );
                            changed = true;
                        }
                    }
                    if self.active_sub_mode == "grid" {
                        if let Some(coin) = self.active_coin.clone() {
                            if let Some(mkt) = markets.get(&coin) {
                                let px = mkt.mark_px;
                                if !px.is_finite() || px <= 0.0 {
                                    return changed;
                                }
                                let eq_now = self.equity(markets);
                                let loss_pct = if self.grid_start_equity > 0.0 {
                                    (eq_now - self.grid_start_equity) / self.grid_start_equity
                                        * 100.0
                                } else {
                                    0.0
                                };
                                let drift_pct = if self.grid_center > 0.0 {
                                    ((px - self.grid_center) / self.grid_center).abs() * 100.0
                                } else {
                                    0.0
                                };
                                if loss_pct <= -params.auto_predict_grid_stop_pct
                                    || drift_pct > 4.5
                                {
                                    if self.close_active(px) {
                                        self.active_sub_mode = "cash".to_string();
                                        self.active_coin = None;
                                        self.last_switch_unix = now_unix;
                                        self.stop_loss_count += 1;
                                        self.status_note = format!(
                                            "[静穏グリッド防御撤退] {coin} 損益 {loss_pct:+.1}% / 乖離 {drift_pct:.1}% → 現金退避"
                                        );
                                        changed = true;
                                    }
                                } else if eq_now > 10.0 {
                                    let rung_count = if self.grid_rungs >= 4 {
                                        self.grid_rungs
                                    } else {
                                        self.grid_levels.len().max(4)
                                    };
                                    let rung_notional =
                                        (eq_now * 1.5 * 0.85 / (rung_count as f64)).max(10.0);
                                    let cap_ntl = eq_now * 1.35;
                                    let step = (self.grid_center * 0.09) / (rung_count as f64);
                                    let lo = self.grid_center * 0.955;
                                    let hi = self.grid_center * 1.045;

                                    let mut filled = Vec::new();
                                    let mut kept = Vec::with_capacity(self.grid_levels.len());
                                    for ord in self.grid_levels.drain(..) {
                                        let hit = (ord.is_buy && px <= ord.px)
                                            || (!ord.is_buy && px >= ord.px);
                                        if hit {
                                            filled.push(ord);
                                        } else {
                                            kept.push(ord);
                                        }
                                    }
                                    self.grid_levels = kept;

                                    for ord in filled {
                                        let cur_ntl = self.qty * px;
                                        let allowed = if ord.is_buy {
                                            cur_ntl + rung_notional <= cap_ntl || cur_ntl < 0.0
                                        } else {
                                            -(cur_ntl - rung_notional) <= cap_ntl || cur_ntl > 0.0
                                        };
                                        if allowed {
                                            self.apply_fill(
                                                ord.is_buy,
                                                rung_notional / ord.px,
                                                ord.px,
                                                false,
                                            );
                                            changed = true;
                                            let next_px = if ord.is_buy {
                                                ord.px + step
                                            } else {
                                                ord.px - step
                                            };
                                            if next_px >= lo * 0.999
                                                && next_px <= hi * 1.001
                                                && !self
                                                    .grid_levels
                                                    .iter()
                                                    .any(|o| (o.px - next_px).abs() < step * 0.4)
                                            {
                                                self.grid_levels.push(SimGridOrder {
                                                    is_buy: !ord.is_buy,
                                                    px: next_px,
                                                });
                                            }
                                        } else {
                                            self.grid_levels.push(ord);
                                        }
                                    }
                                    self.status_note = format!(
                                        "🔄 静穏グリッド稼働中: {coin} (±4.5% / {rung_count}本 / 損益 {loss_pct:+.1}%)"
                                    );
                                }
                            }
                        }
                    }
                }
            } else {
                if self.active_sub_mode == "grid" {
                    let close_px = self
                        .active_coin
                        .as_deref()
                        .and_then(|c| markets.get(c))
                        .map(|m| m.mark_px)
                        .unwrap_or(self.avg_entry);
                    if self.close_active(close_px) {
                        self.active_sub_mode = "cash".to_string();
                        self.active_coin = None;
                        self.last_switch_unix = now_unix;
                        changed = true;
                    } else {
                        return changed;
                    }
                }
                self.status_note = if ready_count < 7 {
                    format!("7銘柄 1h足読込中 ({ready_count}/7)")
                } else {
                    eval.reason.clone()
                };
            }
        }

        let eq = self.equity(markets);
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
#[serde(tag = "kind", rename_all = "snake_case")]
enum SimLaneEngine {
    Grid(SimGridLane),
    Mm(SimMmLane),
    MarketNeutral(SimMnLane),
    MacroTrend(SimMacroTrendLane),
    WickCatcher(SimWickCatcherLane),
    DipBuyer(SimDipBuyerLane),
    BbReversion(SimBbReversionLane),
    PairTrade(SimPairTradeLane),
    AutoPredict(SimAutoPredictLane),
    Trend(SimTrendLane),
    Funding(SimFundingLane),
    CashCarry(SimCashCarryLane),
}

impl SimLaneEngine {
    fn from_kind(kind: SimStrategyKind, capital_usd: f64) -> Self {
        match kind {
            SimStrategyKind::GridTight => Self::Grid(SimGridLane::new(capital_usd, 4.0, 8)),
            SimStrategyKind::GridStd => Self::Grid(SimGridLane::new(capital_usd, 7.0, 10)),
            SimStrategyKind::GridWide => Self::Grid(SimGridLane::new(capital_usd, 12.0, 10)),
            SimStrategyKind::DirectionalGrid => {
                Self::Grid(SimGridLane::new_directional(capital_usd, 7.0, 10))
            }
            SimStrategyKind::MmStd => Self::Mm(SimMmLane::new("mm_std", capital_usd)),
            SimStrategyKind::MmDefensive => Self::Mm(SimMmLane::new("mm_defensive", capital_usd)),
            SimStrategyKind::MarketNeutral => Self::MarketNeutral(SimMnLane::new(capital_usd)),
            SimStrategyKind::ShortTermReversal => {
                Self::MarketNeutral(SimMnLane::new_reversal(capital_usd))
            }
            SimStrategyKind::MacroTrend => Self::MacroTrend(SimMacroTrendLane::new(capital_usd)),
            SimStrategyKind::WickCatcher => Self::WickCatcher(SimWickCatcherLane::new(capital_usd)),
            SimStrategyKind::DipBuyer => Self::DipBuyer(SimDipBuyerLane::new(capital_usd)),
            SimStrategyKind::BbReversion => Self::BbReversion(SimBbReversionLane::new(capital_usd)),
            SimStrategyKind::PairTrade => Self::PairTrade(SimPairTradeLane::new(capital_usd)),
            SimStrategyKind::AutoPredict => {
                Self::AutoPredict(SimAutoPredictLane::new(capital_usd))
            }
            SimStrategyKind::Trend => Self::Trend(SimTrendLane::new(capital_usd)),
            SimStrategyKind::Funding => Self::Funding(SimFundingLane::new(capital_usd)),
            SimStrategyKind::CashCarry => Self::CashCarry(SimCashCarryLane::new(capital_usd)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimCustomLane {
    spec: SimLaneSpec,
    engine: SimLaneEngine,
}

impl SimCustomLane {
    fn new(spec: SimLaneSpec) -> Self {
        let kind = SimStrategyKind::from_str_loose(&spec.strategy);
        let engine = SimLaneEngine::from_kind(kind, spec.capital_usd);
        Self { spec, engine }
    }

    fn reset(&mut self, now_unix: u64) {
        self.spec.started_at_unix = now_unix;
        let kind = SimStrategyKind::from_str_loose(&self.spec.strategy);
        self.engine = SimLaneEngine::from_kind(kind, self.spec.capital_usd);
    }

    fn build_telemetry(
        &self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> HlSimLaneTelemetry {
        let cap = self.spec.capital_usd.max(1.0);
        let sym = &self.spec.symbol;
        let sym_px = markets.get(sym).map(|m| m.mid_px).unwrap_or(0.0);
        let elapsed_secs = now_unix.saturating_sub(self.spec.started_at_unix);
        let name = self.spec.display_name();

        let make_single =
            |acc: &SimSingleAssetAccount, quote_summary: String, note: &str| -> HlSimLaneTelemetry {
                let eq = if sym_px > 0.0 {
                    acc.equity_at(sym_px)
                } else {
                    acc.cash_usd
                };
                let upnl = acc.unrealized_pnl(sym_px);
                let pnl = eq - cap;
                let pos_summary = if acc.qty.abs() < 1e-8 {
                    "建玉なし".to_string()
                } else {
                    format!(
                        "{} {} {:.3} (${:.1})",
                        sym,
                        if acc.qty > 0.0 { "L" } else { "S" },
                        acc.qty.abs(),
                        acc.qty.abs() * sym_px
                    )
                };
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name: name.clone(),
                    strategy: self.spec.strategy.clone(),
                    symbol: sym.clone(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: self.spec.shields_enabled,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: acc.realized_pnl_usd,
                    unrealized_pnl_usd: upnl,
                    fees_usd: acc.fees_usd,
                    fills_count: acc.fills_count,
                    max_drawdown_pct: acc.max_drawdown_pct,
                    stop_loss_count: acc.stop_loss_count,
                    position_summary: pos_summary,
                    quote_summary,
                    status_note: note.to_string(),
                }
            };

        match &self.engine {
            SimLaneEngine::Grid(g) => {
                let q = match (g.lower_usd, g.upper_usd) {
                    (Some(lo), Some(hi)) => {
                        let buys = g.orders.values().filter(|o| o.is_buy).count();
                        let sells = g.orders.values().filter(|o| !o.is_buy).count();
                        format!("${lo:.2}〜${hi:.2} (買{buys}/売{sells})")
                    }
                    _ => "未配置".to_string(),
                };
                make_single(&g.acc, q, &g.note)
            }
            SimLaneEngine::Mm(m) => {
                let b = m
                    .bid_px
                    .map(|p| format!("${p:.3}"))
                    .unwrap_or_else(|| "停止".to_string());
                let a = m
                    .ask_px
                    .map(|p| format!("${p:.3}"))
                    .unwrap_or_else(|| "停止".to_string());
                make_single(&m.acc, format!("Bid {b} / Ask {a}"), &m.note)
            }
            SimLaneEngine::MacroTrend(mt) => {
                let q = format!(
                    "7d {:+.1}% / 14d {:+.1}%",
                    mt.last_ret_7d_pct, mt.last_ret_14d_pct
                );
                make_single(&mt.acc, q, &mt.note)
            }
            SimLaneEngine::WickCatcher(wc) => make_single(
                &wc.acc,
                format!("1h比 {:+.2}% (≤-4%突入)", wc.last_drop_pct),
                &wc.note,
            ),
            SimLaneEngine::DipBuyer(db) => make_single(
                &db.acc,
                format!("EMA60 ${:.2} / RSI {:.1}", db.last_ema_60, db.last_rsi_14),
                &db.note,
            ),
            SimLaneEngine::BbReversion(bb) => make_single(
                &bb.acc,
                format!(
                    "BB ${:.2}〜${:.2} (中${:.2})",
                    bb.last_lower_bb, bb.last_upper_bb, bb.last_sma_20
                ),
                &bb.note,
            ),
            SimLaneEngine::PairTrade(pt) => {
                let alt_coin = resolve_pair_alt_coin(sym);
                let eq = pt.equity_at(markets);
                let upnl = pt.unrealized_pnl(markets);
                let pnl = eq - cap;
                let pos_summary = if pt.positions.is_empty() {
                    "建玉なし".to_string()
                } else {
                    pt.positions
                        .iter()
                        .map(|(c, p)| format!("{c} {}", if p.qty > 0.0 { "L" } else { "S" }))
                        .collect::<Vec<_>>()
                        .join(" / ")
                };
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name,
                    strategy: self.spec.strategy.clone(),
                    symbol: format!("{alt_coin}/BTC"),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: pt.realized_pnl_usd,
                    unrealized_pnl_usd: upnl,
                    fees_usd: pt.fees_usd,
                    fills_count: pt.fills_count,
                    max_drawdown_pct: pt.max_drawdown_pct,
                    stop_loss_count: pt.stop_loss_count,
                    position_summary: pos_summary,
                    quote_summary: format!(
                        "{alt_coin}/BTC z={:+.2} (FR {:+.2}$)",
                        pt.last_z_score, pt.funding_pnl_usd
                    ),
                    status_note: pt.note.clone(),
                }
            }
            SimLaneEngine::Trend(t) => {
                let q = if t.last_high_20h > 0.0 && t.last_low_20h > 0.0 {
                    format!("20h高 ${:.2} / 安 ${:.2}", t.last_high_20h, t.last_low_20h)
                } else {
                    "20hチャネル計算中".to_string()
                };
                make_single(&t.acc, q, &t.note)
            }
            SimLaneEngine::Funding(f) => {
                let fr = markets
                    .get(sym)
                    .map(|m| m.funding_apr_pct)
                    .unwrap_or(0.0);
                make_single(
                    &f.acc,
                    format!("現在FR {:+.1}% (累計 {:+.2}$)", fr, f.funding_pnl_usd),
                    &f.note,
                )
            }
            SimLaneEngine::AutoPredict(ap) => {
                let eq = ap.equity(markets);
                let upnl = ap.unrealized_pnl(markets);
                let pnl = eq - cap;
                let pos_summary = match ap.active_coin.as_deref() {
                    Some(c) if ap.qty.abs() > 1e-8 => {
                        let c_px = markets.get(c).map(|m| m.mark_px).unwrap_or(ap.avg_entry);
                        format!(
                            "{c} {} {:.3} (${:.1})",
                            if ap.qty > 0.0 { "L" } else { "S" },
                            ap.qty.abs(),
                            ap.qty.abs() * c_px
                        )
                    }
                    _ => "建玉なし".to_string(),
                };
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name,
                    strategy: self.spec.strategy.clone(),
                    symbol: "7銘柄".to_string(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: ap.realized_pnl_usd,
                    unrealized_pnl_usd: upnl,
                    fees_usd: ap.fees_usd,
                    fills_count: ap.fills_count,
                    max_drawdown_pct: ap.max_drawdown_pct,
                    stop_loss_count: ap.stop_loss_count,
                    position_summary: pos_summary,
                    quote_summary: ap.quote_summary.clone(),
                    status_note: ap.status_note.clone(),
                }
            }
            SimLaneEngine::MarketNeutral(mn) => {
                let eq = mn.equity_at(markets);
                let upnl = mn.unrealized_pnl(markets);
                let pnl = eq - cap;
                let pos_summary = if mn.positions.is_empty() {
                    "建玉なし".to_string()
                } else {
                    let longs: Vec<String> = mn
                        .positions
                        .iter()
                        .filter(|(_, p)| p.qty > 0.0)
                        .map(|(c, _)| c.clone())
                        .collect();
                    let shorts: Vec<String> = mn
                        .positions
                        .iter()
                        .filter(|(_, p)| p.qty < 0.0)
                        .map(|(c, _)| c.clone())
                        .collect();
                    format!("L:[{}] / S:[{}]", longs.join(","), shorts.join(","))
                };
                let quote_summary = if mn.last_rebal_unix > 0 {
                    let next_in =
                        86_400u64.saturating_sub(now_unix.saturating_sub(mn.last_rebal_unix));
                    format!(
                        "次回リバランス {}h{}m後 (FR {:+.2}$)",
                        next_in / 3600,
                        (next_in % 3600) / 60,
                        mn.funding_pnl_usd
                    )
                } else {
                    "初回スキャン待ち".to_string()
                };
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name,
                    strategy: self.spec.strategy.clone(),
                    symbol: "12銘柄".to_string(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: mn.realized_pnl_usd,
                    unrealized_pnl_usd: upnl,
                    fees_usd: mn.fees_usd,
                    fills_count: mn.rebalance_count,
                    max_drawdown_pct: mn.max_drawdown_pct,
                    stop_loss_count: mn.stop_loss_count,
                    position_summary: pos_summary,
                    quote_summary,
                    status_note: mn.note.clone(),
                }
            }
            SimLaneEngine::CashCarry(cc) => {
                let eq = cc.equity_at(sym_px);
                let upnl = cc.unrealized_pnl(sym_px);
                let pnl = eq - cap;
                let fr = markets
                    .get(sym)
                    .map(|m| m.funding_apr_pct)
                    .unwrap_or(0.0);
                let pos_summary = if cc.spot_qty > 1e-8 || cc.perp_qty.abs() > 1e-8 {
                    format!(
                        "Spot +{:.3} / Perp {:.3}",
                        cc.spot_qty, cc.perp_qty
                    )
                } else {
                    "建玉なし".to_string()
                };
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name,
                    strategy: self.spec.strategy.clone(),
                    symbol: sym.clone(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: cc.realized_pnl_usd,
                    unrealized_pnl_usd: upnl,
                    fees_usd: cc.fees_usd,
                    fills_count: cc.fills_count,
                    max_drawdown_pct: cc.max_drawdown_pct,
                    stop_loss_count: cc.stop_loss_count,
                    position_summary: pos_summary,
                    quote_summary: format!("現在FR {:+.1}% (累計FR {:+.2}$)", fr, cc.funding_pnl_usd),
                    status_note: cc.note.clone(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HlSimLaneTelemetry {
    pub id: String,
    pub name: String,
    pub strategy: String,
    pub symbol: String,
    pub capital_usd: f64,
    pub leverage: u32,
    pub shields_enabled: bool,
    pub elapsed_secs: u64,
    pub equity_usd: f64,
    pub pnl_usd: f64,
    pub pnl_pct: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub fees_usd: f64,
    pub fills_count: u64,
    pub max_drawdown_pct: f64,
    pub stop_loss_count: u32,
    pub position_summary: String,
    pub quote_summary: String,
    pub status_note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlSimSnapshot {
    pub capital_usd: f64,
    pub symbol: String,
    pub mm_leverage: u32,
    pub mn_leverage: u32,
    pub started_at_unix: u64,
    pub elapsed_secs: u64,
    pub max_lanes: usize,
    pub lanes: Vec<HlSimLaneTelemetry>,
}

/// Legacy 4-lane disk layout for seamless migration without losing active simulation state.
#[derive(Debug, Deserialize)]
struct LegacyHlPaperSimulator {
    config: HlSimConfig,
    started_at_unix: u64,
    grid: SimGridLane,
    mm_std: SimMmLane,
    mm_def: SimMmLane,
    mn: SimMnLane,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlPaperSimulator {
    pub config: HlSimConfig,
    started_at_unix: u64,
    #[serde(default = "default_next_seq")]
    next_lane_seq: u64,
    lanes: Vec<SimCustomLane>,
}

impl HlPaperSimulator {
    pub fn new(config: HlSimConfig, now_unix: u64) -> Self {
        let cap = config.capital_usd.clamp(10.0, 100_000.0);
        let sym = if MONITORED_HL_COINS.contains(&config.symbol.as_str()) {
            config.symbol
        } else {
            "SOL".to_string()
        };
        let mm_lev = config.mm_leverage.clamp(1, 20);
        let mn_lev = config.mn_leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let cfg = HlSimConfig {
            capital_usd: cap,
            symbol: sym.clone(),
            mm_leverage: mm_lev,
            mn_leverage: mn_lev,
        };
        let default_lanes = vec![
            SimCustomLane::new(SimLaneSpec {
                id: "lane_1".to_string(),
                custom_name: None,
                strategy: SimStrategyKind::GridTight.id().to_string(),
                symbol: sym.clone(),
                capital_usd: cap,
                leverage: mm_lev,
                shields_enabled: false,
                started_at_unix: now_unix,
            }),
            SimCustomLane::new(SimLaneSpec {
                id: "lane_2".to_string(),
                custom_name: None,
                strategy: SimStrategyKind::MmStd.id().to_string(),
                symbol: sym.clone(),
                capital_usd: cap,
                leverage: mm_lev,
                shields_enabled: true,
                started_at_unix: now_unix,
            }),
            SimCustomLane::new(SimLaneSpec {
                id: "lane_3".to_string(),
                custom_name: None,
                strategy: SimStrategyKind::MmDefensive.id().to_string(),
                symbol: sym,
                capital_usd: cap,
                leverage: mm_lev,
                shields_enabled: true,
                started_at_unix: now_unix,
            }),
            SimCustomLane::new(SimLaneSpec {
                id: "lane_4".to_string(),
                custom_name: None,
                strategy: SimStrategyKind::MarketNeutral.id().to_string(),
                symbol: "BTC".to_string(),
                capital_usd: cap,
                leverage: mn_lev,
                shields_enabled: false,
                started_at_unix: now_unix,
            }),
        ];
        Self {
            config: cfg,
            started_at_unix: now_unix,
            next_lane_seq: 5,
            lanes: default_lanes,
        }
    }

    pub fn load_or_default(path: &Path, default_cfg: HlSimConfig, now_unix: u64) -> Self {
        if let Ok(raw) = fs::read_to_string(path) {
            match serde_json::from_str::<Self>(&raw) {
                Ok(sim) => return sim,
                Err(primary_err) => {
                    // Migrate legacy 4-lane state seamlessly without losing live positions/PnL!
                    if let Ok(legacy) = serde_json::from_str::<LegacyHlPaperSimulator>(&raw) {
                        let cap = legacy.config.capital_usd.clamp(10.0, 100_000.0);
                        let sym = legacy.config.symbol.clone();
                        let mm_lev = legacy.config.mm_leverage.clamp(1, 20);
                        let mn_lev = legacy.config.mn_leverage.clamp(1, MAX_HL_MN_LEVERAGE);
                        let ts = legacy.started_at_unix;
                        let mut g = legacy.grid;
                        g.half_pct = 4.0;
                        g.rungs = 8;
                        return Self {
                            config: legacy.config,
                            started_at_unix: ts,
                            next_lane_seq: 5,
                            lanes: vec![
                                SimCustomLane {
                                    spec: SimLaneSpec {
                                        id: "lane_1".to_string(),
                                        custom_name: None,
                                        strategy: SimStrategyKind::GridTight.id().to_string(),
                                        symbol: sym.clone(),
                                        capital_usd: cap,
                                        leverage: mm_lev,
                                        shields_enabled: false,
                                        started_at_unix: ts,
                                    },
                                    engine: SimLaneEngine::Grid(g),
                                },
                                SimCustomLane {
                                    spec: SimLaneSpec {
                                        id: "lane_2".to_string(),
                                        custom_name: None,
                                        strategy: SimStrategyKind::MmStd.id().to_string(),
                                        symbol: sym.clone(),
                                        capital_usd: cap,
                                        leverage: mm_lev,
                                        shields_enabled: true,
                                        started_at_unix: ts,
                                    },
                                    engine: SimLaneEngine::Mm(legacy.mm_std),
                                },
                                SimCustomLane {
                                    spec: SimLaneSpec {
                                        id: "lane_3".to_string(),
                                        custom_name: None,
                                        strategy: SimStrategyKind::MmDefensive.id().to_string(),
                                        symbol: sym,
                                        capital_usd: cap,
                                        leverage: mm_lev,
                                        shields_enabled: true,
                                        started_at_unix: ts,
                                    },
                                    engine: SimLaneEngine::Mm(legacy.mm_def),
                                },
                                SimCustomLane {
                                    spec: SimLaneSpec {
                                        id: "lane_4".to_string(),
                                        custom_name: None,
                                        strategy: SimStrategyKind::MarketNeutral.id().to_string(),
                                        symbol: "BTC".to_string(),
                                        capital_usd: cap,
                                        leverage: mn_lev,
                                        shields_enabled: false,
                                        started_at_unix: ts,
                                    },
                                    engine: SimLaneEngine::MarketNeutral(legacy.mn),
                                },
                            ],
                        };
                    }
                    warn!(
                        path = %path.display(),
                        error = %primary_err,
                        "Failed deserializing HL paper simulator state; initializing defaults"
                    );
                }
            }
        }
        Self::new(default_cfg, now_unix)
    }

    pub fn save_to_disk(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_err() || fs::rename(&tmp, path).is_err() {
            fs::write(path, &json)?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    pub fn lane_count(&self) -> usize {
        self.lanes.len()
    }

    pub fn reset_with(&mut self, cfg: HlSimConfig, now_unix: u64) {
        *self = Self::new(cfg, now_unix);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_lane(
        &mut self,
        strategy: &str,
        symbol: &str,
        capital_usd: f64,
        leverage: u32,
        shields_enabled: bool,
        custom_name: Option<String>,
        now_unix: u64,
    ) -> Result<String> {
        if self.lanes.len() >= MAX_SIM_LANES {
            return Err(anyhow!(
                "シミュレーターのレーン上限 ({MAX_SIM_LANES}個) に達しています。不要なレーンを削除してから追加してください。"
            ));
        }
        if !capital_usd.is_finite() || !(10.0..=100_000.0).contains(&capital_usd) {
            return Err(anyhow!(
                "仮想元本は $10 〜 $100,000 の範囲で指定してください"
            ));
        }
        let kind = SimStrategyKind::from_str_loose(strategy);
        let sym_up = symbol.trim().to_ascii_uppercase();
        let norm_sym = if matches!(
            kind,
            SimStrategyKind::MarketNeutral
                | SimStrategyKind::ShortTermReversal
                | SimStrategyKind::AutoPredict
        ) {
            "BTC".to_string()
        } else if kind == SimStrategyKind::CashCarry {
            if CASH_CARRY_ELIGIBLE_COINS.contains(&sym_up.as_str()) {
                sym_up
            } else {
                return Err(anyhow!(
                    "Cash & Carry は Hyperliquid Spot 対応銘柄のみ利用できます (HYPE / BTC / ETH / SOL)"
                ));
            }
        } else if MONITORED_HL_COINS.contains(&sym_up.as_str()) {
            sym_up
        } else {
            return Err(anyhow!("未対応の銘柄です: {symbol}"));
        };
        let safe_lev = leverage.clamp(1, kind.max_leverage());
        let id = format!("lane_{}", self.next_lane_seq);
        self.next_lane_seq = self.next_lane_seq.saturating_add(1);
        let clean_name = custom_name
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .filter(|s| !s.is_empty());

        let lane = SimCustomLane::new(SimLaneSpec {
            id: id.clone(),
            custom_name: clean_name,
            strategy: kind.id().to_string(),
            symbol: norm_sym,
            capital_usd,
            leverage: safe_lev,
            shields_enabled: kind.supports_shields() && shields_enabled,
            started_at_unix: now_unix,
        });
        self.lanes.push(lane);
        Ok(id)
    }

    /// Non-destructively ensures every simulator strategy preset has a lane for every monitored coin
    /// (1 lane for 12-coin Market Neutral, 6 non-BTC pairs for Pair Trade, 7 coins for all others).
    /// Existing `(strategy, symbol)` lanes are preserved untouched; returns count of newly added lanes.
    pub fn populate_all_plans(
        &mut self,
        capital_usd: f64,
        leverage: u32,
        now_unix: u64,
    ) -> Result<usize> {
        if !capital_usd.is_finite() || !(10.0..=100_000.0).contains(&capital_usd) {
            return Err(anyhow!(
                "仮想元本は $10 〜 $100,000 の範囲で指定してください"
            ));
        }
        const ALL_SIM_STRATEGIES: &[&str] = &[
            "auto_predict",
            "market_neutral",
            "short_term_reversal",
            "directional_grid",
            "grid_std",
            "grid_tight",
            "grid_wide",
            "cash_carry",
            "mm_defensive",
            "mm_std",
            "macro_trend",
            "trend",
            "wick_catcher",
            "dip_buyer",
            "bb_reversion",
            "pair_trade",
            "funding",
        ];
        const ALL_COINS: &[&str] = &["BTC", "ETH", "SOL", "DOGE", "XRP", "SUI", "HYPE"];

        let mut added = 0usize;
        for &strat in ALL_SIM_STRATEGIES {
            let kind = SimStrategyKind::from_str_loose(strat);
            if matches!(
                kind,
                SimStrategyKind::MarketNeutral
                    | SimStrategyKind::ShortTermReversal
                    | SimStrategyKind::AutoPredict
            ) {
                let exists = self
                    .lanes
                    .iter()
                    .any(|l| SimStrategyKind::from_str_loose(&l.spec.strategy) == kind);
                if !exists && self.lanes.len() < MAX_SIM_LANES {
                    self.add_lane(strat, "BTC", capital_usd, leverage, false, None, now_unix)?;
                    added += 1;
                }
                continue;
            }
            for &coin in ALL_COINS {
                if kind == SimStrategyKind::PairTrade && coin == "BTC" {
                    continue;
                }
                if kind == SimStrategyKind::CashCarry
                    && !CASH_CARRY_ELIGIBLE_COINS.contains(&coin)
                {
                    continue;
                }
                let exists = self.lanes.iter().any(|l| {
                    SimStrategyKind::from_str_loose(&l.spec.strategy) == kind
                        && l.spec.symbol.eq_ignore_ascii_case(coin)
                });
                if !exists && self.lanes.len() < MAX_SIM_LANES {
                    self.add_lane(
                        strat,
                        coin,
                        capital_usd,
                        leverage,
                        kind.supports_shields(),
                        None,
                        now_unix,
                    )?;
                    added += 1;
                }
            }
        }
        Ok(added)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_lane(
        &mut self,
        lane_id: &str,
        strategy: Option<String>,
        symbol: Option<String>,
        capital_usd: Option<f64>,
        leverage: Option<u32>,
        shields_enabled: Option<bool>,
        custom_name: Option<String>,
        now_unix: u64,
    ) -> Result<()> {
        let Some(lane) = self.lanes.iter_mut().find(|l| l.spec.id == lane_id) else {
            return Err(anyhow!("指定されたレーン ({lane_id}) が見つかりません"));
        };
        let kind = strategy
            .as_deref()
            .map(SimStrategyKind::from_str_loose)
            .unwrap_or_else(|| SimStrategyKind::from_str_loose(&lane.spec.strategy));
        let sym = if let Some(s) = symbol {
            let up = s.trim().to_ascii_uppercase();
            if matches!(
                kind,
                SimStrategyKind::MarketNeutral
                    | SimStrategyKind::ShortTermReversal
                    | SimStrategyKind::AutoPredict
            ) {
                "BTC".to_string()
            } else if kind == SimStrategyKind::CashCarry {
                if CASH_CARRY_ELIGIBLE_COINS.contains(&up.as_str()) {
                    up
                } else {
                    return Err(anyhow!(
                        "Cash & Carry は Hyperliquid Spot 対応銘柄のみ利用できます (HYPE / BTC / ETH / SOL)"
                    ));
                }
            } else if MONITORED_HL_COINS.contains(&up.as_str()) {
                up
            } else {
                return Err(anyhow!("未対応の銘柄です: {s}"));
            }
        } else {
            lane.spec.symbol.clone()
        };
        let cap = if let Some(c) = capital_usd {
            if !c.is_finite() || !(10.0..=100_000.0).contains(&c) {
                return Err(anyhow!(
                    "仮想元本は $10 〜 $100,000 の範囲で指定してください"
                ));
            }
            c
        } else {
            lane.spec.capital_usd
        };
        let lev = leverage
            .unwrap_or(lane.spec.leverage)
            .clamp(1, kind.max_leverage());
        let sh = shields_enabled.unwrap_or(lane.spec.shields_enabled);

        lane.spec.strategy = kind.id().to_string();
        lane.spec.symbol = sym;
        lane.spec.capital_usd = cap;
        lane.spec.leverage = lev;
        lane.spec.shields_enabled = kind.supports_shields() && sh;
        if let Some(raw_name) = custom_name {
            let trimmed: String = raw_name.trim().chars().take(48).collect();
            lane.spec.custom_name = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        lane.reset(now_unix);
        Ok(())
    }

    pub fn reset_lane(&mut self, lane_id: &str, now_unix: u64) -> Result<()> {
        let Some(lane) = self.lanes.iter_mut().find(|l| l.spec.id == lane_id) else {
            return Err(anyhow!("指定されたレーン ({lane_id}) が見つかりません"));
        };
        lane.reset(now_unix);
        Ok(())
    }

    pub fn remove_lane(&mut self, lane_id: &str) -> Result<()> {
        let before = self.lanes.len();
        self.lanes.retain(|l| l.spec.id != lane_id);
        if self.lanes.len() == before {
            return Err(anyhow!("指定されたレーン ({lane_id}) が見つかりません"));
        }
        Ok(())
    }

    pub fn required_candle_coins(&self) -> Vec<String> {
        let mut out = Vec::new();
        for lane in &self.lanes {
            let sym = &lane.spec.symbol;
            if MONITORED_HL_COINS.contains(&sym.as_str()) && !out.contains(sym) {
                out.push(sym.clone());
            }
            if lane.spec.strategy == SimStrategyKind::AutoPredict.id() {
                for &mc in MONITORED_HL_COINS {
                    if !out.iter().any(|c| c == mc) {
                        out.push(mc.to_string());
                    }
                }
            }
            if lane.spec.strategy == SimStrategyKind::PairTrade.id() {
                let alt = resolve_pair_alt_coin(sym).to_string();
                if !out.contains(&alt) {
                    out.push(alt);
                }
                if !out.iter().any(|c| c == "BTC") {
                    out.push("BTC".to_string());
                }
            }
        }
        out
    }

    pub fn required_candle_min_bars(&self, coin: &str) -> usize {
        let mut min_b = 26usize;
        for lane in &self.lanes {
            let kind = SimStrategyKind::from_str_loose(&lane.spec.strategy);
            if kind == SimStrategyKind::AutoPredict
                && MONITORED_HL_COINS.iter().any(|c| c.eq_ignore_ascii_case(coin))
            {
                min_b = min_b.max(220);
            } else if kind == SimStrategyKind::DirectionalGrid
                && lane.spec.symbol.eq_ignore_ascii_case(coin)
            {
                min_b = min_b.max(175);
            } else if kind == SimStrategyKind::MacroTrend && lane.spec.symbol.eq_ignore_ascii_case(coin) {
                min_b = min_b.max(338);
            } else if kind == SimStrategyKind::DipBuyer
                && lane.spec.symbol.eq_ignore_ascii_case(coin)
            {
                min_b = min_b.max(65);
            } else if kind == SimStrategyKind::PairTrade
                && (coin.eq_ignore_ascii_case("BTC")
                    || coin.eq_ignore_ascii_case(resolve_pair_alt_coin(&lane.spec.symbol)))
            {
                min_b = min_b.max(74);
            }
        }
        min_b
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_tick(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
        vol_mom_by_coin: &HashMap<String, (f64, f64)>,
        price_history: &HashMap<String, VecDeque<(u64, f64)>>,
        shield_cfg: &CrashShieldConfig,
        mn_candles: &HashMap<String, Vec<HlCandle>>,
        strategy_params: &HlStrategyParams,
    ) -> bool {
        let mut changed = false;
        let mut shield_cache: HashMap<String, (bool, bool)> = HashMap::new();

        for lane in &mut self.lanes {
            let sym = lane.spec.symbol.clone();
            let cap = lane.spec.capital_usd;
            let lev = lane.spec.leverage;
            let shields_on = lane.spec.shields_enabled;

            match &mut lane.engine {
                SimLaneEngine::Grid(g) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let (crash_p, squeeze_p) = if shields_on {
                            *shield_cache.entry(sym.clone()).or_insert_with(|| {
                                let ev = evaluate_crash_shield(
                                    shield_cfg,
                                    now_unix,
                                    &sym,
                                    mkt.mid_px,
                                    price_history,
                                    mn_candles.get(&sym).map(|v| v.as_slice()),
                                    false,
                                    0,
                                    false,
                                    0,
                                );
                                (ev.active, ev.squeeze_active)
                            })
                        } else {
                            (false, false)
                        };
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if g.on_price(mkt.mid_px, cap, lev, crash_p, squeeze_p, c1h, strategy_params) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::Mm(m) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let (vol_1m, mom_10m) =
                            vol_mom_by_coin.get(&sym).copied().unwrap_or((0.002, 0.0));
                        let (crash_p, squeeze_p) = if shields_on {
                            *shield_cache.entry(sym.clone()).or_insert_with(|| {
                                let ev = evaluate_crash_shield(
                                    shield_cfg,
                                    now_unix,
                                    &sym,
                                    mkt.mid_px,
                                    price_history,
                                    mn_candles.get(&sym).map(|v| v.as_slice()),
                                    false,
                                    0,
                                    false,
                                    0,
                                );
                                (ev.active, ev.squeeze_active)
                            })
                        } else {
                            (false, false)
                        };
                        if m.on_price(mkt.mid_px, lev, vol_1m, mom_10m, crash_p, squeeze_p) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::MarketNeutral(mn) => {
                    if mn.on_tick(now_unix, lev, markets, mn_candles, strategy_params) {
                        changed = true;
                    }
                }
                SimLaneEngine::MacroTrend(mt) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if mt.on_tick(now_unix, mkt, lev, c1h) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::WickCatcher(wc) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if wc.on_tick(now_unix, mkt, lev, c1h) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::DipBuyer(db) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if db.on_tick(now_unix, mkt, lev, c1h) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::BbReversion(bb) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if bb.on_tick(now_unix, mkt, lev, c1h) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::PairTrade(pt) => {
                    if pt.on_tick(now_unix, &sym, lev, markets, mn_candles) {
                        changed = true;
                    }
                }
                SimLaneEngine::AutoPredict(ap) => {
                    if ap.on_tick(now_unix, lev, markets, mn_candles, strategy_params) {
                        changed = true;
                    }
                }
                SimLaneEngine::Trend(t) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if t.on_tick(now_unix, mkt, lev, c1h) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::Funding(f) => {
                    if let Some(mkt) = markets.get(&sym) {
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if f.on_tick(now_unix, mkt, lev, c1h, strategy_params) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::CashCarry(cc) => {
                    if let Some(mkt) = markets.get(&sym) {
                        if cc.on_tick(now_unix, mkt, lev, strategy_params) {
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }

    pub fn build_snapshot(
        &self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> HlSimSnapshot {
        let lanes: Vec<HlSimLaneTelemetry> = self
            .lanes
            .iter()
            .map(|l| l.build_telemetry(now_unix, markets))
            .collect();

        HlSimSnapshot {
            capital_usd: self.config.capital_usd,
            symbol: self.config.symbol.clone(),
            mm_leverage: self.config.mm_leverage,
            mn_leverage: self.config.mn_leverage,
            started_at_unix: self.started_at_unix,
            elapsed_secs: now_unix.saturating_sub(self.started_at_unix),
            max_lanes: MAX_SIM_LANES,
            lanes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_market(coin: &str, px: f64) -> HlAssetMarket {
        HlAssetMarket {
            coin: coin.to_string(),
            asset_index: 0,
            sz_decimals: 2,
            max_leverage: 20,
            mark_px: px,
            mid_px: px,
            funding_1h: 0.0000125,
            funding_apr_pct: 10.95,
            day_ntl_vlm: 100_000_000.0,
        }
    }

    #[test]
    fn paper_sim_executes_roundtrip_profit_on_oscillating_price() {
        let mut sim = HlPaperSimulator::new(
            HlSimConfig {
                capital_usd: 100.0,
                symbol: "SOL".to_string(),
                mm_leverage: 5,
                mn_leverage: 2,
            },
            1_000_000,
        );
        let empty_candles = HashMap::new();
        let empty_hist = HashMap::new();
        let shield_cfg = CrashShieldConfig::default();
        let mut vm = HashMap::new();
        vm.insert("SOL".to_string(), (0.002, 0.0));
        let prices = [100.0, 99.5, 100.0, 100.5, 100.0, 99.5, 100.0];
        for (i, &px) in prices.iter().enumerate() {
            let mut m = HashMap::new();
            m.insert("SOL".to_string(), mk_market("SOL", px));
            sim.on_tick(
                1_000_000 + (i as u64) * 60,
                &m,
                &vm,
                &empty_hist,
                &shield_cfg,
                &empty_candles,
                &HlStrategyParams::default(),
            );
        }
        let mut m = HashMap::new();
        m.insert("SOL".to_string(), mk_market("SOL", 100.0));
        let snap = sim.build_snapshot(1_000_600, &m);
        assert_eq!(snap.lanes.len(), 4);
        let mm_std = &snap.lanes[1];
        assert!(mm_std.fills_count >= 2);
        assert!(mm_std.realized_pnl_usd > 0.0);
        assert!(mm_std.fees_usd > 0.0);
    }

    #[test]
    fn paper_sim_reset_updates_capital_cleanly() {
        let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_000);
        sim.reset_with(
            HlSimConfig {
                capital_usd: 250.0,
                symbol: "ETH".to_string(),
                mm_leverage: 3,
                mn_leverage: 2,
            },
            2_000,
        );
        let snap = sim.build_snapshot(2_010, &HashMap::new());
        assert!((snap.capital_usd - 250.0).abs() < 1e-9);
        assert_eq!(snap.symbol, "ETH");
        assert_eq!(snap.mm_leverage, 3);
        assert!((snap.lanes[0].equity_usd - 250.0).abs() < 1e-9);
    }

    #[test]
    fn custom_lanes_support_add_update_reset_delete_and_trend_execution() {
        let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 10_000);
        assert_eq!(sim.build_snapshot(10_000, &HashMap::new()).lanes.len(), 4);

        // Add custom BTC Trend Breakout lane + ETH Wide Grid lane
        let trend_id = sim
            .add_lane("trend", "BTC", 200.0, 2, false, Some("BTC順張り".to_string()), 10_010)
            .unwrap();
        let grid_id = sim
            .add_lane("grid_wide", "ETH", 300.0, 2, true, None, 10_020)
            .unwrap();
        let snap = sim.build_snapshot(10_020, &HashMap::new());
        assert_eq!(snap.lanes.len(), 6);
        assert_eq!(snap.lanes[4].name, "BTC順張り");
        assert_eq!(snap.lanes[5].strategy, "grid_wide");

        // Feed 1h candles + completed breakout bar (ER12 >= 0.40) so custom Trend lane enters LONG!
        let mut candles_map = HashMap::new();
        let mut btc_bars = Vec::new();
        for _ in 0..24 {
            btc_bars.push(HlCandle {
                open_time_ms: 0,
                high: 53_000.0,
                low: 51_000.0,
                close: 52_000.0,
            });
        }
        btc_bars.push(HlCandle {
            open_time_ms: 0,
            high: 53_600.0,
            low: 52_000.0,
            close: 53_400.0,
        });
        btc_bars.push(HlCandle {
            open_time_ms: 0,
            high: 53_600.0,
            low: 53_200.0,
            close: 53_500.0,
        });
        candles_map.insert("BTC".to_string(), btc_bars);
        let mut mkts = HashMap::new();
        mkts.insert("BTC".to_string(), mk_market("BTC", 53_500.0));
        mkts.insert("ETH".to_string(), mk_market("ETH", 1_600.0));
        sim.on_tick(
            10_030,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles_map,
            &HlStrategyParams::default(),
        );
        let snap2 = sim.build_snapshot(10_030, &mkts);
        let t_lane = snap2.lanes.iter().find(|l| l.id == trend_id).unwrap();
        assert_eq!(t_lane.fills_count, 1);
        assert!(t_lane.position_summary.contains("BTC L"));

        // Reset ONLY trend lane -> other lanes stay untouched
        sim.reset_lane(&trend_id, 10_100).unwrap();
        let snap3 = sim.build_snapshot(10_100, &mkts);
        let t_reset = snap3.lanes.iter().find(|l| l.id == trend_id).unwrap();
        assert_eq!(t_reset.fills_count, 0);
        assert!((t_reset.equity_usd - 200.0).abs() < 1e-6);

        // Update ETH grid lane to SOL mm_defensive $150 3x
        sim.update_lane(
            &grid_id,
            Some("mm_defensive".to_string()),
            Some("SOL".to_string()),
            Some(150.0),
            Some(3),
            Some(true),
            Some("SOL防御テスト".to_string()),
            10_200,
        )
        .unwrap();
        let snap4 = sim.build_snapshot(10_200, &mkts);
        let edited = snap4.lanes.iter().find(|l| l.id == grid_id).unwrap();
        assert_eq!(edited.name, "SOL防御テスト");
        assert_eq!(edited.symbol, "SOL");
        assert_eq!(edited.leverage, 3);
        assert!((edited.capital_usd - 150.0).abs() < 1e-6);

        // Remove lane cleanly
        sim.remove_lane(&grid_id).unwrap();
        assert_eq!(sim.build_snapshot(10_200, &mkts).lanes.len(), 5);
    }

    #[test]
    fn simulator_disk_roundtrip_preserves_grid_rungs_and_custom_lanes_across_restart() {
        let mut sim = HlPaperSimulator::new(
            HlSimConfig {
                capital_usd: 100.0,
                symbol: "SOL".to_string(),
                mm_leverage: 3,
                mn_leverage: 2,
            },
            1_700_000_000,
        );
        let trend_id = sim
            .add_lane(
                "trend",
                "BTC",
                250.0,
                2,
                false,
                Some("カスタムBTC順張り".to_string()),
                1_700_000_010,
            )
            .unwrap();
        let fr_id = sim
            .add_lane(
                "funding",
                "ETH",
                150.0,
                2,
                false,
                Some("ETH金利枠".to_string()),
                1_700_000_020,
            )
            .unwrap();

        // Tick prices so SimGridLane populates its BTreeMap<usize, SimGridOrder> rungs & fills!
        let mut mkts = HashMap::new();
        mkts.insert("SOL".to_string(), mk_market("SOL", 100.0));
        mkts.insert("BTC".to_string(), mk_market("BTC", 50_000.0));
        mkts.insert("ETH".to_string(), mk_market("ETH", 1_500.0));
        let mut vm = HashMap::new();
        vm.insert("SOL".to_string(), (0.002, 0.0));
        sim.on_tick(
            1_700_000_100,
            &mkts,
            &vm,
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &HashMap::new(),
            &HlStrategyParams::default(),
        );
        mkts.insert("SOL".to_string(), mk_market("SOL", 98.0));
        sim.on_tick(
            1_700_000_200,
            &mkts,
            &vm,
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &HashMap::new(),
            &HlStrategyParams::default(),
        );

        let before = sim.build_snapshot(1_700_000_200, &mkts);
        assert_eq!(before.lanes.len(), 6);
        assert!(before.lanes[0].fills_count >= 1);

        // Save to disk and reload as if Docker restarted
        let tmp_path = std::env::temp_dir().join(format!(
            "hl_sim_roundtrip_{}.json",
            std::process::id()
        ));
        sim.save_to_disk(&tmp_path).unwrap();
        let reloaded = HlPaperSimulator::load_or_default(
            &tmp_path,
            HlSimConfig::default(),
            1_700_099_999, // Different restart timestamp — must NOT overwrite started_at_unix!
        );
        let _ = fs::remove_file(&tmp_path);

        let after = reloaded.build_snapshot(1_700_000_200, &mkts);
        assert_eq!(after.started_at_unix, 1_700_000_000);
        assert_eq!(after.lanes.len(), 6);
        assert_eq!(after.lanes[0].fills_count, before.lanes[0].fills_count);
        assert!((after.lanes[0].equity_usd - before.lanes[0].equity_usd).abs() < 1e-9);
        assert_eq!(
            after.lanes.iter().find(|l| l.id == trend_id).unwrap().name,
            "カスタムBTC順張り"
        );
        assert_eq!(
            after.lanes.iter().find(|l| l.id == fr_id).unwrap().name,
            "ETH金利枠"
        );
    }

    #[test]
    fn macro_trend_sim_lane_enters_short_profits_on_downtrend_and_roundtrips() {
        let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_700_000_000);
        let mt_id = sim
            .add_lane(
                "macro_trend",
                "BTC",
                200.0,
                5, // should clamp to MAX_HL_MACRO_TREND_LEVERAGE (3)
                false,
                Some("長期BTCテスト".to_string()),
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(sim.required_candle_min_bars("BTC"), 338);

        // 350h downtrend bars (-0.06%/h => ~-10% 7d / -19% 14d)
        let mut bars = Vec::with_capacity(350);
        let mut px = 60_000.0;
        for _ in 0..350 {
            px *= 0.9994;
            bars.push(HlCandle { open_time_ms: 0, high: px * 1.004, low: px * 0.996, close: px });
        }
        let mut candles = HashMap::new();
        candles.insert("BTC".to_string(), bars);
        let mut mkts = HashMap::new();
        mkts.insert("BTC".to_string(), mk_market("BTC", px));

        sim.on_tick(
            1_700_000_100,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles,
            &HlStrategyParams::default(),
        );
        // Price drops another 5% -> SHORT should profit cleanly!
        mkts.insert("BTC".to_string(), mk_market("BTC", px * 0.95));
        sim.on_tick(
            1_700_000_200,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles,
            &HlStrategyParams::default(),
        );

        let snap = sim.build_snapshot(1_700_000_200, &mkts);
        let lane = snap.lanes.iter().find(|l| l.id == mt_id).unwrap();
        assert_eq!(lane.leverage, 3);
        assert!(lane.position_summary.contains("BTC S"));
        assert!(lane.pnl_usd > 10.0);

        let json = serde_json::to_string(&sim).unwrap();
        let reloaded: HlPaperSimulator = serde_json::from_str(&json).unwrap();
        let snap2 = reloaded.build_snapshot(1_700_000_200, &mkts);
        let lane2 = snap2.lanes.iter().find(|l| l.id == mt_id).unwrap();
        assert!((lane2.equity_usd - lane.equity_usd).abs() < 1e-9);

        // Sudden +7.5% short squeeze off trough (0.95 -> 1.02125) triggers trailing brake + 6h cooldown
        mkts.insert("BTC".to_string(), mk_market("BTC", px * 0.95 * 1.075));
        sim.on_tick(
            1_700_000_300,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles,
            &HlStrategyParams::default(),
        );
        let snap3 = sim.build_snapshot(1_700_000_300, &mkts);
        let lane3 = snap3.lanes.iter().find(|l| l.id == mt_id).unwrap();
        assert_eq!(lane3.position_summary, "建玉なし");
        assert!(lane3.status_note.contains("ブレーキ"));

        // Still in 6h cooldown 100s later -> must stay flat even though 7d/14d bars are still down
        sim.on_tick(
            1_700_000_400,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles,
            &HlStrategyParams::default(),
        );
        let snap4 = sim.build_snapshot(1_700_000_400, &mkts);
        let lane4 = snap4.lanes.iter().find(|l| l.id == mt_id).unwrap();
        assert_eq!(lane4.position_summary, "建玉なし");
        assert!(lane4.status_note.contains("冷却中"));
    }

    #[test]
    fn wick_dip_bb_and_pair_sim_lanes_execute_and_roundtrip_cleanly() {
        let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_700_000_000);
        let wick_id = sim
            .add_lane("wick_catcher", "SOL", 200.0, 2, false, None, 1_700_000_000)
            .unwrap();
        let dip_id = sim
            .add_lane("dip_buyer", "ETH", 200.0, 2, false, None, 1_700_000_000)
            .unwrap();
        let bb_id = sim
            .add_lane("bb_reversion", "DOGE", 200.0, 2, false, None, 1_700_000_000)
            .unwrap();
        let pair_id = sim
            .add_lane("pair_trade", "ETH", 200.0, 2, false, None, 1_700_000_000)
            .unwrap();
        assert!(sim.required_candle_min_bars("ETH") >= 74);
        assert!(sim.required_candle_min_bars("BTC") >= 74);

        let mut candles = HashMap::new();
        // SOL flash plunge (-5%) for WickCatcher
        candles.insert(
            "SOL".to_string(),
            vec![
                HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
                HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
                HlCandle { open_time_ms: 0, high: 100.0, low: 94.0, close: 95.0 },
            ],
        );
        // ETH & BTC tight pair history (80h), then ETH dips 6% vs BTC for PairTrade
        let mut eth_c = Vec::new();
        let mut btc_c = Vec::new();
        for i in 0..80 {
            let b = 50_000.0;
            let e = if i % 2 == 0 { 1506.0 } else { 1494.0 };
            btc_c.push(HlCandle { open_time_ms: 0, high: b + 50.0, low: b - 50.0, close: b });
            eth_c.push(HlCandle { open_time_ms: 0, high: e + 3.0, low: e - 3.0, close: e });
        }
        candles.insert("ETH".to_string(), eth_c);
        candles.insert("BTC".to_string(), btc_c);
        // DOGE oversold BB bars inside choppy range (15 alternating 0.1005/0.0995 + 10 down -> ER24 < 0.35, RSI <= 32, px < lower_bb)
        let mut doge_c = Vec::new();
        for i in 0..15 {
            let p = if i % 2 == 0 { 0.1005 } else { 0.0995 };
            doge_c.push(HlCandle { open_time_ms: 0, high: p + 0.0003, low: p - 0.0003, close: p });
        }
        for k in 1..=10 {
            let p = 0.1000 - (k as f64) * 0.00025;
            doge_c.push(HlCandle { open_time_ms: 0, high: p + 0.0002, low: p - 0.0002, close: p });
        }
        doge_c.push(HlCandle { open_time_ms: 0, high: 0.0975, low: 0.0968, close: 0.0970 });
        candles.insert("DOGE".to_string(), doge_c);

        let mut mkts = HashMap::new();
        mkts.insert("SOL".to_string(), mk_market("SOL", 95.0)); // -5% -> triggers WickCatcher
        mkts.insert("ETH".to_string(), mk_market("ETH", 1420.0)); // z < -2 -> triggers PairTrade LONG ETH / SHORT BTC
        mkts.insert("BTC".to_string(), mk_market("BTC", 50_000.0));
        mkts.insert("DOGE".to_string(), mk_market("DOGE", 0.0960)); // < lower BB -> triggers BbReversion LONG

        sim.on_tick(
            1_700_000_100,
            &mkts,
            &HashMap::new(),
            &HashMap::new(),
            &CrashShieldConfig::default(),
            &candles,
            &HlStrategyParams::default(),
        );

        let snap = sim.build_snapshot(1_700_000_100, &mkts);
        let w = snap.lanes.iter().find(|l| l.id == wick_id).unwrap();
        let d = snap.lanes.iter().find(|l| l.id == dip_id).unwrap();
        let b = snap.lanes.iter().find(|l| l.id == bb_id).unwrap();
        let p = snap.lanes.iter().find(|l| l.id == pair_id).unwrap();
        assert!(w.position_summary.contains("SOL L"));
        assert_eq!(d.position_summary, "建玉なし"); // ETH < EMA60 -> DipBuyer safely blocked falling knife!
        assert!(b.position_summary.contains("DOGE L"));
        assert!(p.position_summary.contains("ETH L") && p.position_summary.contains("BTC S"));

        // JSON persistence roundtrip
        let json = serde_json::to_string(&sim).unwrap();
        let reloaded: HlPaperSimulator = serde_json::from_str(&json).unwrap();
        let snap2 = reloaded.build_snapshot(1_700_000_100, &mkts);
        assert_eq!(snap2.lanes.len(), snap.lanes.len());
        assert_eq!(
            snap2.lanes.iter().find(|l| l.id == pair_id).unwrap().position_summary,
            p.position_summary
        );

        // Bulk populate_all_plans adds all remaining plan x coin combinations up to 97 and is idempotent
        let added1 = sim.populate_all_plans(200.0, 2, 1_700_000_500).unwrap();
        assert!(added1 > 80);
        assert_eq!(sim.lanes.len(), 97);
        let added2 = sim.populate_all_plans(200.0, 2, 1_700_000_600).unwrap();
        assert_eq!(added2, 0);
        assert_eq!(sim.lanes.len(), 97);
    }

    #[test]
    fn auto_predict_sim_lane_enters_trend_breakout_and_exits_on_trailing_stop() {
        let mut candles = HashMap::new();
        let mut mkts = HashMap::new();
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
                    100.0 + if i % 2 == 0 { 0.7 } else { -0.7 }
                };
                bars.push(HlCandle {
                    open_time_ms: 0,
                    high: close + 0.25,
                    low: close - 0.25,
                    close,
                });
            }
            let last_c = bars.last().unwrap().close;
            let px = if coin == "SOL" { last_c + 0.2 } else { last_c };
            candles.insert(coin.to_string(), bars);
            mkts.insert(coin.to_string(), mk_market(coin, px));
        }

        let params = HlStrategyParams::default();
        let mut lane = SimAutoPredictLane::new(200.0);
        let entered = lane.on_tick(1_700_100_000, 2, &mkts, &candles, &params);
        assert!(entered);
        assert_eq!(lane.active_sub_mode, "trend");
        assert_eq!(lane.active_coin.as_deref(), Some("SOL"));
        assert!(lane.qty > 0.0);

        let entry_px = lane.avg_entry;
        mkts.insert("SOL".to_string(), mk_market("SOL", entry_px * 1.12));
        lane.on_tick(1_700_100_060, 2, &mkts, &candles, &params);
        assert_eq!(lane.active_sub_mode, "trend");

        mkts.insert("SOL".to_string(), mk_market("SOL", entry_px * 1.04));
        let exited = lane.on_tick(1_700_100_120, 2, &mkts, &candles, &params);
        assert!(exited);
        assert_eq!(lane.active_sub_mode, "cash");
        assert!(lane.realized_pnl_usd > 0.0);
    }

    #[test]
    fn auto_predict_grid_keeps_fixed_step_and_guards_non_positive_close() {
        let mut lane = SimAutoPredictLane::new(200.0);
        lane.active_sub_mode = "grid".to_string();
        lane.active_coin = Some("SOL".to_string());
        lane.init_calm_grid(100.0, 200.0);
        assert_eq!(lane.grid_rungs, 8);
        assert_eq!(lane.grid_levels.len(), 8);

        // Removing half the levels must keep grid_rungs fixed at 8
        lane.grid_levels.truncate(3);
        assert_eq!(lane.grid_rungs, 8);

        // Non-positive close price must refuse to clear an open position
        lane.apply_fill(true, 1.0, 100.0, false);
        assert!(!lane.close_active(0.0));
        assert!((lane.qty - 1.0).abs() < 1e-12);
        assert!(lane.close_active(100.0));
        assert!(lane.qty.abs() < 1e-12);
        assert_eq!(lane.grid_rungs, 0);
    }

    #[test]
    fn single_asset_account_applies_taker_slippage_and_forced_liquidation() {
        let mut acc = SimSingleAssetAccount::new(100.0);
        acc.fill(true, 2.0, 100.0, true);
        // 5 bps worse entry for taker buy
        assert!((acc.avg_entry - 100.05).abs() < 1e-9);
        assert!(acc.fees_usd > 0.0);

        // Severe crash drives equity <= 0 -> triggers forced liquidation & clamps cash >= 0
        assert!(acc.mark_and_check_sl(10.0));
        assert!(acc.qty.abs() < 1e-12);
        assert_eq!(acc.stop_loss_count, 1);
        assert!(acc.cash_usd >= 0.0);
    }

    #[test]
    fn mn_funding_settles_on_utc_hour_boundaries_without_multi_hour_extrapolation() {
        let mut mn = SimMnLane::new(200.0);
        mn.positions.insert(
            "ETH".to_string(),
            SimMnPosition {
                qty: 1.0,
                entry_px: 2000.0,
            },
        );
        // 00:55 UTC
        let t0 = 1_700_002_500;
        let mut mkts = HashMap::new();
        let mut eth = mk_market("ETH", 2000.0);
        eth.funding_1h = 0.001; // +0.1%/h
        mkts.insert("ETH".to_string(), eth);

        // Initialize hour boundary on first call -> 0 funding
        mn.apply_hourly_funding(t0, &mkts);
        assert_eq!(mn.funding_pnl_usd, 0.0);

        // 01:02 UTC (only 7 minutes later, crossed UTC :00 boundary!) -> settles 1h funding (-$2.0)
        mn.apply_hourly_funding(t0 + 420, &mkts);
        assert!((mn.funding_pnl_usd - (-2.0)).abs() < 1e-6);

        // 01:45 UTC (same hour) -> no duplicate settlement
        mn.apply_hourly_funding(t0 + 3000, &mkts);
        assert!((mn.funding_pnl_usd - (-2.0)).abs() < 1e-6);
    }

    #[test]
    fn cash_carry_sim_preserves_equity_on_price_surge_and_collects_funding() {
        let mut cc = SimCashCarryLane::new(200.0);
        let params = HlStrategyParams::default();
        let mut mkt = mk_market("HYPE", 50.0);
        mkt.funding_1h = 0.0005; // +0.05%/h
        mkt.funding_apr_pct = 43.8; // > 12% entry threshold
        let t0 = 1_700_000_000;
        assert!(cc.on_tick(t0, &mkt, 2, &params));
        assert!(cc.spot_qty > 0.0);
        assert!((cc.spot_qty + cc.perp_qty).abs() < 1e-12);

        // Price surges +20% to $60 and crosses 1h boundary -> Spot gain offsets Perp loss + FR profit accrued
        mkt.mark_px = 60.0;
        mkt.mid_px = 60.0;
        assert!(cc.on_tick(t0 + 3600, &mkt, 2, &params));
        assert!(cc.spot_qty > 0.0, "Spot+Perp carry must remain open through hedged rally");
        let eq = cc.equity_at(60.0);
        assert!(eq > 199.5 && eq < 205.0, "expected delta-neutral equity near 200, got {eq}");
        assert!(cc.funding_pnl_usd > 0.0);
    }

    #[test]
    fn directional_grid_sim_never_opens_short_when_above_ema168() {
        let mut g = SimGridLane::new_directional(200.0, 7.0, 10);
        let params = HlStrategyParams::default();
        let candles: Vec<HlCandle> = (0..180)
            .map(|_| HlCandle {
                open_time_ms: 0,
                high: 90.5,
                low: 89.5,
                close: 90.0,
            })
            .collect();
        // Mid at 100.0 >> EMA168 (90.0) -> LongOnly
        assert!(g.on_price(100.0, 200.0, 2, false, false, Some(&candles), &params));
        assert_eq!(g.active_bias, Some(GridDirectionBias::LongOnly));
        assert!(g.orders.values().all(|o| o.is_buy));
        // Rally up while flat must not open a short
        g.on_price(106.0, 200.0, 2, false, false, Some(&candles), &params);
        assert!(g.acc.qty >= 0.0);
        // Dip fills buy -> adds TP sell -> rally takes profit and never goes short
        g.on_price(97.0, 200.0, 2, false, false, Some(&candles), &params);
        assert!(g.acc.qty > 0.0);
        g.on_price(105.0, 200.0, 2, false, false, Some(&candles), &params);
        assert!(g.acc.qty >= -1e-12);
    }
}
