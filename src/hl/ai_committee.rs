use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::warn;

use crate::{
    ai_activity::{AiEventKind, AiRunLog},
    config::MONITORED_HL_COINS,
};

mod gemini_stream;

pub const GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const AI_ALLOWED_PLANS: &[&str] = &[
    "grid_std",
    "grid_wide",
    "grid_tight",
    "directional_grid",
    "bb_reversion",
    "auto_predict",
    "cash_wait",
];
pub const AI_SWITCH_COOLDOWN_SECS: u64 = 4 * 3600;
pub const AI_MAX_DAILY_SWITCHES: u32 = 2;
pub const AI_MAX_LEVERAGE: u32 = 2;
pub const AI_DD_OFFENSIVE_BLOCK_RATIO: f64 = 0.60;
pub const AI_CALIBRATION_MIN_SAMPLES: u64 = 20;
pub const AI_MIN_CALIBRATED_CONFIDENCE: f64 = 65.0;
pub const GEMINI_DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const GEMINI_RETRY_DELAYS_MS: &[u64] = &[2_000, 5_000];
pub const GEMINI_FALLBACK_RETRY_DELAYS_MS: &[u64] = &[2_000];
pub const AI_TRANSIENT_RETRY_INTERVAL_SECS: u64 = 15 * 60;
pub const AI_MIN_DEBATE_INTERVAL_SECS: u64 = 5 * 60;
pub const AI_MAX_DEBATE_INTERVAL_SECS: u64 = 7 * 24 * 3600;
pub const MAX_RECENT_LOCAL_OUTCOMES: usize = 200;
pub const MAX_RECENT_RUN_BRIEFS: usize = 8;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AiThinkingLevel {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    Xhigh,
}

