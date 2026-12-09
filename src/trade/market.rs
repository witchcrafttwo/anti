use std::collections::{BTreeMap, HashMap};

use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TickerQuote {
    pub pair: String,
    pub bid: f64,
    pub ask: f64,
    pub last: f64,
    pub vol_24h: f64,
    pub timestamp_ms: u64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candle {
    pub timestamp_ms: u64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Pure arithmetic conversion from UNIX epoch seconds to UTC `(year, month, day)`.
/// Uses Howard Hinnant's civil-from-days algorithm with zero external date crates.
#[allow(dead_code)]
pub fn civil_from_unix(unix_secs: u64) -> (i32, u32, u32) {
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y as i32, m as u32, d as u32)
}

/// Fetches all JPY spot tickers from bitbank (`GET https://public.bitbank.cc/tickers_jpy`) in 1 HTTP call.
pub async fn fetch_bitbank_tickers(client: &Client) -> Result<HashMap<String, TickerQuote>> {
    fetch_bitbank_tickers_from_base(client, "https://public.bitbank.cc").await
}

pub async fn fetch_bitbank_tickers_from_base(
    client: &Client,
    base_url: &str,
) -> Result<HashMap<String, TickerQuote>> {
    let url = format!("{}/tickers_jpy", base_url.trim_end_matches('/'));
    let val: Value = client
        .get(&url)
        .send()
        .await
        .context("bitbank /tickers_jpy request failed")?
        .error_for_status()
        .context("bitbank /tickers_jpy HTTP error")?
        .json()
        .await
        .context("bitbank /tickers_jpy JSON parse failed")?;

    parse_bitbank_tickers_json(&val)
}

pub fn parse_bitbank_tickers_json(val: &Value) -> Result<HashMap<String, TickerQuote>> {
    if val.get("success").and_then(|v| v.as_i64()).unwrap_or(0) != 1 {
        return Err(anyhow!("bitbank /tickers_jpy returned success != 1"));
    }
    let arr = val
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("bitbank /tickers_jpy missing data array"))?;

    let mut out = HashMap::new();
    for item in arr {
        let Some(pair) = item.get("pair").and_then(|v| v.as_str()) else {
            continue;
        };
        let bid = parse_f64_field(item.get("buy"));
        let ask = parse_f64_field(item.get("sell"));
        let last = parse_f64_field(item.get("last"));
        let vol_24h = parse_f64_field(item.get("vol"));
        let timestamp_ms = item
            .get("timestamp")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        if bid > 0.0 && ask > 0.0 && last > 0.0 {
            out.insert(
                pair.to_ascii_lowercase(),
                TickerQuote {
                    pair: pair.to_ascii_lowercase(),
                    bid,
                    ask,
                    last,
                    vol_24h: vol_24h.max(0.0),
                    timestamp_ms,
                },
            );
        }
    }
    Ok(out)
}

/// Fetches real 4-hour historical OHLCV candles from bitbank for 30-day backtesting and EMA/RSI warm-up.
/// Falls back to `{year - 1}` when the current year has fewer than `min_count` candles.
#[allow(dead_code)]
pub async fn fetch_bitbank_4h_candles(
    client: &Client,
    pair: &str,
    now_unix: u64,
    min_count: usize,
) -> Result<Vec<Candle>> {
    let (year, _month, _day) = civil_from_unix(now_unix);
    let mut merged: BTreeMap<u64, Candle> = BTreeMap::new();

    if let Ok(curr) = fetch_year_4h_candles(client, pair, year).await {
        for c in curr {
            merged.insert(c.timestamp_ms, c);
        }
    }
    if merged.len() < min_count {
        if let Ok(prev) = fetch_year_4h_candles(client, pair, year - 1).await {
            for c in prev {
                merged.entry(c.timestamp_ms).or_insert(c);
            }
        }
    }

    if merged.is_empty() {
        return Err(anyhow!("No 4h candles retrieved from bitbank for {pair}"));
    }

    Ok(merged.into_values().collect())
}

