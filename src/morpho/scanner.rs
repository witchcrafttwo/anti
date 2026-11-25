use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{Address, Bytes, FixedBytes, U256},
    providers::DynProvider,
    sol_types::SolCall,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    config::MorphoBotConfig,
    contracts::{IMorpho, IMulticall3, IOracle},
    executor::ExecutionTelemetry,
    graphql::{
        u256_to_f64, MorphoGraphqlRefresh, MorphoMarketMeta, MorphoSeededPosition,
        RecentChainLiquidation,
    },
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MorphoStats {
    pub total_opportunities: u64,
    pub multi_block_opportunities: u64,
    pub cumulative_peak_profit_usd: f64,
    pub total_duration_ms: u64,
    pub avg_duration_ms: u64,
    pub max_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MorphoOpportunityRecord {
    pub started_unix: u64,
    pub ended_unix: Option<u64>,
    pub first_block: u64,
    pub last_block: u64,
    pub blocks_persisted: u64,
    pub duration_ms: u64,
    pub pair_symbol: String,
    pub market_id: FixedBytes<32>,
    pub borrower: Address,
    pub health_factor: f64,
    pub lltv_pct: f64,
    pub lif_bonus_pct: f64,
    pub repaid_usd: f64,
    pub seized_spot_usd: f64,
    pub gross_profit_usd: f64,
    pub slippage_cost_usd: f64,
    pub gas_cost_usd: f64,
    pub peak_net_profit_usd: f64,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MorphoRiskyPositionView {
    pub rank: usize,
    pub market_id: FixedBytes<32>,
    pub pair_symbol: String,
    pub borrower: Address,
    pub health_factor: f64,
    pub lltv_pct: f64,
    pub lif_bonus_pct: f64,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub est_net_profit_usd: f64,
    pub dex_gap_pct: Option<f64>,
    pub dex_est_net_profit_usd: Option<f64>,
    pub oracle_status: String,
    pub is_live_opportunity: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct MorphoHistoryDiskCache {
    stats: MorphoStats,
    recent_history: Vec<MorphoOpportunityRecord>,
}

#[derive(Debug, Clone)]
struct ActiveOpportunity {
    started_at: Instant,
    record: MorphoOpportunityRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct MorphoDashboardSnapshot {
    pub chain: String,
    pub chain_id: u64,
    pub explorer_url: String,
    pub native_token_symbol: String,
    pub status: String,
    pub status_detail: String,
    pub uptime_secs: u64,
    pub server_time_unix: u64,
    pub latest_block_number: u64,
    pub last_block_age_secs: u64,
    pub stale_block_timeout_secs: u64,
    pub base_fee_gwei: f64,
    pub native_price_usd: f64,
    pub tracked_markets: usize,
    pub tracked_positions: usize,
    pub hot_count: usize,
    pub liquidatable_now: usize,
    pub lowest_hf: Option<f64>,
    pub chain_24h_liquidations: u64,
    pub min_debt_usd: f64,
    pub min_profit_usd: f64,
    pub stats: MorphoStats,
    pub execution: ExecutionTelemetry,
    pub top_risky_positions: Vec<MorphoRiskyPositionView>,
    pub active_opportunities: Vec<MorphoOpportunityRecord>,
    pub recent_history: Vec<MorphoOpportunityRecord>,
    pub recent_chain_liquidations: Vec<RecentChainLiquidation>,
}

impl MorphoDashboardSnapshot {
    pub fn initializing(config: &MorphoBotConfig, detail: impl Into<String>) -> Self {
        Self {
            chain: config.chain.name().to_string(),
            chain_id: config.chain.chain_id(),
            explorer_url: config.chain.explorer_url().to_string(),
            native_token_symbol: config.chain.native_token_symbol().to_string(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.into(),
            uptime_secs: 0,
            server_time_unix: unix_now_secs(),
            latest_block_number: 0,
            last_block_age_secs: 0,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: 0.0,
            native_price_usd: config.chain.fallback_native_usd(),
            tracked_markets: 0,
            tracked_positions: 0,
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            chain_24h_liquidations: 0,
            min_debt_usd: config.min_debt_usd,
            min_profit_usd: config.min_profit_usd,
            stats: MorphoStats::default(),
            execution: ExecutionTelemetry::from_config(config, config.executor_address_override),
            top_risky_positions: Vec::new(),
            active_opportunities: Vec::new(),
            recent_history: Vec::new(),
            recent_chain_liquidations: Vec::new(),
        }
    }
}

pub struct MorphoState {
    pub markets: HashMap<FixedBytes<32>, MorphoMarketMeta>,
    pub positions: Vec<MorphoSeededPosition>,
    pub latest_block_number: u64,
    pub latest_base_fee_wei: u128,
    pub native_price_usd: f64,
    pub last_block_received_at: Instant,
    pub hot_count: usize,
    pub liquidatable_now: usize,
    pub lowest_hf: Option<f64>,
    pub chain_24h_liquidations: u64,
    pub recent_chain_liquidations: Vec<RecentChainLiquidation>,
    pub top_risky_positions: Vec<MorphoRiskyPositionView>,
    active_opps: HashMap<String, ActiveOpportunity>,
    ignored_zombies: HashSet<String>,
    pub stats: MorphoStats,
    pub recent_history: Vec<MorphoOpportunityRecord>,
}

impl MorphoState {
    pub fn new(config: &MorphoBotConfig) -> Self {
        Self {
            markets: HashMap::new(),
            positions: Vec::new(),
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000, // 0.01 gwei safe default
            native_price_usd: config.chain.fallback_native_usd(),
            last_block_received_at: Instant::now(),
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            chain_24h_liquidations: 0,
            recent_chain_liquidations: Vec::new(),
            top_risky_positions: Vec::new(),
            active_opps: HashMap::new(),
            ignored_zombies: HashSet::new(),
            stats: MorphoStats::default(),
            recent_history: Vec::new(),
        }
    }

    pub fn apply_graphql_refresh(&mut self, mut refresh: MorphoGraphqlRefresh) {
        for (mkt_id, new_meta) in &mut refresh.markets {
            if let Some(old_meta) = self.markets.get(mkt_id) {
                if old_meta.dex_loan_per_coll.is_some() || old_meta.dex_route_missing {
                    new_meta.dex_loan_per_coll = old_meta.dex_loan_per_coll;
                    new_meta.dex_route_missing = old_meta.dex_route_missing;
                }
            }
        }
        self.markets = refresh.markets;
        self.positions = refresh.positions;
        if let Some(px) = refresh.native_price_usd {
            if px > 0.0 && px.is_finite() {
                self.native_price_usd = px;
            }
        }
        if let Some(cnt) = refresh.chain_24h_liquidations {
            self.chain_24h_liquidations = cnt;
        }
        if let Some(list) = refresh.recent_chain_liquidations {
            self.recent_chain_liquidations = list;
        }
    }

    pub fn load_history(&mut self, path: &Path) -> Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read Morpho history {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(0);
        }
        let disk: MorphoHistoryDiskCache = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse Morpho history {}", path.display()))?;
        self.stats = disk.stats;
        self.recent_history = disk.recent_history;
        self.recent_history.truncate(100);
        info!(
            path = %path.display(),
            entries = self.recent_history.len(),
            total_opportunities = self.stats.total_opportunities,
            "Loaded Morpho dry-run history from disk"
        );
        Ok(self.recent_history.len())
    }

    pub fn save_history(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = MorphoHistoryDiskCache {
            stats: self.stats.clone(),
            recent_history: self.recent_history.clone(),
        };
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&payload)?;
        if fs::write(&tmp_path, &serialized).is_err() || fs::rename(&tmp_path, path).is_err() {
            fs::write(path, &serialized)
                .with_context(|| format!("Failed to write Morpho history {}", path.display()))?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }

    pub fn reset_stats(&mut self) {
        self.stats = MorphoStats::default();
        self.recent_history.clear();
    }

    pub fn is_active_opportunity(&self, market_id: FixedBytes<32>, borrower: Address) -> bool {
        let key = format!("{market_id}|{borrower}");
        self.active_opps.contains_key(&key)
    }

    pub fn is_ignored_zombie(&self, market_id: FixedBytes<32>, borrower: Address) -> bool {
        let key = format!("{market_id}|{borrower}");
        self.ignored_zombies.contains(&key)
    }

    /// Updates active opportunity tracking, evicts stuck unliquidatable zombies, and
    /// finalizes any opportunities that closed on this block.
    /// Returns `true` if any opportunity closed (so caller can persist history).
    pub fn reconcile_opportunities(
        &mut self,
        block_number: u64,
        max_zombie_blocks: u64,
        detected: Vec<SimulatedMorphoLiquidation>,
        underwater_keys: &HashSet<String>,
    ) -> bool {
        let now = Instant::now();
        let raw_detected_keys: HashSet<String> = detected
            .iter()
            .map(|opp| format!("{}|{}", opp.market_id, opp.borrower))
            .collect();
        self.ignored_zombies
            .retain(|k| raw_detected_keys.contains(k) || underwater_keys.contains(k));

        let mut seen_keys = HashSet::new();
        let mut zombie_keys = Vec::new();

        for opp in detected {
            let key = format!("{}|{}", opp.market_id, opp.borrower);
            if self.ignored_zombies.contains(&key) {
                continue;
            }
            seen_keys.insert(key.clone());

            if let Some(active) = self.active_opps.get_mut(&key) {
                active.record.last_block = block_number.max(active.record.last_block);
                active.record.blocks_persisted = active
                    .record
                    .last_block
                    .saturating_sub(active.record.first_block)
                    + 1;
                active.record.duration_ms =
                    now.duration_since(active.started_at).as_millis() as u64;
                if opp.net_profit_usd > active.record.peak_net_profit_usd {
                    active.record.peak_net_profit_usd = opp.net_profit_usd;
                    active.record.health_factor = opp.health_factor;
                    active.record.repaid_usd = opp.repaid_usd;
                    active.record.seized_spot_usd = opp.seized_spot_usd;
                    active.record.gross_profit_usd = opp.gross_profit_usd;
                    active.record.slippage_cost_usd = opp.slippage_cost_usd;
                    active.record.gas_cost_usd = opp.gas_cost_usd;
                }
                if max_zombie_blocks > 0 && active.record.blocks_persisted > max_zombie_blocks {
                    zombie_keys.push(key);
                }
            } else {
                info!(
                    block = block_number,
                    pair = %opp.pair_symbol,
                    borrower = %opp.borrower,
                    hf = format!("{:.4}", opp.health_factor),
                    repaid_usd = format!("{:.2}", opp.repaid_usd),
                    gross_profit_usd = format!("{:.3}", opp.gross_profit_usd),
                    gas_usd = format!("{:.4}", opp.gas_cost_usd),
                    net_profit_usd = format!("{:.3}", opp.net_profit_usd),
                    "[MORPHO LIQUIDATION OPPORTUNITY - LIVE]"
                );
                let rec = MorphoOpportunityRecord {
                    started_unix: unix_now_secs(),
                    ended_unix: None,
                    first_block: block_number,
                    last_block: block_number,
                    blocks_persisted: 1,
                    duration_ms: 0,
                    pair_symbol: opp.pair_symbol,
                    market_id: opp.market_id,
                    borrower: opp.borrower,
                    health_factor: opp.health_factor,
                    lltv_pct: opp.lltv_pct,
                    lif_bonus_pct: opp.lif_bonus_pct,
                    repaid_usd: opp.repaid_usd,
                    seized_spot_usd: opp.seized_spot_usd,
                    gross_profit_usd: opp.gross_profit_usd,
                    slippage_cost_usd: opp.slippage_cost_usd,
                    gas_cost_usd: opp.gas_cost_usd,
                    peak_net_profit_usd: opp.net_profit_usd,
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

        // Hysteresis: keep an active opportunity open while the borrower remains underwater
        // (HF < 1.0 & OK oracle) so minor baseFee/threshold jitter doesn't inflate stats.
        for (key, active) in self.active_opps.iter_mut() {
            if !seen_keys.contains(key) && underwater_keys.contains(key) {
                seen_keys.insert(key.clone());
                active.record.last_block = block_number.max(active.record.last_block);
                active.record.blocks_persisted = active
                    .record
                    .last_block
                    .saturating_sub(active.record.first_block)
                    + 1;
                active.record.duration_ms = now.duration_since(active.started_at).as_millis() as u64;
                if max_zombie_blocks > 0 && active.record.blocks_persisted > max_zombie_blocks {
                    zombie_keys.push(key.clone());
                }
            }
        }

        for zkey in zombie_keys {
            seen_keys.remove(&zkey);
            if let Some(zombie) = self.active_opps.remove(&zkey) {
                warn!(
                    pair = %zombie.record.pair_symbol,
                    borrower = %zombie.record.borrower,
                    blocks = zombie.record.blocks_persisted,
                    max_zombie_blocks,
                    "Evicting stuck unliquidatable zombie position from live opportunities"
                );
                self.ignored_zombies.insert(zkey);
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
                    borrower = %finished.record.borrower,
                    blocks = finished.record.blocks_persisted,
                    duration_ms = finished.record.duration_ms,
                    peak_net_profit_usd = format!("{:.3}", finished.record.peak_net_profit_usd),
                    "[MORPHO LIQUIDATION OPPORTUNITY - CLOSED]"
                );

                self.recent_history.insert(0, finished.record);
                self.recent_history.truncate(100);
            }
        }

        any_closed
    }

    pub fn mark_ignored_zombies(&self, views: &mut [MorphoRiskyPositionView]) {
        for view in views {
            let key = format!("{}|{}", view.market_id, view.borrower);
            if self.ignored_zombies.contains(&key) {
                view.is_live_opportunity = false;
                view.oracle_status = "ZOMBIE".to_string();
            }
        }
    }

    pub fn build_dashboard_snapshot(
        &self,
        config: &MorphoBotConfig,
        execution: &ExecutionTelemetry,
        started_at: Instant,
        status_override: Option<(&str, &str)>,
    ) -> MorphoDashboardSnapshot {
        let now = Instant::now();
        let last_block_age_secs = now.duration_since(self.last_block_received_at).as_secs();
        let (status, status_detail) = if let Some((s, d)) = status_override {
            (s.to_string(), d.to_string())
        } else if self.latest_block_number == 0 {
            (
                "INITIALIZING".to_string(),
                "Morpho GraphQL取得・初回オンチェーンスキャン待機中".to_string(),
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
                "Morpho Blue 危険ポジションをリアルタイム監視中（Phase 1 ドライラン専用）".to_string(),
            )
        };

        let mut active_opportunities: Vec<MorphoOpportunityRecord> = self
            .active_opps
            .values()
            .map(|a| {
                let mut rec = a.record.clone();
                rec.duration_ms = now.duration_since(a.started_at).as_millis() as u64;
                rec
            })
            .collect();
        active_opportunities
            .sort_by(|a, b| b.peak_net_profit_usd.total_cmp(&a.peak_net_profit_usd));

        MorphoDashboardSnapshot {
            chain: config.chain.name().to_string(),
            chain_id: config.chain.chain_id(),
            explorer_url: config.chain.explorer_url().to_string(),
            native_token_symbol: config.chain.native_token_symbol().to_string(),
            status,
            status_detail,
            uptime_secs: started_at.elapsed().as_secs(),
            server_time_unix: unix_now_secs(),
            latest_block_number: self.latest_block_number,
            last_block_age_secs,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: self.latest_base_fee_wei as f64 / 1e9,
            native_price_usd: self.native_price_usd,
            tracked_markets: self.markets.len(),
            tracked_positions: self.positions.len(),
            hot_count: self.hot_count,
            liquidatable_now: self.liquidatable_now,
            lowest_hf: self.lowest_hf,
            chain_24h_liquidations: self.chain_24h_liquidations,
            min_debt_usd: config.min_debt_usd,
            min_profit_usd: config.min_profit_usd,
            stats: self.stats.clone(),
            execution: execution.clone(),
            top_risky_positions: self.top_risky_positions.clone(),
            active_opportunities,
            recent_history: self.recent_history.clone(),
            recent_chain_liquidations: self.recent_chain_liquidations.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SimulatedMorphoLiquidation {
    pub market_id: FixedBytes<32>,
    pub morpho_address: Address,
    pub pair_symbol: String,
    pub borrower: Address,
    pub health_factor: f64,
    pub lltv_pct: f64,
    pub lif_bonus_pct: f64,
    pub seized_coll_raw: U256,
    pub loan_decimals: u8,
    pub loan_price_usd: f64,
    pub repaid_usd: f64,
    pub seized_spot_usd: f64,
    pub gross_profit_usd: f64,
    pub slippage_cost_usd: f64,
    pub gas_cost_usd: f64,
    pub net_profit_usd: f64,
}

#[derive(Debug, Clone)]
pub struct NearLiquidationCandidate {
    pub market_id: FixedBytes<32>,
    pub seized_coll_raw: U256,
    pub est_net_profit_usd: f64,
}

#[derive(Debug, Clone)]
pub struct EvaluatedMorphoPosition {
    pub view: MorphoRiskyPositionView,
    pub seized_coll_raw: U256,
    pub live_opportunity: Option<SimulatedMorphoLiquidation>,
}

pub struct OnchainScanSummary {
    pub hot_count: usize,
    pub liquidatable_now: usize,
    pub lowest_hf: Option<f64>,
    pub top_risky_positions: Vec<MorphoRiskyPositionView>,
    pub live_opportunities: Vec<SimulatedMorphoLiquidation>,
    pub near_candidates: Vec<NearLiquidationCandidate>,
    pub underwater_keys: HashSet<String>,
}

/// Executes batched Multicall3 queries (`IMorpho.market`, `IOracle.price`, `IMorpho.position`)
/// and evaluates exact on-chain Health Factors and flash-callback liquidation net profitability.
pub async fn scan_morpho_positions_onchain(
    provider: &DynProvider,
    config: &MorphoBotConfig,
    markets: &HashMap<FixedBytes<32>, MorphoMarketMeta>,
    positions: &[MorphoSeededPosition],
    base_fee_wei: u128,
    native_price_usd: f64,
) -> Result<OnchainScanSummary> {
    if positions.is_empty() {
        return Ok(OnchainScanSummary {
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            top_risky_positions: Vec::new(),
            live_opportunities: Vec::new(),
            near_candidates: Vec::new(),
            underwater_keys: HashSet::new(),
        });
    }

    let mut unique_market_ids = Vec::new();
    let mut seen_markets = HashSet::new();
    for pos in positions {
        if markets.contains_key(&pos.market_id) && seen_markets.insert(pos.market_id) {
            unique_market_ids.push(pos.market_id);
        }
    }

    let mut calls = Vec::with_capacity(unique_market_ids.len() * 2 + positions.len());
    for mkt_id in &unique_market_ids {
        let meta = &markets[mkt_id];
        calls.push(IMulticall3::Call3 {
            target: meta.morpho_address,
            allowFailure: true,
            callData: Bytes::from(IMorpho::marketCall { id: meta.market_id }.abi_encode()),
        });
        calls.push(IMulticall3::Call3 {
            target: meta.oracle_address,
            allowFailure: true,
            callData: Bytes::from(IOracle::priceCall {}.abi_encode()),
        });
    }

    let pos_start_idx = calls.len();
    let mut valid_positions = Vec::with_capacity(positions.len());
    for pos in positions {
        if let Some(meta) = markets.get(&pos.market_id) {
            calls.push(IMulticall3::Call3 {
                target: meta.morpho_address,
                allowFailure: true,
                callData: Bytes::from(
                    IMorpho::positionCall {
                        id: meta.market_id,
                        user: pos.user,
                    }
                    .abi_encode(),
                ),
            });
            valid_positions.push(pos);
        }
    }

    let chunk_futs = calls.chunks(180).map(|chunk| {
        let multicall = IMulticall3::new(config.chain.multicall3_address(), provider);
        let batch = chunk.to_vec();
        async move {
            multicall
                .aggregate3(batch)
                .call()
                .await
                .context("Multicall3 failed while scanning Morpho positions")
        }
    });
    let chunk_results = futures_util::future::try_join_all(chunk_futs).await?;
    let mut all_results = Vec::with_capacity(calls.len());
    for res in chunk_results {
        all_results.extend(res);
    }

    // Decode live market totals and oracle prices
    let mut live_markets: HashMap<FixedBytes<32>, (u128, u128, U256)> = HashMap::new();
    for (idx, mkt_id) in unique_market_ids.iter().enumerate() {
        let r_mkt = &all_results[idx * 2];
        let r_px = &all_results[idx * 2 + 1];
        if !r_mkt.success || !r_px.success {
            continue;
        }
        let Ok(mkt_ret) = IMorpho::marketCall::abi_decode_returns(&r_mkt.returnData) else {
            continue;
        };
        let Ok(oracle_px) = IOracle::priceCall::abi_decode_returns(&r_px.returnData) else {
            continue;
        };
        if oracle_px.is_zero() {
            continue;
        }
        live_markets.insert(
            *mkt_id,
            (
                mkt_ret.totalBorrowAssets,
                mkt_ret.totalBorrowShares,
                oracle_px,
            ),
        );
    }

    let gas_cost_usd = estimate_gas_cost_usd(
        base_fee_wei,
        config.priority_fee_gwei,
        config.estimated_gas,
        native_price_usd,
        config.gas_buffer_bps,
    );

    let mut evaluated = Vec::with_capacity(valid_positions.len());
    let mut hot_count = 0usize;
    let mut liquidatable_now = 0usize;
    let mut lowest_hf: Option<f64> = None;
    let mut live_opportunities = Vec::new();
    let mut near_candidates = Vec::new();
    let mut underwater_keys = HashSet::new();

    for (idx, pos) in valid_positions.iter().enumerate() {
        let r_pos = &all_results[pos_start_idx + idx];
        if !r_pos.success {
            continue;
        }
        let Ok(pos_ret) = IMorpho::positionCall::abi_decode_returns(&r_pos.returnData) else {
            continue;
        };
        let Some(&(total_borrow_assets, total_borrow_shares, oracle_px)) =
            live_markets.get(&pos.market_id)
        else {
            continue;
        };
        let meta = &markets[&pos.market_id];

        let Some(eval) = evaluate_morpho_position(
            meta,
            pos.user,
            pos_ret.borrowShares,
            pos_ret.collateral,
            total_borrow_assets,
            total_borrow_shares,
            oracle_px,
            gas_cost_usd,
            config.min_debt_usd,
            config.min_profit_usd,
            config.slippage_bps,
        ) else {
            continue;
        };

        let hf = eval.view.health_factor;
        if eval.view.oracle_status == "OK" {
            lowest_hf = Some(match lowest_hf {
                Some(prev) => prev.min(hf),
                None => hf,
            });
            if hf < 1.05 {
                hot_count += 1;
            }
            if hf < 1.00 {
                liquidatable_now += 1;
                underwater_keys.insert(format!("{}|{}", eval.view.market_id, eval.view.borrower));
            } else if hf <= 1.02
                && eval.view.est_net_profit_usd >= config.min_live_profit_usd * 0.5
                && !eval.seized_coll_raw.is_zero()
            {
                near_candidates.push(NearLiquidationCandidate {
                    market_id: eval.view.market_id,
                    seized_coll_raw: eval.seized_coll_raw,
                    est_net_profit_usd: eval.view.est_net_profit_usd,
                });
            }
        }
        if let Some(opp) = eval.live_opportunity {
            live_opportunities.push(opp);
        }
        evaluated.push(eval.view);
    }

    near_candidates.sort_by(|a, b| b.est_net_profit_usd.total_cmp(&a.est_net_profit_usd));
    near_candidates.truncate(4);

    let status_tier = |s: &str| match s {
        "OK" => 0u8,
        "DEX_DISCOUNT" | "DEX_NO_ROUTE" => 1u8,
        _ => 2u8,
    };
    evaluated.sort_by(|a, b| {
        status_tier(&a.oracle_status)
            .cmp(&status_tier(&b.oracle_status))
            .then_with(|| a.health_factor.total_cmp(&b.health_factor))
            .then_with(|| b.debt_usd.total_cmp(&a.debt_usd))
    });
    let mut ok_kept = 0usize;
    let mut non_ok_kept = 0usize;
    evaluated.retain(|v| {
        if v.oracle_status == "OK" {
            if ok_kept < 25 {
                ok_kept += 1;
                true
            } else {
                false
            }
        } else if non_ok_kept < 20 {
            non_ok_kept += 1;
            true
        } else {
            false
        }
    });
    for (idx, view) in evaluated.iter_mut().enumerate() {
        view.rank = idx + 1;
    }

    Ok(OnchainScanSummary {
        hot_count,
        liquidatable_now,
        lowest_hf,
        top_risky_positions: evaluated,
        live_opportunities,
        near_candidates,
        underwater_keys,
    })
}

/// Morpho Blue SharesMathLib.toAssetsUp:
/// ceil(shares * (totalAssets + 1) / (totalShares + 1e6))
pub fn to_assets_up(
    borrow_shares: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
) -> U256 {
    if borrow_shares == 0 {
        return U256::ZERO;
    }
    let numerator_assets = U256::from(total_borrow_assets) + U256::from(1u64);
    let denom = U256::from(total_borrow_shares) + U256::from(1_000_000u64);
    let prod = U256::from(borrow_shares) * numerator_assets;
    (prod + denom - U256::from(1u64)) / denom
}

/// Morpho Blue Liquidation Incentive Factor:
/// min(1.15, 1 / (1 - 0.3 * (1 - lltv)))
pub fn compute_lif(lltv_f64: f64) -> f64 {
    let clamped = lltv_f64.clamp(0.0, 0.9999);
    let denom = 1.0 - 0.3 * (1.0 - clamped);
    if denom <= 0.0 {
        1.15
    } else {
        (1.0 / denom).min(1.15)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_morpho_position(
    meta: &MorphoMarketMeta,
    borrower: Address,
    borrow_shares: u128,
    collateral: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
    oracle_price: U256,
    gas_cost_usd: f64,
    min_debt_usd: f64,
    min_profit_usd: f64,
    slippage_bps: u64,
) -> Option<EvaluatedMorphoPosition> {
    if borrow_shares == 0 || collateral == 0 || oracle_price.is_zero() || meta.loan_price_usd <= 0.0
    {
        return None;
    }

    let borrow_assets_raw = to_assets_up(borrow_shares, total_borrow_assets, total_borrow_shares);
    let borrow_f64 = u256_to_f64(borrow_assets_raw);
    if borrow_f64 <= 0.0 || !borrow_f64.is_finite() {
        return None;
    }

    let oracle_price_f64 = u256_to_f64(oracle_price);
    if oracle_price_f64 <= 0.0 || !oracle_price_f64.is_finite() {
        return None;
    }

    let coll_f64 = collateral as f64;
    let coll_val_in_loan_raw = coll_f64 * oracle_price_f64 / 1e36;
    let lltv_f64 = meta.lltv_f64();
    let max_borrow_raw = coll_val_in_loan_raw * lltv_f64;
    let hf = max_borrow_raw / borrow_f64;
    if !hf.is_finite() || hf <= 0.0 {
        return None;
    }

    let loan_scale = 10f64.powi(meta.loan_decimals as i32);
    let coll_scale = 10f64.powi(meta.coll_decimals as i32);

    let debt_usd = (borrow_f64 / loan_scale) * meta.loan_price_usd;
    let coll_oracle_usd = (coll_val_in_loan_raw / loan_scale) * meta.loan_price_usd;
    let coll_spot_usd = if meta.coll_price_usd > 0.0 {
        (coll_f64 / coll_scale) * meta.coll_price_usd
    } else {
        coll_oracle_usd
    };

    let lif = compute_lif(lltv_f64);
    let repaid_loan_raw = borrow_f64.min(coll_val_in_loan_raw / lif);
    let seized_coll_raw = coll_f64.min(repaid_loan_raw * lif * 1e36 / oracle_price_f64);

    let repaid_usd = (repaid_loan_raw / loan_scale) * meta.loan_price_usd;
    let seized_spot_usd = if meta.coll_price_usd > 0.0 {
        (seized_coll_raw / coll_scale) * meta.coll_price_usd
    } else {
        repaid_usd * lif
    };

    let spot_to_oracle_mismatch = coll_oracle_usd > 0.0 && {
        let ratio = coll_spot_usd / coll_oracle_usd;
        !(0.85..=1.08).contains(&ratio)
    };
    let oracle_mismatch = meta.coll_price_usd > 0.0
        && (seized_spot_usd <= repaid_usd || spot_to_oracle_mismatch);

    let gross_profit_usd = seized_spot_usd - repaid_usd;
    let slippage_cost_usd = seized_spot_usd.max(0.0) * (slippage_bps as f64 / 10_000.0);
    let net_profit_usd = gross_profit_usd - slippage_cost_usd - gas_cost_usd;

    let oracle_loan_per_coll = (oracle_price_f64 / 1e36) * (coll_scale / loan_scale);
    let (dex_gap_pct, dex_est_net_profit_usd) = match meta.dex_loan_per_coll {
        Some(dex_rate) if dex_rate > 0.0 && oracle_loan_per_coll > 0.0 => {
            let gap = ((dex_rate / oracle_loan_per_coll) - 1.0) * 100.0;
            let dex_seized_usd = (seized_coll_raw / coll_scale) * dex_rate * meta.loan_price_usd;
            let dex_slip_usd = dex_seized_usd.max(0.0) * (slippage_bps as f64 / 10_000.0);
            let dex_net = (dex_seized_usd - repaid_usd) - dex_slip_usd - gas_cost_usd;
            (Some(gap), Some(dex_net))
        }
        _ => (None, None),
    };

    let dex_discount_trap = dex_gap_pct.is_some_and(|g| g < -1.0)
        && dex_est_net_profit_usd.is_some_and(|p| p <= 0.0);

    let oracle_status = if oracle_mismatch {
        "ORACLE_MISMATCH".to_string()
    } else if meta.dex_route_missing {
        "DEX_NO_ROUTE".to_string()
    } else if dex_discount_trap {
        "DEX_DISCOUNT".to_string()
    } else {
        "OK".to_string()
    };

    let effective_net_profit_usd = dex_est_net_profit_usd.unwrap_or(net_profit_usd);
    let is_live_opportunity = oracle_status == "OK"
        && hf < 1.0
        && repaid_usd >= min_debt_usd
        && effective_net_profit_usd >= min_profit_usd;

    let lltv_pct = lltv_f64 * 100.0;
    let lif_bonus_pct = (lif - 1.0) * 100.0;
    let pair_symbol = meta.pair_symbol();

    let view = MorphoRiskyPositionView {
        rank: 0,
        market_id: meta.market_id,
        pair_symbol: pair_symbol.clone(),
        borrower,
        health_factor: hf,
        lltv_pct,
        lif_bonus_pct,
        collateral_usd: coll_spot_usd,
        debt_usd,
        est_net_profit_usd: net_profit_usd,
        dex_gap_pct,
        dex_est_net_profit_usd,
        oracle_status,
        is_live_opportunity,
    };

    let seized_coll_raw_u256 = if seized_coll_raw >= collateral as f64 {
        U256::from(collateral)
    } else if seized_coll_raw > 0.0 && seized_coll_raw.is_finite() {
        U256::from(seized_coll_raw.floor().min(u128::MAX as f64) as u128)
    } else {
        U256::ZERO
    };

    let live_opportunity = if is_live_opportunity {
        let conservative_net_usd = dex_est_net_profit_usd
            .map(|dnp| dnp.min(net_profit_usd))
            .unwrap_or(net_profit_usd);
        Some(SimulatedMorphoLiquidation {
            market_id: meta.market_id,
            morpho_address: meta.morpho_address,
            pair_symbol,
            borrower,
            health_factor: hf,
            lltv_pct,
            lif_bonus_pct,
            seized_coll_raw: seized_coll_raw_u256,
            loan_decimals: meta.loan_decimals,
            loan_price_usd: meta.loan_price_usd,
            repaid_usd,
            seized_spot_usd,
            gross_profit_usd,
            slippage_cost_usd,
            gas_cost_usd,
            net_profit_usd: conservative_net_usd,
        })
    } else {
        None
    };

    Some(EvaluatedMorphoPosition {
        view,
        seized_coll_raw: seized_coll_raw_u256,
        live_opportunity,
    })
}

pub fn estimate_gas_cost_usd(
    base_fee_wei: u128,
    priority_fee_gwei: f64,
    estimated_gas: u64,
    native_price_usd: f64,
    gas_buffer_bps: u64,
) -> f64 {
    if native_price_usd <= 0.0 || estimated_gas == 0 {
        return 0.0;
    }
    let total_wei = base_fee_wei as f64 + (priority_fee_gwei.max(0.0) * 1e9);
    let native_cost = (total_wei * estimated_gas as f64) / 1e18;
    native_cost * native_price_usd * (1.0 + gas_buffer_bps as f64 / 10_000.0)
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

    fn sample_meta(coll_price_usd: f64) -> MorphoMarketMeta {
        MorphoMarketMeta {
            market_id: FixedBytes::from([0x11; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            oracle_address: address!("2222222222222222222222222222222222222222"),
            lltv_wad: U256::from(860_000_000_000_000_000u64), // 86%
            loan_address: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
            loan_symbol: "USDC".to_string(),
            loan_decimals: 6,
            loan_price_usd: 1.0,
            coll_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
            coll_symbol: "WETH".to_string(),
            coll_decimals: 18,
            coll_price_usd,
            dex_loan_per_coll: None,
            dex_route_missing: false,
        }
    }

    #[test]
    fn computes_exact_morpho_hf_and_lif_profit() {
        let meta = sample_meta(2_000.0);
        // Oracle price = loan_raw / coll_raw * 1e36 = (2000 * 1e6 / 1e18) * 1e36 = 2000 * 1e24
        let oracle_px = U256::from(2_000u128) * U256::from(10u128).pow(U256::from(24));

        // 1.0 WETH collateral ($2000), max borrow @ 86% = $1720. Borrow 1750 USDC -> HF = 1720/1750 = 0.9828
        let eval = evaluate_morpho_position(
            &meta,
            address!("3333333333333333333333333333333333333333"),
            1_750_000_000u128, // shares 1:1
            1_000_000_000_000_000_000u128,
            1_750_000_000u128,
            1_750_000_000u128,
            oracle_px,
            0.05,
            10.0,
            0.50,
            40,
        )
        .expect("should evaluate");

        assert!((eval.view.health_factor - (1720.0 / 1750.0)).abs() < 0.002);
        // LIF for 86% LLTV = 1 / (1 - 0.3*0.14) = 1.043841... -> ~4.384%
        assert!((eval.view.lif_bonus_pct - 4.38413).abs() < 0.01);
        assert!(eval.view.is_live_opportunity);
        let opp = eval.live_opportunity.expect("live liquidation");
        // Repays 1750 USDC, seizes ~$1826.72 WETH -> gross ~$76.72, slippage ~$7.31, gas $0.05 -> net ~$69.36
        assert!((opp.repaid_usd - 1750.0).abs() < 1.0);
        assert!(opp.net_profit_usd > 65.0 && opp.net_profit_usd < 75.0);
    }

    #[test]
    fn rejects_stale_oracle_bad_debt_positions() {
        // Oracle still thinks WETH is $2000, but actual market spot price crashed 35% to $1300
        let meta = sample_meta(1_300.0);
        let oracle_px = U256::from(2_000u128) * U256::from(10u128).pow(U256::from(24));

        let eval = evaluate_morpho_position(
            &meta,
            address!("3333333333333333333333333333333333333333"),
            1_750_000_000u128,
            1_000_000_000_000_000_000u128,
            1_750_000_000u128,
            1_750_000_000u128,
            oracle_px,
            0.05,
            10.0,
            0.50,
            40,
        )
        .expect("should evaluate");

        assert_eq!(eval.view.oracle_status, "ORACLE_MISMATCH");
        assert!(!eval.view.is_live_opportunity);
        assert!(eval.live_opportunity.is_none());
        assert!(eval.view.est_net_profit_usd < 0.0);
    }

    #[test]
    fn tracks_multi_block_morpho_liquidation_persistence() {
        let mut config_env_safe = MorphoState {
            markets: HashMap::new(),
            positions: Vec::new(),
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000,
            native_price_usd: 2500.0,
            last_block_received_at: Instant::now(),
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            chain_24h_liquidations: 0,
            recent_chain_liquidations: Vec::new(),
            top_risky_positions: Vec::new(),
            active_opps: HashMap::new(),
            ignored_zombies: HashSet::new(),
            stats: MorphoStats::default(),
            recent_history: Vec::new(),
        };

        let opp1 = SimulatedMorphoLiquidation {
            market_id: FixedBytes::from([0x22; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            pair_symbol: "cbETH/WETH".to_string(),
            borrower: address!("4444444444444444444444444444444444444444"),
            health_factor: 0.992,
            lltv_pct: 94.5,
            lif_bonus_pct: 1.678,
            seized_coll_raw: U256::from(100_000_000_000_000_000u64),
            loan_decimals: 18,
            loan_price_usd: 2500.0,
            repaid_usd: 400.0,
            seized_spot_usd: 406.71,
            gross_profit_usd: 6.71,
            slippage_cost_usd: 1.63,
            gas_cost_usd: 0.02,
            net_profit_usd: 5.06,
        };
        let mut opp2 = opp1.clone();
        opp2.net_profit_usd = 6.20;

        let empty_uw = HashSet::new();
        assert!(!config_env_safe.reconcile_opportunities(200, 30, vec![opp1], &empty_uw));
        assert!(!config_env_safe.reconcile_opportunities(202, 30, vec![opp2], &empty_uw));
        assert!(config_env_safe.reconcile_opportunities(203, 30, Vec::new(), &empty_uw));

        assert_eq!(config_env_safe.stats.total_opportunities, 1);
        assert_eq!(config_env_safe.stats.multi_block_opportunities, 1);
        assert!((config_env_safe.stats.cumulative_peak_profit_usd - 6.20).abs() < 1e-9);
        assert_eq!(config_env_safe.recent_history.len(), 1);
        assert_eq!(config_env_safe.recent_history[0].blocks_persisted, 3);
    }

    #[test]
    fn rejects_inflated_spot_vs_oracle_mismatch() {
        let meta = MorphoMarketMeta {
            market_id: FixedBytes::from([0x33; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            oracle_address: address!("2222222222222222222222222222222222222222"),
            lltv_wad: U256::from(915_000_000_000_000_000u64), // 91.5%
            loan_address: address!("64351fC9810aDAd17A690E4e1717Df5e7e085160"),
            loan_symbol: "msETH".to_string(),
            loan_decimals: 18,
            loan_price_usd: 1475.0,
            coll_address: address!("657d9ABA1DBb59e53f9F3eCAA878447dCfC96dCb"),
            coll_symbol: "ynETHx".to_string(),
            coll_decimals: 18,
            coll_price_usd: 1871.0,
            dex_loan_per_coll: None,
            dex_route_missing: false,
        };
        // On-chain oracle says 1 ynETHx = 1.10 msETH, whereas GraphQL spot implies 1871/1475 = 1.268x (>1.08x)
        let oracle_px = U256::from(11u128) * U256::from(10u128).pow(U256::from(35));

        let eval = evaluate_morpho_position(
            &meta,
            address!("3333333333333333333333333333333333333333"),
            1_020_000_000_000_000_000u128,
            1_000_000_000_000_000_000u128,
            1_020_000_000_000_000_000u128,
            1_020_000_000_000_000_000u128,
            oracle_px,
            0.50,
            10.0,
            2.0,
            40,
        )
        .expect("should evaluate");

        assert_eq!(eval.view.oracle_status, "ORACLE_MISMATCH");
        assert!(!eval.view.is_live_opportunity);
        assert!(eval.live_opportunity.is_none());
    }

    #[test]
    fn suppresses_threshold_flicker_while_position_stays_underwater() {
        let mut state = MorphoState {
            markets: HashMap::new(),
            positions: Vec::new(),
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000,
            native_price_usd: 2500.0,
            last_block_received_at: Instant::now(),
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            chain_24h_liquidations: 0,
            recent_chain_liquidations: Vec::new(),
            top_risky_positions: Vec::new(),
            active_opps: HashMap::new(),
            ignored_zombies: HashSet::new(),
            stats: MorphoStats::default(),
            recent_history: Vec::new(),
        };

        let opp = SimulatedMorphoLiquidation {
            market_id: FixedBytes::from([0x44; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            pair_symbol: "srRoyUSDC/USDC".to_string(),
            borrower: address!("6666666666666666666666666666666666666666"),
            health_factor: 0.9998,
            lltv_pct: 91.5,
            lif_bonus_pct: 2.62,
            seized_coll_raw: U256::from(110_000_000u64),
            loan_decimals: 6,
            loan_price_usd: 1.0,
            repaid_usd: 109.5,
            seized_spot_usd: 112.3,
            gross_profit_usd: 2.84,
            slippage_cost_usd: 0.40,
            gas_cost_usd: 0.43,
            net_profit_usd: 2.01,
        };
        let key = format!("{}|{}", opp.market_id, opp.borrower);
        let uw = HashSet::from([key.clone()]);
        let empty_uw = HashSet::new();

        // Detected on block 100
        assert!(!state.reconcile_opportunities(100, 5, vec![opp.clone()], &uw));
        assert_eq!(state.active_opps.len(), 1);

        // Net profit flickers slightly below min_profit_usd on blocks 101..=103, but still underwater
        for blk in 101..=103 {
            assert!(!state.reconcile_opportunities(blk, 5, Vec::new(), &uw));
            assert_eq!(state.active_opps.len(), 1);
            assert_eq!(state.stats.total_opportunities, 0);
            assert!(state.recent_history.is_empty());
        }

        // Re-enters detected with higher peak on block 104 (5 blocks <= max_zombie_blocks 5) -> same opp
        let mut opp_peak = opp.clone();
        opp_peak.net_profit_usd = 2.15;
        assert!(!state.reconcile_opportunities(104, 5, vec![opp_peak], &uw));
        assert_eq!(state.active_opps.len(), 1);
        assert!((state.active_opps[&key].record.peak_net_profit_usd - 2.15).abs() < 1e-9);
        assert_eq!(state.stats.total_opportunities, 0);

        // Past max_zombie_blocks (5) on block 105 (6 blocks) while underwater -> evicted as zombie
        assert!(!state.reconcile_opportunities(105, 5, Vec::new(), &uw));
        assert!(state.active_opps.is_empty());
        assert!(state.ignored_zombies.contains(&key));
        assert_eq!(state.stats.total_opportunities, 0);

        // Still ignored while underwater on block 106; cleared on block 107 when no longer underwater
        assert!(!state.reconcile_opportunities(106, 5, Vec::new(), &uw));
        assert!(state.ignored_zombies.contains(&key));
        assert!(!state.reconcile_opportunities(107, 5, Vec::new(), &empty_uw));
        assert!(!state.ignored_zombies.contains(&key));
    }

    #[test]
    fn ignores_stuck_zombie_opportunities_beyond_max_blocks() {
        let mut state = MorphoState {
            markets: HashMap::new(),
            positions: Vec::new(),
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000,
            native_price_usd: 2500.0,
            last_block_received_at: Instant::now(),
            hot_count: 0,
            liquidatable_now: 0,
            lowest_hf: None,
            chain_24h_liquidations: 0,
            recent_chain_liquidations: Vec::new(),
            top_risky_positions: Vec::new(),
            active_opps: HashMap::new(),
            ignored_zombies: HashSet::new(),
            stats: MorphoStats::default(),
            recent_history: Vec::new(),
        };

        let zombie_opp = SimulatedMorphoLiquidation {
            market_id: FixedBytes::from([0x99; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            pair_symbol: "wbCOIN/USDC".to_string(),
            borrower: address!("5555555555555555555555555555555555555555"),
            health_factor: 0.9521,
            lltv_pct: 86.0,
            lif_bonus_pct: 4.384,
            seized_coll_raw: U256::from(500_000_000u64),
            loan_decimals: 6,
            loan_price_usd: 1.0,
            repaid_usd: 475.0,
            seized_spot_usd: 495.0,
            gross_profit_usd: 20.0,
            slippage_cost_usd: 2.0,
            gas_cost_usd: 0.02,
            net_profit_usd: 17.98,
        };
        let key = format!("{}|{}", zombie_opp.market_id, zombie_opp.borrower);

        // Seen blocks 100..=106 with max_zombie_blocks = 5 -> evicted once > 5 blocks
        let empty_uw = HashSet::new();
        for blk in 100..=106 {
            assert!(!state.reconcile_opportunities(blk, 5, vec![zombie_opp.clone()], &empty_uw));
        }
        assert!(state.active_opps.is_empty());
        assert!(state.ignored_zombies.contains(&key));
        assert_eq!(state.stats.total_opportunities, 0);
        assert!(state.recent_history.is_empty());

        // Still ignored on block 107 while continuously present
        assert!(!state.reconcile_opportunities(107, 5, vec![zombie_opp], &empty_uw));
        assert!(state.active_opps.is_empty());
        assert!(state.ignored_zombies.contains(&key));

        // Cleared once absent on block 108
        assert!(!state.reconcile_opportunities(108, 5, Vec::new(), &empty_uw));
        assert!(!state.ignored_zombies.contains(&key));
    }

    #[test]
    fn flags_dex_discount_trap_when_dex_price_is_below_oracle() {
        let meta = MorphoMarketMeta {
            market_id: FixedBytes::from([0x55; 32]),
            morpho_address: address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"),
            oracle_address: address!("ba3D2Dc1670763c6729CC923A922C7513C0f9DD0"),
            lltv_wad: U256::from(860_000_000_000_000_000u64), // 86%
            loan_address: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
            loan_symbol: "USDC".to_string(),
            loan_decimals: 6,
            loan_price_usd: 1.0,
            coll_address: address!("99CD4Ec3f88A45940936F469E4bB72A2A701EEB9"),
            coll_symbol: "stUSDS".to_string(),
            coll_decimals: 18,
            coll_price_usd: 1.0927,
            dex_loan_per_coll: Some(0.9871),
            dex_route_missing: false,
        };
        // 1 stUSDS = 1.0927 USDC -> oracle = 1.0927e24
        let oracle_px = U256::from(1_092_700u128) * U256::from(10u128).pow(U256::from(18));
        let coll = 728_937u128 * 10u128.pow(18);
        let borrow = 685_052_000_000u128;

        let eval = evaluate_morpho_position(
            &meta,
            address!("2385233abb910357e2b97A16D40e0443e53d0769"),
            borrow,
            coll,
            borrow,
            borrow,
            oracle_px,
            0.50,
            100.0,
            0.50,
            40,
        )
        .expect("should evaluate");

        assert_eq!(eval.view.oracle_status, "DEX_DISCOUNT");
        assert!(!eval.view.is_live_opportunity);
        assert!(eval.live_opportunity.is_none());
        let gap = eval.view.dex_gap_pct.expect("dex_gap_pct");
        assert!((gap - (-9.664)).abs() < 0.05);
        let dex_net = eval.view.dex_est_net_profit_usd.expect("dex_est_net_profit_usd");
        assert!(dex_net < 0.0);
        assert!(eval.view.est_net_profit_usd > 25_000.0);
    }
}
