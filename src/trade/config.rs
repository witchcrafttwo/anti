use std::{env, path::PathBuf, str::FromStr};

use anyhow::{bail, Result};

#[derive(Debug, Clone)]
pub struct TradePairSpec {
    pub pair: &'static str,
    pub symbol: &'static str,
    pub label: &'static str,
}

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
pub enum TradeExecutionMode {
    DryRun,
    Live,
}

impl TradeExecutionMode {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "dry_run" | "dry-run" | "dryrun" | "off" => Ok(Self::DryRun),
            "live" | "on" | "prod" => Ok(Self::Live),
            other => bail!("Unsupported TRADE_EXECUTION_MODE '{other}'. Expected 'dry_run' or 'live'"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DryRun => "DRY_RUN",
            Self::Live => "LIVE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TradeBotConfig {
    pub exchange: String,
    pub scan_interval_secs: u64,
    pub capital_jpy: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub stale_timeout_secs: u64,
    pub state_path: PathBuf,
    pub live_state_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub pairs: Vec<TradePairSpec>,
    // Phase 2 live grid execution settings
    pub execution_mode: TradeExecutionMode,
    pub bitbank_api_key: Option<String>,
    pub bitbank_api_secret: Option<String>,
    pub live_pair: String,
    pub live_preset_id: String,
    pub live_budget_jpy: f64,
    pub live_max_daily_orders: u32,
    pub live_max_drawdown_pct: f64,
    pub live_auto_recenter: bool,
}

impl TradeBotConfig {
    pub fn from_env() -> Result<Self> {
        let exchange_raw = env_or_default("EXCHANGE", "bitbank");
        let exchange = exchange_raw.to_ascii_lowercase();
        if exchange != "bitbank" {
            bail!(
                "Unsupported EXCHANGE '{exchange_raw}' for trade-bot. Currently only 'bitbank' is supported."
            );
        }

        let scan_interval_secs = parse_env("TRADE_SCAN_INTERVAL_SECS", 15u64)?.max(5);
        let capital_jpy = parse_env("TRADE_CAPITAL_JPY", 5000.0f64)?.max(1000.0);
        let maker_fee_bps = parse_env("TRADE_MAKER_FEE_BPS", -2.0f64)?;
        let taker_fee_bps = parse_env("TRADE_TAKER_FEE_BPS", 12.0f64)?.max(0.0);
        let stale_timeout_secs = parse_env("STALE_TIMEOUT_SECS", 90u64)?;
        let state_path = PathBuf::from(env_or_default(
            "TRADE_STATE_PATH",
            "data/trade/bitbank_state.json",
        ));
        let live_state_path = PathBuf::from(env_or_default(
            "TRADE_LIVE_STATE_PATH",
            "data/trade/bitbank_live_state.json",
        ));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;
        let pairs = default_bitbank_pairs();

        let execution_mode =
            TradeExecutionMode::from_env_str(&env_or_default("TRADE_EXECUTION_MODE", "dry_run"))?;
        let bitbank_api_key = non_placeholder_secret("BITBANK_API_KEY");
        let bitbank_api_secret = non_placeholder_secret("BITBANK_API_SECRET");
        let live_pair_raw = env_or_default("TRADE_LIVE_PAIR", "eth_jpy").to_ascii_lowercase();
        let live_pair = if pairs.iter().any(|p| p.pair == live_pair_raw) {
            live_pair_raw
        } else {
            "eth_jpy".to_string()
        };
        let live_preset_raw = env_or_default("TRADE_LIVE_PRESET", "grid_std").to_ascii_lowercase();
        let live_preset_id = match live_preset_raw.as_str() {
            "grid_tight" => "grid_tight".to_string(),
            "grid_wide" => "grid_wide".to_string(),
            _ => "grid_std".to_string(),
        };
        let live_budget_jpy = parse_env("TRADE_LIVE_BUDGET_JPY", capital_jpy)?.max(1000.0);
        let live_max_daily_orders = parse_env("TRADE_LIVE_MAX_DAILY_ORDERS", 60u32)?.max(10);
        let live_max_drawdown_pct =
            parse_env("TRADE_LIVE_MAX_DRAWDOWN_PCT", 15.0f64)?.clamp(3.0, 50.0);
        let live_auto_recenter = parse_bool_env("TRADE_LIVE_AUTO_RECENTER", true);

        Ok(Self {
            exchange,
            scan_interval_secs,
            capital_jpy,
            maker_fee_bps,
            taker_fee_bps,
            stale_timeout_secs,
            state_path,
            live_state_path,
            dashboard_bind,
            log_format,
            pairs,
            execution_mode,
            bitbank_api_key,
            bitbank_api_secret,
            live_pair,
            live_preset_id,
            live_budget_jpy,
            live_max_daily_orders,
            live_max_drawdown_pct,
            live_auto_recenter,
        })
    }
}

fn non_placeholder_secret(key: &str) -> Option<String> {
    let raw = env_or_default(key, "");
    if raw.is_empty() || raw.contains("YOUR_") {
        None
    } else {
        Some(raw)
    }
}

fn parse_bool_env(key: &str, default: bool) -> bool {
    let raw = env_or_default(key, "");
    if raw.is_empty() {
        return default;
    }
    matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

pub fn default_bitbank_pairs() -> Vec<TradePairSpec> {
    vec![
        TradePairSpec {
            pair: "eth_jpy",
            symbol: "ETH",
            label: "ETH/JPY",
        },
        TradePairSpec {
            pair: "btc_jpy",
            symbol: "BTC",
            label: "BTC/JPY",
        },
        TradePairSpec {
            pair: "sol_jpy",
            symbol: "SOL",
            label: "SOL/JPY",
        },
        TradePairSpec {
            pair: "doge_jpy",
            symbol: "DOGE",
            label: "DOGE/JPY",
        },
        TradePairSpec {
            pair: "xrp_jpy",
            symbol: "XRP",
            label: "XRP/JPY",
        },
        TradePairSpec {
            pair: "sui_jpy",
            symbol: "SUI",
            label: "SUI/JPY",
        },
        TradePairSpec {
            pair: "avax_jpy",
            symbol: "AVAX",
            label: "AVAX/JPY",
        },
    ]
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
