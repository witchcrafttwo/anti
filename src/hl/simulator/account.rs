use serde::{Deserialize, Serialize};

use crate::{
    ai_committee::AI_MAX_LEVERAGE,
    config::{
        normalize_hl_preset_id, HlStrategyMode, MAX_HL_CASH_CARRY_LEVERAGE,
        MAX_HL_MACRO_TREND_LEVERAGE, MAX_HL_MN_LEVERAGE,
    },
    live::GridPlacementMode,
    strategies::{map_sim_strategy_to_live, resolve_pair_alt_coin},
};

pub(super) const SIM_MAKER_FEE: f64 = 0.00015; // 0.015% Hyperliquid base maker
pub(super) const SIM_TAKER_FEE: f64 = 0.00045; // 0.045% Hyperliquid base taker
pub(super) const SIM_SPOT_TAKER_FEE: f64 = 0.00070; // 0.070% Hyperliquid base spot taker
pub(super) const SIM_TAKER_SLIPPAGE: f64 = 0.0005; // 5 bps market impact / slippage for simulated Taker orders
pub(super) const SIM_MN_MAKER_CHASE_COST: f64 = 0.00020; // 0.015% maker + 0.005% chase adverse selection
pub(super) const SIM_STOP_LOSS_DD_PCT: f64 = 12.0;
pub const MAX_SIM_LANES: usize = 128;

fn default_true_sim() -> bool {
    true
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
    AiCommittee,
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
            "ai_committee" | "ai-committee" | "ai" | "gemini_committee" | "committee" => {
                Self::AiCommittee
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
            Self::AiCommittee => "ai_committee",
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
            Self::AiCommittee => "🧠 AI 議論・自動切替 (4段階 Gemini + ガード)",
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
            Self::AiCommittee | Self::Funding => AI_MAX_LEVERAGE,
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

    pub fn supports_grid_placement(self) -> bool {
        matches!(
            self,
            Self::GridTight | Self::GridStd | Self::GridWide | Self::DirectionalGrid
                | Self::MmStd | Self::MmDefensive | Self::MarketNeutral | Self::ShortTermReversal
                | Self::AutoPredict | Self::AiCommittee
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimGridPlacementMode {
    #[default]
    Inherit,
    Standard,
    Ai,
}

impl SimGridPlacementMode {
    pub(super) fn uses_ai(self, live_mode: GridPlacementMode) -> bool {
        match self {
            Self::Inherit => live_mode == GridPlacementMode::Ai,
            Self::Standard => false,
            Self::Ai => true,
        }
    }

    pub(crate) fn matches_live(self, live_mode: GridPlacementMode) -> bool {
        self.uses_ai(live_mode) == (live_mode == GridPlacementMode::Ai)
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
    #[serde(default)]
    pub grid_placement: SimGridPlacementMode,
    pub started_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlSimLiveTarget {
    pub strategy_mode: String,
    pub preset_id: String,
    pub symbol: String,
    pub leverage: u32,
}

impl SimLaneSpec {
    pub fn live_target(&self) -> HlSimLiveTarget {
        let (strategy, preset, symbol) = map_sim_strategy_to_live(&self.strategy, &self.symbol);
        let strategy = HlStrategyMode::from_str_loose(strategy);
        HlSimLiveTarget {
            strategy_mode: strategy.id().to_string(),
            preset_id: normalize_hl_preset_id(preset, strategy),
            symbol,
            leverage: self.leverage.clamp(1, strategy.live_leverage_limit()),
        }
    }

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
        if kind == SimStrategyKind::MarketNeutral
            || kind == SimStrategyKind::AutoPredict
            || kind == SimStrategyKind::AiCommittee
        {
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
pub(super) struct SimGridOrder {
    pub(super) is_buy: bool,
    pub(super) px: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimSingleAssetAccount {
    pub(super) cash_usd: f64,
    pub(super) qty: f64, // signed
    pub(super) avg_entry: f64,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) fills_count: u64,
    pub(super) peak_equity_usd: f64,
    pub(super) max_drawdown_pct: f64,
    pub(super) stop_loss_count: u32,
    pub(super) dd_streak: u32,
}

impl SimSingleAssetAccount {
    pub(super) fn new(capital_usd: f64) -> Self {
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

    pub(super) fn unrealized_pnl(&self, px: f64) -> f64 {
        if self.qty.abs() < 1e-12 || px <= 0.0 {
            0.0
        } else {
            self.qty * (px - self.avg_entry)
        }
    }

    pub(super) fn equity_at(&self, px: f64) -> f64 {
        self.cash_usd + self.unrealized_pnl(px)
    }

    pub(super) fn fill(&mut self, is_buy: bool, qty_abs: f64, px: f64, is_taker: bool) {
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

    pub(super) fn mark_and_check_sl(&mut self, px: f64) -> bool {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SimMnPosition {
    pub(super) qty: f64, // signed
    pub(super) entry_px: f64,
}
