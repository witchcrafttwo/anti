use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

use super::{collect_overview_value, DashboardAppState};
use crate::xlsx::{build_xlsx_workbook, XlsxCell, XlsxSheet};

const HL_PUBLIC_INFO_URL: &str = "https://api.hyperliquid.xyz/info";

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Converts a Unix timestamp (milliseconds) to `YYYY-MM-DD HH:MM:SS` in JST (UTC+9),
/// which Microsoft Excel parses natively as a date/time cell.
pub fn format_unix_ms_jst(ts_ms: u64) -> String {
    let total_secs = (ts_ms / 1000).saturating_add(9 * 3600);
    let days = (total_secs / 86_400) as i64;
    let sod = total_secs % 86_400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

pub fn filename_stamp_jst(ts_ms: u64) -> String {
    let s = format_unix_ms_jst(ts_ms);
    // "YYYY-MM-DD HH:MM:SS" -> "YYYYMMDD_HHMM"
    format!(
        "{}{}{}_{}{}",
        &s[0..4],
        &s[5..7],
        &s[8..10],
        &s[11..13],
        &s[14..16]
    )
}

/// Escapes a text cell for RFC-4180 Excel CSV and neutralizes spreadsheet formula injection.
pub fn csv_text(raw: &str) -> String {
    let cleaned = raw.replace(['\r', '\n'], " ");
    let safe = if cleaned.starts_with(['=', '+', '-', '@', '\t']) {
        format!("'{cleaned}")
    } else {
        cleaned
    };
    if safe.contains([',', '"']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

fn parse_json_f64(v: Option<&serde_json::Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

fn csv_attachment_response(filename: &str, body_with_bom: String) -> Response {
    let mut resp = Response::new(axum::body::Body::from(body_with_bom));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

fn extract_hl_account_and_jpy(overview: &serde_json::Value) -> (Option<String>, f64) {
    let addr = overview
        .pointer("/hl_bots/0/live/account_address")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let jpy_rate = overview
        .pointer("/lp_bots/0/usd_jpy_rate")
        .and_then(|v| v.as_f64())
        .filter(|r| r.is_finite() && *r > 50.0)
        .unwrap_or(155.0);
    (addr, jpy_rate)
}

pub fn build_hl_fills_csv(fills: &[serde_json::Value], jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    out.push_str(
        "日時(JST),銘柄,区分,売買,約定価格($),数量,約定金額($),確定損益($),手数料($),純損益($),純損益(円),注文ID,取引ハッシュ\r\n",
    );
    for f in fills {
        let ts_ms = f.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
        let coin = f.get("coin").and_then(|v| v.as_str()).unwrap_or("");
        let dir = f.get("dir").and_then(|v| v.as_str()).unwrap_or("");
        let side = match f.get("side").and_then(|v| v.as_str()).unwrap_or("") {
            "B" => "買",
            "A" => "売",
            other => other,
        };
        let px = parse_json_f64(f.get("px"));
        let sz = parse_json_f64(f.get("sz"));
        let notional = px * sz;
        let closed_pnl = parse_json_f64(f.get("closedPnl"));
        let fee = parse_json_f64(f.get("fee"));
        let net_pnl = closed_pnl - fee;
        let net_jpy = net_pnl * jpy_rate;
        let oid = f.get("oid").and_then(|v| v.as_u64()).unwrap_or(0);
        let hash = f.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!(
            "{},{},{},{},{:.6},{:.6},{:.4},{:.6},{:.6},{:.6},{:.1},{},{}\r\n",
            format_unix_ms_jst(ts_ms),
            csv_text(coin),
            csv_text(dir),
            csv_text(side),
            px,
            sz,
            notional,
            closed_pnl,
            fee,
            net_pnl,
            net_jpy,
            oid,
            csv_text(hash),
        ));
    }
    out
}

pub fn build_hl_equity_csv(portfolio: &serde_json::Value, jpy_rate: f64) -> String {
    // Merge allTime + month + week + day deduplicated by timestamp so Excel gets both full history & recent granularity.
    let mut eq_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    let mut pnl_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    if let Some(arr) = portfolio.as_array() {
        for period in ["allTime", "month", "week", "day"] {
            if let Some(entry) = arr
                .iter()
                .find(|item| item.get(0).and_then(|v| v.as_str()) == Some(period))
            {
                if let Some(body) = entry.get(1) {
                    if let Some(hist) = body.get("accountValueHistory").and_then(|v| v.as_array()) {
                        for pt in hist {
                            if let (Some(ts), Some(v)) = (
                                pt.get(0).and_then(|x| x.as_u64()),
                                pt.get(1).map(|x| parse_json_f64(Some(x))),
                            ) {
                                eq_by_ts.insert(ts, v);
                            }
                        }
                    }
                    if period == "allTime" {
                        if let Some(hist) = body.get("pnlHistory").and_then(|v| v.as_array()) {
                            for pt in hist {
                                if let (Some(ts), Some(v)) = (
                                    pt.get(0).and_then(|x| x.as_u64()),
                                    pt.get(1).map(|x| parse_json_f64(Some(x))),
                                ) {
                                    pnl_by_ts.insert(ts, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut out = String::from("\u{FEFF}");
    out.push_str("日時(JST),口座評価額($),参考円換算(円),全期間累計損益($)\r\n");
    for (ts, eq) in eq_by_ts {
        let jpy = eq * jpy_rate;
        let pnl_cell = pnl_by_ts
            .get(&ts)
            .map(|p| format!("{p:.4}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{:.4},{:.0},{}\r\n",
            format_unix_ms_jst(ts),
            eq,
            jpy,
            pnl_cell
        ));
    }
    out
}

pub fn build_hl_simulator_csv(overview: &serde_json::Value, now_ms: u64, jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    out.push_str(
        "書き出し日時(JST),レーンID,レーン名,戦略,銘柄,レバレッジ,仮想元本($),急変ガード,経過時間(秒),仮想評価額($),参考円換算(円),純損益($),純損益(%),確定益($),含み損益($),手数料($),約定・再配分回数,最大DD(%),損切回数,仮想建玉,指値・状態,メモ\r\n",
    );
    let now_str = format_unix_ms_jst(now_ms);
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let id = l.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let guard = if l.get("shields_enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                "ON"
            } else {
                "OFF"
            };
            let elapsed = l.get("elapsed_secs").and_then(|v| v.as_u64()).unwrap_or(0);
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pnl_pct = parse_json_f64(l.get("pnl_pct"));
            let realized = parse_json_f64(l.get("realized_pnl_usd"));
            let upnl = parse_json_f64(l.get("unrealized_pnl_usd"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills = l.get("fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let sl = l.get("stop_loss_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            let quote = l.get("quote_summary").and_then(|v| v.as_str()).unwrap_or("");
            let note = l.get("status_note").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "{},{},{},{},{},{},{:.2},{},{},{:.4},{:.0},{:.4},{:.2},{:.4},{:.4},{:.4},{},{:.2},{},{},{},{}\r\n",
                now_str,
                csv_text(id),
                csv_text(name),
                csv_text(strat),
                csv_text(sym),
                lev,
                cap,
                guard,
                elapsed,
                eq,
                eq * jpy_rate,
                pnl,
                pnl_pct,
                realized,
                upnl,
                fees,
                fills,
                dd,
                sl,
                csv_text(pos),
                csv_text(quote),
                csv_text(note),
            ));
        }
    }
    out
}

pub fn build_summary_csv(overview: &serde_json::Value, now_ms: u64, jpy_rate: f64) -> String {
    let mut out = String::from("\u{FEFF}");
    let now_str = format_unix_ms_jst(now_ms);
    out.push_str(&format!(
        "Crypto Bot 総合レポート,書き出し日時(JST),{},参考為替(円/$),{:.2}\r\n\r\n",
        now_str, jpy_rate
    ));

    // Section 1: Hyperliquid Live summary
    if let Some(hl) = overview.pointer("/hl_bots/0") {
        let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("-");
        if let Some(live) = hl.get("live") {
            let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
            let strat = live.get("strategy_label").and_then(|v| v.as_str()).unwrap_or("-");
            let sym = live.get("selected_symbol").and_then(|v| v.as_str()).unwrap_or("-");
            let lev = live.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let eq = parse_json_f64(live.get("account_value_usd"));
            let init_eq = parse_json_f64(live.get("initial_equity_usd"));
            let wd = parse_json_f64(live.get("withdrawable_usd"));
            let margin = parse_json_f64(live.get("total_margin_used_usd"));
            let dd = parse_json_f64(live.get("current_drawdown_pct"));
            let fills = live.get("live_fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let realized = parse_json_f64(live.get("live_realized_pnl_usd"));
            let regime = live.get("regime_id").and_then(|v| v.as_str()).unwrap_or("-");
            out.push_str("【1. Hyperliquid 本番サマリー】\r\n");
            out.push_str("ステータス,モード,戦略,銘柄,レバ,口座評価額($),参考円(円),開始時元本($),開始比損益($),出金可能($),使用証拠金($),現在DD(%),約定回数,確定利益($),レジーム\r\n");
            out.push_str(&format!(
                "{},{},{},{},{},{:.4},{:.0},{:.4},{:.4},{:.4},{:.4},{:.2},{},{:.4},{}\r\n\r\n",
                csv_text(status),
                csv_text(mode),
                csv_text(strat),
                csv_text(sym),
                lev,
                eq,
                eq * jpy_rate,
                init_eq,
                if init_eq > 0.0 { eq - init_eq } else { 0.0 },
                wd,
                margin,
                dd,
                fills,
                realized,
                csv_text(regime),
            ));

            // Section 2: Current Open Positions
            out.push_str("【2. Hyperliquid 保有ポジション】\r\n");
            out.push_str("銘柄,方向,数量,参入価格($),建玉評価額($),含み損益($),含み損益(円),レバ,清算価格($),累計FR($)\r\n");
            if let Some(positions) = live.get("open_positions").and_then(|v| v.as_array()) {
                for p in positions {
                    let coin = p.get("coin").and_then(|v| v.as_str()).unwrap_or("");
                    let szi = parse_json_f64(p.get("szi"));
                    let dir = if szi >= 0.0 { "LONG" } else { "SHORT" };
                    let entry = parse_json_f64(p.get("entry_px"));
                    let ntl = parse_json_f64(p.get("position_value_usd"));
                    let upnl = parse_json_f64(p.get("unrealized_pnl_usd"));
                    let p_lev = p.get("leverage_value").and_then(|v| v.as_u64()).unwrap_or(0);
                    let liq = p
                        .get("liquidation_px")
                        .and_then(|v| v.as_f64())
                        .map(|x| format!("{x:.4}"))
                        .unwrap_or_default();
                    let fr = parse_json_f64(p.get("cum_funding_since_open"));
                    out.push_str(&format!(
                        "{},{},{:.6},{:.6},{:.4},{:.4},{:.0},{},{},{:.4}\r\n",
                        csv_text(coin),
                        dir,
                        szi.abs(),
                        entry,
                        ntl,
                        upnl,
                        upnl * jpy_rate,
                        p_lev,
                        liq,
                        fr,
                    ));
                }
            }
            out.push_str("\r\n");
        }

        // Section 3: Hyperliquid Market & FR Snapshot
        out.push_str("【3. Hyperliquid 相場・FR一覧】\r\n");
        out.push_str("銘柄,マーク価格($),1時間FR(%),年利換算FR(%),24h出来高($),最大レバ\r\n");
        if let Some(markets) = hl.get("markets").and_then(|v| v.as_array()) {
            for m in markets {
                let coin = m.get("coin").and_then(|v| v.as_str()).unwrap_or("");
                let px = parse_json_f64(m.get("mark_px"));
                let f1h = parse_json_f64(m.get("funding_1h")) * 100.0;
                let fapr = parse_json_f64(m.get("funding_apr_pct"));
                let vlm = parse_json_f64(m.get("day_ntl_vlm"));
                let mlev = m.get("max_leverage").and_then(|v| v.as_u64()).unwrap_or(0);
                out.push_str(&format!(
                    "{},{:.6},{:.5},{:.2},{:.0},{}\r\n",
                    csv_text(coin),
                    px,
                    f1h,
                    fapr,
                    vlm,
                    mlev
                ));
            }
        }
        out.push_str("\r\n");
    }

    // Section 4: Simulator Lanes
    out.push_str("【4. 仮想シミュレーター全レーン】\r\n");
    out.push_str("レーン名,戦略,銘柄,レバ,仮想元本($),仮想評価額($),純損益($),純損益(%),手数料($),約定回数,最大DD(%),仮想建玉\r\n");
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_u64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pct = parse_json_f64(l.get("pnl_pct"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills = l.get("fills_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "{},{},{},{},{:.2},{:.4},{:.4},{:.2},{:.4},{},{:.2},{}\r\n",
                csv_text(name),
                csv_text(strat),
                csv_text(sym),
                lev,
                cap,
                eq,
                pnl,
                pct,
                fees,
                fills,
                dd,
                csv_text(pos),
            ));
        }
    }
    out
}

fn xlsx_attachment_response(filename: &str, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(axum::body::Body::from(bytes));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub fn build_all_xlsx_workbook(
    overview: &serde_json::Value,
    fills: &[serde_json::Value],
    portfolio: &serde_json::Value,
    now_ms: u64,
    jpy_rate: f64,
) -> Vec<u8> {
    let now_str = format_unix_ms_jst(now_ms);
    let mut sheets: Vec<XlsxSheet> = Vec::with_capacity(6);

    // Sheet 1: 総合サマリー
    let mut s_sum = XlsxSheet::new("総合サマリー", vec!["項目", "値", "補足"]);
    s_sum.push_row(vec![
        XlsxCell::text("書き出し日時 (JST)"),
        XlsxCell::text(&now_str),
        XlsxCell::text("全6シート一括書き出し"),
    ]);
    s_sum.push_row(vec![
        XlsxCell::text("参考為替レート (円/$)"),
        XlsxCell::num((jpy_rate * 100.0).round() / 100.0),
        XlsxCell::text("USD/JPY"),
    ]);
    if let Some(hl) = overview.pointer("/hl_bots/0") {
        let status = hl.get("status").and_then(|v| v.as_str()).unwrap_or("-");
        if let Some(live) = hl.get("live") {
            let mode = live.get("mode").and_then(|v| v.as_str()).unwrap_or("DRY_RUN");
            let strat = live
                .get("strategy_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let sym = live
                .get("selected_symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let lev = live.get("leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            let eq = parse_json_f64(live.get("account_value_usd"));
            let init_eq = parse_json_f64(live.get("initial_equity_usd"));
            let wd = parse_json_f64(live.get("withdrawable_usd"));
            let margin = parse_json_f64(live.get("total_margin_used_usd"));
            let dd = parse_json_f64(live.get("current_drawdown_pct"));
            let fills_cnt = live
                .get("live_fills_count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let realized = parse_json_f64(live.get("live_realized_pnl_usd"));
            let regime = live.get("regime_id").and_then(|v| v.as_str()).unwrap_or("-");
            let vol_act = live
                .get("volatile_action_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let rng_act = live
                .get("range_return_action_label")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let diff_usd = if init_eq > 0.0 { eq - init_eq } else { 0.0 };
            let diff_pct = if init_eq > 0.0 {
                (diff_usd / init_eq) * 100.0
            } else {
                0.0
            };

            s_sum.push_row(vec![
                XlsxCell::text("Hyperliquid 稼働状態"),
                XlsxCell::text(format!("{mode} / {status}")),
                XlsxCell::text(strat),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("設定銘柄 / レバレッジ"),
                XlsxCell::text(format!("{sym} ({lev}x)")),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("口座評価額 ($)"),
                XlsxCell::num((eq * 10000.0).round() / 10000.0),
                XlsxCell::text(format!("約 {:.0}円", eq * jpy_rate)),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("開始時元本 ($)"),
                XlsxCell::num((init_eq * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("開始比損益 ($)"),
                XlsxCell::num((diff_usd * 10000.0).round() / 10000.0),
                XlsxCell::text(format!("{diff_pct:+.2}% ({:+.0}円)", diff_usd * jpy_rate)),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("出金可能 USDC ($)"),
                XlsxCell::num((wd * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("使用証拠金 ($)"),
                XlsxCell::num((margin * 10000.0).round() / 10000.0),
                XlsxCell::Empty,
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("現在ドローダウン (%)"),
                XlsxCell::num((dd * 100.0).round() / 100.0),
                XlsxCell::text("自動損切りライン -12%"),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("累計約定回数"),
                XlsxCell::int(fills_cnt),
                XlsxCell::text(format!("累計確定益 {realized:+.2}$")),
            ]);
            s_sum.push_row(vec![
                XlsxCell::text("相場レジーム"),
                XlsxCell::text(regime),
                XlsxCell::text(format!("急変時: {vol_act} / 復帰時: {rng_act}")),
            ]);
        }
    }
    sheets.push(s_sum);

    // Sheet 2: 保有ポジション
    let mut s_pos = XlsxSheet::new(
        "保有ポジション",
        vec![
            "銘柄",
            "方向",
            "数量",
            "参入価格($)",
            "建玉評価額($)",
            "含み損益($)",
            "含み損益(円)",
            "レバレッジ",
            "清算価格($)",
            "累計FR($)",
        ],
    );
    if let Some(positions) = overview
        .pointer("/hl_bots/0/live/open_positions")
        .and_then(|v| v.as_array())
    {
        for p in positions {
            let coin = p.get("coin").and_then(|v| v.as_str()).unwrap_or("");
            let szi = parse_json_f64(p.get("szi"));
            let dir = if szi >= 0.0 { "LONG" } else { "SHORT" };
            let entry = parse_json_f64(p.get("entry_px"));
            let ntl = parse_json_f64(p.get("position_value_usd"));
            let upnl = parse_json_f64(p.get("unrealized_pnl_usd"));
            let p_lev = p.get("leverage_value").and_then(|v| v.as_i64()).unwrap_or(0);
            let liq_cell = p
                .get("liquidation_px")
                .and_then(|v| v.as_f64())
                .map(XlsxCell::num)
                .unwrap_or(XlsxCell::Empty);
            let fr = parse_json_f64(p.get("cum_funding_since_open"));
            s_pos.push_row(vec![
                XlsxCell::text(coin),
                XlsxCell::text(dir),
                XlsxCell::num(szi.abs()),
                XlsxCell::num(entry),
                XlsxCell::num((ntl * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * jpy_rate).round()),
                XlsxCell::int(p_lev),
                liq_cell,
                XlsxCell::num((fr * 10000.0).round() / 10000.0),
            ]);
        }
    }
    sheets.push(s_pos);

    // Sheet 3: 約定履歴
    let mut s_fills = XlsxSheet::new(
        "約定履歴",
        vec![
            "日時(JST)",
            "銘柄",
            "区分",
            "売買",
            "約定価格($)",
            "数量",
            "約定金額($)",
            "確定損益($)",
            "手数料($)",
            "純損益($)",
            "純損益(円)",
            "注文ID",
            "取引ハッシュ",
        ],
    );
    for f in fills {
        let ts_ms = f.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
        let coin = f.get("coin").and_then(|v| v.as_str()).unwrap_or("");
        let dir = f.get("dir").and_then(|v| v.as_str()).unwrap_or("");
        let side = match f.get("side").and_then(|v| v.as_str()).unwrap_or("") {
            "B" => "買",
            "A" => "売",
            other => other,
        };
        let px = parse_json_f64(f.get("px"));
        let sz = parse_json_f64(f.get("sz"));
        let notional = px * sz;
        let closed_pnl = parse_json_f64(f.get("closedPnl"));
        let fee = parse_json_f64(f.get("fee"));
        let net_pnl = closed_pnl - fee;
        let oid = f.get("oid").and_then(|v| v.as_u64()).unwrap_or(0);
        let hash = f.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        s_fills.push_row(vec![
            XlsxCell::text(format_unix_ms_jst(ts_ms)),
            XlsxCell::text(coin),
            XlsxCell::text(dir),
            XlsxCell::text(side),
            XlsxCell::num(px),
            XlsxCell::num(sz),
            XlsxCell::num((notional * 10000.0).round() / 10000.0),
            XlsxCell::num((closed_pnl * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((fee * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((net_pnl * 1_000_000.0).round() / 1_000_000.0),
            XlsxCell::num((net_pnl * jpy_rate * 10.0).round() / 10.0),
            XlsxCell::text(oid.to_string()),
            XlsxCell::text(hash),
        ]);
    }
    sheets.push(s_fills);

    // Sheet 4: 資産推移
    let mut s_eq = XlsxSheet::new(
        "資産推移",
        vec![
            "日時(JST)",
            "口座評価額($)",
            "参考円換算(円)",
            "全期間累計損益($)",
        ],
    );
    let mut eq_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    let mut pnl_by_ts: BTreeMap<u64, f64> = BTreeMap::new();
    if let Some(arr) = portfolio.as_array() {
        for period in ["allTime", "month", "week", "day"] {
            if let Some(entry) = arr
                .iter()
                .find(|item| item.get(0).and_then(|v| v.as_str()) == Some(period))
            {
                if let Some(body) = entry.get(1) {
                    if let Some(hist) = body.get("accountValueHistory").and_then(|v| v.as_array()) {
                        for pt in hist {
                            if let (Some(ts), Some(v)) = (
                                pt.get(0).and_then(|x| x.as_u64()),
                                pt.get(1).map(|x| parse_json_f64(Some(x))),
                            ) {
                                eq_by_ts.insert(ts, v);
                            }
                        }
                    }
                    if period == "allTime" {
                        if let Some(hist) = body.get("pnlHistory").and_then(|v| v.as_array()) {
                            for pt in hist {
                                if let (Some(ts), Some(v)) = (
                                    pt.get(0).and_then(|x| x.as_u64()),
                                    pt.get(1).map(|x| parse_json_f64(Some(x))),
                                ) {
                                    pnl_by_ts.insert(ts, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for (ts, eq) in eq_by_ts {
        let pnl_cell = pnl_by_ts
            .get(&ts)
            .map(|p| XlsxCell::num((*p * 10000.0).round() / 10000.0))
            .unwrap_or(XlsxCell::Empty);
        s_eq.push_row(vec![
            XlsxCell::text(format_unix_ms_jst(ts)),
            XlsxCell::num((eq * 10000.0).round() / 10000.0),
            XlsxCell::num((eq * jpy_rate).round()),
            pnl_cell,
        ]);
    }
    sheets.push(s_eq);

    // Sheet 5: シミュレーター
    let mut s_sim = XlsxSheet::new(
        "シミュレーター",
        vec![
            "レーンID",
            "レーン名",
            "戦略",
            "銘柄",
            "レバレッジ",
            "仮想元本($)",
            "急変ガード",
            "経過時間(秒)",
            "仮想評価額($)",
            "参考円換算(円)",
            "純損益($)",
            "純損益(%)",
            "確定益($)",
            "含み損益($)",
            "手数料($)",
            "約定・再配分回数",
            "最大DD(%)",
            "損切回数",
            "仮想建玉",
            "指値・状態",
            "メモ",
        ],
    );
    if let Some(lanes) = overview
        .pointer("/hl_bots/0/sim/lanes")
        .and_then(|v| v.as_array())
    {
        for l in lanes {
            let id = l.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let strat = l.get("strategy").and_then(|v| v.as_str()).unwrap_or("");
            let sym = l.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            let lev = l.get("leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            let cap = parse_json_f64(l.get("capital_usd"));
            let guard = if l.get("shields_enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                "ON"
            } else {
                "OFF"
            };
            let elapsed = l.get("elapsed_secs").and_then(|v| v.as_i64()).unwrap_or(0);
            let eq = parse_json_f64(l.get("equity_usd"));
            let pnl = parse_json_f64(l.get("pnl_usd"));
            let pnl_pct = parse_json_f64(l.get("pnl_pct"));
            let realized = parse_json_f64(l.get("realized_pnl_usd"));
            let upnl = parse_json_f64(l.get("unrealized_pnl_usd"));
            let fees = parse_json_f64(l.get("fees_usd"));
            let fills_cnt = l.get("fills_count").and_then(|v| v.as_i64()).unwrap_or(0);
            let dd = parse_json_f64(l.get("max_drawdown_pct"));
            let sl = l.get("stop_loss_count").and_then(|v| v.as_i64()).unwrap_or(0);
            let pos = l.get("position_summary").and_then(|v| v.as_str()).unwrap_or("");
            let quote = l.get("quote_summary").and_then(|v| v.as_str()).unwrap_or("");
            let note = l.get("status_note").and_then(|v| v.as_str()).unwrap_or("");
            s_sim.push_row(vec![
                XlsxCell::text(id),
                XlsxCell::text(name),
                XlsxCell::text(strat),
                XlsxCell::text(sym),
                XlsxCell::int(lev),
                XlsxCell::num((cap * 100.0).round() / 100.0),
                XlsxCell::text(guard),
                XlsxCell::int(elapsed),
                XlsxCell::num((eq * 10000.0).round() / 10000.0),
                XlsxCell::num((eq * jpy_rate).round()),
                XlsxCell::num((pnl * 10000.0).round() / 10000.0),
                XlsxCell::num((pnl_pct * 100.0).round() / 100.0),
                XlsxCell::num((realized * 10000.0).round() / 10000.0),
                XlsxCell::num((upnl * 10000.0).round() / 10000.0),
                XlsxCell::num((fees * 10000.0).round() / 10000.0),
                XlsxCell::int(fills_cnt),
                XlsxCell::num((dd * 100.0).round() / 100.0),
                XlsxCell::int(sl),
                XlsxCell::text(pos),
                XlsxCell::text(quote),
                XlsxCell::text(note),
            ]);
        }
    }
    sheets.push(s_sim);

    // Sheet 6: 相場FR一覧
    let mut s_mkt = XlsxSheet::new(
        "相場FR一覧",
        vec![
            "銘柄",
            "マーク価格($)",
            "1時間FR(%)",
            "年利換算FR(%)",
            "24h出来高($)",
            "最大レバ",
        ],
    );
    if let Some(markets) = overview
        .pointer("/hl_bots/0/markets")
        .and_then(|v| v.as_array())
    {
        for m in markets {
            let coin = m.get("coin").and_then(|v| v.as_str()).unwrap_or("");
            let px = parse_json_f64(m.get("mark_px"));
            let f1h = parse_json_f64(m.get("funding_1h")) * 100.0;
            let fapr = parse_json_f64(m.get("funding_apr_pct"));
            let vlm = parse_json_f64(m.get("day_ntl_vlm"));
            let mlev = m.get("max_leverage").and_then(|v| v.as_i64()).unwrap_or(0);
            s_mkt.push_row(vec![
                XlsxCell::text(coin),
                XlsxCell::num(px),
                XlsxCell::num((f1h * 100_000.0).round() / 100_000.0),
                XlsxCell::num((fapr * 100.0).round() / 100.0),
                XlsxCell::num(vlm.round()),
                XlsxCell::int(mlev),
            ]);
        }
    }
    sheets.push(s_mkt);

    build_xlsx_workbook(&sheets)
}

pub(super) async fn export_all_xlsx_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (user_opt, jpy_rate) = extract_hl_account_and_jpy(&overview);

    let (fills, portfolio) = if let Some(user) = user_opt {
        let fills_fut = async {
            match state
                .http_client
                .post(HL_PUBLIC_INFO_URL)
                .timeout(Duration::from_secs(12))
                .json(&serde_json::json!({ "type": "userFills", "user": &user }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r
                    .json::<Vec<serde_json::Value>>()
                    .await
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        };
        let port_fut = async {
            match state
                .http_client
                .post(HL_PUBLIC_INFO_URL)
                .timeout(Duration::from_secs(12))
                .json(&serde_json::json!({ "type": "portfolio", "user": &user }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or(serde_json::Value::Null),
                _ => serde_json::Value::Null,
            }
        };
        tokio::join!(fills_fut, port_fut)
    } else {
        (Vec::new(), serde_json::Value::Null)
    };

    let now_ms = unix_now_ms();
    let filename = format!("crypto_bot_all_{}.xlsx", filename_stamp_jst(now_ms));
    let bytes = build_all_xlsx_workbook(&overview, &fills, &portfolio, now_ms, jpy_rate);
    xlsx_attachment_response(&filename, bytes)
}

pub(super) async fn export_hl_fills_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (Some(user), jpy_rate) = extract_hl_account_and_jpy(&overview) else {
        return (
            StatusCode::BAD_REQUEST,
            "Hyperliquid ウォレットアドレスが未設定です",
        )
            .into_response();
    };
    let resp = state
        .http_client
        .post(HL_PUBLIC_INFO_URL)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({ "type": "userFills", "user": user }))
        .send()
        .await;
    let fills = match resp {
        Ok(r) if r.status().is_success() => r
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap_or_default(),
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Hyperliquid から約定履歴を取得できませんでした",
            )
                .into_response();
        }
    };
    let now_ms = unix_now_ms();
    let filename = format!("hl_fills_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_fills_csv(&fills, jpy_rate);
    csv_attachment_response(&filename, csv)
}

pub(super) async fn export_hl_equity_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (Some(user), jpy_rate) = extract_hl_account_and_jpy(&overview) else {
        return (
            StatusCode::BAD_REQUEST,
            "Hyperliquid ウォレットアドレスが未設定です",
        )
            .into_response();
    };
    let resp = state
        .http_client
        .post(HL_PUBLIC_INFO_URL)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({ "type": "portfolio", "user": user }))
        .send()
        .await;
    let portfolio = match resp {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .unwrap_or(serde_json::Value::Null),
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Hyperliquid から資産推移データを取得できませんでした",
            )
                .into_response();
        }
    };
    let now_ms = unix_now_ms();
    let filename = format!("hl_equity_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_equity_csv(&portfolio, jpy_rate);
    csv_attachment_response(&filename, csv)
}

pub(super) async fn export_hl_simulator_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (_, jpy_rate) = extract_hl_account_and_jpy(&overview);
    let now_ms = unix_now_ms();
    let filename = format!("hl_simulator_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_hl_simulator_csv(&overview, now_ms, jpy_rate);
    csv_attachment_response(&filename, csv)
}

pub(super) async fn export_summary_csv_handler(State(state): State<DashboardAppState>) -> Response {
    let overview = collect_overview_value(&state).await;
    let (_, jpy_rate) = extract_hl_account_and_jpy(&overview);
    let now_ms = unix_now_ms();
    let filename = format!("crypto_summary_{}.csv", filename_stamp_jst(now_ms));
    let csv = build_summary_csv(&overview, now_ms, jpy_rate);
    csv_attachment_response(&filename, csv)
}
