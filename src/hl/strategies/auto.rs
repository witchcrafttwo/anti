use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{HlStrategyMode, MONITORED_HL_COINS},
};

use super::{
    directional::resolve_pair_alt_coin,
    params::{clamp_finite, HlStrategyParams},
    regime::select_atr_grid_preset,
};

// =========================================================================
// Feature 4: Simulator-Backed Auto-Best Strategy Selector (Meta-Selector)
// =========================================================================

pub const DEFAULT_AUTO_BEST_ALLOWED_STRATEGIES: &[&str] = &[
    "grid_std",
    "grid_wide",
    "grid_tight",
    "directional_grid",
    "auto_predict",
    "bb_reversion",
];

pub const ALL_AUTO_BEST_STRATEGIES: &[&str] = &[
    "grid_std",
    "grid_wide",
    "grid_tight",
    "directional_grid",
    "auto_predict",
    "bb_reversion",
    "market_neutral",
    "short_term_reversal",
    "cash_carry",
    "mm_std",
    "mm_defensive",
    "macro_trend",
    "trend",
    "wick_catcher",
    "dip_buyer",
    "pair_trade",
    "funding",
];

pub fn default_auto_best_allowed_strategies() -> Vec<String> {
    DEFAULT_AUTO_BEST_ALLOWED_STRATEGIES
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoBestConfig {
    /// When false (default), evaluates and displays the best candidate in recommend-only mode without switching.
    pub enabled: bool,
    /// Minimum simulator lane runtime (hours) before a lane qualifies as a candidate.
    pub min_elapsed_hours: u64,
    /// Minimum fills / rebalances before a lane qualifies (filters out lucky single-tick flukes).
    pub min_fills: u64,
    /// Required risk-adjusted score advantage (%) over the current live strategy before auto-switching.
    pub min_score_advantage_pct: f64,
    /// Minimum hold duration (hours) after an auto-switch before switching again.
    pub cooldown_hours: u64,
    /// Drawdown penalty weight in `score = pnl_pct - dd_penalty_weight * max_drawdown_pct`.
    pub dd_penalty_weight: f64,
    /// Require positive PnL (%) for a candidate to be eligible.
    pub require_positive_pnl: bool,
    /// Hard safety cap on leverage applied when auto-switching (1..=3).
    pub max_leverage: u32,
    /// Whitelist of simulator strategy IDs eligible as Auto-Best switch targets.
    #[serde(default = "default_auto_best_allowed_strategies")]
    pub allowed_strategies: Vec<String>,
}

impl Default for AutoBestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_elapsed_hours: 48,
            min_fills: 10,
            min_score_advantage_pct: 1.5,
            cooldown_hours: 12,
            dd_penalty_weight: 0.5,
            require_positive_pnl: true,
            max_leverage: 2,
            allowed_strategies: default_auto_best_allowed_strategies(),
        }
    }
}

impl AutoBestConfig {
    pub fn sanitize(&mut self) {
        let d = Self::default();
        self.min_elapsed_hours = self.min_elapsed_hours.clamp(1, 336);
        self.min_fills = self.min_fills.clamp(1, 200);
        self.min_score_advantage_pct =
            clamp_finite(self.min_score_advantage_pct, 0.3, 10.0, d.min_score_advantage_pct);
        self.cooldown_hours = self.cooldown_hours.clamp(1, 72);
        self.dd_penalty_weight =
            clamp_finite(self.dd_penalty_weight, 0.0, 2.0, d.dd_penalty_weight);
        self.max_leverage = self.max_leverage.clamp(1, 3);
        let mut normalized = Vec::new();
        for raw in &self.allowed_strategies {
            let s = raw.trim().to_ascii_lowercase();
            if ALL_AUTO_BEST_STRATEGIES.contains(&s.as_str()) && !normalized.contains(&s) {
                normalized.push(s);
            }
        }
        self.allowed_strategies = normalized;
    }

    pub fn is_strategy_allowed(&self, sim_strategy: &str) -> bool {
        let norm = sim_strategy.trim().to_ascii_lowercase();
        self.allowed_strategies.iter().any(|s| s == &norm)
    }
}

