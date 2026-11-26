use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use alloy::primitives::{Address, U256};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::{
    config::BotConfig,
    simulator::{DryRunVerification, SimulationReport},
};

#[derive(Debug, Clone)]
pub struct ReserveInfo {
    pub address: Address,
    pub symbol: String,
    pub decimals: u8,
    pub liquidation_threshold_bps: u64,
    /// Raw Aave V3 liquidation bonus in bps (e.g. 10500 means 105.00% -> 5.00% bonus).
    pub liquidation_bonus_bps: u64,
    /// Fee taken by Aave treasury as a percentage (bps) of the liquidation bonus (e.g. 1000 = 10%).
    pub liquidation_protocol_fee_bps: u64,
    pub usage_as_collateral_enabled: bool,
    pub is_active: bool,
    pub is_frozen: bool,
    pub price_base: U256,
    pub price_usd: f64,
}

impl ReserveInfo {
    /// Returns the pure bonus fraction (e.g., 10500 bps -> 0.05).
    pub fn bonus_rate(&self) -> f64 {
        if self.liquidation_bonus_bps > 10_000 {
            (self.liquidation_bonus_bps - 10_000) as f64 / 10_000.0
        } else {
            0.0
        }
    }

    /// Returns the protocol fee fraction applied to the bonus (e.g., 1000 bps -> 0.10).
    pub fn protocol_fee_rate(&self) -> f64 {
        (self.liquidation_protocol_fee_bps as f64 / 10_000.0).clamp(0.0, 1.0)
    }
}

/// Scanning priority tier based on last observed Health Factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BorrowerTier {
    /// Newly discovered or recently modified by Pool events; check on next hot tick.
    Unknown,
    /// HF < 1.05: high-frequency monitoring.
    Hot,
    /// 1.05 <= HF < 1.25: medium-frequency monitoring.
    Warm,
    /// HF >= 1.25: low-frequency monitoring.
    Cold,
}

