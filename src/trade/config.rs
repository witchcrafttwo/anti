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

#[derive(Debug, Clone)]
pub struct TradeBotConfig {
    pub exchange: String,
    pub scan_interval_secs: u64,
    pub capital_jpy: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub stale_timeout_secs: u64,
    pub state_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub pairs: Vec<TradePairSpec>,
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
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        Ok(Self {
            exchange,
            scan_interval_secs,
            capital_jpy,
            maker_fee_bps,
            taker_fee_bps,
            stale_timeout_secs,
            state_path,
            dashboard_bind,
            log_format,
            pairs: default_bitbank_pairs(),
        })
    }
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
