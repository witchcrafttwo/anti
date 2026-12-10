use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{
    ai_committee::{
        AI_ALLOWED_PLANS, AI_MAX_DAILY_SWITCHES, AI_MAX_LEVERAGE, AI_SWITCH_COOLDOWN_SECS,
    },
    client::{HlAssetMarket, HlCandle},
    config::MONITORED_HL_COINS,
    strategies::HlStrategyParams,
};

use super::lanes_core::SimGridLane;
use super::lanes_directional::{SimAutoPredictLane, SimBbReversionLane};
use super::SimGridAdvice;

/// Snapshot of the latest Hard-Guard-filtered AI committee verdict fed into `SimAiCommitteeLane`.
#[derive(Debug, Clone)]
pub struct AiCommitteeSimSignal {
    pub run_unix: u64,
    pub judge_verdict: String,
    pub final_verdict: String,
    pub adopted_plan: String,
    pub adopted_symbol: String,
    pub budget_scale: f64,
    pub calibrated_confidence: f64,
    pub guard_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) enum SimAiSubEngine {
    #[default]
    CashWait,
    Grid(SimGridLane),
    BbReversion(SimBbReversionLane),
    AutoPredict(SimAutoPredictLane),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SimAiCommitteeLane {
    pub(super) reserve_cash_usd: f64,
    pub(super) active_plan: String,
    pub(super) active_symbol: String,
    pub(super) budget_scale: f64,
    pub(super) sub_engine: SimAiSubEngine,
    pub(super) last_applied_run_unix: u64,
    pub(super) last_switch_unix: u64,
    pub(super) last_switch_day: u64,
    pub(super) daily_switches: u32,
    pub(super) switches_count: u64,
    pub(super) archived_realized_pnl_usd: f64,
    pub(super) archived_fees_usd: f64,
    pub(super) archived_fills_count: u64,
    pub(super) archived_stop_loss_count: u32,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) last_guard_note: String,
    pub(super) quote_summary: String,
    pub(super) status_note: String,
}

impl Default for SimAiCommitteeLane {
    fn default() -> Self {
        Self {
            reserve_cash_usd: 0.0,
            active_plan: "cash_wait".to_string(),
            active_symbol: "SOL".to_string(),
            budget_scale: 1.0,
            sub_engine: SimAiSubEngine::CashWait,
            last_applied_run_unix: 0,
            last_switch_unix: 0,
            last_switch_day: 0,
            daily_switches: 0,
            switches_count: 0,
            archived_realized_pnl_usd: 0.0,
            archived_fees_usd: 0.0,
            archived_fills_count: 0,
            archived_stop_loss_count: 0,
            peak_equity_usd: 0.0,
            max_drawdown_pct: 0.0,
            last_guard_note: "初回 AI 議論待ち".to_string(),
            quote_summary: "cash_wait (SOL / 待機)".to_string(),
            status_note: "現金待機 | 4段階 Gemini 議論待ち".to_string(),
        }
    }
}

