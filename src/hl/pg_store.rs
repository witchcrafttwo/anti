use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::Result;
use serde_json::Value;
use tokio::sync::{mpsc, RwLock};
use tracing::{info, warn};

use crate::{
    ai_committee::{
        compute_brier_score, evaluate_outcome_hit, AiCalibrationStats,
        AI_CALIBRATION_MIN_SAMPLES,
    },
    client::HlUserFill,
};

const PG_CHANNEL_CAPACITY: usize = 512;

#[derive(Debug, Clone, Default)]
pub struct PgStoreRuntimeStats {
    pub configured: bool,
    pub connected: bool,
    pub last_error: Option<String>,
    pub dropped_events: u64,
    pub calibration: AiCalibrationStats,
}

#[derive(Debug, Clone)]
pub struct PgAiRunRecord {
    pub run_unix: u64,
    pub model_analyst: String,
    pub model_bull: String,
    pub model_bear: String,
    pub model_judge: String,
    pub input_summary_json: Value,
    pub analyst_json: Value,
    pub bull_json: Value,
    pub bear_json: Value,
    pub judge_json: Value,
    pub guard_json: Value,
    pub judge_verdict: String,
    pub final_verdict: String,
    pub adopted_plan: String,
    pub adopted_symbol: String,
    pub executed: bool,
    pub raw_confidence: u8,
    pub calibrated_confidence: f64,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: f64,
    pub execution_note: String,
    pub entry_equity_usd: f64,
    pub entry_symbol_px: f64,
}

#[derive(Debug, Clone)]
pub struct PgLiveFillRecord {
    pub fill_key: String,
    pub oid: Option<u64>,
    pub tid: Option<u64>,
    pub tx_hash: Option<String>,
    pub filled_at_ms: u64,
    pub symbol: String,
    pub side: String,
    pub dir: String,
    pub px: f64,
    pub sz: f64,
    pub notional_usd: f64,
    pub closed_pnl_usd: f64,
    pub fee_usd: f64,
    pub net_pnl_usd: f64,
    pub strategy_mode: String,
    pub preset_id: String,
}

#[derive(Debug, Clone)]
pub struct PgEquitySnapshotRecord {
    pub recorded_unix: u64,
    pub account_value_usd: f64,
    pub withdrawable_usd: f64,
    pub total_margin_used_usd: f64,
    pub drawdown_pct: f64,
    pub positions_json: Value,
    pub strategy_mode: String,
    pub sub_plan: String,
    pub preset_id: String,
    pub regime_id: String,
    pub fear_greed_value: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct PgSwitchEventRecord {
    pub event_unix: u64,
    pub event_type: String,
    pub from_strategy: String,
    pub from_preset: String,
    pub from_symbol: String,
    pub to_strategy: String,
    pub to_preset: String,
    pub to_symbol: String,
    pub reason: String,
    pub equity_usd: f64,
}

#[derive(Debug, Clone)]
pub struct PgSimSnapshotRecord {
    pub recorded_unix: u64,
    pub lane_id: String,
    pub strategy: String,
    pub symbol: String,
    pub leverage: i32,
    pub equity_usd: f64,
    pub pnl_pct: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub fees_usd: f64,
    pub fills_count: u64,
    pub max_drawdown_pct: f64,
    pub stop_loss_count: u32,
    pub status_note: String,
}

#[derive(Debug, Clone)]
pub enum PgWriteEvent {
    AiCommitteeRun(Box<PgAiRunRecord>),
    ResolveOutcomes {
        now_unix: u64,
        equity_usd: f64,
        mark_prices: HashMap<String, f64>,
    },
    LiveFills(Vec<PgLiveFillRecord>),
    EquitySnapshot(PgEquitySnapshotRecord),
    SwitchEvent(PgSwitchEventRecord),
    SimSnapshots(Vec<PgSimSnapshotRecord>),
}

/// Deterministic deduplication key for Hyperliquid fills (`tid` preferred, else `oid+time+coin+px+sz+hash`).
pub fn build_fill_dedup_key(fill: &HlUserFill) -> String {
    if let Some(tid) = fill.tid {
        format!("tid:{tid}:{}:{}", fill.coin, fill.oid)
    } else {
        let h = fill.hash.as_deref().unwrap_or("-");
        format!(
            "oid:{}:{}:{}:{:.6}:{:.6}:{h}",
            fill.oid, fill.time_ms, fill.coin, fill.px, fill.sz
        )
    }
}

#[derive(Clone)]
pub struct PgStoreHandle {
    tx: Option<mpsc::Sender<PgWriteEvent>>,
    stats: Arc<RwLock<PgStoreRuntimeStats>>,
    dropped_counter: Arc<AtomicU64>,
}

impl PgStoreHandle {
    pub fn disabled() -> Self {
        Self {
            tx: None,
            stats: Arc::new(RwLock::new(PgStoreRuntimeStats::default())),
            dropped_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn start(database_url: Option<String>) -> Self {
        let Some(url) = database_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()) else {
            return Self::disabled();
        };

        let stats = Arc::new(RwLock::new(PgStoreRuntimeStats {
            configured: true,
            ..Default::default()
        }));
        let dropped_counter = Arc::new(AtomicU64::new(0));

        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (tx, rx) = mpsc::channel::<PgWriteEvent>(PG_CHANNEL_CAPACITY);
            let st_clone = Arc::clone(&stats);
            rt.spawn(async move {
                run_pg_writer_loop(url, rx, st_clone).await;
            });
            Self {
                tx: Some(tx),
                stats,
                dropped_counter,
            }
        } else {
            // Outside an active Tokio runtime (e.g., synchronous unit test): keep configured state without panicking
            Self {
                tx: None,
                stats,
                dropped_counter,
            }
        }
    }

