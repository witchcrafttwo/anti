use std::time::Duration;

use alloy::primitives::{Address, Bytes, U256};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde_json::Value;
use tracing::{debug, warn};

use crate::config::MorphoChainPreset;

#[derive(Debug, Clone)]
pub struct SwapQuote {
    pub provider_name: String,
    pub router: Address,
    pub calldata: Bytes,
    pub expected_amount_out: U256,
}

pub fn build_swap_http_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("morpho-liq-bot/0.2")
        .build()
        .context("Failed to initialize DEX swap aggregator HTTP client")
}

/// Fetches optimal swap calldata (`token_in` -> `token_out`) for the target chain using
/// verified free public aggregators (KyberSwap, SushiSwap v7, Li.Fi) with automatic fallback.
pub async fn fetch_swap_quote(
    client: &Client,
    chain: MorphoChainPreset,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    liquidator_contract: Address,
    slippage_bps: u64,
    allowed_routers: &[Address],
) -> Result<SwapQuote> {
    if amount_in.is_zero() {
        bail!("Swap amount_in must be > 0");
    }
    if token_in == token_out {
        return Ok(SwapQuote {
            provider_name: "direct-same-asset".to_string(),
            router: Address::ZERO,
            calldata: Bytes::new(),
            expected_amount_out: amount_in,
        });
    }

    let mut errors: Vec<String> = Vec::new();

    match chain {
        MorphoChainPreset::Katana => {
            match fetch_sushi_v7_quote(
                client,
                chain.chain_id(),
                token_in,
                token_out,
                amount_in,
                liquidator_contract,
                slippage_bps,
            )
            .await
            {
                Ok(q) if is_router_allowed(q.router, allowed_routers) => return Ok(q),
                Ok(q) => errors.push(format!("sushi-v7 router {} not in allowlist", q.router)),
                Err(e) => errors.push(format!("sushi-v7: {e}")),
            }
            match fetch_lifi_quote(
                client,
                chain.chain_id(),
                token_in,
                token_out,
                amount_in,
                liquidator_contract,
                slippage_bps,
            )
            .await
            {
                Ok(q) if is_router_allowed(q.router, allowed_routers) => return Ok(q),
                Ok(q) => errors.push(format!("lifi router {} not in allowlist", q.router)),
                Err(e) => errors.push(format!("lifi: {e}")),
            }
        }
        MorphoChainPreset::WorldChain => {
            match fetch_lifi_quote(
                client,
                chain.chain_id(),
                token_in,
                token_out,
                amount_in,
                liquidator_contract,
                slippage_bps,
            )
            .await
            {
                Ok(q) if is_router_allowed(q.router, allowed_routers) => return Ok(q),
                Ok(q) => errors.push(format!("lifi router {} not in allowlist", q.router)),
                Err(e) => errors.push(format!("lifi: {e}")),
            }
        }
        _ => {
            if let Some(slug) = chain.kyberswap_slug() {
                match fetch_kyberswap_quote(
                    client,
                    slug,
                    token_in,
                    token_out,
                    amount_in,
                    liquidator_contract,
                    slippage_bps,
                )
                .await
                {
                    Ok(q) if is_router_allowed(q.router, allowed_routers) => return Ok(q),
                    Ok(q) => {
                        errors.push(format!("kyberswap router {} not in allowlist", q.router));
                    }
                    Err(e) => {
                        warn!(chain = chain.name(), error = %e, "KyberSwap quote failed; trying Li.Fi fallback");
                        errors.push(format!("kyberswap: {e}"));
                    }
                }
            }
            match fetch_lifi_quote(
                client,
                chain.chain_id(),
                token_in,
                token_out,
                amount_in,
                liquidator_contract,
                slippage_bps,
            )
            .await
            {
                Ok(q) if is_router_allowed(q.router, allowed_routers) => return Ok(q),
                Ok(q) => errors.push(format!("lifi router {} not in allowlist", q.router)),
                Err(e) => errors.push(format!("lifi: {e}")),
            }
        }
    }

    Err(anyhow!(
        "All swap aggregators failed for {}: {}",
        chain.name(),
        errors.join(" | ")
    ))
}

fn is_router_allowed(router: Address, allowed_routers: &[Address]) -> bool {
    if router.is_zero() {
        return false;
    }
    if allowed_routers.is_empty() {
        return true;
    }
    allowed_routers.contains(&router)
}

