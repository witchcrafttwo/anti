use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Instant,
};

use alloy::primitives::{Address, U256};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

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
    addresses: Vec<Address>,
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
    pub cache_dirty: bool,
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
            cache_dirty: false,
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
                for addr in cache.addresses {
                    if self.register_borrower(addr, false) {
                        loaded_count += 1;
                    }
                }
            }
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
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create cache directory {}", parent.display())
                })?;
            }
        }

        let mut seen = HashSet::with_capacity(self.borrowers.len());
        let mut addresses: Vec<Address> = self
            .borrowers
            .keys()
            .copied()
            .filter(|a| seen.insert(*a))
            .collect();
        addresses.sort();

        let payload = BorrowersDiskCache {
            last_synced_block: self.last_synced_block.max(self.latest_block_number),
            addresses,
        };

        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&payload)?;
        fs::write(&tmp_path, serialized)
            .with_context(|| format!("Failed to write temp cache {}", tmp_path.display()))?;
        fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed to replace cache {}", path.display()))?;

        self.cache_dirty = false;
        Ok(())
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
}
