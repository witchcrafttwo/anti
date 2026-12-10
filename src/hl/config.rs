use std::{env, path::PathBuf, str::FromStr};

use alloy::{primitives::Address, signers::local::PrivateKeySigner};
use anyhow::{bail, Context, Result};

use crate::ai_committee::{
    AiCommitteeModels, AiCommitteeSettings, AiCommitteeThinking, AiThinkingLevel,
    AI_MAX_DEBATE_INTERVAL_SECS, AI_MAX_LEVERAGE, AI_MIN_DEBATE_INTERVAL_SECS,
};

pub const MONITORED_HL_COINS: &[&str] = &["SOL", "ETH", "BTC", "DOGE", "XRP", "SUI", "HYPE"];
pub const MN_UNIVERSE_COINS: &[&str] = &[
    "BTC", "ETH", "SOL", "XRP", "DOGE", "SUI", "LINK", "ADA", "AAVE", "BNB", "UNI", "NEAR",
];
pub const MAX_HL_LEVERAGE: u32 = 40;
pub const MAX_HL_MN_LEVERAGE: u32 = 3;
pub const MAX_HL_MACRO_TREND_LEVERAGE: u32 = 3;
pub const MAX_HL_CASH_CARRY_LEVERAGE: u32 = 2;
pub const CASH_CARRY_ELIGIBLE_COINS: &[&str] = &["HYPE", "BTC", "ETH", "SOL"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Pretty,
    Json,
}

impl LogFormat {
    fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pretty" | "text" | "" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            other => bail!("Unsupported LOG_FORMAT '{other}'. Expected 'pretty' or 'json'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlExecutionMode {
    DryRun,
    Live,
}

impl HlExecutionMode {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "dry_run" | "dry-run" | "dryrun" | "off" => Ok(Self::DryRun),
            "live" | "on" | "prod" => Ok(Self::Live),
            other => bail!("Unsupported HL_EXECUTION_MODE '{other}'. Expected 'dry_run' or 'live'"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DryRun => "DRY_RUN",
            Self::Live => "LIVE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlStrategyMode {
    Grid,
    DirectionalGrid,
    DynamicMm,
    MarketNeutral,
    ShortTermReversal,
    AutoPredict,
    AiCommittee,
    MacroTrend,
    WickCatcher,
    DipBuyer,
    BbReversion,
    PairTrade,
    Funding,
    CashCarry,
    Trend,
}

impl HlStrategyMode {
    pub fn from_str_loose(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "directional_grid" | "directional-grid" | "biased_grid" | "biased-grid"
            | "dir_grid" => Self::DirectionalGrid,
            "mm" | "dynamic_mm" | "dynamic-mm" | "market_making" => Self::DynamicMm,
            "market_neutral" | "market-neutral" | "mn" | "neutral" => Self::MarketNeutral,
            "short_term_reversal" | "short-term-reversal" | "reversal" | "mn_rev"
            | "rev_24h" | "rev_48h" => Self::ShortTermReversal,
            "auto_predict" | "auto-predict" | "predict" | "ai_predict" | "autopilot" => {
                Self::AutoPredict
            }
            "ai_committee" | "ai-committee" | "committee" | "ai_debate" | "ai" => {
                Self::AiCommittee
            }
            "macro_trend" | "macro-trend" | "tsmom" | "long_trend" => Self::MacroTrend,
            "wick_catcher" | "wick-catcher" | "wick" | "cascade" => Self::WickCatcher,
            "dip_buyer" | "dip-buyer" | "dip" | "rsi_ema" => Self::DipBuyer,
            "bb_reversion" | "bb-reversion" | "bb" | "bollinger" => Self::BbReversion,
            "pair_trade" | "pair-trade" | "pair" | "stat_arb" => Self::PairTrade,
            "funding" | "fr" => Self::Funding,
            "cash_carry" | "cash-carry" | "carry" | "dn_fr" | "spot_perp" => Self::CashCarry,
            "trend" | "breakout" => Self::Trend,
            _ => Self::Grid,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::DirectionalGrid => "directional_grid",
            Self::DynamicMm => "mm",
            Self::MarketNeutral => "market_neutral",
            Self::ShortTermReversal => "short_term_reversal",
            Self::AutoPredict => "auto_predict",
            Self::AiCommittee => "ai_committee",
            Self::MacroTrend => "macro_trend",
            Self::WickCatcher => "wick_catcher",
            Self::DipBuyer => "dip_buyer",
            Self::BbReversion => "bb_reversion",
            Self::PairTrade => "pair_trade",
            Self::Funding => "funding",
            Self::CashCarry => "cash_carry",
            Self::Trend => "trend",
        }
    }