async fn fetch_kyberswap_quote(
    client: &Client,
    slug: &str,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    liquidator: Address,
    slippage_bps: u64,
) -> Result<SwapQuote> {
    let routes_url = format!(
        "https://aggregator-api.kyberswap.com/{slug}/api/v1/routes?tokenIn={token_in:#x}&tokenOut={token_out:#x}&amountIn={amount_in}"
    );
    let routes_resp: Value = client
        .get(&routes_url)
        .header("x-client-id", "morpho-liq-bot")
        .send()
        .await
        .context("KyberSwap /routes HTTP failed")?
        .error_for_status()
        .context("KyberSwap /routes non-2xx")?
        .json()
        .await
        .context("KyberSwap /routes JSON decode failed")?;

    let route_summary = routes_resp
        .pointer("/data/routeSummary")
        .cloned()
        .ok_or_else(|| anyhow!("KyberSwap /routes missing data.routeSummary"))?;

    let build_url = format!("https://aggregator-api.kyberswap.com/{slug}/api/v1/route/build");
    let build_body = serde_json::json!({
        "routeSummary": route_summary,
        "sender": format!("{liquidator:#x}"),
        "recipient": format!("{liquidator:#x}"),
        "slippageTolerance": slippage_bps.clamp(10, 500),
        "skipSimulateTransaction": true,
    });

    let build_resp: Value = client
        .post(&build_url)
        .header("x-client-id", "morpho-liq-bot")
        .json(&build_body)
        .send()
        .await
        .context("KyberSwap /route/build HTTP failed")?
        .error_for_status()
        .context("KyberSwap /route/build non-2xx")?
        .json()
        .await
        .context("KyberSwap /route/build JSON decode failed")?;

    parse_kyberswap_build_response(&build_resp)
}

fn parse_kyberswap_build_response(val: &Value) -> Result<SwapQuote> {
    let data_obj = val
        .get("data")
        .ok_or_else(|| anyhow!("KyberSwap build response missing 'data'"))?;
    let router_str = data_obj
        .get("routerAddress")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("KyberSwap build missing routerAddress"))?;
    let calldata_hex = data_obj
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("KyberSwap build missing calldata"))?;
    let amount_out_str = data_obj
        .get("amountOut")
        .and_then(|v| v.as_str())
        .unwrap_or("0");

    let router: Address = router_str.parse().context("Invalid KyberSwap routerAddress")?;
    let calldata = parse_hex_bytes(calldata_hex)?;
    let expected_amount_out = U256::from_str_radix(amount_out_str, 10).unwrap_or(U256::ZERO);

    debug!(provider = "kyberswap", router = %router, out = %expected_amount_out, "Fetched swap quote");
    Ok(SwapQuote {
        provider_name: "kyberswap".to_string(),
        router,
        calldata,
        expected_amount_out,
    })
}

async fn fetch_sushi_v7_quote(
    client: &Client,
    chain_id: u64,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    liquidator: Address,
    slippage_bps: u64,
) -> Result<SwapQuote> {
    let max_slippage = (slippage_bps.clamp(10, 500) as f64) / 10_000.0;
    let url = format!(
        "https://api.sushi.com/swap/v7/{chain_id}?tokenIn={token_in:#x}&tokenOut={token_out:#x}&amount={amount_in}&maxSlippage={max_slippage:.4}&sender={liquidator:#x}&recipient={liquidator:#x}"
    );
    let resp: Value = client
        .get(&url)
        .send()
        .await
        .context("SushiSwap v7 HTTP failed")?
        .error_for_status()
        .context("SushiSwap v7 non-2xx")?
        .json()
        .await
        .context("SushiSwap v7 JSON decode failed")?;

    parse_sushi_v7_response(&resp)
}

fn parse_sushi_v7_response(val: &Value) -> Result<SwapQuote> {
    let status = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if !status.eq_ignore_ascii_case("Success") {
        bail!("SushiSwap v7 returned status='{status}'");
    }
    let router_str = val
        .pointer("/tx/to")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("SushiSwap v7 missing tx.to"))?;
    let calldata_hex = val
        .pointer("/tx/data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("SushiSwap v7 missing tx.data"))?;
    let amount_out = val
        .get("assumedAmountOut")
        .and_then(|v| match v {
            Value::String(s) => U256::from_str_radix(s, 10).ok(),
            Value::Number(n) => n.as_u64().map(U256::from),
            _ => None,
        })
        .unwrap_or(U256::ZERO);

    let router: Address = router_str.parse().context("Invalid SushiSwap v7 tx.to")?;
    let calldata = parse_hex_bytes(calldata_hex)?;

    debug!(provider = "sushi-v7", router = %router, out = %amount_out, "Fetched swap quote");
    Ok(SwapQuote {
        provider_name: "sushi-v7".to_string(),
        router,
        calldata,
        expected_amount_out: amount_out,
    })
}