impl AiThinkingLevel {
    pub fn parse_str(input: &str) -> Result<Self, String> {
        match input.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "default" => Ok(Self::Auto),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "max" => Ok(Self::Xhigh),
            other => Err(format!(
                "思考深度 '{other}' は無効です（auto / low / medium / high / xhigh から選択してください）。"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    pub fn gemini_level(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Low => Some("LOW"),
            Self::Medium => Some("MEDIUM"),
            Self::High => Some("HIGH"),
            Self::Xhigh => Some("XHIGH"),
        }
    }

    pub fn legacy_budget(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Low => Some(1024),
            Self::Medium => Some(8192),
            Self::High | Self::Xhigh => Some(24576),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AiCommitteeThinking {
    pub analyst: AiThinkingLevel,
    pub bull: AiThinkingLevel,
    pub bear: AiThinkingLevel,
    pub judge: AiThinkingLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AiCommitteeModels {
    pub analyst: String,
    pub bull: String,
    pub bear: String,
    pub judge: String,
    #[serde(default)]
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiCommitteeSettings {
    pub models: AiCommitteeModels,
    #[serde(default)]
    pub thinking: AiCommitteeThinking,
    pub debate_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GridAiSettings {
    pub model: String,
    pub thinking: AiThinkingLevel,
}

impl GridAiSettings {
    pub fn from_judge(settings: &AiCommitteeSettings) -> Self {
        Self {
            model: settings.models.judge.clone(),
            thinking: settings.thinking.judge,
        }
    }

    pub fn validated(mut self) -> Result<Self, String> {
        self.model = gemini_model_id(&self.model)
            .ok_or_else(|| "配置AIの Gemini モデル ID を確認してください。".to_string())?
            .to_string();
        Ok(self)
    }
}

fn gemini_model_id(input: &str) -> Option<&str> {
    let input = input.trim();
    let id = input.strip_prefix("models/").unwrap_or(input);
    (id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
    .then_some(id)
}

impl AiCommitteeSettings {
    pub fn validated(mut self) -> Result<Self, String> {
        if !(AI_MIN_DEBATE_INTERVAL_SECS..=AI_MAX_DEBATE_INTERVAL_SECS)
            .contains(&self.debate_interval_secs)
        {
            return Err("議論間隔は5分から7日までの範囲で指定してください。".to_string());
        }
        for (label, value) in [
            ("現状分析", &mut self.models.analyst),
            ("強気", &mut self.models.bull),
            ("弱気", &mut self.models.bear),
            ("裁定", &mut self.models.judge),
        ] {
            *value = gemini_model_id(value)
                .ok_or_else(|| format!("{label}の Gemini モデル ID を確認してください。"))?
                .to_string();
        }
        self.models.fallback = self
            .models
            .fallback
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("none"))
            .map(|model| {
                gemini_model_id(model)
                    .map(str::to_owned)
                    .ok_or_else(|| "代替の Gemini モデル ID を確認してください。".to_string())
            })
            .transpose()?;
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiCoinMetric {
    pub coin: String,
    pub mark_px: f64,
    pub chg_1h_pct: f64,
    pub chg_4h_pct: f64,
    pub chg_24h_pct: f64,
    pub chg_7d_pct: f64,
    pub atr_14_pct: f64,
    pub er_12: f64,
    pub er_24: f64,
    pub funding_apr_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiNewsHeadline {
    pub title: String,
    pub source: String,
    pub published_jst: String,
    pub is_high_impact: bool,
    pub coins: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiPositionBrief {
    pub coin: String,
    pub szi: f64,
    pub entry_px: f64,
    pub mark_px: f64,
    pub unrealized_pnl_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiAccountSnapshot {
    pub account_value_usd: f64,
    pub withdrawable_usd: f64,
    pub total_margin_used_usd: f64,
    pub drawdown_pct: f64,
    pub stop_loss_pct: f64,
    pub daily_realized_pnl_usd: f64,
    pub positions: Vec<AiPositionBrief>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiSimLaneBrief {
    pub lane_id: String,
    pub strategy: String,
    pub symbol: String,
    pub pnl_pct: f64,
    pub max_drawdown_pct: f64,
    pub fills_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiMarketContextPack {
    pub timestamp_unix: u64,
    pub regime_id: String,
    pub regime_label: String,
    pub current_sub_plan: String,
    pub current_symbol: String,
    pub fear_greed_value: Option<u32>,
    pub fear_greed_label: Option<String>,
    pub coins: Vec<AiCoinMetric>,
    pub news_headlines: Vec<AiNewsHeadline>,
    pub account: AiAccountSnapshot,
    pub sim_top_lanes: Vec<AiSimLaneBrief>,
    pub recent_outcomes_summary: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AnalystOutput {
    pub market_summary: String,
    pub dominant_regime: String,
    pub key_catalysts: Vec<String>,
    pub favored_coins: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BullOutput {
    pub recommended_plan: String,
    pub target_symbol: String,
    pub thesis: String,
    pub expected_edge: String,
    pub catalysts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BearOutput {
    pub severity: String,
    pub major_risks: Vec<String>,
    pub funding_and_news_concerns: String,
    pub recommended_caution: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BullRebuttalVerdict {
    GoSmaller,
    NoGo,
}

impl BullRebuttalVerdict {
    fn label(self) -> &'static str {
        match self {
            Self::GoSmaller => "予算縮小案",
            Self::NoGo => "見送り",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BullRebuttal {
    pub verdict: BullRebuttalVerdict,
    pub risk: String,
    pub rationale: String,
    pub invalidation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JudgeOutput {
    pub verdict: String,
    pub target_plan: String,
    pub target_symbol: String,
    pub confidence: u8,
    pub thesis: String,
    pub invalidation: String,
    pub counterparty_risk: String,
    pub unpaid_risks: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GeminiUsage {
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl GeminiUsage {
    pub fn add(&mut self, other: &Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.estimated_cost_usd += other.estimated_cost_usd;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AiCalibrationStats {
    pub resolved_count: u64,
    pub resolved_4h_count: u64,
    pub resolved_24h_count: u64,
    pub hit_count: u64,
    pub hit_rate_pct: f64,
    pub mean_confidence_pct: f64,
    pub brier_score: Option<f64>,
    pub calibration_factor: f64,
}

impl Default for AiCalibrationStats {
    fn default() -> Self {
        Self {
            resolved_count: 0,
            resolved_4h_count: 0,
            resolved_24h_count: 0,
            hit_count: 0,
            hit_rate_pct: 0.0,
            mean_confidence_pct: 0.0,
            brier_score: None,
            calibration_factor: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HardGuardInput {
    pub current_sub_plan: String,
    pub current_symbol: String,
    pub user_leverage: u32,
    pub user_budget_usd: f64,
    pub current_dd_pct: f64,
    pub stop_loss_pct: f64,
    pub elapsed_since_last_switch_secs: Option<u64>,
    pub daily_switches_used: u32,
    pub calibration: AiCalibrationStats,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HardGuardDecision {
    pub final_verdict: String,
    pub adopted_plan: String,
    pub adopted_symbol: String,
    pub effective_leverage: u32,
    pub budget_scale: f64,
    pub raw_confidence: u8,
    pub calibrated_confidence: f64,
    pub rejected_or_downgraded: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiCommitteeRunSummary {
    pub run_unix: u64,
    pub models: AiCommitteeModels,
    #[serde(default)]
    pub thinking: AiCommitteeThinking,
    pub analyst: AnalystOutput,
    pub bull: BullOutput,
    pub bear: BearOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bull_rebuttal: Option<BullRebuttal>,
    pub judge: JudgeOutput,
    pub guard: HardGuardDecision,
    pub usage: GeminiUsage,
    pub auto_executed: bool,
    pub execution_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiCommitteeRunBrief {
    pub run_unix: u64,
    pub judge_verdict: String,
    pub final_verdict: String,
    pub adopted_plan: String,
    pub adopted_symbol: String,
    pub raw_confidence: u8,
    pub calibrated_confidence: f64,
    pub executed: bool,
    pub estimated_cost_usd: f64,
    pub guard_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LocalAiOutcomeRecord {
    pub run_unix: u64,
    pub target_plan: String,
    pub target_symbol: String,
    pub verdict: String,
    pub raw_confidence: u8,
    pub entry_equity_usd: f64,
    pub entry_symbol_px: f64,
    pub hit_4h: Option<bool>,
    pub hit_24h: Option<bool>,
    pub brier_score: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AiCommitteeTelemetry {
    pub enabled: bool,
    pub debate_enabled: bool,
    pub gemini_configured: bool,
    pub auto_execute: bool,
    pub debate_in_progress: bool,
    pub active_sub_plan: String,
    pub active_symbol: String,
    pub budget_scale: f64,
    pub pending_switch_plan: Option<String>,
    pub debate_interval_secs: u64,
    pub settings_overridden: bool,
    pub next_debate_in_secs: Option<u64>,
    pub last_run_unix: u64,
    pub total_runs: u64,
    pub daily_switches_used: u32,
    pub max_daily_switches: u32,
    pub total_estimated_cost_usd: f64,
    pub last_error: Option<String>,
    pub last_error_unix: u64,
    pub models: AiCommitteeModels,
    #[serde(default)]
    pub thinking: AiCommitteeThinking,
    pub pg_configured: bool,
    pub pg_connected: bool,
    pub pg_last_error: Option<String>,
    pub pg_dropped_events: u64,
    pub calibration: AiCalibrationStats,
    pub latest_run: Option<AiCommitteeRunSummary>,
    pub recent_runs: Vec<AiCommitteeRunBrief>,
}

#[derive(Debug, Clone)]
pub struct AiCommitteeSuccessOutcome {
    pub run_unix: u64,
    pub requested_models: AiCommitteeModels,
    pub requested_thinking: AiCommitteeThinking,
    pub started_for_auto_execution: bool,
    pub models: AiCommitteeModels,
    pub thinking: AiCommitteeThinking,
    pub fallback_notes: Vec<String>,
    pub input_summary_json: Value,
    pub analyst: AnalystOutput,
    pub bull: BullOutput,
    pub bear: BearOutput,
    pub bull_rebuttal: Option<BullRebuttal>,
    pub judge: JudgeOutput,
    pub usage: GeminiUsage,
    pub entry_equity_usd: f64,
    pub entry_symbol_px: f64,
    pub fear_greed_value: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct AiCommitteeDebateResult {
    pub analyst: AnalystOutput,
    pub bull: BullOutput,
    pub bear: BearOutput,
    pub bull_rebuttal: Option<BullRebuttal>,
    pub judge: JudgeOutput,
    pub used_models: AiCommitteeModels,
    pub used_thinking: AiCommitteeThinking,
    pub fallback_notes: Vec<String>,
    pub usage: GeminiUsage,
}

#[derive(Debug, Clone)]
pub enum AiCommitteeRunOutcome {
    Success(Box<AiCommitteeSuccessOutcome>),
    Failed {
        at_unix: u64,
        message: String,
        is_rate_limited: bool,
        is_transient_server_error: bool,
    },
}

pub type AiCommitteeJobResult = (u64, AiCommitteeRunOutcome);

#[derive(Debug)]
pub enum GeminiCallError {
    RateLimited(String),
    ServerError(String),
    ParseError(String),
    Transport(String),
}

impl std::fmt::Display for GeminiCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited(s) => write!(f, "Gemini 429 レート制限: {s}"),
            Self::ServerError(s) => write!(f, "Gemini サーバーエラー (5xx): {s}"),
            Self::ParseError(s) => write!(f, "Gemini JSON 解析失敗: {s}"),
            Self::Transport(s) => write!(f, "Gemini 通信エラー: {s}"),
        }
    }
}

/// Estimates USD cost for one Gemini API call from prompt and output token counts.
pub fn estimate_gemini_cost_usd(model: &str, prompt_tokens: u64, output_tokens: u64) -> f64 {
    let lc = model.trim().to_ascii_lowercase();
    let (in_per_m, out_per_m) = if lc.contains("carbon") || lc.contains("ultra") {
        (2.50, 10.00)
    } else if lc.contains("neon") || lc.contains("pro") {
        (1.25, 5.00)
    } else if lc.contains("hydrogen") {
        (0.30, 1.20)
    } else {
        // flash / lite tier
        (0.15, 0.60)
    };
    (prompt_tokens as f64 / 1_000_000.0) * in_per_m
        + (output_tokens as f64 / 1_000_000.0) * out_per_m
}

/// Computes calibrated confidence when at least 20 resolved outcomes exist (`Keep Score`).
pub fn calibrate_confidence(raw_confidence: u8, stats: &AiCalibrationStats) -> f64 {
    let raw = (raw_confidence.min(100)) as f64;
    if stats.resolved_count >= AI_CALIBRATION_MIN_SAMPLES
        && stats.mean_confidence_pct.is_finite()
        && stats.mean_confidence_pct > 1e-6
        && stats.hit_rate_pct.is_finite()
    {
        let factor = (stats.hit_rate_pct / stats.mean_confidence_pct).clamp(0.0, 1.0);
        (raw * factor).clamp(0.0, 100.0)
    } else {
        raw
    }
}

/// Computes individual Brier score `((confidence / 100) - actual_hit)^2` in `[0.0, 1.0]`.
pub fn compute_brier_score(raw_confidence: u8, hit: bool) -> f64 {
    let p = (raw_confidence.min(100) as f64) / 100.0;
    let y = if hit { 1.0 } else { 0.0 };
    (p - y).powi(2)
}

/// Evaluates whether a past AI judgment succeeded over the 4h/24h observation window.
pub fn evaluate_outcome_hit(
    verdict: &str,
    target_plan: &str,
    entry_equity_usd: f64,
    equity_chg_pct: f64,
    symbol_chg_pct: f64,
) -> bool {
    let v = verdict.trim().to_ascii_uppercase();
    let plan = target_plan.trim().to_ascii_lowercase();
    if v == "NO_GO" {
        return equity_chg_pct >= -0.5;
    }
    if plan == "cash_wait" {
        return symbol_chg_pct <= 0.25 || equity_chg_pct >= -0.20;
    }
    if entry_equity_usd > 0.0 && equity_chg_pct.abs() > 1e-6 {
        return equity_chg_pct > 0.0;
    }
    // Dry-run or flat equity fallback: evaluate market stability vs planned strategy band
    match plan.as_str() {
        "grid_tight" => symbol_chg_pct.abs() <= 4.5,
        "grid_std" => symbol_chg_pct.abs() <= 7.5,
        "grid_wide" => symbol_chg_pct.abs() <= 12.5,
        "bb_reversion" => symbol_chg_pct.abs() <= 6.0,
        "directional_grid" | "auto_predict" => symbol_chg_pct >= -4.5,
        _ => false,
    }
}

/// Aggregates calibration statistics from in-memory outcome records (used when PostgreSQL is absent).
pub fn compute_local_calibration(records: &[LocalAiOutcomeRecord]) -> AiCalibrationStats {
    let mut resolved = 0u64;
    let mut resolved_4h = 0u64;
    let mut resolved_24h = 0u64;
    let mut hits = 0u64;
    let mut conf_sum = 0.0;
    let mut brier_sum = 0.0;
    let mut brier_cnt = 0u64;

    for r in records {
        if r.hit_4h.is_some() {
            resolved_4h += 1;
        }
        if r.hit_24h.is_some() {
            resolved_24h += 1;
        }
        let final_hit = r.hit_24h.or(r.hit_4h);
        if let Some(hit) = final_hit {
            resolved += 1;
            if hit {
                hits += 1;
            }
            conf_sum += (r.raw_confidence.min(100)) as f64;
            let b = r
                .brier_score
                .unwrap_or_else(|| compute_brier_score(r.raw_confidence, hit));
            brier_sum += b;
            brier_cnt += 1;
        }
    }

    if resolved == 0 {
        return AiCalibrationStats::default();
    }
    let hit_rate_pct = (hits as f64 / resolved as f64) * 100.0;
    let mean_confidence_pct = conf_sum / resolved as f64;
    let calibration_factor = if resolved >= AI_CALIBRATION_MIN_SAMPLES && mean_confidence_pct > 1e-6
    {
        (hit_rate_pct / mean_confidence_pct).clamp(0.0, 1.0)
    } else {
        1.0
    };

    AiCalibrationStats {
        resolved_count: resolved,
        resolved_4h_count: resolved_4h,
        resolved_24h_count: resolved_24h,
        hit_count: hits,
        hit_rate_pct,
        mean_confidence_pct,
        brier_score: (brier_cnt > 0).then_some(brier_sum / brier_cnt as f64),
        calibration_factor,
    }
}

/// Applies strict Rust-side fail-closed hard guards over the AI Judge verdict.
/// AI can suggest plans, never bypass risk caps, whitelists, cooldowns, or calibration gates.
pub fn apply_hard_guards(
    judge: &JudgeOutput,
    bear: &BearOutput,
    ctx: &HardGuardInput,
) -> HardGuardDecision {
    let mut reasons = Vec::new();
    let mut downgraded = false;

    let raw_conf = judge.confidence.min(100);
    let calibrated_conf = calibrate_confidence(raw_conf, &ctx.calibration);
    let effective_leverage = ctx.user_leverage.clamp(1, AI_MAX_LEVERAGE);
    let _user_budget_cap = ctx.user_budget_usd.max(10.0);

    let safe_cur_plan = if AI_ALLOWED_PLANS.contains(&ctx.current_sub_plan.as_str()) {
        ctx.current_sub_plan.clone()
    } else {
        "cash_wait".to_string()
    };
    let safe_cur_sym = if MONITORED_HL_COINS.contains(&ctx.current_symbol.as_str()) {
        ctx.current_symbol.clone()
    } else {
        "SOL".to_string()
    };

    let mut verdict = match judge.verdict.trim().to_ascii_uppercase().as_str() {
        "GO" => "GO".to_string(),
        "GO_SMALLER" => "GO_SMALLER".to_string(),
        _ => {
            if !judge.verdict.trim().eq_ignore_ascii_case("NO_GO") {
                reasons.push(format!("不明な verdict '{}' のため NO_GO", judge.verdict));
                downgraded = true;
            }
            "NO_GO".to_string()
        }
    };

    let plan = judge.target_plan.trim().to_ascii_lowercase();
    let mut symbol = judge.target_symbol.trim().to_ascii_uppercase();

    // 1. Whitelist enforcement
    if !AI_ALLOWED_PLANS.contains(&plan.as_str()) {
        reasons.push(format!(
            "ホワイトリスト外プラン '{}' を拒否 (許可7種のみ)",
            judge.target_plan
        ));
        verdict = "NO_GO".to_string();
        downgraded = true;
    }

    if plan == "cash_wait" {
        if !MONITORED_HL_COINS.contains(&symbol.as_str()) {
            symbol = safe_cur_sym.clone();
        }
    } else if !MONITORED_HL_COINS.contains(&symbol.as_str()) {
        reasons.push(format!(
            "非対応銘柄 '{}' を拒否 (監視7銘柄のみ)",
            judge.target_symbol
        ));
        verdict = "NO_GO".to_string();
        downgraded = true;
    }

    // 2. Non-empty thesis / invalidation / counterparty_risk (anti-rubber-stamp)
    if verdict != "NO_GO"
        && (judge.thesis.trim().is_empty()
            || judge.invalidation.trim().is_empty()
            || judge.counterparty_risk.trim().is_empty())
    {
        reasons.push("thesis / invalidation / counterparty_risk が空のため NO_GO".to_string());
        verdict = "NO_GO".to_string();
        downgraded = true;
    }

    // 3. Bear critical / high risk negligence gate
    let bear_sev = bear.severity.trim().to_ascii_uppercase();
    if verdict != "NO_GO" && plan != "cash_wait" && !bear.major_risks.is_empty() {
        if bear_sev == "CRITICAL" {
            if judge.unpaid_risks.is_empty() || judge.counterparty_risk.trim().chars().count() < 15
            {
                reasons.push(
                    "Bear の CRITICAL 警告に対する未計上リスク説明不足のため NO_GO".to_string(),
                );
                verdict = "NO_GO".to_string();
                downgraded = true;
            } else if verdict == "GO" {
                reasons.push("Bear CRITICAL 警告のため GO_SMALLER (予算0.5x) へ格下げ".to_string());
                verdict = "GO_SMALLER".to_string();
                downgraded = true;
            }
        } else if bear_sev == "HIGH" && judge.unpaid_risks.is_empty() && verdict == "GO" {
            reasons.push(
                "Bear HIGH 警告に対し unpaid_risks 未明記のため GO_SMALLER へ格下げ".to_string(),
            );
            verdict = "GO_SMALLER".to_string();
            downgraded = true;
        }
    }

    // 4. Calibrated confidence floor (< 65 fails closed)
    if verdict != "NO_GO" && calibrated_conf < AI_MIN_CALIBRATED_CONFIDENCE {
        if plan == "cash_wait" && calibrated_conf >= 55.0 {
            if verdict == "GO" {
                reasons.push(format!(
                    "校正後確信度 {calibrated_conf:.1} < 65 のため cash_wait を GO_SMALLER へ格下げ"
                ));
                verdict = "GO_SMALLER".to_string();
                downgraded = true;
            }
        } else {
            reasons.push(format!(
                "校正後確信度 {calibrated_conf:.1} < {AI_MIN_CALIBRATED_CONFIDENCE:.0} のため NO_GO (元 {raw_conf})"
            ));
            verdict = "NO_GO".to_string();
            downgraded = true;
        }
    }

    // 5. Drawdown protection (> 60% of SL blocks offensive plans)
    if verdict != "NO_GO"
        && ctx.stop_loss_pct > 0.0
        && ctx.current_dd_pct > ctx.stop_loss_pct * AI_DD_OFFENSIVE_BLOCK_RATIO
        && !matches!(plan.as_str(), "cash_wait" | "directional_grid")
    {
        reasons.push(format!(
            "現在DD -{:.1}% > 自動損切 -{:.1}% の60%超のため '{}' を禁止",
            ctx.current_dd_pct, ctx.stop_loss_pct, plan
        ));
        verdict = "NO_GO".to_string();
        downgraded = true;
    }

    // 6. 4h cooldown & max 2/day switch limit when changing active plan or symbol
    let is_strategy_change = plan != safe_cur_plan
        || (plan != "cash_wait" && !symbol.eq_ignore_ascii_case(&safe_cur_sym));
    if verdict != "NO_GO" && is_strategy_change {
        if let Some(elapsed) = ctx.elapsed_since_last_switch_secs {
            if elapsed < AI_SWITCH_COOLDOWN_SECS {
                reasons.push(format!(
                    "切替クールダウン中 (経過 {}分 / 必要 {}分) のため NO_GO",
                    elapsed / 60,
                    AI_SWITCH_COOLDOWN_SECS / 60
                ));
                verdict = "NO_GO".to_string();
                downgraded = true;
            }
        }
        if verdict != "NO_GO" && ctx.daily_switches_used >= AI_MAX_DAILY_SWITCHES {
            reasons.push(format!(
                "日次自動切替上限到達 ({}/{AI_MAX_DAILY_SWITCHES}) のため NO_GO",
                ctx.daily_switches_used
            ));
            verdict = "NO_GO".to_string();
            downgraded = true;
        }
    }

    let (adopted_plan, adopted_symbol, budget_scale) = match verdict.as_str() {
        "GO" => (plan, symbol, 1.0),
        "GO_SMALLER" => (plan, symbol, 0.5),
        _ => (safe_cur_plan, safe_cur_sym, 0.0),
    };

    if reasons.is_empty() {
        reasons.push(format!(
            "全ハードガード通過 (校正確信度 {calibrated_conf:.1} / レバ上限 {effective_leverage}x / 予算倍率 {budget_scale:.1}x)"
        ));
    }

    HardGuardDecision {
        final_verdict: verdict,
        adopted_plan,
        adopted_symbol,
        effective_leverage,
        budget_scale,
        raw_confidence: raw_conf,
        calibrated_confidence: calibrated_conf,
        rejected_or_downgraded: downgraded,
        reasons,
    }
}

/// Fetches latest top 10 headlines and Fear & Greed index from `dashboard-hub` (with direct FnG fallback).
pub async fn fetch_news_and_fng(
    client: &reqwest::Client,
    hub_url: &str,
) -> (Vec<AiNewsHeadline>, Option<(u32, String)>) {
    let trimmed = hub_url.trim().trim_end_matches('/');
    if !trimmed.is_empty() {
        let news_url = format!("{trimmed}/api/news");
        if let Ok(resp) = client
            .get(&news_url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    let fng = val.get("fear_greed").and_then(|fg| {
                        let v = fg.get("value").and_then(|x| x.as_u64())? as u32;
                        let lbl = fg
                            .get("classification_ja")
                            .or_else(|| fg.get("classification"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("Unknown")
                            .to_string();
                        Some((v, lbl))
                    });
                    let mut headlines = Vec::new();
                    if let Some(items) = val.get("items").and_then(|x| x.as_array()) {
                        for item in items.iter().take(10) {
                            let title = item
                                .get("title")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if title.is_empty() {
                                continue;
                            }
                            headlines.push(AiNewsHeadline {
                                title,
                                source: item
                                    .get("source")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                published_jst: item
                                    .get("published_jst")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                is_high_impact: item
                                    .get("is_high_impact")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false),
                                coins: item
                                    .get("coins")
                                    .and_then(|x| x.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|c| c.as_str().map(str::to_string))
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            });
                        }
                    }
                    if !headlines.is_empty() || fng.is_some() {
                        return (headlines, fng);
                    }
                }
            }
        }
    }

    // Fallback: Fear & Greed API directly
    let mut fng = None;
    if let Ok(resp) = client
        .get("https://api.alternative.me/fng/?limit=1")
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<Value>().await {
                fng = val.pointer("/data/0").and_then(|d| {
                    let v = d.get("value").and_then(|x| x.as_str())?.parse::<u32>().ok()?;
                    let lbl = d
                        .get("value_classification")
                        .and_then(|x| x.as_str())
                        .unwrap_or("Unknown")
                        .to_string();
                    Some((v, lbl))
                });
            }
        }
    }
    (Vec::new(), fng)
}

#[derive(Clone, Copy)]
pub struct GeminiEndpoint<'a> {
    pub client: &'a reqwest::Client,
    pub base_url: &'a str,
    pub api_key: &'a str,
}

#[derive(Debug, Serialize)]
pub struct GeminiModelOption {
    pub id: String,
    pub display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelsPage {
    #[serde(default)]
    models: Vec<GeminiModelDescription>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelDescription {
    name: String,
    display_name: Option<String>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

pub async fn fetch_gemini_models(
    endpoint: GeminiEndpoint<'_>,
) -> Result<Vec<GeminiModelOption>, String> {
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        let base = format!("{}/models", endpoint.base_url.trim_end_matches('/'));
        let base = reqwest::Url::parse(&base)
            .map_err(|_| "Gemini モデル一覧の接続先が無効です。".to_string())?;
        let mut models = BTreeMap::new();
        let mut tokens = HashSet::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = base.clone();
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("pageSize", "1000");
                if let Some(token) = page_token.as_deref() {
                    query.append_pair("pageToken", token);
                }
            }
            let response = endpoint
                .client
                .get(url)
                .header("x-goog-api-key", endpoint.api_key.trim())
                .send()
                .await
                .map_err(|err| {
                    let detail = format_reqwest_error_detail(&err, endpoint.api_key);
                    format!("Gemini モデル一覧の通信エラー（{detail}）")
                })?;
            if !response.status().is_success() {
                return Err(format!(
                    "Gemini モデル一覧を取得できませんでした（HTTP {}）",
                    response.status()
                ));
            }
            let page: GeminiModelsPage = response
                .json()
                .await
                .map_err(|_| "Gemini モデル一覧の応答を読み取れませんでした。".to_string())?;
            for model in page.models {
                if !model
                    .supported_generation_methods
                    .iter()
                    .any(|method| method == "generateContent")
                {
                    continue;
                }
                if let Some(id) = gemini_model_id(&model.name) {
                    models.insert(id.to_string(), model.display_name.unwrap_or_default());
                }
            }
            let Some(next) = page.next_page_token.filter(|token| !token.is_empty()) else {
                return Ok(filter_and_sort_debate_models(models));
            };
            if !tokens.insert(next.clone()) {
                return Err("Gemini モデル一覧のページを読み取れませんでした。".to_string());
            }
            page_token = Some(next);
        }
    })
    .await;
    result.map_err(|_| "Gemini モデル一覧の取得がタイムアウトしました。".to_string())?
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedDebateModelKind {
    Versioned {
        major: u32,
        minor: u32,
        family: String,
        is_preview: bool,
    },
    LatestAlias {
        family: String,
    },
}

fn parse_gemini_model_kind(id: &str, display_name: &str) -> Option<ParsedDebateModelKind> {
    let lc = id.to_ascii_lowercase();
    let dn = display_name.to_ascii_lowercase();
    let rest = lc.strip_prefix("gemini-")?;

    let excluded_tokens = [
        "image",
        "imagen",
        "tts",
        "audio",
        "transcribe",
        "speech",
        "omni",
        "veo",
        "video",
        "lyria",
        "robotics",
        "customtools",
        "cyber",
        "embedding",
        "aqa",
        "live",
        "exp",
        "vision",
        "banana",
    ];
    if lc
        .split(['-', '_'])
        .any(|part| excluded_tokens.contains(&part))
    {
        return None;
    }
    if lc.contains("computer-use")
        || lc.contains("deep-research")
        || lc.contains("nano-banana")
        || dn.contains("nano banana")
        || dn.contains("tts")
        || dn.contains("image")
        || dn.contains("transcribe")
        || dn.contains("robotics")
        || dn.contains("computer use")
        || dn.contains("lyria")
        || dn.contains("omni")
    {
        return None;
    }

    let segments: Vec<&str> = rest.split('-').collect();
    if segments
        .iter()
        .any(|seg| seg.len() >= 3 && seg.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }

    if let Some(family) = rest.strip_suffix("-latest") {
        let first_starts_digit = segments
            .first()
            .and_then(|s| s.as_bytes().first())
            .is_some_and(u8::is_ascii_digit);
        if !first_starts_digit && !family.is_empty() {
            return Some(ParsedDebateModelKind::LatestAlias {
                family: family.to_string(),
            });
        }
    }

    let (ver_str, tail) = rest.split_once('-')?;
    let (major, minor) = if let Some((maj_s, min_s)) = ver_str.split_once('.') {
        let maj = maj_s.parse::<u32>().ok()?;
        let min = min_s.parse::<u32>().ok()?;
        (maj, min)
    } else {
        (ver_str.parse::<u32>().ok()?, 0)
    };
    if major < 3 {
        return None;
    }

    let tail_segments: Vec<&str> = tail.split('-').collect();
    if tail_segments.len() >= 2
        && tail_segments[tail_segments.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
        && tail_segments[tail_segments.len() - 2]
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let (family, is_preview) = match tail.strip_suffix("-preview") {
        Some(base) => (base, true),
        None => (tail, false),
    };
    if family.is_empty() {
        return None;
    }

    Some(ParsedDebateModelKind::Versioned {
        major,
        minor,
        family: family.to_string(),
        is_preview,
    })
}

fn debate_model_family_rank(family: &str) -> u8 {
    match family {
        "carbon" => 0,
        "neon" => 1,
        "argon" => 2,
        "hydrogen" => 3,
        "pro" => 4,
        "flash" => 5,
        "flash-lite" => 6,
        _ => 7,
    }
}

/// Filters the raw Gemini model catalog down to current text-reasoning/debate models
/// (removing image, audio/TTS, video, robotics, experimental, dated snapshots, and <3.0 models)
/// and sorts flagship / newest versions first.
pub fn filter_and_sort_debate_models(models: BTreeMap<String, String>) -> Vec<GeminiModelOption> {
    let mut parsed: Vec<(String, String, ParsedDebateModelKind)> = Vec::new();
    let mut max_major: u32 = 0;
    let mut best_stable_by_family: HashMap<String, (u32, u32)> = HashMap::new();
    let mut best_preview_by_family: HashMap<String, (u32, u32)> = HashMap::new();

    for (id, display_name) in models {
        let Some(kind) = parse_gemini_model_kind(&id, &display_name) else {
            continue;
        };
        if let ParsedDebateModelKind::Versioned {
            major,
            minor,
            ref family,
            is_preview,
        } = kind
        {
            max_major = max_major.max(major);
            let ver = (major, minor);
            let target = if is_preview {
                &mut best_preview_by_family
            } else {
                &mut best_stable_by_family
            };
            target
                .entry(family.clone())
                .and_modify(|cur| {
                    if ver > *cur {
                        *cur = ver;
                    }
                })
                .or_insert(ver);
        }
        parsed.push((id, display_name, kind));
    }

    let mut kept: Vec<(String, String, ParsedDebateModelKind)> = parsed
        .into_iter()
        .filter(|(_, _, kind)| match kind {
            ParsedDebateModelKind::LatestAlias { .. } => true,
            ParsedDebateModelKind::Versioned {
                major,
                minor,
                family,
                is_preview,
            } => {
                let ver = (*major, *minor);
                if !*is_preview {
                    best_stable_by_family.get(family) == Some(&ver)
                } else {
                    *major >= max_major
                        && best_stable_by_family
                            .get(family)
                            .is_none_or(|&best| ver > best)
                        && best_preview_by_family.get(family) == Some(&ver)
                }
            }
        })
        .collect();

    kept.sort_by(|a, b| {
        let key = |(id, _, kind): &(String, String, ParsedDebateModelKind)| match kind {
            ParsedDebateModelKind::Versioned {
                major,
                minor,
                family,
                is_preview,
            } => (
                0u8,
                std::cmp::Reverse(*major),
                std::cmp::Reverse(*minor),
                *is_preview,
                debate_model_family_rank(family),
                id.clone(),
            ),
            ParsedDebateModelKind::LatestAlias { family } => (
                1u8,
                std::cmp::Reverse(0u32),
                std::cmp::Reverse(0u32),
                false,
                debate_model_family_rank(family),
                id.clone(),
            ),
        };
        key(a).cmp(&key(b))
    });

    kept.into_iter()
        .map(|(id, display_name, _)| GeminiModelOption { id, display_name })
        .collect()
}

#[derive(Clone, Copy)]
pub struct GeminiStageRetry<'a> {
    pub stage: &'a str,
    pub primary_model: &'a str,
    pub fallback_model: Option<&'a str>,
    pub thinking_level: AiThinkingLevel,
    pub primary_delays_ms: &'a [u64],
    pub fallback_delays_ms: &'a [u64],
}

fn collapse_and_cap(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = collapsed.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Builds a dedicated `reqwest::Client` for Gemini REST calls so Hyperliquid API timeouts
/// and connection pools never interfere with long multi-stage AI inference requests.
pub fn build_gemini_http_client(timeout_secs: u64) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs.clamp(10, 600)))
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent("antigravity-hl-bot-gemini/0.1")
        .build()
        .map_err(anyhow::Error::from)
}

/// Formats full `reqwest::Error` diagnostics including `is_timeout`/`is_connect`/`is_builder`
/// classification and the complete `std::error::Error::source()` chain, redacting `api_key`.
pub fn format_reqwest_error_detail(err: &reqwest::Error, api_key: &str) -> String {
    let mut flags: Vec<&'static str> = Vec::new();
    if err.is_timeout() {
        flags.push("timeout");
    }
    if err.is_connect() {
        flags.push("connect");
    }
    if err.is_builder() {
        flags.push("builder");
    }
    if err.is_request() {
        flags.push("request");
    }
    if err.is_body() {
        flags.push("body");
    }
    if err.is_decode() {
        flags.push("decode");
    }

    let mut chain: Vec<String> = Vec::new();
    let top = err.to_string();
    if !top.is_empty() {
        chain.push(top);
    }
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && chain.last().is_none_or(|prev| prev != &s) {
            chain.push(s);
        }
        cur = src.source();
    }

    let clean = sanitize_error_str(&chain.join(" -> "), api_key);
    if flags.is_empty() {
        clean
    } else {
        format!("[{}] {}", flags.join(","), clean)
    }
}

fn retry_sleep_duration(attempt: usize, retry_delays_ms: &[u64]) -> Option<Duration> {
    let &base_ms = retry_delays_ms.get(attempt)?;
    let jitter_ms = if base_ms >= 1_000 {
        u64::from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_millis() % 350)
                .unwrap_or(0),
        )
    } else {
        0
    };
    Some(Duration::from_millis(base_ms.saturating_add(jitter_ms)))
}

/// Formats Gemini HTTP errors cleanly (`[{stage} / {model}] HTTP {status} ...`),
/// preserving status code + up to 500 characters of response body and redacting `api_key`.
pub fn format_gemini_http_error(
    stage: &str,
    model: &str,
    status_code: u16,
    raw_body: &str,
    api_key: &str,
) -> String {
    let clean = sanitize_error_str(raw_body, api_key);
    let body_cap = collapse_and_cap(&clean, 500);
    if let Ok(val) = serde_json::from_str::<Value>(&clean) {
        if let Some(msg) = val.pointer("/error/message").and_then(|v| v.as_str()) {
            let msg_cap = collapse_and_cap(msg, 240);
            let err_status = val
                .pointer("/error/status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match err_status {
                Some(st) => {
                    format!("[{stage} / {model}] HTTP {status_code} {st}: {msg_cap} | body={body_cap}")
                }
                None => format!("[{stage} / {model}] HTTP {status_code}: {msg_cap} | body={body_cap}"),
            };
        }
    }
    if body_cap.is_empty() {
        format!("[{stage} / {model}] HTTP {status_code}")
    } else {
        format!("[{stage} / {model}] HTTP {status_code}: {body_cap}")
    }
}

fn thinking_attempt_ladder(
    model: &str,
    level: AiThinkingLevel,
) -> Vec<(AiThinkingLevel, Option<Value>)> {
    let lc = model
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    let legacy_budget = lc.starts_with("gemini-2.5-");
    let level = if legacy_budget && level == AiThinkingLevel::Xhigh {
        AiThinkingLevel::High
    } else {
        level
    };
    match level {
        AiThinkingLevel::Auto => vec![(AiThinkingLevel::Auto, None)],
        AiThinkingLevel::Xhigh if !legacy_budget => vec![
            (
                AiThinkingLevel::Xhigh,
                Some(json!({ "thinkingLevel": "XHIGH" })),
            ),
            (
                AiThinkingLevel::High,
                Some(json!({ "thinkingLevel": "HIGH" })),
            ),
            (AiThinkingLevel::Auto, None),
        ],
        other => {
            let cfg = if legacy_budget {
                other
                    .legacy_budget()
                    .map(|budget| json!({ "thinkingBudget": budget }))
            } else {
                other
                    .gemini_level()
                    .map(|lvl| json!({ "thinkingLevel": lvl }))
            };
            vec![(other, cfg), (AiThinkingLevel::Auto, None)]
        }
    }
}

fn is_thinking_config_unsupported_400(status_u16: u16, raw_body: &str) -> bool {
    status_u16 == 400 && raw_body.to_ascii_lowercase().contains("thinking")
}

/// Calls Gemini REST `generateContent` with `responseMimeType: "application/json"`,
/// trimmed `x-goog-api-key` header, full error-chain logging, and 2x retry on transient failures.
#[cfg(test)]
pub async fn call_gemini_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_payload: &Value,
) -> std::result::Result<(T, GeminiUsage), GeminiCallError> {
    call_gemini_json_with_retry_delays(
        GeminiEndpoint {
            client,
            base_url,
            api_key,
        },
        model,
        "Gemini",
        system_prompt,
        user_payload,
        GEMINI_RETRY_DELAYS_MS,
    )
    .await
}

#[cfg(test)]
pub async fn call_gemini_json_with_retry_delays<T: DeserializeOwned>(
    endpoint: GeminiEndpoint<'_>,
    model: &str,
    stage: &str,
    system_prompt: &str,
    user_payload: &Value,
    retry_delays_ms: &[u64],
) -> std::result::Result<(T, GeminiUsage), GeminiCallError> {
    let (parsed, usage, _) = call_gemini_json_with_thinking(
        endpoint,
        model,
        stage,
        system_prompt,
        user_payload,
        AiThinkingLevel::Auto,
        retry_delays_ms,
    )
    .await?;
    Ok((parsed, usage))
}

#[cfg(test)]
async fn call_gemini_json_with_thinking<T: DeserializeOwned>(
    endpoint: GeminiEndpoint<'_>,
    model: &str,
    stage: &str,
    system_prompt: &str,
    user_payload: &Value,
    thinking_level: AiThinkingLevel,
    retry_delays_ms: &[u64],
) -> std::result::Result<(T, GeminiUsage, AiThinkingLevel), GeminiCallError> {
    call_gemini_json_for_stage(
        endpoint,
        model,
        GeminiStageLog { name: stage, log: None },
        system_prompt,
        user_payload,
        thinking_level,
        retry_delays_ms,
    ).await
}

#[derive(Clone, Copy)]
struct GeminiStageLog<'a> {
    name: &'a str,
    log: Option<&'a AiRunLog>,
}

impl GeminiStageLog<'_> {
    fn record(self, kind: AiEventKind, text: &str) {
        if let Some(log) = self.log {
            log.record(self.name, kind, text);
        }
    }
}

async fn call_gemini_json_for_stage<T: DeserializeOwned>(
    endpoint: GeminiEndpoint<'_>,
    model: &str,
    activity: GeminiStageLog<'_>,
    system_prompt: &str,
    user_payload: &Value,
    thinking_level: AiThinkingLevel,
    retry_delays_ms: &[u64],
) -> std::result::Result<(T, GeminiUsage, AiThinkingLevel), GeminiCallError> {
    let stage = activity.name;
    let model_trimmed = model.trim();
    let api_key_trimmed = endpoint.api_key.trim();
    let method = if activity.log.is_some() { "streamGenerateContent?alt=sse" } else { "generateContent" };
    let url = format!(
        "{}/models/{}:{method}",
        endpoint.base_url.trim_end_matches('/'),
        model_trimmed
    );
    let user_text = serde_json::to_string(user_payload).unwrap_or_else(|_| "{}".to_string());
    let ladder = thinking_attempt_ladder(model_trimmed, thinking_level);
    let mut include_summaries = activity.log.is_some();
    let mut thinking_idx = 0;

    'thinking_ladder: loop {
        let (active_level, thinking_cfg) = &ladder[thinking_idx];
        let mut generation_config = json!({
            "responseMimeType": "application/json",
            "temperature": 0.2
        });
        if let Some(tc) = thinking_cfg {
            generation_config["thinkingConfig"] = tc.clone();
        }
        if include_summaries {
            generation_config["thinkingConfig"]["includeThoughts"] = json!(true);
        }
        let body = json!({
            "systemInstruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": user_text }]
            }],
            "generationConfig": generation_config
        });

        for attempt in 0..=retry_delays_ms.len() {
            activity.record(AiEventKind::Progress, &format!(
                "{model_trimmed} に送信（思考深度 {}、試行 {}）",
                active_level.as_str(), attempt + 1,
            ));
            let resp = match endpoint
                .client
                .post(&url)
                .header("x-goog-api-key", api_key_trimmed)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let detail = format_reqwest_error_detail(&e, endpoint.api_key);
                    let formatted = format!("[{stage} / {model_trimmed}] {detail}");
                    if e.is_timeout() || e.is_connect() {
                        if let Some(delay) = retry_sleep_duration(attempt, retry_delays_ms) {
                            activity.record(AiEventKind::Progress, "通信を再試行します。");
                            warn!(
                                stage,
                                model = model_trimmed,
                                attempt = attempt + 1,
                                retry_in_ms = delay.as_millis() as u64,
                                error = %formatted,
                                "Gemini transient network/timeout error; retrying"
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    warn!(
                        stage,
                        model = model_trimmed,
                        error = %formatted,
                        "Gemini request failed"
                    );
                    return Err(GeminiCallError::Transport(formatted));
                }
            };

            let status = resp.status();
            let status_u16 = status.as_u16();
            if status_u16 == 429 {
                let raw_body = resp.text().await.unwrap_or_default();
                let err_msg = format_gemini_http_error(
                    stage,
                    model_trimmed,
                    429,
                    &raw_body,
                    endpoint.api_key,
                );
                if let Some(delay) = retry_sleep_duration(attempt, retry_delays_ms) {
                    activity.record(AiEventKind::Progress, "レート制限のため再試行します。");
                    warn!(
                        stage,
                        model = model_trimmed,
                        attempt = attempt + 1,
                        retry_in_ms = delay.as_millis() as u64,
                        error = %err_msg,
                        "Gemini HTTP 429 rate limited; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                warn!(
                    stage,
                    model = model_trimmed,
                    error = %err_msg,
                    "Gemini HTTP 429 retries exhausted"
                );
                return Err(GeminiCallError::RateLimited(err_msg));
            }
            if status.is_server_error() {
                let raw_body = resp.text().await.unwrap_or_default();
                let err_msg = format_gemini_http_error(
                    stage,
                    model_trimmed,
                    status_u16,
                    &raw_body,
                    endpoint.api_key,
                );
                if let Some(delay) = retry_sleep_duration(attempt, retry_delays_ms) {
                    activity.record(AiEventKind::Progress, &format!("Gemini が HTTP {status_u16} を返したため再試行します。"));
                    warn!(
                        stage,
                        model = model_trimmed,
                        status = status_u16,
                        attempt = attempt + 1,
                        retry_in_ms = delay.as_millis() as u64,
                        error = %err_msg,
                        "Gemini server error; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                warn!(
                    stage,
                    model = model_trimmed,
                    status = status_u16,
                    error = %err_msg,
                    "Gemini server error retries exhausted"
                );
                return Err(GeminiCallError::ServerError(err_msg));
            }
            if !status.is_success() {
                let raw_body = resp.text().await.unwrap_or_default();
                let err_msg = format_gemini_http_error(
                    stage,
                    model_trimmed,
                    status_u16,
                    &raw_body,
                    endpoint.api_key,
                );
                let unsupported_thinking = is_thinking_config_unsupported_400(status_u16, &raw_body);
                let rejected_summaries = status_u16 == 400 && {
                    let detail = raw_body.to_ascii_lowercase();
                    ["includethought", "include_thought", "include thought", "thought summar"]
                        .iter().any(|&needle| detail.contains(needle))
                };
                if include_summaries && (rejected_summaries || (thinking_cfg.is_none() && unsupported_thinking))
                {
                    include_summaries = false;
                    activity.record(AiEventKind::Progress, "このモデルの思考要約設定を外して再試行します。");
                    continue 'thinking_ladder;
                }
                if thinking_cfg.is_some()
                    && thinking_idx + 1 < ladder.len()
                    && unsupported_thinking
                {
                    let next_level = ladder[thinking_idx + 1].0;
                    activity.record(AiEventKind::Progress, &format!("モデルの対応に合わせて思考深度を {} に変更します。", next_level.as_str()));
                    warn!(
                        stage,
                        model = model_trimmed,
                        from = active_level.as_str(),
                        to = next_level.as_str(),
                        error = %err_msg,
                        "Gemini rejected thinkingConfig; retrying with fallback thinking depth"
                    );
                    thinking_idx += 1;
                    continue 'thinking_ladder;
                }
                warn!(
                    stage,
                    model = model_trimmed,
                    status = status_u16,
                    error = %err_msg,
                    "Gemini HTTP non-2xx response (failing closed)"
                );
                return Err(GeminiCallError::Transport(err_msg));
            }

            let raw = match gemini_stream::read_response(resp, activity.log, stage, endpoint.api_key).await {
                Ok(raw) => raw,
                Err(err @ (GeminiCallError::RateLimited(_) | GeminiCallError::ServerError(_))) => {
                    if let Some(delay) = retry_sleep_duration(attempt, retry_delays_ms) {
                        activity.record(AiEventKind::Progress, "Geminiの応答エラーにより再試行します。");
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
            let text = extract_gemini_text(&raw).ok_or_else(|| {
                GeminiCallError::ParseError(format!(
                    "[{stage} / {model_trimmed}] candidates[0].content.parts text missing"
                ))
            })?;
            let cleaned = strip_markdown_json_fence(&text);
            let parsed: T = serde_json::from_str(cleaned).map_err(|e| {
                GeminiCallError::ParseError(format!(
                    "[{stage} / {model_trimmed}] {e} (raw='{}')",
                    collapse_and_cap(&sanitize_error_str(cleaned, endpoint.api_key), 160)
                ))
            })?;
            let usage = extract_gemini_usage(&raw, model_trimmed);
            activity.record(AiEventKind::Progress, &format!("応答受信（{} トークン）", usage.total_tokens));
            return Ok((parsed, usage, *active_level));
        }

        return Err(GeminiCallError::ServerError(format!(
            "[{stage} / {model_trimmed}] max retries exhausted"
        )));
    }
}

pub(crate) async fn call_gemini_stage_with_fallback<T: DeserializeOwned>(
    endpoint: GeminiEndpoint<'_>,
    spec: GeminiStageRetry<'_>,
    system_prompt: &str,
    user_payload: &Value,
    log: Option<&AiRunLog>,
) -> std::result::Result<(T, GeminiUsage, String, AiThinkingLevel, Vec<String>), GeminiCallError> {
    let primary = spec.primary_model.trim();
    let activity = GeminiStageLog { name: spec.stage, log };
    match call_gemini_json_for_stage::<T>(
        endpoint,
        primary,
        activity,
        system_prompt,
        user_payload,
        spec.thinking_level,
        spec.primary_delays_ms,
    )
    .await
    {
        Ok((parsed, usage, used_level)) => {
            let mut notes = Vec::new();
            if used_level != spec.thinking_level {
                notes.push(format!(
                    "{}: 思考深度 {} -> {} (モデル非対応のため自動調整)",
                    spec.stage,
                    spec.thinking_level.as_str(),
                    used_level.as_str()
                ));
            }
            Ok((parsed, usage, primary.to_string(), used_level, notes))
        }
        Err(GeminiCallError::ServerError(primary_err)) => {
            let Some(fb_raw) = spec.fallback_model else {
                return Err(GeminiCallError::ServerError(primary_err));
            };
            let fb = fb_raw.trim();
            if fb.is_empty() || fb.eq_ignore_ascii_case(primary) {
                return Err(GeminiCallError::ServerError(primary_err));
            }
            warn!(
                stage = spec.stage,
                primary = primary,
                fallback = fb,
                error = %primary_err,
                "Gemini 5xx exhausted; retrying stage with fallback model"
            );
            activity.record(AiEventKind::Progress, &format!("代替モデル {fb} に切り替えます。"));
            match call_gemini_json_for_stage::<T>(
                endpoint,
                fb,
                activity,
                system_prompt,
                user_payload,
                spec.thinking_level,
                spec.fallback_delays_ms,
            )
            .await
            {
                Ok((parsed, usage, used_level)) => {
                    let mut notes = vec![format!(
                        "{}: {primary} -> {fb} (503 fallback)",
                        spec.stage
                    )];
                    if used_level != spec.thinking_level {
                        notes.push(format!(
                            "{}: 思考深度 {} -> {} (モデル非対応のため自動調整)",
                            spec.stage,
                            spec.thinking_level.as_str(),
                            used_level.as_str()
                        ));
                    }
                    Ok((parsed, usage, fb.to_string(), used_level, notes))
                }
                Err(GeminiCallError::RateLimited(fb_err)) => {
                    Err(GeminiCallError::RateLimited(fb_err))
                }
                Err(fb_err) => Err(GeminiCallError::ServerError(format!(
                    "{primary_err} | fallback失敗: {fb_err}"
                ))),
            }
        }
        Err(other) => Err(other),
    }
}

fn sanitize_error_str(msg: &str, api_key: &str) -> String {
    let mut out = if !api_key.is_empty() {
        msg.replace(api_key, "[REDACTED]")
    } else {
        msg.to_string()
    };
    let trimmed = api_key.trim();
    if !trimmed.is_empty() && trimmed != api_key {
        out = out.replace(trimmed, "[REDACTED]");
    }
    out
}

fn extract_gemini_text(raw: &Value) -> Option<String> {
    let mut buf = String::new();
    append_gemini_text(raw, &mut buf);
    (!buf.trim().is_empty()).then_some(buf)
}

fn append_gemini_text(raw: &Value, buf: &mut String) {
    let Some(parts) = raw.pointer("/candidates/0/content/parts").and_then(Value::as_array) else {
        return;
    };
    for p in parts {
        if p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
            buf.push_str(t);
        }
    }
}

fn strip_markdown_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim().strip_suffix("```").map(str::trim).unwrap_or(rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim().strip_suffix("```").map(str::trim).unwrap_or(rest.trim())
    } else {
        trimmed
    }
}

fn extract_gemini_usage(raw: &Value, model: &str) -> GeminiUsage {
    let meta = raw.get("usageMetadata");
    let prompt_tokens = meta
        .and_then(|m| m.get("promptTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cand_tokens = meta
        .and_then(|m| m.get("candidatesTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let thought_tokens = meta
        .and_then(|m| m.get("thoughtsTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = cand_tokens.saturating_add(thought_tokens);
    let total_tokens = meta
        .and_then(|m| m.get("totalTokenCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| prompt_tokens.saturating_add(output_tokens));
    GeminiUsage {
        prompt_tokens,
        output_tokens,
        total_tokens,
        estimated_cost_usd: estimate_gemini_cost_usd(model, prompt_tokens, output_tokens),
    }
}

/// Runs Analyst, Bull and Bear, an optional Bull rebuttal, and the Judge.
pub async fn run_committee_debate(
    endpoint: GeminiEndpoint<'_>,
    models: &AiCommitteeModels,
    thinking: &AiCommitteeThinking,
    context: &AiMarketContextPack,
    log: &AiRunLog,
) -> std::result::Result<AiCommitteeDebateResult, GeminiCallError> {
    run_committee_debate_with_delays(
        endpoint,
        models,
        thinking,
        context,
        GEMINI_RETRY_DELAYS_MS,
        GEMINI_FALLBACK_RETRY_DELAYS_MS,
        Some(log),
    )
    .await
}

async fn run_committee_debate_with_delays(
    endpoint: GeminiEndpoint<'_>,
    models: &AiCommitteeModels,
    thinking: &AiCommitteeThinking,
    context: &AiMarketContextPack,
    primary_delays_ms: &[u64],
    fallback_delays_ms: &[u64],
    log: Option<&AiRunLog>,
) -> std::result::Result<AiCommitteeDebateResult, GeminiCallError> {
    let mut total_usage = GeminiUsage::default();
    let mut fallback_notes = Vec::new();
    let fallback_ref = models.fallback.as_deref();
    let ctx_val = serde_json::to_value(context).unwrap_or_else(|_| json!({}));

    // Stage 1: Analyst
    let analyst_prompt = "あなたは Hyperliquid 無期限先物ポートフォリオの定量市場アナリスト (Analyst) です。\
1h/4h/24h/7d 騰落率、ATR14、ER12/ER24、FR年率、ニュース要因、現在レジーム、口座ドローダウンを客観的に分析してください。\
JSON キー名と symbol を除き、すべての文章・要約・項目は必ず自然な日本語で簡潔に記述してください（英語の文章は禁止）。\
返すのは以下の JSON のみ: {\"market_summary\": string, \"dominant_regime\": string, \"key_catalysts\": [string], \"favored_coins\": [string]}";
    let (analyst, u1, used_analyst, used_thinking_analyst, notes1) =
        call_gemini_stage_with_fallback::<AnalystOutput>(
            endpoint,
            GeminiStageRetry {
                stage: "Analyst",
                primary_model: &models.analyst,
                fallback_model: fallback_ref,
                thinking_level: thinking.analyst,
                primary_delays_ms,
                fallback_delays_ms,
            },
            analyst_prompt,
            &json!({ "market_context": ctx_val }),
            log,
        )
        .await?;
    if let Some(log) = log {
        log.record("Analyst", AiEventKind::Result, &analyst.market_summary);
    }
    total_usage.add(&u1);
    fallback_notes.extend(notes1);

    // Stage 2 & 3: Bull and Bear in parallel via tokio::join!
    let stage_payload = json!({
        "analyst_summary": analyst,
        "market_context": ctx_val,
        "allowed_plans": AI_ALLOWED_PLANS,
        "monitored_coins": MONITORED_HL_COINS,
    });
    let bull_prompt = "あなたは保守的な Hyperliquid リスク委員会の強気ストラテジスト (Bull) です。\
アナリスト要約と市場データに基づき、許可されたプラン (`grid_std`, `grid_wide`, `grid_tight`, `directional_grid`, `bb_reversion`, `auto_predict`, `cash_wait`) \
と監視銘柄 (`SOL`, `ETH`, `BTC`, `DOGE`, `XRP`, `SUI`, `HYPE`) の中からリスク調整後リターンが最も期待できる 1 案を提案してください。\
recommended_plan と target_symbol の ID 以外は、thesis・expected_edge・catalysts すべて必ず自然な日本語で記述してください（英語の文章は禁止）。\
返すのは以下の JSON のみ: {\"recommended_plan\": string, \"target_symbol\": string, \"thesis\": string, \"expected_edge\": string, \"catalysts\": [string]}";
    let bear_prompt = "あなたは Hyperliquid 取引委員会の厳格なリスク監査官 (Bear) です。\
急落リスク、極端な FR 踏み上げ、ニュースの罠、往復ビンタコスト、現在のドローダウンを容赦なく精査してください。\
severity は厳密に LOW / MEDIUM / HIGH / CRITICAL のいずれか 1 つを選び、\
それ以外の項目 (major_risks・funding_and_news_concerns・recommended_caution) は必ず自然な日本語で簡潔に記述してください（英語の文章は禁止）。\
返すのは以下の JSON のみ: {\"severity\": \"LOW|MEDIUM|HIGH|CRITICAL\", \"major_risks\": [string], \"funding_and_news_concerns\": string, \"recommended_caution\": string}";

    let (bull_res, bear_res) = tokio::join!(
        call_gemini_stage_with_fallback::<BullOutput>(
            endpoint,
            GeminiStageRetry {
                stage: "Bull",
                primary_model: &models.bull,
                fallback_model: fallback_ref,
                thinking_level: thinking.bull,
                primary_delays_ms,
                fallback_delays_ms,
            },
            bull_prompt,
            &stage_payload,
            log,
        ),
        call_gemini_stage_with_fallback::<BearOutput>(
            endpoint,
            GeminiStageRetry {
                stage: "Bear",
                primary_model: &models.bear,
                fallback_model: fallback_ref,
                thinking_level: thinking.bear,
                primary_delays_ms,
                fallback_delays_ms,
            },
            bear_prompt,
            &stage_payload,
            log,
        ),
    );
    let (bull, u2, used_bull, used_thinking_bull, notes2) = bull_res?;
    let (bear, u3, used_bear, used_thinking_bear, notes3) = bear_res?;
    if let Some(log) = log {
        log.record("Bull", AiEventKind::Result, &bull.thesis);
        log.record("Bear", AiEventKind::Result, &bear.recommended_caution);
    }
    total_usage.add(&u2);
    total_usage.add(&u3);
    fallback_notes.extend(notes2);
    fallback_notes.extend(notes3);

    let plan = bull.recommended_plan.trim().to_ascii_lowercase();
    let symbol = bull.target_symbol.trim().to_ascii_uppercase();
    let significant_risk = matches!(bear.severity.trim().to_ascii_uppercase().as_str(), "HIGH" | "CRITICAL")
        && bear.major_risks.iter().any(|risk| !risk.trim().is_empty());
    let actionable_bull = plan != "cash_wait" && AI_ALLOWED_PLANS.contains(&plan.as_str())
        && MONITORED_HL_COINS.contains(&symbol.as_str()) && !bull.thesis.trim().is_empty();
    let bull_rebuttal = if actionable_bull && significant_risk {
        let activity = GeminiStageLog { name: "Bull rebuttal", log };
        activity.record(AiEventKind::Progress, "弱気の重大な指摘を受け、予算を縮小した場合の成立条件を確認します。");
        let prompt = "あなたは直前に提案した強気案を再検討する担当です。弱気の指摘から提案を崩しうるリスクを1つ取り上げ、与えられた市場データで検証してください。\
元のプランと銘柄を対象に、予算縮小後も具体的な根拠と撤退条件がそろうなら GO_SMALLER、根拠が不足するか重大なリスクが残るなら NO_GO を選びます。\
判断コード以外は必ず自然な日本語で簡潔に記述し、返すのは次の JSON のみです。\
{\"verdict\":\"GO_SMALLER|NO_GO\",\"risk\":string,\"rationale\":string,\"invalidation\":string}\
invalidation には撤退条件、見送りの場合は見直す条件を記述してください。";
        let payload = json!({
            "bull": bull,
            "bear": bear,
            "analyst_summary": analyst.market_summary,
            "market_regime": context.regime_id,
            "target_market": context.coins.iter().find(|coin| coin.coin.eq_ignore_ascii_case(&symbol)),
            "drawdown_pct": context.account.drawdown_pct,
        });
        match call_gemini_stage_with_fallback::<BullRebuttal>(
            endpoint,
            GeminiStageRetry {
                stage: activity.name,
                primary_model: &used_bull,
                fallback_model: None,
                thinking_level: used_thinking_bull,
                primary_delays_ms: &[],
                fallback_delays_ms: &[],
            },
            prompt,
            &payload,
            log,
        ).await {
            Ok((rebuttal, usage, _, _, notes)) => {
                total_usage.add(&usage);
                fallback_notes.extend(notes);
                if [&rebuttal.risk, &rebuttal.rationale, &rebuttal.invalidation]
                    .iter().all(|text| !text.trim().is_empty())
                {
                    activity.record(AiEventKind::Result, &format!(
                        "{} | リスク {} | 根拠 {} | 条件 {}",
                        rebuttal.verdict.label(), rebuttal.risk, rebuttal.rationale, rebuttal.invalidation,
                    ));
                    Some(rebuttal)
                } else {
                    activity.record(AiEventKind::Progress, "反論の根拠または条件が不足したため、強気・弱気の初回所見で裁定します。");
                    None
                }
            }
            Err(err) => {
                warn!(error = %err, "Optional AI committee rebuttal failed");
                activity.record(AiEventKind::Progress, &format!("反論を取得できなかったため、初回所見で裁定します。（{err}）"));
                None
            }
        }
    } else {
        None
    };

    // Judge
    let mut judge_payload = json!({
        "analyst": analyst,
        "bull": bull,
        "bear": bear,
        "market_context": ctx_val,
        "allowed_plans": AI_ALLOWED_PLANS,
        "monitored_coins": MONITORED_HL_COINS,
    });
    let mut judge_prompt = String::from("あなたは厳格なリスク規律を守る最終投資委員会ジャッジ (Judge) です。\
機会損失への焦りより元本防衛を最優先し、Bear のリスク指摘に対する十分な非対称エッジが無ければ `NO_GO`・`cash_wait`・`GO_SMALLER` を選んでください。\
制約: target_plan は `grid_std`, `grid_wide`, `grid_tight`, `directional_grid`, `bb_reversion`, `auto_predict`, `cash_wait` のみ、\
verdict は `GO` / `GO_SMALLER` / `NO_GO` のみ、confidence は 0〜100 の整数。\
verdict・target_plan・target_symbol のコード値以外は、thesis・invalidation・counterparty_risk・unpaid_risks の全項目を必ず自然な日本語で中身のある文章として記述してください（空文字や英語の文章は禁止）。\
返すのは以下の JSON のみ: {\"verdict\": string, \"target_plan\": string, \"target_symbol\": string, \"confidence\": integer, \"thesis\": string, \"invalidation\": string, \"counterparty_risk\": string, \"unpaid_risks\": [string]}");
    if let Some(rebuttal) = &bull_rebuttal {
        judge_payload["bull_rebuttal"] = json!(rebuttal);
        judge_prompt.push_str("\nbull_rebuttal の残るリスクと撤退条件を検証してください。反論を根拠に強気案を採用する場合は予算縮小の GO_SMALLER を上限とし、見送りの反論には裁定理由で応答してください。");
    }

    let (judge, u4, used_judge, used_thinking_judge, notes4) =
        call_gemini_stage_with_fallback::<JudgeOutput>(
            endpoint,
            GeminiStageRetry {
                stage: "Judge",
                primary_model: &models.judge,
                fallback_model: fallback_ref,
                thinking_level: thinking.judge,
                primary_delays_ms,
                fallback_delays_ms,
            },
            &judge_prompt,
            &judge_payload,
            log,
        )
        .await?;
    if let Some(log) = log {
        log.record("Judge", AiEventKind::Result, &judge.thesis);
    }
    total_usage.add(&u4);
    fallback_notes.extend(notes4);

    Ok(AiCommitteeDebateResult {
        analyst,
        bull,
        bear,
        bull_rebuttal,
        judge,
        used_models: AiCommitteeModels {
            analyst: used_analyst,
            bull: used_bull,
            bear: used_bear,
            judge: used_judge,
            fallback: models.fallback.clone(),
        },
        used_thinking: AiCommitteeThinking {
            analyst: used_thinking_analyst,
            bull: used_thinking_bull,
            bear: used_thinking_bear,
            judge: used_thinking_judge,
        },
        fallback_notes,
        usage: total_usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn streamed_thought_is_visible_before_the_structured_answer() {
        use axum::{body::{Body, Bytes}, http::{header, Uri}, response::IntoResponse, routing::post, Json, Router};
        use futures_util::{stream, StreamExt};
        use std::{convert::Infallible, sync::Arc};
        use tokio::sync::Notify;

        let finish_response = Arc::new(Notify::new());
        let server_finish = finish_response.clone();
        let app = Router::new().route("/models/gemini-test:streamGenerateContent", post(move |uri: Uri, Json(request): Json<Value>| {
            let finish = server_finish.clone();
            async move {
                assert_eq!(uri.query(), Some("alt=sse"));
                assert_eq!(request.pointer("/generationConfig/thinkingConfig/includeThoughts"), Some(&json!(true)));
                assert_eq!(request.pointer("/generationConfig/thinkingConfig/thinkingLevel"), Some(&json!("HIGH")));
                let thought = json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"配置を検討中 mock-api-key"}]}}]});
                let first = format!(": keep-alive\r\ndata: {thought}\r\n\r\n");
                let split = first.find('配').unwrap() + 1;
                let bytes = Bytes::from(first);
                let parts = [r#"{"note":"market"#, " ", "range\"}"];
                let mut answer = String::new();
                for text in parts {
                    answer.push_str(&format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"text":text}]}}]})));
                }
                answer.push_str(&format!("data: {}\n\n", json!({"candidates":[{"finishReason":"STOP"}], "usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":4,"thoughtsTokenCount":3,"totalTokenCount":15}})));
                let stream = stream::iter([bytes.slice(..split), bytes.slice(split..)].map(Ok::<_, Infallible>))
                    .chain(stream::once(async move {
                        finish.notified().await;
                        Ok(Bytes::from(answer))
                    }));
                ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(stream)).into_response()
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
        let activity = crate::ai_activity::AiActivity::default();
        let log = activity.begin(crate::ai_activity::AiFeature::Placement, "配置案の準備中");
        let job = tokio::spawn(async move {
            call_gemini_json_for_stage::<Value>(
                GeminiEndpoint { client: &reqwest::Client::new(), base_url: &base_url, api_key: "mock-api-key" },
                "gemini-test",
                GeminiStageLog { name: "Placement", log: Some(&log) },
                "Return JSON",
                &json!({}),
                AiThinkingLevel::High,
                &[],
            ).await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let log = serde_json::to_string(&activity).unwrap();
                if log.contains("配置を検討中 [REDACTED]") {
                    assert!(!log.contains("mock-api-key"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(!job.is_finished());
        finish_response.notify_one();
        let (answer, usage, level) = job.await.unwrap();
        assert_eq!(answer, json!({"note":"market range"}));
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(level, AiThinkingLevel::High);
        server.abort();
    }

    #[tokio::test]
    async fn model_catalog_follows_next_page_and_lists_generation_models() {
        use axum::{
            http::{HeaderMap, Uri},
            routing::get,
            Json, Router,
        };

        let router = Router::new().route(
            "/models",
            get(|headers: HeaderMap, uri: Uri| async move {
                assert_eq!(headers["x-goog-api-key"], "catalog-test");
                let page = match uri.query() {
                    Some("pageSize=1000") => json!({
                        "models": [
                            { "name": "models/gemini-3.8-flash", "displayName": "Gemini 3.8 Flash", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.5-flash", "displayName": "Gemini 3.5 Flash", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3-flash-preview", "displayName": "Gemini 3 Flash Preview", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.1-pro-preview", "displayName": "Gemini 3.1 Pro Preview", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.1-flash-lite", "displayName": "Gemini 3.1 Flash Lite", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.5-flash-lite", "displayName": "Gemini 3.5 Flash Lite", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-2.5-flash-image", "displayName": "Nano Banana", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3-pro-image", "displayName": "Nano Banana Pro", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.8-flash-tts", "displayName": "Gemini 3.8 Flash TTS", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.5-transcribe", "displayName": "Gemini 3.5 Transcribe", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-omni-1.2-flash", "displayName": "Gemini Omni 1.2 Flash", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-robotics-er-2-preview", "displayName": "Gemini Robotics-ER 2 Preview", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-3.1-pro-preview-customtools", "displayName": "Gemini 3.1 Pro Preview Custom Tools", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-2.5-computer-use-preview-10-2025", "displayName": "Gemini 2.5 Computer Use", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/embedding", "supportedGenerationMethods": ["embedContent"] }
                        ],
                        "nextPageToken": "next+page"
                    }),
                    Some("pageSize=1000&pageToken=next%2Bpage") => json!({
                        "models": [
                            { "name": "models/gemini-4-carbon", "displayName": "Gemini 4 Carbon", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-4-neon", "displayName": "Gemini 4 Neon", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-4-neon-cyber-permissive", "displayName": "Gemini 4 Neon for Cyber", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-4-argon", "displayName": "Gemini 4 Argon", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-4-hydrogen", "displayName": "Gemini 4 Hydrogen", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-flash-latest", "displayName": "Gemini Flash Latest", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-flash-lite-latest", "displayName": "Gemini Flash-Lite Latest", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-pro-latest", "displayName": "Gemini Pro Latest", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/antigravity-preview-latest", "displayName": "Antigravity Agent Preview Latest", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/deep-research-preview-04-2026", "displayName": "Deep Research Preview", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemma-4-31b-it", "displayName": "Gemma 4 31B IT", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/lyria-3.5", "displayName": "Lyria 3.5", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/nano-banana-pro-preview", "displayName": "Nano Banana Pro", "supportedGenerationMethods": ["generateContent"] },
                            { "name": "models/gemini-4-neon-001", "displayName": "Gemini 4 Neon 001", "supportedGenerationMethods": ["generateContent"] }
                        ]
                    }),
                    query => panic!("Unexpected catalog query: {query:?}"),
                };
                Json(page)
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let models = fetch_gemini_models(GeminiEndpoint {
            client: &reqwest::Client::new(),
            base_url: &base,
            api_key: "catalog-test",
        })
        .await
        .unwrap();
        server.abort();

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-4-carbon",
                "gemini-4-neon",
                "gemini-4-argon",
                "gemini-4-hydrogen",
                "gemini-3.8-flash",
                "gemini-3.5-flash-lite",
                "gemini-pro-latest",
                "gemini-flash-latest",
                "gemini-flash-lite-latest",
            ]
        );
        assert_eq!(models[0].display_name, "Gemini 4 Carbon");

        // A preview strictly newer than the latest stable in its family at max_major IS kept
        let mut with_newer_preview = BTreeMap::new();
        with_newer_preview.insert("gemini-4-neon".to_string(), "Gemini 4 Neon".to_string());
        with_newer_preview.insert(
            "gemini-4.5-neon-preview".to_string(),
            "Gemini 4.5 Neon Preview".to_string(),
        );
        with_newer_preview.insert(
            "gemini-4-neon-preview".to_string(),
            "Gemini 4 Neon Preview".to_string(),
        );
        let preview_ids: Vec<String> = filter_and_sort_debate_models(with_newer_preview)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            preview_ids,
            vec![
                "gemini-4.5-neon-preview".to_string(),
                "gemini-4-neon".to_string()
            ]
        );
    }

    fn sample_judge(verdict: &str, plan: &str, conf: u8) -> JudgeOutput {
        JudgeOutput {
            verdict: verdict.to_string(),
            target_plan: plan.to_string(),
            target_symbol: "SOL".to_string(),
            confidence: conf,
            thesis: "SOL 1h ATR stays range-bound with stable BTC".to_string(),
            invalidation: "BTC 1h drop > 2.5% or ATR > 2.5%".to_string(),
            counterparty_risk: "Hyperliquid Perp liquidity & sudden funding inversion risk".to_string(),
            unpaid_risks: vec!["Weekend gap volatility".to_string()],
        }
    }

    fn sample_bear(severity: &str) -> BearOutput {
        BearOutput {
            severity: severity.to_string(),
            major_risks: if severity == "LOW" {
                Vec::new()
            } else {
                vec!["Macro CPI Volatility".to_string()]
            },
            funding_and_news_concerns: "Elevated perp OI".to_string(),
            recommended_caution: "Keep <= 2x leverage".to_string(),
        }
    }

    fn base_guard_ctx() -> HardGuardInput {
        HardGuardInput {
            current_sub_plan: "grid_std".to_string(),
            current_symbol: "SOL".to_string(),
            user_leverage: 3, // User set 3x, hard guard MUST cap at 2x!
            user_budget_usd: 100.0,
            current_dd_pct: 2.0,
            stop_loss_pct: 12.0,
            elapsed_since_last_switch_secs: Some(5 * 3600),
            daily_switches_used: 0,
            calibration: AiCalibrationStats::default(),
        }
    }

    #[test]
    fn hard_guard_enforces_whitelist_leverage_cap_and_smaller_budget() {
        // 1. Disallowed plan (`macro_trend` / `trend`) -> forced NO_GO
        let mut bad_plan = sample_judge("GO", "macro_trend", 88);
        let d_bad = apply_hard_guards(&bad_plan, &sample_bear("MEDIUM"), &base_guard_ctx());
        assert_eq!(d_bad.final_verdict, "NO_GO");
        assert!(d_bad.rejected_or_downgraded);
        assert!((d_bad.budget_scale - 0.0).abs() < 1e-9);
        assert_eq!(d_bad.adopted_plan, "grid_std");

        bad_plan.target_plan = "trend".to_string();
        let d_bad2 = apply_hard_guards(&bad_plan, &sample_bear("LOW"), &base_guard_ctx());
        assert_eq!(d_bad2.final_verdict, "NO_GO");

        // 2. Unknown symbol rejected
        let mut bad_sym = sample_judge("GO", "grid_wide", 80);
        bad_sym.target_symbol = "PEPE".to_string();
        let d_sym = apply_hard_guards(&bad_sym, &sample_bear("LOW"), &base_guard_ctx());
        assert_eq!(d_sym.final_verdict, "NO_GO");

        // 3. GO_SMALLER cuts effective budget scale to 0.5x and locks leverage at <= 2x
        let smaller = sample_judge("GO_SMALLER", "grid_wide", 78);
        let d_small = apply_hard_guards(&smaller, &sample_bear("MEDIUM"), &base_guard_ctx());
        assert_eq!(d_small.final_verdict, "GO_SMALLER");
        assert_eq!(d_small.adopted_plan, "grid_wide");
        assert_eq!(d_small.effective_leverage, 2);
        assert!((d_small.budget_scale - 0.5).abs() < 1e-9);
    }

    #[test]
    fn hard_guard_rejects_missing_evidence_bear_neglect_calibration_dd_cooldown_and_daily_cap() {
        // Empty thesis / invalidation / counterparty_risk -> NO_GO
        let mut empty_ev = sample_judge("GO", "grid_wide", 90);
        empty_ev.invalidation.clear();
        let d1 = apply_hard_guards(&empty_ev, &sample_bear("LOW"), &base_guard_ctx());
        assert_eq!(d1.final_verdict, "NO_GO");

        // Bear CRITICAL ignored (no unpaid_risks) -> NO_GO; acknowledged -> downgraded GO_SMALLER
        let mut bear_crit = sample_judge("GO", "grid_wide", 85);
        bear_crit.unpaid_risks.clear();
        let d2 = apply_hard_guards(&bear_crit, &sample_bear("CRITICAL"), &base_guard_ctx());
        assert_eq!(d2.final_verdict, "NO_GO");
        bear_crit.unpaid_risks.push("Short squeeze risk".to_string());
        let d2b = apply_hard_guards(&bear_crit, &sample_bear("CRITICAL"), &base_guard_ctx());
        assert_eq!(d2b.final_verdict, "GO_SMALLER");
        assert!((d2b.budget_scale - 0.5).abs() < 1e-9);

        // Calibrated confidence < 65 forces NO_GO even when raw_confidence == 75
        let mut cal_ctx = base_guard_ctx();
        cal_ctx.calibration = AiCalibrationStats {
            resolved_count: 25,
            hit_count: 15,
            hit_rate_pct: 60.0,
            mean_confidence_pct: 80.0,
            brier_score: Some(0.18),
            calibration_factor: 0.75,
            ..Default::default()
        };
        let judge_75 = sample_judge("GO", "grid_wide", 75);
        // 75 * (60 / 80) = 56.25 < 65
        let d3 = apply_hard_guards(&judge_75, &sample_bear("LOW"), &cal_ctx);
        assert_eq!(d3.final_verdict, "NO_GO");
        assert!((d3.calibrated_confidence - 56.25).abs() < 1e-6);

        // DD > 60% of SL blocks offensive grid_wide, permits directional_grid / cash_wait
        let mut dd_ctx = base_guard_ctx();
        dd_ctx.current_dd_pct = 7.5; // 62.5% of 12% SL
        let d4 = apply_hard_guards(&sample_judge("GO", "grid_wide", 88), &sample_bear("LOW"), &dd_ctx);
        assert_eq!(d4.final_verdict, "NO_GO");
        let d4_ok = apply_hard_guards(
            &sample_judge("GO", "directional_grid", 88),
            &sample_bear("LOW"),
            &dd_ctx,
        );
        assert_eq!(d4_ok.final_verdict, "GO");

        // 4h cooldown & daily 2/2 cap block switches
        let mut cd_ctx = base_guard_ctx();
        cd_ctx.elapsed_since_last_switch_secs = Some(2 * 3600);
        let d5 = apply_hard_guards(&sample_judge("GO", "grid_wide", 88), &sample_bear("LOW"), &cd_ctx);
        assert_eq!(d5.final_verdict, "NO_GO");

        let mut cap_ctx = base_guard_ctx();
        cap_ctx.daily_switches_used = 2;
        let d6 = apply_hard_guards(&sample_judge("GO", "grid_wide", 88), &sample_bear("LOW"), &cap_ctx);
        assert_eq!(d6.final_verdict, "NO_GO");
    }

    #[test]
    fn brier_score_and_calibration_require_20_resolved_samples() {
        assert!((compute_brier_score(80, true) - 0.04).abs() < 1e-9);
        assert!((compute_brier_score(80, false) - 0.64).abs() < 1e-9);

        let mut recs = Vec::new();
        for i in 0..19 {
            recs.push(LocalAiOutcomeRecord {
                run_unix: 1_000 + i,
                target_plan: "grid_std".to_string(),
                target_symbol: "SOL".to_string(),
                verdict: "GO".to_string(),
                raw_confidence: 80,
                hit_24h: Some(i % 2 == 0),
                ..Default::default()
            });
        }
        let st19 = compute_local_calibration(&recs);
        assert_eq!(st19.resolved_count, 19);
        assert!((st19.calibration_factor - 1.0).abs() < 1e-9);
        assert!((calibrate_confidence(80, &st19) - 80.0).abs() < 1e-9);

        // Add 20th record -> calibration activates (10 hits / 20 = 50%, mean conf 80% -> factor 0.625)
        recs.push(LocalAiOutcomeRecord {
            run_unix: 2_000,
            target_plan: "grid_std".to_string(),
            target_symbol: "SOL".to_string(),
            verdict: "GO".to_string(),
            raw_confidence: 80,
            hit_24h: Some(false),
            ..Default::default()
        });
        let st20 = compute_local_calibration(&recs);
        assert_eq!(st20.resolved_count, 20);
        assert!((st20.hit_rate_pct - 50.0).abs() < 1e-6);
        assert!((st20.calibration_factor - 0.625).abs() < 1e-6);
        assert!((calibrate_confidence(80, &st20) - 50.0).abs() < 1e-6);
        assert!(st20.brier_score.is_some());
    }

    async fn spawn_mock_http_server(
        responses: Vec<(u16, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for (code, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let reason = match code {
                    200 => "OK",
                    429 => "Too Many Requests",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let reply = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn call_gemini_json_parses_fenced_json_usage_trims_key_and_retries_429() {
        let ok_body = serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": "```json\n{\"market_summary\":\"レンジ推移\",\"dominant_regime\":\"RANGE\",\"key_catalysts\":[\"ETF\"],\"favored_coins\":[\"SOL\"]}\n```"
                    }]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 1200,
                "candidatesTokenCount": 250,
                "thoughtsTokenCount": 50,
                "totalTokenCount": 1500
            }
        })
        .to_string();

        // Capture raw HTTP request to confirm x-goog-api-key is trimmed and NOT in query string
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_headers = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let ch_clone = captured_headers.clone();
        let ok_clone = ok_body.clone();
        let srv_handle = tokio::spawn(async move {
            for (idx, (code, body)) in [
                (200u16, ok_clone.clone()),
                (429, r#"{"error":{"message":"quota exceeded 1","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
                (429, r#"{"error":{"message":"quota exceeded 2","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
                (200, ok_clone),
                (429, r#"{"error":{"message":"still limited","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
                (429, r#"{"error":{"message":"still limited","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
                (429, r#"{"error":{"message":"still limited","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
            ]
            .into_iter()
            .enumerate()
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if idx == 0 {
                    *ch_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                }
                let reason = if code == 200 { "OK" } else { "Too Many Requests" };
                let reply = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let base_url = format!("http://{addr}");

        let client = build_gemini_http_client(GEMINI_DEFAULT_TIMEOUT_SECS).unwrap();
        let (parsed, usage) = call_gemini_json::<AnalystOutput>(
            &client,
            &base_url,
            "  secret-test-key \r\n",
            "gemini-3.8-flash",
            "sys",
            &json!({"x": 1}),
        )
        .await
        .unwrap();
        assert_eq!(parsed.dominant_regime, "RANGE");
        assert_eq!(usage.prompt_tokens, 1200);
        assert_eq!(usage.output_tokens, 300);
        assert_eq!(usage.total_tokens, 1500);
        assert!(usage.estimated_cost_usd > 0.0);

        let raw_req = captured_headers.lock().unwrap().to_ascii_lowercase();
        assert!(raw_req.contains("x-goog-api-key: secret-test-key\r\n"));
        assert!(!raw_req.contains("?key="));

        // 429 retries up to 2 times (2x 429 -> 3rd attempt 200 succeeds)
        let (parsed_retry, _) = call_gemini_json_with_retry_delays::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &base_url,
                api_key: "secret-test-key",
            },
            "gemini-3.8-flash",
            "Analyst",
            "sys",
            &json!({"x": 2}),
            &[5, 5],
        )
        .await
        .unwrap();
        assert_eq!(parsed_retry.dominant_regime, "RANGE");

        // 3 consecutive 429s fail closed as RateLimited cleanly without leaking secret key
        let err = call_gemini_json_with_retry_delays::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &base_url,
                api_key: "secret-test-key",
            },
            "gemini-3.8-flash",
            "Analyst",
            "sys",
            &json!({"x": 3}),
            &[5, 5],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GeminiCallError::RateLimited(_)));
        assert!(!err.to_string().contains("secret-test-key"));
        srv_handle.abort();
    }

    #[tokio::test]
    async fn call_gemini_json_retries_5xx_500_503_and_includes_500_char_body() {
        let long_pad = "Z".repeat(600);
        let overload_body = r#"{
  "error": {
    "code": 503,
    "message": "This model is currently experiencing high demand. Spikes in demand are usually temporary. Please try again later.",
    "status": "UNAVAILABLE"
  }
}"#;
        let non_json_500 = format!("Internal Proxy Error: {long_pad}");
        let ok_body = serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": "{\"verdict\":\"NO_GO\",\"target_plan\":\"cash_wait\",\"target_symbol\":\"SOL\",\"confidence\":55,\"thesis\":\"High volatility\",\"invalidation\":\"ATR drops\",\"counterparty_risk\":\"Perp risk\",\"unpaid_risks\":[]}"
                    }]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 50,
                "totalTokenCount": 150
            }
        })
        .to_string();

        // 3 consecutive 503/500s -> exhausts 2 retries (3 total attempts) cleanly with body snippet
        let (base_url_fail, handle_fail) = spawn_mock_http_server(vec![
            (503, overload_body.to_string()),
            (500, non_json_500.clone()),
            (500, non_json_500),
        ])
        .await;
        let client = reqwest::Client::new();
        let err = call_gemini_json_with_retry_delays::<JudgeOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &base_url_fail,
                api_key: "secret-k",
            },
            "gemini-4-hydrogen",
            "Judge",
            "sys",
            &json!({}),
            &[5, 5],
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, GeminiCallError::ServerError(_)));
        assert!(msg.contains("[Judge / gemini-4-hydrogen] HTTP 500:"));
        assert!(msg.contains("Internal Proxy Error:"));
        assert!(msg.ends_with("..."));
        assert!(!msg.contains("secret-k"));
        handle_fail.abort();

        // 2 consecutive 503s followed by 200 -> succeeds on 3rd attempt
        let (base_url_ok, handle_ok) = spawn_mock_http_server(vec![
            (503, overload_body.to_string()),
            (503, overload_body.to_string()),
            (200, ok_body),
        ])
        .await;
        let (parsed, usage) = call_gemini_json_with_retry_delays::<JudgeOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &base_url_ok,
                api_key: "secret-k",
            },
            "gemini-4-hydrogen",
            "Judge",
            "sys",
            &json!({}),
            &[5, 5],
        )
        .await
        .unwrap();
        assert_eq!(parsed.verdict, "NO_GO");
        assert_eq!(usage.total_tokens, 150);
        handle_ok.abort();
    }

    #[tokio::test]
    async fn call_gemini_json_retries_timeout_and_connect_errors_with_source_chain() {
        // 1. Timeout error: slow server sleeps 250ms while client timeout is 60ms (3 total attempts)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let att_srv = attempts.clone();
        let slow_handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                att_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                });
            }
        });
        let timeout_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(60))
            .build()
            .unwrap();
        let err_to = call_gemini_json_with_retry_delays::<JudgeOutput>(
            GeminiEndpoint {
                client: &timeout_client,
                base_url: &format!("http://{addr}"),
                api_key: "secret-timeout-key",
            },
            "gemini-3.8-flash",
            "Analyst",
            "sys",
            &json!({}),
            &[5, 5],
        )
        .await
        .unwrap_err();
        let msg_to = err_to.to_string();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(matches!(err_to, GeminiCallError::Transport(_)));
        assert!(msg_to.contains("[Analyst / gemini-3.8-flash]"));
        assert!(msg_to.contains("timeout"));
        assert!(!msg_to.contains("secret-timeout-key"));
        slow_handle.abort();

        // 2. Connect error: bind an ephemeral port, drop listener, then call closed port -> is_connect()
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let conn_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(500))
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let err_conn = call_gemini_json_with_retry_delays::<JudgeOutput>(
            GeminiEndpoint {
                client: &conn_client,
                base_url: &format!("http://127.0.0.1:{closed_port}"),
                api_key: "secret-conn-key",
            },
            "gemini-3.8-flash",
            "Analyst",
            "sys",
            &json!({}),
            &[5, 5],
        )
        .await
        .unwrap_err();
        let msg_conn = err_conn.to_string();
        assert!(matches!(err_conn, GeminiCallError::Transport(_)));
        assert!(msg_conn.contains("connect"));
        assert!(msg_conn.contains(" -> "));
        assert!(!msg_conn.contains("secret-conn-key"));
    }

    async fn spawn_routed_debate_mock_server(
        judge_primary_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        judge_fallback_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let jp = judge_primary_attempts.clone();
                let jf = judge_fallback_attempts.clone();
                tokio::spawn(async move {
                    let mut req_bytes = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        req_bytes.extend_from_slice(&chunk[..n]);
                        let txt = String::from_utf8_lossy(&req_bytes);
                        if let Some(hdr_end) = txt.find("\r\n\r\n") {
                            let headers = &txt[..hdr_end];
                            let content_len = headers
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if req_bytes.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&req_bytes).into_owned();
                    let wrap = |inner: Value| {
                        serde_json::json!({
                            "candidates": [{ "content": { "parts": [{ "text": inner.to_string() }] } }],
                            "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 30, "totalTokenCount": 80 }
                        })
                        .to_string()
                    };
                    let body_json: Value = req
                        .split_once("\r\n\r\n")
                        .and_then(|(_, b)| serde_json::from_str(b).ok())
                        .unwrap_or(Value::Null);
                    let req_thinking = body_json
                        .pointer("/generationConfig/thinkingConfig/thinkingLevel")
                        .and_then(|v| v.as_str());
                    let (code, body) = if !req.contains("必ず自然な日本語") {
                        (500, "prompt must require Japanese".to_string())
                    } else if req.contains("市場アナリスト (Analyst)") {
                        assert_eq!(req_thinking, Some("LOW"));
                        (
                            200,
                            wrap(json!({
                                "market_summary": "レンジ推移",
                                "dominant_regime": "RANGE",
                                "key_catalysts": ["ETF"],
                                "favored_coins": ["SOL"]
                            })),
                        )
                    } else if req.contains("強気ストラテジスト (Bull)") {
                        assert_eq!(req_thinking, Some("MEDIUM"));
                        (
                            200,
                            wrap(json!({
                                "recommended_plan": "grid_std",
                                "target_symbol": "SOL",
                                "thesis": "落ち着いたレンジ相場",
                                "expected_edge": "Maker スプレッド収益",
                                "catalysts": ["ATR安定"]
                            })),
                        )
                    } else if req.contains("リスク監査官 (Bear)") {
                        assert_eq!(req_thinking, Some("HIGH"));
                        (
                            200,
                            wrap(json!({
                                "severity": "LOW",
                                "major_risks": [],
                                "funding_and_news_concerns": "特段の過熱なし",
                                "recommended_caution": "レバレッジ 2x 以下を維持"
                            })),
                        )
                    } else if req.contains("models/gemini-4-hydrogen:generateContent") {
                        assert_eq!(req_thinking, Some("XHIGH"));
                        jp.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            503,
                            r#"{"error":{"code":503,"message":"Model overloaded","status":"UNAVAILABLE"}}"#.to_string(),
                        )
                    } else if req.contains("models/gemini-3.8-flash:generateContent")
                        && req.contains("最終投資委員会ジャッジ (Judge)")
                    {
                        assert_eq!(req_thinking, Some("XHIGH"));
                        jf.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            200,
                            wrap(json!({
                                "verdict": "GO",
                                "target_plan": "grid_std",
                                "target_symbol": "SOL",
                                "confidence": 82,
                                "thesis": "代替モデル裁定: レンジ帯の標準グリッドが妥当",
                                "invalidation": "BTC が 1 時間で 3% 超急落した場合",
                                "counterparty_risk": "無期限先物の流動性・スプレッド拡大",
                                "unpaid_risks": []
                            })),
                        )
                    } else {
                        (500, "unexpected route".to_string())
                    };
                    let reason = if code == 200 { "OK" } else { "Service Unavailable" };
                    let reply = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    async fn spawn_capturing_mock_http_server(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_srv = captured.clone();
        let handle = tokio::spawn(async move {
            for (code, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = sock.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&chunk[..n]);
                    let txt = String::from_utf8_lossy(&req_bytes);
                    if let Some(hdr_end) = txt.find("\r\n\r\n") {
                        let headers = &txt[..hdr_end];
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        if req_bytes.len() >= hdr_end + 4 + content_len {
                            let body_slice = &req_bytes[hdr_end + 4..hdr_end + 4 + content_len];
                            if let Ok(val) = serde_json::from_slice::<Value>(body_slice) {
                                cap_srv.lock().unwrap().push(val);
                            }
                            break;
                        }
                    }
                }
                let reason = match code {
                    200 => "OK",
                    400 => "Bad Request",
                    429 => "Too Many Requests",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let reply = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), captured, handle)
    }

    #[tokio::test]
    async fn call_gemini_json_with_thinking_handles_levels_budgets_thought_parts_and_400_fallback() {
        let client = reqwest::Client::new();
        let ok_with_thought = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "internal chain of thought {broken json" },
                        { "text": "{\"market_summary\":\"OK\",\"dominant_regime\":\"RANGE\",\"key_catalysts\":[],\"favored_coins\":[\"SOL\"]}" }
                    ]
                }
            }],
            "usageMetadata": { "promptTokenCount": 100, "candidatesTokenCount": 40, "thoughtsTokenCount": 25, "totalTokenCount": 165 }
        })
        .to_string();