    #[cfg(test)]
    fn with_channel_for_test(tx: mpsc::Sender<PgWriteEvent>) -> Self {
        Self {
            tx: Some(tx),
            stats: Arc::new(RwLock::new(PgStoreRuntimeStats {
                configured: true,
                ..Default::default()
            })),
            dropped_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.tx.is_some()
    }

    /// Enqueues a write event without ever blocking the trading loop.
    pub fn enqueue(&self, event: PgWriteEvent) {
        let Some(ref tx) = self.tx else {
            return;
        };
        if let Err(err) = tx.try_send(event) {
            let dropped = self.dropped_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped.is_multiple_of(25) {
                warn!(
                    dropped_events = dropped,
                    reason = %err,
                    "PostgreSQL write queue full or closed; dropping non-critical persistence event"
                );
            }
        }
    }

    pub fn snapshot_stats(&self) -> PgStoreRuntimeStats {
        let mut st = self
            .stats
            .try_read()
            .map(|g| g.clone())
            .unwrap_or_default();
        st.dropped_events = self.dropped_counter.load(Ordering::Relaxed);
        st
    }
}

fn should_use_tls(url: &str) -> (bool, bool) {
    let lc = url.to_ascii_lowercase();
    if lc.contains("sslmode=verify-full") || lc.contains("sslmode=verify-ca") {
        (true, false)
    } else if lc.contains("sslmode=require") {
        (true, true)
    } else {
        (false, false)
    }
}

async fn connect_pg_client(url: &str) -> Result<tokio_postgres::Client> {
    let (use_tls, accept_invalid_certs) = should_use_tls(url);
    if use_tls {
        let mut builder = native_tls::TlsConnector::builder();
        if accept_invalid_certs {
            builder.danger_accept_invalid_certs(true);
        }
        let connector = builder.build()?;
        let tls = postgres_native_tls::MakeTlsConnector::new(connector);
        let (client, connection) = tokio_postgres::connect(url, tls).await?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                warn!(error = %err, "PostgreSQL TLS connection terminated");
            }
        });
        Ok(client)
    } else {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                warn!(error = %err, "PostgreSQL connection terminated");
            }
        });
        Ok(client)
    }
}

