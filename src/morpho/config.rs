use std::{env, path::PathBuf, str::FromStr};

use alloy::primitives::{address, Address};
use anyhow::{bail, Result};

const MULTICALL3_COMMON: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MorphoChainPreset {
    Base,
    WorldChain,
    HyperEVM,
    Arbitrum,
    Polygon,
    Katana,
    Monad,
    Optimism,
    Ethereum,
}

impl MorphoChainPreset {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "base" => Ok(Self::Base),
            "world" | "worldchain" | "world-chain" => Ok(Self::WorldChain),
            "hyper" | "hyperevm" | "hyper-evm" => Ok(Self::HyperEVM),
            "arb" | "arbitrum" | "arbitrum-one" => Ok(Self::Arbitrum),
            "matic" | "polygon" => Ok(Self::Polygon),
            "katana" => Ok(Self::Katana),
            "monad" => Ok(Self::Monad),
            "op" | "optimism" | "op-mainnet" => Ok(Self::Optimism),
            "eth" | "ethereum" | "mainnet" => Ok(Self::Ethereum),
            other => bail!(
                "Unsupported CHAIN '{other}' for morpho-liq-bot. Supported: base, worldchain, hyperevm, arbitrum, polygon, katana, monad, optimism, ethereum"
            ),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::WorldChain => "worldchain",
            Self::HyperEVM => "hyperevm",
            Self::Arbitrum => "arbitrum-one",
            Self::Polygon => "polygon",
            Self::Katana => "katana",
            Self::Monad => "monad",
            Self::Optimism => "optimism",
            Self::Ethereum => "ethereum",
        }
    }

    pub fn chain_id(self) -> u64 {
        match self {
            Self::Base => 8453,
            Self::WorldChain => 480,
            Self::HyperEVM => 999,
            Self::Arbitrum => 42161,
            Self::Polygon => 137,
            Self::Katana => 747474,
            Self::Monad => 143,
            Self::Optimism => 10,
            Self::Ethereum => 1,
        }
    }

    pub fn default_morpho_address(self) -> Address {
        match self {
            Self::Base => address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            Self::WorldChain => address!("E741BC7c34758b4caE05062794E8Ae24978AF432"),
            Self::HyperEVM => address!("68e37dE8d93d3496ae143F2E900490f6280C57cD"),
            Self::Arbitrum => address!("6c247b1F6182318877311737BaC0844bAa518F5e"),
            Self::Polygon => address!("1bF0c2541F820E775182832f06c0B7Fc27A25f67"),
            Self::Katana => address!("D50F2DffFd62f94Ee4AEd9ca05C61d0753268aBc"),
            Self::Monad => address!("D5D960E8C380B724a48AC59E2DfF1b2CB4a1eAee"),
            Self::Optimism => address!("ce95AfbB8EA029495c66020883F87aaE8864AF92"),
            Self::Ethereum => address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
        }
    }

    pub fn multicall3_address(self) -> Address {
        MULTICALL3_COMMON
    }

    pub fn explorer_url(self) -> &'static str {
        match self {
            Self::Base => "https://basescan.org",
            Self::WorldChain => "https://worldscan.org",
            Self::HyperEVM => "https://hyperevmscan.io",
            Self::Arbitrum => "https://arbiscan.io",
            Self::Polygon => "https://polygonscan.com",
            Self::Katana => "https://explorer.katanarpc.com",
            Self::Monad => "https://monadvision.com",
            Self::Optimism => "https://optimistic.etherscan.io",
            Self::Ethereum => "https://etherscan.io",
        }
    }

    pub fn native_token_symbol(self) -> &'static str {
        match self {
            Self::HyperEVM => "HYPE",
            Self::Polygon => "POL",
            Self::Monad => "MON",
            _ => "ETH",
        }
    }

    pub fn default_http_rpcs(self) -> &'static [&'static str] {
        match self {
            Self::Base => &[
                "https://base-rpc.publicnode.com",
                "https://mainnet.base.org",
                "https://base.drpc.org",
            ],
            Self::WorldChain => &[
                "https://worldchain-mainnet.g.alchemy.com/public",
                "https://worldchain.drpc.org",
                "https://480.rpc.thirdweb.com",
            ],
            Self::HyperEVM => &[
                "https://rpc.hyperliquid.xyz/evm",
                "https://hyperliquid.drpc.org",
            ],
            Self::Arbitrum => &[
                "https://arbitrum-one-rpc.publicnode.com",
                "https://arb1.arbitrum.io/rpc",
                "https://arbitrum.drpc.org",
                "https://1rpc.io/arb",
            ],
            Self::Polygon => &[
                "https://polygon-bor-rpc.publicnode.com",
                "https://polygon.drpc.org",
            ],
            Self::Katana => &[
                "https://rpc.katana.network",
                "https://rpc.katanarpc.com",
            ],
            Self::Monad => &[
                "https://rpc.monad.xyz",
                "https://rpc1.monad.xyz",
                "https://rpc3.monad.xyz",
                "https://monad-mainnet.drpc.org",
            ],
            Self::Optimism => &[
                "https://optimism-rpc.publicnode.com",
                "https://mainnet.optimism.io",
                "https://optimism.drpc.org",
                "https://1rpc.io/op",
            ],
            Self::Ethereum => &[
                "https://ethereum-rpc.publicnode.com",
                "https://eth.drpc.org",
            ],
        }
    }

    pub fn fallback_native_usd(self) -> f64 {
        match self {
            Self::HyperEVM => 20.0,
            Self::Polygon => 0.30,
            Self::Monad => 1.0,
            _ => 2_500.0,
        }
    }

    pub fn is_native_asset_symbol(self, symbol: &str) -> bool {
        let up = symbol.trim().to_ascii_uppercase();
        match self {
            Self::HyperEVM => up == "HYPE" || up == "WHYPE",
            Self::Polygon => up == "POL" || up == "WPOL" || up == "MATIC" || up == "WMATIC",
            Self::Monad => up == "MON" || up == "WMON",
            _ => up == "ETH" || up == "WETH",
        }
    }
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

