use std::time::{Duration, Instant};

use alloy::{
    primitives::{Address, Bytes},
    providers::DynProvider,
    sol_types::SolCall,
};
use anyhow::{Context, Result};
use tracing::debug;

use crate::{
    config::BotConfig,
    contracts::{IMulticall3, IPool, ResolvedContracts},
    state::{base_to_usd, wad_to_f64, BotState, BorrowerTier},
};

#[derive(Debug, Clone)]
pub struct LiquidationCandidate {
    pub user: Address,
    pub health_factor: f64,
    pub total_collateral_usd: f64,
    pub total_debt_usd: f64,
}

#[derive(Debug, Clone, Copy)]
pub enum ScanScope {
    HotAndUnknown,
    Warm,
    Cold,
}

/// Scans borrowers belonging to the requested priority scope via Multicall3 batches.
/// Returns borrowers whose Health Factor is at or below `config.simulate_hf_threshold`.
pub async fn scan_borrowers_by_scope(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    config: &BotConfig,
    state: &mut BotState,
    scope: ScanScope,
) -> Result<Vec<LiquidationCandidate>> {
    let now = Instant::now();
    let warm_interval = Duration::from_secs(config.warm_scan_interval_secs);
    let cold_interval = Duration::from_secs(config.cold_scan_interval_secs);

    let targets: Vec<Address> = state
        .borrowers
        .values()
        .filter(|b| match scope {
            ScanScope::HotAndUnknown => {
                matches!(b.tier, BorrowerTier::Unknown | BorrowerTier::Hot)
            }
            ScanScope::Warm => {
                b.tier == BorrowerTier::Warm
                    && b.last_checked_at
                        .map(|t| now.duration_since(t) >= warm_interval)
                        .unwrap_or(true)
            }
            ScanScope::Cold => {
                b.tier == BorrowerTier::Cold
                    && b.last_checked_at
                        .map(|t| now.duration_since(t) >= cold_interval)
                        .unwrap_or(true)
            }
        })
        .map(|b| b.address)
        .collect();

    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let multicall = IMulticall3::new(contracts.multicall3, provider);
    let mut candidates = Vec::new();
    let mut pruned = 0usize;

    for chunk in targets.chunks(config.multicall_batch_size) {
        let calls: Vec<IMulticall3::Call3> = chunk
            .iter()
            .map(|&user| IMulticall3::Call3 {
                target: contracts.pool,
                allowFailure: true,
                callData: Bytes::from(IPool::getUserAccountDataCall { user }.abi_encode()),
            })
            .collect();

        let results = multicall
            .aggregate3(calls)
            .call()
            .await
            .context("Multicall3 failed during borrower health factor scan")?;

        let checked_at = Instant::now();

        for (&user, res) in chunk.iter().zip(results.iter()) {
            if !res.success {
                continue;
            }
            let Ok(acct) = IPool::getUserAccountDataCall::abi_decode_returns(&res.returnData)
            else {
                continue;
            };

            let collateral_usd = base_to_usd(acct.totalCollateralBase, state.base_currency_unit_f64);
            let debt_usd = base_to_usd(acct.totalDebtBase, state.base_currency_unit_f64);
            let hf = wad_to_f64(acct.healthFactor);

            if acct.totalDebtBase.is_zero() {
                let is_watched = state
                    .borrowers
                    .get(&user)
                    .map(|r| r.is_watched)
                    .unwrap_or(false);
                if !is_watched {
                    state.borrowers.remove(&user);
                    state.cache_dirty = true;
                    pruned += 1;
                    continue;
                }
            }

            if let Some(record) = state.borrowers.get_mut(&user) {
                record.total_collateral_usd = collateral_usd;
                record.total_debt_usd = debt_usd;
                record.last_hf = Some(hf);
                record.tier = BorrowerTier::from_hf(hf);
                record.last_checked_at = Some(checked_at);
            }

            if hf <= config.simulate_hf_threshold && debt_usd >= config.min_debt_usd {
                candidates.push(LiquidationCandidate {
                    user,
                    health_factor: hf,
                    total_collateral_usd: collateral_usd,
                    total_debt_usd: debt_usd,
                });
            }
        }
    }

    if pruned > 0 {
        debug!(pruned, "Pruned zero-debt borrowers from tracking cache");
    }

    Ok(candidates)
}