async fn ensure_schema(client: &tokio_postgres::Client) -> Result<()> {
    client
        .batch_execute(
            r#"
            CREATE TABLE IF NOT EXISTS ai_committee_runs (
                id BIGSERIAL PRIMARY KEY,
                run_unix BIGINT NOT NULL UNIQUE,
                recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                model_analyst TEXT NOT NULL,
                model_bull TEXT NOT NULL,
                model_bear TEXT NOT NULL,
                model_judge TEXT NOT NULL,
                input_summary_json JSONB NOT NULL,
                analyst_json JSONB NOT NULL,
                bull_json JSONB NOT NULL,
                bear_json JSONB NOT NULL,
                judge_json JSONB NOT NULL,
                guard_json JSONB NOT NULL,
                judge_verdict TEXT NOT NULL,
                final_verdict TEXT NOT NULL,
                adopted_plan TEXT NOT NULL,
                adopted_symbol TEXT NOT NULL,
                executed BOOLEAN NOT NULL,
                raw_confidence INT NOT NULL,
                calibrated_confidence DOUBLE PRECISION NOT NULL,
                prompt_tokens BIGINT NOT NULL,
                output_tokens BIGINT NOT NULL,
                total_tokens BIGINT NOT NULL,
                estimated_cost_usd DOUBLE PRECISION NOT NULL,
                execution_note TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_ai_committee_runs_recorded_at
                ON ai_committee_runs (recorded_at DESC);

            CREATE TABLE IF NOT EXISTS ai_committee_outcomes (
                id BIGSERIAL PRIMARY KEY,
                run_unix BIGINT NOT NULL UNIQUE,
                target_plan TEXT NOT NULL,
                target_symbol TEXT NOT NULL,
                verdict TEXT NOT NULL,
                raw_confidence INT NOT NULL,
                calibrated_confidence DOUBLE PRECISION NOT NULL,
                entry_equity_usd DOUBLE PRECISION NOT NULL,
                entry_symbol_px DOUBLE PRECISION NOT NULL,
                resolved_4h_unix BIGINT,
                equity_4h_usd DOUBLE PRECISION,
                symbol_4h_px DOUBLE PRECISION,
                equity_chg_4h_pct DOUBLE PRECISION,
                symbol_chg_4h_pct DOUBLE PRECISION,
                hit_4h BOOLEAN,
                resolved_24h_unix BIGINT,
                equity_24h_usd DOUBLE PRECISION,
                symbol_24h_px DOUBLE PRECISION,
                equity_chg_24h_pct DOUBLE PRECISION,
                symbol_chg_24h_pct DOUBLE PRECISION,
                hit_24h BOOLEAN,
                brier_score DOUBLE PRECISION,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );

            CREATE TABLE IF NOT EXISTS hl_live_fills (
                id BIGSERIAL PRIMARY KEY,
                fill_key TEXT NOT NULL UNIQUE,
                oid BIGINT,
                tid BIGINT,
                tx_hash TEXT,
                filled_at_ms BIGINT NOT NULL,
                symbol TEXT NOT NULL,
                side TEXT NOT NULL,
                dir TEXT NOT NULL,
                px DOUBLE PRECISION NOT NULL,
                sz DOUBLE PRECISION NOT NULL,
                notional_usd DOUBLE PRECISION NOT NULL,
                closed_pnl_usd DOUBLE PRECISION NOT NULL,
                fee_usd DOUBLE PRECISION NOT NULL,
                net_pnl_usd DOUBLE PRECISION NOT NULL,
                strategy_mode TEXT NOT NULL,
                preset_id TEXT NOT NULL,
                recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );
            CREATE INDEX IF NOT EXISTS idx_hl_live_fills_time_ms
                ON hl_live_fills (filled_at_ms DESC);

            CREATE TABLE IF NOT EXISTS hl_equity_snapshots (
                id BIGSERIAL PRIMARY KEY,
                recorded_unix BIGINT NOT NULL,
                recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                account_value_usd DOUBLE PRECISION NOT NULL,
                withdrawable_usd DOUBLE PRECISION NOT NULL,
                total_margin_used_usd DOUBLE PRECISION NOT NULL,
                drawdown_pct DOUBLE PRECISION NOT NULL,
                positions_json JSONB NOT NULL,
                strategy_mode TEXT NOT NULL,
                sub_plan TEXT NOT NULL,
                preset_id TEXT NOT NULL,
                regime_id TEXT NOT NULL,
                fear_greed_value INT
            );
            CREATE INDEX IF NOT EXISTS idx_hl_equity_snapshots_recorded_at
                ON hl_equity_snapshots (recorded_at DESC);

            CREATE TABLE IF NOT EXISTS hl_switch_events (
                id BIGSERIAL PRIMARY KEY,
                event_unix BIGINT NOT NULL,
                recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                event_type TEXT NOT NULL,
                from_strategy TEXT NOT NULL,
                from_preset TEXT NOT NULL,
                from_symbol TEXT NOT NULL,
                to_strategy TEXT NOT NULL,
                to_preset TEXT NOT NULL,
                to_symbol TEXT NOT NULL,
                reason TEXT NOT NULL,
                equity_usd DOUBLE PRECISION NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hl_switch_events_recorded_at
                ON hl_switch_events (recorded_at DESC);

            CREATE TABLE IF NOT EXISTS hl_sim_snapshots (
                id BIGSERIAL PRIMARY KEY,
                recorded_unix BIGINT NOT NULL,
                recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                lane_id TEXT NOT NULL,
                strategy TEXT NOT NULL,
                symbol TEXT NOT NULL,
                leverage INT NOT NULL,
                equity_usd DOUBLE PRECISION NOT NULL,
                pnl_pct DOUBLE PRECISION NOT NULL,
                realized_pnl_usd DOUBLE PRECISION NOT NULL,
                unrealized_pnl_usd DOUBLE PRECISION NOT NULL,
                fees_usd DOUBLE PRECISION NOT NULL,
                fills_count BIGINT NOT NULL,
                max_drawdown_pct DOUBLE PRECISION NOT NULL,
                stop_loss_count INT NOT NULL,
                status_note TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hl_sim_snapshots_recorded_at
                ON hl_sim_snapshots (recorded_at DESC);
            CREATE INDEX IF NOT EXISTS idx_hl_sim_snapshots_strat_sym_time
                ON hl_sim_snapshots (strategy, symbol, recorded_at DESC);
            "#,
        )
        .await?;
    Ok(())
}

async fn load_calibration_stats(client: &tokio_postgres::Client) -> Result<AiCalibrationStats> {
    let rows = client
        .query(
            "SELECT raw_confidence, hit_4h, hit_24h, brier_score FROM ai_committee_outcomes ORDER BY id DESC LIMIT 500",
            &[],
        )
        .await?;

    let mut resolved = 0u64;
    let mut resolved_4h = 0u64;
    let mut resolved_24h = 0u64;
    let mut hits = 0u64;
    let mut conf_sum = 0.0;
    let mut brier_sum = 0.0;
    let mut brier_cnt = 0u64;

    for row in rows {
        let raw_conf: i32 = row.get(0);
        let hit_4h: Option<bool> = row.get(1);
        let hit_24h: Option<bool> = row.get(2);
        let brier: Option<f64> = row.get(3);
        if hit_4h.is_some() {
            resolved_4h += 1;
        }
        if hit_24h.is_some() {
            resolved_24h += 1;
        }
        if let Some(hit) = hit_24h.or(hit_4h) {
            resolved += 1;
            if hit {
                hits += 1;
            }
            let clamped = raw_conf.clamp(0, 100) as f64;
            conf_sum += clamped;
            brier_sum += brier.unwrap_or_else(|| compute_brier_score(raw_conf.clamp(0, 100) as u8, hit));
            brier_cnt += 1;
        }
    }

    if resolved == 0 {
        return Ok(AiCalibrationStats::default());
    }
    let hit_rate_pct = (hits as f64 / resolved as f64) * 100.0;
    let mean_confidence_pct = conf_sum / resolved as f64;
    let calibration_factor = if resolved >= AI_CALIBRATION_MIN_SAMPLES && mean_confidence_pct > 1e-6
    {
        (hit_rate_pct / mean_confidence_pct).clamp(0.0, 1.0)
    } else {
        1.0
    };

    Ok(AiCalibrationStats {
        resolved_count: resolved,
        resolved_4h_count: resolved_4h,
        resolved_24h_count: resolved_24h,
        hit_count: hits,
        hit_rate_pct,
        mean_confidence_pct,
        brier_score: (brier_cnt > 0).then_some(brier_sum / brier_cnt as f64),
        calibration_factor,
    })
}

async fn write_single_event(
    client: &mut tokio_postgres::Client,
    event: PgWriteEvent,
    stats: &Arc<RwLock<PgStoreRuntimeStats>>,
) -> Result<()> {
    match event {
        PgWriteEvent::AiCommitteeRun(r) => {
            client
                .execute(
                    r#"
                    INSERT INTO ai_committee_runs (
                        run_unix, model_analyst, model_bull, model_bear, model_judge,
                        input_summary_json, analyst_json, bull_json, bear_json, judge_json, guard_json,
                        judge_verdict, final_verdict, adopted_plan, adopted_symbol, executed,
                        raw_confidence, calibrated_confidence, prompt_tokens, output_tokens, total_tokens,
                        estimated_cost_usd, execution_note
                    ) VALUES (
                        $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23
                    ) ON CONFLICT (run_unix) DO NOTHING
                    "#,
                    &[
                        &(r.run_unix as i64),
                        &r.model_analyst,
                        &r.model_bull,
                        &r.model_bear,
                        &r.model_judge,
                        &r.input_summary_json,
                        &r.analyst_json,
                        &r.bull_json,
                        &r.bear_json,
                        &r.judge_json,
                        &r.guard_json,
                        &r.judge_verdict,
                        &r.final_verdict,
                        &r.adopted_plan,
                        &r.adopted_symbol,
                        &r.executed,
                        &(r.raw_confidence as i32),
                        &r.calibrated_confidence,
                        &(r.prompt_tokens as i64),
                        &(r.output_tokens as i64),
                        &(r.total_tokens as i64),
                        &r.estimated_cost_usd,
                        &r.execution_note,
                    ],
                )
                .await?;
            client
                .execute(
                    r#"
                    INSERT INTO ai_committee_outcomes (
                        run_unix, target_plan, target_symbol, verdict, raw_confidence, calibrated_confidence,
                        entry_equity_usd, entry_symbol_px
                    ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
                    ON CONFLICT (run_unix) DO NOTHING
                    "#,
                    &[
                        &(r.run_unix as i64),
                        &r.adopted_plan,
                        &r.adopted_symbol,
                        &r.final_verdict,
                        &(r.raw_confidence as i32),
                        &r.calibrated_confidence,
                        &r.entry_equity_usd,
                        &r.entry_symbol_px,
                    ],
                )
                .await?;
        }
        PgWriteEvent::ResolveOutcomes {
            now_unix,
            equity_usd,
            mark_prices,
        } => {
            let due_4h_cutoff = now_unix.saturating_sub(4 * 3600) as i64;
            let due_24h_cutoff = now_unix.saturating_sub(24 * 3600) as i64;
            let pending = client
                .query(
                    r#"
                    SELECT id, run_unix, target_plan, target_symbol, verdict, raw_confidence,
                           entry_equity_usd, entry_symbol_px, hit_4h, hit_24h
                    FROM ai_committee_outcomes
                    WHERE (hit_4h IS NULL AND run_unix <= $1)
                       OR (hit_24h IS NULL AND run_unix <= $2)
                    ORDER BY id ASC
                    LIMIT 50
                    "#,
                    &[&due_4h_cutoff, &due_24h_cutoff],
                )
                .await?;

            let mut resolved_any = false;
            for row in pending {
                let id: i64 = row.get(0);
                let run_unix: i64 = row.get(1);
                let plan: String = row.get(2);
                let symbol: String = row.get(3);
                let verdict: String = row.get(4);
                let raw_conf: i32 = row.get(5);
                let entry_eq: f64 = row.get(6);
                let entry_px: f64 = row.get(7);
                let cur_h4: Option<bool> = row.get(8);
                let cur_h24: Option<bool> = row.get(9);
                let sym_px = mark_prices.get(&symbol).copied().unwrap_or(0.0);
                if sym_px <= 0.0 || !sym_px.is_finite() {
                    continue;
                }
                let eq_chg = if entry_eq > 0.0 && equity_usd > 0.0 {
                    (equity_usd - entry_eq) / entry_eq * 100.0
                } else {
                    0.0
                };
                let sym_chg = if entry_px > 0.0 {
                    (sym_px - entry_px) / entry_px * 100.0
                } else {
                    0.0
                };
                let elapsed = (now_unix as i64).saturating_sub(run_unix);
                let conf_u8 = raw_conf.clamp(0, 100) as u8;

                if cur_h4.is_none() && elapsed >= 4 * 3600 {
                    let h4 = evaluate_outcome_hit(&verdict, &plan, entry_eq, eq_chg, sym_chg);
                    let brier = compute_brier_score(conf_u8, h4);
                    client
                        .execute(
                            r#"
                            UPDATE ai_committee_outcomes
                            SET resolved_4h_unix=$1, equity_4h_usd=$2, symbol_4h_px=$3,
                                equity_chg_4h_pct=$4, symbol_chg_4h_pct=$5, hit_4h=$6,
                                brier_score=COALESCE(brier_score, $7), updated_at=NOW()
                            WHERE id=$8
                            "#,
                            &[
                                &(now_unix as i64),
                                &equity_usd,
                                &sym_px,
                                &eq_chg,
                                &sym_chg,
                                &h4,
                                &brier,
                                &id,
                            ],
                        )
                        .await?;
                    resolved_any = true;
                }
                if cur_h24.is_none() && elapsed >= 24 * 3600 {
                    let h24 = evaluate_outcome_hit(&verdict, &plan, entry_eq, eq_chg, sym_chg);
                    let brier = compute_brier_score(conf_u8, h24);
                    client
                        .execute(
                            r#"
                            UPDATE ai_committee_outcomes
                            SET resolved_24h_unix=$1, equity_24h_usd=$2, symbol_24h_px=$3,
                                equity_chg_24h_pct=$4, symbol_chg_24h_pct=$5, hit_24h=$6,
                                brier_score=$7, updated_at=NOW()
                            WHERE id=$8
                            "#,
                            &[
                                &(now_unix as i64),
                                &equity_usd,
                                &sym_px,
                                &eq_chg,
                                &sym_chg,
                                &h24,
                                &brier,
                                &id,
                            ],
                        )
                        .await?;
                    resolved_any = true;
                }
            }
            if resolved_any {
                if let Ok(cal) = load_calibration_stats(client).await {
                    let mut st = stats.write().await;
                    st.calibration = cal;
                }
            }
        }
        PgWriteEvent::LiveFills(fills) => {
            if fills.is_empty() {
                return Ok(());
            }
            let tx = client.transaction().await?;
            let stmt = tx
                .prepare(
                    r#"
                    INSERT INTO hl_live_fills (
                        fill_key, oid, tid, tx_hash, filled_at_ms, symbol, side, dir,
                        px, sz, notional_usd, closed_pnl_usd, fee_usd, net_pnl_usd, strategy_mode, preset_id
                    ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
                    ON CONFLICT (fill_key) DO NOTHING
                    "#,
                )
                .await?;
            for f in fills {
                let oid_i64 = f.oid.map(|v| v as i64);
                let tid_i64 = f.tid.map(|v| v as i64);
                tx.execute(
                    &stmt,
                    &[
                        &f.fill_key,
                        &oid_i64,
                        &tid_i64,
                        &f.tx_hash,
                        &(f.filled_at_ms as i64),
                        &f.symbol,
                        &f.side,
                        &f.dir,
                        &f.px,
                        &f.sz,
                        &f.notional_usd,
                        &f.closed_pnl_usd,
                        &f.fee_usd,
                        &f.net_pnl_usd,
                        &f.strategy_mode,
                        &f.preset_id,
                    ],
                )
                .await?;
            }
            tx.commit().await?;
        }
        PgWriteEvent::EquitySnapshot(s) => {
            client
                .execute(
                    r#"
                    INSERT INTO hl_equity_snapshots (
                        recorded_unix, account_value_usd, withdrawable_usd, total_margin_used_usd,
                        drawdown_pct, positions_json, strategy_mode, sub_plan, preset_id, regime_id, fear_greed_value
                    ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
                    "#,
                    &[
                        &(s.recorded_unix as i64),
                        &s.account_value_usd,
                        &s.withdrawable_usd,
                        &s.total_margin_used_usd,
                        &s.drawdown_pct,
                        &s.positions_json,
                        &s.strategy_mode,
                        &s.sub_plan,
                        &s.preset_id,
                        &s.regime_id,
                        &s.fear_greed_value,
                    ],
                )
                .await?;
        }
        PgWriteEvent::SwitchEvent(ev) => {
            client
                .execute(
                    r#"
                    INSERT INTO hl_switch_events (
                        event_unix, event_type, from_strategy, from_preset, from_symbol,
                        to_strategy, to_preset, to_symbol, reason, equity_usd
                    ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
                    "#,
                    &[
                        &(ev.event_unix as i64),
                        &ev.event_type,
                        &ev.from_strategy,
                        &ev.from_preset,
                        &ev.from_symbol,
                        &ev.to_strategy,
                        &ev.to_preset,
                        &ev.to_symbol,
                        &ev.reason,
                        &ev.equity_usd,
                    ],
                )
                .await?;
        }
        PgWriteEvent::SimSnapshots(rows) => {
            if rows.is_empty() {
                return Ok(());
            }
            let tx = client.transaction().await?;
            let stmt = tx
                .prepare(
                    r#"
                    INSERT INTO hl_sim_snapshots (
                        recorded_unix, lane_id, strategy, symbol, leverage, equity_usd,
                        pnl_pct, realized_pnl_usd, unrealized_pnl_usd, fees_usd, fills_count,
                        max_drawdown_pct, stop_loss_count, status_note
                    ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
                    "#,
                )
                .await?;
            for r in rows {
                tx.execute(
                    &stmt,
                    &[
                        &(r.recorded_unix as i64),
                        &r.lane_id,
                        &r.strategy,
                        &r.symbol,
                        &r.leverage,
                        &r.equity_usd,
                        &r.pnl_pct,
                        &r.realized_pnl_usd,
                        &r.unrealized_pnl_usd,
                        &r.fees_usd,
                        &(r.fills_count as i64),
                        &r.max_drawdown_pct,
                        &(r.stop_loss_count as i32),
                        &r.status_note,
                    ],
                )
                .await?;
            }
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn run_pg_writer_loop(
    url: String,
    mut rx: mpsc::Receiver<PgWriteEvent>,
    stats: Arc<RwLock<PgStoreRuntimeStats>>,
) {
    let mut backoff_secs = 2u64;
    let mut pending_retry: Option<PgWriteEvent> = None;

    loop {
        match connect_pg_client(&url).await {
            Ok(mut client) => {
                if let Err(err) = ensure_schema(&client).await {
                    warn!(error = %err, "PostgreSQL schema initialization failed");
                    {
                        let mut st = stats.write().await;
                        st.connected = false;
                        st.last_error = Some(format!("スキーマ作成失敗: {err}"));
                    }
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(60);
                    continue;
                }
                let cal = load_calibration_stats(&client).await.unwrap_or_default();
                {
                    let mut st = stats.write().await;
                    st.connected = true;
                    st.last_error = None;
                    st.calibration = cal;
                }
                info!("Connected to PostgreSQL unified store and verified 6 tables");
                backoff_secs = 2;

                loop {
                    let next_evt = if let Some(ev) = pending_retry.take() {
                        Some(ev)
                    } else {
                        rx.recv().await
                    };
                    let Some(ev) = next_evt else {
                        return;
                    };
                    if let Err(err) = write_single_event(&mut client, ev.clone(), &stats).await {
                        warn!(error = %err, "PostgreSQL write failed; scheduling reconnect");
                        pending_retry = Some(ev);
                        let mut st = stats.write().await;
                        st.connected = false;
                        st.last_error = Some(err.to_string());
                        break;
                    }
                }
            }
            Err(err) => {
                warn!(
                    error = %err,
                    reconnect_secs = backoff_secs,
                    "Failed connecting to PostgreSQL; falling back to local JSON until reconnect"
                );
                {
                    let mut st = stats.write().await;
                    st.connected = false;
                    st.last_error = Some(err.to_string());
                }
                // Drain backlog if disconnected so channel does not stall once back up
                while rx.len() > PG_CHANNEL_CAPACITY / 2 {
                    if rx.try_recv().is_err() {
                        break;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_pg_store_drops_safely_without_db_url() {
        let store = PgStoreHandle::start(None);
        assert!(!store.is_configured());
        let st = store.snapshot_stats();
        assert!(!st.configured);
        assert!(!st.connected);
        store.enqueue(PgWriteEvent::SwitchEvent(PgSwitchEventRecord {
            event_unix: 1_700_000_000,
            event_type: "test".to_string(),
            from_strategy: "grid".to_string(),
            from_preset: "grid_std".to_string(),
            from_symbol: "SOL".to_string(),
            to_strategy: "grid".to_string(),
            to_preset: "grid_wide".to_string(),
            to_symbol: "SOL".to_string(),
            reason: "fallback test".to_string(),
            equity_usd: 150.0,
        }));
        assert_eq!(store.snapshot_stats().dropped_events, 0);
    }

    #[test]
    fn bounded_queue_drops_without_blocking_when_full() {
        let (tx, mut rx) = mpsc::channel(2);
        let store = PgStoreHandle::with_channel_for_test(tx);
        for i in 0..5 {
            store.enqueue(PgWriteEvent::SwitchEvent(PgSwitchEventRecord {
                event_unix: 1_700_000_000 + i,
                event_type: "overflow".to_string(),
                from_strategy: "grid".to_string(),
                from_preset: "grid_std".to_string(),
                from_symbol: "SOL".to_string(),
                to_strategy: "bb_reversion".to_string(),
                to_preset: "grid_std".to_string(),
                to_symbol: "SOL".to_string(),
                reason: "test".to_string(),
                equity_usd: 200.0,
            }));
        }
        let stats = store.snapshot_stats();
        assert_eq!(stats.dropped_events, 3);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn fill_dedup_key_prefers_tid_and_falls_back_to_oid_composite() {
        let with_tid = HlUserFill {
            oid: 100,
            tid: Some(999_888),
            hash: Some("0xabc".to_string()),
            cloid: None,
            time_ms: 1_700_000_000_000,
            side: "B".to_string(),
            dir: "Open Long".to_string(),
            coin: "SOL".to_string(),
            px: 120.5,
            sz: 0.25,
            closed_pnl: 0.0,
            fee: 0.005,
        };
        assert_eq!(build_fill_dedup_key(&with_tid), "tid:999888:SOL:100");

        let no_tid = HlUserFill {
            tid: None,
            ..with_tid
        };
        assert!(build_fill_dedup_key(&no_tid).starts_with("oid:100:1700000000000:SOL:120.500000"));
    }
}
