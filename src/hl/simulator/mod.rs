use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::Path,
};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{CASH_CARRY_ELIGIBLE_COINS, MAX_HL_MN_LEVERAGE, MONITORED_HL_COINS},
    live::{GridAdvice, GridPlacementMode},
    strategies::{
        evaluate_crash_shield, resolve_pair_alt_coin, CrashShieldConfig, HlStrategyParams,
    },
};

mod account;
mod lanes_ai;
mod lanes_core;
mod lanes_directional;

#[cfg(test)]
mod tests;

pub use account::{HlSimConfig, HlSimLiveTarget, SimGridPlacementMode, SimLaneSpec, SimStrategyKind, MAX_SIM_LANES};
pub use lanes_ai::AiCommitteeSimSignal;

use account::SimSingleAssetAccount;

#[derive(Debug, Clone, Copy, Default)]
struct SimGridAdvice<'a> {
    ranges: Option<&'a HashMap<String, GridAdvice>>,
    required: bool,
}

impl SimGridAdvice<'_> {
    fn for_coin(self, coin: &str) -> Option<GridAdvice> {
        self.ranges?.get(coin).copied()
    }

    fn waiting_for(self, coin: &str) -> bool {
        self.required && self.for_coin(coin).is_none()
    }
}

use lanes_ai::SimAiCommitteeLane;
use lanes_core::{
    SimCashCarryLane, SimFundingLane, SimGridLane, SimMmLane, SimMnLane, SimTrendLane,
};
use lanes_directional::{
    SimAutoPredictLane, SimBbReversionLane, SimDipBuyerLane, SimMacroTrendLane, SimPairTradeLane,
    SimWickCatcherLane,
};

