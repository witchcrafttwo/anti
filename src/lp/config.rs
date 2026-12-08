use std::{env, path::PathBuf, str::FromStr};

use alloy::{
    primitives::{address, Address},
    signers::local::PrivateKeySigner,
};
use anyhow::{bail, Context, Result};

pub const BASE_MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
pub const BASE_WETH: Address = address!("4200000000000000000000000000000000000006");
pub const BASE_USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
pub const BASE_CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
pub const BASE_AERO: Address = address!("940181a94A35A4569E4529A3CDfB74e38FD98631");
pub const BASE_VIRTUAL: Address = address!("0b3e328455c4059EEb9e3f84b5543F74E24e7E1b");
pub const BASE_NPM: Address = address!("03a520b32C04BF3bEEf7BEb72E919cf822Ed34f1");
pub const BASE_SWAP_ROUTER02: Address = address!("2626664c2603336E57B271c5C0b26F421741e481");

const DEFAULT_BASE_RPCS: &[&str] = &[
    "https://base-rpc.publicnode.com",
    "https://mainnet.base.org",
    "https://base.drpc.org",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LpExecutionMode {
    DryRun,
    Live,
}

impl LpExecutionMode {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "dry_run" | "dry-run" | "dryrun" | "off" => Ok(Self::DryRun),
            "live" | "on" | "prod" => Ok(Self::Live),
            other => bail!("Unsupported LP_EXECUTION_MODE '{other}'. Expected 'dry_run' or 'live'"),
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
    pub token0: Address,
    pub token1: Address,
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
    pub npm_address: Address,
    pub swap_router: Address,
    pub rpc_http_urls: Vec<String>,
    pub scan_interval_secs: u64,
    pub capital_usd: f64,
    pub usd_jpy_rate: f64,
    pub usd_jpy_auto_fetch: bool,
    pub rebalance_gas: u64,
    pub priority_fee_gwei: f64,
    pub stale_block_timeout_secs: u64,
    pub state_path: PathBuf,
    pub live_state_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
    pub pools: Vec<LpPoolSpec>,
    // Phase 2 live execution settings
    pub execution_mode: LpExecutionMode,
    pub private_key: Option<String>,
    pub live_pool_id: String,
    pub live_preset_index: usize,
    pub live_max_capital_usd: f64,
    pub min_eth_gas_reserve: f64,
    pub max_slippage_bps: u64,
    pub max_daily_rebalances: u32,
    pub max_daily_gas_usd: f64,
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
        let live_state_path =
            PathBuf::from(env_or_default("LP_LIVE_STATE_PATH", "data/lp/base_live_state.json"));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        let pools = default_base_univ3_pools();
        let execution_mode =
            LpExecutionMode::from_env_str(&env_or_default("LP_EXECUTION_MODE", "dry_run"))?;
        let private_key = parse_optional_private_key("LP_PRIVATE_KEY")?
            .or(parse_optional_private_key("EXECUTOR_PRIVATE_KEY")?);
        let live_pool_raw = env_or_default("LP_LIVE_POOL_ID", "weth-cbbtc-500");
        let live_pool_id = if pools.iter().any(|p| p.id == live_pool_raw) {
            live_pool_raw
        } else {
            "weth-cbbtc-500".to_string()
        };
        let live_preset_index = parse_env("LP_LIVE_PRESET_INDEX", 1usize)?.min(2);
        let live_max_capital_usd = parse_env("LP_LIVE_MAX_CAPITAL_USD", 50.0f64)?.max(5.0);
        let min_eth_gas_reserve = parse_env("LP_MIN_ETH_GAS_RESERVE", 0.0005f64)?.max(0.0002);
        let max_slippage_bps = parse_env("LP_MAX_SLIPPAGE_BPS", 100u64)?.clamp(10, 500);
        let max_daily_rebalances = parse_env("LP_MAX_DAILY_REBALANCES", 6u32)?.max(1);
        let max_daily_gas_usd = parse_env("LP_MAX_DAILY_GAS_USD", 2.0f64)?.max(0.1);

        Ok(Self {
            chain: "base".to_string(),
            chain_id: 8453,
            explorer_url: "https://basescan.org".to_string(),
            multicall3: BASE_MULTICALL3,
            npm_address: BASE_NPM,
            swap_router: BASE_SWAP_ROUTER02,
            rpc_http_urls,
            scan_interval_secs,
            capital_usd,
            usd_jpy_rate,
            usd_jpy_auto_fetch,
            rebalance_gas,
            priority_fee_gwei,
            stale_block_timeout_secs,
            state_path,
            live_state_path,
            dashboard_bind,
            log_format,
            pools,
            execution_mode,
            private_key,
            live_pool_id,
            live_preset_index,
            live_max_capital_usd,
            min_eth_gas_reserve,
            max_slippage_bps,
            max_daily_rebalances,
            max_daily_gas_usd,
        })
    }

    pub fn redacted_http_urls(&self) -> Vec<String> {
        self.rpc_http_urls.iter().map(|u| redact_url(u)).collect()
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

pub fn default_base_univ3_pools() -> Vec<LpPoolSpec> {
    vec![
        LpPoolSpec {
            id: "weth-usdc-500",
            label: "WETH/USDC (0.05%)",
            pool_address: address!("d0b53d9277642d899df5c87a3966a349a798f224"),
            token0: BASE_WETH,
            token1: BASE_USDC,
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 18,
            token1_decimals: 6,
            invert_display_price: false,
            display_price_unit: "USD",
            presets: [
                StrategyPreset { name: "狭め (±4%)", half_width_pct: 4.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "cbbtc-usdc-500",
            label: "cbBTC/USDC (0.05%)",
            pool_address: address!("fbb6eed8e7aa03b138556eedaf5d271a5e1e43ef"),
            token0: BASE_USDC,
            token1: BASE_CBBTC,
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 6,
            token1_decimals: 8,
            invert_display_price: true,
            display_price_unit: "USD",
            presets: [
                StrategyPreset { name: "狭め (±4%)", half_width_pct: 4.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "weth-cbbtc-500",
            label: "WETH/cbBTC (0.05%)",
            pool_address: address!("7aea2e8a3843516afa07293a10ac8e49906dabd1"),
            token0: BASE_WETH,
            token1: BASE_CBBTC,
            fee_tier_ppm: 500,
            tick_spacing: 10,
            token0_decimals: 18,
            token1_decimals: 8,
            invert_display_price: false,
            display_price_unit: "cbBTC",
            presets: [
                StrategyPreset { name: "狭め (±2.5%)", half_width_pct: 2.5, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±5%)", half_width_pct: 5.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±10%)", half_width_pct: 10.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "weth-usdc-3000",
            label: "WETH/USDC (0.30% 高手数料)",
            pool_address: address!("6c561b446416e1a00e8e93e221854d6ea4171372"),
            token0: BASE_WETH,
            token1: BASE_USDC,
            fee_tier_ppm: 3000,
            tick_spacing: 60,
            token0_decimals: 18,
            token1_decimals: 6,
            invert_display_price: false,
            display_price_unit: "USD",
            presets: [
                StrategyPreset { name: "狭め (±4%)", half_width_pct: 4.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "広め (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "aero-weth-3000",
            label: "AERO/WETH (0.30% 攻め)",
            pool_address: address!("3d5d143381916280ff91407febeb52f2b60f33cf"),
            token0: BASE_WETH,
            token1: BASE_AERO,
            fee_tier_ppm: 3000,
            tick_spacing: 60,
            token0_decimals: 18,
            token1_decimals: 18,
            invert_display_price: true,
            display_price_unit: "WETH",
            presets: [
                StrategyPreset { name: "狭め (±6%)", half_width_pct: 6.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±12%)", half_width_pct: 12.0, rebalance_delay_secs: 3600 },
                StrategyPreset { name: "広め (±20%)", half_width_pct: 20.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "virtual-weth-3000",
            label: "VIRTUAL/WETH (0.30% 攻め)",
            pool_address: address!("1d4dab3f27c7f656b6323c1d6ef713b48a8f72f1"),
            token0: BASE_VIRTUAL,
            token1: BASE_WETH,
            fee_tier_ppm: 3000,
            tick_spacing: 60,
            token0_decimals: 18,
            token1_decimals: 18,
            invert_display_price: false,
            display_price_unit: "WETH",
            presets: [
                StrategyPreset { name: "狭め (±8%)", half_width_pct: 8.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±15%)", half_width_pct: 15.0, rebalance_delay_secs: 3600 },
                StrategyPreset { name: "広め (±25%)", half_width_pct: 25.0, rebalance_delay_secs: 3600 },
            ],
        },
        LpPoolSpec {
            id: "virtual-weth-10000",
            label: "VIRTUAL/WETH (1.00% 超攻め)",
            pool_address: address!("8e0a7d4018fb2674346d5742055174f899fe1826"),
            token0: BASE_VIRTUAL,
            token1: BASE_WETH,
            fee_tier_ppm: 10000,
            tick_spacing: 200,
            token0_decimals: 18,
            token1_decimals: 18,
            invert_display_price: false,
            display_price_unit: "WETH",
            presets: [
                StrategyPreset { name: "狭め (±10%)", half_width_pct: 10.0, rebalance_delay_secs: 1800 },
                StrategyPreset { name: "標準 (±18%)", half_width_pct: 18.0, rebalance_delay_secs: 3600 },
                StrategyPreset { name: "広め (±30%)", half_width_pct: 30.0, rebalance_delay_secs: 3600 },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_minimum_30m_dwell_and_defaults_to_weth_cbbtc_500() {
        let pools = default_base_univ3_pools();
        assert_eq!(pools.len(), 7);
        for pool in &pools {
            for preset in &pool.presets {
                assert!(
                    preset.rebalance_delay_secs >= 1800,
                    "pool {} preset {} delay {} < 1800s",
                    pool.id,
                    preset.name,
                    preset.rebalance_delay_secs
                );
            }
            if matches!(
                pool.id,
                "aero-weth-3000" | "virtual-weth-3000" | "virtual-weth-10000"
            ) {
                assert!(pool.presets[1].rebalance_delay_secs >= 3600);
                assert!(pool.presets[2].rebalance_delay_secs >= 3600);
            }
        }

        if env::var("LP_LIVE_POOL_ID").is_err() {
            let cfg = LpBotConfig::from_env().unwrap();
            assert_eq!(cfg.live_pool_id, "weth-cbbtc-500");
            assert_eq!(cfg.live_preset_index, 1);
        }
    }
}
