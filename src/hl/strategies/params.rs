use serde::{Deserialize, Serialize};

use super::directional::{MACRO_TREND_HARD_STOP_PCT, MACRO_TREND_TRAILING_STOP_PCT};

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
    pub auto_predict_allow_directional_grid: bool,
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
            auto_predict_allow_directional_grid: true,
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

pub(super) fn clamp_finite(val: f64, min: f64, max: f64, fallback: f64) -> f64 {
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
