use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::MAX_HL_MACRO_TREND_LEVERAGE,
    live::{
        auto_predict_entry_quote, evaluate_soft_unwind_action, evaluate_trend_exit_status, GridAdvice, SoftUnwindAction,
        AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS, TREND_TRAIL_ACTIVATE_PROFIT_PCT,
    },
    strategies::{
        auto_predict_effective_leverage, check_bb_reversion_exit, check_dip_buyer_exit,
        check_macro_trend_exit, check_pair_exit, check_wick_exit, evaluate_auto_predict,
        evaluate_bb_reversion, evaluate_dip_buyer, evaluate_macro_tsmom, evaluate_pair_spread,
        evaluate_wick_catcher, resolve_calm_grid_atr_spec, resolve_pair_alt_coin,
        GridDirectionBias, HlStrategyParams, MACRO_TREND_COOLDOWN_SECS,
    },
};

use super::account::{
    SimGridOrder, SimMnPosition, SimSingleAssetAccount, SIM_MAKER_FEE, SIM_STOP_LOSS_DD_PCT,
    SIM_TAKER_FEE, SIM_TAKER_SLIPPAGE,
};
use super::SimGridAdvice;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimMacroTrendLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) last_funding_unix: u64,
    pub(super) funding_pnl_usd: f64,
    pub(super) last_ret_7d_pct: f64,
    pub(super) last_ret_14d_pct: f64,
    #[serde(default)]
    pub(super) peak_px: f64,
    #[serde(default)]
    pub(super) last_exit_unix: u64,
    pub(super) note: String,
}

impl SimMacroTrendLane {
    pub(super) fn new(capital_usd: f64) -> Self {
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
pub(super) struct SimWickCatcherLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) entry_unix: u64,
    pub(super) last_exit_unix: u64,
    pub(super) last_drop_pct: f64,
    pub(super) note: String,
}

