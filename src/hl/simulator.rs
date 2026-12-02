use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{MAX_HL_MN_LEVERAGE, MONITORED_HL_COINS},
    strategies::{compute_mm_quote, compute_mn_plan, mm_preset_spec, needs_requote},
};

const SIM_MAKER_FEE: f64 = 0.00015; // 0.015% Hyperliquid base maker
const SIM_TAKER_FEE: f64 = 0.00045; // 0.045% Hyperliquid base taker
const SIM_MN_SLIPPAGE: f64 = 0.0002; // 0.02% conservative slippage on MN rebalance
const SIM_STOP_LOSS_DD_PCT: f64 = 12.0;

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
        if qty_abs <= 0.0 || px <= 0.0 {
            return;
        }
        let signed = if is_buy { qty_abs } else { -qty_abs };
        let fee = qty_abs * px * if is_taker { SIM_TAKER_FEE } else { SIM_MAKER_FEE };
        self.cash_usd -= fee;
        self.fees_usd += fee;
        self.fills_count += 1;

        if self.qty.abs() < 1e-12 || self.qty.signum() == signed.signum() {
            let new_qty = self.qty + signed;
            if new_qty.abs() > 1e-12 {
                self.avg_entry = (self.qty.abs() * self.avg_entry + qty_abs * px) / new_qty.abs();
            }
            self.qty = new_qty;
        } else {
            let close_qty = self.qty.abs().min(qty_abs);
            let pnl = self.qty.signum() * close_qty * (px - self.avg_entry);
            self.cash_usd += pnl;
            self.realized_pnl_usd += pnl;
            let rem = self.qty + signed;
            if rem.abs() < 1e-10 {
                self.qty = 0.0;
                self.avg_entry = 0.0;
            } else if rem.signum() != self.qty.signum() {
                self.qty = rem;
                self.avg_entry = px;
            } else {
                self.qty = rem;
            }
        }
    }

    fn mark_and_check_sl(&mut self, px: f64) -> bool {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SimGridLane {
    acc: SimSingleAssetAccount,
    lower_usd: Option<f64>,
    upper_usd: Option<f64>,
    step_usd: f64,
    order_usd: f64,
    orders: BTreeMap<usize, SimGridOrder>,
    note: String,
}

impl SimGridLane {
    fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            lower_usd: None,
            upper_usd: None,
            step_usd: 0.0,
            order_usd: 0.0,
            orders: BTreeMap::new(),
            note: "価格受信待ち".to_string(),
        }
    }

    fn init_grid(&mut self, mid_px: f64, capital_usd: f64, leverage: u32) {
        let max_ntl = (capital_usd * 0.90) * (leverage as f64);
        let order_usd = (max_ntl / 8.0).max(10.50);
        if max_ntl < 21.0 {
            self.note = format!("元本×レバ ${max_ntl:.0} < 最小 $21 (増額すると稼働)");
            return;
        }
        let lo = mid_px * 0.96;
        let hi = mid_px * 1.04;
        let step = (hi - lo) / 8.0;
        let anchor = ((mid_px - lo) / step).round().clamp(0.0, 8.0) as usize;
        let mut orders = BTreeMap::new();
        for lvl in 0..=8usize {
            if lvl == anchor {
                continue;
            }
            let px = lo + step * (lvl as f64);
            orders.insert(
                lvl,
                SimGridOrder {
                    is_buy: px < mid_px,
                    px,
                },
            );
        }
        self.lower_usd = Some(lo);
        self.upper_usd = Some(hi);
        self.step_usd = step;
        self.order_usd = order_usd;
        self.orders = orders;
        self.note = format!("±4% / 8本 (1本 ${order_usd:.1})");
    }

    fn on_price(&mut self, mid_px: f64, capital_usd: f64, leverage: u32) -> bool {
        if mid_px <= 0.0 {
            return false;
        }
        if self.lower_usd.is_none() {
            self.init_grid(mid_px, capital_usd, leverage);
            return self.lower_usd.is_some();
        }
        let max_ntl = self.acc.equity_at(mid_px).max(0.0) * 0.90 * (leverage as f64);
        if max_ntl < 21.0 {
            return false;
        }
        let mut changed = false;
        let mut filled: Vec<(usize, SimGridOrder)> = Vec::new();
        for (&lvl, ord) in &self.orders {
            let hit = (ord.is_buy && mid_px <= ord.px) || (!ord.is_buy && mid_px >= ord.px);
            if hit {
                filled.push((lvl, ord.clone()));
            }
        }
        for (lvl, ord) in filled {
            let cur_ntl = self.acc.qty * mid_px;
            let allowed = if ord.is_buy {
                cur_ntl + self.order_usd <= max_ntl * 0.85 || cur_ntl < 0.0
            } else {
                -(cur_ntl - self.order_usd) <= max_ntl * 0.85 || cur_ntl > 0.0
            };
            if !allowed {
                continue;
            }
            self.orders.remove(&lvl);
            self.acc.fill(ord.is_buy, self.order_usd / ord.px, ord.px, false);
            changed = true;

            let (next_lvl, next_buy) = if ord.is_buy {
                (lvl + 1, false)
            } else if lvl > 0 {
                (lvl - 1, true)
            } else {
                continue;
            };
            if next_lvl <= 8 && !self.orders.contains_key(&next_lvl) {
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
                self.init_grid(mid_px, eq_base, leverage);
                changed = true;
            }
        }
        if self.acc.mark_and_check_sl(mid_px) {
            changed = true;
        }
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

    fn on_price(
        &mut self,
        mid_px: f64,
        leverage: u32,
        vol_1m: f64,
        mom_10m: f64,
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

        // 1. Check fills against resting virtual quotes
        if let Some(bid) = self.bid_px {
            if mid_px <= bid {
                let cur_ntl = self.acc.qty * mid_px;
                if cur_ntl + order_usd <= max_ntl * 0.85 || cur_ntl < 0.0 {
                    self.acc.fill(true, order_usd / bid, bid, false);
                    self.bid_px = None;
                    changed = true;
                }
            }
        }
        if let Some(ask) = self.ask_px {
            if mid_px >= ask {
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
        let q = compute_mm_quote(spec, mid_px, self.acc.qty, max_ntl, vol_1m, mom_10m);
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
struct SimMnPosition {
    qty: f64, // signed
    entry_px: f64,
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
            target_longs: Vec::new(),
            target_shorts: Vec::new(),
            note: "12銘柄 1h足スキャン待機中".to_string(),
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

    fn apply_hourly_funding(&mut self, now_unix: u64, markets: &HashMap<String, HlAssetMarket>) {
        if self.positions.is_empty() {
            self.last_funding_unix = now_unix;
            return;
        }
        if self.last_funding_unix == 0 {
            self.last_funding_unix = now_unix;
            return;
        }
        let elapsed_secs = now_unix.saturating_sub(self.last_funding_unix);
        if elapsed_secs < 3600 {
            return;
        }
        let hours = (elapsed_secs / 3600) as f64;
        self.last_funding_unix += (elapsed_secs / 3600) * 3600;
        let mut fr_delta = 0.0;
        for (coin, pos) in &self.positions {
            if let Some(mkt) = markets.get(coin) {
                // Positive funding_1h: longs pay, shorts receive
                let notional_signed = pos.qty * mkt.mark_px;
                fr_delta += -notional_signed * mkt.funding_1h * hours;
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
    ) -> bool {
        self.apply_hourly_funding(now_unix, markets);

        // Mark to market & check -12% 2-tick stop-loss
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
                self.note = "仮想損切 (-12%) 発動→次回 24h 後再構築".to_string();
                return true;
            }
        } else {
            self.dd_streak = 0;
        }

        // Rebalance every 24h (or immediately on first run once candles are ready)
        let due = self.last_rebal_unix == 0 || now_unix.saturating_sub(self.last_rebal_unix) >= 86_400;
        if !due || candles_by_coin.len() < 8 {
            return false;
        }

        let safe_lev = mn_leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let target_gross = (eq * 0.90) * (safe_lev as f64);
        let fr_map: HashMap<String, f64> = markets
            .iter()
            .map(|(k, m)| (k.clone(), m.funding_apr_pct))
            .collect();
        let cur_signed: HashMap<String, f64> = self
            .positions
            .iter()
            .map(|(k, p)| (k.clone(), p.qty))
            .collect();

        let plan = match compute_mn_plan(candles_by_coin, &fr_map, &cur_signed, target_gross, 2) {
            Ok(p) => p,
            Err(err) => {
                self.note = err.to_string();
                return false;
            }
        };

        let mut desired: HashMap<String, f64> = HashMap::new();
        for a in &plan.longs {
            desired.insert(a.coin.clone(), a.target_notional_usd);
        }
        for a in &plan.shorts {
            desired.insert(a.coin.clone(), -a.target_notional_usd);
        }

        let cost_rate = SIM_TAKER_FEE + SIM_MN_SLIPPAGE;

        // 1. Close dropped or flipped positions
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

        // 2. Open / adjust desired positions (skip micro diffs < $5)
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
            if delta.abs() < 5.0 || (cur_ntl != 0.0 && delta.abs() < target_signed.abs() * 0.20) {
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
        self.note = format!(
            "{}L/{}S 稼働 | {}",
            plan.top_k, plan.top_k, plan.summary_line
        );
        true
    }

    fn close_all(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        let cost_rate = SIM_TAKER_FEE + SIM_MN_SLIPPAGE;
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

#[derive(Debug, Clone, Serialize)]
pub struct HlSimLaneTelemetry {
    pub id: String,
    pub name: String,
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
    pub lanes: Vec<HlSimLaneTelemetry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlPaperSimulator {
    pub config: HlSimConfig,
    started_at_unix: u64,
    grid: SimGridLane,
    mm_std: SimMmLane,
    mm_def: SimMmLane,
    mn: SimMnLane,
}

impl HlPaperSimulator {
    pub fn new(config: HlSimConfig, now_unix: u64) -> Self {
        let cap = config.capital_usd.clamp(10.0, 100_000.0);
        let cfg = HlSimConfig {
            capital_usd: cap,
            symbol: if MONITORED_HL_COINS.contains(&config.symbol.as_str()) {
                config.symbol
            } else {
                "SOL".to_string()
            },
            mm_leverage: config.mm_leverage.clamp(1, 10),
            mn_leverage: config.mn_leverage.clamp(1, MAX_HL_MN_LEVERAGE),
        };
        Self {
            grid: SimGridLane::new(cap),
            mm_std: SimMmLane::new("mm_std", cap),
            mm_def: SimMmLane::new("mm_defensive", cap),
            mn: SimMnLane::new(cap),
            config: cfg,
            started_at_unix: now_unix,
        }
    }

    pub fn load_or_default(path: &Path, default_cfg: HlSimConfig, now_unix: u64) -> Self {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(sim) = serde_json::from_str::<Self>(&raw) {
                return sim;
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

    pub fn reset_with(&mut self, cfg: HlSimConfig, now_unix: u64) {
        *self = Self::new(cfg, now_unix);
    }

    pub fn on_tick(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
        vol_1m: f64,
        mom_10m: f64,
        mn_candles: &HashMap<String, Vec<HlCandle>>,
    ) -> bool {
        let mut changed = false;
        if let Some(mkt) = markets.get(&self.config.symbol) {
            let px = mkt.mid_px;
            if self
                .grid
                .on_price(px, self.config.capital_usd, self.config.mm_leverage)
            {
                changed = true;
            }
            if self
                .mm_std
                .on_price(px, self.config.mm_leverage, vol_1m, mom_10m)
            {
                changed = true;
            }
            if self
                .mm_def
                .on_price(px, self.config.mm_leverage, vol_1m, mom_10m)
            {
                changed = true;
            }
        }
        if self
            .mn
            .on_tick(now_unix, self.config.mn_leverage, markets, mn_candles)
        {
            changed = true;
        }
        changed
    }

    pub fn build_snapshot(
        &self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> HlSimSnapshot {
        let cap = self.config.capital_usd.max(1.0);
        let sym_px = markets
            .get(&self.config.symbol)
            .map(|m| m.mid_px)
            .unwrap_or(0.0);

        let build_single =
            |id: &str, name: String, acc: &SimSingleAssetAccount, quote_summary: String, note: &str| {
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
                        self.config.symbol,
                        if acc.qty > 0.0 { "L" } else { "S" },
                        acc.qty.abs(),
                        acc.qty.abs() * sym_px
                    )
                };
                HlSimLaneTelemetry {
                    id: id.to_string(),
                    name,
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

        let grid_quote = match (self.grid.lower_usd, self.grid.upper_usd) {
            (Some(lo), Some(hi)) => {
                let buys = self.grid.orders.values().filter(|o| o.is_buy).count();
                let sells = self.grid.orders.values().filter(|o| !o.is_buy).count();
                format!("${lo:.2}〜${hi:.2} (買{buys}/売{sells})")
            }
            _ => "未配置".to_string(),
        };
        let fmt_mm_quote = |lane: &SimMmLane| -> String {
            let b = lane
                .bid_px
                .map(|p| format!("${p:.3}"))
                .unwrap_or_else(|| "停止".to_string());
            let a = lane
                .ask_px
                .map(|p| format!("${p:.3}"))
                .unwrap_or_else(|| "停止".to_string());
            format!("Bid {b} / Ask {a}")
        };

        let mn_eq = self.mn.equity_at(markets);
        let mn_upnl = self.mn.unrealized_pnl(markets);
        let mn_pnl = mn_eq - cap;
        let mn_pos = if self.mn.positions.is_empty() {
            "建玉なし".to_string()
        } else {
            let longs: Vec<String> = self
                .mn
                .positions
                .iter()
                .filter(|(_, p)| p.qty > 0.0)
                .map(|(c, _)| c.clone())
                .collect();
            let shorts: Vec<String> = self
                .mn
                .positions
                .iter()
                .filter(|(_, p)| p.qty < 0.0)
                .map(|(c, _)| c.clone())
                .collect();
            format!("L:[{}] / S:[{}]", longs.join(","), shorts.join(","))
        };
        let mn_quote = if self.mn.last_rebal_unix > 0 {
            let next_in = 86_400u64.saturating_sub(now_unix.saturating_sub(self.mn.last_rebal_unix));
            format!(
                "次回リバランス {}h{}m後 (FR {:+.2}$)",
                next_in / 3600,
                (next_in % 3600) / 60,
                self.mn.funding_pnl_usd
            )
        } else {
            "初回スキャン待ち".to_string()
        };

        let lanes = vec![
            build_single(
                "grid_tight",
                format!(
                    "① 固定グリッド ±4% ({} {}x)",
                    self.config.symbol, self.config.mm_leverage
                ),
                &self.grid.acc,
                grid_quote,
                &self.grid.note,
            ),
            build_single(
                "mm_std",
                format!(
                    "② 在庫スキュー動的 MM 標準 ({} {}x)",
                    self.config.symbol, self.config.mm_leverage
                ),
                &self.mm_std.acc,
                fmt_mm_quote(&self.mm_std),
                &self.mm_std.note,
            ),
            build_single(
                "mm_defensive",
                format!(
                    "③ 在庫スキュー動的 MM 防御 ({} {}x)",
                    self.config.symbol, self.config.mm_leverage
                ),
                &self.mm_def.acc,
                fmt_mm_quote(&self.mm_def),
                &self.mm_def.note,
            ),
            HlSimLaneTelemetry {
                id: "market_neutral".to_string(),
                name: format!(
                    "④ マーケットニュートラル 12銘柄 ({}x)",
                    self.config.mn_leverage
                ),
                equity_usd: mn_eq,
                pnl_usd: mn_pnl,
                pnl_pct: (mn_pnl / cap) * 100.0,
                realized_pnl_usd: self.mn.realized_pnl_usd,
                unrealized_pnl_usd: mn_upnl,
                fees_usd: self.mn.fees_usd,
                fills_count: self.mn.rebalance_count,
                max_drawdown_pct: self.mn.max_drawdown_pct,
                stop_loss_count: self.mn.stop_loss_count,
                position_summary: mn_pos,
                quote_summary: mn_quote,
                status_note: self.mn.note.clone(),
            },
        ];

        HlSimSnapshot {
            capital_usd: self.config.capital_usd,
            symbol: self.config.symbol.clone(),
            mm_leverage: self.config.mm_leverage,
            mn_leverage: self.config.mn_leverage,
            started_at_unix: self.started_at_unix,
            elapsed_secs: now_unix.saturating_sub(self.started_at_unix),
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
        let prices = [100.0, 99.5, 100.0, 100.5, 100.0, 99.5, 100.0];
        for (i, &px) in prices.iter().enumerate() {
            let mut m = HashMap::new();
            m.insert("SOL".to_string(), mk_market("SOL", px));
            sim.on_tick(1_000_000 + (i as u64) * 60, &m, 0.002, 0.0, &empty_candles);
        }
        let mut m = HashMap::new();
        m.insert("SOL".to_string(), mk_market("SOL", 100.0));
        let snap = sim.build_snapshot(1_000_600, &m);
        assert_eq!(snap.lanes.len(), 4);
        // MM Std should have captured fills and realized positive spread profit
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
}
