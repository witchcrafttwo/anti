use std::{collections::HashMap, str::FromStr, time::Duration};

use alloy::{
    primitives::{Address, Bytes, U256},
    providers::{DynProvider, Provider},
    rpc::types::{Filter, Log},
    sol_types::{SolCall, SolEvent},
};
use anyhow::{Context, Result};
use serde::Deserialize;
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

#[derive(Debug, Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct UsersData {
    users: Vec<SubgraphIdNode>,
}

#[derive(Debug, Deserialize)]
struct BorrowsData {
    borrows: Vec<SubgraphBorrowNode>,
}

#[derive(Debug, Deserialize)]
struct SubgraphBorrowNode {
    user: SubgraphIdNode,
}

#[derive(Debug, Deserialize)]
struct SubgraphIdNode {
    id: String,
}

/// Seeds active borrower addresses from an optional Aave V3 Subgraph GraphQL endpoint.
pub async fn seed_borrowers_from_subgraph(
    config: &BotConfig,
    state: &mut BotState,
) -> Result<usize> {
    let Some(ref subgraph_url) = config.subgraph_url else {
        return Ok(0);
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("Failed to initialize HTTP client for Subgraph query")?;

    let limit = config.subgraph_max_users.max(1);
    let users_query = format!(
        "{{ users(first: {limit}, orderBy: id, orderDirection: asc, where: {{ borrowedReservesCount_gt: 0 }}) {{ id }} }}"
    );

    let mut seeded = 0usize;
    match post_subgraph_query::<UsersData>(&client, subgraph_url, &users_query).await {
        Ok(data) => {
            for node in data.users {
                if let Ok(addr) = Address::from_str(node.id.trim()) {
                    if state.register_borrower(addr, false) {
                        seeded += 1;
                    }
                }
            }
            if seeded > 0 {
                info!(
                    seeded,
                    total_tracked = state.borrowers.len(),
                    subgraph = ?config.redacted_subgraph_url(),
                    "Seeded active borrowers from Aave V3 Subgraph (users query)"
                );
                return Ok(seeded);
            }
            warn!(
                subgraph = ?config.redacted_subgraph_url(),
                "Subgraph users query returned 0 active borrowers; trying borrows fallback query"
            );
        }
        Err(err) => {
            warn!(
                subgraph = ?config.redacted_subgraph_url(),
                error = %err,
                "Subgraph users query failed; trying borrows fallback query"
            );
        }
    }

    let borrows_query = format!(
        "{{ borrows(first: {limit}, orderBy: timestamp, orderDirection: desc) {{ user {{ id }} }} }}"
    );
    let data = post_subgraph_query::<BorrowsData>(&client, subgraph_url, &borrows_query).await?;
    for node in data.borrows {
        if let Ok(addr) = Address::from_str(node.user.id.trim()) {
            if state.register_borrower(addr, false) {
                seeded += 1;
            }
        }
    }

    info!(
        seeded,
        total_tracked = state.borrowers.len(),
        subgraph = ?config.redacted_subgraph_url(),
        "Seeded candidate borrowers from Aave V3 Subgraph (borrows query)"
    );
    Ok(seeded)
}

async fn post_subgraph_query<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    query: &str,
) -> Result<T> {
    let resp = client
        .post(url)
        .json(&serde_json::json!({ "query": query }))
        .send()
        .await
        .context("Subgraph HTTP POST failed")?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Subgraph HTTP error {status}: {body}");
    }

    let parsed: GraphQlResponse<T> = resp
        .json()
        .await
        .context("Failed to parse Subgraph JSON response")?;

    if let Some(errors) = parsed.errors {
        if !errors.is_empty() {
            let msgs: Vec<String> = errors.into_iter().map(|e| e.message).collect();
            anyhow::bail!("Subgraph GraphQL error(s): {}", msgs.join("; "));
        }
    }

    parsed
        .data
        .context("Subgraph response missing both 'data' and 'errors'")
}

