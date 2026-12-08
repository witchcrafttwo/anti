use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::future::join_all;
use serde::Serialize;
use tokio::sync::RwLock;
use tracing::warn;

use crate::dashboard::format_unix_ms_jst;

const CACHE_TTL_SECS: u64 = 300;
const MANUAL_REFRESH_COOLDOWN_SECS: u64 = 15;
const MAX_ITEMS_PER_SOURCE: usize = 10;
const MAX_TOTAL_ITEMS: usize = 45;

struct FeedSource {
    name: &'static str,
    url: &'static str,
    lang: &'static str,
    category: &'static str,
}

const NEWS_SOURCES: &[FeedSource] = &[
    FeedSource {
        name: "CoinPost",
        url: "https://coinpost.jp/?feed=rss2",
        lang: "ja",
        category: "crypto",
    },
    FeedSource {
        name: "CRYPTO TIMES",
        url: "https://crypto-times.jp/feed/",
        lang: "ja",
        category: "crypto",
    },
    FeedSource {
        name: "CoinDesk",
        url: "https://www.coindesk.com/arc/outboundfeeds/rss/",
        lang: "en",
        category: "crypto",
    },
    FeedSource {
        name: "CNBC Finance",
        url: "https://www.cnbc.com/id/10000664/device/rss/rss.html",
        lang: "en",
        category: "macro",
    },
    FeedSource {
        name: "FRB (FOMC)",
        url: "https://www.federalreserve.gov/feeds/press_monetary.xml",
        lang: "en",
        category: "macro",
    },
    FeedSource {
        name: "NHK 経済",
        url: "https://www3.nhk.or.jp/rss/news/cat5.xml",
        lang: "ja",
        category: "macro",
    },
];

const FEAR_GREED_URL: &str = "https://api.alternative.me/fng/?limit=2";