        // 1. Auto omits thinkingConfig and skips thought:true part during extraction
        let (url1, cap1, h1) =
            spawn_capturing_mock_http_server(vec![(200, ok_with_thought.clone())]).await;
        let (parsed1, usage1, lvl1) = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url1,
                api_key: "k",
            },
            "gemini-4-hydrogen",
            "Analyst",
            "sys",
            &json!({}),
            AiThinkingLevel::Auto,
            &[5],
        )
        .await
        .unwrap();
        assert_eq!(parsed1.dominant_regime, "RANGE");
        assert_eq!(lvl1, AiThinkingLevel::Auto);
        assert_eq!(usage1.output_tokens, 65);
        assert!(cap1.lock().unwrap()[0]
            .pointer("/generationConfig/thinkingConfig")
            .is_none());
        h1.abort();

        // 2. High on modern model sends thinkingLevel=HIGH
        let (url2, cap2, h2) =
            spawn_capturing_mock_http_server(vec![(200, ok_with_thought.clone())]).await;
        let (_, _, lvl2) = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url2,
                api_key: "k",
            },
            "gemini-4-hydrogen",
            "Analyst",
            "sys",
            &json!({}),
            AiThinkingLevel::High,
            &[5],
        )
        .await
        .unwrap();
        assert_eq!(lvl2, AiThinkingLevel::High);
        assert_eq!(
            cap2.lock().unwrap()[0].pointer("/generationConfig/thinkingConfig/thinkingLevel"),
            Some(&json!("HIGH"))
        );
        h2.abort();

        // Legacy models share the high budget when xhigh is requested.
        assert_eq!(
            thinking_attempt_ladder("gemini-2.5-flash", AiThinkingLevel::Xhigh),
            vec![
                (AiThinkingLevel::High, Some(json!({ "thinkingBudget": 24576 }))),
                (AiThinkingLevel::Auto, None),
            ]
        );

        // 3. Medium on legacy gemini-2.5-* sends thinkingBudget=8192
        let (url3, cap3, h3) =
            spawn_capturing_mock_http_server(vec![(200, ok_with_thought.clone())]).await;
        let (_, _, lvl3) = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url3,
                api_key: "k",
            },
            "gemini-2.5-pro",
            "Analyst",
            "sys",
            &json!({}),
            AiThinkingLevel::Medium,
            &[5],
        )
        .await
        .unwrap();
        assert_eq!(lvl3, AiThinkingLevel::Medium);
        assert_eq!(
            cap3.lock().unwrap()[0].pointer("/generationConfig/thinkingConfig/thinkingBudget"),
            Some(&json!(8192))
        );
        h3.abort();

        // 4. Xhigh unsupported (400 mentioning thinking) falls back XHIGH -> HIGH -> succeeds
        let (url4, cap4, h4) = spawn_capturing_mock_http_server(vec![
            (
                400,
                r#"{"error":{"code":400,"message":"Thinking level XHIGH is not supported for this model.","status":"INVALID_ARGUMENT"}}"#
                    .to_string(),
            ),
            (200, ok_with_thought.clone()),
        ])
        .await;
        let (_, _, lvl4) = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url4,
                api_key: "k",
            },
            "gemini-4-carbon",
            "Judge",
            "sys",
            &json!({}),
            AiThinkingLevel::Xhigh,
            &[5],
        )
        .await
        .unwrap();
        assert_eq!(lvl4, AiThinkingLevel::High);
        {
            let reqs = cap4.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(
                reqs[0].pointer("/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&json!("XHIGH"))
            );
            assert_eq!(
                reqs[1].pointer("/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&json!("HIGH"))
            );
        }
        h4.abort();

        // 5. High unsupported (400 mentioning thinking) falls back HIGH -> Auto (no thinkingConfig)
        let (url5, cap5, h5) = spawn_capturing_mock_http_server(vec![
            (
                400,
                r#"{"error":{"code":400,"message":"Thinking is not supported for this model.","status":"INVALID_ARGUMENT"}}"#
                    .to_string(),
            ),
            (200, ok_with_thought),
        ])
        .await;
        let (_, _, lvl5) = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url5,
                api_key: "k",
            },
            "gemini-3.8-flash",
            "Bull",
            "sys",
            &json!({}),
            AiThinkingLevel::High,
            &[5],
        )
        .await
        .unwrap();
        assert_eq!(lvl5, AiThinkingLevel::Auto);
        {
            let reqs = cap5.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(
                reqs[0].pointer("/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&json!("HIGH"))
            );
            assert!(reqs[1].pointer("/generationConfig/thinkingConfig").is_none());
        }
        h5.abort();

        // 6. Unrelated 400 (API key invalid) must NOT retry or downgrade
        let (url6, cap6, h6) = spawn_capturing_mock_http_server(vec![(
            400,
            r#"{"error":{"code":400,"message":"API key not valid.","status":"INVALID_ARGUMENT"}}"#
                .to_string(),
        )])
        .await;
        let err6 = call_gemini_json_with_thinking::<AnalystOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &url6,
                api_key: "k",
            },
            "gemini-4-hydrogen",
            "Analyst",
            "sys",
            &json!({}),
            AiThinkingLevel::High,
            &[5],
        )
        .await
        .unwrap_err();
        assert!(matches!(err6, GeminiCallError::Transport(_)));
        assert_eq!(cap6.lock().unwrap().len(), 1);
        h6.abort();
    }

    #[tokio::test]
    async fn committee_requests_one_rebuttal_for_an_actionable_bull_and_serious_bear_risk() {
        use axum::{extract::Path, http::StatusCode, routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        for (severity, plan, rebuttal_expected, rebuttal_works) in [
            ("LOW", "grid_std", false, true),
            ("HIGH", "cash_wait", false, true),
            ("CRITICAL", "grid_std", true, true),
            ("HIGH", "grid_std", true, false),
        ] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let app = Router::new().route("/models/{method}", post(
                move |Path(method): Path<String>, Json(request): Json<Value>| {
                    let captured = captured.clone();
                    async move {
                        let (model, operation) = method.split_once(':').unwrap();
                        assert_eq!(operation, "streamGenerateContent");
                        let payload: Value = serde_json::from_str(
                            request.pointer("/contents/0/parts/0/text").unwrap().as_str().unwrap()
                        ).unwrap();
                        let is_rebuttal = model == "bull" && payload.get("bear").is_some();
                        let role = if is_rebuttal { "rebuttal" } else { model };
                        captured.lock().unwrap().push((role.to_string(), payload));
                        let inner = match role {
                            "analyst" => json!({ "market_summary": "レンジ内の推移" }),
                            "bull" => json!({
                                "recommended_plan": plan, "target_symbol": "SOL",
                                "thesis": "板の厚い価格帯でレンジを取る", "expected_edge": "指値の往復収益"
                            }),
                            "bear" => json!({
                                "severity": severity, "major_risks": ["下限割れ"],
                                "recommended_caution": "急落時に注意"
                            }),
                            "rebuttal" if rebuttal_works => {
                                assert_eq!(request.pointer("/generationConfig/thinkingConfig/thinkingLevel"), Some(&json!("MEDIUM")));
                                json!({
                                    "verdict": "GO_SMALLER", "risk": "下限割れ",
                                    "rationale": "下限からの反発を確認できる場合に限る",
                                    "invalidation": "直近安値を割る"
                                })
                            }
                            "rebuttal" => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                                "error": { "code":503, "message":"Temporarily unavailable" }
                            }))),
                            "judge" => json!({
                                "verdict": "GO_SMALLER", "target_plan": "grid_std", "target_symbol": "SOL"
                            }),
                            _ => panic!("Unknown mock model {model}"),
                        };
                        (StatusCode::OK, Json(json!({
                            "candidates": [{"content": {"parts": [{"text": inner.to_string()}]}}],
                            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
                        })))
                    }
                },
            ));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
            let activity = crate::ai_activity::AiActivity::default();
            let log = activity.begin(crate::ai_activity::AiFeature::Debate, "議論開始");
            let result = run_committee_debate_with_delays(
                GeminiEndpoint { client: &client, base_url: &base_url, api_key: "mock-api-key" },
                &AiCommitteeModels {
                    analyst: "analyst".into(), bull: "bull".into(), bear: "bear".into(),
                    judge: "judge".into(), fallback: Some("should-not-be-used".into()),
                },
                &AiCommitteeThinking { bull: AiThinkingLevel::Medium, ..Default::default() },
                &AiMarketContextPack::default(),
                &[],
                &[],
                Some(&log),
            ).await.unwrap();

            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), if rebuttal_expected { 5 } else { 4 });
            let (last_role, judge_input) = requests.last().unwrap();
            assert_eq!(last_role, "judge");
            let log_json = serde_json::to_string(&activity).unwrap();
            assert_eq!(log_json.contains("Bull rebuttal"), rebuttal_expected);
            if rebuttal_expected {
                let (role, payload) = &requests[3];
                assert_eq!(role, "rebuttal");
                assert_eq!(payload["bear"]["major_risks"][0], "下限割れ");
                assert_eq!(payload["bull"]["recommended_plan"], plan);
            }
            if rebuttal_expected && rebuttal_works {
                let reply = result.bull_rebuttal.unwrap();
                assert_eq!(reply.verdict, BullRebuttalVerdict::GoSmaller);
                assert_eq!(judge_input["bull_rebuttal"]["invalidation"], "直近安値を割る");
                assert_eq!(result.usage.total_tokens, 25);
            } else {
                assert!(result.bull_rebuttal.is_none());
                assert!(judge_input.get("bull_rebuttal").is_none());
                assert_eq!(result.usage.total_tokens, 20);
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn four_stage_debate_falls_back_on_judge_503_and_never_retries_429() {
        let jp = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let jf = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (base_url, handle) = spawn_routed_debate_mock_server(jp.clone(), jf.clone()).await;

        let client = reqwest::Client::new();
        let models = AiCommitteeModels {
            analyst: "gemini-3.8-flash".to_string(),
            bull: "gemini-3.8-flash".to_string(),
            bear: "gemini-3.8-flash".to_string(),
            judge: "gemini-4-hydrogen".to_string(),
            fallback: Some("gemini-3.8-flash".to_string()),
        };
        let thinking = AiCommitteeThinking {
            analyst: AiThinkingLevel::Low,
            bull: AiThinkingLevel::Medium,
            bear: AiThinkingLevel::High,
            judge: AiThinkingLevel::Xhigh,
        };
        let res = run_committee_debate_with_delays(
            GeminiEndpoint {
                client: &client,
                base_url: &base_url,
                api_key: "secret-k",
            },
            &models,
            &thinking,
            &AiMarketContextPack::default(),
            &[5],
            &[5],
            None,
        )
        .await
        .unwrap();
        assert_eq!(jp.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(jf.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(res.used_models.judge, "gemini-3.8-flash");
        assert_eq!(res.used_thinking, thinking);
        assert_eq!(
            res.fallback_notes,
            vec!["Judge: gemini-4-hydrogen -> gemini-3.8-flash (503 fallback)".to_string()]
        );
        assert_eq!(res.judge.verdict, "GO");
        handle.abort();

        // HTTP 429 retries according to schedule (here 2 retries = 3 attempts) and NEVER falls back
        let (rl_url, rl_handle) = spawn_mock_http_server(vec![
            (429, r#"{"error":{"code":429,"message":"Rate limit exceeded","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
            (429, r#"{"error":{"code":429,"message":"Rate limit exceeded","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
            (429, r#"{"error":{"code":429,"message":"Rate limit exceeded","status":"RESOURCE_EXHAUSTED"}}"#.to_string()),
            (200, "should-never-be-called".to_string()),
        ])
        .await;
        let err = call_gemini_stage_with_fallback::<JudgeOutput>(
            GeminiEndpoint {
                client: &client,
                base_url: &rl_url,
                api_key: "secret-k",
            },
            GeminiStageRetry {
                stage: "Judge",
                primary_model: "gemini-4-hydrogen",
                fallback_model: Some("gemini-3.8-flash"),
                thinking_level: AiThinkingLevel::Auto,
                primary_delays_ms: &[5, 5],
                fallback_delays_ms: &[5],
            },
            "sys",
            &json!({}),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GeminiCallError::RateLimited(_)));
        assert!(err.to_string().contains("[Judge / gemini-4-hydrogen] HTTP 429 RESOURCE_EXHAUSTED:"));
        rl_handle.abort();
    }

    #[test]
    fn outcome_hit_evaluates_live_equity_and_dry_run_bands() {
        assert!(evaluate_outcome_hit("GO", "grid_std", 200.0, 1.5, 2.0));
        assert!(!evaluate_outcome_hit("GO", "grid_std", 200.0, -0.8, 2.0));
        assert!(evaluate_outcome_hit("GO", "grid_tight", 0.0, 0.0, 3.0));
        assert!(!evaluate_outcome_hit("GO", "grid_tight", 0.0, 0.0, 5.5));
        assert!(evaluate_outcome_hit("GO", "cash_wait", 200.0, 0.0, -3.0));
        assert!(evaluate_outcome_hit("NO_GO", "grid_wide", 200.0, -0.2, -5.0));
    }
}