#[derive(Debug, Clone)]
pub struct AutoBestLaneInput {
    pub lane_id: String,
    pub display_name: String,
    pub sim_strategy: String,
    pub sim_symbol: String,
    pub pnl_pct: f64,
    pub max_drawdown_pct: f64,
    pub fills_count: u64,
    pub elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoBestCandidate {
    pub lane_id: String,
    pub display_name: String,
    pub sim_strategy: String,
    pub strategy_mode: String,
    pub preset_id: String,
    pub symbol: String,
    pub pnl_pct: f64,
    pub max_drawdown_pct: f64,
    pub score: f64,
    pub fills_count: u64,
    pub elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct AutoBestEval {
    pub best_candidate: Option<AutoBestCandidate>,
    pub current_score: Option<f64>,
    pub qualified_count: usize,
    pub is_same_as_current: bool,
    pub cooldown_remaining_secs: u64,
    pub should_switch: bool,
    pub reason: String,
}

impl AutoBestEval {
    pub(crate) fn disabled() -> Self {
        Self {
            reason: "自動ベストはOFFです".to_string(),
            ..Self::default()
        }
    }
}

/// Maps a simulator strategy + display symbol to live `(strategy_mode_id, preset_id, symbol)`.
pub fn map_sim_strategy_to_live(
    sim_strategy: &str,
    sim_symbol: &str,
) -> (&'static str, &'static str, String) {
    let base_sym = sim_symbol
        .split('/')
        .next()
        .unwrap_or(sim_symbol)
        .trim()
        .to_ascii_uppercase();
    let norm_sym = if sim_strategy == "market_neutral"
        || sim_strategy == "short_term_reversal"
        || sim_strategy == "auto_predict"
        || sim_strategy == "ai_committee"
        || base_sym.is_empty()
        || base_sym == "12銘柄"
        || base_sym == "7銘柄"
        || base_sym == "7銘柄(AI)"
    {
        "BTC".to_string()
    } else {
        base_sym
    };
    match sim_strategy {
        "market_neutral" => ("market_neutral", "mn_24h", "BTC".to_string()),
        "short_term_reversal" => ("short_term_reversal", "rev_24h", "BTC".to_string()),
        "auto_predict" => ("auto_predict", "grid_std", "BTC".to_string()),
        "ai_committee" => ("ai_committee", "grid_std", "BTC".to_string()),
        "grid_tight" => ("grid", "grid_tight", norm_sym),
        "grid_std" => ("grid", "grid_std", norm_sym),
        "grid_wide" => ("grid", "grid_wide", norm_sym),
        "directional_grid" => ("directional_grid", "grid_std", norm_sym),
        "mm_std" => ("mm", "mm_std", norm_sym),
        "mm_defensive" => ("mm", "mm_defensive", norm_sym),
        "macro_trend" => ("macro_trend", "grid_std", norm_sym),
        "trend" => ("trend", "grid_std", norm_sym),
        "wick_catcher" => ("wick_catcher", "grid_std", norm_sym),
        "dip_buyer" => ("dip_buyer", "grid_std", norm_sym),
        "bb_reversion" => ("bb_reversion", "grid_std", norm_sym),
        "pair_trade" => ("pair_trade", "grid_std", norm_sym),
        "funding" => ("funding", "grid_std", norm_sym),
        "cash_carry" => ("cash_carry", "cc_std", norm_sym),
        _ => ("grid", "grid_std", norm_sym),
    }
}

fn live_matches_candidate(
    cur_mode: HlStrategyMode,
    cur_preset: &str,
    cur_symbol: &str,
    cand_mode: &str,
    cand_preset: &str,
    cand_symbol: &str,
) -> bool {
    if cur_mode.id() != cand_mode {
        return false;
    }
    match cur_mode {
        HlStrategyMode::MarketNeutral
        | HlStrategyMode::ShortTermReversal
        | HlStrategyMode::AutoPredict
        | HlStrategyMode::AiCommittee => true,
        HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid | HlStrategyMode::DynamicMm => {
            cur_preset == cand_preset && cur_symbol.eq_ignore_ascii_case(cand_symbol)
        }
        HlStrategyMode::PairTrade => {
            resolve_pair_alt_coin(cur_symbol).eq_ignore_ascii_case(resolve_pair_alt_coin(cand_symbol))
        }
        _ => cur_symbol.eq_ignore_ascii_case(cand_symbol),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_auto_best(
    cfg: &AutoBestConfig,
    lanes: &[AutoBestLaneInput],
    cur_mode: HlStrategyMode,
    cur_preset: &str,
    cur_symbol: &str,
    now_unix: u64,
    last_switch_unix: u64,
) -> AutoBestEval {
    if !cfg.enabled {
        return AutoBestEval::disabled();
    }

    let min_secs = cfg.min_elapsed_hours.saturating_mul(3600);
    let cd_secs = cfg.cooldown_hours.saturating_mul(3600);
    let cooldown_remaining_secs = if last_switch_unix > 0 {
        cd_secs.saturating_sub(now_unix.saturating_sub(last_switch_unix))
    } else {
        0
    };

    let mut current_score: Option<f64> = None;
    let mut qualified: Vec<AutoBestCandidate> = Vec::new();

    for lane in lanes {
        if !lane.pnl_pct.is_finite() || !lane.max_drawdown_pct.is_finite() {
            continue;
        }
        let (mode_id, preset_id, sym) =
            map_sim_strategy_to_live(&lane.sim_strategy, &lane.sim_symbol);
        let score = lane.pnl_pct - cfg.dd_penalty_weight * lane.max_drawdown_pct.max(0.0);

        if live_matches_candidate(cur_mode, cur_preset, cur_symbol, mode_id, preset_id, &sym) {
            current_score = Some(match current_score {
                Some(prev) => prev.max(score),
                None => score,
            });
        }

        if !cfg.is_strategy_allowed(&lane.sim_strategy) {
            continue;
        }
        if lane.elapsed_secs < min_secs || lane.fills_count < cfg.min_fills {
            continue;
        }
        if cfg.require_positive_pnl && lane.pnl_pct <= 0.0 {
            continue;
        }

        qualified.push(AutoBestCandidate {
            lane_id: lane.lane_id.clone(),
            display_name: lane.display_name.clone(),
            sim_strategy: lane.sim_strategy.clone(),
            strategy_mode: mode_id.to_string(),
            preset_id: preset_id.to_string(),
            symbol: sym,
            pnl_pct: lane.pnl_pct,
            max_drawdown_pct: lane.max_drawdown_pct,
            score,
            fills_count: lane.fills_count,
            elapsed_secs: lane.elapsed_secs,
        });
    }

    qualified.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.pnl_pct
                    .partial_cmp(&a.pnl_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let qualified_count = qualified.len();
    let Some(best) = qualified.into_iter().next() else {
        let reason = if cfg.allowed_strategies.is_empty() {
            "許可戦略が未選択のため候補なし".to_string()
        } else {
            format!(
                "条件（許可{}種・稼働≥{}h・約定≥{}回{}）を満たす候補を計測中",
                cfg.allowed_strategies.len(),
                cfg.min_elapsed_hours,
                cfg.min_fills,
                if cfg.require_positive_pnl {
                    "・プラス圏"
                } else {
                    ""
                }
            )
        };
        return AutoBestEval {
            best_candidate: None,
            current_score,
            qualified_count: 0,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason,
        };
    };

    let is_same = live_matches_candidate(
        cur_mode,
        cur_preset,
        cur_symbol,
        &best.strategy_mode,
        &best.preset_id,
        &best.symbol,
    );
    if is_same {
        return AutoBestEval {
            best_candidate: Some(best.clone()),
            current_score,
            qualified_count,
            is_same_as_current: true,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "現在の運用がベスト1位を維持中 (スコア {:+.2} / 損益 {:+.2}%)",
                best.score, best.pnl_pct
            ),
        };
    }

    let base_cur = current_score.unwrap_or(0.0);
    let advantage = best.score - base_cur;
    if advantage < cfg.min_score_advantage_pct {
        return AutoBestEval {
            best_candidate: Some(best),
            current_score,
            qualified_count,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "1位とのスコア差 {:+.2}% < 乗換基準 +{:.1}%（現行維持）",
                advantage, cfg.min_score_advantage_pct
            ),
        };
    }

    if cooldown_remaining_secs > 0 {
        return AutoBestEval {
            best_candidate: Some(best),
            current_score,
            qualified_count,
            is_same_as_current: false,
            cooldown_remaining_secs,
            should_switch: false,
            reason: format!(
                "乗換候補あり（差 {:+.2}%）| 切替クールダウン残り {}h{:02}m",
                advantage,
                cooldown_remaining_secs / 3600,
                (cooldown_remaining_secs % 3600) / 60
            ),
        };
    }

    let reason = format!(
        "自動乗換条件達成: {} (スコア {:+.2} / 現行差 {:+.2}%)",
        best.display_name, best.score, advantage
    );

    AutoBestEval {
        best_candidate: Some(best),
        current_score,
        qualified_count,
        is_same_as_current: false,
        cooldown_remaining_secs: 0,
        should_switch: true,
        reason,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoPredictCoinScan {
    pub coin: String,
    pub mark_px: f64,
    pub macro_dir: String,
    pub er_12: f64,
    pub er_24: f64,
    pub atr_14_pct: f64,
    pub pos_20h_pct: f64,
    pub zigzag_24_pct: f64,
    pub ret_24h_pct: f64,
    pub signal: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoPredictTrendCandidate {
    pub coin: String,
    pub is_long: bool,
    pub score: f64,
    pub entry_px: f64,
    pub atr_14_pct: f64,
    pub sl_pct: f64,
    pub trail_pct: f64,
    pub er_12: f64,
    pub er_24: f64,
    pub ema_20: f64,
    pub ema_168: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoPredictGridCandidate {
    pub coin: String,
    pub grid_score: f64,
    pub zigzag_24_pct: f64,
    pub er_24: f64,
    pub mark_px: f64,
    pub atr_14_pct: f64,
    pub preset_id: String,
    pub half_pct: f64,
    pub rungs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutoPredictDirectionalGridCandidate {
    pub coin: String,
    pub is_long: bool,
    pub score: f64,
    pub zigzag_24_pct: f64,
    pub er_24: f64,
    pub ema_20: f64,
    pub ema_168: f64,
    pub mark_px: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoPredictAssessment {
    pub phase: String,
    pub phase_label: String,
    pub calm_hours: u32,
    pub calm_hours_required: u32,
    pub avg_er_24: f64,
    pub btc_calm: bool,
    pub best_trend: Option<AutoPredictTrendCandidate>,
    pub best_grid: Option<AutoPredictGridCandidate>,
    #[serde(default)]
    pub best_directional_grid: Option<AutoPredictDirectionalGridCandidate>,
    pub reason: String,
    pub coins: Vec<AutoPredictCoinScan>,
}

impl Default for AutoPredictAssessment {
    fn default() -> Self {
        Self {
            phase: "CASH_WAIT".to_string(),
            phase_label: "🛡️ 方向感待ち (現金待機)".to_string(),
            calm_hours: 0,
            calm_hours_required: 8,
            avg_er_24: 0.0,
            btc_calm: false,
            best_trend: None,
            best_grid: None,
            best_directional_grid: None,
            reason: "7銘柄の1h足データを取得中...".to_string(),
            coins: Vec::new(),
        }
    }
}

/// Computes vol-targeted effective leverage capped by `max_lev`.
pub fn auto_predict_effective_leverage(risk_pct: f64, sl_pct: f64, max_lev: u32) -> f64 {
    let cap = max_lev.max(1) as f64;
    (risk_pct / sl_pct.max(0.5)).clamp(0.6, cap)
}

/// Maps a coin's 1h `atr_14_pct` to CALM_GRID `(preset_id, half_pct, target_rungs)` using the regime ATR thresholds.
pub fn resolve_calm_grid_atr_spec(atr_14_pct: Option<f64>) -> (&'static str, f64, usize) {
    match select_atr_grid_preset(atr_14_pct, None) {
        "grid_tight" => ("grid_tight", 4.0, 8),
        "grid_wide" => ("grid_wide", 12.0, 10),
        _ => ("grid_std", 7.0, 10),
    }
}

pub(super) fn bar_er_and_path(completed: &[HlCandle], end_idx: usize, win: usize) -> Option<(f64, f64)> {
    if end_idx < win || end_idx >= completed.len() {
        return None;
    }
    let mut path = 0.0;
    for k in (end_idx - win + 1)..=end_idx {
        path += (completed[k].close - completed[k - 1].close).abs();
    }
    let net = (completed[end_idx].close - completed[end_idx - win].close).abs();
    let er = if path > 0.0 { net / path } else { 0.0 };
    Some((er, path))
}

fn bar_ret_pct(completed: &[HlCandle], end_idx: usize, lookback: usize) -> Option<f64> {
    if end_idx < lookback || end_idx >= completed.len() {
        return None;
    }
    let base = completed[end_idx - lookback].close;
    let cur = completed[end_idx].close;
    if base > 0.0 && cur > 0.0 {
        Some((cur - base) / base * 100.0)
    } else {
        None
    }
}

/// Computes 14-bar 1h ATR as a percentage of previous close over completed candles
/// (excluding the currently forming final candle).
pub fn compute_atr_14_pct(candles: &[HlCandle]) -> Option<f64> {
    if candles.len() < 16 {
        return None;
    }
    let completed = &candles[..candles.len() - 1];
    let mut atr_sum = 0.0;
    let mut atr_cnt = 0usize;
    for k in (completed.len() - 14)..completed.len() {
        let prev_c = completed[k - 1].close;
        if prev_c.is_finite() && prev_c > 0.0 {
            let c = &completed[k];
            let tr = (c.high - c.low)
                .max((c.high - prev_c).abs())
                .max((c.low - prev_c).abs());
            if tr.is_finite() {
                atr_sum += tr / prev_c * 100.0;
                atr_cnt += 1;
            }
        }
    }
    if atr_cnt > 0 {
        Some(atr_sum / atr_cnt as f64)
    } else {
        None
    }
}

/// Evaluates all 7 monitored coins to detect early trend breakouts aligned with 7d EMA168
/// or sustained calm market conditions suitable for conservative range grids.
pub fn evaluate_auto_predict(
    markets: &HashMap<String, HlAssetMarket>,
    candles_by_coin: &HashMap<String, Vec<HlCandle>>,
    params: &HlStrategyParams,
) -> AutoPredictAssessment {
    let mut p = params.clone();
    p.sanitize();

    let mut coins_out = Vec::with_capacity(MONITORED_HL_COINS.len());
    let mut best_trend: Option<AutoPredictTrendCandidate> = None;
    let mut best_grid: Option<AutoPredictGridCandidate> = None;
    let mut best_directional_grid: Option<AutoPredictDirectionalGridCandidate> = None;
    let mut er24_sum = 0.0;
    let mut er24_cnt = 0usize;

    let band = (p.dir_grid_ema_band_pct / 100.0).clamp(0.0, 0.05);
    let (btc_trend_dir, btc_no_rapid_move) = if let Some(btc_bars) =
        candles_by_coin.get("BTC").filter(|v| v.len() >= 175)
    {
        let btc_px = markets.get("BTC").map(|m| m.mark_px).unwrap_or(0.0);
        if btc_px > 0.0 && btc_px.is_finite() {
            let btc_comp = &btc_bars[..btc_bars.len() - 1];
            let b_idx = btc_comp.len() - 1;
            let mut b_ema20 = btc_comp[0].close;
            let mut b_ema168 = btc_comp[0].close;
            let a20 = 2.0 / 21.0;
            let a168 = 2.0 / 169.0;
            for c in &btc_comp[1..] {
                b_ema20 = c.close * a20 + b_ema20 * (1.0 - a20);
                b_ema168 = c.close * a168 + b_ema168 * (1.0 - a168);
            }
            let r1 = bar_ret_pct(btc_comp, b_idx, 1).unwrap_or(0.0);
            let live_1h = if btc_comp[b_idx].close > 0.0 {
                (btc_px - btc_comp[b_idx].close) / btc_comp[b_idx].close * 100.0
            } else {
                0.0
            };
            let live_4h = if b_idx >= 4 && btc_comp[b_idx - 4].close > 0.0 {
                (btc_px - btc_comp[b_idx - 4].close) / btc_comp[b_idx - 4].close * 100.0
            } else {
                0.0
            };
            let no_rapid = r1.abs() < 2.5 && live_1h.abs() < 2.5 && live_4h.abs() < 4.0;
            let tdir = if b_ema20 > b_ema168 && btc_px > b_ema168 * (1.0 + band) {
                Some(true)
            } else if b_ema20 < b_ema168 && btc_px < b_ema168 * (1.0 - band) {
                Some(false)
            } else {
                None
            };
            (tdir, no_rapid)
        } else {
            (None, false)
        }
    } else {
        (None, false)
    };

    for &coin in MONITORED_HL_COINS {
        let mark_px = markets.get(coin).map(|m| m.mark_px).unwrap_or(0.0);
        let Some(bars) = candles_by_coin.get(coin) else {
            coins_out.push(AutoPredictCoinScan {
                coin: coin.to_string(),
                mark_px,
                macro_dir: "N/A".to_string(),
                signal: "WAIT".to_string(),
                ..Default::default()
            });
            continue;
        };
        if mark_px <= 0.0 || bars.len() < 175 {
            coins_out.push(AutoPredictCoinScan {
                coin: coin.to_string(),
                mark_px,
                macro_dir: "N/A".to_string(),
                signal: "WAIT".to_string(),
                ..Default::default()
            });
            continue;
        }

        let completed = &bars[..bars.len() - 1];
        let last_idx = completed.len() - 1;
        let last_close = completed[last_idx].close;

        let alpha_20 = 2.0 / 21.0;
        let alpha_168 = 2.0 / 169.0;
        let mut ema_20 = completed[0].close;
        let mut ema_168 = completed[0].close;
        for c in &completed[1..] {
            ema_20 = c.close * alpha_20 + ema_20 * (1.0 - alpha_20);
            ema_168 = c.close * alpha_168 + ema_168 * (1.0 - alpha_168);
        }

        let mut hi_20h = f64::NEG_INFINITY;
        let mut lo_20h = f64::INFINITY;
        // Compare the newly closed 1h bar against the prior 20 completed bars to avoid wick-only fakeouts.
        for c in &completed[completed.len() - 21..completed.len() - 1] {
            if c.high > hi_20h {
                hi_20h = c.high;
            }
            if c.low < lo_20h {
                lo_20h = c.low;
            }
        }
        let pos_20h_pct = ((mark_px - lo_20h) / (hi_20h - lo_20h).max(1e-9) * 100.0)
            .clamp(-50.0, 150.0);

        let atr_14_pct = compute_atr_14_pct(bars).unwrap_or(0.0);

        let er_12 = bar_er_and_path(completed, last_idx, 12)
            .map(|(er, _)| er)
            .unwrap_or(0.0);
        let (er_24, path_24) = bar_er_and_path(completed, last_idx, 24).unwrap_or((0.0, 0.0));
        let zigzag_24_pct = if last_close > 0.0 {
            path_24 / last_close * 100.0
        } else {
            0.0
        };
        let ret_24h_pct = bar_ret_pct(completed, last_idx, 24).unwrap_or(0.0);

        er24_sum += er_24;
        er24_cnt += 1;

        let macro_dir = if mark_px >= ema_168 {
            "UP".to_string()
        } else {
            "DOWN".to_string()
        };

        let mut coin_signal = "WAIT".to_string();
        if atr_14_pct > 0.0 && er_12 >= p.auto_predict_min_er && ema_20 > 0.0 && ema_168 > 0.0 {
            let long_ext = (last_close - ema_20) / ema_20 * 100.0;
            let live_long_ext = (mark_px - ema_20) / ema_20 * 100.0;
            let short_ext = (ema_20 - last_close) / ema_20 * 100.0;
            let live_short_ext = (ema_20 - mark_px) / ema_20 * 100.0;
            let cand_dir = if last_close > hi_20h
                && mark_px > hi_20h
                && last_close > ema_20 * 1.002
                && ema_20 > ema_168
                && last_close > ema_168
                && mark_px > ema_168
                && long_ext <= 5.0
                && live_long_ext <= 5.5
            {
                Some((true, long_ext))
            } else if last_close < lo_20h
                && mark_px < lo_20h
                && last_close < ema_20 * 0.998
                && ema_20 < ema_168
                && last_close < ema_168
                && mark_px < ema_168
                && short_ext <= 5.0
                && live_short_ext <= 5.5
            {
                Some((false, short_ext))
            } else {
                None
            };

            if let Some((is_long, ext_pct)) = cand_dir {
                coin_signal = if is_long {
                    "LONG_BREAK".to_string()
                } else {
                    "SHORT_BREAK".to_string()
                };
                let score = er_24 * 2.0 + er_12 + 1.0 / (1.0 + ext_pct.max(0.0));
                let sl_pct = (atr_14_pct * p.auto_predict_sl_atr_mult).clamp(2.0, 4.5);
                let trail_pct = (atr_14_pct * p.auto_predict_trail_atr_mult).clamp(2.5, 6.5);
                if best_trend.as_ref().is_none_or(|b| score > b.score) {
                    best_trend = Some(AutoPredictTrendCandidate {
                        coin: coin.to_string(),
                        is_long,
                        score,
                        entry_px: mark_px,
                        atr_14_pct,
                        sl_pct,
                        trail_pct,
                        er_12,
                        er_24,
                        ema_20,
                        ema_168,
                    });
                }
            }
        }

        if coin_signal == "WAIT" && er_24 <= 0.25 && ret_24h_pct.abs() < 3.5 {
            coin_signal = "RANGE_OK".to_string();
            let grid_score = zigzag_24_pct * (1.0 - er_24);
            if best_grid.as_ref().is_none_or(|g| grid_score > g.grid_score) {
                let (preset_id, half_pct, rungs) =
                    resolve_calm_grid_atr_spec((atr_14_pct > 0.0).then_some(atr_14_pct));
                best_grid = Some(AutoPredictGridCandidate {
                    coin: coin.to_string(),
                    grid_score,
                    zigzag_24_pct,
                    er_24,
                    mark_px,
                    atr_14_pct,
                    preset_id: preset_id.to_string(),
                    half_pct,
                    rungs,
                });
            }
        }

        if coin_signal != "LONG_BREAK" && coin_signal != "SHORT_BREAK" && atr_14_pct > 0.0 && er_24 < 0.65 {
            let ret_1h = bar_ret_pct(completed, last_idx, 1).unwrap_or(0.0);
            let live_1h = if last_close > 0.0 {
                (mark_px - last_close) / last_close * 100.0
            } else {
                0.0
            };
            let live_4h = if last_idx >= 4 && completed[last_idx - 4].close > 0.0 {
                (mark_px - completed[last_idx - 4].close) / completed[last_idx - 4].close * 100.0
            } else {
                0.0
            };
            let coin_no_rapid_move =
                ret_1h.abs() < 2.5 && live_1h.abs() < 2.5 && live_4h.abs() < 4.0;
            if coin_no_rapid_move && btc_no_rapid_move {
                let coin_trend_dir = if ema_20 > ema_168 && mark_px > ema_168 * (1.0 + band) {
                    Some(true)
                } else if ema_20 < ema_168 && mark_px < ema_168 * (1.0 - band) {
                    Some(false)
                } else {
                    None
                };
                let dir_opt = if let Some(cdir) = coin_trend_dir {
                    Some((cdir, true))
                } else if let Some(bdir) = btc_trend_dir {
                    let same_side = (bdir && mark_px >= ema_168) || (!bdir && mark_px <= ema_168);
                    if same_side {
                        Some((bdir, false))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((is_long, own_aligned)) = dir_opt {
                    let bonus = if own_aligned { 1.15 } else { 0.85 };
                    let btc_agree = if btc_trend_dir == Some(is_long) { 1.10 } else { 1.0 };
                    let dir_score =
                        zigzag_24_pct.max(0.5) * (1.0 - er_24.min(0.65)) * bonus * btc_agree;
                    if best_directional_grid
                        .as_ref()
                        .is_none_or(|d| dir_score > d.score)
                    {
                        best_directional_grid = Some(AutoPredictDirectionalGridCandidate {
                            coin: coin.to_string(),
                            is_long,
                            score: dir_score,
                            zigzag_24_pct,
                            er_24,
                            ema_20,
                            ema_168,
                            mark_px,
                        });
                    }
                    if coin_signal == "WAIT" {
                        coin_signal = if is_long {
                            "DIR_GRID_L".to_string()
                        } else {
                            "DIR_GRID_S".to_string()
                        };
                    }
                }
            }
        }

        coins_out.push(AutoPredictCoinScan {
            coin: coin.to_string(),
            mark_px,
            macro_dir,
            er_12,
            er_24,
            atr_14_pct,
            pos_20h_pct,
            zigzag_24_pct,
            ret_24h_pct,
            signal: coin_signal,
        });
    }

    let avg_er_24 = if er24_cnt > 0 {
        er24_sum / er24_cnt as f64
    } else {
        0.0
    };

    let mut calm_hours = 0u32;
    let mut btc_calm = false;
    for offset in 0..48usize {
        let Some(btc_bars) = candles_by_coin.get("BTC").filter(|v| v.len() >= 175) else {
            break;
        };
        let btc_comp = &btc_bars[..btc_bars.len() - 1];
        if btc_comp.len() <= offset + 73 {
            break;
        }
        let b_idx = btc_comp.len() - 1 - offset;
        let b_r24 = bar_ret_pct(btc_comp, b_idx, 24).unwrap_or(99.0);
        let b_r72 = bar_ret_pct(btc_comp, b_idx, 72).unwrap_or(99.0);
        let b_er24 = bar_er_and_path(btc_comp, b_idx, 24)
            .map(|(er, _)| er)
            .unwrap_or(1.0);
        let btc_ok = b_r24.abs() < 3.0 && b_r72.abs() < 5.5 && b_er24 < 0.28;
        if offset == 0 {
            btc_calm = btc_ok;
        }
        if !btc_ok {
            break;
        }

        let mut s_er = 0.0;
        let mut c_er = 0usize;
        for &c in MONITORED_HL_COINS {
            if let Some(bars) = candles_by_coin.get(c).filter(|v| v.len() >= 175) {
                let comp = &bars[..bars.len() - 1];
                if comp.len() > offset + 24 {
                    if let Some((er, _)) = bar_er_and_path(comp, comp.len() - 1 - offset, 24) {
                        s_er += er;
                        c_er += 1;
                    }
                }
            }
        }
        if c_er >= 4 && (s_er / c_er as f64) < 0.26 {
            calm_hours += 1;
        } else {
            break;
        }
    }

    let (phase, phase_label, reason) = if let Some(ref bt) = best_trend {
        let dir_str = if bt.is_long { "ロング" } else { "ショート" };
        (
            "TREND_SIGNAL".to_string(),
            "🚀 トレンド初動検知".to_string(),
            format!(
                "{} {dir_str}確定ブレイク (1h終値 / ER12 {:.2} ≥ {:.2} / EMA20・168順行 / SL -{:.1}%・トレール -{:.1}%)",
                bt.coin, bt.er_12, p.auto_predict_min_er, bt.sl_pct, bt.trail_pct
            ),
        )
    } else if let Some(bg) = best_grid
        .as_ref()
        .filter(|_| p.auto_predict_allow_calm_grid && calm_hours >= p.auto_predict_calm_hours)
    {
        (
            "CALM_GRID".to_string(),
            "🔄 静穏レンジ (グリッド向き)".to_string(),
            format!(
                "市場全体静穏 ({calm_hours}/{}h・BTC平静) → {} {} (±{:.0}% / {}本 | ATR {:.2}% / 24h揺れ {:.1}% / ER24 {:.2})",
                p.auto_predict_calm_hours,
                bg.coin,
                bg.preset_id,
                bg.half_pct,
                bg.rungs,
                bg.atr_14_pct,
                bg.zigzag_24_pct,
                bg.er_24
            ),
        )
    } else if let Some(dg) = best_directional_grid
        .as_ref()
        .filter(|_| p.auto_predict_allow_directional_grid)
    {
        let dir_label = if dg.is_long {
            "ロング限定"
        } else {
            "ショート限定"
        };
        (
            "DIRECTIONAL_GRID".to_string(),
            "🧭 方向限定グリッド (EMA168順方向)".to_string(),
            format!(
                "7d順方向一致・急変なし → {} {dir_label} ±7% (24h揺れ {:.1}% / ER24 {:.2})",
                dg.coin, dg.zigzag_24_pct, dg.er_24
            ),
        )
    } else {
        let grid_hint = best_grid
            .as_ref()
            .map(|g| format!(" | レンジ候補: {}", g.coin))
            .unwrap_or_default();
        let dir_hint = best_directional_grid
            .as_ref()
            .map(|d| format!(" | 方向候補: {}", d.coin))
            .unwrap_or_default();
        (
            "CASH_WAIT".to_string(),
            "🛡️ 方向感待ち (現金待機)".to_string(),
            format!(
                "明確な7d順行ブレイク待ち (平均ER24 {:.2} / 静穏 {calm_hours}/{}h{grid_hint}{dir_hint})",
                avg_er_24, p.auto_predict_calm_hours
            ),
        )
    };

    AutoPredictAssessment {
        phase,
        phase_label,
        calm_hours,
        calm_hours_required: p.auto_predict_calm_hours,
        avg_er_24,
        btc_calm,
        best_trend,
        best_grid,
        best_directional_grid,
        reason,
        coins: coins_out,
    }
}
