use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{keccak256, Address, B256, U256},
    signers::{local::PrivateKeySigner, SignerSync},
};
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const HL_INFO_URL: &str = "https://api.hyperliquid.xyz/info";
const HL_EXCHANGE_URL: &str = "https://api.hyperliquid.xyz/exchange";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlAssetMarket {
    pub coin: String,
    pub asset_index: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    pub mark_px: f64,
    pub mid_px: f64,
    pub funding_1h: f64,
    pub funding_apr_pct: f64,
    pub day_ntl_vlm: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlSpotMarket {
    pub perp_coin: String,
    pub base_token: String,
    pub base_token_index: u64,
    pub pair_name: String,
    pub spot_index: u32,
    pub asset_id: u32,
    pub sz_decimals: u32,
    pub mark_px: f64,
    pub mid_px: f64,
    pub day_ntl_vlm: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlSpotBalance {
    pub coin: String,
    pub token: u64,
    pub total: f64,
    pub hold: f64,
    pub entry_ntl: f64,
    pub value_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlPosition {
    pub coin: String,
    pub szi: f64, // positive = long, negative = short
    pub entry_px: f64,
    pub position_value_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub liquidation_px: Option<f64>,
    pub leverage_value: u32,
    pub cum_funding_since_open: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HlAccountState {
    pub account_value_usd: f64,
    pub withdrawable_usd: f64,
    pub total_margin_used_usd: f64,
    pub positions: Vec<HlPosition>,
    #[serde(default)]
    pub spot_balances: Vec<HlSpotBalance>,
    #[serde(default)]
    pub spot_non_usdc_value_usd: f64,
    #[serde(default)]
    pub is_unified_account: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlOpenOrder {
    pub coin: String,
    pub oid: u64,
    pub side: String, // "B" | "A"
    pub limit_px: f64,
    pub sz: f64,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct HlUserFill {
    pub oid: u64,
    pub tid: Option<u64>,
    pub hash: Option<String>,
    pub cloid: Option<String>,
    pub time_ms: u64,
    pub side: String,
    pub dir: String,
    pub coin: String,
    pub px: f64,
    pub sz: f64,
    pub closed_pnl: f64,
    pub fee: f64,
}

#[derive(Debug, Clone, Default)]
pub struct HlCandle {
    pub open_time_ms: u64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

#[derive(Debug, Clone)]
pub struct HlOrderWire {
    pub asset: u32,
    pub is_buy: bool,
    pub price: String,
    pub size: String,
    pub reduce_only: bool,
    pub tif: &'static str, // "Alo" (Post-Only) | "Gtc" | "Ioc"
}

#[derive(Debug, Clone)]
pub enum HlOrderResult {
    Resting { oid: u64 },
    Filled {
        #[allow(dead_code)]
        total_sz: f64,
        #[allow(dead_code)]
        avg_px: f64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct HlSignature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

#[derive(Debug, Clone)]
pub enum HlOrderStatusInfo {
    Unknown,
    Found {
        oid: u64,
        status: String,
        #[allow(dead_code)]
        orig_sz: f64,
        #[allow(dead_code)]
        remaining_sz: f64,
        filled_sz: f64,
        #[allow(dead_code)]
        avg_px: f64,
    },
}

#[derive(Clone)]
pub struct HyperliquidClient {
    http: Client,
    info_url: String,
    exchange_url: String,
    clock_offset_ms: Arc<AtomicI64>,
    last_nonce_ms: Arc<AtomicU64>,
    /// 0 = unknown, 1 = classic (disabled), 2 = unifiedAccount / portfolioMargin
    unified_mode_cache: Arc<AtomicU8>,
    is_mainnet: bool,
}

impl HyperliquidClient {
    pub fn new(http: Client) -> Self {
        Self {
            http,
            info_url: HL_INFO_URL.to_string(),
            exchange_url: HL_EXCHANGE_URL.to_string(),
            clock_offset_ms: Arc::new(AtomicI64::new(0)),
            last_nonce_ms: Arc::new(AtomicU64::new(0)),
            unified_mode_cache: Arc::new(AtomicU8::new(0)),
            is_mainnet: true,
        }
    }

    #[cfg(test)]
    pub fn with_urls(http: Client, info_url: String, exchange_url: String) -> Self {
        Self {
            http,
            info_url,
            exchange_url,
            clock_offset_ms: Arc::new(AtomicI64::new(0)),
            last_nonce_ms: Arc::new(AtomicU64::new(0)),
            unified_mode_cache: Arc::new(AtomicU8::new(0)),
            is_mainnet: true,
        }
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }

    fn update_clock_offset(&self, server_ms: u64) {
        if server_ms == 0 {
            return;
        }
        let local = unix_now_ms() as i64;
        let offset = (server_ms as i64).saturating_sub(local);
        // Apply offset if clock drift >= 2s, and reset back to 0 once drift aligns within 500ms.
        if offset.abs() >= 2_000 {
            self.clock_offset_ms.store(offset, Ordering::Relaxed);
        } else if offset.abs() <= 500 && self.clock_offset_ms.load(Ordering::Relaxed) != 0 {
            self.clock_offset_ms.store(0, Ordering::Relaxed);
        }
    }

    /// Returns a strictly monotonically increasing millisecond nonce synced to Hyperliquid server time.
    pub fn next_nonce_ms(&self) -> u64 {
        let local = unix_now_ms() as i64;
        let offset = self.clock_offset_ms.load(Ordering::Relaxed);
        let candidate = local.saturating_add(offset).max(1) as u64;
        let mut prev = self.last_nonce_ms.load(Ordering::Relaxed);
        loop {
            let next = candidate.max(prev.saturating_add(1));
            match self.last_nonce_ms.compare_exchange_weak(
                prev,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    pub async fn fetch_meta_and_ctxs(&self) -> Result<Vec<HlAssetMarket>> {
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "metaAndAssetCtxs" }))
            .send()
            .await
            .context("Hyperliquid metaAndAssetCtxs request failed")?
            .error_for_status()
            .context("Hyperliquid metaAndAssetCtxs HTTP error")?
            .json()
            .await
            .context("Hyperliquid metaAndAssetCtxs JSON parse failed")?;

        let arr = val
            .as_array()
            .ok_or_else(|| anyhow!("metaAndAssetCtxs expected 2-element array"))?;
        if arr.len() < 2 {
            return Err(anyhow!("metaAndAssetCtxs array too short"));
        }
        let universe = arr[0]
            .get("universe")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("metaAndAssetCtxs missing universe"))?;
        let ctxs = arr[1]
            .as_array()
            .ok_or_else(|| anyhow!("metaAndAssetCtxs missing assetCtxs"))?;

        let mut out = Vec::with_capacity(universe.len());
        for (idx, (meta, ctx)) in universe.iter().zip(ctxs.iter()).enumerate() {
            let Some(coin) = meta.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let sz_decimals = meta
                .get("szDecimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as u32;
            let max_leverage = meta
                .get("maxLeverage")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as u32;
            let mark_px = parse_f64(ctx.get("markPx"));
            let mid_px = {
                let m = parse_f64(ctx.get("midPx"));
                if m > 0.0 {
                    m
                } else {
                    mark_px
                }
            };
            let funding_1h = parse_f64(ctx.get("funding"));
            let funding_apr_pct = funding_1h * 24.0 * 365.0 * 100.0;
            let day_ntl_vlm = parse_f64(ctx.get("dayNtlVlm"));
            if mark_px > 0.0 {
                out.push(HlAssetMarket {
                    coin: coin.to_string(),
                    asset_index: idx as u32,
                    sz_decimals,
                    max_leverage,
                    mark_px,
                    mid_px,
                    funding_1h,
                    funding_apr_pct,
                    day_ntl_vlm,
                });
            }
        }
        Ok(out)
    }

    /// Fetches Hyperliquid Spot market metadata and contexts (`spotMetaAndAssetCtxs`).
    /// Returns `(spot_markets_by_perp_coin, spot_mark_px_by_base_token)`.
    pub async fn fetch_spot_meta_and_ctxs(
        &self,
    ) -> Result<(HashMap<String, HlSpotMarket>, HashMap<String, f64>)> {
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "spotMetaAndAssetCtxs" }))
            .send()
            .await
            .context("Hyperliquid spotMetaAndAssetCtxs request failed")?
            .error_for_status()
            .context("Hyperliquid spotMetaAndAssetCtxs HTTP error")?
            .json()
            .await
            .context("Hyperliquid spotMetaAndAssetCtxs JSON parse failed")?;
        parse_spot_meta_and_ctxs_value(&val)
    }

    async fn detect_is_unified(&self, user_str: &str) -> Result<bool> {
        match self.unified_mode_cache.load(Ordering::Relaxed) {
            1 => return Ok(false),
            2 => return Ok(true),
            _ => {}
        }
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "userAbstraction", "user": user_str }))
            .send()
            .await
            .context("Hyperliquid userAbstraction request failed")?
            .error_for_status()
            .context("Hyperliquid userAbstraction HTTP error")?
            .json()
            .await
            .context("Hyperliquid userAbstraction invalid JSON")?;
        let is_unified = val
            .as_str()
            .map(|s| matches!(s, "unifiedAccount" | "portfolioMargin"))
            .unwrap_or(false);
        self.unified_mode_cache
            .store(if is_unified { 2 } else { 1 }, Ordering::Relaxed);
        Ok(is_unified)
    }

    pub async fn fetch_clearinghouse_state(
        &self,
        user: Address,
        spot_px_by_base: &HashMap<String, f64>,
        perp_px_by_coin: &HashMap<String, f64>,
    ) -> Result<HlAccountState> {
        let user_str = format!("{user:#x}");
        let is_unified = self.detect_is_unified(&user_str).await?;

        let perp_fut = async {
            self.http
                .post(&self.info_url)
                .json(&json!({ "type": "clearinghouseState", "user": &user_str }))
                .send()
                .await
                .context("Hyperliquid clearinghouseState request failed")?
                .error_for_status()
                .context("Hyperliquid clearinghouseState HTTP error")?
                .json::<Value>()
                .await
                .context("Hyperliquid clearinghouseState invalid JSON")
        };

        let (val, spot_val_opt) = if is_unified {
            let spot_fut = async {
                self.http
                    .post(&self.info_url)
                    .json(&json!({ "type": "spotClearinghouseState", "user": &user_str }))
                    .send()
                    .await
                    .context("Hyperliquid spotClearinghouseState request failed")?
                    .error_for_status()
                    .context("Hyperliquid spotClearinghouseState HTTP error")?
                    .json::<Value>()
                    .await
                    .context("Hyperliquid spotClearinghouseState invalid JSON")
            };
            let (val_res, spot_res) = tokio::join!(perp_fut, spot_fut);
            // Fail the entire sync if spotClearinghouseState errors — NEVER substitute 0.0 into drawdown math!
            (val_res?, Some(spot_res?))
        } else {
            (perp_fut.await?, None)
        };

        if let Some(server_ms) = val.get("time").and_then(|v| v.as_u64()) {
            self.update_clock_offset(server_ms);
        }

        let summary = val
            .get("marginSummary")
            .or_else(|| val.get("crossMarginSummary"));
        let perp_account_value_usd = summary
            .map(|s| parse_f64(s.get("accountValue")))
            .unwrap_or(0.0);
        let perp_margin_used_usd = summary
            .map(|s| parse_f64(s.get("totalMarginUsed")))
            .unwrap_or(0.0);
        let perp_withdrawable_usd = parse_f64(val.get("withdrawable"));

        let (
            account_value_usd,
            withdrawable_usd,
            total_margin_used_usd,
            spot_balances,
            spot_non_usdc_value_usd,
        ) = if is_unified {
            let spot_val = spot_val_opt
                .as_ref()
                .ok_or_else(|| anyhow!("Missing spotClearinghouseState for unifiedAccount"))?;
            let (spot_total, spot_hold, spot_avail, balances, non_usdc_val) =
                parse_spot_balances_and_usdc(spot_val, spot_px_by_base, perp_px_by_coin);
            let (eq, wd, mu) = compute_unified_account_equity_with_spot(
                spot_total,
                spot_hold,
                spot_avail,
                non_usdc_val,
                perp_account_value_usd,
                perp_withdrawable_usd,
                perp_margin_used_usd,
            );
            (eq, wd, mu, balances, non_usdc_val)
        } else {
            (
                perp_account_value_usd,
                perp_withdrawable_usd,
                perp_margin_used_usd,
                Vec::new(),
                0.0,
            )
        };

        let mut positions = Vec::new();
        if let Some(arr) = val.get("assetPositions").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(pos) = item.get("position") else {
                    continue;
                };
                let szi = parse_f64(pos.get("szi"));
                if szi.abs() < 1e-12 {
                    continue;
                }
                let coin = pos
                    .get("coin")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let entry_px = parse_f64(pos.get("entryPx"));
                let position_value_usd = parse_f64(pos.get("positionValue"));
                let unrealized_pnl_usd = parse_f64(pos.get("unrealizedPnl"));
                let liquidation_px = pos
                    .get("liquidationPx")
                    .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
                    .filter(|x| x.is_finite() && *x > 0.0);
                let leverage_value = pos
                    .pointer("/leverage/value")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as u32;
                let cum_funding_since_open = pos
                    .pointer("/cumFunding/sinceOpen")
                    .map(|v| parse_f64(Some(v)))
                    .unwrap_or(0.0);
                positions.push(HlPosition {
                    coin,
                    szi,
                    entry_px,
                    position_value_usd,
                    unrealized_pnl_usd,
                    liquidation_px,
                    leverage_value,
                    cum_funding_since_open,
                });
            }
        }

        Ok(HlAccountState {
            account_value_usd,
            withdrawable_usd,
            total_margin_used_usd,
            positions,
            spot_balances,
            spot_non_usdc_value_usd,
            is_unified_account: is_unified,
        })
    }

    pub async fn fetch_open_orders(&self, user: Address) -> Result<Vec<HlOpenOrder>> {
        let user_str = format!("{user:#x}");
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "openOrders", "user": user_str }))
            .send()
            .await
            .context("Hyperliquid openOrders request failed")?
            .error_for_status()
            .context("Hyperliquid openOrders HTTP error")?
            .json()
            .await
            .context("Hyperliquid openOrders invalid JSON")?;

        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                let Some(oid) = item.get("oid").and_then(|v| v.as_u64()) else {
                    continue;
                };
                out.push(HlOpenOrder {
                    coin: item
                        .get("coin")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    oid,
                    side: item
                        .get("side")
                        .and_then(|v| v.as_str())
                        .unwrap_or("B")
                        .to_string(),
                    limit_px: parse_f64(item.get("limitPx")),
                    sz: parse_f64(item.get("sz")),
                });
            }
        }
        Ok(out)
    }

    pub async fn fetch_user_fills(&self, user: Address) -> Result<Vec<HlUserFill>> {
        let user_str = format!("{user:#x}");
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "userFills", "user": user_str }))
            .send()
            .await
            .context("Hyperliquid userFills request failed")?
            .error_for_status()
            .context("Hyperliquid userFills HTTP error")?
            .json()
            .await
            .context("Hyperliquid userFills invalid JSON")?;
        Ok(parse_user_fills_value(&val))
    }

    pub async fn fetch_order_status_by_cloid(
        &self,
        user: Address,
        cloid: &str,
    ) -> Result<HlOrderStatusInfo> {
        let user_str = format!("{user:#x}");
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({ "type": "orderStatus", "user": user_str, "oid": cloid }))
            .send()
            .await
            .context("Hyperliquid orderStatus request failed")?
            .error_for_status()
            .context("Hyperliquid orderStatus HTTP error")?
            .json()
            .await
            .context("Hyperliquid orderStatus invalid JSON")?;
        Ok(parse_order_status_value(&val))
    }

    pub async fn fetch_candles_1h(&self, coin: &str, hours: u64) -> Result<Vec<HlCandle>> {
        let now_ms = unix_now_ms();
        let start_ms = now_ms.saturating_sub(hours.max(24) * 3_600_000);
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({
                "type": "candleSnapshot",
                "req": {
                    "coin": coin,
                    "interval": "1h",
                    "startTime": start_ms,
                    "endTime": now_ms,
                }
            }))
            .send()
            .await
            .context("Hyperliquid candleSnapshot request failed")?
            .error_for_status()
            .context("Hyperliquid candleSnapshot HTTP error")?
            .json()
            .await
            .context("Hyperliquid candleSnapshot invalid JSON")?;

        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                let open_time_ms = item.get("t").and_then(|v| v.as_u64()).unwrap_or(0);
                let high = parse_f64(item.get("h"));
                let low = parse_f64(item.get("l"));
                let close = parse_f64(item.get("c"));
                if high > 0.0 && low > 0.0 && close > 0.0 {
                    out.push(HlCandle {
                        open_time_ms,
                        high,
                        low,
                        close,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Fetches top-of-book `(best_bid, best_ask)` from Hyperliquid `l2Book` for Post-Only Maker pricing.
    pub async fn fetch_l2_best_bid_ask(&self, coin: &str) -> Result<(f64, f64)> {
        let val: Value = self
            .http
            .post(&self.info_url)
            .json(&json!({
                "type": "l2Book",
                "coin": coin,
            }))
            .send()
            .await
            .context("Hyperliquid l2Book request failed")?
            .error_for_status()
            .context("Hyperliquid l2Book HTTP error")?
            .json()
            .await
            .context("Hyperliquid l2Book invalid JSON")?;

        let best_bid = parse_f64(val.pointer("/levels/0/0/px"));
        let best_ask = parse_f64(val.pointer("/levels/1/0/px"));
        if !best_bid.is_finite()
            || !best_ask.is_finite()
            || best_bid <= 0.0
            || best_ask <= 0.0
            || best_ask < best_bid
        {
            return Err(anyhow!(
                "Invalid Hyperliquid l2Book top-of-book for {coin}: bid={best_bid}, ask={best_ask}"
            ));
        }
        Ok((best_bid, best_ask))
    }

    pub async fn update_leverage(
        &self,
        signer: &PrivateKeySigner,
        asset: u32,
        is_cross: bool,
        leverage: u32,
    ) -> Result<()> {
        let nonce = self.next_nonce_ms();
        let mp = encode_msgpack_update_leverage(asset, is_cross, leverage);
        let hash = compute_action_hash(&mp, nonce, None);
        let sig = sign_l1_action(signer, hash, self.is_mainnet)?;
        let action = json!({
            "type": "updateLeverage",
            "asset": asset,
            "isCross": is_cross,
            "leverage": leverage,
        });
        let resp = self.post_exchange(action, nonce, sig).await?;
        if resp.get("status").and_then(|v| v.as_str()) != Some("ok") {
            return Err(anyhow!("Hyperliquid updateLeverage rejected: {resp}"));
        }
        Ok(())
    }

    pub async fn place_order(
        &self,
        signer: &PrivateKeySigner,
        order: &HlOrderWire,
    ) -> Result<HlOrderResult> {
        self.place_order_with_cloid(signer, order, None).await
    }

    pub async fn place_order_with_cloid(
        &self,
        signer: &PrivateKeySigner,
        order: &HlOrderWire,
        cloid: Option<&str>,
    ) -> Result<HlOrderResult> {
        let nonce = self.next_nonce_ms();
        let mp = encode_msgpack_order_with_cloid(order, cloid);
        let hash = compute_action_hash(&mp, nonce, None);
        let sig = sign_l1_action(signer, hash, self.is_mainnet)?;
        let mut ord_json = json!({
            "a": order.asset,
            "b": order.is_buy,
            "p": order.price,
            "s": order.size,
            "r": order.reduce_only,
            "t": { "limit": { "tif": order.tif } }
        });
        if let (Some(c), Some(map)) = (cloid, ord_json.as_object_mut()) {
            map.insert("c".to_string(), json!(c));
        }
        let action = json!({
            "type": "order",
            "orders": [ord_json],
            "grouping": "na",
        });
        let resp = self.post_exchange(action, nonce, sig).await?;
        if resp.get("status").and_then(|v| v.as_str()) != Some("ok") {
            return Err(anyhow!("Hyperliquid order rejected: {resp}"));
        }
        let status = resp
            .pointer("/response/data/statuses/0")
            .ok_or_else(|| anyhow!("Hyperliquid order missing status: {resp}"))?;
        if let Some(err_str) = status.get("error").and_then(|v| v.as_str()) {
            return Err(anyhow!("Hyperliquid order error: {err_str}"));
        }
        if let Some(oid) = status.pointer("/resting/oid").and_then(|v| v.as_u64()) {
            return Ok(HlOrderResult::Resting { oid });
        }
        if let Some(filled) = status.get("filled") {
            return Ok(HlOrderResult::Filled {
                total_sz: parse_f64(filled.get("totalSz")),
                avg_px: parse_f64(filled.get("avgPx")),
            });
        }
        Err(anyhow!("Unexpected Hyperliquid order status: {status}"))
    }

    pub async fn cancel_order(
        &self,
        signer: &PrivateKeySigner,
        asset: u32,
        oid: u64,
    ) -> Result<()> {
        let nonce = self.next_nonce_ms();
        let mp = encode_msgpack_cancel(asset, oid);
        let hash = compute_action_hash(&mp, nonce, None);
        let sig = sign_l1_action(signer, hash, self.is_mainnet)?;
        let action = json!({
            "type": "cancel",
            "cancels": [{
                "a": asset,
                "o": oid,
            }],
        });
        let resp = self.post_exchange(action, nonce, sig).await?;
        if resp.get("status").and_then(|v| v.as_str()) != Some("ok") {
            return Err(anyhow!("Hyperliquid cancel rejected: {resp}"));
        }
        if let Some(err_str) = resp
            .pointer("/response/data/statuses/0/error")
            .and_then(|v| v.as_str())
        {
            return Err(anyhow!("Hyperliquid cancel error: {err_str}"));
        }
        Ok(())
    }

    async fn post_exchange(
        &self,
        action: Value,
        nonce: u64,
        signature: HlSignature,
    ) -> Result<Value> {
        let body = json!({
            "action": action,
            "nonce": nonce,
            "signature": signature,
            "vaultAddress": Value::Null,
        });
        let resp = self
            .http
            .post(&self.exchange_url)
            .json(&body)
            .send()
            .await
            .context("Hyperliquid /exchange POST failed")?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let preview: String = raw.chars().take(500).collect();
            return Err(anyhow!("Hyperliquid /exchange HTTP {status}: {preview}"));
        }
        serde_json::from_str(&raw).context("Hyperliquid /exchange invalid JSON")
    }
}

/// Minimal deterministic MessagePack writer matching Python `msgpack.packb` for Hyperliquid L1 actions.
struct MpBuf(Vec<u8>);

impl MpBuf {
    fn new() -> Self {
        Self(Vec::with_capacity(128))
    }

    fn write_map_len(&mut self, len: usize) {
        if len <= 15 {
            self.0.push(0x80 | (len as u8));
        } else {
            self.0.push(0xde);
            self.0.extend_from_slice(&(len as u16).to_be_bytes());
        }
    }

    fn write_array_len(&mut self, len: usize) {
        if len <= 15 {
            self.0.push(0x90 | (len as u8));
        } else {
            self.0.push(0xdc);
            self.0.extend_from_slice(&(len as u16).to_be_bytes());
        }
    }

    fn write_str(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len <= 31 {
            self.0.push(0xa0 | (len as u8));
        } else if len <= 255 {
            self.0.push(0xd9);
            self.0.push(len as u8);
        } else {
            self.0.push(0xda);
            self.0.extend_from_slice(&(len as u16).to_be_bytes());
        }
        self.0.extend_from_slice(bytes);
    }

    fn write_bool(&mut self, b: bool) {
        self.0.push(if b { 0xc3 } else { 0xc2 });
    }

    fn write_u64(&mut self, v: u64) {
        if v <= 0x7f {
            self.0.push(v as u8);
        } else if v <= u8::MAX as u64 {
            self.0.push(0xcc);
            self.0.push(v as u8);
        } else if v <= u16::MAX as u64 {
            self.0.push(0xcd);
            self.0.extend_from_slice(&(v as u16).to_be_bytes());
        } else if v <= u32::MAX as u64 {
            self.0.push(0xce);
            self.0.extend_from_slice(&(v as u32).to_be_bytes());
        } else {
            self.0.push(0xcf);
            self.0.extend_from_slice(&v.to_be_bytes());
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

#[cfg(test)]
pub fn encode_msgpack_order(order: &HlOrderWire) -> Vec<u8> {
    encode_msgpack_order_with_cloid(order, None)
}

pub fn encode_msgpack_order_with_cloid(order: &HlOrderWire, cloid: Option<&str>) -> Vec<u8> {
    let mut mp = MpBuf::new();
    mp.write_map_len(3);
    mp.write_str("type");
    mp.write_str("order");
    mp.write_str("orders");
    mp.write_array_len(1);
    mp.write_map_len(if cloid.is_some() { 7 } else { 6 });
    mp.write_str("a");
    mp.write_u64(order.asset as u64);
    mp.write_str("b");
    mp.write_bool(order.is_buy);
    mp.write_str("p");
    mp.write_str(&order.price);
    mp.write_str("s");
    mp.write_str(&order.size);
    mp.write_str("r");
    mp.write_bool(order.reduce_only);
    mp.write_str("t");
    mp.write_map_len(1);
    mp.write_str("limit");
    mp.write_map_len(1);
    mp.write_str("tif");
    mp.write_str(order.tif);
    if let Some(c) = cloid {
        mp.write_str("c");
        mp.write_str(c);
    }
    mp.write_str("grouping");
    mp.write_str("na");
    mp.into_bytes()
}

pub fn encode_msgpack_cancel(asset: u32, oid: u64) -> Vec<u8> {
    let mut mp = MpBuf::new();
    mp.write_map_len(2);
    mp.write_str("type");
    mp.write_str("cancel");
    mp.write_str("cancels");
    mp.write_array_len(1);
    mp.write_map_len(2);
    mp.write_str("a");
    mp.write_u64(asset as u64);
    mp.write_str("o");
    mp.write_u64(oid);
    mp.into_bytes()
}

pub fn encode_msgpack_update_leverage(asset: u32, is_cross: bool, leverage: u32) -> Vec<u8> {
    let mut mp = MpBuf::new();
    mp.write_map_len(4);
    mp.write_str("type");
    mp.write_str("updateLeverage");
    mp.write_str("asset");
    mp.write_u64(asset as u64);
    mp.write_str("isCross");
    mp.write_bool(is_cross);
    mp.write_str("leverage");
    mp.write_u64(leverage as u64);
    mp.into_bytes()
}

pub fn compute_action_hash(
    msgpack_bytes: &[u8],
    nonce: u64,
    vault_address: Option<Address>,
) -> B256 {
    let mut data = Vec::with_capacity(msgpack_bytes.len() + 30);
    data.extend_from_slice(msgpack_bytes);
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault_address {
        None => data.push(0x00),
        Some(addr) => {
            data.push(0x01);
            data.extend_from_slice(addr.as_slice());
        }
    }
    keccak256(&data)
}

pub fn phantom_agent_eip712_digest(action_hash: B256, is_mainnet: bool) -> B256 {
    let domain_typehash = keccak256(
        b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
    );
    let name_hash = keccak256(b"Exchange");
    let version_hash = keccak256(b"1");
    let mut domain_buf = [0u8; 160];
    domain_buf[0..32].copy_from_slice(domain_typehash.as_slice());
    domain_buf[32..64].copy_from_slice(name_hash.as_slice());
    domain_buf[64..96].copy_from_slice(version_hash.as_slice());
    domain_buf[96..128].copy_from_slice(&U256::from(1337u64).to_be_bytes::<32>());
    // verifyingContract = Address::ZERO (bytes 128..160 already 0)
    let domain_sep = keccak256(domain_buf);

    let agent_typehash = keccak256(b"Agent(string source,bytes32 connectionId)");
    let source_hash = keccak256(if is_mainnet { b"a" } else { b"b" });
    let mut struct_buf = [0u8; 96];
    struct_buf[0..32].copy_from_slice(agent_typehash.as_slice());
    struct_buf[32..64].copy_from_slice(source_hash.as_slice());
    struct_buf[64..96].copy_from_slice(action_hash.as_slice());
    let struct_hash = keccak256(struct_buf);

    let mut digest_input = [0u8; 66];
    digest_input[0] = 0x19;
    digest_input[1] = 0x01;
    digest_input[2..34].copy_from_slice(domain_sep.as_slice());
    digest_input[34..66].copy_from_slice(struct_hash.as_slice());
    keccak256(digest_input)
}

pub fn sign_l1_action(
    signer: &PrivateKeySigner,
    action_hash: B256,
    is_mainnet: bool,
) -> Result<HlSignature> {
    let digest = phantom_agent_eip712_digest(action_hash, is_mainnet);
    let sig = signer
        .sign_hash_sync(&digest)
        .context("Failed EIP-712 signing Hyperliquid L1 action")?;
    let v = if sig.v() { 28u8 } else { 27u8 };
    Ok(HlSignature {
        r: format!("0x{:064x}", sig.r()),
        s: format!("0x{:064x}", sig.s()),
        v,
    })
}

fn format_hl_price_with_max_decimals(
    px: f64,
    sz_decimals: u32,
    max_base_decimals: u32,
) -> String {
    if !px.is_finite() || px <= 0.0 {
        return "0".to_string();
    }
    let max_dec = max_base_decimals.saturating_sub(sz_decimals) as i32;
    let mag = px.log10().floor() as i32;
    let sig_dec = (4 - mag).max(0);
    let dec = sig_dec.min(max_dec).max(0) as usize;
    let scale = 10_f64.powi(dec as i32);
    let rounded = (px * scale).round() / scale;
    strip_trailing_zeros(format!("{rounded:.dec$}"))
}

/// Formats a Hyperliquid perp price obeying official rules:
/// max 5 significant figures, max `6 - sz_decimals` decimal places, trailing zeros stripped.
pub fn format_hl_price(px: f64, sz_decimals: u32) -> String {
    format_hl_price_with_max_decimals(px, sz_decimals, 6)
}

/// Formats a Hyperliquid spot price obeying official Spot rules:
/// max 5 significant figures, max `8 - sz_decimals` decimal places, trailing zeros stripped.
pub fn format_hl_spot_price(px: f64, sz_decimals: u32) -> String {
    format_hl_price_with_max_decimals(px, sz_decimals, 8)
}

/// Maps a Hyperliquid canonical Spot base token to its corresponding Perp symbol.
pub fn perp_coin_for_spot_base(base_token: &str) -> Option<&'static str> {
    match base_token.trim().to_ascii_uppercase().as_str() {
        "HYPE" => Some("HYPE"),
        "UBTC" => Some("BTC"),
        "UETH" => Some("ETH"),
        "USOL" => Some("SOL"),
        "UXRP" => Some("XRP"),
        "UDOGE" => Some("DOGE"),
        "USUI" => Some("SUI"),
        _ => None,
    }
}

/// Parses Hyperliquid `spotMetaAndAssetCtxs` payload strictly by `u["index"]` and `ctx["coin"] == u["name"]`
/// (NEVER zipping arrays because universe indices and ctxs lengths can diverge on mainnet).
pub fn parse_spot_meta_and_ctxs_value(
    val: &Value,
) -> Result<(HashMap<String, HlSpotMarket>, HashMap<String, f64>)> {
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow!("spotMetaAndAssetCtxs expected 2-element array"))?;
    if arr.len() < 2 {
        return Err(anyhow!("spotMetaAndAssetCtxs array too short"));
    }
    let tokens_arr = arr[0]
        .get("tokens")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("spotMetaAndAssetCtxs missing tokens"))?;
    let universe = arr[0]
        .get("universe")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("spotMetaAndAssetCtxs missing universe"))?;
    let ctxs = arr[1]
        .as_array()
        .ok_or_else(|| anyhow!("spotMetaAndAssetCtxs missing assetCtxs"))?;

    let mut token_by_index: HashMap<u64, (&str, u32)> = HashMap::with_capacity(tokens_arr.len());
    for t in tokens_arr {
        let Some(idx) = t.get("index").and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(name) = t.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let sz_dec = t.get("szDecimals").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
        token_by_index.insert(idx, (name, sz_dec));
    }

    let mut ctx_by_coin: HashMap<&str, &Value> = HashMap::with_capacity(ctxs.len());
    for c in ctxs {
        if let Some(coin) = c.get("coin").and_then(|v| v.as_str()) {
            ctx_by_coin.insert(coin, c);
        }
    }

    let mut spot_markets: HashMap<String, HlSpotMarket> = HashMap::new();
    let mut spot_px_by_base: HashMap<String, (f64, f64)> = HashMap::new();

    for u in universe {
        let Some(spot_idx_u64) = u.get("index").and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(pair_name) = u.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(tok_pair) = u.get("tokens").and_then(|v| v.as_array()) else {
            continue;
        };
        if tok_pair.len() < 2 {
            continue;
        }
        let Some(base_idx) = tok_pair[0].as_u64() else {
            continue;
        };
        let Some(quote_idx) = tok_pair[1].as_u64() else {
            continue;
        };
        if quote_idx != 0 {
            continue;
        }
        let Some(&(base_name, sz_decimals)) = token_by_index.get(&base_idx) else {
            continue;
        };
        let Some(&ctx) = ctx_by_coin.get(pair_name) else {
            continue;
        };
        let mark_px = parse_f64(ctx.get("markPx"));
        if !mark_px.is_finite() || mark_px <= 0.0 {
            continue;
        }
        let mid_px = {
            let m = parse_f64(ctx.get("midPx"));
            if m > 0.0 {
                m
            } else {
                mark_px
            }
        };
        let day_ntl_vlm = parse_f64(ctx.get("dayNtlVlm"));
        let base_upper = base_name.trim().to_ascii_uppercase();
        let replace_px = spot_px_by_base
            .get(&base_upper)
            .map(|&(_, old_vlm)| day_ntl_vlm > old_vlm)
            .unwrap_or(true);
        if replace_px {
            spot_px_by_base.insert(base_upper, (mark_px, day_ntl_vlm));
        }

        if let Some(perp_coin) = perp_coin_for_spot_base(base_name) {
            let replace_mkt = spot_markets
                .get(perp_coin)
                .map(|old| day_ntl_vlm > old.day_ntl_vlm)
                .unwrap_or(true);
            if replace_mkt {
                spot_markets.insert(
                    perp_coin.to_string(),
                    HlSpotMarket {
                        perp_coin: perp_coin.to_string(),
                        base_token: base_name.to_string(),
                        base_token_index: base_idx,
                        pair_name: pair_name.to_string(),
                        spot_index: spot_idx_u64 as u32,
                        asset_id: 10_000 + spot_idx_u64 as u32,
                        sz_decimals,
                        mark_px,
                        mid_px,
                        day_ntl_vlm,
                    },
                );
            }
        }
    }

    let px_map = spot_px_by_base
        .into_iter()
        .map(|(k, (px, _))| (k, px))
        .collect();
    Ok((spot_markets, px_map))
}