/// Backfills recent Aave V3 Pool events from newest blocks backwards in adaptive chunks.
/// Logs all RPC errors as WARN, paces requests for free-tier RPCs, and handles rate limits.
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
    let start_block = if state.borrowers.len() < 5 {
        info!(
            cached_borrowers = state.borrowers.len(),
            from_block = window_start,
            to_block = head_block,
            "Borrowers cache has fewer than 5 addresses; scanning full BACKFILL_BLOCKS window"
        );
        window_start
    } else if state.last_synced_block > window_start {
        state.last_synced_block.saturating_sub(100)
    } else {
        window_start
    };

    if start_block >= head_block {
        return Ok(0);
    }

    let mut chunk_size = config.log_chunk_size.max(1);
    info!(
        from_block = start_block,
        to_block = head_block,
        total_blocks = head_block.saturating_sub(start_block) + 1,
        chunk_size,
        delay_ms = config.backfill_delay_ms,
        "Backfilling recent Aave V3 Pool events (Borrow/Repay/Withdraw/Supply/LiquidationCall)..."
    );

    let event_sigs = vec![
        IPool::Borrow::SIGNATURE_HASH,
        IPool::Repay::SIGNATURE_HASH,
        IPool::Withdraw::SIGNATURE_HASH,
        IPool::Supply::SIGNATURE_HASH,
        IPool::LiquidationCall::SIGNATURE_HASH,
    ];

    let mut discovered = 0usize;
    let mut total_logs = 0usize;
    let mut succeeded_chunks = 0usize;
    let mut failed_chunks = 0usize;
    let mut rate_limit_retries = 0u8;
    let mut end_cursor = head_block;

    while end_cursor >= start_block {
        let from_block = end_cursor.saturating_sub(chunk_size - 1).max(start_block);
        let filter = Filter::new()
            .address(contracts.pool)
            .event_signature(event_sigs.clone())
            .from_block(from_block)
            .to_block(end_cursor);

        match provider.get_logs(&filter).await {
            Ok(logs) => {
                rate_limit_retries = 0;
                succeeded_chunks += 1;
                total_logs += logs.len();

                for log in &logs {
                    match extract_pool_log_users(log) {
                        Ok(addrs) => {
                            for addr in addrs {
                                if state.register_borrower(addr, false) {
                                    discovered += 1;
                                }
                            }
                        }
                        Err(err) => {
                            warn!(
                                block = ?log.block_number,
                                tx = ?log.transaction_hash,
                                topic0 = ?log.topic0(),
                                error = %err,
                                "Failed to decode Aave Pool log during backfill"
                            );
                        }
                    }
                }

                if succeeded_chunks % 10 == 0 {
                    info!(
                        scanned_blocks = head_block.saturating_sub(from_block) + 1,
                        remaining_blocks = from_block.saturating_sub(start_block),
                        total_logs,
                        candidates_found = discovered,
                        current_chunk_size = chunk_size,
                        "Backfill progress"
                    );
                }

                if from_block == start_block {
                    break;
                }
                end_cursor = from_block - 1;

                if config.backfill_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(config.backfill_delay_ms)).await;
                }
            }
            Err(err) => {
                let err_str = err.to_string();
                warn!(
                    from_block,
                    to_block = end_cursor,
                    chunk_size,
                    error = %err_str,
                    "eth_getLogs failed during backfill"
                );

                if is_rate_limit_error(&err_str) && rate_limit_retries < 3 {
                    rate_limit_retries += 1;
                    warn!(
                        attempt = rate_limit_retries,
                        "Rate limit detected on eth_getLogs; backing off 500ms before retry"
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }

                rate_limit_retries = 0;
                if chunk_size > 1 {
                    let next_chunk = (chunk_size / 2).max(1);
                    warn!(
                        old_chunk = chunk_size,
                        new_chunk = next_chunk,
                        "Shrinking eth_getLogs chunk size and retrying"
                    );
                    chunk_size = next_chunk;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else {
                    failed_chunks += 1;
                    warn!(
                        block = end_cursor,
                        "Skipping single block after eth_getLogs failure at chunk_size=1"
                    );
                    if from_block == start_block {
                        break;
                    }
                    end_cursor = from_block - 1;
                }
            }
        }
    }

    if succeeded_chunks > 0 {
        state.last_synced_block = head_block;
    } else {
        warn!(
            failed_chunks,
            "All eth_getLogs backfill chunks failed; keeping previous last_synced_block"
        );
    }

    info!(
        newly_discovered = discovered,
        total_tracked = state.borrowers.len(),
        total_logs,
        succeeded_chunks,
        failed_chunks,
        "Borrower backfill completed"
    );

    Ok(discovered)
}

