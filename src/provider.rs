use alloy::providers::{DynProvider, Provider, ProviderBuilder, WsConnect};
use anyhow::{Context, Result};

/// Connects to the WebSocket RPC endpoint and returns a type-erased `DynProvider`.
pub async fn connect_ws_provider(wss_url: &str) -> Result<DynProvider> {
    let ws = WsConnect::new(wss_url);
    let provider = ProviderBuilder::new()
        .connect_ws(ws)
        .await
        .context("Failed to establish WebSocket RPC connection")?;
    Ok(provider.erased())
}

/// Connects to an optional HTTP RPC endpoint for offloading read/log queries.
pub fn connect_http_provider(http_url: &str) -> Result<DynProvider> {
    let url = http_url
        .parse()
        .with_context(|| format!("Invalid RPC_HTTP_URL: {http_url}"))?;
    let provider = ProviderBuilder::new().connect_http(url);
    Ok(provider.erased())
}