/// Formats a Hyperliquid order size floored to `sz_decimals` with trailing zeros stripped.
pub fn format_hl_size(sz: f64, sz_decimals: u32) -> String {
    if !sz.is_finite() || sz <= 0.0 {
        return "0".to_string();
    }
    let dec = sz_decimals as usize;
    let scale = 10_f64.powi(dec as i32);
    // Tiny epsilon avoids binary IEEE-754 underflow (e.g., 0.29 * 100.0 = 28.999999999999996 -> "0.28").
    let floored = (sz * scale + 1e-9).floor() / scale;
    strip_trailing_zeros(format!("{floored:.dec$}"))
}

fn strip_trailing_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" || s.is_empty() {
        "0".to_string()
    } else {
        s
    }
}

/// Computes true total equity in Hyperliquid Unified Account mode without double-counting
/// or subtracting phantom margin-hold deltas.
///
/// In Hyperliquid `unifiedAccount`, `spotClearinghouseState.balances[USDC].total` is the
/// authoritative unified equity and already reflects live perp unrealized PnL (matching
/// Hyperliquid's `portfolio` accountValue). Subtracting `spot_hold` and adding back
/// `perp_account_value` underreports equity whenever `spot_hold` (initial margin used)
/// exceeds `perp_account_value`.
#[allow(dead_code)]
pub fn compute_unified_account_equity(
    spot_total: f64,
    spot_hold: f64,
    spot_avail: f64,
    perp_account_value: f64,
    perp_withdrawable: f64,
    perp_margin_used: f64,
) -> (f64, f64, f64) {
    compute_unified_account_equity_with_spot(
        spot_total,
        spot_hold,
        spot_avail,
        0.0,
        perp_account_value,
        perp_withdrawable,
        perp_margin_used,
    )
}