#[derive(Debug, Clone, Serialize)]
pub struct FearGreedTelemetry {
    pub value: u32,
    pub classification: String,
    pub classification_ja: String,
    pub prev_value: Option<u32>,
    pub delta: Option<i32>,
    pub updated_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct NewsItem {
    pub title: String,
    pub link: String,
    pub source: String,
    pub lang: String,
    pub category: String,
    pub published_unix: u64,
    pub published_jst: String,
    pub is_high_impact: bool,
    pub impact_tags: Vec<String>,
    pub coins: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NewsFeedSnapshot {
    pub fetched_at_unix: u64,
    pub fetched_at_jst: String,
    pub fear_greed: Option<FearGreedTelemetry>,
    pub items: Vec<NewsItem>,
    pub sources_ok: usize,
    pub sources_total: usize,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct NewsAggregator {
    client: reqwest::Client,
    cache: Arc<RwLock<Option<NewsFeedSnapshot>>>,
}

impl Default for NewsAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl NewsAggregator {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(7))
            .user_agent("CryptoBotDashboard/1.0 (+https://localhost)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            cache: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn get_snapshot(&self, force_refresh: bool) -> NewsFeedSnapshot {
        let now = unix_now_secs();
        {
            let guard = self.cache.read().await;
            if let Some(cached) = guard.as_ref() {
                let age = now.saturating_sub(cached.fetched_at_unix);
                if (!force_refresh && age < CACHE_TTL_SECS)
                    || (force_refresh && age < MANUAL_REFRESH_COOLDOWN_SECS)
                {
                    return cached.clone();
                }
            }
        }

        let mut snap = self.fetch_fresh().await;
        let mut guard = self.cache.write().await;
        if snap.sources_ok == 0 && snap.items.is_empty() {
            if let Some(prev) = guard.as_ref() {
                if !prev.items.is_empty() {
                    snap.items = prev.items.clone();
                    if snap.fear_greed.is_none() {
                        snap.fear_greed = prev.fear_greed.clone();
                    }
                    snap.warnings
                        .push("全ソース取得失敗のため前回キャッシュ記事を保持中".to_string());
                    snap.fetched_at_unix = now.saturating_sub(CACHE_TTL_SECS.saturating_sub(60));
                }
            }
        }
        *guard = Some(snap.clone());
        snap
    }

    async fn fetch_fresh(&self) -> NewsFeedSnapshot {
        let now = unix_now_secs();
        let fg_fut = fetch_fear_greed(&self.client);
        let feed_futs = NEWS_SOURCES
            .iter()
            .map(|src| fetch_single_feed(&self.client, src));
        let (fg_res, feed_results) = tokio::join!(fg_fut, join_all(feed_futs));

        let mut warnings = Vec::new();
        let fear_greed = match fg_res {
            Ok(fg) => Some(fg),
            Err(err) => {
                warn!(error = %err, "Fear & Greed fetch failed");
                warnings.push(format!("Fear & Greed 取得失敗: {err}"));
                None
            }
        };

        let mut sources_ok = 0usize;
        let mut all_items: Vec<NewsItem> = Vec::new();
        for (src, res) in NEWS_SOURCES.iter().zip(feed_results) {
            match res {
                Ok(items) => {
                    sources_ok += 1;
                    all_items.extend(items);
                }
                Err(err) => {
                    warn!(source = src.name, error = %err, "News feed fetch failed");
                    warnings.push(format!("{} 取得失敗", src.name));
                }
            }
        }

        // Sort newest first and deduplicate by normalized title/link
        all_items.sort_by(|a, b| {
            b.published_unix
                .cmp(&a.published_unix)
                .then_with(|| b.is_high_impact.cmp(&a.is_high_impact))
        });

        let mut seen = HashSet::new();
        let mut deduped = Vec::with_capacity(all_items.len().min(MAX_TOTAL_ITEMS));
        for item in all_items {
            let key = item.title.trim().to_ascii_lowercase();
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            deduped.push(item);
            if deduped.len() >= MAX_TOTAL_ITEMS {
                break;
            }
        }

        NewsFeedSnapshot {
            fetched_at_unix: now,
            fetched_at_jst: format_unix_ms_jst(now * 1000),
            fear_greed,
            items: deduped,
            sources_ok,
            sources_total: NEWS_SOURCES.len(),
            warnings,
        }
    }
}

async fn fetch_fear_greed(client: &reqwest::Client) -> Result<FearGreedTelemetry, String> {
    let val: serde_json::Value = client
        .get(FEAR_GREED_URL)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let arr = val
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing data array".to_string())?;
    let first = arr.first().ok_or_else(|| "empty data array".to_string())?;
    let value: u32 = first
        .get("value")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "invalid value".to_string())?;
    let classification = first
        .get("value_classification")
        .and_then(|v| v.as_str())
        .unwrap_or("Neutral")
        .to_string();
    let updated_unix: u64 = first
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(unix_now_secs);
    let prev_value: Option<u32> = arr
        .get(1)
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok());
    let delta = prev_value.map(|p| value as i32 - p as i32);

    let classification_ja = match classification.to_ascii_lowercase().as_str() {
        "extreme fear" => "極度の恐怖",
        "fear" => "恐怖",
        "neutral" => "中立",
        "greed" => "強欲",
        "extreme greed" => "極度の強欲",
        _ => "中立",
    }
    .to_string();

    Ok(FearGreedTelemetry {
        value,
        classification,
        classification_ja,
        prev_value,
        delta,
        updated_unix,
    })
}

