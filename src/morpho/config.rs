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
                "https://eth-mainnet.public.blastapi.io",
                "https://eth.drpc.org",
                "https://rpc.mevblocker.io",
            ],
        }
    }

    pub fn default_wss_rpcs(self) -> &'static [&'static str] {
        match self {
            Self::Ethereum => &[
                "wss://ethereum-rpc.publicnode.com",
                "wss://eth.drpc.org",
            ],
            Self::Arbitrum => &[
                "wss://arbitrum-one-rpc.publicnode.com",
                "wss://arbitrum.drpc.org",
            ],
            Self::Base => &[
                "wss://base-rpc.publicnode.com",
                "wss://base.drpc.org",
            ],
            Self::Optimism => &["wss://optimism-rpc.publicnode.com"],
            Self::Polygon => &["wss://polygon-bor-rpc.publicnode.com"],
            Self::HyperEVM => &["wss://hyperliquid.drpc.org"],
            Self::WorldChain | Self::Katana | Self::Monad => &[],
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

    pub fn kyberswap_slug(self) -> Option<&'static str> {
        match self {
            Self::Base => Some("base"),
            Self::HyperEVM => Some("hyperevm"),
            Self::Arbitrum => Some("arbitrum"),
            Self::Polygon => Some("polygon"),
            Self::Monad => Some("monad"),
            Self::Optimism => Some("optimism"),
            Self::Ethereum => Some("ethereum"),
            Self::WorldChain | Self::Katana => None,
        }
    }

    pub fn default_allowed_routers(self) -> &'static [Address] {
        const KYBER: Address = address!("6131B5fae19EA4f9D964eAc0408E4408b66337b5");
        const LIFI: Address = address!("1231DEB6f5749EF6cE6943a275A1D3E7486F4EaE");
        const SUSHI_KATANA: Address = address!("ac4c6e212a361c968f1725b4d055b47e63f80b75");
        const UNIV3_WORLD: Address = address!("091AD9e2e6e5eD44c1c66dB50e49A601F9f36cF6");

        match self {
            Self::Katana => &[SUSHI_KATANA, LIFI],
            Self::WorldChain => &[LIFI, UNIV3_WORLD],
            _ => &[KYBER, LIFI],
        }
    }

    pub fn wrapped_native_address(self) -> Option<Address> {
        match self {
            Self::Ethereum => Some(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2")),
            Self::Base | Self::Optimism | Self::WorldChain => {
                Some(address!("4200000000000000000000000000000000000006"))
            }
            Self::Arbitrum => Some(address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1")),
            Self::Polygon => Some(address!("0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270")),
            Self::HyperEVM => Some(address!("5555555555555555555555555555555555555555")),
            Self::Monad => Some(address!("3bd359C1119dA7Da1D913D1C4D2B7c461115433A")),
            Self::Katana => None,
        }
    }

    pub fn default_execution_rpcs(self) -> &'static [&'static str] {
        match self {
            // Mandatory MEV / zero-revert-gas protection across Ethereum private builders
            Self::Ethereum => &[
                "https://rpc.flashbots.net/fast",
                "https://rpc.mevblocker.io",
            ],
            _ => &[],
        }
    }

    pub fn default_max_gas_price_gwei(self) -> f64 {
        match self {
            Self::Ethereum => 80.0,
            Self::Monad => 250.0,
            Self::Polygon => 300.0,
            _ => 20.0,
        }
    }

    pub fn default_gas_refill_trigger_native(self) -> f64 {
        match self {
            Self::Ethereum => 0.015,
            Self::HyperEVM => 0.5,
            Self::Monad => 1.5,
            Self::Polygon => 5.0,
            _ => 0.005,
        }
    }

    pub fn default_hot_scan_interval_ms(self) -> u64 {
        match self {
            Self::Ethereum => 1_000,
            _ => 400,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    DryRun,
    SimulateContract,
    Live,
}

impl ExecutionMode {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "dry_run" | "dryrun" | "dry-run" => Ok(Self::DryRun),
            "simulate_contract" | "simulate" | "sim" => Ok(Self::SimulateContract),
            "live" | "prod" | "production" => Ok(Self::Live),
            other => bail!(
                "Unsupported EXECUTION_MODE '{other}'. Expected 'dry_run', 'simulate_contract', or 'live'"
            ),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DryRun => "DRY_RUN",
            Self::SimulateContract => "SIMULATE_CONTRACT",
            Self::Live => "LIVE",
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

/// Morpho Blue Liquidation Detector & Staged Flash-Execution configuration.
#[derive(Debug, Clone)]
pub struct MorphoBotConfig {
    pub chain: MorphoChainPreset,
    pub rpc_wss_urls: Vec<String>,
    pub rpc_http_urls: Vec<String>,
    pub graphql_url: String,
    pub graphql_refresh_secs: u64,
    pub seed_hf_min: f64,
    pub seed_hf_max: f64,
    pub max_seed_fetch: usize,
    pub max_scan_positions: usize,
    pub scan_interval_ms: u64,
    pub hot_scan_interval_ms: u64,
    pub hot_scan_limit: usize,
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
    // Phase 2 staged execution & safety parameters
    pub execution_mode: ExecutionMode,
    pub liquidator_contract: Option<Address>,
    pub executor_private_key: Option<String>,
    pub executor_address_override: Option<Address>,
    pub execution_rpc_urls: Vec<String>,
    pub allowed_routers: Vec<Address>,
    pub min_live_profit_usd: f64,
    pub max_gas_price_gwei: f64,
    pub max_daily_gas_spend_usd: f64,
    pub max_consecutive_reverts: u32,
    pub liq_cooldown_secs: u64,
    pub auto_gas_refill_enabled: bool,
    pub auto_gas_refill_trigger_native: f64,
    pub discord_webhook_url: Option<String>,
    pub discord_notify_dry_run: bool,
    pub discord_notify_all: bool,
}

impl MorphoBotConfig {
    pub fn from_env() -> Result<Self> {
        let chain = MorphoChainPreset::from_env_str(&env_or_default("CHAIN", "base"))?;

        let rpc_wss_raw = env_or_default("RPC_WSS_URL", "");
        let rpc_wss_urls: Vec<String> = if rpc_wss_raw.eq_ignore_ascii_case("none")
            || rpc_wss_raw.eq_ignore_ascii_case("off")
        {
            Vec::new()
        } else if rpc_wss_raw.is_empty() {
            chain
                .default_wss_rpcs()
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            rpc_wss_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        for wss_url in &rpc_wss_urls {
            if !(wss_url.starts_with("wss://") || wss_url.starts_with("ws://")) {
                bail!("RPC_WSS_URL entry '{wss_url}' must start with wss:// or ws://");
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
        let graphql_refresh_secs = parse_env("MORPHO_GRAPHQL_REFRESH_SECS", 30u64)?.max(15);
        let seed_hf_min = parse_env("MORPHO_SEED_HF_MIN", 0.80f64)?;
        let seed_hf_max = parse_env("MORPHO_SEED_HF_MAX", 1.12f64)?;
        let max_seed_fetch = parse_env("MORPHO_MAX_SEED_FETCH", 2_000usize)?.max(100);
        let max_scan_positions = parse_env("MORPHO_MAX_SCAN_POSITIONS", 350usize)?.max(10);
        let scan_interval_ms = parse_env("MORPHO_SCAN_INTERVAL_MS", 2_000u64)?.max(250);
        let hot_scan_interval_ms = parse_env(
            "MORPHO_HOT_SCAN_INTERVAL_MS",
            chain.default_hot_scan_interval_ms(),
        )?
        .max(200);
        let hot_scan_limit = parse_env("MORPHO_HOT_SCAN_LIMIT", 25usize)?.clamp(5, 80);
        let min_debt_usd = parse_env("MORPHO_MIN_DEBT_USD", 10.0f64)?;
        let min_profit_usd = parse_env("MORPHO_MIN_PROFIT_USD", 0.30f64)?;
        let slippage_bps = parse_env("MORPHO_SLIPPAGE_BPS", 40u64)?;
        let estimated_gas = parse_env("MORPHO_ESTIMATED_GAS", 350_000u64)?;
        let priority_fee_gwei = parse_env("MORPHO_PRIORITY_FEE_GWEI", 0.01f64)?;
        let gas_buffer_bps = parse_env("MORPHO_GAS_BUFFER_BPS", 1_500u64)?;
        let max_zombie_blocks = parse_env("MORPHO_MAX_ZOMBIE_BLOCKS", 30u64)?;
        let stale_block_timeout_secs = parse_env("STALE_BLOCK_TIMEOUT_SECS", 60u64)?;

        let default_history = format!("data/morpho/{}_history.json", chain.name());
        let history_path = PathBuf::from(env_or_default("MORPHO_HISTORY_PATH", &default_history));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        let execution_mode =
            ExecutionMode::from_env_str(&env_or_default("EXECUTION_MODE", "dry_run"))?;
        let liquidator_contract = parse_optional_address("LIQUIDATOR_CONTRACT_ADDRESS")?;
        let executor_private_key = env::var("EXECUTOR_PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains("YOUR_"));
        let executor_address_override = parse_optional_address("EXECUTOR_ADDRESS")?;
        let exec_rpc_raw = env_or_default("EXECUTION_RPC_URL", "");
        let execution_rpc_urls: Vec<String> = if !exec_rpc_raw.is_empty() {
            exec_rpc_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else if !chain.default_execution_rpcs().is_empty() {
            chain
                .default_execution_rpcs()
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            rpc_http_urls.clone()
        };
        for exec_rpc in &execution_rpc_urls {
            if !(exec_rpc.starts_with("https://") || exec_rpc.starts_with("http://")) {
                bail!("EXECUTION_RPC_URL entry '{exec_rpc}' must start with https:// or http://");
            }
        }

        let allowed_routers_raw = env_or_default("ALLOWED_ROUTERS", "");
        let allowed_routers: Vec<Address> = if allowed_routers_raw.is_empty() {
            chain.default_allowed_routers().to_vec()
        } else {
            let mut out = Vec::new();
            for item in allowed_routers_raw.split(',') {
                let t = item.trim();
                if t.is_empty() {
                    continue;
                }
                let addr: Address = t
                    .parse()
                    .map_err(|e| anyhow::anyhow!("Invalid address '{t}' in ALLOWED_ROUTERS: {e}"))?;
                out.push(addr);
            }
            out
        };

        let min_live_profit_usd =
            parse_env("MIN_LIVE_PROFIT_USD", min_profit_usd.max(0.50))?.max(0.01);
        let max_gas_price_gwei =
            parse_env("MAX_GAS_PRICE_GWEI", chain.default_max_gas_price_gwei())?.max(0.01);
        let max_daily_gas_spend_usd = parse_env("MAX_DAILY_GAS_SPEND_USD", 5.0f64)?.max(0.10);
        let max_consecutive_reverts = parse_env("MAX_CONSECUTIVE_REVERTS", 3u32)?.max(1);
        let liq_cooldown_secs = parse_env("LIQ_COOLDOWN_SECS", 30u64)?;
        let auto_gas_refill_enabled = parse_env("AUTO_GAS_REFILL_ENABLED", true)?;
        let auto_gas_refill_trigger_native = parse_env(
            "AUTO_GAS_REFILL_TRIGGER_NATIVE",
            chain.default_gas_refill_trigger_native(),
        )?;

        let discord_webhook_url = env::var("DISCORD_WEBHOOK_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains("YOUR_"))
            .or_else(|| {
                env::var("DISCORD_WEBHOOK_URL_GLOBAL")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && !s.contains("YOUR_"))
            });
        if let Some(ref url) = discord_webhook_url {
            if !url.starts_with("https://") {
                bail!("DISCORD_WEBHOOK_URL must start with https://");
            }
        }
        let discord_notify_dry_run =
            parse_bool_with_global("DISCORD_NOTIFY_DRY_RUN", "DISCORD_NOTIFY_DRY_RUN_GLOBAL", false)?;
        let discord_notify_all =
            parse_bool_with_global("DISCORD_NOTIFY_ALL", "DISCORD_NOTIFY_ALL_GLOBAL", false)?;

        if execution_mode != ExecutionMode::DryRun && liquidator_contract.is_none() {
            bail!(
                "LIQUIDATOR_CONTRACT_ADDRESS is required when EXECUTION_MODE={}",
                execution_mode.label()
            );
        }
        if execution_mode == ExecutionMode::Live && executor_private_key.is_none() {
            bail!("EXECUTOR_PRIVATE_KEY is required when EXECUTION_MODE=live");
        }

        if seed_hf_min <= 0.0 || seed_hf_max <= seed_hf_min {
            bail!("Invalid MORPHO_SEED_HF_MIN/MAX range ({seed_hf_min}..{seed_hf_max})");
        }

        Ok(Self {
            chain,
            rpc_wss_urls,
            rpc_http_urls,
            graphql_url,
            graphql_refresh_secs,
            seed_hf_min,
            seed_hf_max,
            max_seed_fetch,
            max_scan_positions,
            scan_interval_ms,
            hot_scan_interval_ms,
            hot_scan_limit,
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
            execution_mode,
            liquidator_contract,
            executor_private_key,
            executor_address_override,
            execution_rpc_urls,
            allowed_routers,
            min_live_profit_usd,
            max_gas_price_gwei,
            max_daily_gas_spend_usd,
            max_consecutive_reverts,
            liq_cooldown_secs,
            auto_gas_refill_enabled,
            auto_gas_refill_trigger_native,
            discord_webhook_url,
            discord_notify_dry_run,
            discord_notify_all,
        })
    }

    pub fn redacted_wss_urls(&self) -> Vec<String> {
        self.rpc_wss_urls.iter().map(|u| redact_url(u)).collect()
    }

    pub fn redacted_http_urls(&self) -> Vec<String> {
        self.rpc_http_urls.iter().map(|u| redact_url(u)).collect()
    }
}

fn parse_optional_address(key: &str) -> Result<Option<Address>> {
    match env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.contains("YOUR_") {
                return Ok(None);
            }
            let addr: Address = trimmed
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid address for {key} ('{trimmed}'): {e}"))?;
            Ok(Some(addr))
        }
        Err(_) => Ok(None),
    }
}

fn env_or_default(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse_bool_with_global(key: &str, global_key: &str, default: bool) -> Result<bool> {
    if env::var(key)
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        parse_env(key, default)
    } else {
        parse_env(global_key, default)
    }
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