/// Computes total equity in Unified Account mode including valued non-USDC Spot collateral
/// so purchasing Spot tokens for Cash & Carry never appears as an artificial equity drawdown.
pub fn compute_unified_account_equity_with_spot(
    spot_usdc_total: f64,
    spot_usdc_hold: f64,
    spot_usdc_avail: f64,
    spot_non_usdc_value_usd: f64,
    perp_account_value: f64,
    perp_withdrawable: f64,
    perp_margin_used: f64,
) -> (f64, f64, f64) {
    let total_equity = if spot_non_usdc_value_usd > 0.0 {
        (spot_usdc_total + spot_non_usdc_value_usd).max(0.0)
    } else if spot_usdc_total > 0.0 {
        spot_usdc_total.max(0.0)
    } else {
        perp_account_value.max(0.0)
    };
    let free_spot = (spot_usdc_total - spot_usdc_hold).max(0.0);
    let withdrawable = if spot_usdc_total > 0.0 || spot_non_usdc_value_usd > 0.0 {
        free_spot.min(spot_usdc_avail.max(0.0))
    } else {
        perp_withdrawable.max(0.0)
    };
    let margin_used = perp_margin_used.max(spot_usdc_hold).max(0.0);
    (total_equity, withdrawable, margin_used)
}

fn parse_spot_balances_and_usdc(
    val: &Value,
    spot_px_by_base: &HashMap<String, f64>,
    perp_px_by_coin: &HashMap<String, f64>,
) -> (f64, f64, f64, Vec<HlSpotBalance>, f64) {
    let (usdc_total, usdc_hold, avail) = parse_spot_usdc_collateral(val);
    let mut balances = Vec::new();
    let mut non_usdc_value_usd = 0.0;
    if let Some(arr) = val.get("balances").and_then(|v| v.as_array()) {
        for b in arr {
            let coin = b
                .get("coin")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let token = b.get("token").and_then(|v| v.as_u64()).unwrap_or(0);
            if coin.eq_ignore_ascii_case("USDC") || token == 0 {
                continue;
            }
            let total = parse_f64(b.get("total"));
            if !total.is_finite() || total <= 1e-12 {
                continue;
            }
            let hold = parse_f64(b.get("hold"));
            let entry_ntl = parse_f64(b.get("entryNtl"));
            let coin_up = coin.trim().to_ascii_uppercase();
            let unit_px = spot_px_by_base
                .get(&coin_up)
                .copied()
                .filter(|px| px.is_finite() && *px > 0.0)
                .or_else(|| {
                    perp_coin_for_spot_base(&coin_up)
                        .and_then(|p| perp_px_by_coin.get(p).copied())
                        .filter(|px| px.is_finite() && *px > 0.0)
                })
                .unwrap_or_else(|| {
                    if entry_ntl > 0.0 {
                        entry_ntl / total
                    } else {
                        0.0
                    }
                });
            let value_usd = (total * unit_px).max(0.0);
            non_usdc_value_usd += value_usd;
            balances.push(HlSpotBalance {
                coin,
                token,
                total,
                hold,
                entry_ntl,
                value_usd,
            });
        }
    }
    (
        usdc_total,
        usdc_hold,
        avail,
        balances,
        non_usdc_value_usd,
    )
}