    pub fn live_leverage_limit(self) -> u32 {
        match self {
            Self::MarketNeutral | Self::ShortTermReversal => MAX_HL_MN_LEVERAGE,
            Self::MacroTrend
            | Self::WickCatcher
            | Self::DipBuyer
            | Self::BbReversion
            | Self::PairTrade
            | Self::AutoPredict => MAX_HL_MACRO_TREND_LEVERAGE,
            Self::CashCarry => MAX_HL_CASH_CARRY_LEVERAGE,
            Self::AiCommittee | Self::Funding => AI_MAX_LEVERAGE,
            _ => MAX_HL_LEVERAGE,
        }
    }

    pub fn supports_ai_placement(self) -> bool {
        matches!(self,
            Self::Grid | Self::DirectionalGrid | Self::DynamicMm | Self::MarketNeutral
            | Self::ShortTermReversal | Self::AutoPredict | Self::AiCommittee
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Grid => "低レバ Perp グリッド",
            Self::DirectionalGrid => "トレンド方向限定グリッド (EMA168)",
            Self::DynamicMm => "在庫スキュー動的 MM",
            Self::MarketNeutral => "マーケットニュートラル (12銘柄)",
            Self::ShortTermReversal => "短期平均回帰バスケット (12銘柄 24-48h)",
            Self::AutoPredict => "相場予測・自動切替 (7銘柄 初動トレンド↔静穏グリッド)",
            Self::AiCommittee => "🧠 AI 議論・自動切替 (4段階 Gemini 議論 + ハードガード)",
            Self::MacroTrend => "長期マクロ順張り (7日+14日 TSMOM)",
            Self::WickCatcher => "暴落ヒゲ刈りスナイパー (-4%待ち伏せ)",
            Self::DipBuyer => "上昇押し目買い (RSI+EMA60)",
            Self::BbReversion => "ボリンジャー逆張りスキャル (BB 2.2σ)",
            Self::PairTrade => "ペアトレード / サヤ取り (対BTC両建て)",
            Self::Funding => "FR 金利獲得ショート",
            Self::CashCarry => "現物+Perp デルタ中立 FR刈り (Cash & Carry)",
            Self::Trend => "トレンド順張り (20hブレイク)",
        }
    }
}

pub fn normalize_hl_preset_id(raw: &str, strategy: HlStrategyMode) -> String {
    let lc = raw.trim().to_ascii_lowercase();
    match strategy {
        HlStrategyMode::DynamicMm => match lc.as_str() {
            "mm_defensive" | "defensive" => "mm_defensive".to_string(),
            _ => "mm_std".to_string(),
        },
        HlStrategyMode::MarketNeutral => match lc.as_str() {
            "mn_48h" | "48h" => "mn_48h".to_string(),
            _ => "mn_24h".to_string(),
        },
        HlStrategyMode::ShortTermReversal => match lc.as_str() {
            "rev_48h" | "48h" => "rev_48h".to_string(),
            _ => "rev_24h".to_string(),
        },
        HlStrategyMode::CashCarry => "cc_std".to_string(),
        _ => match lc.as_str() {
            "grid_tight" => "grid_tight".to_string(),
            "grid_wide" | "wide" => "grid_wide".to_string(),
            _ => "grid_std".to_string(),
        },
    }
}

#[derive(Debug, Clone)]
pub struct HlBotConfig {
    pub scan_interval_secs: u64,
    pub stale_timeout_secs: u64,
    pub live_state_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub execution_mode: HlExecutionMode,
    pub strategy_mode: HlStrategyMode,
    pub private_key: Option<String>,
    pub account_address: Option<Address>,
    pub symbol: String,
    pub leverage: u32,
    pub budget_usd: f64,
    pub preset_id: String,
    pub stop_loss_pct: f64,
    pub fr_min_apr_pct: f64,
    pub max_daily_orders: u32,
    pub gemini_api_key: Option<String>,
    pub gemini_timeout_secs: u64,
    pub ai_committee_settings: AiCommitteeSettings,
    pub ai_committee_auto_execute: bool,
    pub database_url: Option<String>,
    pub pg_equity_snapshot_secs: u64,
    pub pg_sim_snapshot_secs: u64,
    pub dashboard_hub_url: String,
}

impl HlBotConfig {
    pub fn from_env() -> Result<Self> {
        let scan_interval_secs = parse_env("HL_SCAN_INTERVAL_SECS", 15u64)?.max(5);
        let stale_timeout_secs = parse_env("STALE_TIMEOUT_SECS", 90u64)?;
        let live_state_path = PathBuf::from(env_or_default(
            "HL_LIVE_STATE_PATH",
            "data/hl/hyperliquid_live_state.json",
        ));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        let execution_mode =
            HlExecutionMode::from_env_str(&env_or_default("HL_EXECUTION_MODE", "dry_run"))?;
        let strategy_mode =
            HlStrategyMode::from_str_loose(&env_or_default("HL_STRATEGY_MODE", "grid"));

        let private_key = parse_optional_private_key("HL_PRIVATE_KEY")?;
        let account_address = parse_optional_address("HL_ACCOUNT_ADDRESS")?;

        let sym_raw = env_or_default("HL_SYMBOL", "SOL").to_ascii_uppercase();
        let symbol = if MONITORED_HL_COINS.contains(&sym_raw.as_str()) {
            sym_raw
        } else {
            "SOL".to_string()
        };
        let leverage = parse_env("HL_LEVERAGE", 2u32)?.clamp(1, MAX_HL_LEVERAGE);
        let budget_usd = parse_env("HL_BUDGET_USD", 30.0f64)?.max(10.0);
        let preset_raw = env_or_default("HL_PRESET", "grid_std");
        let preset_id = normalize_hl_preset_id(&preset_raw, strategy_mode);
        let stop_loss_pct = parse_env("HL_STOP_LOSS_PCT", 12.0f64)?.clamp(3.0, 35.0);
        let fr_min_apr_pct = parse_env("HL_FR_MIN_APR_PCT", 25.0f64)?.clamp(5.0, 200.0);
        let max_daily_orders = parse_env("HL_MAX_DAILY_ORDERS", 300u32)?.clamp(20, 2000);
        let gemini_api_key = parse_optional_env_string("GEMINI_API_KEY");
        let gemini_timeout_secs = parse_env(
            "GEMINI_TIMEOUT_SECS",
            crate::ai_committee::GEMINI_DEFAULT_TIMEOUT_SECS,
        )?
        .clamp(10, 600);
        let ai_committee_settings = AiCommitteeSettings {
            models: AiCommitteeModels {
                analyst: env_or_default("AI_MODEL_ANALYST", "gemini-3.8-flash"),
                bull: env_or_default("AI_MODEL_BULL", "gemini-3.8-flash"),
                bear: env_or_default("AI_MODEL_BEAR", "gemini-3.8-flash"),
                judge: env_or_default("AI_MODEL_JUDGE", "gemini-4-hydrogen"),
                fallback: parse_optional_model_fallback_value(
                    env::var("AI_MODEL_FALLBACK").ok().as_deref(),
                    "gemini-3.8-flash",
                ),
            },
            thinking: AiCommitteeThinking {
                analyst: parse_thinking_level_env(
                    "AI_THINKING_ANALYST",
                    AiThinkingLevel::Auto,
                )?,
                bull: parse_thinking_level_env("AI_THINKING_BULL", AiThinkingLevel::Auto)?,
                bear: parse_thinking_level_env("AI_THINKING_BEAR", AiThinkingLevel::Auto)?,
                judge: parse_thinking_level_env("AI_THINKING_JUDGE", AiThinkingLevel::Auto)?,
            },
            debate_interval_secs: parse_env("AI_DEBATE_INTERVAL_SECS", 14_400u64)?
                .clamp(AI_MIN_DEBATE_INTERVAL_SECS, AI_MAX_DEBATE_INTERVAL_SECS),
        };
        let ai_committee_auto_execute = parse_env_bool("AI_COMMITTEE_AUTO_EXECUTE", false)?;
        let database_url = parse_optional_env_string("DATABASE_URL");
        let pg_equity_snapshot_secs =
            parse_env("PG_EQUITY_SNAPSHOT_SECS", 300u64)?.clamp(30, 86_400);
        let pg_sim_snapshot_secs = parse_env("PG_SIM_SNAPSHOT_SECS", 900u64)?.clamp(60, 86_400);
        let dashboard_hub_url = env_or_default("DASHBOARD_HUB_URL", "http://defi-dashboard-hub:18080");

        Ok(Self {
            scan_interval_secs,
            stale_timeout_secs,
            live_state_path,
            dashboard_bind,
            log_format,
            execution_mode,
            strategy_mode,
            private_key,
            account_address,
            symbol,
            leverage,
            budget_usd,
            preset_id,
            stop_loss_pct,
            fr_min_apr_pct,
            max_daily_orders,
            gemini_api_key,
            gemini_timeout_secs,
            ai_committee_settings,
            ai_committee_auto_execute,
            database_url,
            pg_equity_snapshot_secs,
            pg_sim_snapshot_secs,
            dashboard_hub_url,
        })
    }
}

fn parse_optional_env_string(key: &str) -> Option<String> {
    let raw = env_or_default(key, "");
    if raw.is_empty() || raw.contains("YOUR_") {
        None
    } else {
        Some(raw)
    }
}

fn parse_optional_model_fallback_value(
    raw: Option<&str>,
    default_fallback: &str,
) -> Option<String> {
    let Some(val) = raw else {
        return Some(default_fallback.to_string());
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Some(default_fallback.to_string());
    }
    if trimmed.contains("YOUR_")
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "none" | "off" | "false" | "disabled"
        )
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_env_bool(key: &str, default: bool) -> Result<bool> {
    match env::var(key) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "" => Ok(default),
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => bail!("Invalid boolean for {key} ('{other}')"),
        },
        Err(_) => Ok(default),
    }
}

