use std::{env, str::FromStr, path::PathBuf};

use alloy::primitives::{address, Address};
use anyhow::{bail, Result};

const BASE_MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
const DEFAULT_BASE_RPCS: &[&str] = &[
    "https://base-rpc.publicnode.com",
    "https://mainnet.base.org",
    "https://base.drpc.org",
];

#[derive(Debug, Clone)]
pub struct StrategyPreset {
    pub name: &'static str,
    pub half_width_pct: f64,
    pub rebalance_delay_secs: u64,
}

#[derive(Debug, Clone)]
pub struct LpPoolSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub pool_address: Address,
    pub fee_tier_ppm: u32,
    pub tick_spacing: i32,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub invert_display_price: bool,
    pub display_price_unit: &'static str,
    pub presets: [StrategyPreset; 3],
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
pub struct LpBotConfig {
    pub chain: String,
    pub chain_id: u64,
    pub explorer_url: String,
    pub multicall3: Address,
    pub rpc_http_urls: Vec<String>,
    pub scan_interval_secs: u64,
    pub capital_usd: f64,
    pub usd_jpy_rate: f64,
    pub usd_jpy_auto_fetch: bool,
    pub rebalance_gas: u64,
    pub priority_fee_gwei: f64,
    pub stale_block_timeout_secs: u64,
    pub state_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub pools: Vec<LpPoolSpec>,
}

impl LpBotConfig {
    pub fn from_env() -> Result<Self> {
        let chain_raw = env_or_default("CHAIN", "base");
        let chain_lc = chain_raw.to_ascii_lowercase();
        if chain_lc != "base" {
            bail!("Unsupported CHAIN '{chain_raw}' for lp-bot. Currently only 'base' is supported.");
        }

        let rpc_http_raw = env_or_default("RPC_HTTP_URL", "");
        let rpc_http_urls: Vec<String> = if rpc_http_raw.is_empty() {
            DEFAULT_BASE_RPCS.iter().map(|s| (*s).to_string()).collect()
        } else {
            rpc_http_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if rpc_http_urls.is_empty() {
            bail!("At least one HTTP RPC URL is required for lp-bot");
        }
        for url in &rpc_http_urls {
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                bail!("RPC_HTTP_URL entry '{url}' must start with https:// or http://");
            }
            if url.contains("YOUR_API_KEY") {
                bail!("RPC_HTTP_URL still contains placeholder YOUR_API_KEY");
            }
        }

        let scan_interval_secs = parse_env("LP_SCAN_INTERVAL_SECS", 15u64)?.max(5);
        let capital_usd = parse_env("LP_CAPITAL_USD", 33.0f64)?.max(5.0);
        let usd_jpy_raw = env_or_default("LP_USD_JPY_RATE", "");
        let (usd_jpy_rate, usd_jpy_auto_fetch) = if usd_jpy_raw.is_empty() {
            (155.0, true)
        } else {
            let parsed = usd_jpy_raw
                .parse::<f64>()
                .map_err(|e| anyhow::anyhow!("Invalid value for LP_USD_JPY_RATE ('{usd_jpy_raw}'): {e}"))?;
            (parsed.max(50.0), false)
        };
        let rebalance_gas = parse_env("LP_REBALANCE_GAS", 350_000u64)?.max(100_000);
        let priority_fee_gwei = parse_env("LP_PRIORITY_FEE_GWEI", 0.01f64)?.max(0.001);
        let stale_block_timeout_secs = parse_env("STALE_BLOCK_TIMEOUT_SECS", 90u64)?;
        let state_path = PathBuf::from(env_or_default("LP_STATE_PATH", "data/lp/base_state.json"));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        Ok(Self {
            chain: "base".to_string(),
            chain_id: 8453,
            explorer_url: "https://basescan.org".to_string(),
            multicall3: BASE_MULTICALL3,
            rpc_http_urls,
            scan_interval_secs,
            capital_usd,
            usd_jpy_rate,
            usd_jpy_auto_fetch,
            rebalance_gas,
            priority_fee_gwei,
            stale_block_timeout_secs,
            state_path,
            dashboard_bind,
            log_format,
            pools: default_base_univ3_pools(),
        })
    }

    pub fn redacted_http_urls(&self) -> Vec<String> {
        self.rpc_http_urls.iter().map(|u| redact_url(u)).collect()
    }
}

pub fn default_base_univ3_pools() -> Vec<LpPoolSpec> {
    vec![
        LpPoolSpec {
            id: "weth-usdc-500",
            label: "WETH/USDC (0.05%)",
            pool_address: address!("d0b53d9277642d899df5c87a3966a349a798f224"),
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 18,
            token1_decimals: 6,
            invert_display_price: false,
            display_price_unit: "USD",
            presets: [
                StrategyPreset { name: "狭め (±4%)", half_width_pct: 4.0, rebalance_delay_secs: 900 },
                StrategyPreset { name: "標準 (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "cbbtc-usdc-500",
            label: "cbBTC/USDC (0.05%)",
            pool_address: address!("fbb6eed8e7aa03b138556eedaf5d271a5e1e43ef"),
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 6,
            token1_decimals: 8,
            invert_display_price: true,
            display_price_unit: "USD",
            presets: [
                StrategyPreset { name: "狭め (±4%)", half_width_pct: 4.0, rebalance_delay_secs: 900 },
                StrategyPreset { name: "標準 (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "weth-cbbtc-500",
            label: "WETH/cbBTC (0.05%)",
            pool_address: address!("7aea2e8a3843516afa07293a10ac8e49906dabd1"),
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 18,
            token1_decimals: 8,
            invert_display_price: false,
            display_price_unit: "cbBTC",
            presets: [
                StrategyPreset { name: "狭め (±2.5%)", half_width_pct: 2.5, rebalance_delay_secs: 900 },
                StrategyPreset { name: "標準 (±5%)", half_width_pct: 5.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±10%)", half_width_pct: 10.0, rebalance_delay_secs: 3600 },
            ],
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

pub fn redact_url(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let mut parts = rest.splitn(2, '/');
        let host = parts.next().unwrap_or("");
        match parts.next() {
            Some(path) if !path.is_empty() => format!("{scheme}://{host}/***"),
            _ => format!("{scheme}://{host}"),
        }
    } else {
        "***".to_string()
    }
}
