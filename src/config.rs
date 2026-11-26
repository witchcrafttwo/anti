use std::{env, path::PathBuf, str::FromStr};

use alloy::primitives::{address, Address};
use anyhow::{bail, Context, Result};

/// Supported EVM chain presets for Phase 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainPreset {
    Arbitrum,
    Base,
    Optimism,
    Polygon,
}

impl ChainPreset {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "arbitrum" | "arb" | "arbitrum-one" => Ok(Self::Arbitrum),
            "base" => Ok(Self::Base),
            "optimism" | "op" | "op-mainnet" => Ok(Self::Optimism),
            "polygon" | "matic" | "pol" => Ok(Self::Polygon),
            other => bail!(
                "Unsupported CHAIN '{other}'. Supported values: arbitrum, base, optimism, polygon"
            ),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Arbitrum => "arbitrum-one",
            Self::Base => "base",
            Self::Optimism => "optimism",
            Self::Polygon => "polygon",
        }
    }

    pub fn chain_id(self) -> u64 {
        match self {
            Self::Arbitrum => 42161,
            Self::Base => 8453,
            Self::Optimism => 10,
            Self::Polygon => 137,
        }
    }

    pub fn explorer_url(self) -> &'static str {
        match self {
            Self::Arbitrum => "https://arbiscan.io",
            Self::Base => "https://basescan.org",
            Self::Optimism => "https://optimistic.etherscan.io",
            Self::Polygon => "https://polygonscan.com",
        }
    }

    pub fn native_token_symbol(self) -> &'static str {
        match self {
            Self::Arbitrum | Self::Base | Self::Optimism => "ETH",
            Self::Polygon => "POL",
        }
    }

    /// Approximate ~7 days of historical blocks for background crawling.
    pub fn default_crawler_max_depth_blocks(self) -> u64 {
        match self {
            Self::Arbitrum => 2_500_000, // ~0.25s blocks -> ~7 days
            Self::Base | Self::Optimism | Self::Polygon => 300_000, // ~2s blocks -> ~7 days
        }
    }

    pub fn default_addresses(self) -> ChainAddresses {
        match self {
            Self::Arbitrum => ChainAddresses {
                // Aave V3 Arbitrum One PoolAddressesProvider
                pool_addresses_provider: address!("a97684ead0e402dC232d5A977953DF7ECBaB3CDb"),
                // Canonical Multicall3 across EVM chains
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                // Arbitrum One WETH
                weth: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
            },
            Self::Base => ChainAddresses {
                // Aave V3 Base PoolAddressesProvider
                pool_addresses_provider: address!("e20fCBdBfFC4Dd138cE8b2E6FBb6CB49777ad64D"),
                // Canonical Multicall3 across EVM chains
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                // Base WETH
                weth: address!("4200000000000000000000000000000000000006"),
            },
            Self::Optimism => ChainAddresses {
                // Aave V3 Optimism PoolAddressesProvider
                pool_addresses_provider: address!("a97684ead0e402dC232d5A977953DF7ECBaB3CDb"),
                // Canonical Multicall3 across EVM chains
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                // Optimism WETH
                weth: address!("4200000000000000000000000000000000000006"),
            },
            Self::Polygon => ChainAddresses {
                // Aave V3 Polygon PoolAddressesProvider
                pool_addresses_provider: address!("a97684ead0e402dC232d5A977953DF7ECBaB3CDb"),
                // Canonical Multicall3 across EVM chains
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                // Polygon WPOL (Wrapped POL / MATIC gas token)
                weth: address!("0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270"),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChainAddresses {
    pub pool_addresses_provider: Address,
    pub multicall3: Address,
    pub weth: Address,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardPeer {
    pub name: String,
    pub url: String,
}

/// Bot runtime configuration loaded strictly from environment variables / `.env`.
/// Note: Phase 1 deliberately contains NO private key or signer configuration.
#[derive(Debug, Clone)]
pub struct BotConfig {
    pub chain: ChainPreset,
    pub addresses: ChainAddresses,
    pub rpc_wss_url: String,
    pub rpc_http_url: Option<String>,
    pub subgraph_url: Option<String>,
    pub subgraph_max_users: usize,
    pub backfill_blocks: u64,
    pub log_chunk_size: u64,
    pub backfill_delay_ms: u64,
    pub crawler_enabled: bool,
    pub crawler_interval_ms: u64,
    pub crawler_max_depth_blocks: u64,
    pub multicall_batch_size: usize,
    pub hot_scan_interval_ms: u64,
    pub warm_scan_interval_secs: u64,
    pub cold_scan_interval_secs: u64,
    pub oracle_refresh_interval_secs: u64,
    pub simulate_hf_threshold: f64,
    pub min_debt_usd: f64,
    pub min_profit_usd: f64,
    pub estimated_liquidation_gas: u64,
    pub priority_fee_gwei: f64,
    pub gas_buffer_bps: u64,
    pub flashloan_fee_bps: u64,
    pub slippage_buffer_bps: u64,
    pub stale_block_timeout_secs: u64,
    pub borrowers_cache_path: PathBuf,
    pub dry_run_history_path: PathBuf,
    pub dashboard_bind: String,
    pub dashboard_peers: Vec<DashboardPeer>,
    pub dashboard_arb_peers: Vec<DashboardPeer>,
    pub dashboard_morpho_peers: Vec<DashboardPeer>,
    pub dashboard_lp_peers: Vec<DashboardPeer>,
    pub dashboard_trade_peers: Vec<DashboardPeer>,
    pub watch_addresses: Vec<Address>,
    pub log_format: LogFormat,
}

impl BotConfig {
    pub fn from_env() -> Result<Self> {
        let chain_raw = env_or_default("CHAIN", "arbitrum");
        let chain = ChainPreset::from_env_str(&chain_raw)?;
        let mut addresses = chain.default_addresses();

        if let Some(addr) = parse_optional_address("POOL_ADDRESSES_PROVIDER")? {
            addresses.pool_addresses_provider = addr;
        }
        if let Some(addr) = parse_optional_address("MULTICALL3_ADDRESS")? {
            addresses.multicall3 = addr;
        }
        if let Some(addr) = parse_optional_address("WETH_ADDRESS")? {
            addresses.weth = addr;
        }

        let rpc_wss_url = env::var("RPC_WSS_URL")
            .context("RPC_WSS_URL is required (copy .env.example to .env and configure it)")?
            .trim()
            .to_string();

        if !(rpc_wss_url.starts_with("wss://") || rpc_wss_url.starts_with("ws://")) {
            bail!("RPC_WSS_URL must start with wss:// or ws://");
        }
        if rpc_wss_url.contains("YOUR_API_KEY") {
            bail!("RPC_WSS_URL still contains the placeholder YOUR_API_KEY");
        }

        let rpc_http_url = env::var("RPC_HTTP_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(ref http_url) = rpc_http_url {
            if !(http_url.starts_with("https://") || http_url.starts_with("http://")) {
                bail!("RPC_HTTP_URL must start with https:// or http://");
            }
        }

        let subgraph_url = env::var("SUBGRAPH_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(ref sg_url) = subgraph_url {
            if !(sg_url.starts_with("https://") || sg_url.starts_with("http://")) {
                bail!("SUBGRAPH_URL must start with https:// or http://");
            }
        }

        let subgraph_max_users = parse_env("SUBGRAPH_MAX_USERS", 10_000usize)?;
        let backfill_blocks = parse_env("BACKFILL_BLOCKS", 50_000u64)?;
        let log_chunk_size = parse_env("LOG_CHUNK_SIZE", 500u64)?;
        let backfill_delay_ms = parse_env("BACKFILL_DELAY_MS", 50u64)?;
        let crawler_enabled = parse_env_bool("CRAWLER_ENABLED", true)?;
        let crawler_interval_ms = parse_env("CRAWLER_INTERVAL_MS", 1_500u64)?;
        let crawler_max_depth_blocks =
            parse_env("CRAWLER_MAX_DEPTH_BLOCKS", chain.default_crawler_max_depth_blocks())?;
        let multicall_batch_size = parse_env("MULTICALL_BATCH_SIZE", 150usize)?;
        let hot_scan_interval_ms = parse_env("HOT_SCAN_INTERVAL_MS", 1_000u64)?;
        let warm_scan_interval_secs = parse_env("WARM_SCAN_INTERVAL_SECS", 30u64)?;
        let cold_scan_interval_secs = parse_env("COLD_SCAN_INTERVAL_SECS", 180u64)?;
        let oracle_refresh_interval_secs = parse_env("ORACLE_REFRESH_INTERVAL_SECS", 15u64)?;
        let simulate_hf_threshold = parse_env("SIMULATE_HF_THRESHOLD", 1.0f64)?;
        let min_debt_usd = parse_env("MIN_DEBT_USD", 10.0f64)?;
        let min_profit_usd = parse_env("MIN_PROFIT_USD", 0.50f64)?;
        let estimated_liquidation_gas = parse_env("ESTIMATED_LIQUIDATION_GAS", 550_000u64)?;
        let priority_fee_gwei = parse_env("PRIORITY_FEE_GWEI", 0.05f64)?;
        let gas_buffer_bps = parse_env("GAS_BUFFER_BPS", 1500u64)?;
        let flashloan_fee_bps = parse_env("FLASHLOAN_FEE_BPS", 5u64)?;
        let slippage_buffer_bps = parse_env("SLIPPAGE_BUFFER_BPS", 30u64)?;
        let stale_block_timeout_secs = parse_env("STALE_BLOCK_TIMEOUT_SECS", 45u64)?;
        let borrowers_cache_path =
            PathBuf::from(env_or_default("BORROWERS_CACHE_PATH", "data/borrowers.json"));
        let dry_run_history_path = PathBuf::from(env_or_default(
            "DRY_RUN_HISTORY_PATH",
            "data/dry_run_history.json",
        ));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let dashboard_peers = parse_dashboard_peers(&env_or_default("DASHBOARD_PEERS", ""))?;
        let dashboard_arb_peers =
            parse_dashboard_peers(&env_or_default("DASHBOARD_ARB_PEERS", ""))?;
        let dashboard_morpho_peers =
            parse_dashboard_peers(&env_or_default("DASHBOARD_MORPHO_PEERS", ""))?;
        let dashboard_lp_peers =
            parse_dashboard_peers(&env_or_default("DASHBOARD_LP_PEERS", ""))?;
        let dashboard_trade_peers =
            parse_dashboard_peers(&env_or_default("DASHBOARD_TRADE_PEERS", ""))?;

        let watch_addresses = parse_address_list("WATCH_ADDRESSES")?;
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        if log_chunk_size == 0 {
            bail!("LOG_CHUNK_SIZE must be >= 1");
        }
        if multicall_batch_size == 0 {
            bail!("MULTICALL_BATCH_SIZE must be >= 1");
        }
        if simulate_hf_threshold <= 0.0 || !simulate_hf_threshold.is_finite() {
            bail!("SIMULATE_HF_THRESHOLD must be a finite positive number");
        }

        Ok(Self {
            chain,
            addresses,
            rpc_wss_url,
            rpc_http_url,
            subgraph_url,
            subgraph_max_users,
            backfill_blocks,
            log_chunk_size,
            backfill_delay_ms,
            crawler_enabled,
            crawler_interval_ms,
            crawler_max_depth_blocks,
            multicall_batch_size,
            hot_scan_interval_ms,
            warm_scan_interval_secs,
            cold_scan_interval_secs,
            oracle_refresh_interval_secs,
            simulate_hf_threshold,
            min_debt_usd,
            min_profit_usd,
            estimated_liquidation_gas,
            priority_fee_gwei,
            gas_buffer_bps,
            flashloan_fee_bps,
            slippage_buffer_bps,
            stale_block_timeout_secs,
            borrowers_cache_path,
            dry_run_history_path,
            dashboard_bind,
            dashboard_peers,
            dashboard_arb_peers,
            dashboard_morpho_peers,
            dashboard_lp_peers,
            dashboard_trade_peers,
            watch_addresses,
            log_format,
        })
    }

    /// Returns a log-safe RPC URL with API key path segments / query strings redacted.
    pub fn redacted_wss_url(&self) -> String {
        redact_url(&self.rpc_wss_url)
    }

    pub fn redacted_http_url(&self) -> Option<String> {
        self.rpc_http_url.as_deref().map(redact_url)
    }

    pub fn redacted_subgraph_url(&self) -> Option<String> {
        self.subgraph_url.as_deref().map(redact_url)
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

fn parse_env_bool(key: &str, default: bool) -> Result<bool> {
    match env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                return Ok(default);
            }
            match trimmed.as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                _ => bail!("Invalid boolean for {key} ('{trimmed}'). Use true/false"),
            }
        }
        Err(_) => Ok(default),
    }
}

fn parse_optional_address(key: &str) -> Result<Option<Address>> {
    match env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let addr = Address::from_str(trimmed)
                .with_context(|| format!("Invalid EVM address in {key}: '{trimmed}'"))?;
            Ok(Some(addr))
        }
        Err(_) => Ok(None),
    }
}