fn parse_spot_usdc_collateral(val: &Value) -> (f64, f64, f64) {
    let mut usdc_total = 0.0;
    let mut usdc_hold = 0.0;
    if let Some(arr) = val.get("balances").and_then(|v| v.as_array()) {
        for b in arr {
            let is_usdc = b
                .get("coin")
                .and_then(|v| v.as_str())
                .map(|c| c.eq_ignore_ascii_case("USDC"))
                .unwrap_or(false)
                || b.get("token").and_then(|v| v.as_u64()) == Some(0);
            if is_usdc {
                usdc_total = parse_f64(b.get("total"));
                usdc_hold = parse_f64(b.get("hold"));
                break;
            }
        }
    }
    let mut avail = (usdc_total - usdc_hold).max(0.0);
    if let Some(arr) = val
        .get("tokenToAvailableAfterMaintenance")
        .and_then(|v| v.as_array())
    {
        for pair in arr {
            if let Some(items) = pair.as_array() {
                if items.len() >= 2 && items[0].as_u64() == Some(0) {
                    avail = parse_f64(items.get(1));
                    break;
                }
            }
        }
    }
    (usdc_total, usdc_hold, avail)
}

fn parse_f64(val: Option<&Value>) -> f64 {
    let Some(v) = val else {
        return 0.0;
    };
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_user_fills_value(val: &Value) -> Vec<HlUserFill> {
    let mut out = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            let Some(oid) = item.get("oid").and_then(|v| v.as_u64()) else {
                continue;
            };
            out.push(HlUserFill {
                oid,
                tid: item.get("tid").and_then(|v| v.as_u64()),
                hash: item
                    .get("hash")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                cloid: item
                    .get("cloid")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                time_ms: item.get("time").and_then(|v| v.as_u64()).unwrap_or(0),
                side: item
                    .get("side")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                dir: item
                    .get("dir")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                coin: item
                    .get("coin")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                px: parse_f64(item.get("px")),
                sz: parse_f64(item.get("sz")),
                closed_pnl: parse_f64(item.get("closedPnl")),
                fee: parse_f64(item.get("fee")),
            });
        }
    }
    out
}