impl BorrowerTier {
    pub fn from_hf(hf: f64) -> Self {
        if hf < 1.05 {
            Self::Hot
        } else if hf < 1.25 {
            Self::Warm
        } else {
            Self::Cold
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Hot => "HOT",
            Self::Warm => "WARM",
            Self::Cold => "COLD",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BorrowerRecord {
    pub address: Address,
    pub is_watched: bool,
    pub tier: BorrowerTier,
    pub last_hf: Option<f64>,
    pub total_collateral_usd: f64,
    pub total_debt_usd: f64,
    pub last_checked_at: Option<Instant>,
    pub last_simulated_at: Option<Instant>,
    pub last_simulated_block: Option<u64>,
}

impl BorrowerRecord {
    pub fn new(address: Address, is_watched: bool) -> Self {
        Self {
            address,
            is_watched,
            tier: BorrowerTier::Unknown,
            last_hf: None,
            total_collateral_usd: 0.0,
            total_debt_usd: 0.0,
            last_checked_at: None,
            last_simulated_at: None,
            last_simulated_block: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct BorrowersDiskCache {
    last_synced_block: u64,
    #[serde(default)]
    oldest_crawled_block: u64,
    addresses: Vec<Address>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DryRunStats {
    pub total_simulations: u64,
    pub liquidatable_count: u64,
    pub profitable_count: u64,
    pub cumulative_net_profit_usd: f64,
    pub cumulative_gross_bonus_usd: f64,
    pub cumulative_gas_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryRunHistoryEntry {
    pub timestamp_unix: u64,
    pub block_number: u64,
    pub borrower: Address,
    pub health_factor: f64,
    pub collateral_symbol: String,
    pub debt_symbol: String,
    pub close_factor_pct: f64,
    pub debt_to_cover_usd: f64,
    pub gross_bonus_usd: f64,
    pub protocol_fee_usd: f64,
    pub flashloan_fee_usd: f64,
    pub slippage_cost_usd: f64,
    pub gas_cost_usd: f64,
    pub net_profit_usd: f64,
    pub is_profitable: bool,
    pub aave_checks_passed: bool,
    pub verification_status: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct DryRunHistoryDiskCache {
    stats: DryRunStats,
    recent_simulations: Vec<DryRunHistoryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierSummary {
    pub total_tracked: usize,
    pub hot: usize,
    pub warm: usize,
    pub cold: usize,
    pub unknown: usize,
    pub lowest_hf: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskyPositionView {
    pub rank: usize,
    pub address: Address,
    pub tier: String,
    pub health_factor: f64,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub last_checked_age_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardSnapshot {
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
    pub eth_price_usd: f64,
    pub simulate_hf_threshold: f64,
    pub min_profit_usd: f64,
    pub reserve_count: usize,
    pub crawler_enabled: bool,
    pub oldest_crawled_block: u64,
    pub crawler_target_block: u64,
    pub crawler_progress_pct: f64,
    pub summary: TierSummary,
    pub top_risky_positions: Vec<RiskyPositionView>,
    pub dry_run_stats: DryRunStats,
    pub recent_simulations: Vec<DryRunHistoryEntry>,
}

impl DashboardSnapshot {
    pub fn initializing(config: &BotConfig, detail: impl Into<String>) -> Self {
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
            eth_price_usd: 0.0,
            simulate_hf_threshold: config.simulate_hf_threshold,
            min_profit_usd: config.min_profit_usd,
            reserve_count: 0,
            crawler_enabled: config.crawler_enabled,
            oldest_crawled_block: 0,
            crawler_target_block: 0,
            crawler_progress_pct: 0.0,
            summary: TierSummary {
                total_tracked: 0,
                hot: 0,
                warm: 0,
                cold: 0,
                unknown: 0,
                lowest_hf: None,
            },
            top_risky_positions: Vec::new(),
            dry_run_stats: DryRunStats::default(),
            recent_simulations: Vec::new(),
        }
    }
}

pub struct BotState {
    pub reserves: HashMap<Address, ReserveInfo>,
    pub reserve_order: Vec<Address>,
    pub borrowers: HashMap<Address, BorrowerRecord>,
    pub base_currency_unit_f64: f64,
    pub latest_block_number: u64,
    pub latest_base_fee_wei: u128,
    pub eth_price_usd: f64,
    pub last_block_received_at: Instant,
    pub last_synced_block: u64,
    pub oldest_crawled_block: u64,
    pub crawler_target_block: u64,
    pub crawler_chunk_size: u64,
    pub crawler_chunks_done: u64,
    pub crawler_backoff_until: Option<Instant>,
    pub cache_dirty: bool,
    pub dry_run_stats: DryRunStats,
    pub recent_simulations: Vec<DryRunHistoryEntry>,
}

impl BotState {
    pub fn new(base_currency_unit: U256) -> Self {
        let base_f64 = u256_to_f64(base_currency_unit).max(1.0);
        Self {
            reserves: HashMap::new(),
            reserve_order: Vec::new(),
            borrowers: HashMap::new(),
            base_currency_unit_f64: base_f64,
            latest_block_number: 0,
            latest_base_fee_wei: 100_000_000, // 0.1 gwei safe fallback before first block
            eth_price_usd: 0.0,
            last_block_received_at: Instant::now(),
            last_synced_block: 0,
            oldest_crawled_block: 0,
            crawler_target_block: 0,
            crawler_chunk_size: 500,
            crawler_chunks_done: 0,
            crawler_backoff_until: None,
            cache_dirty: false,
            dry_run_stats: DryRunStats::default(),
            recent_simulations: Vec::new(),
        }
    }

    pub fn register_borrower(&mut self, addr: Address, is_watched: bool) -> bool {
        if addr == Address::ZERO {
            return false;
        }
        if let Some(existing) = self.borrowers.get_mut(&addr) {
            if is_watched {
                existing.is_watched = true;
            }
            existing.tier = BorrowerTier::Unknown;
            false
        } else {
            self.borrowers
                .insert(addr, BorrowerRecord::new(addr, is_watched));
            self.cache_dirty = true;
            true
        }
    }

    pub fn mark_borrower_dirty_if_tracked(&mut self, addr: Address) {
        if let Some(existing) = self.borrowers.get_mut(&addr) {
            existing.tier = BorrowerTier::Unknown;
        }
    }

    pub fn load_borrowers_cache(&mut self, path: &Path, watch_addresses: &[Address]) -> Result<usize> {
        let mut loaded_count = 0usize;

        if path.exists() {
            let content = fs::read_to_string(path)
                .with_context(|| format!("Failed to read borrowers cache {}", path.display()))?;
            if !content.trim().is_empty() {
                let cache: BorrowersDiskCache = serde_json::from_str(&content)
                    .with_context(|| format!("Failed to parse borrowers cache {}", path.display()))?;
                self.last_synced_block = cache.last_synced_block;
                self.oldest_crawled_block = cache.oldest_crawled_block;
                for addr in cache.addresses {
                    if self.register_borrower(addr, false) {
                        loaded_count += 1;
                    }
                }
                info!(
                    path = %path.display(),
                    loaded_addresses = loaded_count,
                    last_synced_block = self.last_synced_block,
                    oldest_crawled_block = self.oldest_crawled_block,
                    "Loaded existing borrowers cache from disk"
                );
            } else {
                info!(path = %path.display(), "Borrowers cache file is empty; starting fresh");
            }
        } else {
            info!(
                path = %path.display(),
                "No borrowers cache file found yet; starting fresh"
            );
        }

        for &addr in watch_addresses {
            if self.register_borrower(addr, true) {
                loaded_count += 1;
            }
        }

        // Initial load shouldn't force an immediate rewrite unless new addresses arrive
        self.cache_dirty = false;
        Ok(loaded_count)
    }

    pub fn save_borrowers_cache(&mut self, path: &Path) -> Result<()> {
        let mut seen = HashSet::with_capacity(self.borrowers.len());
        let mut addresses: Vec<Address> = self
            .borrowers
            .keys()
            .copied()
            .filter(|a| seen.insert(*a))
            .collect();
        addresses.sort();

        let saved_count = addresses.len();
        let last_synced_block = self.last_synced_block.max(self.latest_block_number);
        let payload = BorrowersDiskCache {
            last_synced_block,
            oldest_crawled_block: self.oldest_crawled_block,
            addresses,
        };

        write_json_resilient(path, &payload)?;

        self.cache_dirty = false;
        debug!(
            path = %path.display(),
            saved_count,
            last_synced_block,
            "Persisted borrowers cache to disk"
        );
        Ok(())
    }

    pub fn load_dry_run_history(&mut self, path: &Path) -> Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read dry-run history {}", path.display()))?;
        if content.trim().is_empty() {
            return Ok(0);
        }
        let cache: DryRunHistoryDiskCache = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse dry-run history {}", path.display()))?;
        self.dry_run_stats = cache.stats;
        self.recent_simulations = cache.recent_simulations;
        self.recent_simulations.truncate(100);
        info!(
            path = %path.display(),
            history_entries = self.recent_simulations.len(),
            cumulative_net_profit_usd = format!("{:.4}", self.dry_run_stats.cumulative_net_profit_usd),
            "Loaded dry-run history from disk"
        );
        Ok(self.recent_simulations.len())
    }

    pub fn save_dry_run_history(&self, path: &Path) -> Result<()> {
        let payload = DryRunHistoryDiskCache {
            stats: self.dry_run_stats.clone(),
            recent_simulations: self.recent_simulations.clone(),
        };
        write_json_resilient(path, &payload)
    }

    /// Records a dry-run simulation outcome into in-memory history and cumulative statistics.
    pub fn record_simulation(&mut self, report: &SimulationReport) {
        let ev = &report.evaluation;
        let (aave_checks_passed, verification_status) = match &report.verification {
            DryRunVerification::PassedAaveChecksReachedTokenTransfer { .. } => {
                (true, "PASS (Reached ERC20 transfer)".to_string())
            }
            DryRunVerification::Succeeded => (true, "PASS (eth_call succeeded)".to_string()),
            DryRunVerification::RevertedAaveError { code, description } => {
                (false, format!("AAVE REJECTED ({code}: {description})"))
            }
            DryRunVerification::RevertedOther { raw_reason } => {
                (false, format!("REVERTED ({raw_reason})"))
            }
            DryRunVerification::RpcError { message } => (false, format!("RPC ERROR ({message})")),
        };

        self.dry_run_stats.total_simulations += 1;
        if ev.health_factor < 1.0 && aave_checks_passed {
            self.dry_run_stats.liquidatable_count += 1;
        }
        if ev.is_profitable && aave_checks_passed {
            self.dry_run_stats.profitable_count += 1;
            self.dry_run_stats.cumulative_net_profit_usd += ev.net_profit_usd;
            self.dry_run_stats.cumulative_gross_bonus_usd += ev.gross_bonus_usd;
            self.dry_run_stats.cumulative_gas_cost_usd += ev.gas_cost_usd;
        }

        let entry = DryRunHistoryEntry {
            timestamp_unix: unix_now_secs(),
            block_number: report.block_number,
            borrower: ev.user,
            health_factor: ev.health_factor,
            collateral_symbol: ev.collateral_symbol.clone(),
            debt_symbol: ev.debt_symbol.clone(),
            close_factor_pct: ev.close_factor_pct,
            debt_to_cover_usd: ev.debt_to_cover_usd,
            gross_bonus_usd: ev.gross_bonus_usd,
            protocol_fee_usd: ev.protocol_fee_usd,
            flashloan_fee_usd: ev.flashloan_fee_usd,
            slippage_cost_usd: ev.slippage_cost_usd,
            gas_cost_usd: ev.gas_cost_usd,
            net_profit_usd: ev.net_profit_usd,
            is_profitable: ev.is_profitable,
            aave_checks_passed,
            verification_status,
        };

        self.recent_simulations.insert(0, entry);
        self.recent_simulations.truncate(100);
    }

    pub fn build_dashboard_snapshot(
        &self,
        config: &BotConfig,
        started_at: Instant,
        status_override: Option<(&str, &str)>,
    ) -> DashboardSnapshot {
        let now = Instant::now();
        let last_block_age_secs = now.duration_since(self.last_block_received_at).as_secs();
        let (status, status_detail) = if let Some((s, detail)) = status_override {
            (s.to_string(), detail.to_string())
        } else if self.latest_block_number == 0 {
            (
                "INITIALIZING".to_string(),
                "初期同期・ブロック受信待機中".to_string(),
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
                "WSS接続・ブロック監視は正常に稼働中です".to_string(),
            )
        };

        let (unknown, hot, warm, cold) = self.tier_counts();
        let summary = TierSummary {
            total_tracked: self.borrowers.len(),
            hot,
            warm,
            cold,
            unknown,
            lowest_hf: self.lowest_hf(),
        };

        let mut risky: Vec<&BorrowerRecord> = self
            .borrowers
            .values()
            .filter(|b| b.total_debt_usd > 0.0)
            .filter(|b| b.last_hf.is_some_and(|hf| hf.is_finite()))
            .collect();

        risky.sort_by(|a, b| {
            let hf_a = a.last_hf.unwrap_or(f64::INFINITY);
            let hf_b = b.last_hf.unwrap_or(f64::INFINITY);
            hf_a.total_cmp(&hf_b)
                .then_with(|| b.total_debt_usd.total_cmp(&a.total_debt_usd))
        });

        let top_risky_positions = risky
            .into_iter()
            .take(20)
            .enumerate()
            .map(|(idx, b)| RiskyPositionView {
                rank: idx + 1,
                address: b.address,
                tier: b.tier.as_str().to_string(),
                health_factor: b.last_hf.unwrap_or(0.0),
                collateral_usd: b.total_collateral_usd,
                debt_usd: b.total_debt_usd,
                last_checked_age_secs: b
                    .last_checked_at
                    .map(|t| now.saturating_duration_since(t).as_secs()),
            })
            .collect();

        let crawler_progress_pct = if self.latest_block_number == 0 || self.oldest_crawled_block == 0 {
            0.0
        } else {
            let total_span = self.latest_block_number.saturating_sub(self.crawler_target_block);
            if total_span == 0 || self.oldest_crawled_block <= self.crawler_target_block {
                100.0
            } else {
                let covered = self.latest_block_number.saturating_sub(self.oldest_crawled_block);
                ((covered as f64 / total_span as f64) * 100.0).clamp(0.0, 100.0)
            }
        };

        DashboardSnapshot {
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
            eth_price_usd: self.eth_price_usd,
            simulate_hf_threshold: config.simulate_hf_threshold,
            min_profit_usd: config.min_profit_usd,
            reserve_count: self.reserves.len(),
            crawler_enabled: config.crawler_enabled,
            oldest_crawled_block: self.oldest_crawled_block,
            crawler_target_block: self.crawler_target_block,
            crawler_progress_pct,
            summary,
            top_risky_positions,
            dry_run_stats: self.dry_run_stats.clone(),
            recent_simulations: self.recent_simulations.clone(),
        }
    }

    pub fn tier_counts(&self) -> (usize, usize, usize, usize) {
        let mut unknown = 0usize;
        let mut hot = 0usize;
        let mut warm = 0usize;
        let mut cold = 0usize;
        for record in self.borrowers.values() {
            match record.tier {
                BorrowerTier::Unknown => unknown += 1,
                BorrowerTier::Hot => hot += 1,
                BorrowerTier::Warm => warm += 1,
                BorrowerTier::Cold => cold += 1,
            }
        }
        (unknown, hot, warm, cold)
    }

    pub fn lowest_hf(&self) -> Option<f64> {
        self.borrowers
            .values()
            .filter(|b| b.total_debt_usd > 0.0)
            .filter_map(|b| b.last_hf)
            .filter(|hf| hf.is_finite())
            .min_by(|a, b| a.total_cmp(b))
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_json_resilient<T: Serialize>(path: &Path, payload: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create directory {}", parent.display())
            })?;
        }
    }

    let tmp_path = path.with_extension("json.tmp");
    let serialized = serde_json::to_string_pretty(payload)?;
    if let Err(tmp_err) = fs::write(&tmp_path, &serialized) {
        warn!(
            path = %tmp_path.display(),
            error = %tmp_err,
            "Failed to write temp JSON file; falling back to direct write"
        );
        fs::write(path, &serialized)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    } else if let Err(rename_err) = fs::rename(&tmp_path, path) {
        warn!(
            from = %tmp_path.display(),
            to = %path.display(),
            error = %rename_err,
            "Atomic rename failed (common on Docker bind mounts); falling back to direct write"
        );
        fs::write(path, &serialized)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        let _ = fs::remove_file(&tmp_path);
    }

    Ok(())
}

pub fn u256_to_f64(val: U256) -> f64 {
    if val.is_zero() {
        return 0.0;
    }
    // U256::to_string() -> f64 is exact enough for display/USD estimates and avoids overflow panics
    val.to_string().parse::<f64>().unwrap_or(f64::INFINITY)
}

/// Converts a 1e18-scaled Health Factor WAD into f64.
pub fn wad_to_f64(wad: U256) -> f64 {
    // Aave returns type(uint256).max when user has zero debt
    if wad > U256::from(10u128.pow(30)) {
        return f64::INFINITY;
    }
    u256_to_f64(wad) / 1e18
}

/// Converts Aave Oracle base-currency amount (normally 1e8 = $1) into USD.
pub fn base_to_usd(amount_base: U256, base_currency_unit_f64: f64) -> f64 {
    if base_currency_unit_f64 <= 0.0 {
        return 0.0;
    }
    u256_to_f64(amount_base) / base_currency_unit_f64
}

/// Converts a raw ERC20 token balance into floating-point token units.
pub fn token_units_to_f64(amount: U256, decimals: u8) -> f64 {
    let scale = 10f64.powi(decimals as i32);
    u256_to_f64(amount) / scale
}

/// Converts a USD amount into native ERC20 token units using oracle USD price and token decimals.
pub fn usd_to_token_units(usd_amount: f64, price_usd: f64, decimals: u8) -> U256 {
    if usd_amount <= 0.0 || price_usd <= 0.0 || !usd_amount.is_finite() || !price_usd.is_finite() {
        return U256::ZERO;
    }
    let tokens = usd_amount / price_usd;
    let raw_f64 = (tokens * 10f64.powi(decimals as i32)).floor();
    if !raw_f64.is_finite() || raw_f64 <= 0.0 {
        return U256::ZERO;
    }
    if raw_f64 >= u128::MAX as f64 {
        return U256::from(u128::MAX);
    }
    U256::from(raw_f64 as u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_wad_and_usd_units_accurately() {
        let one_wad = U256::from(1_000_000_000_000_000_000u128);
        assert!((wad_to_f64(one_wad) - 1.0).abs() < 1e-12);
        assert!(wad_to_f64(U256::MAX).is_infinite());

        let base_unit = 1e8;
        let usd = base_to_usd(U256::from(250_000_000_000u128), base_unit);
        assert!((usd - 2500.0).abs() < 1e-9);

        // $1000 of USDC (6 decimals, $1.00) -> 1_000_000_000 raw units
        let raw_usdc = usd_to_token_units(1000.0, 1.0, 6);
        assert_eq!(raw_usdc, U256::from(1_000_000_000u128));
    }

    #[test]
    fn saves_and_loads_borrowers_cache_roundtrip() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "aave_liq_bot_cache_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);

        let a1: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let a2: Address = "0x2222222222222222222222222222222222222222"
            .parse()
            .unwrap();

        let mut state1 = BotState::new(U256::from(100_000_000u64));
        state1.latest_block_number = 285_000_123;
        state1.oldest_crawled_block = 284_950_000;
        state1.register_borrower(a1, false);
        state1.register_borrower(a2, false);
        state1.save_borrowers_cache(&path).unwrap();
        assert!(!state1.cache_dirty);

        let mut state2 = BotState::new(U256::from(100_000_000u64));
        let loaded = state2.load_borrowers_cache(&path, &[]).unwrap();
        assert_eq!(loaded, 2);
        assert_eq!(state2.last_synced_block, 285_000_123);
        assert_eq!(state2.oldest_crawled_block, 284_950_000);
        assert!(state2.borrowers.contains_key(&a1));
        assert!(state2.borrowers.contains_key(&a2));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn builds_dashboard_snapshot_and_records_cumulative_profit() {
        use crate::{
            config::{ChainPreset, LogFormat},
            simulator::LiquidationEvaluation,
        };

        let chain = ChainPreset::Arbitrum;
        let config = BotConfig {
            chain,
            addresses: chain.default_addresses(),
            rpc_wss_url: "wss://example.invalid/ws".to_string(),
            rpc_http_url: None,
            subgraph_url: None,
            subgraph_max_users: 1000,
            backfill_blocks: 5000,
            log_chunk_size: 500,
            backfill_delay_ms: 50,
            crawler_enabled: true,
            crawler_interval_ms: 1500,
            crawler_max_depth_blocks: 2_500_000,
            multicall_batch_size: 150,
            hot_scan_interval_ms: 1000,
            warm_scan_interval_secs: 30,
            cold_scan_interval_secs: 180,
            oracle_refresh_interval_secs: 15,
            simulate_hf_threshold: 1.0,
            min_debt_usd: 10.0,
            min_profit_usd: 0.5,
            estimated_liquidation_gas: 550_000,
            priority_fee_gwei: 0.05,
            gas_buffer_bps: 1500,
            flashloan_fee_bps: 5,
            slippage_buffer_bps: 30,
            stale_block_timeout_secs: 45,
            borrowers_cache_path: std::path::PathBuf::from("data/borrowers.json"),
            dry_run_history_path: std::path::PathBuf::from("data/dry_run_history.json"),
            dashboard_bind: "0.0.0.0:18080".to_string(),
            dashboard_peers: Vec::new(),
            dashboard_arb_peers: Vec::new(),
            dashboard_morpho_peers: Vec::new(),
            dashboard_lp_peers: Vec::new(),
            dashboard_trade_peers: Vec::new(),
            watch_addresses: Vec::new(),
            log_format: LogFormat::Pretty,
        };

        let mut state = BotState::new(U256::from(100_000_000u64));
        state.latest_block_number = 290_000_000;
        state.latest_base_fee_wei = 100_000_000; // 0.1 gwei
        state.eth_price_usd = 3200.0;

        // Register 25 borrowers with different HFs (plus 1 zero-debt borrower that shouldn't appear)
        for i in 1u8..=25 {
            let mut bytes = [0u8; 20];
            bytes[19] = i;
            let addr = Address::from(bytes);
            state.register_borrower(addr, false);
            if let Some(rec) = state.borrowers.get_mut(&addr) {
                let hf = 0.90 + (i as f64) * 0.02;
                rec.last_hf = Some(hf);
                rec.tier = BorrowerTier::from_hf(hf);
                rec.total_collateral_usd = 5000.0;
                rec.total_debt_usd = 3000.0;
                rec.last_checked_at = Some(Instant::now());
            }
        }
        let zero_debt_addr = Address::from([9u8; 20]);
        state.register_borrower(zero_debt_addr, true);

        // Record 1 profitable liquidatable simulation + 1 Aave-rejected simulation
        let borrower_addr: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let weth_addr: Address = "0x82aF49447D8a07e3bd95BD0d56f35241523fBab1"
            .parse()
            .unwrap();
        let usdc_addr: Address = "0xaf88d065e77c8cC2239327C5EDb3A432268e5831"
            .parse()
            .unwrap();

        state.record_simulation(&SimulationReport {
            evaluation: LiquidationEvaluation {
                user: borrower_addr,
                health_factor: 0.96,
                collateral_asset: weth_addr,
                collateral_symbol: "WETH".to_string(),
                debt_asset: usdc_addr,
                debt_symbol: "USDC".to_string(),
                debt_to_cover_raw: U256::from(1_000_000_000u64),
                debt_to_cover_usd: 1000.0,
                close_factor_pct: 50.0,
                liquidation_bonus_bps: 10500,
                liquidation_protocol_fee_bps: 1000,
                gross_bonus_usd: 50.0,
                protocol_fee_usd: 5.0,
                flashloan_fee_usd: 0.5,
                slippage_cost_usd: 3.1,
                gas_cost_usd: 0.2,
                net_profit_usd: 41.2,
                is_profitable: true,
            },
            verification: DryRunVerification::PassedAaveChecksReachedTokenTransfer {
                raw_reason: "ERC20: transfer amount exceeds balance".to_string(),
            },
            block_number: 290_000_000,
        });

        state.record_simulation(&SimulationReport {
            evaluation: LiquidationEvaluation {
                user: borrower_addr,
                health_factor: 1.02,
                collateral_asset: weth_addr,
                collateral_symbol: "WETH".to_string(),
                debt_asset: usdc_addr,
                debt_symbol: "USDC".to_string(),
                debt_to_cover_raw: U256::from(500_000_000u64),
                debt_to_cover_usd: 500.0,
                close_factor_pct: 50.0,
                liquidation_bonus_bps: 10500,
                liquidation_protocol_fee_bps: 1000,
                gross_bonus_usd: 25.0,
                protocol_fee_usd: 2.5,
                flashloan_fee_usd: 0.25,
                slippage_cost_usd: 1.5,
                gas_cost_usd: 0.2,
                net_profit_usd: 20.55,
                is_profitable: true,
            },
            verification: DryRunVerification::RevertedAaveError {
                code: "45".to_string(),
                description: "HEALTH_FACTOR_NOT_BELOW_THRESHOLD".to_string(),
            },
            block_number: 290_000_001,
        });

        let snap = state.build_dashboard_snapshot(&config, Instant::now(), None);
        assert_eq!(snap.status, "HEALTHY");
        assert_eq!(snap.summary.total_tracked, 26);
        assert_eq!(snap.top_risky_positions.len(), 20);
        assert!((snap.top_risky_positions[0].health_factor - 0.92).abs() < 1e-9);
        assert_eq!(snap.dry_run_stats.total_simulations, 2);
        assert_eq!(snap.dry_run_stats.liquidatable_count, 1);
        assert_eq!(snap.dry_run_stats.profitable_count, 1);
        assert!((snap.dry_run_stats.cumulative_net_profit_usd - 41.2).abs() < 1e-9);

        // Simulate stale block detection
        state.last_block_received_at =
            Instant::now() - std::time::Duration::from_secs(config.stale_block_timeout_secs + 5);
        let stale_snap = state.build_dashboard_snapshot(&config, Instant::now(), None);
        assert_eq!(stale_snap.status, "STALE");
    }
}
