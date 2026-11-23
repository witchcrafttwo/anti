use std::collections::{HashMap, HashSet};

use alloy::{
    primitives::{aliases::{I24, U24}, Address, Bytes, U256},
    providers::DynProvider,
    sol_types::SolCall,
};
use anyhow::{Context, Result};
use tracing::info;

use crate::{
    config::{ArbBotConfig, TokenPairSpec},
    contracts::{
        IAeroCLFactory, IAeroV2Factory, IAeroV2Pool, IMulticall3, IUniswapV3Factory,
        IUniswapV3Pool,
    },
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DexKind {
    UniswapV3 { fee_pips: u32 },
    AerodromeCL { tick_spacing: i32, fee_pips: u32 },
    AerodromeV2 { stable: bool, fee_bps: f64 },
    PancakeV3 { fee_pips: u32 },
    SushiV3 { fee_pips: u32 },
}

impl DexKind {
    pub fn label(self) -> String {
        match self {
            Self::UniswapV3 { fee_pips } => format!("UniswapV3 ({:.2}%)", fee_pips as f64 / 10_000.0),
            Self::AerodromeCL {
                tick_spacing,
                fee_pips,
            } => format!(
                "AeroCL ts={tick_spacing} ({:.2}%)",
                fee_pips as f64 / 10_000.0
            ),
            Self::AerodromeV2 { stable, fee_bps } => format!(
                "AeroV2 {} ({:.2}%)",
                if stable { "Stable" } else { "Volatile" },
                fee_bps / 100.0
            ),
            Self::PancakeV3 { fee_pips } => {
                format!("PancakeV3 ({:.2}%)", fee_pips as f64 / 10_000.0)
            }
            Self::SushiV3 { fee_pips } => format!("SushiV3 ({:.2}%)", fee_pips as f64 / 10_000.0),
        }
    }

    pub fn fee_bps(self) -> f64 {
        match self {
            Self::UniswapV3 { fee_pips }
            | Self::AerodromeCL { fee_pips, .. }
            | Self::PancakeV3 { fee_pips }
            | Self::SushiV3 { fee_pips } => fee_pips as f64 / 100.0,
            Self::AerodromeV2 { fee_bps, .. } => fee_bps,
        }
    }

    pub fn is_v3_like(self) -> bool {
        !matches!(self, Self::AerodromeV2 { .. })
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredPool {
    pub pair_idx: usize,
    pub pair_symbol: String,
    pub address: Address,
    pub dex: DexKind,
    pub base_is_token0: bool,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub base_address: Address,
    pub quote_address: Address,
    pub quote_decimals: u8,
}

#[derive(Clone)]
struct CandidateQuery {
    pair_idx: usize,
    dex_proto: DexProto,
    call: IMulticall3::Call3,
}

#[derive(Debug, Clone, Copy)]
enum DexProto {
    UniswapV3(u32),
    AerodromeCL(i32),
    AerodromeV2(bool),
    PancakeV3(u32),
    SushiV3(u32),
}

/// Discovers active multi-DEX liquidity pools for all configured pairs using factory contracts via Multicall3.
pub async fn discover_active_pools(
    provider: &DynProvider,
    config: &ArbBotConfig,
) -> Result<Vec<DiscoveredPool>> {
    let mut queries = Vec::new();
    let dex = &config.dex;

    for (pair_idx, pair) in config.pairs.iter().enumerate() {
        let a = pair.base.address;
        let b = pair.quote.address;

        if let Some(factory) = dex.uniswap_v3_factory {
            for fee in [100u32, 500, 3000, 10000] {
                queries.push(CandidateQuery {
                    pair_idx,
                    dex_proto: DexProto::UniswapV3(fee),
                    call: IMulticall3::Call3 {
                        target: factory,
                        allowFailure: true,
                        callData: Bytes::from(
                            IUniswapV3Factory::getPoolCall {
                                tokenA: a,
                                tokenB: b,
                                fee: U24::from(fee),
                            }
                            .abi_encode(),
                        ),
                    },
                });
            }
        }

        if let Some(factory) = dex.aero_cl_factory {
            for ts in [1i32, 50, 100, 200, 2000] {
                queries.push(CandidateQuery {
                    pair_idx,
                    dex_proto: DexProto::AerodromeCL(ts),
                    call: IMulticall3::Call3 {
                        target: factory,
                        allowFailure: true,
                        callData: Bytes::from(
                            IAeroCLFactory::getPoolCall {
                                tokenA: a,
                                tokenB: b,
                                tickSpacing: I24::try_from(ts).unwrap_or(I24::ZERO),
                            }
                            .abi_encode(),
                        ),
                    },
                });
            }
        }

        if let Some(factory) = dex.aero_v2_factory {
            let modes: &[bool] = if pair.check_stable_v2 {
                &[false, true]
            } else {
                &[false]
            };
            for &stable in modes {
                queries.push(CandidateQuery {
                    pair_idx,
                    dex_proto: DexProto::AerodromeV2(stable),
                    call: IMulticall3::Call3 {
                        target: factory,
                        allowFailure: true,
                        callData: Bytes::from(
                            IAeroV2Factory::getPoolCall {
                                tokenA: a,
                                tokenB: b,
                                stable,
                            }
                            .abi_encode(),
                        ),
                    },
                });
            }
        }

        if let Some(factory) = dex.pancake_v3_factory {
            for fee in [100u32, 500, 2500, 10000] {
                queries.push(CandidateQuery {
                    pair_idx,
                    dex_proto: DexProto::PancakeV3(fee),
                    call: IMulticall3::Call3 {
                        target: factory,
                        allowFailure: true,
                        callData: Bytes::from(
                            IUniswapV3Factory::getPoolCall {
                                tokenA: a,
                                tokenB: b,
                                fee: U24::from(fee),
                            }
                            .abi_encode(),
                        ),
                    },
                });
            }
        }

        if let Some(factory) = dex.sushi_v3_factory {
            for fee in [100u32, 500, 3000, 10000] {
                queries.push(CandidateQuery {
                    pair_idx,
                    dex_proto: DexProto::SushiV3(fee),
                    call: IMulticall3::Call3 {
                        target: factory,
                        allowFailure: true,
                        callData: Bytes::from(
                            IUniswapV3Factory::getPoolCall {
                                tokenA: a,
                                tokenB: b,
                                fee: U24::from(fee),
                            }
                            .abi_encode(),
                        ),
                    },
                });
            }
        }
    }

    let multicall = IMulticall3::new(dex.multicall3, provider);
    let mut raw_found: Vec<(usize, DexProto, Address)> = Vec::new();
    let mut seen_addrs = HashSet::new();

    for chunk in queries.chunks(150) {
        let calls: Vec<IMulticall3::Call3> = chunk.iter().map(|q| q.call.clone()).collect();
        let results = multicall
            .aggregate3(calls)
            .call()
            .await
            .context("Multicall3 failed during DEX factory pool discovery")?;

        for (q, res) in chunk.iter().zip(results.iter()) {
            if !res.success || res.returnData.len() < 32 {
                continue;
            }
            let addr = Address::from_slice(&res.returnData[12..32]);
            if addr != Address::ZERO && seen_addrs.insert(addr) {
                raw_found.push((q.pair_idx, q.dex_proto, addr));
            }
        }
    }

    if raw_found.is_empty() {
        return Ok(Vec::new());
    }

    // Batch metadata & initial liquidity check: 3 calls per pool (token0, liquidity/reserves, fee)
    let mut meta_calls = Vec::with_capacity(raw_found.len() * 3);
    for &(_, proto, pool_addr) in &raw_found {
        match proto {
            DexProto::AerodromeV2(stable) => {
                meta_calls.push(IMulticall3::Call3 {
                    target: pool_addr,
                    allowFailure: true,
                    callData: Bytes::from(IAeroV2Pool::token0Call {}.abi_encode()),
                });
                meta_calls.push(IMulticall3::Call3 {
                    target: pool_addr,
                    allowFailure: true,
                    callData: Bytes::from(IAeroV2Pool::getReservesCall {}.abi_encode()),
                });
                let factory = dex.aero_v2_factory.unwrap_or(Address::ZERO);
                meta_calls.push(IMulticall3::Call3 {
                    target: factory,
                    allowFailure: true,
                    callData: Bytes::from(
                        IAeroV2Factory::getFeeCall {
                            pool: pool_addr,
                            stable,
                        }
                        .abi_encode(),
                    ),
                });
            }
            _ => {
                meta_calls.push(IMulticall3::Call3 {
                    target: pool_addr,
                    allowFailure: true,
                    callData: Bytes::from(IUniswapV3Pool::token0Call {}.abi_encode()),
                });
                meta_calls.push(IMulticall3::Call3 {
                    target: pool_addr,
                    allowFailure: true,
                    callData: Bytes::from(IUniswapV3Pool::liquidityCall {}.abi_encode()),
                });
                meta_calls.push(IMulticall3::Call3 {
                    target: pool_addr,
                    allowFailure: true,
                    callData: Bytes::from(IUniswapV3Pool::feeCall {}.abi_encode()),
                });
            }
        }
    }

    let mut meta_results = Vec::with_capacity(meta_calls.len());
    for chunk in meta_calls.chunks(150) {
        let res = multicall
            .aggregate3(chunk.to_vec())
            .call()
            .await
            .context("Multicall3 failed during pool metadata verification")?;
        meta_results.extend(res);
    }

    let mut active_pools = Vec::new();
    for (idx, &(pair_idx, proto, pool_addr)) in raw_found.iter().enumerate() {
        let pair: &TokenPairSpec = &config.pairs[pair_idx];
        let r_tok0 = &meta_results[idx * 3];
        let r_liq = &meta_results[idx * 3 + 1];
        let r_fee = &meta_results[idx * 3 + 2];

        if !r_tok0.success || !r_liq.success || r_tok0.returnData.len() < 32 {
            continue;
        }
        let token0 = Address::from_slice(&r_tok0.returnData[12..32]);
        let base_is_token0 = if token0 == pair.base.address {
            true
        } else if token0 == pair.quote.address {
            false
        } else {
            continue;
        };

        let (token0_decimals, token1_decimals) = if base_is_token0 {
            (pair.base.decimals, pair.quote.decimals)
        } else {
            (pair.quote.decimals, pair.base.decimals)
        };

        let dex_kind = match proto {
            DexProto::AerodromeV2(stable) => {
                let Ok(reserves) = IAeroV2Pool::getReservesCall::abi_decode_returns(&r_liq.returnData)
                else {
                    continue;
                };
                if reserves._reserve0.is_zero() || reserves._reserve1.is_zero() {
                    continue;
                }
                let fee_bps = if r_fee.success {
                    IAeroV2Factory::getFeeCall::abi_decode_returns(&r_fee.returnData)
                        .map(|v| v.to::<u64>() as f64)
                        .unwrap_or(if stable { 5.0 } else { 30.0 })
                } else if stable {
                    5.0
                } else {
                    30.0
                };
                DexKind::AerodromeV2 { stable, fee_bps }
            }
            DexProto::UniswapV3(fee_pips) => {
                let Ok(liq) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData)
                else {
                    continue;
                };
                if liq == 0 {
                    continue;
                }
                DexKind::UniswapV3 { fee_pips }
            }
            DexProto::AerodromeCL(tick_spacing) => {
                let Ok(liq) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData)
                else {
                    continue;
                };
                if liq == 0 {
                    continue;
                }
                let actual_fee = if r_fee.success {
                    IUniswapV3Pool::feeCall::abi_decode_returns(&r_fee.returnData)
                        .map(|v| v.to::<u32>())
                        .unwrap_or(default_cl_fee_pips(tick_spacing))
                } else {
                    default_cl_fee_pips(tick_spacing)
                };
                DexKind::AerodromeCL {
                    tick_spacing,
                    fee_pips: actual_fee,
                }
            }
            DexProto::PancakeV3(fee_pips) => {
                let Ok(liq) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData)
                else {
                    continue;
                };
                if liq == 0 {
                    continue;
                }
                DexKind::PancakeV3 { fee_pips }
            }
            DexProto::SushiV3(fee_pips) => {
                let Ok(liq) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData)
                else {
                    continue;
                };
                if liq == 0 {
                    continue;
                }
                DexKind::SushiV3 { fee_pips }
            }
        };

        active_pools.push(DiscoveredPool {
            pair_idx,
            pair_symbol: pair.symbol(),
            address: pool_addr,
            dex: dex_kind,
            base_is_token0,
            token0_decimals,
            token1_decimals,
            base_address: pair.base.address,
            quote_address: pair.quote.address,
            quote_decimals: pair.quote.decimals,
        });
    }

    // Keep only pairs with at least 2 active pools so cross-pool arbitrage is possible
    let mut counts_per_pair: HashMap<usize, usize> = HashMap::new();
    for p in &active_pools {
        *counts_per_pair.entry(p.pair_idx).or_insert(0) += 1;
    }
    active_pools.retain(|p| counts_per_pair.get(&p.pair_idx).copied().unwrap_or(0) >= 2);

    // Log discovery summary grouped by pair
    let mut by_pair: HashMap<String, Vec<String>> = HashMap::new();
    for p in &active_pools {
        by_pair
            .entry(p.pair_symbol.clone())
            .or_default()
            .push(p.dex.label());
    }
    for (pair_sym, labels) in &by_pair {
        info!(
            pair = %pair_sym,
            pool_count = labels.len(),
            pools = %labels.join(", "),
            "Discovered active DEX pools for pair"
        );
    }
    info!(
        total_pools = active_pools.len(),
        active_pairs = by_pair.len(),
        "DEX pool discovery completed"
    );

    Ok(active_pools)
}

fn default_cl_fee_pips(tick_spacing: i32) -> u32 {
    match tick_spacing {
        1 => 100,
        50 => 500,
        100 => 500,
        200 => 3000,
        _ => 10000,
    }
}

pub fn u256_to_f64(val: U256) -> f64 {
    if val.is_zero() {
        return 0.0;
    }
    val.to_string().parse::<f64>().unwrap_or(f64::INFINITY)
}