impl SimAiCommitteeLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            reserve_cash_usd: capital_usd,
            peak_equity_usd: capital_usd,
            ..Self::default()
        }
    }

    fn active_mark_px(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        markets
            .get(&self.active_symbol)
            .map(|m| m.mark_px)
            .unwrap_or(0.0)
    }

    pub(super) fn equity(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        let sub_eq = match &self.sub_engine {
            SimAiSubEngine::CashWait => 0.0,
            SimAiSubEngine::Grid(g) => g.acc.equity_at(self.active_mark_px(markets)),
            SimAiSubEngine::BbReversion(bb) => bb.acc.equity_at(self.active_mark_px(markets)),
            SimAiSubEngine::AutoPredict(ap) => ap.equity(markets),
        };
        self.reserve_cash_usd + sub_eq
    }

    pub(super) fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        match &self.sub_engine {
            SimAiSubEngine::CashWait => 0.0,
            SimAiSubEngine::Grid(g) => g.acc.unrealized_pnl(self.active_mark_px(markets)),
            SimAiSubEngine::BbReversion(bb) => bb.acc.unrealized_pnl(self.active_mark_px(markets)),
            SimAiSubEngine::AutoPredict(ap) => ap.unrealized_pnl(markets),
        }
    }

    pub(super) fn realized_pnl(&self) -> f64 {
        let sub_realized = match &self.sub_engine {
            SimAiSubEngine::CashWait => 0.0,
            SimAiSubEngine::Grid(g) => g.acc.realized_pnl_usd,
            SimAiSubEngine::BbReversion(bb) => bb.acc.realized_pnl_usd,
            SimAiSubEngine::AutoPredict(ap) => ap.realized_pnl_usd,
        };
        self.archived_realized_pnl_usd + sub_realized
    }

    pub(super) fn fees_usd(&self) -> f64 {
        let sub_fees = match &self.sub_engine {
            SimAiSubEngine::CashWait => 0.0,
            SimAiSubEngine::Grid(g) => g.acc.fees_usd,
            SimAiSubEngine::BbReversion(bb) => bb.acc.fees_usd,
            SimAiSubEngine::AutoPredict(ap) => ap.fees_usd,
        };
        self.archived_fees_usd + sub_fees
    }

    pub(super) fn fills_count(&self) -> u64 {
        let sub_fills = match &self.sub_engine {
            SimAiSubEngine::CashWait => 0,
            SimAiSubEngine::Grid(g) => g.acc.fills_count,
            SimAiSubEngine::BbReversion(bb) => bb.acc.fills_count,
            SimAiSubEngine::AutoPredict(ap) => ap.fills_count,
        };
        self.archived_fills_count.saturating_add(sub_fills)
    }

    pub(super) fn stop_loss_count(&self) -> u32 {
        let sub_sl = match &self.sub_engine {
            SimAiSubEngine::CashWait => 0,
            SimAiSubEngine::Grid(g) => g.acc.stop_loss_count,
            SimAiSubEngine::BbReversion(bb) => bb.acc.stop_loss_count,
            SimAiSubEngine::AutoPredict(ap) => ap.stop_loss_count,
        };
        self.archived_stop_loss_count.saturating_add(sub_sl)
    }

    pub(super) fn position_summary(&self, markets: &HashMap<String, HlAssetMarket>) -> String {
        let format_single = |sym: &str, qty: f64, avg: f64| -> String {
            if qty.abs() < 1e-8 {
                return "建玉なし".to_string();
            }
            let px = markets.get(sym).map(|m| m.mark_px).unwrap_or(avg);
            format!(
                "{} {} {:.3} (${:.1})",
                sym,
                if qty > 0.0 { "L" } else { "S" },
                qty.abs(),
                qty.abs() * px
            )
        };
        match &self.sub_engine {
            SimAiSubEngine::CashWait => "建玉なし (cash_wait)".to_string(),
            SimAiSubEngine::Grid(g) => format_single(&self.active_symbol, g.acc.qty, g.acc.avg_entry),
            SimAiSubEngine::BbReversion(bb) => {
                format_single(&self.active_symbol, bb.acc.qty, bb.acc.avg_entry)
            }
            SimAiSubEngine::AutoPredict(ap) => match ap.active_coin.as_deref() {
                Some(coin) if ap.qty.abs() > 1e-8 => format_single(coin, ap.qty, ap.avg_entry),
                _ => "建玉なし (7銘柄)".to_string(),
            },
        }
    }

    /// Closes any active simulated position in the current sub-engine, archives its stats,
    /// and returns total conserved equity (`reserve_cash_usd + settled sub cash`).
    pub(super) fn settle_active_sub_engine(
        &mut self,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> f64 {
        let mark_px = self.active_mark_px(markets);
        let old_engine = std::mem::take(&mut self.sub_engine);
        let sub_cash = match old_engine {
            SimAiSubEngine::CashWait => 0.0,
            SimAiSubEngine::Grid(mut g) => {
                if g.acc.qty.abs() > 1e-12 {
                    let px = if mark_px > 0.0 { mark_px } else { g.acc.avg_entry };
                    if px > 0.0 {
                        let is_buy = g.acc.qty < 0.0;
                        g.acc.fill(is_buy, g.acc.qty.abs(), px, true);
                    }
                }
                self.archived_realized_pnl_usd += g.acc.realized_pnl_usd;
                self.archived_fees_usd += g.acc.fees_usd;
                self.archived_fills_count =
                    self.archived_fills_count.saturating_add(g.acc.fills_count);
                self.archived_stop_loss_count = self
                    .archived_stop_loss_count
                    .saturating_add(g.acc.stop_loss_count);
                g.acc.cash_usd
            }
            SimAiSubEngine::BbReversion(mut bb) => {
                if bb.acc.qty.abs() > 1e-12 {
                    let px = if mark_px > 0.0 { mark_px } else { bb.acc.avg_entry };
                    if px > 0.0 {
                        let is_buy = bb.acc.qty < 0.0;
                        bb.acc.fill(is_buy, bb.acc.qty.abs(), px, true);
                    }
                }
                self.archived_realized_pnl_usd += bb.acc.realized_pnl_usd;
                self.archived_fees_usd += bb.acc.fees_usd;
                self.archived_fills_count = self
                    .archived_fills_count
                    .saturating_add(bb.acc.fills_count);
                self.archived_stop_loss_count = self
                    .archived_stop_loss_count
                    .saturating_add(bb.acc.stop_loss_count);
                bb.acc.cash_usd
            }
            SimAiSubEngine::AutoPredict(mut ap) => {
                if ap.qty.abs() > 1e-12 {
                    let px = ap
                        .active_coin
                        .as_deref()
                        .and_then(|c| markets.get(c))
                        .map(|m| m.mark_px)
                        .filter(|p| *p > 0.0)
                        .unwrap_or(ap.avg_entry);
                    if px > 0.0 {
                        let _ = ap.close_active(px);
                    }
                }
                self.archived_realized_pnl_usd += ap.realized_pnl_usd;
                self.archived_fees_usd += ap.fees_usd;
                self.archived_fills_count =
                    self.archived_fills_count.saturating_add(ap.fills_count);
                self.archived_stop_loss_count = self
                    .archived_stop_loss_count
                    .saturating_add(ap.stop_loss_count);
                ap.cash_usd
            }
        };
        (self.reserve_cash_usd + sub_cash).max(0.0)
    }

    pub(super) fn switch_to_plan(
        &mut self,
        plan: &str,
        symbol: &str,
        scale: f64,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let norm_plan = if AI_ALLOWED_PLANS.contains(&plan) {
            plan
        } else {
            "cash_wait"
        };
        let sym_up = symbol.trim().to_ascii_uppercase();
        let safe_sym = if MONITORED_HL_COINS.contains(&sym_up.as_str()) {
            sym_up
        } else {
            "SOL".to_string()
        };
        let total_eq = self.settle_active_sub_engine(markets);
        let safe_scale = if norm_plan == "cash_wait" {
            0.0
        } else {
            scale.clamp(0.0, 1.0)
        };
        let alloc = total_eq * safe_scale;
        self.reserve_cash_usd = (total_eq - alloc).max(0.0);
        self.active_plan = norm_plan.to_string();
        self.active_symbol = safe_sym;
        self.budget_scale = if norm_plan == "cash_wait" {
            1.0
        } else {
            safe_scale
        };
        self.last_switch_unix = now_unix;
        self.switches_count = self.switches_count.saturating_add(1);
        if norm_plan != "cash_wait" {
            self.daily_switches = self.daily_switches.saturating_add(1);
        }
        self.sub_engine = match norm_plan {
            "grid_tight" => SimAiSubEngine::Grid(SimGridLane::new(alloc, 4.0, 8)),
            "grid_std" => SimAiSubEngine::Grid(SimGridLane::new(alloc, 7.0, 10)),
            "grid_wide" => SimAiSubEngine::Grid(SimGridLane::new(alloc, 12.0, 10)),
            "directional_grid" => SimAiSubEngine::Grid(SimGridLane::new_directional(alloc, 7.0, 10)),
            "bb_reversion" => SimAiSubEngine::BbReversion(SimBbReversionLane::new(alloc)),
            "auto_predict" => SimAiSubEngine::AutoPredict(SimAutoPredictLane::new(alloc)),
            _ => SimAiSubEngine::CashWait,
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        leverage: u32,
        markets: &HashMap<String, HlAssetMarket>,
        mn_candles: &HashMap<String, Vec<HlCandle>>,
        strategy_params: &HlStrategyParams,
        ai_signal: Option<&AiCommitteeSimSignal>,
        grid_advice: SimGridAdvice<'_>,
    ) -> bool {
        let day = now_unix / 86_400;
        if day != self.last_switch_day {
            self.last_switch_day = day;
            self.daily_switches = 0;
        }

        let safe_lev = leverage.clamp(1, AI_MAX_LEVERAGE);
        let mut changed = false;

        if let Some(sig) = ai_signal {
            if sig.run_unix > 0 && sig.run_unix != self.last_applied_run_unix {
                self.last_applied_run_unix = sig.run_unix;
                let verdict_up = sig.final_verdict.trim().to_ascii_uppercase();
                let plan_lc = sig.adopted_plan.trim().to_ascii_lowercase();
                if verdict_up == "NO_GO" || !AI_ALLOWED_PLANS.contains(&plan_lc.as_str()) {
                    let why = sig
                        .guard_reasons
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "HardGuard/Judge NO_GO".to_string());
                    self.last_guard_note = format!(
                        "Judge={} / {} 現状維持 ({why})",
                        sig.judge_verdict, sig.final_verdict
                    );
                    changed = true;
                } else {
                    let target_scale = if plan_lc == "cash_wait" {
                        1.0
                    } else if verdict_up == "GO_SMALLER" {
                        sig.budget_scale.clamp(0.1, 0.5)
                    } else {
                        sig.budget_scale.clamp(0.1, 1.0)
                    };
                    let sym_up = sig.adopted_symbol.trim().to_ascii_uppercase();
                    let target_sym = if MONITORED_HL_COINS.contains(&sym_up.as_str()) {
                        sym_up
                    } else {
                        self.active_symbol.clone()
                    };
                    let is_same = plan_lc == self.active_plan
                        && (plan_lc == "cash_wait"
                            || (target_sym.eq_ignore_ascii_case(&self.active_symbol)
                                && (target_scale - self.budget_scale).abs() <= 0.05));
                    if !is_same {
                        let is_active_to_active =
                            self.active_plan != "cash_wait" && plan_lc != "cash_wait";
                        if is_active_to_active
                            && self.last_switch_unix > 0
                            && now_unix.saturating_sub(self.last_switch_unix)
                                < AI_SWITCH_COOLDOWN_SECS
                        {
                            let rem_m = AI_SWITCH_COOLDOWN_SECS
                                .saturating_sub(now_unix.saturating_sub(self.last_switch_unix))
                                .div_ceil(60)
                                .max(1);
                            self.last_guard_note =
                                format!("4h冷却中のため切替見送り (残約{rem_m}分)");
                            changed = true;
                        } else if is_active_to_active
                            && self.daily_switches >= AI_MAX_DAILY_SWITCHES
                        {
                            self.last_guard_note = format!(
                                "日次切替上限 ({}/{}) 到達のため現状維持",
                                self.daily_switches, AI_MAX_DAILY_SWITCHES
                            );
                            changed = true;
                        } else {
                            self.switch_to_plan(
                                &plan_lc,
                                &target_sym,
                                target_scale,
                                now_unix,
                                markets,
                            );
                            self.last_guard_note = format!(
                                "{}→{} ({}, 予算{:.1}x, 校正{:.0}%)",
                                sig.final_verdict,
                                self.active_plan,
                                self.active_symbol,
                                self.budget_scale,
                                sig.calibrated_confidence
                            );
                            changed = true;
                        }
                    } else {
                        self.last_guard_note = format!(
                            "{} 継続 ({} / 校正{:.0}%)",
                            self.active_plan, self.active_symbol, sig.calibrated_confidence
                        );
                    }
                }
            }
        }

        let active_sym = self.active_symbol.clone();
        let active_mkt = markets.get(&active_sym).cloned();
        let candles_slice = mn_candles.get(&active_sym).map(|v| v.as_slice());

        let (sub_changed, sub_quote, sub_note) = match &mut self.sub_engine {
            SimAiSubEngine::CashWait => (false, "現金100%待機".to_string(), "AI議論シグナル待機中".to_string()),
            SimAiSubEngine::Grid(g) => {
                if let Some(mkt) = active_mkt.as_ref() {
                    let alloc_cap = g.acc.equity_at(mkt.mid_px).max(10.0);
                    let ch = if g.lower_usd.is_none() && grid_advice.waiting_for(&active_sym) {
                        g.note = "AIの配置案を待機中".to_string();
                        false
                    } else {
                        g.on_price(
                            mkt.mid_px, alloc_cap, safe_lev, false, false, candles_slice,
                            strategy_params, grid_advice.for_coin(&active_sym),
                        )
                    };
                    let q = match (g.lower_usd, g.upper_usd) {
                        (Some(lo), Some(hi)) => format!("${lo:.2}〜${hi:.2}"),
                        _ => "配置待機".to_string(),
                    };
                    (ch, q, g.note.clone())
                } else {
                    (false, "価格待ち".to_string(), g.note.clone())
                }
            }
            SimAiSubEngine::BbReversion(bb) => {
                if let Some(mkt) = active_mkt.as_ref() {
                    let ch = bb.on_tick(now_unix, mkt, safe_lev, candles_slice);
                    let q = format!("BB ${:.2}〜${:.2}", bb.last_lower_bb, bb.last_upper_bb);
                    (ch, q, bb.note.clone())
                } else {
                    (false, "価格待ち".to_string(), bb.note.clone())
                }
            }
            SimAiSubEngine::AutoPredict(ap) => {
                let ch = ap.on_tick(now_unix, safe_lev, markets, mn_candles, strategy_params, grid_advice);
                (ch, ap.quote_summary.clone(), ap.status_note.clone())
            }
        };
        if sub_changed {
            changed = true;
        }

        let eq = self.equity(markets);
        if eq > self.peak_equity_usd {
            self.peak_equity_usd = eq;
        }
        if self.peak_equity_usd > 0.0 {
            let dd = ((self.peak_equity_usd - eq) / self.peak_equity_usd * 100.0).max(0.0);
            if dd > self.max_drawdown_pct {
                self.max_drawdown_pct = dd;
            }
        }

        self.quote_summary = format!(
            "{} ({} / 予算{:.1}x) | {sub_quote}",
            self.active_plan, self.active_symbol, self.budget_scale
        );
        self.status_note = format!(
            "{sub_note} | ガード: {} (日次{}/{})",
            self.last_guard_note, self.daily_switches, AI_MAX_DAILY_SWITCHES
        );

        changed
    }
}
