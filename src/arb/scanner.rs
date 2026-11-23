use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{
        aliases::{I24, U160, U24},
        Address, Bytes, U256,
    },
    providers::DynProvider,
    sol_types::SolCall,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::{
    config::ArbBotConfig,
    contracts::{
        decode_slot0_raw, IAeroCLQuoterV2, IAeroV2Pool, IMulticall3, IUniswapV3Pool,
        IUniswapV3QuoterV2,
    },
    discovery::{u256_to_f64, DexKind, DiscoveredPool},
};

#[derive(Debug, Clone)]
pub struct PoolLiveState {
    pub pool: DiscoveredPool,
    pub price_quote_per_base: f64,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub reserve0: U256,
    pub reserve1: U256,
    pub depth_quote_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairSpreadView {
    pub pair_symbol: String,
    pub active_pools: usize,
    pub best_buy_dex: String,
    pub best_buy_pool: Address,
    pub best_buy_price: f64,
    pub best_buy_fee_bps: f64,
    pub best_sell_dex: String,
    pub best_sell_pool: Address,
    pub best_sell_price: f64,
    pub best_sell_fee_bps: f64,
    pub gross_spread_bps: f64,
    pub net_spread_bps: f64,
    pub min_depth_usd: f64,
    pub is_live_opportunity: bool,
    pub live_net_profit_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArbStats {
    pub total_opportunities: u64,
    pub multi_block_opportunities: u64,
    pub cumulative_peak_profit_usd: f64,
    pub total_duration_ms: u64,
    pub avg_duration_ms: u64,
    pub max_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbOpportunityRecord {
    pub started_unix: u64,
    pub ended_unix: Option<u64>,
    pub first_block: u64,
    pub last_block: u64,
    pub blocks_persisted: u64,
    pub duration_ms: u64,
    pub pair_symbol: String,
    pub buy_dex: String,
    pub buy_pool: Address,
    pub sell_dex: String,
    pub sell_pool: Address,
    pub gross_spread_bps: f64,
    pub net_spread_bps: f64,
    pub best_trade_size_usd: f64,
    pub gross_profit_usd: f64,
    pub flashloan_fee_usd: f64,
    pub gas_cost_usd: f64,
    pub peak_net_profit_usd: f64,
    pub quote_method: String,
    pub is_active: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ArbHistoryDiskCache {
    stats: ArbStats,
    recent_history: Vec<ArbOpportunityRecord>,
}

#[derive(Debug, Clone)]
struct ActiveOpportunity {
    started_at: Instant,
    record: ArbOpportunityRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArbDashboardSnapshot {
    pub chain: String,
    pub chain_id: u64,
    pub explorer_url: String,
    pub status: String,
    pub status_detail: String,
    pub uptime_secs: u64,
    pub server_time_unix: u64,
    pub latest_block_number: u64,
    pub last_block_age_secs: u64,
    pub stale_block_timeout_secs: u64,
    pub base_fee_gwei: f64,
    pub eth_price_usd: f64,
    pub monitored_pairs: usize,
    pub monitored_pools: usize,
    pub min_net_spread_bps: f64,
    pub min_profit_usd: f64,
    pub stats: ArbStats,
    pub pair_spreads: Vec<PairSpreadView>,
    pub active_opportunities: Vec<ArbOpportunityRecord>,
    pub recent_history: Vec<ArbOpportunityRecord>,
}

impl ArbDashboardSnapshot {
    pub fn initializing(config: &ArbBotConfig, detail: impl Into<String>) -> Self {
        Self {
            chain: config.chain.name().to_string(),
            chain_id: config.chain.chain_id(),
            explorer_url: config.chain.explorer_url().to_string(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.into(),
            uptime_secs: 0,
            server_time_unix: unix_now_secs(),
            latest_block_number: 0,
            last_block_age_secs: 0,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: 0.0,
            eth_price_usd: 0.0,
            monitored_pairs: 0,
            monitored_pools: 0,
            min_net_spread_bps: config.min_net_spread_bps,
            min_profit_usd: config.min_profit_usd,
            stats: ArbStats::default(),
            pair_spreads: Vec::new(),
            active_opportunities: Vec::new(),
            recent_history: Vec::new(),
        }
    }
}

pub struct ArbState {
    pub pools: Vec<DiscoveredPool>,
    pub latest_block_number: u64,
    pub latest_base_fee_wei: u128,
    pub eth_price_usd: f64,
    pub last_block_received_at: Instant,
    pub pair_spreads: Vec<PairSpreadView>,
    active_opps: HashMap<String, ActiveOpportunity>,
    pub stats: ArbStats,
    pub recent_history: Vec<ArbOpportunityRecord>,
}

impl ArbState {
    pub fn new(pools: Vec<DiscoveredPool>) -> Self {
        Self {
            pools,
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000, // 0.01 gwei safe fallback
            eth_price_usd: 0.0,
            last_block_received_at: Instant::now(),
            pair_spreads: Vec::new(),
            active_opps: HashMap::new(),
            stats: ArbStats::default(),
            recent_history: Vec::new(),
        }
    }

    pub fn load_history(&mut self, path: &Path) -> Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read arb history {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(0);
        }
        let disk: ArbHistoryDiskCache = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse arb history {}", path.display()))?;
        self.stats = disk.stats;
        self.recent_history = disk.recent_history;
        self.recent_history.truncate(100);
        info!(
            path = %path.display(),
            entries = self.recent_history.len(),
            total_opportunities = self.stats.total_opportunities,
            "Loaded DEX arbitrage dry-run history from disk"
        );
        Ok(self.recent_history.len())
    }

    pub fn save_history(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = ArbHistoryDiskCache {
            stats: self.stats.clone(),
            recent_history: self.recent_history.clone(),
        };
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&payload)?;
        if fs::write(&tmp_path, &serialized).is_err() || fs::rename(&tmp_path, path).is_err() {
            fs::write(path, &serialized)
                .with_context(|| format!("Failed to write arb history {}", path.display()))?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }

    /// Updates active opportunity tracking and finalizes any opportunities that closed on this block.
    /// Returns `true` if any opportunity closed (so caller can persist history).
    pub fn reconcile_opportunities(
        &mut self,
        block_number: u64,
        detected: Vec<SimulatedOpportunity>,
    ) -> bool {
        let now = Instant::now();
        let mut seen_keys = HashSet::new();

        for opp in detected {
            let key = format!(
                "{}|{}|{}",
                opp.pair_symbol, opp.buy_pool, opp.sell_pool
            );
            seen_keys.insert(key.clone());

            if let Some(active) = self.active_opps.get_mut(&key) {
                active.record.last_block = block_number.max(active.record.last_block);
                active.record.blocks_persisted =
                    active.record.last_block.saturating_sub(active.record.first_block) + 1;
                active.record.duration_ms = now.duration_since(active.started_at).as_millis() as u64;
                if opp.net_profit_usd > active.record.peak_net_profit_usd {
                    active.record.peak_net_profit_usd = opp.net_profit_usd;
                    active.record.best_trade_size_usd = opp.trade_size_usd;
                    active.record.gross_profit_usd = opp.gross_profit_usd;
                    active.record.flashloan_fee_usd = opp.flashloan_fee_usd;
                    active.record.gas_cost_usd = opp.gas_cost_usd;
                    active.record.gross_spread_bps = opp.gross_spread_bps;
                    active.record.net_spread_bps = opp.net_spread_bps;
                }
            } else {
                info!(
                    block = block_number,
                    pair = %opp.pair_symbol,
                    buy = %opp.buy_dex,
                    sell = %opp.sell_dex,
                    trade_usd = format!("{:.0}", opp.trade_size_usd),
                    net_spread_bps = format!("{:.2}", opp.net_spread_bps),
                    gross_profit_usd = format!("{:.4}", opp.gross_profit_usd),
                    gas_usd = format!("{:.4}", opp.gas_cost_usd),
                    net_profit_usd = format!("{:.4}", opp.net_profit_usd),
                    method = %opp.quote_method,
                    "[ARB OPPORTUNITY - LIVE]"
                );
                let rec = ArbOpportunityRecord {
                    started_unix: unix_now_secs(),
                    ended_unix: None,
                    first_block: block_number,
                    last_block: block_number,
                    blocks_persisted: 1,
                    duration_ms: 0,
                    pair_symbol: opp.pair_symbol,
                    buy_dex: opp.buy_dex,
                    buy_pool: opp.buy_pool,
                    sell_dex: opp.sell_dex,
                    sell_pool: opp.sell_pool,
                    gross_spread_bps: opp.gross_spread_bps,
                    net_spread_bps: opp.net_spread_bps,
                    best_trade_size_usd: opp.trade_size_usd,
                    gross_profit_usd: opp.gross_profit_usd,
                    flashloan_fee_usd: opp.flashloan_fee_usd,
                    gas_cost_usd: opp.gas_cost_usd,
                    peak_net_profit_usd: opp.net_profit_usd,
                    quote_method: opp.quote_method,
                    is_active: true,
                };
                self.active_opps.insert(
                    key,
                    ActiveOpportunity {
                        started_at: now,
                        record: rec,
                    },
                );
            }
        }

        let closed_keys: Vec<String> = self
            .active_opps
            .keys()
            .filter(|k| !seen_keys.contains(*k))
            .cloned()
            .collect();

        let mut any_closed = false;
        for key in closed_keys {
            if let Some(mut finished) = self.active_opps.remove(&key) {
                any_closed = true;
                finished.record.is_active = false;
                finished.record.ended_unix = Some(unix_now_secs());
                finished.record.duration_ms =
                    now.duration_since(finished.started_at).as_millis() as u64;
                finished.record.blocks_persisted = finished
                    .record
                    .last_block
                    .saturating_sub(finished.record.first_block)
                    + 1;

                self.stats.total_opportunities += 1;
                if finished.record.blocks_persisted >= 2 {
                    self.stats.multi_block_opportunities += 1;
                }
                self.stats.cumulative_peak_profit_usd += finished.record.peak_net_profit_usd;
                self.stats.total_duration_ms += finished.record.duration_ms;
                self.stats.avg_duration_ms =
                    self.stats.total_duration_ms / self.stats.total_opportunities;
                if finished.record.duration_ms > self.stats.max_duration_ms {
                    self.stats.max_duration_ms = finished.record.duration_ms;
                }

                info!(
                    pair = %finished.record.pair_symbol,
                    buy = %finished.record.buy_dex,
                    sell = %finished.record.sell_dex,
                    blocks = finished.record.blocks_persisted,
                    duration_ms = finished.record.duration_ms,
                    peak_net_profit_usd = format!("{:.4}", finished.record.peak_net_profit_usd),
                    "[ARB OPPORTUNITY - CLOSED]"
                );

                self.recent_history.insert(0, finished.record);
                self.recent_history.truncate(100);
            }
        }

        any_closed
    }

    pub fn build_dashboard_snapshot(
        &self,
        config: &ArbBotConfig,
        started_at: Instant,
        status_override: Option<(&str, &str)>,
    ) -> ArbDashboardSnapshot {
        let now = Instant::now();
        let last_block_age_secs = now.duration_since(self.last_block_received_at).as_secs();
        let (status, status_detail) = if let Some((s, d)) = status_override {
            (s.to_string(), d.to_string())
        } else if self.latest_block_number == 0 {
            (
                "INITIALIZING".to_string(),
                "DEXプール検出・初回スキャン待機中".to_string(),
            )
        } else if last_block_age_secs > config.stale_block_timeout_secs {
            (
                "STALE".to_string(),
                format!(
                    "新規ブロックが {}秒間未受信 (閾値: {}秒)",
                    last_block_age_secs, config.stale_block_timeout_secs
                ),
            )
        } else {
            (
                "HEALTHY".to_string(),
                "複数DEXプール価格をリアルタイム監視中（ドライラン専用）".to_string(),
            )
        };

        let mut active_opportunities: Vec<ArbOpportunityRecord> = self
            .active_opps
            .values()
            .map(|a| {
                let mut rec = a.record.clone();
                rec.duration_ms = now.duration_since(a.started_at).as_millis() as u64;
                rec
            })
            .collect();
        active_opportunities.sort_by(|a, b| b.peak_net_profit_usd.total_cmp(&a.peak_net_profit_usd));

        let unique_pairs: HashSet<usize> = self.pools.iter().map(|p| p.pair_idx).collect();

        ArbDashboardSnapshot {
            chain: config.chain.name().to_string(),
            chain_id: config.chain.chain_id(),
            explorer_url: config.chain.explorer_url().to_string(),
            status,
            status_detail,
            uptime_secs: started_at.elapsed().as_secs(),
            server_time_unix: unix_now_secs(),
            latest_block_number: self.latest_block_number,
            last_block_age_secs,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: self.latest_base_fee_wei as f64 / 1e9,
            eth_price_usd: self.eth_price_usd,
            monitored_pairs: unique_pairs.len(),
            monitored_pools: self.pools.len(),
            min_net_spread_bps: config.min_net_spread_bps,
            min_profit_usd: config.min_profit_usd,
            stats: self.stats.clone(),
            pair_spreads: self.pair_spreads.clone(),
            active_opportunities,
            recent_history: self.recent_history.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SimulatedOpportunity {
    pub pair_symbol: String,
    pub buy_dex: String,
    pub buy_pool: Address,
    pub sell_dex: String,
    pub sell_pool: Address,
    pub gross_spread_bps: f64,
    pub net_spread_bps: f64,
    pub trade_size_usd: f64,
    pub gross_profit_usd: f64,
    pub flashloan_fee_usd: f64,
    pub gas_cost_usd: f64,
    pub net_profit_usd: f64,
    pub quote_method: String,
}

/// Executes 1 Multicall3 batch to fetch live prices & liquidity across all pools,
/// computes cross-DEX spreads, and runs deep on-chain quote simulation for candidates.
pub async fn scan_and_simulate_cycle(
    provider: &DynProvider,
    config: &ArbBotConfig,
    pools: &[DiscoveredPool],
    base_fee_wei: u128,
    prev_eth_price_usd: f64,
) -> Result<(f64, Vec<PairSpreadView>, Vec<SimulatedOpportunity>)> {
    let live_pools = fetch_all_pool_states(provider, config.dex.multicall3, pools).await?;

    // Derive live ETH/USD price from highest-liquidity WETH/USDC pool
    let eth_price_usd = derive_eth_price_usd(&live_pools, config.dex.weth, config.dex.usdc)
        .unwrap_or(prev_eth_price_usd);

    // Annotate USD quote depth for every pool
    let mut enriched_pools = live_pools;
    for lp in &mut enriched_pools {
        let quote_usd_price = if lp.pool.quote_address == config.dex.usdc {
            1.0
        } else if lp.pool.quote_address == config.dex.weth {
            eth_price_usd
        } else {
            0.0
        };
        lp.depth_quote_usd = compute_pool_quote_depth_usd(lp, quote_usd_price);
    }

    // Group by pair_idx
    let mut by_pair: HashMap<usize, Vec<&PoolLiveState>> = HashMap::new();
    for lp in &enriched_pools {
        if lp.price_quote_per_base > 0.0
            && lp.price_quote_per_base.is_finite()
            && lp.depth_quote_usd >= config.min_pool_depth_usd
        {
            by_pair.entry(lp.pool.pair_idx).or_default().push(lp);
        }
    }

    let gas_cost_usd = estimate_gas_cost_usd(
        base_fee_wei,
        config.priority_fee_gwei,
        config.estimated_gas,
        eth_price_usd,
        config.gas_buffer_bps,
    );

    let mut pair_spreads = Vec::new();
    let mut profitable_opps = Vec::new();

    for (pair_idx, pair_spec) in config.pairs.iter().enumerate() {
        let Some(group) = by_pair.get(&pair_idx) else {
            continue;
        };
        if group.len() < 2 {
            continue;
        }

        // Find best (buy_pool, sell_pool) maximizing net_spread_bps
        let mut best_pair: Option<(&PoolLiveState, &PoolLiveState, f64, f64)> = None;
        for buy in group {
            for sell in group {
                if buy.pool.address == sell.pool.address {
                    continue;
                }
                let gross_bps = ((sell.price_quote_per_base - buy.price_quote_per_base)
                    / buy.price_quote_per_base)
                    * 10_000.0;
                let net_bps = gross_bps - (buy.pool.dex.fee_bps() + sell.pool.dex.fee_bps());
                let replace = match best_pair {
                    None => true,
                    Some((_, _, _, prev_net)) => net_bps > prev_net,
                };
                if replace {
                    best_pair = Some((buy, sell, gross_bps, net_bps));
                }
            }
        }

        let Some((buy, sell, gross_bps, net_bps)) = best_pair else {
            continue;
        };

        let mut live_profit = None;

        // Trigger on-chain quote verification when spot net spread exceeds threshold
        if net_bps >= config.min_net_spread_bps && gross_bps < 5_000.0 && eth_price_usd > 0.0 {
            let quote_usd_price = if pair_spec.quote.address == config.dex.usdc {
                1.0
            } else if pair_spec.quote.address == config.dex.weth {
                eth_price_usd
            } else {
                0.0
            };

            if quote_usd_price > 0.0 {
                if let Some(sim) = simulate_two_leg_arb(
                    provider,
                    config,
                    buy,
                    sell,
                    gross_bps,
                    net_bps,
                    quote_usd_price,
                    gas_cost_usd,
                )
                .await
                {
                    if sim.net_profit_usd >= config.min_profit_usd {
                        live_profit = Some(sim.net_profit_usd);
                        profitable_opps.push(sim);
                    } else {
                        debug!(
                            pair = %pair_spec.symbol(),
                            buy = %buy.pool.dex.label(),
                            sell = %sell.pool.dex.label(),
                            net_spread_bps = format!("{net_bps:.2}"),
                            net_profit_usd = format!("{:.4}", sim.net_profit_usd),
                            "Quote simulation below MIN_PROFIT_USD"
                        );
                    }
                }
            }
        }

        pair_spreads.push(PairSpreadView {
            pair_symbol: pair_spec.symbol(),
            active_pools: group.len(),
            best_buy_dex: buy.pool.dex.label(),
            best_buy_pool: buy.pool.address,
            best_buy_price: buy.price_quote_per_base,
            best_buy_fee_bps: buy.pool.dex.fee_bps(),
            best_sell_dex: sell.pool.dex.label(),
            best_sell_pool: sell.pool.address,
            best_sell_price: sell.price_quote_per_base,
            best_sell_fee_bps: sell.pool.dex.fee_bps(),
            gross_spread_bps: gross_bps,
            net_spread_bps: net_bps,
            min_depth_usd: buy.depth_quote_usd.min(sell.depth_quote_usd),
            is_live_opportunity: live_profit.is_some(),
            live_net_profit_usd: live_profit,
        });
    }

    pair_spreads.sort_by(|a, b| b.net_spread_bps.total_cmp(&a.net_spread_bps));

    Ok((eth_price_usd, pair_spreads, profitable_opps))
}

async fn fetch_all_pool_states(
    provider: &DynProvider,
    multicall3: Address,
    pools: &[DiscoveredPool],
) -> Result<Vec<PoolLiveState>> {
    let mut calls = Vec::with_capacity(pools.len() * 2);
    let mut offsets = Vec::with_capacity(pools.len());

    for p in pools {
        let start = calls.len();
        if p.dex.is_v3_like() {
            calls.push(IMulticall3::Call3 {
                target: p.address,
                allowFailure: true,
                callData: Bytes::from(IUniswapV3Pool::slot0Call {}.abi_encode()),
            });
            calls.push(IMulticall3::Call3 {
                target: p.address,
                allowFailure: true,
                callData: Bytes::from(IUniswapV3Pool::liquidityCall {}.abi_encode()),
            });
        } else {
            calls.push(IMulticall3::Call3 {
                target: p.address,
                allowFailure: true,
                callData: Bytes::from(IAeroV2Pool::getReservesCall {}.abi_encode()),
            });
        }
        offsets.push(start);
    }

    let multicall = IMulticall3::new(multicall3, provider);
    let mut all_results = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(180) {
        let res = multicall
            .aggregate3(chunk.to_vec())
            .call()
            .await
            .context("Multicall3 failed while fetching live pool states")?;
        all_results.extend(res);
    }

    let mut out = Vec::with_capacity(pools.len());
    for (p, &offset) in pools.iter().zip(offsets.iter()) {
        if p.dex.is_v3_like() {
            let r_slot0 = &all_results[offset];
            let r_liq = &all_results[offset + 1];
            if !r_slot0.success || !r_liq.success {
                continue;
            }
            let Some((sqrt_price_x96, _tick)) = decode_slot0_raw(&r_slot0.returnData) else {
                continue;
            };
            let Ok(liquidity) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData)
            else {
                continue;
            };
            if sqrt_price_x96.is_zero() || liquidity == 0 {
                continue;
            }
            let price = sqrt_price_x96_to_quote_per_base(
                sqrt_price_x96,
                p.token0_decimals,
                p.token1_decimals,
                p.base_is_token0,
            );
            out.push(PoolLiveState {
                pool: p.clone(),
                price_quote_per_base: price,
                sqrt_price_x96,
                liquidity,
                reserve0: U256::ZERO,
                reserve1: U256::ZERO,
                depth_quote_usd: 0.0,
            });
        } else {
            let r_res = &all_results[offset];
            if !r_res.success {
                continue;
            }
            let Ok(reserves) = IAeroV2Pool::getReservesCall::abi_decode_returns(&r_res.returnData)
            else {
                continue;
            };
            if reserves._reserve0.is_zero() || reserves._reserve1.is_zero() {
                continue;
            }
            let price = v2_reserves_to_quote_per_base(
                reserves._reserve0,
                reserves._reserve1,
                p.token0_decimals,
                p.token1_decimals,
                p.base_is_token0,
            );
            out.push(PoolLiveState {
                pool: p.clone(),
                price_quote_per_base: price,
                sqrt_price_x96: U256::ZERO,
                liquidity: 0,
                reserve0: reserves._reserve0,
                reserve1: reserves._reserve1,
                depth_quote_usd: 0.0,
            });
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn simulate_two_leg_arb(
    provider: &DynProvider,
    config: &ArbBotConfig,
    buy: &PoolLiveState,
    sell: &PoolLiveState,
    gross_spread_bps: f64,
    net_spread_bps: f64,
    quote_usd_price: f64,
    gas_cost_usd: f64,
) -> Option<SimulatedOpportunity> {
    let mut best: Option<SimulatedOpportunity> = None;

    for &trade_size_usd in &config.trade_sizes_usd {
        // Skip sizes exceeding 20% of the thinner pool's depth
        if trade_size_usd > buy.depth_quote_usd.min(sell.depth_quote_usd) * 0.20 {
            continue;
        }
        let quote_in_raw = usd_to_raw_units(
            trade_size_usd,
            quote_usd_price,
            buy.pool.quote_decimals,
        );
        if quote_in_raw.is_zero() {
            continue;
        }

        // Leg 1: spend quote -> receive base on buy pool
        let (base_out_raw, buy_method) = quote_single_leg(
            provider,
            config,
            buy,
            buy.pool.quote_address,
            buy.pool.base_address,
            quote_in_raw,
        )
        .await?;
        if base_out_raw.is_zero() {
            continue;
        }

        // Leg 2: sell base -> receive quote on sell pool
        let (quote_out_raw, sell_method) = quote_single_leg(
            provider,
            config,
            sell,
            sell.pool.base_address,
            sell.pool.quote_address,
            base_out_raw,
        )
        .await?;

        let quote_in_f64 = raw_units_to_f64(quote_in_raw, buy.pool.quote_decimals);
        let quote_out_f64 = raw_units_to_f64(quote_out_raw, sell.pool.quote_decimals);
        let gross_profit_usd = (quote_out_f64 - quote_in_f64) * quote_usd_price;
        let flashloan_fee_usd = trade_size_usd * (config.flashloan_fee_bps as f64 / 10_000.0);
        let net_profit_usd = gross_profit_usd - flashloan_fee_usd - gas_cost_usd;

        let candidate = SimulatedOpportunity {
            pair_symbol: buy.pool.pair_symbol.clone(),
            buy_dex: buy.pool.dex.label(),
            buy_pool: buy.pool.address,
            sell_dex: sell.pool.dex.label(),
            sell_pool: sell.pool.address,
            gross_spread_bps,
            net_spread_bps,
            trade_size_usd,
            gross_profit_usd,
            flashloan_fee_usd,
            gas_cost_usd,
            net_profit_usd,
            quote_method: format!("{buy_method} -> {sell_method}"),
        };

        if best
            .as_ref()
            .map(|prev| candidate.net_profit_usd > prev.net_profit_usd)
            .unwrap_or(true)
        {
            best = Some(candidate);
        }
    }

    best
}

async fn quote_single_leg(
    provider: &DynProvider,
    config: &ArbBotConfig,
    pool_state: &PoolLiveState,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Option<(U256, &'static str)> {
    match pool_state.pool.dex {
        DexKind::UniswapV3 { fee_pips } => {
            if let Some(quoter_addr) = config.dex.uniswap_v3_quoter {
                let quoter = IUniswapV3QuoterV2::new(quoter_addr, provider);
                let params = IUniswapV3QuoterV2::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amount_in,
                    fee: U24::from(fee_pips),
                    sqrtPriceLimitX96: U160::ZERO,
                };
                if let Ok(res) = quoter.quoteExactInputSingle(params).call().await {
                    return Some((res.amountOut, "UniV3Quoter"));
                }
            }
            estimate_v3_single_tick_out(pool_state, token_in, amount_in)
                .map(|v| (v, "V3Math"))
        }
        DexKind::AerodromeCL { tick_spacing, .. } => {
            if let Some(quoter_addr) = config.dex.aero_cl_quoter {
                let quoter = IAeroCLQuoterV2::new(quoter_addr, provider);
                let params = IAeroCLQuoterV2::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amount_in,
                    tickSpacing: I24::try_from(tick_spacing).unwrap_or(I24::ZERO),
                    sqrtPriceLimitX96: U160::ZERO,
                };
                if let Ok(res) = quoter.quoteExactInputSingle(params).call().await {
                    return Some((res.amountOut, "AeroCLQuoter"));
                }
            }
            estimate_v3_single_tick_out(pool_state, token_in, amount_in)
                .map(|v| (v, "CLMath"))
        }
        DexKind::AerodromeV2 { .. } => {
            let pool = IAeroV2Pool::new(pool_state.pool.address, provider);
            let amount_out = pool.getAmountOut(amount_in, token_in).call().await.ok()?;
            Some((amount_out, "AeroV2OnChain"))
        }
        DexKind::PancakeV3 { .. } | DexKind::SushiV3 { .. } => {
            estimate_v3_single_tick_out(pool_state, token_in, amount_in).map(|v| (v, "V3Math"))
        }
    }
}

/// Conservative active-tick V3 swap output estimator (used for pools without a standalone QuoterV2).
/// Returns `None` if swap input exceeds 5% of virtual active-tick reserve to avoid cross-tick overestimation.
fn estimate_v3_single_tick_out(
    pool_state: &PoolLiveState,
    token_in: Address,
    amount_in: U256,
) -> Option<U256> {
    if pool_state.liquidity == 0 || pool_state.sqrt_price_x96.is_zero() {
        return None;
    }
    let sqrt_p = u256_to_f64(pool_state.sqrt_price_x96) / 2.0f64.powi(96);
    if sqrt_p <= 0.0 || !sqrt_p.is_finite() {
        return None;
    }
    let l = pool_state.liquidity as f64;
    let fee_rate = pool_state.pool.dex.fee_bps() / 10_000.0;
    let dx_eff = u256_to_f64(amount_in) * (1.0 - fee_rate);
    if dx_eff <= 0.0 {
        return None;
    }

    let token0_addr = if pool_state.pool.base_is_token0 {
        pool_state.pool.base_address
    } else {
        pool_state.pool.quote_address
    };

    let (virtual_in, dy) = if token_in == token0_addr {
        // token0 -> token1: delta_y = (L * dx * sqrt_p^2) / (L + dx * sqrt_p)
        let v0 = l / sqrt_p;
        let out = (l * dx_eff * sqrt_p * sqrt_p) / (l + dx_eff * sqrt_p);
        (v0, out)
    } else {
        // token1 -> token0: delta_x = (L * dy) / (sqrt_p * (L * sqrt_p + dy))
        let v1 = l * sqrt_p;
        let out = (l * dx_eff) / (sqrt_p * (l * sqrt_p + dx_eff));
        (v1, out)
    };

    if dx_eff > virtual_in * 0.05 || !dy.is_finite() || dy <= 0.0 {
        return None;
    }
    if dy >= u128::MAX as f64 {
        return None;
    }
    Some(U256::from(dy.floor() as u128))
}

fn derive_eth_price_usd(
    live_pools: &[PoolLiveState],
    weth: Address,
    usdc: Address,
) -> Option<f64> {
    live_pools
        .iter()
        .filter(|lp| {
            lp.pool.base_address == weth
                && lp.pool.quote_address == usdc
                && lp.price_quote_per_base > 100.0
                && lp.price_quote_per_base < 100_000.0
        })
        .max_by(|a, b| a.liquidity.cmp(&b.liquidity))
        .map(|lp| lp.price_quote_per_base)
}

fn compute_pool_quote_depth_usd(lp: &PoolLiveState, quote_usd_price: f64) -> f64 {
    if quote_usd_price <= 0.0 {
        return 0.0;
    }
    if lp.pool.dex.is_v3_like() {
        let sqrt_p = u256_to_f64(lp.sqrt_price_x96) / 2.0f64.powi(96);
        if sqrt_p <= 0.0 || !sqrt_p.is_finite() || lp.liquidity == 0 {
            return 0.0;
        }
        let l = lp.liquidity as f64;
        // If base is token0, quote is token1 -> virtual token1 = L * sqrt_p
        let virtual_quote_raw = if lp.pool.base_is_token0 {
            l * sqrt_p
        } else {
            l / sqrt_p
        };
        let quote_units = virtual_quote_raw / 10f64.powi(lp.pool.quote_decimals as i32);
        quote_units * quote_usd_price
    } else {
        let quote_raw = if lp.pool.base_is_token0 {
            lp.reserve1
        } else {
            lp.reserve0
        };
        raw_units_to_f64(quote_raw, lp.pool.quote_decimals) * quote_usd_price
    }
}

pub fn sqrt_price_x96_to_quote_per_base(
    sqrt_price_x96: U256,
    token0_decimals: u8,
    token1_decimals: u8,
    base_is_token0: bool,
) -> f64 {
    let sqrt_p = u256_to_f64(sqrt_price_x96) / 2.0f64.powi(96);
    if sqrt_p <= 0.0 || !sqrt_p.is_finite() {
        return 0.0;
    }
    let price_t1_per_t0 =
        (sqrt_p * sqrt_p) * 10f64.powi(token0_decimals as i32 - token1_decimals as i32);
    if price_t1_per_t0 <= 0.0 || !price_t1_per_t0.is_finite() {
        return 0.0;
    }
    if base_is_token0 {
        price_t1_per_t0
    } else {
        1.0 / price_t1_per_t0
    }
}

pub fn v2_reserves_to_quote_per_base(
    reserve0: U256,
    reserve1: U256,
    token0_decimals: u8,
    token1_decimals: u8,
    base_is_token0: bool,
) -> f64 {
    let r0 = raw_units_to_f64(reserve0, token0_decimals);
    let r1 = raw_units_to_f64(reserve1, token1_decimals);
    if r0 <= 0.0 || r1 <= 0.0 {
        return 0.0;
    }
    if base_is_token0 {
        r1 / r0
    } else {
        r0 / r1
    }
}

pub fn estimate_gas_cost_usd(
    base_fee_wei: u128,
    priority_fee_gwei: f64,
    estimated_gas: u64,
    eth_price_usd: f64,
    gas_buffer_bps: u64,
) -> f64 {
    if eth_price_usd <= 0.0 || estimated_gas == 0 {
        return 0.0;
    }
    let total_wei = base_fee_wei as f64 + (priority_fee_gwei.max(0.0) * 1e9);
    let eth_cost = (total_wei * estimated_gas as f64) / 1e18;
    eth_cost * eth_price_usd * (1.0 + gas_buffer_bps as f64 / 10_000.0)
}

fn raw_units_to_f64(raw: U256, decimals: u8) -> f64 {
    u256_to_f64(raw) / 10f64.powi(decimals as i32)
}

fn usd_to_raw_units(usd: f64, token_usd_price: f64, decimals: u8) -> U256 {
    if usd <= 0.0 || token_usd_price <= 0.0 {
        return U256::ZERO;
    }
    let tokens = usd / token_usd_price;
    let raw = (tokens * 10f64.powi(decimals as i32)).floor();
    if !raw.is_finite() || raw <= 0.0 || raw >= u128::MAX as f64 {
        return U256::ZERO;
    }
    U256::from(raw as u128)
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn converts_sqrt_price_x96_for_both_token_orientations() {
        // WETH (18 dec) / USDC (6 dec) at $2,000.00
        // Case 1: token0 = WETH, token1 = USDC -> raw ratio = 2000 * 1e6 / 1e18 = 2e-9
        let sqrt_p1 = (2e-9_f64).sqrt() * 2.0f64.powi(96);
        let p1 = sqrt_price_x96_to_quote_per_base(U256::from(sqrt_p1 as u128), 18, 6, true);
        assert!((p1 - 2000.0).abs() < 0.01);

        // Case 2: token0 = USDC, token1 = WETH -> raw ratio = 1e18 / (2000 * 1e6) = 5e8
        let sqrt_p2 = (5e8_f64).sqrt() * 2.0f64.powi(96);
        let p2 = sqrt_price_x96_to_quote_per_base(U256::from(sqrt_p2 as u128), 6, 18, false);
        assert!((p2 - 2000.0).abs() < 0.01);
    }

    #[test]
    fn tracks_multi_block_opportunity_persistence_and_stats() {
        let mut state = ArbState::new(Vec::new());
        let buy_pool = address!("1111111111111111111111111111111111111111");
        let sell_pool = address!("2222222222222222222222222222222222222222");

        let opp_block1 = SimulatedOpportunity {
            pair_symbol: "AERO/WETH".to_string(),
            buy_dex: "UniswapV3 (0.30%)".to_string(),
            buy_pool,
            sell_dex: "AeroCL ts=100 (0.05%)".to_string(),
            sell_pool,
            gross_spread_bps: 65.0,
            net_spread_bps: 30.0,
            trade_size_usd: 1000.0,
            gross_profit_usd: 3.0,
            flashloan_fee_usd: 0.5,
            gas_cost_usd: 0.05,
            net_profit_usd: 2.45,
            quote_method: "UniV3Quoter -> AeroCLQuoter".to_string(),
        };
        let mut opp_block2 = opp_block1.clone();
        opp_block2.net_profit_usd = 3.10;

        // Block 100: opens
        assert!(!state.reconcile_opportunities(100, vec![opp_block1]));
        assert_eq!(state.stats.total_opportunities, 0);

        // Block 102: still open, higher peak profit
        assert!(!state.reconcile_opportunities(102, vec![opp_block2]));

        // Block 103: closed (spread gone)
        assert!(state.reconcile_opportunities(103, Vec::new()));
        assert_eq!(state.stats.total_opportunities, 1);
        assert_eq!(state.stats.multi_block_opportunities, 1);
        assert!((state.stats.cumulative_peak_profit_usd - 3.10).abs() < 1e-9);
        assert_eq!(state.recent_history.len(), 1);
        assert_eq!(state.recent_history[0].blocks_persisted, 3); // blocks 100..=102
    }
}
