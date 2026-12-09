use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

const BITBANK_PRIVATE_BASE: &str = "https://api.bitbank.cc";
const BITBANK_PUBLIC_BASE: &str = "https://public.bitbank.cc";
const ACCESS_TIME_WINDOW_MS: &str = "15000";
/// Keep ACCESS-REQUEST-TIME slightly behind bitbank server time so we never trigger 20034 (future timestamp)
/// while staying comfortably inside the 15,000 ms ACCESS-TIME-WINDOW.
const CLOCK_SAFETY_LAG_MS: i64 = 500;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Pure-Rust FIPS 180-4 SHA-256 implementation (avoids extra crates in offline build).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Pure-Rust RFC 2104 HMAC-SHA256 returning lowercase 64-char hex digest.
pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut o_key_pad = [0x5cu8; 64];
    let mut i_key_pad = [0x36u8; 64];
    for i in 0..64 {
        o_key_pad[i] ^= k_block[i];
        i_key_pad[i] ^= k_block[i];
    }

    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&i_key_pad);
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);

    let mut outer = [0u8; 96];
    outer[..64].copy_from_slice(&o_key_pad);
    outer[64..].copy_from_slice(&inner_hash);
    let final_hash = sha256(&outer);

    let mut hex = String::with_capacity(64);
    for b in final_hash {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(Debug, Clone)]
pub struct BitbankApiError {
    pub code: i64,
    pub hint: &'static str,
}

impl std::fmt::Display for BitbankApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bitbank error code {}: {}", self.code, self.hint)
    }
}

impl std::error::Error for BitbankApiError {}