#[allow(dead_code)]
async fn fetch_year_4h_candles(client: &Client, pair: &str, year: i32) -> Result<Vec<Candle>> {
    let url = format!("https://public.bitbank.cc/{pair}/candlestick/4hour/{year}");
    let val: Value = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("bitbank 4hour candle request failed for {pair}/{year}"))?
        .error_for_status()
        .with_context(|| format!("bitbank 4hour candle HTTP error for {pair}/{year}"))?
        .json()
        .await
        .with_context(|| format!("bitbank 4hour candle JSON parse failed for {pair}/{year}"))?;

    parse_bitbank_candles_json(&val)
}

#[allow(dead_code)]
pub fn parse_bitbank_candles_json(val: &Value) -> Result<Vec<Candle>> {
    if val.get("success").and_then(|v| v.as_i64()).unwrap_or(0) != 1 {
        return Err(anyhow!("bitbank candlestick returned success != 1"));
    }
    let ohlcv = val
        .pointer("/data/candlestick/0/ohlcv")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("bitbank candlestick missing ohlcv array"))?;

    let mut out = Vec::with_capacity(ohlcv.len());
    for row in ohlcv {
        let Some(cols) = row.as_array() else {
            continue;
        };
        if cols.len() < 6 {
            continue;
        }
        let open = parse_f64_field(Some(&cols[0]));
        let high = parse_f64_field(Some(&cols[1]));
        let low = parse_f64_field(Some(&cols[2]));
        let close = parse_f64_field(Some(&cols[3]));
        let volume = parse_f64_field(Some(&cols[4]));
        let timestamp_ms = cols[5]
            .as_u64()
            .or_else(|| cols[5].as_str().and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(0);

        if close > 0.0 && high > 0.0 && low > 0.0 && timestamp_ms > 0 {
            out.push(Candle {
                timestamp_ms,
                open,
                high,
                low,
                close,
                volume: volume.max(0.0),
            });
        }
    }
    Ok(out)
}

fn parse_f64_field(val: Option<&Value>) -> f64 {
    let Some(v) = val else {
        return 0.0;
    };
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_unix_timestamp_to_exact_utc_civil_date() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1));
        assert_eq!(civil_from_unix(1_709_164_800), (2024, 2, 29)); // leap day
        assert_eq!(civil_from_unix(1_795_651_200), (2026, 11, 26)); // verified 2026-11-26 00:00 UTC
    }

    #[test]
    fn parses_bitbank_tickers_and_4h_candles_cleanly() {
        let tickers_json = serde_json::json!({
            "success": 1,
            "data": [
                {
                    "pair": "eth_jpy",
                    "sell": "271158",
                    "buy": "271157",
                    "last": "271056",
                    "vol": "2815.9694",
                    "timestamp": 1795667700000u64
                }
            ]
        });
        let map = parse_bitbank_tickers_json(&tickers_json).unwrap();
        let eth = &map["eth_jpy"];
        assert!((eth.bid - 271_157.0).abs() < 1e-6);
        assert!((eth.ask - 271_158.0).abs() < 1e-6);
        assert!((eth.last - 271_056.0).abs() < 1e-6);

        let candles_json = serde_json::json!({
            "success": 1,
            "data": {
                "candlestick": [
                    {
                        "type": "4hour",
                        "ohlcv": [
                            ["269295", "271507", "269204", "271130", "140.6243", 1795651200000u64],
                            ["271060", "274826", "270100", "271118", "31.7963", 1795665600000u64]
                        ]
                    }
                ]
            }
        });
        let candles = parse_bitbank_candles_json(&candles_json).unwrap();
        assert_eq!(candles.len(), 2);
        assert!((candles[0].open - 269_295.0).abs() < 1e-6);
        assert!((candles[1].close - 271_118.0).abs() < 1e-6);
    }
}
