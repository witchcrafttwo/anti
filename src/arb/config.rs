use std::{env, fs, path::PathBuf, str::FromStr};

use alloy::primitives::{address, Address};
use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArbChainPreset {
    Base,
    Arbitrum,
}

impl ArbChainPreset {
    pub fn from_env_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "base" => Ok(Self::Base),
            "arbitrum" | "arb" | "arbitrum-one" => Ok(Self::Arbitrum),
            other => bail!("Unsupported CHAIN '{other}' for dex-arb-bot. Supported: base, arbitrum"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Arbitrum => "arbitrum-one",
        }
    }

    pub fn chain_id(self) -> u64 {
        match self {
            Self::Base => 8453,
            Self::Arbitrum => 42161,
        }
    }

    pub fn explorer_url(self) -> &'static str {
        match self {
            Self::Base => "https://basescan.org",
            Self::Arbitrum => "https://arbiscan.io",
        }
    }

    pub fn dex_config(self) -> ChainDexConfig {
        match self {
            Self::Base => ChainDexConfig {
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                weth: address!("4200000000000000000000000000000000000006"),
                usdc: address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
                uniswap_v3_factory: Some(address!("33128a8fC17869897dcE68Ed026d694621f6FDfD")),
                uniswap_v3_quoter: Some(address!("3d4e44Eb1374240CE5F1B871ab261CD16335B76a")),
                aero_cl_factory: Some(address!("5e7BB104d84c7CB9B682AaC2F3d509f5F406809A")),
                aero_cl_quoter: Some(address!("254cF9E1E6e233aa1AC962CB9B05b2cFeAAe15b0")),
                aero_v2_factory: Some(address!("420DD381b31aEf6683db6B902084cB0FFECe40Da")),
                pancake_v3_factory: Some(address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865")),
                sushi_v3_factory: Some(address!("c35DADB65012ec5796536Bd9864Ed8773AbC74C4")),
            },
            Self::Arbitrum => ChainDexConfig {
                multicall3: address!("cA11bde05977b3631167028862bE2a173976CA11"),
                weth: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
                usdc: address!("af88d065e77c8cC2239327C5EDb3A432268e5831"),
                uniswap_v3_factory: Some(address!("1F98431c8aD98523631AE4a59f267346ea31F984")),
                uniswap_v3_quoter: Some(address!("61fFE014bA17989E743c5F6cB21bF9697530B21e")),
                aero_cl_factory: None,
                aero_cl_quoter: None,
                aero_v2_factory: None,
                pancake_v3_factory: Some(address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865")),
                sushi_v3_factory: Some(address!("1af415a1EbA07a4986a52B6f2e7dE7003D82231e")),
            },
        }
    }

    pub fn default_pairs(self) -> Vec<TokenPairSpec> {
        match self {
            Self::Base => {
                let weth = TokenSpec::new(
                    "WETH",
                    address!("4200000000000000000000000000000000000006"),
                    18,
                );
                let usdc = TokenSpec::new(
                    "USDC",
                    address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
                    6,
                );
                let cbbtc = TokenSpec::new(
                    "cbBTC",
                    address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf"),
                    8,
                );
                let wsteth = TokenSpec::new(
                    "wstETH",
                    address!("c1CBa3fCea344f92D9239c08C0568f6F2F0ee452"),
                    18,
                );
                let aero = TokenSpec::new(
                    "AERO",
                    address!("940181a94A35A4569E4529A3CDfB74e38FD98631"),
                    18,
                );
                let virtual_tok = TokenSpec::new(
                    "VIRTUAL",
                    address!("0b3e328455c4059EEb9e3f84b5543F74E24e7E1b"),
                    18,
                );
                let degen = TokenSpec::new(
                    "DEGEN",
                    address!("4ed4e862860bed51a9570b96d89ef5e1b0efefed"),
                    18,
                );
                let brett = TokenSpec::new(
                    "BRETT",
                    address!("532f27101965dd16442E59d40670FaF5eBB142E4"),
                    18,
                );

                vec![
                    TokenPairSpec::new(weth.clone(), usdc.clone(), false),
                    TokenPairSpec::new(cbbtc.clone(), weth.clone(), false),
                    TokenPairSpec::new(cbbtc, usdc.clone(), false),
                    TokenPairSpec::new(wsteth, weth.clone(), true),
                    TokenPairSpec::new(aero.clone(), weth.clone(), false),
                    TokenPairSpec::new(aero, usdc.clone(), false),
                    TokenPairSpec::new(virtual_tok.clone(), weth.clone(), false),
                    TokenPairSpec::new(virtual_tok, usdc.clone(), false),
                    TokenPairSpec::new(degen.clone(), weth.clone(), false),
                    TokenPairSpec::new(degen, usdc.clone(), false),
                    TokenPairSpec::new(brett.clone(), weth, false),
                    TokenPairSpec::new(brett, usdc, false),
                ]
            }
            Self::Arbitrum => {
                let weth = TokenSpec::new(
                    "WETH",
                    address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
                    18,
                );
                let usdc = TokenSpec::new(
                    "USDC",
                    address!("af88d065e77c8cC2239327C5EDb3A432268e5831"),
                    6,
                );
                let wbtc = TokenSpec::new(
                    "WBTC",
                    address!("2f2a2543B76A4166549F7aaB2e75Bef0aefC5B0f"),
                    8,
                );
                let wsteth = TokenSpec::new(
                    "wstETH",
                    address!("5979D7b546E38E414F7E9822514be443A4800529"),
                    18,
                );
                let arb = TokenSpec::new(
                    "ARB",
                    address!("912CE59144191C1204E64559FE8253a0e49E6548"),
                    18,
                );
                let gmx = TokenSpec::new(
                    "GMX",
                    address!("fc5A1A6EB076a2C7aD06eD22C90d7E710E35ad0a"),
                    18,
                );
                let pendle = TokenSpec::new(
                    "PENDLE",
                    address!("0c880f6761F1af8d9Aa9C466984b80DAb9a8c9e8"),
                    18,
                );

                vec![
                    TokenPairSpec::new(weth.clone(), usdc.clone(), false),
                    TokenPairSpec::new(wbtc, weth.clone(), false),
                    TokenPairSpec::new(wsteth, weth.clone(), true),
                    TokenPairSpec::new(arb.clone(), weth.clone(), false),
                    TokenPairSpec::new(arb, usdc, false),
                    TokenPairSpec::new(gmx, weth.clone(), false),
                    TokenPairSpec::new(pendle, weth, false),
                ]
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChainDexConfig {
    pub multicall3: Address,
    pub weth: Address,
    pub usdc: Address,
    pub uniswap_v3_factory: Option<Address>,
    pub uniswap_v3_quoter: Option<Address>,
    pub aero_cl_factory: Option<Address>,
    pub aero_cl_quoter: Option<Address>,
    pub aero_v2_factory: Option<Address>,
    pub pancake_v3_factory: Option<Address>,
    pub sushi_v3_factory: Option<Address>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenSpec {
    pub symbol: String,
    pub address: Address,
    pub decimals: u8,
}

impl TokenSpec {
    pub fn new(symbol: &str, address: Address, decimals: u8) -> Self {
        Self {
            symbol: symbol.to_string(),
            address,
            decimals,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenPairSpec {
    pub base: TokenSpec,
    pub quote: TokenSpec,
    #[serde(default)]
    pub check_stable_v2: bool,
}

impl TokenPairSpec {
    pub fn new(base: TokenSpec, quote: TokenSpec, check_stable_v2: bool) -> Self {
        Self {
            base,
            quote,
            check_stable_v2,
        }
    }

    pub fn symbol(&self) -> String {
        format!("{}/{}", self.base.symbol, self.quote.symbol)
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

/// Phase 1 Dry-Run DEX Arbitrage Bot configuration (read-only, NO private keys).
#[derive(Debug, Clone)]
pub struct ArbBotConfig {
    pub chain: ArbChainPreset,
    pub dex: ChainDexConfig,
    pub pairs: Vec<TokenPairSpec>,
    pub rpc_wss_url: String,
    pub rpc_http_url: Option<String>,
    pub scan_interval_ms: u64,
    pub min_net_spread_bps: f64,
    pub trade_sizes_usd: Vec<f64>,
    pub min_profit_usd: f64,
    pub min_pool_depth_usd: f64,
    pub estimated_gas: u64,
    pub priority_fee_gwei: f64,
    pub gas_buffer_bps: u64,
    pub flashloan_fee_bps: u64,
    pub stale_block_timeout_secs: u64,
    pub history_path: PathBuf,
    pub dashboard_bind: String,
    pub log_format: LogFormat,
}

impl ArbBotConfig {
    pub fn from_env() -> Result<Self> {
        let chain = ArbChainPreset::from_env_str(&env_or_default("CHAIN", "base"))?;
        let dex = chain.dex_config();

        let rpc_wss_url = env::var("RPC_WSS_URL")
            .context("RPC_WSS_URL is required (copy .env.arb.base.example to .env.arb.base)")?
            .trim()
            .to_string();
        if !(rpc_wss_url.starts_with("wss://") || rpc_wss_url.starts_with("ws://")) {
            bail!("RPC_WSS_URL must start with wss:// or ws://");
        }
        if rpc_wss_url.contains("YOUR_API_KEY") {
            bail!("RPC_WSS_URL still contains placeholder YOUR_API_KEY");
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

        let mut pairs = chain.default_pairs();
        if let Ok(custom_path) = env::var("ARB_CUSTOM_PAIRS_JSON") {
            let trimmed = custom_path.trim();
            if !trimmed.is_empty() {
                let raw = fs::read_to_string(trimmed)
                    .with_context(|| format!("Failed to read ARB_CUSTOM_PAIRS_JSON '{trimmed}'"))?;
                let extra: Vec<TokenPairSpec> = serde_json::from_str(&raw)
                    .with_context(|| format!("Failed to parse JSON in '{trimmed}'"))?;
                pairs.extend(extra);
            }
        }

        let scan_interval_ms = parse_env("ARB_SCAN_INTERVAL_MS", 2_000u64)?;
        let min_net_spread_bps = parse_env("ARB_MIN_NET_SPREAD_BPS", 3.0f64)?;
        let trade_sizes_usd =
            parse_f64_list(&env_or_default("ARB_TRADE_SIZES_USD", "100,300,1000,3000,10000"))?;
        let min_profit_usd = parse_env("ARB_MIN_PROFIT_USD", 0.20f64)?;
        let min_pool_depth_usd = parse_env("ARB_MIN_POOL_DEPTH_USD", 2_000.0f64)?;
        let estimated_gas = parse_env("ARB_ESTIMATED_GAS", 320_000u64)?;
        let priority_fee_gwei = parse_env("ARB_PRIORITY_FEE_GWEI", 0.01f64)?;
        let gas_buffer_bps = parse_env("ARB_GAS_BUFFER_BPS", 1500u64)?;
        let flashloan_fee_bps = parse_env("ARB_FLASHLOAN_FEE_BPS", 0u64)?;
        let stale_block_timeout_secs = parse_env("STALE_BLOCK_TIMEOUT_SECS", 45u64)?;
        let history_path = PathBuf::from(env_or_default(
            "ARB_HISTORY_PATH",
            "data/arb/base_history.json",
        ));
        let dashboard_bind = env_or_default("DASHBOARD_BIND", "0.0.0.0:18080");
        let log_format = LogFormat::from_env_str(&env_or_default("LOG_FORMAT", "pretty"))?;

        if trade_sizes_usd.is_empty() {
            bail!("ARB_TRADE_SIZES_USD must contain at least one positive USD size");
        }

        Ok(Self {
            chain,
            dex,
            pairs,
            rpc_wss_url,
            rpc_http_url,
            scan_interval_ms,
            min_net_spread_bps,
            trade_sizes_usd,
            min_profit_usd,
            min_pool_depth_usd,
            estimated_gas,
            priority_fee_gwei,
            gas_buffer_bps,
            flashloan_fee_bps,
            stale_block_timeout_secs,
            history_path,
            dashboard_bind,
            log_format,
        })
    }

    pub fn redacted_wss_url(&self) -> String {
        redact_url(&self.rpc_wss_url)
    }

    pub fn redacted_http_url(&self) -> Option<String> {
        self.rpc_http_url.as_deref().map(redact_url)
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

fn parse_f64_list(raw: &str) -> Result<Vec<f64>> {
    let mut out = Vec::new();
    for item in raw.split(',') {
        let t = item.trim();
        if t.is_empty() {
            continue;
        }
        let val: f64 = t
            .parse()
            .with_context(|| format!("Invalid float '{t}' in ARB_TRADE_SIZES_USD"))?;
        if val > 0.0 && val.is_finite() {
            out.push(val);
        }
    }
    Ok(out)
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