async fn fetch_single_feed(
    client: &reqwest::Client,
    src: &FeedSource,
) -> Result<Vec<NewsItem>, String> {
    let body = client
        .get(src.url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    Ok(parse_feed_xml(&body, src.name, src.lang, src.category, MAX_ITEMS_PER_SOURCE))
}

pub fn parse_feed_xml(
    xml: &str,
    source: &str,
    lang: &str,
    category: &str,
    max_items: usize,
) -> Vec<NewsItem> {
    let mut blocks = extract_blocks(xml, "item");
    if blocks.is_empty() {
        blocks = extract_blocks(xml, "entry");
    }

    let mut items = Vec::new();
    for block in blocks {
        if items.len() >= max_items {
            break;
        }
        let Some(raw_title) = extract_tag_text(block, "title") else {
            continue;
        };
        let title = clean_xml_text(raw_title);
        if title.is_empty() {
            continue;
        }

        let raw_link = extract_tag_text(block, "link")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| extract_atom_link_href(block))
            .unwrap_or_default();
        let link = sanitize_http_url(&clean_xml_text(raw_link));
        if link.is_empty() {
            continue;
        }

        let raw_date = extract_tag_text(block, "pubDate")
            .or_else(|| extract_tag_text(block, "dc:date"))
            .or_else(|| extract_tag_text(block, "published"))
            .or_else(|| extract_tag_text(block, "updated"))
            .unwrap_or_default();
        let published_unix = parse_feed_date(&clean_xml_text(raw_date)).unwrap_or(0);
        let published_jst = if published_unix > 0 {
            // Trim seconds to compact "YYYY-MM-DD HH:MM"
            let full = format_unix_ms_jst(published_unix * 1000);
            full.get(..16).unwrap_or(&full).to_string()
        } else {
            "-".to_string()
        };

        let (is_high_impact, impact_tags) = classify_impact(&title, source);
        let coins = extract_coin_tags(&title);

        items.push(NewsItem {
            title,
            link,
            source: source.to_string(),
            lang: lang.to_string(),
            category: category.to_string(),
            published_unix,
            published_jst,
            is_high_impact,
            impact_tags,
            coins,
        });
    }
    items
}

fn extract_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find(&open) {
        let start = cursor + rel_start;
        // Verify tag boundary ('>' or whitespace after tag name)
        let after = start + open.len();
        let next_ch = xml.as_bytes().get(after).copied();
        if !matches!(next_ch, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            cursor = after;
            continue;
        }
        let Some(gt_rel) = xml[after..].find('>') else {
            break;
        };
        let body_start = after + gt_rel + 1;
        let Some(end_rel) = xml[body_start..].find(&close) else {
            break;
        };
        out.push(&xml[body_start..body_start + end_rel]);
        cursor = body_start + end_rel + close.len();
    }
    out
}

fn extract_tag_text<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut cursor = 0usize;
    while let Some(rel_start) = block[cursor..].find(&open) {
        let start = cursor + rel_start;
        let after = start + open.len();
        let next_ch = block.as_bytes().get(after).copied();
        if !matches!(next_ch, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            cursor = after;
            continue;
        }
        let gt_rel = block[after..].find('>')?;
        if gt_rel > 0 && block.as_bytes().get(after + gt_rel - 1) == Some(&b'/') {
            // Self-closing tag like <link href="..."/>
            cursor = after + gt_rel + 1;
            continue;
        }
        let body_start = after + gt_rel + 1;
        let end_rel = block[body_start..].find(&close)?;
        return Some(&block[body_start..body_start + end_rel]);
    }
    None
}

fn extract_atom_link_href(block: &str) -> Option<&str> {
    let mut cursor = 0usize;
    while let Some(rel) = block[cursor..].find("<link") {
        let start = cursor + rel;
        let gt = block[start..].find('>')?;
        let tag_str = &block[start..start + gt + 1];
        if let Some(href_pos) = tag_str.find("href=") {
            let rest = &tag_str[href_pos + 5..];
            let quote = rest.as_bytes().first().copied()?;
            if quote == b'"' || quote == b'\'' {
                let inner = &rest[1..];
                if let Some(end_q) = inner.find(quote as char) {
                    return Some(&inner[..end_q]);
                }
            }
        }
        cursor = start + gt + 1;
    }
    None
}

