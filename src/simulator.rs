use alloy::{
    primitives::{address, Address, Bytes, U256},
    providers::{DynProvider, Provider},
    rpc::types::TransactionRequest,
    sol_types::{SolCall, SolError},
};
use anyhow::{Context, Result};

use crate::{
    config::BotConfig,
    contracts::{IMulticall3, IPool, IPoolDataProvider, ResolvedContracts},
    scanner::LiquidationCandidate,
    state::{token_units_to_f64, usd_to_token_units, BotState, ReserveInfo},
};

/// Dummy caller used strictly for read-only `eth_call` validation (zero real funds, never signed).
const DRY_RUN_CALLER: Address = address!("000000000000000000000000000000000000dEaD");

/// Aave V3 close factor threshold (HF < 0.95 -> 100% close factor, else 50%).
const CLOSE_FACTOR_HF_THRESHOLD: f64 = 0.95;
/// Aave V3 dust threshold in USD below which 100% of debt/collateral may be liquidated.
const MIN_LEFTOVER_BASE_USD: f64 = 2_000.0;

#[derive(Debug, Clone)]
pub struct UserReservePosition {
    pub reserve: ReserveInfo,
    pub collateral_usd: f64,
    pub debt_balance_raw: U256,
    pub debt_usd: f64,
    pub usage_as_collateral_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct LiquidationEvaluation {
    pub user: Address,
    pub health_factor: f64,
    pub collateral_asset: Address,
    pub collateral_symbol: String,
    pub debt_asset: Address,
    pub debt_symbol: String,
    pub debt_to_cover_raw: U256,
    pub debt_to_cover_usd: f64,
    pub close_factor_pct: f64,
    pub liquidation_bonus_bps: u64,
    pub liquidation_protocol_fee_bps: u64,
    pub gross_bonus_usd: f64,
    pub protocol_fee_usd: f64,
    pub flashloan_fee_usd: f64,
    pub slippage_cost_usd: f64,
    pub gas_cost_usd: f64,
    pub net_profit_usd: f64,
    pub is_profitable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryRunVerification {
    /// eth_call succeeded outright (unexpected for zero-balance caller, still valid).
    Succeeded,
    /// eth_call passed all Aave V3 checks and reverted only when pulling debt tokens from the dummy caller.
    PassedAaveChecksReachedTokenTransfer { raw_reason: String },
    /// Aave V3 rejected the liquidation (e.g., HF >= 1.0 when testing with threshold > 1.0, or frozen reserve).
    RevertedAaveError { code: String, description: String },
    /// Reverted with an unrecognized message.
    RevertedOther { raw_reason: String },
    /// Transport or RPC error during simulation.
    RpcError { message: String },
}

#[derive(Debug, Clone)]
pub struct SimulationReport {
    pub evaluation: LiquidationEvaluation,
    pub verification: DryRunVerification,
    pub block_number: u64,
}

#[derive(Debug, Clone)]
pub struct SimulationSnapshot {
    pub active_reserves: Vec<ReserveInfo>,
    pub block_number: u64,
    pub base_fee_wei: u128,
    pub eth_price_usd: f64,
}

impl SimulationSnapshot {
    pub fn from_state(state: &BotState) -> Self {
        let active_reserves = state
            .reserve_order
            .iter()
            .filter_map(|addr| state.reserves.get(addr))
            .filter(|r| r.is_active)
            .cloned()
            .collect();
        Self {
            active_reserves,
            block_number: state.latest_block_number,
            base_fee_wei: state.latest_base_fee_wei,
            eth_price_usd: state.eth_price_usd,
        }
    }
}

/// Fetches all user reserve balances and runs profit calculation + `eth_call` dry-run verification.
pub async fn simulate_candidate(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    config: &BotConfig,
    snapshot: &SimulationSnapshot,
    candidate: &LiquidationCandidate,
) -> Result<Option<SimulationReport>> {
    if snapshot.active_reserves.is_empty() {
        return Ok(None);
    }

    let calls: Vec<IMulticall3::Call3> = snapshot
        .active_reserves
        .iter()
        .map(|r| IMulticall3::Call3 {
            target: contracts.data_provider,
            allowFailure: true,
            callData: Bytes::from(
                IPoolDataProvider::getUserReserveDataCall {
                    asset: r.address,
                    user: candidate.user,
                }
                .abi_encode(),
            ),
        })
        .collect();

    let multicall = IMulticall3::new(contracts.multicall3, provider);
    let results = multicall
        .aggregate3(calls)
        .call()
        .await
        .context("Multicall3 failed while fetching user reserve positions")?;

    let mut positions = Vec::new();
    for (reserve, res) in snapshot.active_reserves.iter().cloned().zip(results.into_iter()) {
        if !res.success {
            continue;
        }
        let Ok(data) = IPoolDataProvider::getUserReserveDataCall::abi_decode_returns(&res.returnData)
        else {
            continue;
        };

        let debt_raw = data.currentStableDebt.saturating_add(data.currentVariableDebt);
        let coll_raw = data.currentATokenBalance;
        if debt_raw.is_zero() && coll_raw.is_zero() {
            continue;
        }

        let collateral_usd = token_units_to_f64(coll_raw, reserve.decimals) * reserve.price_usd;
        let debt_usd = token_units_to_f64(debt_raw, reserve.decimals) * reserve.price_usd;

        positions.push(UserReservePosition {
            reserve,
            collateral_usd,
            debt_balance_raw: debt_raw,
            debt_usd,
            usage_as_collateral_enabled: data.usageAsCollateralEnabled,
        });
    }

    let gas_cost_usd = estimate_gas_cost_usd(
        snapshot.base_fee_wei,
        config.priority_fee_gwei,
        config.estimated_liquidation_gas,
        snapshot.eth_price_usd,
        config.gas_buffer_bps,
    );

    let Some(evaluation) = evaluate_best_liquidation(
        candidate,
        &positions,
        gas_cost_usd,
        config.flashloan_fee_bps,
        config.slippage_buffer_bps,
        config.min_profit_usd,
    ) else {
        return Ok(None);
    };

    let verification = verify_liquidation_eth_call(
        provider,
        contracts.pool,
        evaluation.collateral_asset,
        evaluation.debt_asset,
        candidate.user,
        evaluation.debt_to_cover_raw,
    )
    .await;

    Ok(Some(SimulationReport {
        evaluation,
        verification,
        block_number: snapshot.block_number,
    }))
}

/// Estimates USD gas cost from L2 baseFee + configured priority fee + gas safety buffer.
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
    let priority_wei = (priority_fee_gwei.max(0.0) * 1e9) as f64;
    let total_fee_wei = base_fee_wei as f64 + priority_wei;
    let eth_cost = (total_fee_wei * estimated_gas as f64) / 1e18;
    let buffer_multiplier = 1.0 + (gas_buffer_bps as f64 / 10_000.0);
    eth_cost * eth_price_usd * buffer_multiplier
}

/// Pure function selecting the most profitable `(collateral_asset, debt_asset)` liquidation pair.
pub fn evaluate_best_liquidation(
    candidate: &LiquidationCandidate,
    positions: &[UserReservePosition],
    gas_cost_usd: f64,
    flashloan_fee_bps: u64,
    slippage_buffer_bps: u64,
    min_profit_usd: f64,
) -> Option<LiquidationEvaluation> {
    let close_factor = determine_close_factor(
        candidate.health_factor,
        candidate.total_collateral_usd,
        candidate.total_debt_usd,
    );

    let mut best: Option<LiquidationEvaluation> = None;

    for coll in positions {
        if !coll.usage_as_collateral_enabled
            || coll.collateral_usd <= 0.0
            || !coll.reserve.usage_as_collateral_enabled
            || coll.reserve.liquidation_threshold_bps == 0
            || coll.reserve.liquidation_bonus_bps <= 10_000
            || coll.reserve.is_frozen
            || coll.reserve.price_usd <= 0.0
        {
            continue;
        }

        let bonus_rate = coll.reserve.bonus_rate();
        let protocol_fee_rate = coll.reserve.protocol_fee_rate();

        for debt in positions {
            if debt.debt_usd <= 0.0 || debt.debt_balance_raw.is_zero() || debt.reserve.price_usd <= 0.0
            {
                continue;
            }

            // Maximum debt allowed by close factor
            let max_by_close_factor_usd = debt.debt_usd * close_factor;
            // Maximum debt coverable by available collateral including liquidation bonus
            let max_by_collateral_usd = coll.collateral_usd / (1.0 + bonus_rate);
            let debt_to_cover_usd = max_by_close_factor_usd.min(max_by_collateral_usd);

            if debt_to_cover_usd <= 0.0 {
                continue;
            }

            let debt_to_cover_raw = usd_to_token_units(
                debt_to_cover_usd,
                debt.reserve.price_usd,
                debt.reserve.decimals,
            )
            .min(debt.debt_balance_raw);

            if debt_to_cover_raw.is_zero() {
                continue;
            }

            let gross_bonus_usd = debt_to_cover_usd * bonus_rate;
            let protocol_fee_usd = gross_bonus_usd * protocol_fee_rate;
            let flashloan_fee_usd = debt_to_cover_usd * (flashloan_fee_bps as f64 / 10_000.0);
            let seized_net_usd = debt_to_cover_usd + gross_bonus_usd - protocol_fee_usd;
            let slippage_cost_usd = seized_net_usd * (slippage_buffer_bps as f64 / 10_000.0);
            let net_profit_usd =
                gross_bonus_usd - protocol_fee_usd - flashloan_fee_usd - slippage_cost_usd - gas_cost_usd;

            let eval = LiquidationEvaluation {
                user: candidate.user,
                health_factor: candidate.health_factor,
                collateral_asset: coll.reserve.address,
                collateral_symbol: coll.reserve.symbol.clone(),
                debt_asset: debt.reserve.address,
                debt_symbol: debt.reserve.symbol.clone(),
                debt_to_cover_raw,
                debt_to_cover_usd,
                close_factor_pct: close_factor * 100.0,
                liquidation_bonus_bps: coll.reserve.liquidation_bonus_bps,
                liquidation_protocol_fee_bps: coll.reserve.liquidation_protocol_fee_bps,
                gross_bonus_usd,
                protocol_fee_usd,
                flashloan_fee_usd,
                slippage_cost_usd,
                gas_cost_usd,
                net_profit_usd,
                is_profitable: net_profit_usd >= min_profit_usd,
            };

            let replace = match &best {
                None => true,
                Some(prev) => eval.net_profit_usd > prev.net_profit_usd,
            };
            if replace {
                best = Some(eval);
            }
        }
    }

    best
}

pub fn determine_close_factor(
    health_factor: f64,
    total_collateral_usd: f64,
    total_debt_usd: f64,
) -> f64 {
    if health_factor < CLOSE_FACTOR_HF_THRESHOLD
        || total_collateral_usd < MIN_LEFTOVER_BASE_USD
        || total_debt_usd < MIN_LEFTOVER_BASE_USD
    {
        1.0
    } else {
        0.5
    }
}

/// Executes a read-only `eth_call` to `Pool.liquidationCall` from a dummy zero-balance address
/// and classifies whether Aave V3's liquidation preconditions passed.
async fn verify_liquidation_eth_call(
    provider: &DynProvider,
    pool: Address,
    collateral_asset: Address,
    debt_asset: Address,
    user: Address,
    debt_to_cover: U256,
) -> DryRunVerification {
    let calldata = IPool::liquidationCallCall {
        collateralAsset: collateral_asset,
        debtAsset: debt_asset,
        user,
        debtToCover: debt_to_cover,
        receiveAToken: false,
    }
    .abi_encode();

    let tx = TransactionRequest::default()
        .from(DRY_RUN_CALLER)
        .to(pool)
        .input(Bytes::from(calldata).into());

    match provider.call(tx).await {
        Ok(_) => DryRunVerification::Succeeded,
        Err(err) => {
            if let Some(revert_data) = err.as_error_resp().and_then(|resp| resp.as_revert_data()) {
                classify_revert_bytes(&revert_data)
            } else {
                classify_revert_message(&err.to_string())
            }
        }
    }
}

/// Decodes raw Solidity `Error(string)` or classifies custom error / string message.
pub fn classify_revert_bytes(data: &[u8]) -> DryRunVerification {
    if let Ok(err) = alloy::sol_types::Revert::abi_decode(data) {
        return classify_revert_message(&err.reason);
    }
    // Fallback: represent selector hex for custom errors (e.g. Aave V3.2 custom errors)
    if data.len() >= 4 {
        let selector = format!("0x{:02x}{:02x}{:02x}{:02x}", data[0], data[1], data[2], data[3]);
        return classify_revert_message(&format!("custom_error:{selector}"));
    }
    DryRunVerification::RevertedOther {
        raw_reason: format!("0x{}", hex_encode(data)),
    }
}

pub fn classify_revert_message(msg: &str) -> DryRunVerification {
    let trimmed = msg.trim();
    let lower = trimmed.to_ascii_lowercase();

    if let Some((code, desc)) = map_aave_error_code(trimmed, &lower) {
        return DryRunVerification::RevertedAaveError {
            code: code.to_string(),
            description: desc.to_string(),
        };
    }

    // Standard ERC20 / SafeERC20 revert messages reached ONLY AFTER Aave validation passed
    if lower.contains("transfer amount exceeds balance")
        || lower.contains("insufficient allowance")
        || lower.contains("erc20insufficientbalance")
        || lower.contains("erc20insufficientallowance")
        || lower.contains("allowance")
        || lower.contains("exceeds balance")
        || lower.contains("stf")
        || lower.contains("safeerc20")
        || lower.contains("0xe450d38c") // ERC20InsufficientBalance selector
        || lower.contains("0xfb8f41b2") // ERC20InsufficientAllowance selector
    {
        return DryRunVerification::PassedAaveChecksReachedTokenTransfer {
            raw_reason: trimmed.to_string(),
        };
    }

    if lower.contains("transport") || lower.contains("timeout") || lower.contains("connection") {
        return DryRunVerification::RpcError {
            message: trimmed.to_string(),
        };
    }

    DryRunVerification::RevertedOther {
        raw_reason: trimmed.to_string(),
    }
}

fn map_aave_error_code<'a>(raw: &str, lower: &str) -> Option<(&'a str, &'a str)> {
    // Check both Aave V3 numeric string codes ("45", "46", etc.) and V3.2+ custom error names
    if raw == "45" || lower.contains("healthfactornotbelowthreshold") {
        return Some(("45", "HEALTH_FACTOR_NOT_BELOW_THRESHOLD (HF >= 1.0 on-chain)"));
    }
    if raw == "46" || lower.contains("collateralcannotbeliquidated") {
        return Some(("46", "COLLATERAL_CANNOT_BE_LIQUIDATED"));
    }
    if raw == "47" || lower.contains("specifiedcurrencynotborrowedbyuser") {
        return Some(("47", "SPECIFIED_CURRENCY_NOT_BORROWED_BY_USER"));
    }
    if raw == "26" || lower.contains("reserveinactive") {
        return Some(("26", "RESERVE_INACTIVE"));
    }
    if raw == "27" || lower.contains("reservefrozen") {
        return Some(("27", "RESERVE_FROZEN"));
    }
    if raw == "29" || lower.contains("reservepaused") {
        return Some(("29", "RESERVE_PAUSED"));
    }
    if raw == "50" || lower.contains("priceoraclesentinelcheckfailed") {
        return Some(("50", "PRICE_ORACLE_SENTINEL_CHECK_FAILED"));
    }
    None
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_reserve(
        addr: Address,
        symbol: &str,
        decimals: u8,
        price_usd: f64,
        bonus_bps: u64,
        protocol_fee_bps: u64,
    ) -> ReserveInfo {
        ReserveInfo {
            address: addr,
            symbol: symbol.to_string(),
            decimals,
            liquidation_threshold_bps: 8250,
            liquidation_bonus_bps: bonus_bps,
            liquidation_protocol_fee_bps: protocol_fee_bps,
            usage_as_collateral_enabled: true,
            is_active: true,
            is_frozen: false,
            price_base: U256::from((price_usd * 1e8) as u128),
            price_usd,
        }
    }

