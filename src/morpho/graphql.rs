use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy::primitives::{Address, FixedBytes, U256};
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::config::MorphoBotConfig;

#[derive(Debug, Clone)]
pub struct MorphoMarketMeta {
    pub market_id: FixedBytes<32>,
    pub morpho_address: Address,
    pub oracle_address: Address,
    pub lltv_wad: U256,
    pub loan_address: Address,
    pub loan_symbol: String,
    pub loan_decimals: u8,
    pub loan_price_usd: f64,
    pub coll_address: Address,
    pub coll_symbol: String,
    pub coll_decimals: u8,
    pub coll_price_usd: f64,
    pub dex_loan_per_coll: Option<f64>,
    pub dex_route_missing: bool,
}

impl MorphoMarketMeta {
    pub fn pair_symbol(&self) -> String {
        format!("{}/{}", self.coll_symbol, self.loan_symbol)
    }

    pub fn lltv_f64(&self) -> f64 {
        u256_to_f64(self.lltv_wad) / 1e18
    }
}

#[derive(Debug, Clone)]
pub struct MorphoSeededPosition {
    pub market_id: FixedBytes<32>,
    pub user: Address,
    pub initial_hf: f64,
    pub est_bonus_usd: f64,
    pub is_spot_underwater: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecentChainLiquidation {
    pub timestamp_unix: u64,
    pub tx_hash: String,
    pub pair_symbol: String,
    pub liquidator: String,
    pub repaid_usd: f64,
    pub seized_usd: f64,
    pub est_bonus_usd: f64,
}

#[derive(Debug, Clone)]
pub struct MorphoGraphqlRefresh {
    pub markets: HashMap<FixedBytes<32>, MorphoMarketMeta>,
    pub positions: Vec<MorphoSeededPosition>,
    pub native_price_usd: Option<f64>,
    pub chain_24h_liquidations: Option<u64>,
    pub recent_chain_liquidations: Option<Vec<RecentChainLiquidation>>,
}

#[derive(Debug, Deserialize)]
struct GqlEnvelope<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Debug, Deserialize)]
struct GqlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct PositionsData {
    #[serde(rename = "marketPositions")]
    market_positions: PositionsPage,
}

#[derive(Debug, Deserialize)]
struct PositionsPage {
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
    items: Vec<GqlPositionItem>,
}