fn is_rate_limit_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("compute units")
        || lower.contains("quota")
}

fn extract_pool_log_users(log: &Log) -> Result<Vec<Address>> {
    let Some(topic0) = log.topic0() else {
        return Ok(Vec::new());
    };

    let mut users = Vec::new();
    if *topic0 == IPool::Borrow::SIGNATURE_HASH {
        let decoded = log.log_decode::<IPool::Borrow>()?;
        users.push(decoded.inner.onBehalfOf);
        if decoded.inner.user != decoded.inner.onBehalfOf {
            users.push(decoded.inner.user);
        }
    } else if *topic0 == IPool::Repay::SIGNATURE_HASH {
        let decoded = log.log_decode::<IPool::Repay>()?;
        users.push(decoded.inner.user);
    } else if *topic0 == IPool::Withdraw::SIGNATURE_HASH {
        let decoded = log.log_decode::<IPool::Withdraw>()?;
        users.push(decoded.inner.user);
    } else if *topic0 == IPool::Supply::SIGNATURE_HASH {
        let decoded = log.log_decode::<IPool::Supply>()?;
        users.push(decoded.inner.onBehalfOf);
    } else if *topic0 == IPool::LiquidationCall::SIGNATURE_HASH {
        let decoded = log.log_decode::<IPool::LiquidationCall>()?;
        users.push(decoded.inner.user);
    }

    Ok(users)
}

/// Builds the real-time WebSocket filter for Aave V3 Pool events affecting borrower HF.
pub fn build_pool_event_filter(pool: Address) -> Filter {
    Filter::new().address(pool).event_signature(vec![
        IPool::Borrow::SIGNATURE_HASH,
        IPool::Repay::SIGNATURE_HASH,
        IPool::Withdraw::SIGNATURE_HASH,
        IPool::Supply::SIGNATURE_HASH,
        IPool::LiquidationCall::SIGNATURE_HASH,
    ])
}

/// Processes a single incoming Aave V3 Pool log and updates borrower tracking state.
pub fn handle_pool_log(log: &Log, state: &mut BotState) {
    let Some(topic0) = log.topic0() else {
        return;
    };

    if *topic0 == IPool::Borrow::SIGNATURE_HASH {
        match log.log_decode::<IPool::Borrow>() {
            Ok(decoded) => {
                let borrower = decoded.inner.onBehalfOf;
                let is_new = state.register_borrower(borrower, false);
                debug!(
                    %borrower,
                    reserve = %decoded.inner.reserve,
                    is_new,
                    "Pool Borrow event detected"
                );
            }
            Err(err) => {
                warn!(tx = ?log.transaction_hash, error = %err, "Failed to decode Borrow log");
            }
        }
    } else if *topic0 == IPool::Repay::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Repay>() {
            state.mark_borrower_dirty_if_tracked(decoded.inner.user);
        }
    } else if *topic0 == IPool::Withdraw::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Withdraw>() {
            state.mark_borrower_dirty_if_tracked(decoded.inner.user);
        }
    } else if *topic0 == IPool::Supply::SIGNATURE_HASH {
        if let Ok(decoded) = log.log_decode::<IPool::Supply>() {
            state.mark_borrower_dirty_if_tracked(decoded.inner.onBehalfOf);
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