fn parse_dashboard_peers(raw: &str) -> Result<Vec<DashboardPeer>> {
    let mut peers = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (name, url) = trimmed.split_once('=').with_context(|| {
            format!("Invalid DASHBOARD_PEERS entry '{trimmed}'. Expected format: name=http://host:port")
        })?;
        let name = name.trim().to_string();
        let url = url.trim().trim_end_matches('/').to_string();
        if name.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("Invalid DASHBOARD_PEERS entry '{trimmed}'. Expected http:// or https:// URL");
        }
        peers.push(DashboardPeer { name, url });
    }
    Ok(peers)
}

fn parse_address_list(key: &str) -> Result<Vec<Address>> {
    let raw = match env::var(key) {
        Ok(val) => val,
        Err(_) => return Ok(Vec::new()),
    };

    let mut addrs = Vec::new();
    for item in raw.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let addr = Address::from_str(trimmed)
            .with_context(|| format!("Invalid address '{trimmed}' in {key}"))?;
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    Ok(addrs)
}

fn redact_url(url: &str) -> String {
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
    fn redacts_rpc_api_key_paths() {
        assert_eq!(
            redact_url("wss://arb-mainnet.g.alchemy.com/v2/secret_key_123"),
            "wss://arb-mainnet.g.alchemy.com/***"
        );
        assert_eq!(
            redact_url("https://rpc.example.com?apikey=abc"),
            "https://rpc.example.com"
        );
    }

    #[test]
    fn parses_chain_presets() {
        assert_eq!(
            ChainPreset::from_env_str("arbitrum").unwrap(),
            ChainPreset::Arbitrum
        );
        assert_eq!(ChainPreset::from_env_str("Base").unwrap(), ChainPreset::Base);
        assert_eq!(
            ChainPreset::from_env_str("optimism").unwrap(),
            ChainPreset::Optimism
        );
        assert_eq!(
            ChainPreset::from_env_str("op").unwrap(),
            ChainPreset::Optimism
        );
        assert_eq!(
            ChainPreset::from_env_str("polygon").unwrap(),
            ChainPreset::Polygon
        );
        assert_eq!(
            ChainPreset::from_env_str("pol").unwrap(),
            ChainPreset::Polygon
        );
        assert_eq!(ChainPreset::Polygon.native_token_symbol(), "POL");
        assert_eq!(ChainPreset::Optimism.chain_id(), 10);
        assert_eq!(ChainPreset::Polygon.chain_id(), 137);
        assert!(ChainPreset::from_env_str("unknown").is_err());
    }

    #[test]
    fn parses_dashboard_peers_list() {
        let peers = parse_dashboard_peers(
            "base=http://aave-liq-bot-base:18080/, optimism=http://aave-liq-bot-optimism:18080",
        )
        .unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].name, "base");
        assert_eq!(peers[0].url, "http://aave-liq-bot-base:18080");
        assert_eq!(peers[1].name, "optimism");
        assert!(parse_dashboard_peers("bad_entry").is_err());
    }
}
