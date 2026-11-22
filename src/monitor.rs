use std::collections::HashMap;

use alloy::{
    primitives::{Address, Bytes, U256},
    providers::{DynProvider, Provider},
    rpc::types::{Filter, Log},
    sol_types::{SolCall, SolEvent},
};
use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use crate::{
    config::BotConfig,
    contracts::{
        IAaveOracle, IMulticall3, IPool, IPoolAddressesProvider, IPoolDataProvider,
        ResolvedContracts,
    },
    state::{base_to_usd, u256_to_f64, BotState, ReserveInfo},
};

/// Resolves Pool, Oracle, and PoolDataProvider contracts from Aave V3 PoolAddressesProvider.
pub async fn resolve_protocol_contracts(
    provider: &DynProvider,
    config: &BotConfig,
) -> Result<ResolvedContracts> {
    let provider_contract =
        IPoolAddressesProvider::new(config.addresses.pool_addresses_provider, provider);

    let pool = provider_contract
        .getPool()
        .call()
        .await
        .context("Failed to call PoolAddressesProvider.getPool()")?;
    let oracle = provider_contract
        .getPriceOracle()
        .call()
        .await
        .context("Failed to call PoolAddressesProvider.getPriceOracle()")?;
    let data_provider = provider_contract
        .getPoolDataProvider()
        .call()
        .await
        .context("Failed to call PoolAddressesProvider.getPoolDataProvider()")?;

    let oracle_contract = IAaveOracle::new(oracle, provider);
    let base_currency_unit = oracle_contract
        .BASE_CURRENCY_UNIT()
        .call()
        .await
        .context("Failed to call AaveOracle.BASE_CURRENCY_UNIT()")?;

    Ok(ResolvedContracts {
        pool_addresses_provider: config.addresses.pool_addresses_provider,
        pool,
        oracle,
        data_provider,
        multicall3: config.addresses.multicall3,
        weth: config.addresses.weth,
        base_currency_unit,
    })
}