    #[test]
    fn close_factor_50_vs_100_and_profit_math() {
        let weth = address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1");
        let usdc = address!("af88d065e77c8cC2239327C5EDb3A432268e5831");
        let user = address!("1111111111111111111111111111111111111111");

        let positions = vec![
            UserReservePosition {
                reserve: make_reserve(weth, "WETH", 18, 3000.0, 10_500, 1_000), // 5% bonus, 10% protocol fee
                collateral_usd: 15_000.0,
                debt_balance_raw: U256::ZERO,
                debt_usd: 0.0,
                usage_as_collateral_enabled: true,
            },
            UserReservePosition {
                reserve: make_reserve(usdc, "USDC", 6, 1.0, 10_500, 1_000),
                collateral_usd: 0.0,
                debt_balance_raw: U256::from(10_000_000_000u128), // $10,000 USDC
                debt_usd: 10_000.0,
                usage_as_collateral_enabled: false,
            },
        ];

        // Case 1: HF = 0.98 -> 50% close factor -> $5,000 debt covered
        let candidate_50 = LiquidationCandidate {
            user,
            health_factor: 0.98,
            total_collateral_usd: 15_000.0,
            total_debt_usd: 10_000.0,
        };
        let eval = evaluate_best_liquidation(&candidate_50, &positions, 0.50, 5, 30, 1.0).unwrap();
        assert_eq!(eval.close_factor_pct, 50.0);
        assert!((eval.debt_to_cover_usd - 5_000.0).abs() < 1e-6);
        assert!((eval.gross_bonus_usd - 250.0).abs() < 1e-6); // 5% of 5000 = 250
        assert!((eval.protocol_fee_usd - 25.0).abs() < 1e-6); // 10% of 250 = 25
        assert!(eval.is_profitable);
        assert!(eval.net_profit_usd > 200.0);

        // Case 2: HF = 0.92 -> 100% close factor -> $10,000 debt covered
        let candidate_100 = LiquidationCandidate {
            user,
            health_factor: 0.92,
            total_collateral_usd: 15_000.0,
            total_debt_usd: 10_000.0,
        };
        let eval_100 =
            evaluate_best_liquidation(&candidate_100, &positions, 0.50, 5, 30, 1.0).unwrap();
        assert_eq!(eval_100.close_factor_pct, 100.0);
        assert!((eval_100.debt_to_cover_usd - 10_000.0).abs() < 1e-6);
        assert!((eval_100.gross_bonus_usd - 500.0).abs() < 1e-6);
    }