/// Returns `Some(code)` only when bitbank explicitly rejected the request prior to creating/executing an order.
/// Network errors, 5xx errors, timeouts, and 50009/50010 return `None` so callers reconcile exchange state first.
pub fn is_definite_rejection_error(err: &anyhow::Error) -> Option<i64> {
    err.downcast_ref::<BitbankApiError>()
        .map(|e| e.code)
        .filter(|&code| matches!(code, 40001..=40099 | 60001..=60020 | 70009))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetBalance {
    pub asset: String,
    pub free_amount: f64,
    pub locked_amount: f64,
    pub onhand_amount: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BitbankOrder {
    pub order_id: u64,
    pub pair: String,
    pub side: String,
    pub order_type: String,
    pub status: String,
    pub price: f64,
    pub start_amount: f64,
    pub executed_amount: f64,
    pub remaining_amount: f64,
    pub average_price: f64,
    #[serde(default)]
    pub ordered_at_ms: u64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BitbankTrade {
    pub trade_id: u64,
    pub pair: String,
    pub order_id: u64,
    pub side: String,
    pub order_type: String,
    pub amount: f64,
    pub price: f64,
    pub maker_taker: String,
    pub executed_at_ms: u64,
}

#[derive(Clone)]
pub struct BitbankPrivateClient {
    http: Client,
    api_key: String,
    api_secret: String,
    private_base_url: String,
    public_base_url: String,
    clock_offset_ms: Arc<AtomicI64>,
    last_req_time_ms: Arc<AtomicU64>,
}

impl BitbankPrivateClient {
    pub fn new(http: Client, api_key: String, api_secret: String) -> Self {
        Self {
            http,
            api_key,
            api_secret,
            private_base_url: BITBANK_PRIVATE_BASE.to_string(),
            public_base_url: BITBANK_PUBLIC_BASE.to_string(),
            clock_offset_ms: Arc::new(AtomicI64::new(-CLOCK_SAFETY_LAG_MS)),
            last_req_time_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub fn with_base_urls(
        http: Client,
        api_key: String,
        api_secret: String,
        private_base_url: String,
        public_base_url: String,
    ) -> Self {
        Self {
            http,
            api_key,
            api_secret,
            private_base_url,
            public_base_url,
            clock_offset_ms: Arc::new(AtomicI64::new(0)),
            last_req_time_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn sign_get_message(req_time_ms: &str, time_window_ms: &str, path_and_query: &str) -> String {
        format!("{req_time_ms}{time_window_ms}{path_and_query}")
    }

    pub fn sign_post_message(req_time_ms: &str, time_window_ms: &str, raw_body: &str) -> String {
        format!("{req_time_ms}{time_window_ms}{raw_body}")
    }

    fn adjusted_now_ms(&self) -> u64 {
        let local = unix_now_ms() as i64;
        let offset = self.clock_offset_ms.load(Ordering::Relaxed);
        let raw = local.saturating_add(offset).max(1) as u64;
        let mut prev = self.last_req_time_ms.load(Ordering::Relaxed);
        loop {
            let next = if raw > prev { raw } else { prev.saturating_add(1) };
            match self.last_req_time_ms.compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    fn update_clock_offset_from_server_ms(&self, server_ms: u64, force: bool) {
        let local = unix_now_ms() as i64;
        let new_offset = (server_ms as i64)
            .saturating_sub(local)
            .saturating_sub(CLOCK_SAFETY_LAG_MS);
        let prev = self.clock_offset_ms.load(Ordering::Relaxed);
        if force || (new_offset - prev).abs() >= 1500 {
            self.clock_offset_ms.store(new_offset, Ordering::Relaxed);
            if force || new_offset < prev {
                self.last_req_time_ms.store(0, Ordering::Relaxed);
            }
        }
    }

    async fn sync_clock_from_public_ticker(&self) {
        let clock_url = format!(
            "{}/btc_jpy/ticker",
            self.public_base_url.trim_end_matches('/')
        );
        if let Ok(resp) = self.http.get(&clock_url).send().await {
            let date_header_ms = resp
                .headers()
                .get("date")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_http_date_ms);
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(ts) = val.pointer("/data/timestamp").and_then(|v| v.as_u64()) {
                    self.update_clock_offset_from_server_ms(ts, true);
                    return;
                }
            }
            if let Some(server_ms) = date_header_ms {
                self.update_clock_offset_from_server_ms(server_ms, true);
            }
        }
    }

    async fn signed_get(&self, path_and_query: &str) -> Result<Value> {
        let url = format!(
            "{}{}",
            self.private_base_url.trim_end_matches('/'),
            path_and_query
        );
        for attempt in 0..2 {
            let req_time = self.adjusted_now_ms().to_string();
            let message = Self::sign_get_message(&req_time, ACCESS_TIME_WINDOW_MS, path_and_query);
            let signature = hmac_sha256_hex(self.api_secret.as_bytes(), message.as_bytes());

            let resp = self
                .http
                .get(&url)
                .header("ACCESS-KEY", &self.api_key)
                .header("ACCESS-REQUEST-TIME", &req_time)
                .header("ACCESS-TIME-WINDOW", ACCESS_TIME_WINDOW_MS)
                .header("ACCESS-SIGNATURE", &signature)
                .send()
                .await
                .with_context(|| format!("bitbank GET {path_and_query} failed"))?;

            let status = resp.status();
            let date_ms = resp
                .headers()
                .get("date")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_http_date_ms);

            let raw = resp
                .text()
                .await
                .with_context(|| format!("bitbank GET {path_and_query} read failed"))?;
            let val: Value = serde_json::from_str(&raw).map_err(|err| {
                let preview: String = raw.chars().take(200).collect();
                anyhow!("bitbank GET {path_and_query} HTTP {status} invalid JSON: {err} ({preview})")
            })?;

            if let Some(code) = bitbank_error_code(&val) {
                if matches!(code, 20034 | 20035) && attempt == 0 {
                    if let Some(ms) = date_ms {
                        self.update_clock_offset_from_server_ms(ms, true);
                    } else {
                        self.sync_clock_from_public_ticker().await;
                    }
                    warn!(
                        code,
                        offset_ms = self.clock_offset_ms.load(Ordering::Relaxed),
                        path = path_and_query,
                        "bitbank clock drift detected; synced to server time and retrying GET"
                    );
                    continue;
                }
            } else if !status.is_success() {
                let preview: String = raw.chars().take(200).collect();
                return Err(anyhow!("bitbank GET {path_and_query} HTTP {status}: {preview}"));
            } else if let Some(ms) = date_ms {
                self.update_clock_offset_from_server_ms(ms, false);
            }

            return check_bitbank_success(val);
        }
        Err(anyhow!("bitbank GET {path_and_query} failed after clock sync retry"))
    }

    async fn signed_post(&self, path: &str, raw_body: String) -> Result<Value> {
        let url = format!("{}{}", self.private_base_url.trim_end_matches('/'), path);
        for attempt in 0..2 {
            let req_time = self.adjusted_now_ms().to_string();
            let message = Self::sign_post_message(&req_time, ACCESS_TIME_WINDOW_MS, &raw_body);
            let signature = hmac_sha256_hex(self.api_secret.as_bytes(), message.as_bytes());

            let resp = self
                .http
                .post(&url)
                .header("Content-Type", "application/json")
                .header("ACCESS-KEY", &self.api_key)
                .header("ACCESS-REQUEST-TIME", &req_time)
                .header("ACCESS-TIME-WINDOW", ACCESS_TIME_WINDOW_MS)
                .header("ACCESS-SIGNATURE", &signature)
                .body(raw_body.clone())
                .send()
                .await
                .with_context(|| format!("bitbank POST {path} failed"))?;

            let status = resp.status();
            let date_ms = resp
                .headers()
                .get("date")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_http_date_ms);

            let raw = resp
                .text()
                .await
                .with_context(|| format!("bitbank POST {path} read failed"))?;
            let val: Value = serde_json::from_str(&raw).map_err(|err| {
                let preview: String = raw.chars().take(200).collect();
                anyhow!("bitbank POST {path} HTTP {status} invalid JSON: {err} ({preview})")
            })?;

            if let Some(code) = bitbank_error_code(&val) {
                if matches!(code, 20034 | 20035) && attempt == 0 {
                    if let Some(ms) = date_ms {
                        self.update_clock_offset_from_server_ms(ms, true);
                    } else {
                        self.sync_clock_from_public_ticker().await;
                    }
                    warn!(
                        code,
                        offset_ms = self.clock_offset_ms.load(Ordering::Relaxed),
                        path,
                        "bitbank clock drift detected; synced to server time and retrying POST"
                    );
                    continue;
                }
            } else if !status.is_success() {
                let preview: String = raw.chars().take(200).collect();
                return Err(anyhow!("bitbank POST {path} HTTP {status}: {preview}"));
            } else if let Some(ms) = date_ms {
                self.update_clock_offset_from_server_ms(ms, false);
            }

            return check_bitbank_success(val);
        }
        Err(anyhow!("bitbank POST {path} failed after clock sync retry"))
    }

    pub async fn fetch_assets(&self) -> Result<HashMap<String, AssetBalance>> {
        let val = self.signed_get("/v1/user/assets").await?;
        parse_assets_json(&val)
    }

    pub async fn fetch_active_orders(&self, pair: &str) -> Result<Vec<BitbankOrder>> {
        let path = format!("/v1/user/spot/active_orders?pair={pair}");
        let val = self.signed_get(&path).await?;
        parse_orders_array_json(&val)
    }

    pub async fn fetch_order(&self, pair: &str, order_id: u64) -> Result<BitbankOrder> {
        let path = format!("/v1/user/spot/order?pair={pair}&order_id={order_id}");
        let val = self.signed_get(&path).await?;
        let data = val
            .get("data")
            .ok_or_else(|| anyhow!("bitbank order response missing data"))?;
        parse_single_order_json(data)
    }

    pub async fn fetch_trade_history(
        &self,
        pair: &str,
        since_ms: Option<u64>,
        count: Option<u32>,
    ) -> Result<Vec<BitbankTrade>> {
        let mut path = format!("/v1/user/spot/trade_history?pair={pair}");
        if let Some(c) = count {
            path.push_str(&format!("&count={c}"));
        }
        if let Some(s) = since_ms {
            path.push_str(&format!("&since={s}"));
        }
        let val = self.signed_get(&path).await?;
        parse_trades_array_json(&val)
    }

    pub async fn place_limit_order(
        &self,
        pair: &str,
        side: &str,
        price_str: &str,
        amount: f64,
        post_only: bool,
    ) -> Result<BitbankOrder> {
        let amount_str = format_bitbank_amount(amount);
        if amount_str == "0.0000" {
            return Err(anyhow!(
                "bitbank order amount rounds down to 0.0000 (raw={amount})"
            ));
        }
        let body = serde_json::json!({
            "pair": pair,
            "amount": amount_str,
            "price": price_str,
            "side": side,
            "type": "limit",
            "post_only": post_only,
        })
        .to_string();
        let val = self.signed_post("/v1/user/spot/order", body).await?;
        let data = val
            .get("data")
            .ok_or_else(|| anyhow!("bitbank place limit response missing data"))?;
        parse_single_order_json(data)
    }

    pub async fn place_market_order(
        &self,
        pair: &str,
        side: &str,
        amount: f64,
    ) -> Result<BitbankOrder> {
        let amount_str = format_bitbank_amount(amount);
        if amount_str == "0.0000" {
            return Err(anyhow!(
                "bitbank order amount rounds down to 0.0000 (raw={amount})"
            ));
        }
        let body = serde_json::json!({
            "pair": pair,
            "amount": amount_str,
            "side": side,
            "type": "market",
        })
        .to_string();
        let val = self.signed_post("/v1/user/spot/order", body).await?;
        let data = val
            .get("data")
            .ok_or_else(|| anyhow!("bitbank place market response missing data"))?;
        parse_single_order_json(data)
    }

    pub async fn cancel_order(&self, pair: &str, order_id: u64) -> Result<Option<BitbankOrder>> {
        let body = serde_json::json!({
            "pair": pair,
            "order_id": order_id,
        })
        .to_string();
        let val = self.signed_post("/v1/user/spot/cancel_order", body).await?;
        Ok(val
            .get("data")
            .and_then(|data| parse_single_order_json(data).ok()))
    }
}

fn bitbank_error_code(val: &Value) -> Option<i64> {
    if val.get("success").and_then(|v| v.as_i64()) == Some(1) {
        return None;
    }
    val.pointer("/data/code").and_then(|v| v.as_i64())
}

fn check_bitbank_success(val: Value) -> Result<Value> {
    if val.get("success").and_then(|v| v.as_i64()) == Some(1) {
        return Ok(val);
    }
    let code = val
        .pointer("/data/code")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    let hint = match code {
        20001..=20005 => "APIキー認証または権限（参照・取引権限）を確認してください",
        20034 | 20035 => "時刻ズレ (ACCESS-REQUEST-TIME) — PC/Docker の時計と bitbank サーバー時刻がずれています",
        50009 | 50010 => "取引所システム混雑中（一時エラー）",
        60001 => "日本円または仮想通貨の残高が不足しています",
        60004 => "注文価格または数量の刻み値が範囲外です",
        60009 => "注文数が上限に達しています",
        70009 => "post_only 指値注文が即約定価格だったため保護キャンセルされました",
        50026 | 50027 => "注文は既に約定済みまたはキャンセル済みです",
        _ => "bitbank API エラー",
    };
    Err(anyhow::Error::new(BitbankApiError { code, hint }))
}

pub fn parse_assets_json(val: &Value) -> Result<HashMap<String, AssetBalance>> {
    let arr = val
        .pointer("/data/assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("bitbank /v1/user/assets missing data.assets array"))?;
    let mut out = HashMap::new();
    for item in arr {
        let Some(asset) = item.get("asset").and_then(|v| v.as_str()) else {
            continue;
        };
        let free_amount = parse_num(item.get("free_amount"));
        let locked_amount = parse_num(item.get("locked_amount"));
        let onhand_amount = parse_num(item.get("onhand_amount"));
        out.insert(
            asset.to_ascii_lowercase(),
            AssetBalance {
                asset: asset.to_ascii_lowercase(),
                free_amount,
                locked_amount,
                onhand_amount,
            },
        );
    }
    Ok(out)
}

pub fn parse_orders_array_json(val: &Value) -> Result<Vec<BitbankOrder>> {
    let arr = val
        .pointer("/data/orders")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("bitbank orders response missing data.orders array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match parse_single_order_json(item) {
            Ok(ord) => out.push(ord),
            Err(err) => warn!(error = %err, "Skipping malformed bitbank order entry"),
        }
    }
    Ok(out)
}

pub fn parse_single_order_json(v: &Value) -> Result<BitbankOrder> {
    let order_id = v
        .get("order_id")
        .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
        .ok_or_else(|| anyhow!("Missing order_id in bitbank order JSON"))?;
    Ok(BitbankOrder {
        order_id,
        pair: v
            .get("pair")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        side: v
            .get("side")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        order_type: v
            .get("type")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        status: v
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_ascii_uppercase(),
        price: parse_num(v.get("price")),
        start_amount: parse_num(v.get("start_amount")),
        executed_amount: parse_num(v.get("executed_amount")),
        remaining_amount: parse_num(v.get("remaining_amount")),
        average_price: parse_num(v.get("average_price")),
        ordered_at_ms: parse_u64_field(v.get("ordered_at")).unwrap_or(0),
    })
}

pub fn parse_trades_array_json(val: &Value) -> Result<Vec<BitbankTrade>> {
    let arr = val
        .pointer("/data/trades")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("bitbank trade_history response missing data.trades array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(trade_id) = parse_u64_field(item.get("trade_id")) else {
            continue;
        };
        let Some(order_id) = parse_u64_field(item.get("order_id")) else {
            continue;
        };
        out.push(BitbankTrade {
            trade_id,
            pair: item
                .get("pair")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            order_id,
            side: item
                .get("side")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            order_type: item
                .get("type")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            amount: parse_num(item.get("amount")),
            price: parse_num(item.get("price")),
            maker_taker: item
                .get("maker_taker")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            executed_at_ms: parse_u64_field(item.get("executed_at")).unwrap_or(0),
        });
    }
    Ok(out)
}

fn parse_u64_field(val: Option<&Value>) -> Option<u64> {
    val.and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
}

pub fn format_bitbank_amount(amount: f64) -> String {
    if !amount.is_finite() || amount <= 0.0 {
        return "0.0000".to_string();
    }
    let floored = (amount * 10_000.0 + 1e-9).floor() / 10_000.0;
    format!("{floored:.4}")
}

fn parse_num(val: Option<&Value>) -> f64 {
    let Some(v) = val else {
        return 0.0;
    };
    if v.is_null() {
        return 0.0;
    }
    if let Some(n) = v
        .as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
    {
        return n;
    }
    warn!(raw = %v, "Failed parsing numeric field in bitbank response; defaulting to 0.0");
    0.0
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parses an RFC 1123 HTTP `Date` header (e.g. `Thu, 26 Nov 2026 17:05:45 GMT`) into Unix ms.
pub fn parse_http_date_ms(header: &str) -> Option<u64> {
    let parts: Vec<&str> = header.split_whitespace().collect();
    // Expect: ["Thu,", "26", "Nov", "2026", "17:05:45", "GMT"]
    if parts.len() < 6 {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let mut hms = parts[4].split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if day == 0 || day > 31 || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64) * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(total_secs * 1_000)
}

/// Howard Hinnant's exact civil-to-days-since-1970-01-01 algorithm.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = (m as i64 + if m > 2 { -3 } else { 9 }) as u64;
    let doy = (153 * m_adj + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    #[test]
    fn matches_nist_sha256_vectors() {
        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn matches_rfc_4231_hmac_sha256_vectors() {
        // Test Case 1
        let key1 = [0x0bu8; 20];
        let data1 = b"Hi There";
        assert_eq!(
            hmac_sha256_hex(&key1, data1),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // Test Case 2
        let key2 = b"Jefe";
        let data2 = b"what do ya want for nothing?";
        assert_eq!(
            hmac_sha256_hex(key2, data2),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn builds_official_bitbank_access_time_window_signing_strings() {
        assert_eq!(
            BitbankPrivateClient::sign_get_message("1721121776490", "5000", "/v1/user/assets"),
            "17211217764905000/v1/user/assets"
        );
        assert_eq!(
            BitbankPrivateClient::sign_post_message(
                "1721121776490",
                "5000",
                r#"{"pair":"eth_jpy","side":"buy"}"#,
            ),
            r#"17211217764905000{"pair":"eth_jpy","side":"buy"}"#
        );
    }

    #[test]
    fn parses_assets_orders_and_bitbank_error_codes() {
        let assets_val = serde_json::json!({
            "success": 1,
            "data": {
                "assets": [
                    { "asset": "jpy", "free_amount": "5200.5", "locked_amount": "1000.0", "onhand_amount": "6200.5" },
                    { "asset": "eth", "free_amount": "0.0125", "locked_amount": "0.0050", "onhand_amount": "0.0175" }
                ]
            }
        });
        let assets = parse_assets_json(&assets_val).unwrap();
        assert!((assets["jpy"].free_amount - 5200.5).abs() < 1e-6);
        assert!((assets["eth"].onhand_amount - 0.0175).abs() < 1e-9);

        let orders_val = serde_json::json!({
            "success": 1,
            "data": {
                "orders": [
                    {
                        "order_id": 987654321u64,
                        "pair": "eth_jpy",
                        "side": "buy",
                        "type": "limit",
                        "status": "UNFILLED",
                        "price": "265000",
                        "start_amount": "0.0020",
                        "executed_amount": "0.0000",
                        "remaining_amount": "0.0020",
                        "average_price": "0"
                    }
                ]
            }
        });
        let orders = parse_orders_array_json(&orders_val).unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].order_id, 987654321);
        assert_eq!(orders[0].status, "UNFILLED");

        let err_val = serde_json::json!({ "success": 0, "data": { "code": 70009 } });
        let err = check_bitbank_success(err_val).unwrap_err().to_string();
        assert!(err.contains("70009"));
        assert!(err.contains("post_only"));

        let err_clock = serde_json::json!({ "success": 0, "data": { "code": 20034 } });
        let err_c = check_bitbank_success(err_clock).unwrap_err().to_string();
        assert!(err_c.contains("20034"));
        assert!(err_c.contains("ACCESS-REQUEST-TIME"));
    }

    #[test]
    fn parses_rfc1123_http_date_to_unix_ms() {
        assert_eq!(parse_http_date_ms("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date_ms("Thu, 26 Nov 2026 17:05:45 GMT"),
            Some(1_795_712_745_000)
        );
        assert_eq!(
            parse_http_date_ms("Thu, 29 Feb 2024 12:30:15 GMT"),
            Some(1_709_209_815_000)
        );
    }

    #[test]
    fn formats_bitbank_amount_with_floor_and_epsilon() {
        assert_eq!(format_bitbank_amount(0.00129), "0.0012");
        assert_eq!(format_bitbank_amount(0.0018), "0.0018");
        assert_eq!(format_bitbank_amount(0.0003 * 3.0), "0.0009");
        assert_eq!(format_bitbank_amount(0.0), "0.0000");
        assert_eq!(format_bitbank_amount(-1.0), "0.0000");
        assert_eq!(format_bitbank_amount(f64::NAN), "0.0000");
    }

    #[test]
    fn adjusted_now_ms_is_strictly_monotonic_and_resets_on_forced_sync() {
        let client = BitbankPrivateClient::new(Client::new(), "k".into(), "s".into());
        let mut prev = client.adjusted_now_ms();
        for _ in 0..10 {
            let next = client.adjusted_now_ms();
            assert!(next > prev, "expected {next} > {prev}");
            prev = next;
        }
        client.update_clock_offset_from_server_ms(unix_now_ms().saturating_sub(10_000), true);
        assert_eq!(client.last_req_time_ms.load(Ordering::Relaxed), 0);
        let synced = client.adjusted_now_ms();
        assert!(synced < prev);
    }
}