/// Loads all reserve configurations, liquidation protocol fees, and oracle prices.
pub async fn load_reserves_and_prices(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    state: &mut BotState,
) -> Result<()> {
    let data_provider = IPoolDataProvider::new(contracts.data_provider, provider);
    let tokens = data_provider
        .getAllReservesTokens()
        .call()
        .await
        .context("Failed to call PoolDataProvider.getAllReservesTokens()")?;

    if tokens.is_empty() {
        anyhow::bail!("PoolDataProvider.getAllReservesTokens() returned empty reserve list");
    }

    let multicall = IMulticall3::new(contracts.multicall3, provider);
    let mut calls = Vec::with_capacity(tokens.len() * 2);

    for token in &tokens {
        calls.push(IMulticall3::Call3 {
            target: contracts.data_provider,
            allowFailure: true,
            callData: Bytes::from(
                IPoolDataProvider::getReserveConfigurationDataCall {
                    asset: token.tokenAddress,
                }
                .abi_encode(),
            ),
        });
        calls.push(IMulticall3::Call3 {
            target: contracts.data_provider,
            allowFailure: true,
            callData: Bytes::from(
                IPoolDataProvider::getLiquidationProtocolFeeCall {
                    asset: token.tokenAddress,
                }
                .abi_encode(),
            ),
        });
    }

    let results = multicall
        .aggregate3(calls)
        .call()
        .await
        .context("Multicall3 failed while loading reserve configurations")?;

    let asset_addresses: Vec<Address> = tokens.iter().map(|t| t.tokenAddress).collect();
    let oracle_contract = IAaveOracle::new(contracts.oracle, provider);
    let prices = oracle_contract
        .getAssetsPrices(asset_addresses.clone())
        .call()
        .await
        .context("Failed to fetch initial prices from AaveOracle")?;

    let mut reserves = HashMap::with_capacity(tokens.len());
    let mut reserve_order = Vec::with_capacity(tokens.len());

    for (idx, token) in tokens.iter().enumerate() {
        let cfg_res = &results[idx * 2];
        let fee_res = &results[idx * 2 + 1];

        if !cfg_res.success {
            warn!(symbol = %token.symbol, asset = %token.tokenAddress, "Skipping reserve: getReserveConfigurationData failed");
            continue;
        }

        let cfg = IPoolDataProvider::getReserveConfigurationDataCall::abi_decode_returns(
            &cfg_res.returnData,
        )
        .with_context(|| format!("Failed to decode ReserveConfigurationData for {}", token.symbol))?;

        let protocol_fee_bps = if fee_res.success {
            IPoolDataProvider::getLiquidationProtocolFeeCall::abi_decode_returns(
                &fee_res.returnData,
            )
            .map(|v| v.to::<u64>())
            .unwrap_or(0)
        } else {
            0
        };

        let price_base = prices.get(idx).copied().unwrap_or(U256::ZERO);
        let price_usd = base_to_usd(price_base, state.base_currency_unit_f64);

        let info = ReserveInfo {
            address: token.tokenAddress,
            symbol: token.symbol.clone(),
            decimals: cfg.decimals.to::<u64>().min(255) as u8,
            liquidation_threshold_bps: cfg.liquidationThreshold.to::<u64>(),
            liquidation_bonus_bps: cfg.liquidationBonus.to::<u64>(),
            liquidation_protocol_fee_bps: protocol_fee_bps,
            usage_as_collateral_enabled: cfg.usageAsCollateralEnabled,
            is_active: cfg.isActive,
            is_frozen: cfg.isFrozen,
            price_base,
            price_usd,
        };

        if token.tokenAddress == contracts.weth && price_usd > 0.0 {
            state.eth_price_usd = price_usd;
        }

        reserve_order.push(token.tokenAddress);
        reserves.insert(token.tokenAddress, info);
    }

    // Fallback: if WETH wasn't in the reserves list, query oracle directly
    if state.eth_price_usd <= 0.0 {
        if let Ok(weth_price) = oracle_contract.getAssetPrice(contracts.weth).call().await {
            state.eth_price_usd = base_to_usd(weth_price, state.base_currency_unit_f64);
        }
    }

    state.reserves = reserves;
    state.reserve_order = reserve_order;

    info!(
        reserve_count = state.reserves.len(),
        eth_price_usd = format!("{:.2}", state.eth_price_usd),
        "Loaded Aave V3 reserve configurations and oracle prices"
    );

    Ok(())
}

/// Refreshes all reserve oracle prices in a single RPC call.
pub async fn refresh_oracle_prices(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    state: &mut BotState,
) -> Result<()> {
    if state.reserve_order.is_empty() {
        return Ok(());
    }

    let oracle_contract = IAaveOracle::new(contracts.oracle, provider);
    let prices = oracle_contract
        .getAssetsPrices(state.reserve_order.clone())
        .call()
        .await
        .context("Failed to refresh oracle prices")?;

    for (addr, price_base) in state.reserve_order.iter().zip(prices.into_iter()) {
        let price_usd = base_to_usd(price_base, state.base_currency_unit_f64);
        if let Some(reserve) = state.reserves.get_mut(addr) {
            reserve.price_base = price_base;
            reserve.price_usd = price_usd;
        }
        if *addr == contracts.weth && price_usd > 0.0 {
            state.eth_price_usd = price_usd;
        }
    }

    Ok(())
}