    #[test]
    fn clamps_debt_to_available_collateral_with_bonus() {
        let weth = address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1");
        let usdc = address!("af88d065e77c8cC2239327C5EDb3A432268e5831");
        let user = address!("2222222222222222222222222222222222222222");

        // Borrower has only $1,050 of WETH collateral vs $10,000 USDC debt
        let positions = vec![
            UserReservePosition {
                reserve: make_reserve(weth, "WETH", 18, 3000.0, 10_500, 1_000),
                collateral_usd: 1_050.0,
                debt_balance_raw: U256::ZERO,
                debt_usd: 0.0,
                usage_as_collateral_enabled: true,
            },
            UserReservePosition {
                reserve: make_reserve(usdc, "USDC", 6, 1.0, 10_500, 1_000),
                collateral_usd: 0.0,
                debt_balance_raw: U256::from(10_000_000_000u128),
                debt_usd: 10_000.0,
                usage_as_collateral_enabled: false,
            },
        ];

        let candidate = LiquidationCandidate {
            user,
            health_factor: 0.90,
            total_collateral_usd: 1_050.0,
            total_debt_usd: 10_000.0,
        };
        let eval = evaluate_best_liquidation(&candidate, &positions, 50.0, 5, 30, 10.0).unwrap();
        // Max debt coverable = 1050 / 1.05 = 1000
        assert!((eval.debt_to_cover_usd - 1_000.0).abs() < 1e-6);
        // Gross bonus = $50, minus protocol fee $5 and gas $50 -> Unprofitable
        assert!(!eval.is_profitable);
        assert!(eval.net_profit_usd < 0.0);
    }

    #[test]
    fn classifies_aave_and_erc20_revert_reasons() {
        assert_eq!(
            classify_revert_message("45"),
            DryRunVerification::RevertedAaveError {
                code: "45".to_string(),
                description: "HEALTH_FACTOR_NOT_BELOW_THRESHOLD (HF >= 1.0 on-chain)".to_string(),
            }
        );

        assert!(matches!(
            classify_revert_message("ERC20: transfer amount exceeds balance"),
            DryRunVerification::PassedAaveChecksReachedTokenTransfer { .. }
        ));
    }
}