impl SimWickCatcherLane {
    pub(super) fn new(capital_usd: f64) -> Self {
        Self {
            acc: SimSingleAssetAccount::new(capital_usd),
            entry_unix: 0,
            last_exit_unix: 0,
            last_drop_pct: 0.0,
            note: "急落 -4% 待ち伏せ中 (現金100%)".to_string(),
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
pub(super) struct SimDipBuyerLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) peak_px: f64,
    pub(super) last_exit_unix: u64,
    pub(super) last_funding_unix: u64,
    pub(super) funding_pnl_usd: f64,
    pub(super) last_ema_60: f64,
    pub(super) last_rsi_14: f64,
    pub(super) note: String,
}

impl SimDipBuyerLane {
    pub(super) fn new(capital_usd: f64) -> Self {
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
pub(super) struct SimBbReversionLane {
    pub(super) acc: SimSingleAssetAccount,
    pub(super) entry_unix: u64,
    pub(super) last_exit_unix: u64,
    pub(super) last_sma_20: f64,
    pub(super) last_lower_bb: f64,
    pub(super) last_upper_bb: f64,
    pub(super) note: String,
}

impl SimBbReversionLane {
    pub(super) fn new(capital_usd: f64) -> Self {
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
pub(super) struct SimPairTradeLane {
    pub(super) cash_usd: f64,
    pub(super) positions: BTreeMap<String, SimMnPosition>,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) funding_pnl_usd: f64,
    pub(super) fills_count: u64,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) stop_loss_count: u32,
    pub(super) dd_streak: u32,
    pub(super) entry_unix: u64,
    pub(super) last_exit_unix: u64,
    pub(super) last_funding_unix: u64,
    pub(super) last_z_score: f64,
    pub(super) note: String,
}

impl SimPairTradeLane {
    pub(super) fn new(capital_usd: f64) -> Self {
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

    pub(super) fn close_all(&mut self, markets: &HashMap<String, HlAssetMarket>) {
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

    pub(super) fn on_tick(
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
pub(super) struct SimAutoPredictLane {
    pub(super) cash_usd: f64,
    pub(super) active_sub_mode: String, // "cash" | "trend" | "grid"
    pub(super) active_coin: Option<String>,
    pub(super) qty: f64,
    pub(super) avg_entry: f64,
    pub(super) peak_px: f64,
    pub(super) sl_pct: f64,
    pub(super) trail_pct: f64,
    pub(super) grid_center: f64,
    #[serde(default)]
    pub(super) grid_range: Option<(f64, f64)>,
    pub(super) grid_levels: Vec<SimGridOrder>,
    #[serde(default)]
    pub(super) grid_rungs: usize,
    #[serde(default)]
    pub(super) grid_half_pct: f64,
    #[serde(default)]
    pub(super) grid_bias: Option<GridDirectionBias>,
    #[serde(default)]
    pub(super) unwind_started_unix: u64,
    #[serde(default)]
    pub(super) unwind_maker_px: f64,
    pub(super) grid_start_equity: f64,
    pub(super) last_switch_unix: u64,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) fills_count: u64,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) stop_loss_count: u32,
    pub(super) switches_count: u64,
    pub(super) quote_summary: String,
    pub(super) status_note: String,
}

impl SimAutoPredictLane {
    pub(super) fn new(capital_usd: f64) -> Self {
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
            grid_range: None,
            grid_levels: Vec::new(),
            grid_rungs: 0,
            grid_half_pct: 0.0,
            grid_bias: None,
            unwind_started_unix: 0,
            unwind_maker_px: 0.0,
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

    pub(super) fn unrealized_pnl(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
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

    pub(super) fn equity(&self, markets: &HashMap<String, HlAssetMarket>) -> f64 {
        self.cash_usd + self.unrealized_pnl(markets)
    }

    pub(super) fn apply_fill(&mut self, is_buy: bool, qty_abs: f64, px: f64, is_taker: bool) {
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

    pub(super) fn close_active(&mut self, px: f64) -> bool {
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
        self.grid_half_pct = 0.0;
        self.grid_bias = None;
        self.unwind_started_unix = 0;
        self.unwind_maker_px = 0.0;
        true
    }

    pub(super) fn init_grid(
        &mut self,
        center_px: f64,
        eq_base: f64,
        half_pct: f64,
        target_rungs: usize,
        bias: Option<GridDirectionBias>,
        advice: Option<GridAdvice>,
    ) {
        let total_notional = eq_base * 1.5 * 0.85;
        let cap = target_rungs.clamp(4, 10);
        let rungs = [10usize, 8, 6, 4]
            .into_iter()
            .find(|&r| r <= cap && total_notional / (r as f64) >= 10.5)
            .unwrap_or(4);
        let lo = center_px * (1.0 - half_pct / 100.0);
        let hi = center_px * (1.0 + half_pct / 100.0);
        self.grid_range = advice.map(|advice| advice.adjust(center_px, lo, hi, true));
        let (lo, hi) = self.grid_range.unwrap_or((lo, hi));
        let step = (hi - lo) / (rungs as f64);
        let anchor = ((center_px - lo) / step).round().clamp(0.0, rungs as f64) as usize;
        let mut levels = Vec::with_capacity(rungs);
        for k in 0..=rungs {
            if k == anchor {
                continue;
            }
            let px = lo + step * (k as f64);
            let is_buy = px < center_px;
            let allowed = match bias {
                Some(GridDirectionBias::LongOnly) => is_buy,
                Some(GridDirectionBias::ShortOnly) => !is_buy,
                _ => true,
            };
            if allowed {
                levels.push(SimGridOrder { is_buy, px });
            }
        }
        self.grid_center = center_px;
        self.grid_levels = levels;
        self.grid_rungs = rungs;
        self.grid_half_pct = half_pct;
        self.grid_bias = bias;
        self.grid_start_equity = eq_base;
    }

    #[cfg(test)]
    pub(super) fn init_calm_grid(&mut self, center_px: f64, eq_base: f64) {
        self.init_grid(center_px, eq_base, 4.0, 8, None, None);
    }

    fn begin_soft_unwind(&mut self, now_unix: u64, px: f64, reason: &str) -> bool {
        self.grid_levels.clear();
        self.grid_rungs = 0;
        self.grid_half_pct = 0.0;
        self.grid_bias = None;
        if self.qty.abs() <= 1e-10 {
            self.qty = 0.0;
            self.avg_entry = 0.0;
            self.active_sub_mode = "cash".to_string();
            self.active_coin = None;
            self.unwind_started_unix = 0;
            self.unwind_maker_px = 0.0;
            return false;
        }
        let target_px = if self.qty > 0.0 {
            px * 1.0003
        } else {
            px * 0.9997
        };
        self.active_sub_mode = "unwinding".to_string();
        self.unwind_started_unix = now_unix;
        self.unwind_maker_px = target_px;
        self.status_note = format!(
            "[Maker縮小撤退開始: {reason}] Reduce-Only 指値 @ ${:.3} (最大20分)",
            target_px
        );
        true
    }

    pub(super) fn on_tick(
        &mut self,
        now_unix: u64,
        max_lev: u32,
        markets: &HashMap<String, HlAssetMarket>,
        mn_candles: &HashMap<String, Vec<HlCandle>>,
        params: &HlStrategyParams,
        grid_advice: SimGridAdvice<'_>,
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
                        let st = evaluate_trend_exit_status(
                            is_long,
                            self.avg_entry,
                            self.peak_px,
                            px,
                            self.trail_pct,
                            self.sl_pct,
                        );
                        if st.should_exit && self.close_active(px) {
                            self.active_sub_mode = "cash".to_string();
                            self.active_coin = None;
                            self.last_switch_unix = now_unix;
                            self.status_note = format!(
                                "[トレンド{}] {coin} {} 決済 → 現金待機へ",
                                st.reason,
                                if is_long { "L" } else { "S" }
                            );
                            changed = true;
                        } else if let Some(trail_stop) = st.trail_stop_px {
                            self.status_note = format!(
                                "[トレンド{}運用] {coin} @ ${:.3} | トレール ${:.3} / 建値SL ${:.3}",
                                if is_long { "L" } else { "S" },
                                self.avg_entry,
                                trail_stop,
                                st.effective_sl_px
                            );
                        } else {
                            self.status_note = format!(
                                "[トレンド{}運用] {coin} @ ${:.3} | 損切 ${:.3} (+{:.1}%到達 ${:.3} で建値SL+)",
                                if is_long { "L" } else { "S" },
                                self.avg_entry,
                                st.effective_sl_px,
                                TREND_TRAIL_ACTIVATE_PROFIT_PCT,
                                st.activation_px
                            );
                        }
                    }
                }
            } else {
                self.active_sub_mode = "cash".to_string();
            }
        } else if self.active_sub_mode == "unwinding" {
            let coin = self.active_coin.clone().unwrap_or_default();
            let px = markets.get(&coin).map(|m| m.mark_px).unwrap_or(self.avg_entry);
            let eq_now = self.equity(markets);
            let loss_pct = if self.grid_start_equity > 0.0 {
                (eq_now - self.grid_start_equity) / self.grid_start_equity * 100.0
            } else {
                0.0
            };
            let sl_breached = loss_pct <= -params.auto_predict_grid_stop_pct;
            match evaluate_soft_unwind_action(
                self.qty.abs() > 1e-10,
                sl_breached,
                self.unwind_started_unix,
                now_unix,
                AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS,
            ) {
                SoftUnwindAction::CompleteNoPosition => {
                    self.qty = 0.0;
                    self.avg_entry = 0.0;
                    self.active_sub_mode = "cash".to_string();
                    self.active_coin = None;
                    self.unwind_started_unix = 0;
                    self.unwind_maker_px = 0.0;
                    self.last_switch_unix = now_unix;
                    changed = true;
                }
                SoftUnwindAction::ForceIocStopLoss | SoftUnwindAction::ForceIocTimeout => {
                    if px > 0.0 && self.close_active(px) {
                        self.active_sub_mode = "cash".to_string();
                        self.active_coin = None;
                        self.last_switch_unix = now_unix;
                        if sl_breached {
                            self.stop_loss_count += 1;
                        }
                        self.status_note = format!(
                            "[{}] {coin} 残建玉IOC決済 → 現金待機へ",
                            if sl_breached { "SL強制撤退" } else { "20分タイムアウト" }
                        );
                        changed = true;
                    }
                }
                SoftUnwindAction::KeepMakerUnwind => {
                    if px > 0.0 {
                        let filled_maker = (self.qty > 0.0 && px >= self.unwind_maker_px)
                            || (self.qty < 0.0 && px <= self.unwind_maker_px);
                        if filled_maker {
                            let maker_px = self.unwind_maker_px;
                            self.apply_fill(self.qty < 0.0, self.qty.abs(), maker_px, false);
                            self.qty = 0.0;
                            self.avg_entry = 0.0;
                            self.active_sub_mode = "cash".to_string();
                            self.active_coin = None;
                            self.unwind_started_unix = 0;
                            self.unwind_maker_px = 0.0;
                            self.last_switch_unix = now_unix;
                            self.status_note = format!(
                                "[ソフト撤退完了] {coin} Maker Reduce-Only @ ${maker_px:.3} → 現金待機へ"
                            );
                            changed = true;
                        } else {
                            let target = if self.qty > 0.0 {
                                px * 1.0003
                            } else {
                                px * 0.9997
                            };
                            if self.unwind_maker_px <= 0.0
                                || (target - self.unwind_maker_px).abs() / target > 0.0025
                            {
                                self.unwind_maker_px = target;
                            }
                            let rem_min = AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS
                                .saturating_sub(now_unix.saturating_sub(self.unwind_started_unix))
                                .div_ceil(60);
                            self.status_note = format!(
                                "[Maker縮小撤退中] {coin} 指値 @ ${:.3} (残り{rem_min}分)",
                                self.unwind_maker_px
                            );
                        }
                    }
                }
            }
        } else {
            let can_switch = self.last_switch_unix == 0
                || now_unix.saturating_sub(self.last_switch_unix)
                    >= (params.auto_predict_cooldown_hours as u64) * 3600;

            if matches!(
                self.active_sub_mode.as_str(),
                "grid" | "directional_grid"
            ) {
                let is_dir_sub = self.active_sub_mode == "directional_grid";
                if let Some(coin) = self.active_coin.clone() {
                    if let Some(mkt) = markets.get(&coin) {
                        let px = mkt.mark_px;
                        if !px.is_finite() || px <= 0.0 {
                            return changed;
                        }
                        let half_pct = if self.grid_half_pct > 0.0 {
                            self.grid_half_pct
                        } else if is_dir_sub {
                            7.0
                        } else {
                            4.5
                        };
                        let max_drift = half_pct + 0.5;
                        let eq_now = self.equity(markets);
                        let loss_pct = if self.grid_start_equity > 0.0 {
                            (eq_now - self.grid_start_equity) / self.grid_start_equity * 100.0
                        } else {
                            0.0
                        };
                        let drift_pct = if self.grid_center > 0.0 {
                            ((px - self.grid_center) / self.grid_center).abs() * 100.0
                        } else {
                            0.0
                        };

                        if loss_pct <= -params.auto_predict_grid_stop_pct
                            || drift_pct > max_drift
                        {
                            if self.close_active(px) {
                                self.active_sub_mode = "cash".to_string();
                                self.active_coin = None;
                                self.last_switch_unix = now_unix;
                                self.stop_loss_count += 1;
                                self.status_note = format!(
                                    "[{}防御撤退] {coin} 損益 {loss_pct:+.1}% / 乖離 {drift_pct:.1}% → 現金退避",
                                    if is_dir_sub { "方向グリッド" } else { "静穏グリッド" }
                                );
                                changed = true;
                            }
                        } else {
                            let same_phase_valid = if is_dir_sub {
                                eval.phase == "DIRECTIONAL_GRID"
                                    && params.auto_predict_allow_directional_grid
                                    && eval.best_directional_grid.as_ref().is_some_and(|dg| {
                                        let nb = if dg.is_long {
                                            GridDirectionBias::LongOnly
                                        } else {
                                            GridDirectionBias::ShortOnly
                                        };
                                        dg.coin == coin && self.grid_bias == Some(nb)
                                    })
                            } else {
                                eval.phase == "CALM_GRID"
                                    && params.auto_predict_allow_calm_grid
                                    && eval.best_grid.as_ref().is_some_and(|bg| bg.coin == coin)
                            };

                            if !same_phase_valid {
                                self.begin_soft_unwind(now_unix, px, &eval.phase);
                                changed = true;
                                if self.active_sub_mode == "cash"
                                    && !(eval.best_trend.is_some() && can_switch)
                                {
                                    self.last_switch_unix = now_unix;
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
                                let lo = self.grid_center * (1.0 - half_pct / 100.0);
                                let hi = self.grid_center * (1.0 + half_pct / 100.0);
                                let (lo, hi) = self.grid_range.unwrap_or((lo, hi));
                                let step = (hi - lo) / (rung_count as f64);

                                let mut filled = Vec::new();
                                let mut kept = Vec::with_capacity(self.grid_levels.len());
                                for ord in self.grid_levels.drain(..) {
                                    let hit =
                                        (ord.is_buy && px <= ord.px) || (!ord.is_buy && px >= ord.px);
                                    if hit {
                                        filled.push(ord);
                                    } else {
                                        kept.push(ord);
                                    }
                                }
                                self.grid_levels = kept;

                                for ord in filled {
                                    let cur_ntl = self.qty * px;
                                    let mut fill_sz = rung_notional / ord.px;
                                    let allowed = match self.grid_bias {
                                        Some(GridDirectionBias::LongOnly) => {
                                            if ord.is_buy {
                                                cur_ntl + rung_notional <= cap_ntl
                                            } else {
                                                fill_sz = fill_sz.min(self.qty.max(0.0));
                                                fill_sz * ord.px >= 10.0 && self.qty > 1e-10
                                            }
                                        }
                                        Some(GridDirectionBias::ShortOnly) => {
                                            if !ord.is_buy {
                                                -(cur_ntl - rung_notional) <= cap_ntl
                                            } else {
                                                fill_sz = fill_sz.min((-self.qty).max(0.0));
                                                fill_sz * ord.px >= 10.0 && self.qty < -1e-10
                                            }
                                        }
                                        _ => {
                                            if ord.is_buy {
                                                cur_ntl + rung_notional <= cap_ntl || cur_ntl < 0.0
                                            } else {
                                                -(cur_ntl - rung_notional) <= cap_ntl || cur_ntl > 0.0
                                            }
                                        }
                                    };
                                    if allowed {
                                        self.apply_fill(ord.is_buy, fill_sz, ord.px, false);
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
                                let mode_icon = if is_dir_sub { "🧭 方向グリッド" } else { "🔄 静穏グリッド" };
                                self.status_note = format!(
                                    "{mode_icon}稼働中: {coin} (±{half_pct:.1}% / {rung_count}本 / 損益 {loss_pct:+.1}%)"
                                );
                            }
                        }
                    }
                } else {
                    self.active_sub_mode = "cash".to_string();
                }
            }

            if self.active_sub_mode == "cash" {
                if let (Some(cand), true) = (eval.best_trend.as_ref(), can_switch) {
                    let eq = self.equity(markets).max(0.0);
                    let eff_lev = auto_predict_effective_leverage(
                        params.auto_predict_risk_pct,
                        cand.sl_pct,
                        safe_max_lev,
                    );
                    let notional = eq * eff_lev * 0.92;
                    if notional >= 10.5 && cand.entry_px > 0.0 {
                        let sz = notional / cand.entry_px;
                        let fill_px = grid_advice.for_coin(&cand.coin).map_or(cand.entry_px, |advice| {
                            let baseline = auto_predict_entry_quote(cand.entry_px, cand.is_long, None);
                            let adjusted = auto_predict_entry_quote(cand.entry_px, cand.is_long, Some(advice));
                            cand.entry_px + (adjusted - baseline)
                        });
                        self.apply_fill(cand.is_long, sz, fill_px, false);
                        self.active_sub_mode = "trend".to_string();
                        self.active_coin = Some(cand.coin.clone());
                        self.peak_px = fill_px;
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
                } else if eval.phase == "CALM_GRID" && can_switch {
                    if let Some(bg) = eval.best_grid.as_ref() {
                        let eq_now = self.equity(markets).max(10.0);
                        if eq_now * 1.5 * 0.85 >= 42.0 && bg.mark_px > 0.0 {
                            if grid_advice.waiting_for(&bg.coin) {
                                self.status_note = "AIの配置案を待機中".to_string();
                                return changed;
                            }
                            let (preset_id, half_pct, target_rungs) = resolve_calm_grid_atr_spec(
                                (bg.atr_14_pct > 0.0).then_some(bg.atr_14_pct),
                            );
                            self.active_sub_mode = "grid".to_string();
                            self.active_coin = Some(bg.coin.clone());
                            self.init_grid(bg.mark_px, eq_now, half_pct, target_rungs, None, grid_advice.for_coin(&bg.coin));
                            self.last_switch_unix = now_unix;
                            self.switches_count += 1;
                            self.status_note = format!(
                                "🔄 静穏グリッド切替: {} ({} ±{:.0}% / {}本 / 1.5x)",
                                bg.coin,
                                preset_id,
                                half_pct,
                                self.grid_rungs
                            );
                            changed = true;
                        }
                    }
                } else if eval.phase == "DIRECTIONAL_GRID"
                    && params.auto_predict_allow_directional_grid
                    && can_switch
                {
                    if let Some(dg) = eval.best_directional_grid.as_ref() {
                        let eq_now = self.equity(markets).max(10.0);
                        if eq_now * 1.5 * 0.85 >= 42.0 && dg.mark_px > 0.0 {
                            if grid_advice.waiting_for(&dg.coin) {
                                self.status_note = "AIの配置案を待機中".to_string();
                                return changed;
                            }
                            let bias = if dg.is_long {
                                GridDirectionBias::LongOnly
                            } else {
                                GridDirectionBias::ShortOnly
                            };
                            self.active_sub_mode = "directional_grid".to_string();
                            self.active_coin = Some(dg.coin.clone());
                            self.init_grid(dg.mark_px, eq_now, 7.0, 10, Some(bias), grid_advice.for_coin(&dg.coin));
                            self.last_switch_unix = now_unix;
                            self.switches_count += 1;
                            self.status_note = format!(
                                "🧭 方向限定グリッド切替: {} {} (±7.0% / {}本 / 1.5x)",
                                dg.coin,
                                bias.label(),
                                self.grid_levels.len()
                            );
                            changed = true;
                        }
                    }
                } else {
                    self.status_note = if ready_count < 7 {
                        format!("7銘柄 1h足読込中 ({ready_count}/7)")
                    } else {
                        eval.reason.clone()
                    };
                }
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