/// Backfills recent `Borrow` events from Aave V3 Pool in safe block chunks.
/// Automatically halves chunk size if an RPC rejects wide log ranges (e.g. free-tier limits).
pub async fn backfill_borrowers(
    provider: &DynProvider,
    contracts: &ResolvedContracts,
    config: &BotConfig,
    state: &mut BotState,
) -> Result<usize> {
    let head_block = provider
        .get_block_number()
        .await
        .context("Failed to query latest block number for backfill")?;

    if let Ok(Some(block)) = provider.get_block_by_number(head_block.into()).await {
        if let Some(base_fee) = block.header.base_fee_per_gas {
            state.latest_base_fee_wei = base_fee as u128;
        }
    }
    state.latest_block_number = head_block;

    if config.backfill_blocks == 0 {
        state.last_synced_block = head_block;
        return Ok(0);
    }

    let window_start = head_block.saturating_sub(config.backfill_blocks);
    // If disk cache already synced past window_start, resume from last_synced_block (with 100 block overlap)
    let start_block = if state.last_synced_block > window_start {
        state.last_synced_block.saturating_sub(100)
    } else {
        window_start
    };

    if start_block >= head_block {
        return Ok(0);
    }

    info!(
        from_block = start_block,
        to_block = head_block,
        chunk_size = config.log_chunk_size,
        "Backfilling historical Aave V3 Borrow events..."
    );

    let mut discovered = 0usize;
    let mut cursor = start_block;
    let mut chunk_size = config.log_chunk_size.max(10);

    while cursor <= head_block {
        let to_block = cursor.saturating_add(chunk_size - 1).min(head_block);
        let filter = Filter::new()
            .address(contracts.pool)
            .event_signature(IPool::Borrow::SIGNATURE_HASH)
            .from_block(cursor)
            .to_block(to_block);

        match provider.get_logs(&filter).await {
            Ok(logs) => {
                for log in logs {
                    if let Ok(decoded) = log.log_decode::<IPool::Borrow>() {
                        if state.register_borrower(decoded.inner.onBehalfOf, false) {
                            discovered += 1;
                        }
                    }
                }
                cursor = to_block.saturating_add(1);
            }
            Err(err) => {
                if chunk_size > 10 {
                    let next_chunk = (chunk_size / 2).max(10);
                    warn!(
                        from_block = cursor,
                        to_block = to_block,
                        old_chunk = chunk_size,
                        new_chunk = next_chunk,
                        error = %err,
                        "eth_getLogs rejected chunk; shrinking chunk size and retrying"
                    );
                    chunk_size = next_chunk;
                } else {
                    warn!(
                        from_block = cursor,
                        to_block = to_block,
                        error = %err,
                        "eth_getLogs failed even at minimum chunk size; skipping chunk"
                    );
                    cursor = to_block.saturating_add(1);
                }
            }
        }
    }

    state.last_synced_block = head_block;
    info!(
        newly_discovered = discovered,
        total_tracked = state.borrowers.len(),
        "Borrower backfill completed"
    );

    Ok(discovered)
}

/// Builds the real-time WebSocket filter for Aave V3 Pool events affecting borrower HF.
pub fn build_pool_event_filter(pool: Address) -> Filter {
    Filter::new().address(pool).event_signature(vec![
        IPool::Borrow::SIGNATURE_HASH,
        IPool::Repay::SIGNATURE_HASH,
        IPool::Withdraw::SIGNATURE_HASH,
        IPool::LiquidationCall::SIGNATURE_HASH,
    ])
}

/// Processes a single incoming Aave V3 Pool log and updates borrower tracking state.
pub fn handle_pool_log(log: &Log, state: &mut BotState) {
    let Some(topic0) = log.topic0() else {
        return;
    };

    if *topic0 == IPool::Borrow::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Borrow>() {
            let borrower = decoded.inner.onBehalfOf;
            let is_new = state.register_borrower(borrower, false);
            debug!(
                %borrower,
                reserve = %decoded.inner.reserve,
                is_new,
                "Pool Borrow event detected"
            );
        }
    } else if *topic0 == IPool::Repay::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Repay>() {
            state.mark_borrower_dirty_if_tracked(decoded.inner.user);
        }
    } else if *topic0 == IPool::Withdraw::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Withdraw>() {
            state.mark_borrower_dirty_if_tracked(decoded.inner.user);
        }
    } else if *topic0 == IPool::LiquidationCall::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::LiquidationCall>() {
            let ev = &decoded.inner;
            info!(
                borrower = %ev.user,
                liquidator = %ev.liquidator,
                collateral = %ev.collateralAsset,
                debt = %ev.debtAsset,
                debt_covered = %u256_to_f64(ev.debtToCover),
                "Observed on-chain Aave V3 LiquidationCall event"
            );
            state.mark_borrower_dirty_if_tracked(ev.user);
        }
    }
}