#[derive(Debug, Deserialize)]
struct PageInfo {
    #[serde(rename = "countTotal")]
    count_total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GqlPositionItem {
    #[serde(rename = "healthFactor")]
    health_factor: Option<f64>,
    user: Option<GqlAddress>,
    state: Option<GqlPositionState>,
    market: Option<GqlMarket>,
}

#[derive(Debug, Deserialize)]
struct GqlAddress {
    address: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlPositionState {
    #[serde(rename = "borrowAssetsUsd")]
    borrow_assets_usd: Option<f64>,
    #[serde(rename = "collateralUsd")]
    collateral_usd: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct GqlMarketWarning {
    #[serde(rename = "type")]
    warning_type: Option<String>,
    level: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlMarket {
    #[serde(rename = "marketId")]
    market_id: Option<String>,
    lltv: Option<serde_json::Value>,
    oracle: Option<GqlAddress>,
    #[serde(rename = "morphoBlue")]
    morpho_blue: Option<GqlAddress>,
    #[serde(rename = "loanAsset")]
    loan_asset: Option<GqlAsset>,
    #[serde(rename = "collateralAsset")]
    collateral_asset: Option<GqlAsset>,
    #[serde(default)]
    warnings: Vec<GqlMarketWarning>,
}

#[derive(Debug, Deserialize)]
struct GqlAsset {
    symbol: Option<String>,
    address: Option<String>,
    decimals: Option<u8>,
    price: Option<GqlPrice>,
}

#[derive(Debug, Deserialize)]
struct GqlPrice {
    usd: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct TransactionsData {
    #[serde(rename = "marketTransactions")]
    market_transactions: TransactionsPage,
}

#[derive(Debug, Deserialize)]
struct TransactionsPage {
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
    items: Vec<GqlTxItem>,
}

#[derive(Debug, Deserialize)]
struct GqlTxItem {
    #[serde(rename = "txHash")]
    tx_hash: Option<String>,
    timestamp: Option<u64>,
    market: Option<GqlTxMarket>,
    data: Option<GqlTxLiqData>,
}

#[derive(Debug, Deserialize)]
struct GqlTxMarket {
    #[serde(rename = "loanAsset")]
    loan_asset: Option<GqlAsset>,
    #[serde(rename = "collateralAsset")]
    collateral_asset: Option<GqlAsset>,
}

#[derive(Debug, Deserialize)]
struct GqlTxLiqData {
    liquidator: Option<String>,
    #[serde(rename = "repaidAssets")]
    repaid_assets: Option<serde_json::Value>,
    #[serde(rename = "seizedAssets")]
    seized_assets: Option<serde_json::Value>,
}

pub fn build_graphql_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("morpho-liq-bot/0.1")
        .build()
        .context("Failed to initialize Morpho GraphQL HTTP client")
}

/// Fetches Morpho Blue risky positions (ordered by HF ascending) plus the 24h chain-wide
/// real liquidation feed from `blue-api.morpho.org/graphql`.
pub async fn fetch_morpho_graphql(
    client: &Client,
    config: &MorphoBotConfig,
) -> Result<MorphoGraphqlRefresh> {
    let (markets, positions, native_price_usd) = fetch_seeded_positions(client, config).await?;

    let (chain_24h_liquidations, recent_chain_liquidations) =
        match fetch_recent_liquidations(client, config).await {
            Ok((count, list)) => (Some(count), Some(list)),
            Err(err) => {
                warn!(error = %err, "Morpho 24h liquidation feed fetch failed (non-fatal)");
                (None, None)
            }
        };

    Ok(MorphoGraphqlRefresh {
        markets,
        positions,
        native_price_usd,
        chain_24h_liquidations,
        recent_chain_liquidations,
    })
}

async fn fetch_seeded_positions(
    client: &Client,
    config: &MorphoBotConfig,
) -> Result<(
    HashMap<FixedBytes<32>, MorphoMarketMeta>,
    Vec<MorphoSeededPosition>,
    Option<f64>,
)> {
    const QUERY: &str = r#"
query($cid: Int!, $hfMin: Float!, $hfMax: Float!, $skip: Int!) {
  marketPositions(
    first: 500
    skip: $skip
    where: {
      chainId_in: [$cid]
      healthFactor_gte: $hfMin
      healthFactor_lte: $hfMax
      borrowShares_gte: 1
    }
    orderBy: HealthFactor
    orderDirection: Asc
  ) {
    pageInfo { count countTotal }
    items {
      healthFactor
      user { address }
      state { borrowAssetsUsd collateralUsd }
      market {
        marketId
        lltv
        oracle { address }
        morphoBlue { address }
        loanAsset { symbol address decimals price { usd } }
        collateralAsset { symbol address decimals price { usd } }
        warnings { type level }
      }
    }
  }
}
"#;

    let mut markets: HashMap<FixedBytes<32>, MorphoMarketMeta> = HashMap::new();
    let mut positions: Vec<MorphoSeededPosition> = Vec::new();
    let mut seen: HashSet<(FixedBytes<32>, Address)> = HashSet::new();
    let mut native_price_usd: Option<f64> = None;
    let mut skipped_zombies = 0usize;

    let mut skip = 0usize;
    let chain_id = config.chain.chain_id();

    while skip < config.max_seed_fetch {
        let body = serde_json::json!({
            "query": QUERY,
            "variables": {
                "cid": chain_id,
                "hfMin": config.seed_hf_min,
                "hfMax": config.seed_hf_max,
                "skip": skip,
            }
        });

        let env: GqlEnvelope<PositionsData> = client
            .post(&config.graphql_url)
            .json(&body)
            .send()
            .await
            .context("Failed to send Morpho GraphQL positions request")?
            .error_for_status()
            .context("Morpho GraphQL positions HTTP error")?
            .json()
            .await
            .context("Failed to decode Morpho GraphQL positions JSON")?;

        if !env.errors.is_empty() {
            let msgs: Vec<&str> = env.errors.iter().map(|e| e.message.as_str()).collect();
            return Err(anyhow!("Morpho GraphQL returned errors: {}", msgs.join("; ")));
        }

        let page = env
            .data
            .ok_or_else(|| anyhow!("Morpho GraphQL response missing 'data'"))?
            .market_positions;

        let batch_len = page.items.len();
        let total_avail = page.page_info.count_total.unwrap_or(0) as usize;

        for item in page.items {
            let Some(hf) = item.health_factor.filter(|v| v.is_finite() && *v > 0.0) else {
                continue;
            };
            let Some(user_str) = item.user.and_then(|u| u.address) else {
                continue;
            };
            let Ok(user) = user_str.parse::<Address>() else {
                continue;
            };

            let state = match item.state {
                Some(s) => s,
                None => continue,
            };
            let borrow_usd = state.borrow_assets_usd.unwrap_or(0.0);
            let coll_usd = state.collateral_usd.unwrap_or(0.0);

            let Some(mkt) = item.market else {
                continue;
            };

            // Extract native asset price even from small positions if not yet captured
            if native_price_usd.is_none() {
                for asset_opt in [&mkt.loan_asset, &mkt.collateral_asset] {
                    if let Some(a) = asset_opt {
                        if let (Some(sym), Some(px)) = (
                            a.symbol.as_deref(),
                            a.price.as_ref().and_then(|p| p.usd),
                        ) {
                            if config.chain.is_native_asset_symbol(sym) && px > 0.0 {
                                native_price_usd = Some(px);
                                break;
                            }
                        }
                    }
                }
            }

            if borrow_usd < config.min_debt_usd || coll_usd < config.min_debt_usd {
                continue;
            }
            if is_zombie_market(&mkt.warnings) {
                skipped_zombies += 1;
                continue;
            }

            let Some(mkt_id_str) = mkt.market_id else {
                continue;
            };
            let Ok(market_id) = mkt_id_str.parse::<FixedBytes<32>>() else {
                continue;
            };
            let Some(oracle_str) = mkt.oracle.and_then(|o| o.address) else {
                continue;
            };
            let Ok(oracle_address) = oracle_str.parse::<Address>() else {
                continue;
            };
            if oracle_address.is_zero() {
                continue;
            }
            let morpho_address = mkt
                .morpho_blue
                .and_then(|mb| mb.address)
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or_else(|| config.chain.default_morpho_address());

            let Some(lltv_wad) = mkt.lltv.as_ref().and_then(value_to_u256) else {
                continue;
            };
            if lltv_wad.is_zero() {
                continue;
            }

            let Some(loan) = mkt.loan_asset else {
                continue;
            };
            let Some(coll) = mkt.collateral_asset else {
                continue;
            };
            let loan_price_usd = loan.price.as_ref().and_then(|p| p.usd).unwrap_or(0.0);
            if loan_price_usd <= 0.0 {
                continue;
            }
            let coll_price_usd = coll.price.as_ref().and_then(|p| p.usd).unwrap_or(0.0);

            let loan_address = loan
                .address
                .as_deref()
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or(Address::ZERO);
            let coll_address = coll
                .address
                .as_deref()
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or(Address::ZERO);

            markets.entry(market_id).or_insert_with(|| MorphoMarketMeta {
                market_id,
                morpho_address,
                oracle_address,
                lltv_wad,
                loan_address,
                loan_symbol: loan.symbol.unwrap_or_else(|| "LOAN".to_string()),
                loan_decimals: loan.decimals.unwrap_or(18),
                loan_price_usd,
                coll_address,
                coll_symbol: coll.symbol.unwrap_or_else(|| "COLL".to_string()),
                coll_decimals: coll.decimals.unwrap_or(18),
                coll_price_usd,
                dex_loan_per_coll: None,
                dex_route_missing: false,
            });

            let lltv_f64 = u256_to_f64(lltv_wad) / 1e18;
            let lif = crate::scanner::compute_lif(lltv_f64);
            let est_bonus_usd = (borrow_usd * (lif - 1.0)).max(0.0);
            let is_spot_underwater = coll_usd > 0.0 && coll_usd < borrow_usd * 0.98;

            if seen.insert((market_id, user)) {
                positions.push(MorphoSeededPosition {
                    market_id,
                    user,
                    initial_hf: hf,
                    est_bonus_usd,
                    is_spot_underwater,
                });
            }
        }

        if batch_len < 500 || (total_avail > 0 && skip + batch_len >= total_avail) {
            break;
        }
        skip += batch_len;
    }

    prioritize_seeded_positions(&mut positions, config.min_profit_usd);
    positions.truncate(config.max_scan_positions);

    // Prune unused market metadata to keep Multicall3 market lookup compact
    let needed_mkts: HashSet<FixedBytes<32>> = positions.iter().map(|p| p.market_id).collect();
    markets.retain(|id, _| needed_mkts.contains(id));

    debug!(
        chain = config.chain.name(),
        markets = markets.len(),
        positions = positions.len(),
        skipped_zombies,
        native_price_usd = ?native_price_usd,
        "Refreshed Morpho positions via GraphQL"
    );

    Ok((markets, positions, native_price_usd))
}

fn prioritize_seeded_positions(positions: &mut [MorphoSeededPosition], min_profit_usd: f64) {
    // 4-tier profit-aware priority:
    // 0: Non-underwater & hot (HF < 1.03) & est_bonus >= min_profit -> largest profit first
    // 1: Non-underwater & imminent (HF < 1.08) -> lowest HF first, then largest profit
    // 2: Non-underwater watchlist (HF >= 1.08) -> lowest HF first, then largest profit
    // 3: Spot-underwater (likely bad debt / oracle mismatch) -> last so they never crowd out real profit
    let tier = |p: &MorphoSeededPosition| -> u8 {
        if p.is_spot_underwater {
            3
        } else if p.initial_hf < 1.03 && p.est_bonus_usd >= min_profit_usd {
            0
        } else if p.initial_hf < 1.08 {
            1
        } else {
            2
        }
    };

    positions.sort_by(|a, b| {
        let ta = tier(a);
        let tb = tier(b);
        ta.cmp(&tb).then_with(|| match ta {
            0 => b
                .est_bonus_usd
                .total_cmp(&a.est_bonus_usd)
                .then_with(|| a.initial_hf.total_cmp(&b.initial_hf)),
            _ => a
                .initial_hf
                .total_cmp(&b.initial_hf)
                .then_with(|| b.est_bonus_usd.total_cmp(&a.est_bonus_usd)),
        })
    });
}

fn is_zombie_market(warnings: &[GqlMarketWarning]) -> bool {
    warnings.iter().any(|w| {
        let is_red = w
            .level
            .as_deref()
            .is_some_and(|lvl| lvl.eq_ignore_ascii_case("RED"));
        if !is_red {
            return false;
        }
        matches!(
            w.warning_type.as_deref(),
            Some(
                "bad_debt_unrealized"
                    | "hardcoded_oracle"
                    | "incorrect_collateral_exchange_rate"
                    | "incorrect_loan_exchange_rate"
            )
        )
    })
}

async fn fetch_recent_liquidations(
    client: &Client,
    config: &MorphoBotConfig,
) -> Result<(u64, Vec<RecentChainLiquidation>)> {
    const QUERY: &str = r#"
query($cid: Int!, $since: Int!) {
  marketTransactions(
    first: 15
    orderBy: Timestamp
    orderDirection: Desc
    where: {
      type_in: [Liquidation]
      chainId_in: [$cid]
      timestamp_gte: $since
    }
  ) {
    pageInfo { countTotal }
    items {
      txHash
      timestamp
      market {
        loanAsset { symbol address decimals price { usd } }
        collateralAsset { symbol address decimals price { usd } }
      }
      data {
        ... on MarketTransactionLiquidationData {
          liquidator
          repaidAssets
          seizedAssets
        }
      }
    }
  }
}
"#;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let since = now.saturating_sub(86_400);

    let body = serde_json::json!({
        "query": QUERY,
        "variables": {
            "cid": config.chain.chain_id(),
            "since": since,
        }
    });

    let env: GqlEnvelope<TransactionsData> = client
        .post(&config.graphql_url)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    if !env.errors.is_empty() {
        let msgs: Vec<&str> = env.errors.iter().map(|e| e.message.as_str()).collect();
        return Err(anyhow!("Morpho tx feed errors: {}", msgs.join("; ")));
    }

    let page = env
        .data
        .ok_or_else(|| anyhow!("Missing marketTransactions data"))?
        .market_transactions;

    let total_24h = page.page_info.count_total.unwrap_or(page.items.len() as u64);
    let mut out = Vec::with_capacity(page.items.len());

    for item in page.items {
        let Some(data) = item.data else { continue };
        let Some(mkt) = item.market else { continue };
        let (loan_sym, loan_dec, loan_px) = match mkt.loan_asset {
            Some(a) => (
                a.symbol.unwrap_or_else(|| "?".to_string()),
                a.decimals.unwrap_or(18),
                a.price.and_then(|p| p.usd).unwrap_or(0.0),
            ),
            None => continue,
        };
        let (coll_sym, coll_dec, coll_px) = match mkt.collateral_asset {
            Some(a) => (
                a.symbol.unwrap_or_else(|| "?".to_string()),
                a.decimals.unwrap_or(18),
                a.price.and_then(|p| p.usd).unwrap_or(0.0),
            ),
            None => continue,
        };

        let repaid_raw = data
            .repaid_assets
            .as_ref()
            .and_then(value_to_f64)
            .unwrap_or(0.0);
        let seized_raw = data
            .seized_assets
            .as_ref()
            .and_then(value_to_f64)
            .unwrap_or(0.0);

        let repaid_usd = (repaid_raw / 10f64.powi(loan_dec as i32)) * loan_px;
        let seized_usd = (seized_raw / 10f64.powi(coll_dec as i32)) * coll_px;
        let est_bonus_usd = (seized_usd - repaid_usd).max(0.0);

        out.push(RecentChainLiquidation {
            timestamp_unix: item.timestamp.unwrap_or(0),
            tx_hash: item.tx_hash.unwrap_or_default(),
            pair_symbol: format!("{coll_sym}/{loan_sym}"),
            liquidator: data.liquidator.unwrap_or_default(),
            repaid_usd,
            seized_usd,
            est_bonus_usd,
        });
    }

    Ok((total_24h, out))
}

fn value_to_u256(val: &serde_json::Value) -> Option<U256> {
    match val {
        serde_json::Value::String(s) => U256::from_str_radix(s.trim(), 10).ok(),
        serde_json::Value::Number(n) => n.as_u64().map(U256::from),
        _ => None,
    }
}

fn value_to_f64(val: &serde_json::Value) -> Option<f64> {
    match val {
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

pub fn u256_to_f64(value: U256) -> f64 {
    let limbs = value.as_limbs();
    let mut acc = 0.0f64;
    let mut factor = 1.0f64;
    for &limb in limbs {
        acc += (limb as f64) * factor;
        factor *= 18446744073709551616.0; // 2^64
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_red_bad_debt_zombie_but_keeps_yellow_warnings() {
        let zombie_warnings = vec![
            GqlMarketWarning {
                warning_type: Some("not_whitelisted".to_string()),
                level: Some("YELLOW".to_string()),
            },
            GqlMarketWarning {
                warning_type: Some("bad_debt_unrealized".to_string()),
                level: Some("RED".to_string()),
            },
        ];
        assert!(is_zombie_market(&zombie_warnings));

        let healthy_non_whitelisted = vec![
            GqlMarketWarning {
                warning_type: Some("not_whitelisted".to_string()),
                level: Some("YELLOW".to_string()),
            },
            GqlMarketWarning {
                warning_type: Some("bad_debt_realized".to_string()),
                level: Some("YELLOW".to_string()),
            },
        ];
        assert!(!is_zombie_market(&healthy_non_whitelisted));
    }

    #[test]
    fn prioritizes_high_profit_hot_positions_over_dust_and_underwater() {
        let mk = |hf: f64, bonus: f64, underwater: bool, id: u8| {
            MorphoSeededPosition {
                market_id: FixedBytes::from([id; 32]),
                user: Address::from([id; 20]),
                initial_hf: hf,
                est_bonus_usd: bonus,
                is_spot_underwater: underwater,
            }
        };

        let mut list = vec![
            mk(0.95, 20.0, true, 1),     // underwater bad debt -> tier 3
            mk(0.99, 0.10, false, 2),    // tiny dust below min_profit -> tier 1
            mk(1.01, 2000.0, false, 3),  // huge whale hot -> tier 0 (#1)
            mk(0.995, 80.0, false, 4),   // mid hot -> tier 0 (#2)
        ];

        prioritize_seeded_positions(&mut list, 0.30);

        assert_eq!(list[0].market_id, FixedBytes::from([3; 32]));
        assert_eq!(list[1].market_id, FixedBytes::from([4; 32]));
        assert_eq!(list[2].market_id, FixedBytes::from([2; 32]));
        assert_eq!(list[3].market_id, FixedBytes::from([1; 32]));
    }
}
