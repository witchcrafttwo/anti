use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const BITBANK_PRIVATE_BASE: &str = "https://api.bitbank.cc";
const ACCESS_TIME_WINDOW_MS: &str = "5000";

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

    for chunk in padded.chunks_exact(64) {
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
}

#[derive(Clone)]
pub struct BitbankPrivateClient {
    http: Client,
    api_key: String,
    api_secret: String,
}

impl BitbankPrivateClient {
    pub fn new(http: Client, api_key: String, api_secret: String) -> Self {
        Self {
            http,
            api_key,
            api_secret,
        }
    }

    pub fn sign_get_message(req_time_ms: &str, time_window_ms: &str, path_and_query: &str) -> String {
        format!("{req_time_ms}{time_window_ms}{path_and_query}")
    }

    pub fn sign_post_message(req_time_ms: &str, time_window_ms: &str, raw_body: &str) -> String {
        format!("{req_time_ms}{time_window_ms}{raw_body}")
    }

    async fn signed_get(&self, path_and_query: &str) -> Result<Value> {
        let req_time = unix_now_ms().to_string();
        let message = Self::sign_get_message(&req_time, ACCESS_TIME_WINDOW_MS, path_and_query);
        let signature = hmac_sha256_hex(self.api_secret.as_bytes(), message.as_bytes());
        let url = format!("{BITBANK_PRIVATE_BASE}{path_and_query}");

        let val: Value = self
            .http
            .get(&url)
            .header("ACCESS-KEY", &self.api_key)
            .header("ACCESS-REQUEST-TIME", &req_time)
            .header("ACCESS-TIME-WINDOW", ACCESS_TIME_WINDOW_MS)
            .header("ACCESS-SIGNATURE", &signature)
            .send()
            .await
            .with_context(|| format!("bitbank GET {path_and_query} failed"))?
            .json()
            .await
            .with_context(|| format!("bitbank GET {path_and_query} invalid JSON"))?;

        check_bitbank_success(val)
    }

    async fn signed_post(&self, path: &str, raw_body: String) -> Result<Value> {
        let req_time = unix_now_ms().to_string();
        let message = Self::sign_post_message(&req_time, ACCESS_TIME_WINDOW_MS, &raw_body);
        let signature = hmac_sha256_hex(self.api_secret.as_bytes(), message.as_bytes());
        let url = format!("{BITBANK_PRIVATE_BASE}{path}");

        let val: Value = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("ACCESS-KEY", &self.api_key)
            .header("ACCESS-REQUEST-TIME", &req_time)
            .header("ACCESS-TIME-WINDOW", ACCESS_TIME_WINDOW_MS)
            .header("ACCESS-SIGNATURE", &signature)
            .body(raw_body)
            .send()
            .await
            .with_context(|| format!("bitbank POST {path} failed"))?
            .json()
            .await
            .with_context(|| format!("bitbank POST {path} invalid JSON"))?;

        check_bitbank_success(val)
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

    pub async fn place_limit_order(
        &self,
        pair: &str,
        side: &str,
        price_jpy: u64,
        amount: f64,
        post_only: bool,
    ) -> Result<BitbankOrder> {
        let body = serde_json::json!({
            "pair": pair,
            "amount": format!("{amount:.4}"),
            "price": price_jpy.to_string(),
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
        let body = serde_json::json!({
            "pair": pair,
            "amount": format!("{amount:.4}"),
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

    pub async fn cancel_order(&self, pair: &str, order_id: u64) -> Result<()> {
        let body = serde_json::json!({
            "pair": pair,
            "order_id": order_id,
        })
        .to_string();
        let _ = self.signed_post("/v1/user/spot/cancel_order", body).await?;
        Ok(())
    }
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
        50009 | 50010 => "取引所システム混雑中（一時エラー）",
        60001 => "日本円または仮想通貨の残高が不足しています",
        60004 => "注文価格または数量の刻み値が範囲外です",
        60009 => "注文数が上限に達しています",
        70009 => "post_only 指値注文が即約定価格だったため保護キャンセルされました",
        50026 | 50027 => "注文は既に約定済みまたはキャンセル済みです",
        _ => "bitbank API エラー",
    };
    Err(anyhow!("bitbank error code {code}: {hint}"))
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
        if let Ok(ord) = parse_single_order_json(item) {
            out.push(ord);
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
    })
}

fn parse_num(val: Option<&Value>) -> f64 {
    let Some(v) = val else {
        return 0.0;
    };
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
    }
}