fn default_next_seq() -> u64 {
    10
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
    AiCommittee(Box<SimAiCommitteeLane>),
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
            SimStrategyKind::AiCommittee => {
                Self::AiCommittee(Box::new(SimAiCommitteeLane::new(capital_usd)))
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
                    live_target: self.spec.live_target(),
                    symbol: sym.clone(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: self.spec.shields_enabled,
                    grid_placement: self.spec.grid_placement,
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
                    live_target: self.spec.live_target(),
                    symbol: format!("{alt_coin}/BTC"),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    grid_placement: self.spec.grid_placement,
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
                    live_target: self.spec.live_target(),
                    symbol: "7銘柄".to_string(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    grid_placement: self.spec.grid_placement,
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
            SimLaneEngine::AiCommittee(ai) => {
                let eq = ai.equity(markets);
                let upnl = ai.unrealized_pnl(markets);
                let pnl = eq - cap;
                HlSimLaneTelemetry {
                    id: self.spec.id.clone(),
                    name,
                    strategy: self.spec.strategy.clone(),
                    live_target: self.spec.live_target(),
                    symbol: "7銘柄(AI)".to_string(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    grid_placement: self.spec.grid_placement,
                    elapsed_secs,
                    equity_usd: eq,
                    pnl_usd: pnl,
                    pnl_pct: (pnl / cap) * 100.0,
                    realized_pnl_usd: ai.realized_pnl(),
                    unrealized_pnl_usd: upnl,
                    fees_usd: ai.fees_usd(),
                    fills_count: ai.fills_count(),
                    max_drawdown_pct: ai.max_drawdown_pct,
                    stop_loss_count: ai.stop_loss_count(),
                    position_summary: ai.position_summary(markets),
                    quote_summary: ai.quote_summary.clone(),
                    status_note: ai.status_note.clone(),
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
                    live_target: self.spec.live_target(),
                    symbol: "12銘柄".to_string(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    grid_placement: self.spec.grid_placement,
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
                    live_target: self.spec.live_target(),
                    symbol: sym.clone(),
                    capital_usd: self.spec.capital_usd,
                    leverage: self.spec.leverage,
                    shields_enabled: false,
                    grid_placement: self.spec.grid_placement,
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
    pub live_target: HlSimLiveTarget,
    pub symbol: String,
    pub capital_usd: f64,
    pub leverage: u32,
    pub shields_enabled: bool,
    pub grid_placement: SimGridPlacementMode,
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
                grid_placement: SimGridPlacementMode::Inherit,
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
                grid_placement: SimGridPlacementMode::Inherit,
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
                grid_placement: SimGridPlacementMode::Inherit,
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
                grid_placement: SimGridPlacementMode::Inherit,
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
                                        grid_placement: SimGridPlacementMode::Inherit,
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
                                        grid_placement: SimGridPlacementMode::Inherit,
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
                                        grid_placement: SimGridPlacementMode::Inherit,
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
                                        grid_placement: SimGridPlacementMode::Inherit,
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

    pub fn uses_ai_placement(&self, live_mode: GridPlacementMode) -> bool {
        self.lanes.iter().any(|lane| {
            lane.spec.grid_placement.uses_ai(live_mode)
                && SimStrategyKind::from_str_loose(&lane.spec.strategy).supports_grid_placement()
        })
    }

    pub fn has_ai_committee_lane(&self) -> bool {
        self.lanes
            .iter()
            .any(|l| SimStrategyKind::from_str_loose(&l.spec.strategy) == SimStrategyKind::AiCommittee)
    }

    pub fn ensure_ai_committee_lane(&mut self, capital_usd: f64, now_unix: u64) -> bool {
        if self.has_ai_committee_lane() || self.lanes.len() >= MAX_SIM_LANES {
            return false;
        }
        let cap = capital_usd.clamp(10.0, 100_000.0);
        self.add_lane("ai_committee", "BTC", cap, 2, false, None, SimGridPlacementMode::Inherit, now_unix)
            .is_ok()
    }

    pub fn get_lane_spec(&self, lane_id: &str) -> Option<SimLaneSpec> {
        self.lanes
            .iter()
            .find(|l| l.spec.id == lane_id)
            .map(|l| l.spec.clone())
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
        grid_placement: SimGridPlacementMode,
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
                | SimStrategyKind::AiCommittee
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
            grid_placement: if kind.supports_grid_placement() { grid_placement } else { SimGridPlacementMode::Inherit },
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
            "ai_committee",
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
                    | SimStrategyKind::AiCommittee
            ) {
                let exists = self
                    .lanes
                    .iter()
                    .any(|l| SimStrategyKind::from_str_loose(&l.spec.strategy) == kind);
                if !exists && self.lanes.len() < MAX_SIM_LANES {
                    self.add_lane(strat, "BTC", capital_usd, leverage, false, None, SimGridPlacementMode::Inherit, now_unix)?;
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
                        SimGridPlacementMode::Inherit,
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
        grid_placement: Option<SimGridPlacementMode>,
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
                    | SimStrategyKind::AiCommittee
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
        if !kind.supports_grid_placement() {
            lane.spec.grid_placement = SimGridPlacementMode::Inherit;
        } else if let Some(placement) = grid_placement {
            lane.spec.grid_placement = placement;
        }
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
            if lane.spec.strategy == SimStrategyKind::AutoPredict.id()
                || lane.spec.strategy == SimStrategyKind::AiCommittee.id()
            {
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
            if matches!(
                kind,
                SimStrategyKind::AutoPredict | SimStrategyKind::AiCommittee
            ) && MONITORED_HL_COINS.iter().any(|c| c.eq_ignore_ascii_case(coin))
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
        ai_signal: Option<&AiCommitteeSimSignal>,
        grid_advice: &HashMap<String, GridAdvice>,
        live_grid_placement: Option<GridPlacementMode>,
    ) -> bool {
        let mut changed = false;
        let mut shield_cache: HashMap<String, (bool, bool)> = HashMap::new();

        for lane in &mut self.lanes {
            let sym = lane.spec.symbol.clone();
            let cap = lane.spec.capital_usd;
            let lev = lane.spec.leverage;
            let shields_on = lane.spec.shields_enabled;
            let placement = lane.spec.grid_placement;
            let grid_advice = SimGridAdvice {
                ranges: live_grid_placement.filter(|mode| placement.uses_ai(*mode)).map(|_| grid_advice),
                required: live_grid_placement.is_some() && placement == SimGridPlacementMode::Ai,
            };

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
                        if g.lower_usd.is_none() && grid_advice.waiting_for(&sym) {
                            g.note = "AIの配置案を待機中".to_string();
                            continue;
                        }
                        let c1h = mn_candles.get(&sym).map(|v| v.as_slice());
                        if g.on_price(mkt.mid_px, cap, lev, crash_p, squeeze_p, c1h, strategy_params, grid_advice.for_coin(&sym)) {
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
                        if m.bid_px.is_none() && m.ask_px.is_none() && m.acc.qty == 0.0 && grid_advice.waiting_for(&sym) {
                            m.note = "AIの気配案を待機中".to_string();
                            continue;
                        }
                        if m.on_price(mkt.mid_px, lev, vol_1m, mom_10m, crash_p, squeeze_p, grid_advice.for_coin(&sym)) {
                            changed = true;
                        }
                    }
                }
                SimLaneEngine::MarketNeutral(mn) => {
                    if mn.on_tick(now_unix, lev, markets, mn_candles, strategy_params, grid_advice) {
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
                    if ap.on_tick(now_unix, lev, markets, mn_candles, strategy_params, grid_advice) {
                        changed = true;
                    }
                }
                SimLaneEngine::AiCommittee(ai) => {
                    if ai.on_tick(now_unix, lev, markets, mn_candles, strategy_params, ai_signal, grid_advice) {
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