/// Phase 1 Dry-Run Morpho Blue Liquidation Detector configuration (read-only, NO private keys).
#[derive(Debug, Clone)]
pub struct MorphoBotConfig {
    pub chain: MorphoChainPreset,
    pub rpc_wss_url: Option<String>,
    pub rpc_http_urls: Vec<String>,
    pub graphql_url: String,
    pub graphql_refresh_secs: u64,
    pub seed_hf_min: f64,
    pub seed_hf_max: f64,
    pub max_seed_fetch: usize,
    pub max_scan_positions: usize,
    pub scan_interval_ms: u64,
    pub min_debt_usd: f64,
    pub min_profit_usd: f64,
    pub slippage_bps: u64,
    pub estimated_gas: u64,
    pub priority_fee_gwei: f64,
    pub gas_buffer_bps: u64,
    pub max_zombie_blocks: u64,
    pub stale_block_timeout_secs: u64,
    pub history_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
}

impl MorphoBotConfig {
    pub fn from_env() -> Result<Self> {
        let chain = MorphoChainPreset::from_env_str(&env_or_default("CHAIN", "base"))?;

        let rpc_wss_url = env::var("RPC_WSS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref wss_url) = rpc_wss_url {
            if !(wss_url.starts_with("wss://") || wss_url.starts_with("ws://")) {
                bail!("RPC_WSS_URL must start with wss:// or ws://");
            }
            if wss_url.contains("YOUR_API_KEY") {
                bail!("RPC_WSS_URL still contains placeholder YOUR_API_KEY");
            }
        }

        let rpc_http_raw = env_or_default("RPC_HTTP_URL", "");
        let rpc_http_urls: Vec<String> = if rpc_http_raw.is_empty() {
            chain
                .default_http_rpcs()
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            rpc_http_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if rpc_http_urls.is_empty() {
            bail!(
                "RPC_HTTP_URL is required for CHAIN={} (no default public HTTP RPC preset)",
                chain.name()
            );
        }
        for url in &rpc_http_urls {
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                bail!("RPC_HTTP_URL entry '{url}' must start with https:// or http://");
            }
            if url.contains("YOUR_API_KEY") {
                bail!("RPC_HTTP_URL still contains placeholder YOUR_API_KEY");
            }
        }

        let graphql_url = env_or_default("MORPHO_GRAPHQL_URL", "https://blue-api.morpho.org/graphql");
        let graphql_refresh_secs = parse_env("MORPHO_GRAPHQL_REFRESH_SECS", 60u64)?.max(15);
        let seed_hf_min = parse_env("MORPHO_SEED_HF_MIN", 0.95f64)?;
        let seed_hf_max = parse_env("MORPHO_SEED_HF_MAX", 1.12f64)?;
        let max_seed_fetch = parse_env("MORPHO_MAX_SEED_FETCH", 2_000usize)?.max(100);
        let max_scan_positions = parse_env("MORPHO_MAX_SCAN_POSITIONS", 250usize)?.max(10);
        let scan_interval_ms = parse_env("MORPHO_SCAN_INTERVAL_MS", 2_000u64)?.max(250);
        let min_debt_usd = parse_env("MORPHO_MIN_DEBT_USD", 10.0f64)?;
        let min_profit_usd = parse_env("MORPHO_MIN_PROFIT_USD", 0.50f64)?;
        let slippage_bps = parse_env("MORPHO_SLIPPAGE_BPS", 40u64)?;
        let estimated_gas = parse_env("MORPHO_ESTIMATED_GAS", 420_000u64)?;
        let priority_fee_gwei = parse_env("MORPHO_PRIORITY_FEE_GWEI", 0.01f64)?;
        let gas_buffer_bps = parse_env("MORPHO_GAS_BUFFER_BPS", 1_500u64)?;
        let max_zombie_blocks = parse_env("MORPHO_MAX_ZOMBIE_BLOCKS", 30u64)?;
        let stale_block_timeout_secs = parse_env("STALE_BLOCK_TIMEOUT_SECS", 60u64)?;

        let default_history = format!("data/morpho/{}_history.json", chain.name());
        let history_path = PathBuf::from(env_or_default("MORPHO_HISTORY_PATH", &default_history));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        if seed_hf_min <= 0.0 || seed_hf_max <= seed_hf_min {
            bail!("Invalid MORPHO_SEED_HF_MIN/MAX range ({seed_hf_min}..{seed_hf_max})");
        }

        Ok(Self {
            chain,
            rpc_wss_url,
            rpc_http_urls,
            graphql_url,
            graphql_refresh_secs,
            seed_hf_min,
            seed_hf_max,
            max_seed_fetch,
            max_scan_positions,
            scan_interval_ms,
            min_debt_usd,
            min_profit_usd,
            slippage_bps,
            estimated_gas,
            priority_fee_gwei,
            gas_buffer_bps,
            max_zombie_blocks,
            stale_block_timeout_secs,
            history_path,
            dashboard_bind,
            log_format,
        })
    }

    pub fn redacted_wss_url(&self) -> Option<String> {
        self.rpc_wss_url.as_deref().map(redact_url)
    }

    pub fn redacted_http_urls(&self) -> Vec<String> {
        self.rpc_http_urls.iter().map(|u| redact_url(u)).collect()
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