pub fn parse_order_status_value(val: &Value) -> HlOrderStatusInfo {
    let top_status = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if top_status != "order" {
        return HlOrderStatusInfo::Unknown;
    }
    let Some(order_wrap) = val.get("order") else {
        return HlOrderStatusInfo::Unknown;
    };
    let Some(inner) = order_wrap.get("order") else {
        return HlOrderStatusInfo::Unknown;
    };
    let oid = inner.get("oid").and_then(|v| v.as_u64()).unwrap_or(0);
    let status = order_wrap
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let orig_sz = parse_f64(inner.get("origSz"));
    let remaining_sz = parse_f64(inner.get("sz"));
    let explicit_filled = parse_f64(inner.get("filledSz"));
    let filled_sz = if explicit_filled > 0.0 {
        explicit_filled
    } else if orig_sz > 0.0 {
        (orig_sz - remaining_sz).max(0.0)
    } else {
        0.0
    };
    let avg_px = {
        let a = parse_f64(inner.get("avgPx"));
        if a > 0.0 {
            a
        } else {
            parse_f64(inner.get("limitPx"))
        }
    };
    HlOrderStatusInfo::Found {
        oid,
        status,
        orig_sz,
        remaining_sz,
        filled_sz,
        avg_px,
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use alloy::primitives::Signature;

    use super::*;

    #[test]
    fn encodes_hyperliquid_msgpack_and_recovers_eip712_phantom_agent() {
        let signer = PrivateKeySigner::from_str(
            "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let order = HlOrderWire {
            asset: 5,
            is_buy: true,
            price: "70.5".to_string(),
            size: "0.2".to_string(),
            reduce_only: false,
            tif: "Alo",
        };
        let mp = encode_msgpack_order(&order);
        assert_eq!(mp[0], 0x83); // fixmap(3): type, orders, grouping
        let hash = compute_action_hash(&mp, 1_700_000_000_000, None);
        let sig = sign_l1_action(&signer, hash, true).unwrap();
        assert!(sig.v == 27 || sig.v == 28);

        let r = U256::from_str_radix(sig.r.trim_start_matches("0x"), 16).unwrap();
        let s = U256::from_str_radix(sig.s.trim_start_matches("0x"), 16).unwrap();
        let parity = sig.v == 28;
        let alloy_sig = Signature::new(r, s, parity);
        let digest = phantom_agent_eip712_digest(hash, true);
        let recovered = alloy_sig.recover_address_from_prehash(&digest).unwrap();
        assert_eq!(recovered, signer.address());
    }

    #[test]
    fn formats_hyperliquid_prices_and_sizes_per_tick_rules() {
        // BTC: szDecimals=5 -> max_dec = 1, 5 sig figs -> integer at 60447
        assert_eq!(format_hl_price(60447.34, 5), "60447");
        assert_eq!(format_hl_size(0.001239, 5), "0.00123");
        // SOL: szDecimals=2 -> max_dec = 4, 5 sig figs at 70.695 -> 70.695
        assert_eq!(format_hl_price(70.6954, 2), "70.695");
        assert_eq!(format_hl_size(0.259, 2), "0.25");
        // DOGE: szDecimals=0 -> max_dec = 6, 5 sig figs: 0.0564656 -> 0.056466
        assert_eq!(format_hl_price(0.056465, 0), "0.056465");
        assert_eq!(format_hl_price(0.0564656, 0), "0.056466");
        // BTC >= 100k: Hyperliquid allows integer prices (6 digits) cleanly
        assert_eq!(format_hl_price(105_432.0, 5), "105432");
        assert_eq!(format_hl_size(199.9, 0), "199");
        // Binary float artifact 0.29 * 100.0 must format cleanly as "0.29"
        assert_eq!(format_hl_size(0.29, 2), "0.29");
    }

    #[test]
    fn updates_and_resets_clock_offset_on_drift_recovery() {
        let client = HyperliquidClient::new(Client::new());
        assert!(client.is_mainnet);
        let now = unix_now_ms();
        client.update_clock_offset(now + 4_500);
        assert!(client.clock_offset_ms.load(Ordering::Relaxed) >= 2_000);

        client.update_clock_offset(unix_now_ms() + 100);
        assert_eq!(client.clock_offset_ms.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn parses_unified_account_spot_usdc_collateral_without_double_counting() {
        let spot_val = serde_json::json!({
            "balances": [
                { "coin": "USDC", "token": 0, "total": "38.95", "hold": "29.494626" }
            ],
            "tokenToAvailableAfterMaintenance": [
                [0, "38.95"]
            ]
        });
        let (total, hold, avail) = parse_spot_usdc_collateral(&spot_val);
        assert!((total - 38.95).abs() < 1e-6);
        assert!((hold - 29.494626).abs() < 1e-6);
        assert!((avail - 38.95).abs() < 1e-6);

        // Open orders reserve $29.494626 from Spot -> Perps: true equity must remain $38.95 (not $68.44!)
        let (eq_flat, wd_flat, margin_flat) =
            compute_unified_account_equity(total, hold, avail, 29.494626, 0.29, 0.0);
        assert!((eq_flat - 38.95).abs() < 1e-6);
        assert!((wd_flat - (38.95 - 29.494626)).abs() < 1e-6);
        assert!((margin_flat - 29.494626).abs() < 1e-6);

        // Live unifiedAccount with leveraged positions where spot_hold ($177.78) > perp_account_value ($176.25):
        // spot_total ($196.15558) already reflects real-time perp uPnL and matches official HL portfolio value!
        let (eq_lev, wd_lev, margin_lev) = compute_unified_account_equity(
            196.15558,
            177.780104,
            174.59267,
            176.251687,
            0.0,
            177.780104,
        );
        assert!((eq_lev - 196.15558).abs() < 1e-6);
        assert!((wd_lev - (196.15558 - 177.780104)).abs() < 1e-6);
        assert!((margin_lev - 177.780104).abs() < 1e-6);

        // Fallback when spot_total is zero (non-unified or empty spot)
        let (eq_fb, wd_fb, _) = compute_unified_account_equity(0.0, 0.0, 0.0, 120.5, 80.0, 40.5);
        assert!((eq_fb - 120.5).abs() < 1e-6);
        assert!((wd_fb - 80.0).abs() < 1e-6);

        // Cancel msgpack wire key must be "o" (not "oid")
        let cancel_mp = encode_msgpack_cancel(5, 617_424_794_452);
        assert!(cancel_mp.windows(2).any(|w| w == [0xa1, b'o']));
        assert!(!cancel_mp.windows(4).any(|w| w == [0xa3, b'o', b'i', b'd']));
    }

    #[test]
    fn parses_user_fills_with_oids_and_pnl() {
        let raw = serde_json::json!([
            {
                "coin": "HYPE",
                "oid": 123456789u64,
                "tid": 987654321u64,
                "hash": "0xdeadbeef",
                "time": 1700000000000u64,
                "side": "A",
                "dir": "Close Long",
                "px": "60.5",
                "sz": "0.50",
                "closedPnl": "1.25",
                "fee": "0.01"
            },
            {
                "coin": "SOL",
                "px": "100.0"
            }
        ]);
        let fills = parse_user_fills_value(&raw);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].oid, 123456789);
        assert_eq!(fills[0].tid, Some(987654321));
        assert_eq!(fills[0].hash.as_deref(), Some("0xdeadbeef"));
        assert_eq!(fills[0].time_ms, 1_700_000_000_000);
        assert_eq!(fills[0].side, "A");
        assert_eq!(fills[0].dir, "Close Long");
        assert_eq!(fills[0].coin, "HYPE");
        assert!((fills[0].px - 60.5).abs() < 1e-9);
        assert!((fills[0].sz - 0.50).abs() < 1e-9);
        assert!((fills[0].closed_pnl - 1.25).abs() < 1e-9);
        assert!((fills[0].fee - 0.01).abs() < 1e-9);
    }

    #[test]
    fn formats_spot_prices_with_eight_minus_sz_decimals() {
        // Spot HYPE: szDecimals=2 -> max_dec=6, 5 sig figs
        assert_eq!(format_hl_spot_price(0.00123456, 2), "0.001235");
        assert_eq!(format_hl_spot_price(58.1264, 2), "58.126");
        // Compare against Perp (6 - 2 = 4 decimals): 0.00123456 rounds to 4 decimals -> 0.0012
        assert_eq!(format_hl_price(0.00123456, 2), "0.0012");
    }

    #[test]
    fn parses_spot_meta_without_zip_assumption_and_valuates_spot_collateral() {
        let payload = serde_json::json!([
            {
                "tokens": [
                    { "name": "USDC", "index": 0, "szDecimals": 8 },
                    { "name": "PURR", "index": 1, "szDecimals": 0 },
                    { "name": "HYPE", "index": 150, "szDecimals": 2 },
                    { "name": "UBTC", "index": 197, "szDecimals": 5 }
                ],
                "universe": [
                    { "name": "@72", "index": 72, "tokens": [1, 0], "isCanonical": false },
                    { "name": "@107", "index": 107, "tokens": [150, 0], "isCanonical": false },
                    { "name": "@142", "index": 142, "tokens": [197, 0], "isCanonical": false }
                ]
            },
            [
                { "coin": "@142", "markPx": "46850.0", "midPx": "46851.0", "dayNtlVlm": "50000000" },
                { "coin": "@72", "markPx": "0.05", "midPx": "0.05", "dayNtlVlm": "1000" },
                { "coin": "@107", "markPx": "58.10", "midPx": "58.09", "dayNtlVlm": "95000000" },
                { "coin": "@999", "markPx": "1.0", "midPx": "1.0", "dayNtlVlm": "10" }
            ]
        ]);
        let (spot_mkts, spot_px) = parse_spot_meta_and_ctxs_value(&payload).unwrap();
        let hype = spot_mkts.get("HYPE").expect("HYPE spot market");
        assert_eq!(hype.spot_index, 107);
        assert_eq!(hype.asset_id, 10_107);
        assert_eq!(hype.pair_name, "@107");
        assert_eq!(hype.sz_decimals, 2);
        assert!((hype.mark_px - 58.10).abs() < 1e-6);

        let btc = spot_mkts.get("BTC").expect("UBTC mapped to BTC");
        assert_eq!(btc.asset_id, 10_142);
        assert_eq!(btc.sz_decimals, 5);
        assert!((spot_px["UBTC"] - 46850.0).abs() < 1e-6);

        let spot_state = serde_json::json!({
            "balances": [
                { "coin": "USDC", "token": 0, "total": "90.0", "hold": "45.0" },
                { "coin": "HYPE", "token": 150, "total": "1.50", "hold": "0.0", "entryNtl": "87.0" }
            ],
            "tokenToAvailableAfterMaintenance": [[0, "45.0"]]
        });
        let perp_px = HashMap::new();
        let (usdc_tot, usdc_hold, usdc_avail, bals, non_usdc) =
            parse_spot_balances_and_usdc(&spot_state, &spot_px, &perp_px);
        assert_eq!(bals.len(), 1);
        assert!((non_usdc - 1.50 * 58.10).abs() < 1e-6);
        let (eq, wd, mu) = compute_unified_account_equity_with_spot(
            usdc_tot, usdc_hold, usdc_avail, non_usdc, 45.0, 0.0, 45.0,
        );
        assert!((eq - (90.0 + 1.50 * 58.10)).abs() < 1e-6);
        assert!((wd - 45.0).abs() < 1e-6);
        assert!((mu - 45.0).abs() < 1e-6);

        // Spot order asset ID 10107 encodes cleanly in MessagePack
        let spot_wire = HlOrderWire {
            asset: hype.asset_id,
            is_buy: true,
            price: format_hl_spot_price(58.20, hype.sz_decimals),
            size: format_hl_size(1.50, hype.sz_decimals),
            reduce_only: false,
            tif: "Ioc",
        };
        let mp = encode_msgpack_order(&spot_wire);
        assert!(mp.windows(3).any(|w| w == [0xcd, 0x27, 0x7b])); // u16 10107 = 0x277b
    }
}