fn strip_raw_xml_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let next = bytes.get(i + 1).copied();
            let looks_like_tag = next.is_some_and(|b| {
                b.is_ascii_alphabetic() || matches!(b, b'/' | b'!' | b'?')
            });
            if looks_like_tag {
                if let Some(gt_rel) = s[i + 1..].find('>') {
                    i += 1 + gt_rel + 1;
                    out.push(' ');
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clean_xml_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let unwrapped = if let Some(s) = trimmed.strip_prefix("<![CDATA[") {
        s.strip_suffix("]]>").unwrap_or(s)
    } else {
        trimmed
    };
    let stripped = strip_raw_xml_tags(unwrapped);
    let decoded = decode_xml_entities(&stripped);
    let mut out = String::with_capacity(decoded.len());
    let mut prev_space = false;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn decode_xml_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                if semi_rel <= 10 {
                    let ent = &s[i + 1..i + semi_rel];
                    let mapped: Option<char> = match ent {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some(' '),
                        s_num if s_num.starts_with("#x") || s_num.starts_with("#X") => {
                            u32::from_str_radix(&s_num[2..], 16)
                                .ok()
                                .and_then(char::from_u32)
                        }
                        s_num if s_num.starts_with('#') => {
                            s_num[1..].parse::<u32>().ok().and_then(char::from_u32)
                        }
                        _ => None,
                    };
                    if let Some(ch) = mapped {
                        out.push(ch);
                        i += semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sanitize_http_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn classify_impact(title: &str, source: &str) -> (bool, Vec<String>) {
    let lc = title.to_ascii_lowercase();
    let mut tags = Vec::new();
    let mut add = |label: &str| {
        if !tags.iter().any(|t| t == label) {
            tags.push(label.to_string());
        }
    };

    if source.contains("FRB")
        || lc.contains("fomc")
        || lc.contains("federal reserve")
        || lc.contains("powell")
        || contains_ascii_word(&lc, "fed")
        || title.contains("FRB")
        || title.contains("パウエル")
        || title.contains("利上げ")
        || title.contains("利下げ")
        || title.contains("政策金利")
        || title.contains("日銀")
        || lc.contains("rate hike")
        || lc.contains("rate cut")
        || lc.contains("interest rate")
    {
        add("金融政策");
    }
    if title.contains("雇用統計")
        || title.contains("インフレ")
        || title.contains("消費者物価")
        || title.contains("関税")
        || title.contains("景気後退")
        || lc.contains("payroll")
        || lc.contains("jobs report")
        || contains_ascii_word(&lc, "cpi")
        || lc.contains("inflation")
        || lc.contains("tariff")
        || lc.contains("recession")
    {
        add("米マクロ");
    }
    if contains_ascii_word(&lc, "etf") || contains_ascii_word(&lc, "sec") {
        add("ETF/規制");
    }
    if title.contains("清算")
        || title.contains("暴落")
        || title.contains("急落")
        || title.contains("急騰")
        || title.contains("ハッキング")
        || title.contains("破綻")
        || title.contains("量子")
        || lc.contains("liquidation")
        || lc.contains("crash")
        || lc.contains("plunge")
        || lc.contains("hack")
        || lc.contains("exploit")
        || lc.contains("quantum")
        || lc.contains("bankruptcy")
    {
        add("急変注意");
    }
    if lc.contains("hyperliquid") || title.contains("ハイパーリキッド") {
        add("HL関連");
    }

    (!tags.is_empty(), tags)
}

fn extract_coin_tags(title: &str) -> Vec<String> {
    let lc = title.to_ascii_lowercase();
    let specs: &[(&str, &[&str], &[&str])] = &[
        ("BTC", &["btc", "bitcoin"], &["ビットコイン"]),
        ("ETH", &["eth", "ethereum", "ether"], &["イーサリアム"]),
        ("SOL", &["sol", "solana"], &["ソラナ"]),
        ("XRP", &["xrp", "ripple"], &["リップル"]),
        ("DOGE", &["doge", "dogecoin"], &["ドージコイン"]),
        ("HYPE", &["hype", "hyperliquid"], &["ハイパーリキッド"]),
        ("NEAR", &["near"], &[]),
        ("BNB", &["bnb", "binance"], &["バイナンス"]),
        ("SUI", &["sui"], &[]),
        ("UNI", &["uni", "uniswap"], &["ユニスワップ"]),
        ("AAVE", &["aave"], &[]),
        ("LINK", &["chainlink"], &["チェーンリンク"]),
        ("ADA", &["ada", "cardano"], &["カルダノ"]),
    ];

    let mut out = Vec::new();
    for &(sym, ascii_words, ja_terms) in specs {
        let hit_ascii = ascii_words.iter().any(|w| contains_ascii_word(&lc, w));
        let hit_ja = ja_terms.iter().any(|t| title.contains(t));
        if hit_ascii || hit_ja {
            out.push(sym.to_string());
        }
    }
    out
}

fn contains_ascii_word(haystack_lc: &str, needle_lc: &str) -> bool {
    let hb = haystack_lc.as_bytes();
    let nb = needle_lc.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack_lc[start..].find(needle_lc) {
        let pos = start + rel;
        let before_ok = pos == 0 || !hb[pos - 1].is_ascii_alphanumeric();
        let end = pos + nb.len();
        let after_ok = end == hb.len() || !hb[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// Parses RFC-2822 (`Fri, 04 Dec 2026 09:30:00 +0000`) or ISO-8601 (`2026-12-04T09:30:00Z`) timestamps.
pub fn parse_feed_date(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(ts) = parse_iso8601(t) {
        return Some(ts);
    }
    parse_rfc2822(t)
}

fn parse_iso8601(s: &str) -> Option<u64> {
    // Expected prefix: YYYY-MM-DDTHH:MM:SS (or space separator)
    let b = s.as_bytes();
    if b.len() < 19 || !b[..19].iter().all(|c| c.is_ascii()) {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if !b[0..4].iter().all(|c| c.is_ascii_digit())
        || !b[5..7].iter().all(|c| c.is_ascii_digit())
        || !b[8..10].iter().all(|c| c.is_ascii_digit())
        || !b[11..13].iter().all(|c| c.is_ascii_digit())
        || !b[14..16].iter().all(|c| c.is_ascii_digit())
        || !b[17..19].iter().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let skip = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
        rest = &after_dot[skip..];
    }
    let offset_secs = parse_tz_offset_secs(rest).unwrap_or(0);
    let utc = civil_to_unix(year, month, day, hh, mm, ss)? - offset_secs;
    u64::try_from(utc).ok()
}

fn parse_rfc2822(s: &str) -> Option<u64> {
    // Strip optional weekday prefix ("Fri, ")
    let body = match s.find(',') {
        Some(idx) => s[idx + 1..].trim(),
        None => s,
    };
    let parts: Vec<&str> = body.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1].to_ascii_lowercase().get(..3)? {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut year: i64 = parts[2].parse().ok()?;
    if year < 100 {
        year += 2000;
    }
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() < 2 {
        return None;
    }
    let hh: i64 = hms[0].parse().ok()?;
    let mm: i64 = hms[1].parse().ok()?;
    let ss: i64 = hms.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
    let offset_secs = parts
        .get(4)
        .and_then(|tz| parse_tz_offset_secs(tz))
        .unwrap_or(0);
    let utc = civil_to_unix(year, month, day, hh, mm, ss)? - offset_secs;
    u64::try_from(utc).ok()
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    let t = tz.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("Z") || t.eq_ignore_ascii_case("GMT") || t.eq_ignore_ascii_case("UTC") {
        return Some(0);
    }
    match t.to_ascii_uppercase().as_str() {
        "JST" => return Some(9 * 3600),
        "EST" => return Some(-5 * 3600),
        "EDT" => return Some(-4 * 3600),
        "CST" => return Some(-6 * 3600),
        "CDT" => return Some(-5 * 3600),
        "PST" => return Some(-8 * 3600),
        "PDT" => return Some(-7 * 3600),
        _ => {}
    }
    let sign = match t.as_bytes().first().copied()? {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let digits: String = t[1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    let hh: i64 = digits[0..2].parse().ok()?;
    let mm: i64 = digits[2..4].parse().ok()?;
    Some(sign * (hh * 3600 + mm * 60))
}

/// Howard Hinnant civil-to-days algorithm (UTC).
fn civil_to_unix(year: i64, month: u32, day: u32, hh: i64, mm: i64, ss: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss2_cdata_entities_dates_and_safe_links() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <item>
    <title><![CDATA[ビットコイン急騰 &amp; FOMC利下げ観測でSolana連動]]></title>
    <link>https://coinpost.jp/?p=12345</link>
    <pubDate>Fri, 04 Dec 2026 09:30:00 +0000</pubDate>
  </item>
  <item>
    <title>United States payrolls report preview for BTC ETF</title>
    <link>https://example.com/news/2</link>
    <pubDate>2026-12-04T19:00:00+09:00</pubDate>
  </item>
  <item>
    <title>Malicious link must be dropped</title>
    <link>javascript:alert(1)</link>
    <pubDate>Fri, 04 Dec 2026 09:00:00 GMT</pubDate>
  </item>
</channel></rss>"#;

        let items = parse_feed_xml(xml, "CoinPost", "ja", "crypto", 10);
        assert_eq!(items.len(), 2);

        assert_eq!(
            items[0].title,
            "ビットコイン急騰 & FOMC利下げ観測でSolana連動"
        );
        assert!(items[0].is_high_impact);
        assert!(items[0].impact_tags.iter().any(|t| t == "金融政策"));
        assert!(items[0].impact_tags.iter().any(|t| t == "急変注意"));
        assert!(items[0].coins.iter().any(|c| c == "BTC"));
        assert!(items[0].coins.iter().any(|c| c == "SOL"));
        assert_eq!(items[0].published_jst, "2026-12-04 18:30");

        // "United States" must NOT falsely match "UNI", while "BTC" and "payrolls" / "ETF" MUST match!
        assert!(!items[1].coins.iter().any(|c| c == "UNI"));
        assert!(items[1].coins.iter().any(|c| c == "BTC"));
        assert!(items[1].is_high_impact);
        assert!(items[1].impact_tags.iter().any(|t| t == "米マクロ"));
        assert!(items[1].impact_tags.iter().any(|t| t == "ETF/規制"));
        assert_eq!(items[1].published_jst, "2026-12-04 19:00");

        // Japanese adjacent ASCII ("ビットコインETF承認") matches word boundary while "SETF" does not
        let (hit_ja_etf, tags_ja_etf) = classify_impact("ビットコインETF承認で資金流入", "CoinPost");
        assert!(hit_ja_etf && tags_ja_etf.iter().any(|t| t == "ETF/規制"));
        let (hit_false, _) = classify_impact("SETF unrelated ticker", "CoinDesk");
        assert!(!hit_false);
    }

    #[test]
    fn handles_multibyte_dates_without_panic_and_preserves_encoded_lt_text() {
        assert_eq!(parse_feed_date("2026年12月04日 19:00:00 JST"), None);
        assert_eq!(parse_feed_date("あいうえお1234-56-78T00:00:00Z"), None);

        assert_eq!(clean_xml_text("BTC &lt; $90k support"), "BTC < $90k support");
        assert_eq!(
            clean_xml_text("<![CDATA[<b>Headline</b>: BTC &lt; $90k]]>"),
            "Headline : BTC < $90k"
        );
    }
}