fn parse_optional_private_key(key: &str) -> Result<Option<String>> {
    let raw = env_or_default(key, "");
    if raw.is_empty() || raw.contains("YOUR_") || raw == "0x..." {
        return Ok(None);
    }
    PrivateKeySigner::from_str(&raw)
        .with_context(|| format!("Invalid {key} private key format"))?;
    Ok(Some(raw))
}

fn parse_optional_address(key: &str) -> Result<Option<Address>> {
    let raw = env_or_default(key, "");
    if raw.is_empty() || raw.contains("YOUR_") || raw == "0x..." {
        return Ok(None);
    }
    let addr = Address::from_str(&raw)
        .with_context(|| format!("Invalid {key} EVM address format"))?;
    Ok(Some(addr))
}

fn parse_thinking_level_env(key: &str, default: AiThinkingLevel) -> Result<AiThinkingLevel> {
    match env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(default);
            }
            AiThinkingLevel::parse_str(trimmed)
                .map_err(|e| anyhow::anyhow!("Invalid value for {key} ('{trimmed}'): {e}"))
        }
        Err(_) => Ok(default),
    }
}

fn env_or_default(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse_env<T: FromStr>(key: &str, default: T) -> Result<T>
where
    <T as FromStr>::Err: std::fmt::Display,
{
    match env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(default);
            }
            trimmed
                .parse::<T>()
                .map_err(|e| anyhow::anyhow!("Invalid value for {key} ('{trimmed}'): {e}"))
        }
        Err(_) => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_committee_mode_and_default_env_values_work() {
        assert_eq!(
            HlStrategyMode::from_str_loose("ai_committee"),
            HlStrategyMode::AiCommittee
        );
        assert_eq!(HlStrategyMode::AiCommittee.id(), "ai_committee");
        let cfg = HlBotConfig::from_env().unwrap();
        assert_eq!(cfg.gemini_timeout_secs, 120);
        let models = &cfg.ai_committee_settings.models;
        assert_eq!(models.analyst, "gemini-3.8-flash");
        assert_eq!(models.bull, "gemini-3.8-flash");
        assert_eq!(models.bear, "gemini-3.8-flash");
        assert_eq!(models.judge, "gemini-4-hydrogen");
        assert_eq!(models.fallback.as_deref(), Some("gemini-3.8-flash"));
        assert_eq!(
            parse_optional_model_fallback_value(None, "gemini-3.8-flash").as_deref(),
            Some("gemini-3.8-flash")
        );
        assert_eq!(
            parse_optional_model_fallback_value(Some(""), "gemini-3.8-flash").as_deref(),
            Some("gemini-3.8-flash")
        );
        assert_eq!(
            parse_optional_model_fallback_value(Some("none"), "gemini-3.8-flash"),
            None
        );
        assert_eq!(
            parse_optional_model_fallback_value(Some("OFF"), "gemini-3.8-flash"),
            None
        );
        assert_eq!(
            parse_optional_model_fallback_value(Some("gemini-2.5-flash"), "gemini-3.8-flash")
                .as_deref(),
            Some("gemini-2.5-flash")
        );
        assert_eq!(
            cfg.ai_committee_settings.thinking,
            AiCommitteeThinking::default()
        );
        assert_eq!(AiThinkingLevel::parse_str("auto").unwrap(), AiThinkingLevel::Auto);
        assert_eq!(AiThinkingLevel::parse_str("LOW").unwrap(), AiThinkingLevel::Low);
        assert_eq!(AiThinkingLevel::parse_str("medium").unwrap(), AiThinkingLevel::Medium);
        assert_eq!(AiThinkingLevel::parse_str("high").unwrap(), AiThinkingLevel::High);
        assert_eq!(AiThinkingLevel::parse_str("xhigh").unwrap(), AiThinkingLevel::Xhigh);
        assert!(AiThinkingLevel::parse_str("invalid").is_err());
        assert_eq!(cfg.ai_committee_settings.debate_interval_secs, 14_400);
        assert!(!cfg.ai_committee_auto_execute);
        assert_eq!(cfg.pg_equity_snapshot_secs, 300);
        assert_eq!(cfg.pg_sim_snapshot_secs, 900);
    }
}
