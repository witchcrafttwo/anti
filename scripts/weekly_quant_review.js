#!/usr/bin/env node
// Weekly Human-in-the-Loop Quantitative Review & Challenger Audit for Hyperliquid MN v2.5.
// - Read-only against production & Hyperliquid public APIs (NEVER reads .env or places orders).
// - Audits live account health, Maker vs IOC fill quality, 7-day realized attribution, and simulator lanes.
// - Benchmarks Live Champion (MN v2.5) vs 6 Challengers with full Phase-Averaging across 30d / 90d / 2.2y.
// - Applies a strict 3-criterion Anti-Overfitting Promotion Gate before ever recommending a change.
// - Persists dated Markdown reports & longitudinal JSONL history under data/reviews/.

const fs = require('fs');
const path = require('path');

const CORE_12 = ['BTC', 'ETH', 'SOL', 'XRP', 'DOGE', 'SUI', 'LINK', 'ADA', 'AAVE', 'BNB', 'UNI', 'NEAR'];
const MAKER_CHASE_COST = 0.000146 + 0.00005; // 1.96 bps verified real HL maker + minor chase
const OVERVIEW_URL = process.env.OVERVIEW_URL || 'http://localhost:18080/api/overview';
const REVIEWS_DIR = path.resolve(__dirname, '..', 'data', 'reviews');

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function jstDateStr(ms = Date.now()) {
  const d = new Date(ms + 9 * 3600 * 1000);
  return d.toISOString().slice(0, 10);
}

function jstDateTimeStr(ms = Date.now()) {
  const d = new Date(ms + 9 * 3600 * 1000);
  return d.toISOString().replace('T', ' ').slice(0, 19) + ' JST';
}