async fn fetch_lifi_quote(
    client: &Client,
    chain_id: u64,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    liquidator: Address,
    slippage_bps: u64,
) -> Result<SwapQuote> {
    let slippage = (slippage_bps.clamp(10, 500) as f64) / 10_000.0;
    let url = format!(
        "https://li.quest/v1/quote?fromChain={chain_id}&toChain={chain_id}&fromToken={token_in:#x}&toToken={token_out:#x}&fromAmount={amount_in}&fromAddress={liquidator:#x}&toAddress={liquidator:#x}&slippage={slippage:.4}"
    );
    let resp: Value = client
        .get(&url)
        .send()
        .await
        .context("Li.Fi quote HTTP failed")?
        .error_for_status()
        .context("Li.Fi quote non-2xx")?
        .json()
        .await
        .context("Li.Fi quote JSON decode failed")?;

    parse_lifi_response(&resp)
}

fn parse_lifi_response(val: &Value) -> Result<SwapQuote> {
    let router_str = val
        .pointer("/transactionRequest/to")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Li.Fi missing transactionRequest.to"))?;
    let calldata_hex = val
        .pointer("/transactionRequest/data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Li.Fi missing transactionRequest.data"))?;
    let amount_out_str = val
        .pointer("/estimate/toAmount")
        .and_then(|v| v.as_str())
        .unwrap_or("0");

    let router: Address = router_str.parse().context("Invalid Li.Fi transactionRequest.to")?;
    let calldata = parse_hex_bytes(calldata_hex)?;
    let expected_amount_out = U256::from_str_radix(amount_out_str, 10).unwrap_or(U256::ZERO);

    debug!(provider = "lifi", router = %router, out = %expected_amount_out, "Fetched swap quote");
    Ok(SwapQuote {
        provider_name: "lifi".to_string(),
        router,
        calldata,
        expected_amount_out,
    })
}

fn parse_hex_bytes(hex_str: &str) -> Result<Bytes> {
    let stripped = hex_str
        .trim()
        .strip_prefix("0x")
        .or_else(|| hex_str.trim().strip_prefix("0X"))
        .unwrap_or(hex_str.trim());
    if stripped.is_empty() {
        return Ok(Bytes::new());
    }
    if stripped.len() % 2 != 0 {
        bail!("Odd hex length in swap calldata");
    }
    let mut out = Vec::with_capacity(stripped.len() / 2);
    for i in (0..stripped.len()).step_by(2) {
        let byte = u8::from_str_radix(&stripped[i..i + 2], 16)
            .with_context(|| format!("Invalid hex byte at offset {i}"))?;
        out.push(byte);
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn parses_kyberswap_sushi_and_lifi_responses() {
        let kyber_json = serde_json::json!({
            "code": 0,
            "data": {
                "routerAddress": "0x6131B5fae19EA4f9D964eAc0408E4408b66337b5",
                "data": "0xdeadbeef",
                "amountOut": "123456789"
            }
        });
        let qk = parse_kyberswap_build_response(&kyber_json).unwrap();
        assert_eq!(qk.router, address!("6131B5fae19EA4f9D964eAc0408E4408b66337b5"));
        assert_eq!(qk.calldata, Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]));
        assert_eq!(qk.expected_amount_out, U256::from(123_456_789u64));

        let sushi_json = serde_json::json!({
            "status": "Success",
            "assumedAmountOut": "999000",
            "tx": {
                "to": "0xac4c6e212a361c968f1725b4d055b47e63f80b75",
                "data": "0x010203"
            }
        });
        let qs = parse_sushi_v7_response(&sushi_json).unwrap();
        assert_eq!(qs.router, address!("ac4c6e212a361c968f1725b4d055b47e63f80b75"));
        assert_eq!(qs.expected_amount_out, U256::from(999_000u64));

        let lifi_json = serde_json::json!({
            "estimate": { "toAmount": "555000" },
            "transactionRequest": {
                "to": "0x1231DEB6f5749EF6cE6943a275A1D3E7486F4EaE",
                "data": "0xaabb"
            }
        });
        let ql = parse_lifi_response(&lifi_json).unwrap();
        assert_eq!(ql.router, address!("1231DEB6f5749EF6cE6943a275A1D3E7486F4EaE"));
        assert_eq!(ql.expected_amount_out, U256::from(555_000u64));
    }
}