async function hlPost(body, retries = 6) {
  let lastStatus = 0;
  for (let a = 0; a < retries; a++) {
    try {
      const res = await fetch('https://api.hyperliquid.xyz/info', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      if (res.status === 429 || res.status >= 500) {
        lastStatus = res.status;
        await sleep(700 * (a + 1));
        continue;
      }
      if (!res.ok) throw new Error(`HL HTTP ${res.status}`);
      return await res.json();
    } catch (err) {
      if (a === retries - 1) throw err;
      await sleep(600 * (a + 1));
    }
  }
  throw new Error(`HL HTTP ${lastStatus || 'unknown'} after ${retries} retries`);
}

async function fetchCandles(coin, interval, lookbackMs) {
  const endTime = Date.now();
  const startTime = endTime - lookbackMs;
  const raw = await hlPost({
    type: 'candleSnapshot',
    req: { coin, interval, startTime, endTime },
  });
  if (!Array.isArray(raw)) return [];
  return raw.map((c) => ({ t: +c.t, c: +c.c }));
}

async function fetchFunding30d(coin) {
  const endTime = Date.now();
  const startTime = endTime - 31 * 86400 * 1000;
  const m = new Map();
  let cursor = startTime;
  while (cursor < endTime) {
    const batch = await hlPost({ type: 'fundingHistory', coin, startTime: cursor, endTime });
    if (!Array.isArray(batch) || batch.length === 0) break;
    for (const r of batch) {
      m.set(Math.round(+r.time / 3600000) * 3600000, +r.fundingRate);
    }
    const lastT = +batch[batch.length - 1].time;
    if (batch.length < 500 || lastT <= cursor) break;
    cursor = lastT + 1;
    await sleep(160);
  }
  return m;
}

function zNorm(obj) {
  const keys = Object.keys(obj);
  if (!keys.length) return {};
  const mean = keys.reduce((s, k) => s + obj[k], 0) / keys.length;
  const std = Math.sqrt(keys.reduce((s, k) => s + (obj[k] - mean) ** 2, 0) / keys.length);
  const out = {};
  if (std <= 1e-12) {
    for (const k of keys) out[k] = 0;
    return out;
  }
  for (const k of keys) out[k] = (obj[k] - mean) / std;
  return out;
}

function statsFromCurve(curve, barsPerYear) {
  if (curve.length < 2) return { retPct: 0, cagrPct: 0, maxDdPct: 0, sharpe: 0, calmar: 0 };
  const start = curve[0], end = curve[curve.length - 1];
  const ret = end / start - 1;
  const years = (curve.length - 1) / barsPerYear;
  const cagr = end > 0 && years > 0 ? Math.pow(end / start, 1 / years) - 1 : -1;
  let peak = start, maxDd = 0;
  const rets = [];
  for (let i = 1; i < curve.length; i++) {
    if (curve[i] > peak) peak = curve[i];
    const dd = peak > 0 ? (peak - curve[i]) / peak : 1;
    if (dd > maxDd) maxDd = dd;
    rets.push(curve[i - 1] > 0 ? curve[i] / curve[i - 1] - 1 : 0);
  }
  const mean = rets.reduce((a, b) => a + b, 0) / rets.length;
  const std = Math.sqrt(rets.reduce((a, b) => a + (b - mean) ** 2, 0) / rets.length);
  return {
    retPct: ret * 100,
    cagrPct: cagr * 100,
    maxDdPct: maxDd * 100,
    sharpe: std > 1e-12 ? (mean / std) * Math.sqrt(barsPerYear) : 0,
    calmar: maxDd > 1e-6 ? cagr / maxDd : 0,
  };
}

function buildPanel(candlesByCoin) {
  const ref = candlesByCoin['BTC'];
  if (!Array.isArray(ref) || ref.length === 0) {
    throw new Error('buildPanel: missing BTC reference candles');
  }
  const ts = ref.map((b) => b.t);
  const n = ts.length;
  const close = {}, ret = {};
  for (const c of CORE_12) {
    if (!candlesByCoin[c]) continue;
    const m = new Map(candlesByCoin[c].map((b) => [b.t, b.c]));
    const cl = new Float64Array(n), rt = new Float64Array(n);
    for (let i = 0; i < n; i++) {
      cl[i] = m.get(ts[i]) || 0;
      rt[i] = i > 0 && cl[i] > 0 && cl[i - 1] > 0 ? cl[i] / cl[i - 1] - 1 : NaN;
    }
    close[c] = cl;
    ret[c] = rt;
  }
  return { ts, n, close, ret, coins: Object.keys(close) };
}

function coinVol(rt, i, win) {
  if (!rt || i < win) return null;
  let s2 = 0, cnt = 0;
  for (let j = i - win; j < i; j++) {
    const r = rt[j];
    if (Number.isFinite(r)) { s2 += r * r; cnt++; }
  }
  return cnt >= Math.floor(win * 0.6) ? Math.max(0.002, Math.sqrt(s2 / cnt)) : null;
}

function coinBetaResidual(rt, btcRt, i, win, skipBars) {
  if (!rt || !btcRt || i < win || skipBars >= win) return null;
  let mC = 0, mB = 0, cnt = 0;
  for (let j = i - win; j < i; j++) {
    const rc = rt[j], rb = btcRt[j];
    if (Number.isFinite(rc) && Number.isFinite(rb)) { mC += rc; mB += rb; cnt++; }
  }
  if (cnt < Math.floor(win * 0.65)) return null;
  mC /= cnt; mB /= cnt;
  let cov = 0, varB = 0;
  for (let j = i - win; j < i; j++) {
    const rc = rt[j], rb = btcRt[j];
    if (Number.isFinite(rc) && Number.isFinite(rb)) {
      cov += (rc - mC) * (rb - mB);
      varB += (rb - mB) * (rb - mB);
    }
  }
  const beta = varB > 1e-12 ? Math.max(0.2, Math.min(2.8, cov / varB)) : 1.0;
  let rSum = 0, rSq = 0, rCnt = 0;
  for (let j = i - win; j < i - skipBars; j++) {
    const rc = rt[j], rb = btcRt[j];
    if (Number.isFinite(rc) && Number.isFinite(rb)) {
      const eps = rc - beta * rb;
      rSum += eps; rSq += eps * eps; rCnt++;
    }
  }
  return rCnt >= 8 ? rSum / Math.max(0.002, Math.sqrt(rSq / rCnt)) : null;
}

function runMnBacktest(panel, fundingMap, barsPerYear, opts) {
  const barHrs = Math.round((24 * 365) / barsPerYear);
  const hToB = (hrs) => Math.max(1, Math.round(hrs / barHrs));
  const {
    legs,
    residWeight = 0.40,
    lowVolWeight = 0.10,
    sideClampMin = 0.40,
    volBrakeAnnPct = 35.0, // null to disable
    rebalHours = 24,
    phaseOffset = 0,
    deadbandPct = 0.10,
    cost = MAKER_CHASE_COST,
    startBar = null,
    endBar = null,
    includeFunding = false,
  } = opts;

  const coins = panel.coins;
  const btcRet = panel.ret['BTC'];
  const rebalBars = hToB(rebalHours);
  const maxLbHrs = Math.max(...legs.map((l) => l.lbHrs), 336);
  const warmup = hToB(maxLbHrs) + 4;
  const iStart = startBar !== null ? Math.max(warmup, startBar) : warmup;
  const iEnd = endBar !== null ? Math.min(panel.n, endBar) : panel.n;

  let eq = 200.0;
  const posQty = {};
  for (const c of coins) posQty[c] = 0;
  const curve = [eq];

  for (let i = iStart; i < iEnd; i++) {
    for (const c of coins) {
      if (posQty[c] !== 0) {
        const p0 = panel.close[c][i - 1], p1 = panel.close[c][i];
        if (p0 > 0 && p1 > 0) {
          eq += posQty[c] * (p1 - p0);
          if (includeFunding && fundingMap && fundingMap[c] && barHrs === 1) {
            const hr = Math.round(panel.ts[i] / 3600000) * 3600000;
            eq += -posQty[c] * p0 * (fundingMap[c].get(hr) || 0);
          }
        }
      }
    }

    const isDue = i >= iStart + phaseOffset && (i - iStart - phaseOffset) % rebalBars === 0;
    if (eq > 5 && isDue) {
      const legMaps = legs.map(() => ({}));
      const residRaw = {}, lowVolRaw = {}, volMap = {};
      const valid = [];
      const bVol = hToB(48);

      for (const c of coins) {
        const cl = panel.close[c], rt = panel.ret[c];
        if (cl[i - 1] <= 0) continue;
        const v48 = coinVol(rt, i, bVol);
        if (!v48) continue;
        let ok = true;
        const vals = [];
        for (const lg of legs) {
          const bLb = hToB(lg.lbHrs), bSk = hToB(lg.skipHrs);
          if (i - 1 - bLb < 0 || cl[i - 1 - bLb] <= 0 || cl[i - 1 - bSk] <= 0) { ok = false; break; }
          vals.push((cl[i - 1 - bSk] / cl[i - 1 - bLb] - 1) / v48);
        }
        if (!ok) continue;
        vals.forEach((v, idx) => (legMaps[idx][c] = v));

        if (residWeight > 0) {
          const r1 = coinBetaResidual(rt, btcRet, i, hToB(168), hToB(12));
          const r2 = coinBetaResidual(rt, btcRet, i, hToB(336), hToB(12));
          residRaw[c] = r1 !== null && r2 !== null ? 0.5 * (r1 + r2) : (r1 ?? r2 ?? 0);
        }
        lowVolRaw[c] = -Math.log(v48);
        volMap[c] = v48;
        valid.push(c);
      }

      if (valid.length >= 8) {
        const zLegs = legMaps.map((m) => zNorm(m));
        const momRaw = {};
        for (const c of valid) {
          let sc = 0;
          legs.forEach((lg, idx) => (sc += lg.w * zLegs[idx][c]));
          momRaw[c] = sc;
        }
        const zMom = zNorm(momRaw);
        const zRes = residWeight > 0 ? zNorm(residRaw) : null;
        const zLv = lowVolWeight > 0 ? zNorm(lowVolRaw) : null;
        const momW = 1 - residWeight - lowVolWeight;
        const comb = {};
        for (const c of valid) {
          comb[c] = momW * zMom[c] + (zRes ? residWeight * zRes[c] : 0) + (zLv ? lowVolWeight * zLv[c] : 0);
        }
        const zFinal = zNorm(comb);
        const ranked = valid
          .map((c) => ({ coin: c, score: zFinal[c], vol: volMap[c] }))
          .sort((a, b) => b.score - a.score || a.coin.localeCompare(b.coin));

        const rankIdx = {};
        ranked.forEach((x, idx) => (rankIdx[x.coin] = idx));
        const topK = 3, bufferK = 2;
        const chosenL = [], chosenS = [], used = new Set();
        const exL = [], exS = [];
        for (const c of valid) {
          const idx = rankIdx[c];
          if (posQty[c] > 0 && idx < topK + bufferK) exL.push([idx, c]);
          else if (posQty[c] < 0 && idx >= ranked.length - (topK + bufferK)) exS.push([idx, c]);
        }
        exL.sort((a, b) => a[0] - b[0]);
        exS.sort((a, b) => b[0] - a[0]);
        for (const [, c] of exL) if (chosenL.length < topK && !used.has(c)) { used.add(c); chosenL.push(c); }
        for (const [, c] of exS) if (chosenS.length < topK && !used.has(c)) { used.add(c); chosenS.push(c); }
        for (const x of ranked) if (chosenL.length < topK && !used.has(x.coin)) { used.add(x.coin); chosenL.push(x.coin); }
        for (let r = ranked.length - 1; r >= 0; r--) {
          if (chosenS.length < topK && !used.has(ranked[r].coin)) { used.add(ranked[r].coin); chosenS.push(ranked[r].coin); }
        }

        const sideWeightedVol = (list) => {
          const ivs = list.map((c) => 1 / volMap[c]);
          const sum = ivs.reduce((a, b) => a + b, 0) || 1;
          return list.reduce((acc, c, idx) => acc + (ivs[idx] / sum) * volMap[c], 0);
        };
        const allocSide = (list, sideUsd) => {
          const exc = Math.max(0, sideUsd - 10.5 * list.length);
          const ivs = list.map((c) => 1 / volMap[c]);
          const sum = ivs.reduce((a, b) => a + b, 0) || 1;
          const res = {};
          list.forEach((c, idx) => (res[c] = 10.5 + exc * (ivs[idx] / sum)));
          return res;
        };

        let effLev = 2.0;
        const vL = sideWeightedVol(chosenL), vS = sideWeightedVol(chosenS);
        const baseGross = eq * 0.90 * effLev;
        const minF0 = Math.min(0.5, Math.max(sideClampMin, (10.5 * topK) / baseGross));
        const lf0 = Math.max(minF0, Math.min(1 - minF0, vS / (vL + vS)));

        // Ex-ante 168h basket Vol-Brake (matches Rust compute_mn_vol_brake 1:1!)
        if (volBrakeAnnPct !== null) {
          const b168 = hToB(168);
          if (i >= b168 + 1) {
            const tL0 = allocSide(chosenL, baseGross * lf0);
            const tS0 = allocSide(chosenS, baseGross * (1 - lf0));
            let s2p = 0, pCnt = 0;
            for (let j = i - b168; j < i; j++) {
              let rp = 0, okBar = true;
              for (const [c, u] of Object.entries(tL0)) {
                const r = panel.ret[c][j];
                if (Number.isNaN(r)) { okBar = false; break; }
                rp += (u / baseGross) * 0.90 * effLev * r;
              }
              if (okBar) {
                for (const [c, u] of Object.entries(tS0)) {
                  const r = panel.ret[c][j];
                  if (Number.isNaN(r)) { okBar = false; break; }
                  rp -= (u / baseGross) * 0.90 * effLev * r;
                }
              }
              if (okBar) { s2p += rp * rp; pCnt++; }
            }
            if (pCnt >= 24) {
              const annPct = Math.sqrt(s2p / pCnt) * Math.sqrt(barsPerYear) * 100;
              if (annPct > volBrakeAnnPct) {
                const scale = Math.max(0.5, Math.min(1.0, volBrakeAnnPct / annPct));
                effLev = 2.0 * scale;
              }
            }
          }
        }

        const gross = eq * 0.90 * effLev;
        if (!Number.isFinite(gross) || gross < 10.5 * topK * 2) continue;
        const minF = Math.min(0.5, Math.max(sideClampMin, (10.5 * topK) / gross));
        const lf = Math.max(minF, Math.min(1 - minF, vS / (vL + vS)));
        const desired = {};
        for (const [c, u] of Object.entries(allocSide(chosenL, gross * lf))) desired[c] = u;
        for (const [c, u] of Object.entries(allocSide(chosenS, gross * (1 - lf)))) desired[c] = -u;

        for (const c of coins) {
          if (posQty[c] === 0) continue;
          const px = panel.close[c][i];
          if (!(px > 0)) continue;
          const tgt = desired[c] || 0;
          if (tgt === 0 || Math.sign(tgt) !== Math.sign(posQty[c])) {
            eq -= Math.abs(posQty[c] * px) * cost;
            posQty[c] = 0;
          }
        }
        for (const [c, tgt] of Object.entries(desired)) {
          const px = panel.close[c][i];
          if (!(px > 0)) continue;
          const cur = posQty[c] * px;
          const delta = tgt - cur;
          if (Math.abs(delta) < 10.5 || (Math.abs(cur) > 1 && Math.abs(delta) < Math.abs(tgt) * deadbandPct)) continue;
          eq -= Math.abs(delta) * cost;
          posQty[c] = tgt / px;
        }
      }
    }
    curve.push(Math.max(0, eq));
  }
  return statsFromCurve(curve, barsPerYear);
}

function runPhaseAveraged(panel, fundingMap, barsPerYear, opts) {
  const barHrs = Math.round((24 * 365) / barsPerYear);
  const rebalBars = Math.max(1, Math.round((opts.rebalHours || 24) / barHrs));
  const step = rebalBars > 8 ? Math.floor(rebalBars / 8) : 1;
  const rows = [];
  for (let ph = 0; ph < rebalBars; ph += step) {
    rows.push(runMnBacktest(panel, fundingMap, barsPerYear, { ...opts, phaseOffset: ph }));
  }
  const avg = (fn) => rows.reduce((s, r) => s + fn(r), 0) / rows.length;
  return {
    retPct: avg((r) => r.retPct),
    cagrPct: avg((r) => r.cagrPct),
    maxDdPct: avg((r) => r.maxDdPct),
    sharpe: avg((r) => r.sharpe),
    calmar: avg((r) => r.calmar),
  };
}

async function main() {
  fs.mkdirSync(REVIEWS_DIR, { recursive: true });
  const nowMs = Date.now();
  const dateStr = jstDateStr(nowMs);
  const dtStr = jstDateTimeStr(nowMs);
  const alerts = [];

  // 1. Fetch Live Dashboard Overview
  let overview = null;
  let live = null;
  let simLanes = [];
  try {
    const res = await fetch(OVERVIEW_URL);
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    overview = await res.json();
    const hlBot = (overview.hl_bots || [])[0];
    live = hlBot ? hlBot.live : null;
    simLanes = hlBot && hlBot.sim && Array.isArray(hlBot.sim.lanes) ? hlBot.sim.lanes : [];
  } catch (err) {
    alerts.push(`Dashboard Hub (${OVERVIEW_URL}) に接続不可: ${err.message}`);
  }

  // 2. Audit Live Health & Execution Quality
  let accountAddr = live?.account_address || null;
  const argIdx = process.argv.indexOf('--user');
  if (argIdx >= 0 && process.argv[argIdx + 1]) accountAddr = process.argv[argIdx + 1];

  let longUsd = 0, shortUsd = 0, upnlTotal = 0;
  if (live) {
    if (live.mode !== 'LIVE') alerts.push(`現在モードが LIVE ではありません (${live.mode})`);
    if (!live.ws?.connected) alerts.push(`Hyperliquid WebSocket が切断状態です (${live.ws?.state})`);
    if (live.circuit_breaker_tripped) alerts.push(`サーキットブレーカー発動中: ${live.circuit_breaker_reason}`);
    const slPct = Number(live.stop_loss_pct || 12);
    const ddPct = Number(live.current_drawdown_pct || 0);
    if (ddPct >= slPct * 0.70) {
      alerts.push(`ドローダウン (-${ddPct.toFixed(1)}%) が損切CB (-${slPct.toFixed(0)}%) の 70% に接近中`);
    }
    const mkr = Number(live.mn_maker_fills_count || 0);
    const ioc = Number(live.mn_ioc_fills_count || 0);
    if (mkr + ioc >= 6 && mkr / (mkr + ioc) < 0.60) {
      alerts.push(`MN Maker 約定率が低下しています (${mkr}/${mkr + ioc} = ${(mkr / (mkr + ioc) * 100).toFixed(0)}% < 60%) — Alo追従時間/試行回数の調整候補`);
    }
    for (const p of live.open_positions || []) {
      const v = Math.abs(Number(p.position_value_usd || 0));
      if (Number(p.szi || 0) > 0) longUsd += v;
      else shortUsd += v;
      upnlTotal += Number(p.unrealized_pnl_usd || 0);
    }
  }

  // 3. Audit Real Hyperliquid Fills (7-day Maker/Taker fee attribution)
  const fillStats = {
    count7d: 0, vol7d: 0, pnl7d: 0, fee7d: 0, makerVol7d: 0, takerVol7d: 0,
  };
  if (accountAddr) {
    try {
      const fills = await hlPost({ type: 'userFills', user: accountAddr });
      const cutoff7d = nowMs - 7 * 86400 * 1000;
      for (const f of Array.isArray(fills) ? fills : []) {
        if (+f.time < cutoff7d) continue;
        const ntl = Math.abs(+f.sz * +f.px);
        const fee = +f.fee;
        const pnl = +f.closedPnl;
        const isTaker = Boolean(f.crossed);
        fillStats.count7d++; fillStats.vol7d += ntl; fillStats.pnl7d += pnl; fillStats.fee7d += fee;
        if (isTaker) fillStats.takerVol7d += ntl; else fillStats.makerVol7d += ntl;
      }
    } catch (err) {
      alerts.push(`Hyperliquid userFills 取得エラー: ${err.message}`);
    }
  }

  // 4. Fetch Fresh Market Data for Champion vs Challengers OOS Audit
  const c1h = {}, c4h = {}, fr30d = {};
  const ms1h = 115 * 86400 * 1000; // ~2760 bars (enough for 90d test + 336h warmup)
  const ms4h = 5000 * 4 * 3600 * 1000; // ~833 days (2.28yr multi-cycle!)
  for (const coin of CORE_12) {
    c1h[coin] = await fetchCandles(coin, '1h', ms1h);
    await sleep(90);
    c4h[coin] = await fetchCandles(coin, '4h', ms4h);
    await sleep(90);
    fr30d[coin] = await fetchFunding30d(coin);
    await sleep(90);
  }

  const p1h = buildPanel(c1h);
  const p4h = buildPanel(c4h);

  const LEGS_CUR = [
    { lbHrs: 72, skipHrs: 4, w: 0.25 },
    { lbHrs: 168, skipHrs: 12, w: 0.50 },
    { lbHrs: 336, skipHrs: 12, w: 0.25 },
  ];
  const LEGS_SLOW = [
    { lbHrs: 168, skipHrs: 12, w: 0.25 },
    { lbHrs: 336, skipHrs: 12, w: 0.50 },
    { lbHrs: 720, skipHrs: 24, w: 0.25 },
  ];

  const models = [
    {
      id: 'CHAMPION',
      name: 'MN v2.5 (本番: 50/40/10 + VolBrake35% + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.40, lowVolWeight: 0.10, sideClampMin: 0.40, volBrakeAnnPct: 35.0, rebalHours: 24, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH1_PURE_MOM',
      name: 'C1: Pure Skip-Mom (100/0/0 + VolBrake35% + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.00, lowVolWeight: 0.00, sideClampMin: 0.40, volBrakeAnnPct: 35.0, rebalHours: 24, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH2_BLEND_A',
      name: 'C2: Blend-A (70/25/5 + VolBrake35% + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.25, lowVolWeight: 0.05, sideClampMin: 0.40, volBrakeAnnPct: 35.0, rebalHours: 24, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH3_NO_BRAKE',
      name: 'C3: MN v2.5 (VolBrake OFF, 固定 2.0x + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.40, lowVolWeight: 0.10, sideClampMin: 0.40, volBrakeAnnPct: null, rebalHours: 24, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH4_48H',
      name: 'C4: MN v2.5 (48h リバランス + VolBrake35% + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.40, lowVolWeight: 0.10, sideClampMin: 0.40, volBrakeAnnPct: 35.0, rebalHours: 48, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH5_VOL_35_65',
      name: 'C5: MN v2.5 (Vol 35/65 広域 + VolBrake35% + Maker)',
      cfg: { legs: LEGS_CUR, residWeight: 0.40, lowVolWeight: 0.10, sideClampMin: 0.35, volBrakeAnnPct: 35.0, rebalHours: 24, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
    {
      id: 'CH6_SLOW_48H',
      name: 'C6: SlowMom (168/336/720h, 48h + Maker)',
      cfg: { legs: LEGS_SLOW, residWeight: 0.00, lowVolWeight: 0.00, sideClampMin: 0.40, volBrakeAnnPct: 35.0, rebalHours: 48, deadbandPct: 0.10, cost: MAKER_CHASE_COST },
    },
  ];

  const results = [];
  for (const m of models) {
    const s30 = runPhaseAveraged(p1h, fr30d, 365 * 24, {
      ...m.cfg, includeFunding: true, startBar: Math.max(400, p1h.n - 720), endBar: p1h.n,
    });
    const s90 = runPhaseAveraged(p1h, null, 365 * 24, {
      ...m.cfg, includeFunding: false, startBar: Math.max(400, p1h.n - 2160), endBar: p1h.n,
    });
    const s2y = runPhaseAveraged(p4h, null, 365 * 6, {
      ...m.cfg, includeFunding: false, startBar: 250, endBar: p4h.n,
    });
    results.push({ ...m, s30, s90, s2y });
  }

  // 5. Strict 3-Criterion Anti-Overfitting Promotion Gate
  const champ = results[0];
  const promoted = [];
  for (const r of results.slice(1)) {
    const pass90dSh = r.s90.sharpe >= champ.s90.sharpe + 0.25;
    const pass2ySh = r.s2y.sharpe >= champ.s2y.sharpe;
    const pass2yDd = r.s2y.maxDdPct <= champ.s2y.maxDdPct + 2.0;
    if (pass90dSh && pass2ySh && pass2yDd) {
      promoted.push(r);
    }
  }

  let verdict = 'KEEP CHAMPION (MN v2.5 継続)';
  if (promoted.length > 0) {
    verdict = `PROMOTE CANDIDATE (${promoted.map((x) => x.id).join(', ')} — 人間承認待ち)`;
  } else if (alerts.length > 0) {
    verdict = 'EXECUTION / HEALTH ALERT (運用アラート要確認)';
  }

  // BTC market context (7d / 30d)
  const btc7d = p1h.n > 168 ? (p1h.close['BTC'][p1h.n - 1] / p1h.close['BTC'][p1h.n - 169] - 1) * 100 : 0;
  const btc30d = p1h.n > 720 ? (p1h.close['BTC'][p1h.n - 1] / p1h.close['BTC'][p1h.n - 721] - 1) * 100 : 0;

  // 6. Build Markdown Report
  const totPos = longUsd + shortUsd;
  const makerRatio7d = fillStats.vol7d > 0 ? (fillStats.makerVol7d / fillStats.vol7d) * 100 : 0;
  const mdLines = [
    `# 週次クオンツ自己改善レビュー (${dateStr})`,
    ``,
    `- **実行時刻**: ${dtStr}`,
    `- **最終判定**: **${verdict}**`,
    `- **相場環境 (BTC)**: 直近7日 \`${btc7d >= 0 ? '+' : ''}${btc7d.toFixed(1)}%\` / 直近30日 \`${btc30d >= 0 ? '+' : ''}${btc30d.toFixed(1)}%\``,
    ``,
    `## 1. 本番運用 & 執行品質監査`,
  ];

  if (live) {
    mdLines.push(
      `| 項目 | 実測値 |`,
      `|---|---|`,
      `| 状態 / WebSocket | \`${live.mode}\` / \`${live.ws?.state || 'UNKNOWN'}\` |`,
      `| 口座評価額 (Equity) | \`$${Number(live.account_value_usd || 0).toFixed(2)}\` (含み \`${upnlTotal >= 0 ? '+' : ''}$${upnlTotal.toFixed(2)}\`) |`,
      `| ドローダウン / 損切CB | \`-${Number(live.current_drawdown_pct || 0).toFixed(2)}%\` / 許容 \`-${Number(live.stop_loss_pct || 12).toFixed(0)}%\` |`,
      `| 実建玉 L/S 比率 | LONG \`$${longUsd.toFixed(2)}\` (${totPos > 0 ? (longUsd / totPos * 100).toFixed(1) : '0.0'}%) / SHORT \`$${shortUsd.toFixed(2)}\` (${totPos > 0 ? (shortUsd / totPos * 100).toFixed(1) : '0.0'}%) |`,
      `| MN ボラ減速ブレーキ | ${live.mn_vol_brake_enabled ? 'ON' : 'OFF'} (7dボラ \`${Number(live.mn_basket_ann_vol_pct || 0).toFixed(1)}%\` / 実効 \`${Number(live.mn_effective_leverage || 2).toFixed(2)}x\`) |`,
      `| MN 執行内訳 (累計) | Maker \`${live.mn_maker_fills_count || 0}\`件 / IOC \`${live.mn_ioc_fills_count || 0}\`件 |`,
      `| 直近7日 実約定 (HL) | ${fillStats.count7d}件 / 出来高 \`$${fillStats.vol7d.toFixed(0)}\` / Maker比率 \`${makerRatio7d.toFixed(1)}%\` / 実現損益 \`${fillStats.pnl7d >= 0 ? '+' : ''}$${fillStats.pnl7d.toFixed(2)}\` / 手数料 \`$${fillStats.fee7d.toFixed(2)}\` |`,
    );
  } else {
    mdLines.push(`- ⚠ Dashboard Hub からライブ状態を取得できませんでした。`);
  }

  mdLines.push(``, `## 2. 運用アラート`);
  if (alerts.length === 0) {
    mdLines.push(`- 異常なし（稼働・WS・執行・DDすべて正常範囲内）`);
  } else {
    for (const a of alerts) mdLines.push(`- ⚠ ${a}`);
  }

  mdLines.push(
    ``,
    `## 3. Champion vs Challengers（全開始時刻平均 OOS 検証）`,
    ``,
    `| モデル | 直近30日 (実FR) | 直近90日 (1h) | 長期2.2年 (4h) | 昇格ゲート判定 |`,
    `|---|---:|---:|---:|:---:|`,
  );
  for (const r of results) {
    const isChamp = r.id === 'CHAMPION';
    const isProm = promoted.some((p) => p.id === r.id);
    const gate = isChamp ? '👑 本番' : (isProm ? '🚀 昇格候補' : '見送り');
    mdLines.push(
      `| ${r.name} | ${r.s30.retPct >= 0 ? '+' : ''}${r.s30.retPct.toFixed(1)}% (Sh ${r.s30.sharpe.toFixed(2)}) | ${r.s90.retPct >= 0 ? '+' : ''}${r.s90.retPct.toFixed(1)}% (Sh ${r.s90.sharpe.toFixed(2)}) | +${r.s2y.retPct.toFixed(0)}% (DD -${r.s2y.maxDdPct.toFixed(0)}%, Sh ${r.s2y.sharpe.toFixed(2)}, Cal ${r.s2y.calmar.toFixed(2)}) | ${gate} |`
    );
  }
  mdLines.push(
    ``,
    `> **昇格ゲート基準（3条件すべて同時達成時のみ提案）**:`,
    `> 1. 直近90日 全フェーズ平均 Sharpe ≥ 本番 + 0.25`,
    `> 2. 長期2.2年 全フェーズ平均 Sharpe ≥ 本番`,
    `> 3. 長期2.2年 最大DD ≤ 本番 + 2.0%`,
  );

  if (simLanes.length > 0) {
    mdLines.push(
      ``,
      `## 4. ペーパートレード・シミュレーター並走実績`,
      ``,
      `| レーン | 戦略 | 銘柄 / レバ | 評価額 | 損益率 | 備考 |`,
      `|---|---|---|---:|---:|---|`,
    );
    for (const ln of simLanes) {
      const cap = Number(ln.capital_usd || 50);
      const eq = Number(ln.equity_usd || cap);
      const ret = cap > 0 ? (eq / cap - 1) * 100 : 0;
      mdLines.push(
        `| ${ln.name || ln.id} | \`${ln.strategy || '-'}\` | ${ln.symbol || '-'} ${ln.leverage || 2}x | $${eq.toFixed(2)} | ${ret >= 0 ? '+' : ''}${ret.toFixed(2)}% | ${(ln.note || '').slice(0, 60)} |`
      );
    }
  }

  const reportPath = path.join(REVIEWS_DIR, `weekly_review_${dateStr}.md`);
  fs.writeFileSync(reportPath, mdLines.join('\n') + '\n', 'utf8');

  // Append longitudinal history JSONL
  const histEntry = {
    date: dateStr,
    ts: nowMs,
    verdict,
    alerts,
    equity_usd: live ? Number(live.account_value_usd || 0) : null,
    dd_pct: live ? Number(live.current_drawdown_pct || 0) : null,
    stop_loss_pct: live ? Number(live.stop_loss_pct || 12) : null,
    maker_fills: live ? Number(live.mn_maker_fills_count || 0) : 0,
    ioc_fills: live ? Number(live.mn_ioc_fills_count || 0) : 0,
    basket_vol_pct: live ? Number(live.mn_basket_ann_vol_pct || 0) : null,
    btc_7d_pct: +btc7d.toFixed(2),
    champ_30d_ret: +champ.s30.retPct.toFixed(2),
    champ_90d_sh: +champ.s90.sharpe.toFixed(2),
    champ_2y_sh: +champ.s2y.sharpe.toFixed(2),
    promoted: promoted.map((p) => p.id),
  };
  fs.appendFileSync(path.join(REVIEWS_DIR, 'history.jsonl'), JSON.stringify(histEntry) + '\n', 'utf8');

  console.log(`=== WEEKLY QUANT REVIEW COMPLETE (${dateStr}) ===`);
  console.log(`Verdict: ${verdict}`);
  console.log(`Report : ${reportPath}`);
  console.log(`Live   : Equity=$${histEntry.equity_usd?.toFixed(2) ?? 'N/A'} | DD=-${histEntry.dd_pct?.toFixed(2) ?? 'N/A'}% | Maker=${histEntry.maker_fills}/IOC=${histEntry.ioc_fills} | 7dVol=${histEntry.basket_vol_pct?.toFixed(1) ?? 'N/A'}%`);
  console.log(`Champ  : 30d=${champ.s30.retPct.toFixed(1)}% (Sh ${champ.s30.sharpe.toFixed(2)}) | 90d=${champ.s90.retPct.toFixed(1)}% (Sh ${champ.s90.sharpe.toFixed(2)}) | 2.2y=+${champ.s2y.retPct.toFixed(0)}% (DD -${champ.s2y.maxDdPct.toFixed(0)}%, Sh ${champ.s2y.sharpe.toFixed(2)})`);
  if (promoted.length) console.log(`Promote Candidates: ${promoted.map((p) => p.name).join('; ')}`);
  if (alerts.length) console.log(`Alerts: ${alerts.join(' | ')}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
