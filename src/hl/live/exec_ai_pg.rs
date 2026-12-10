use serde_json::{json, Value};
use tracing::{info, warn};

use crate::{
    ai_activity::AiEventKind,
    ai_committee::{
        apply_hard_guards, compute_brier_score, evaluate_outcome_hit, fetch_news_and_fng,
        run_committee_debate, AiAccountSnapshot, AiCoinMetric, AiCommitteeRunBrief,
        AiCommitteeRunOutcome, AiCommitteeRunSummary, AiCommitteeSuccessOutcome,
        AiMarketContextPack, AiPositionBrief, AiSimLaneBrief, GeminiEndpoint, HardGuardInput, LocalAiOutcomeRecord,
        GEMINI_API_BASE_URL, MAX_RECENT_LOCAL_OUTCOMES, MAX_RECENT_RUN_BRIEFS,
    },
    client::{HlCandle, HlOrderWire, HlUserFill},
    pg_store::{
        build_fill_dedup_key, PgAiRunRecord, PgEquitySnapshotRecord, PgLiveFillRecord,
        PgSimSnapshotRecord, PgWriteEvent,
    },
};

use super::*;

fn pct_return_from_bars(candles: &[HlCandle], lookback: usize, live_px: f64) -> f64 {
    if candles.len() < 2 || !live_px.is_finite() || live_px <= 0.0 {
        return 0.0;
    }
    let completed = &candles[..candles.len() - 1];
    if completed.len() <= lookback {
        return 0.0;
    }
    let base = completed[completed.len() - 1 - lookback].close;
    if base.is_finite() && base > 0.0 {
        (live_px - base) / base * 100.0
    } else {
        0.0
    }
}

impl HlLiveManager {
    pub(super) fn enqueue_pg_fills(&mut self, fills: &[HlUserFill]) {
        if !self.pg_store.is_configured() || fills.is_empty() {
            return;
        }
        let mut batch = Vec::new();
        for f in fills {
            let key = build_fill_dedup_key(f);
            if self.seen_fill_keys.contains(&key) {
                continue;
            }
            if self.seen_fill_keys.len() >= 2000 {
                self.seen_fill_keys.clear();
            }
            self.seen_fill_keys.insert(key.clone());
            let notional_usd = f.px.abs() * f.sz.abs();
            batch.push(PgLiveFillRecord {
                fill_key: key,
                oid: Some(f.oid),
                tid: f.tid,
                tx_hash: f.hash.clone(),
                filled_at_ms: f.time_ms,
                symbol: f.coin.clone(),
                side: f.side.clone(),
                dir: f.dir.clone(),
                px: f.px,
                sz: f.sz,
                notional_usd,
                closed_pnl_usd: f.closed_pnl,
                fee_usd: f.fee,
                net_pnl_usd: f.closed_pnl - f.fee,
                strategy_mode: self.strategy_mode.id().to_string(),
                preset_id: self.preset_id.clone(),
            });
        }
        if !batch.is_empty() {
            self.pg_store.enqueue(PgWriteEvent::LiveFills(batch));
        }
    }

    fn resolve_local_ai_outcomes(
        &mut self,
        now_unix: u64,
        equity_usd: f64,
        mark_prices: &HashMap<String, f64>,
    ) {
        for rec in &mut self.ai_committee_local_outcomes {
            let sym_px = mark_prices.get(&rec.target_symbol).copied().unwrap_or(0.0);
            if !sym_px.is_finite() || sym_px <= 0.0 {
                continue;
            }
            let elapsed = now_unix.saturating_sub(rec.run_unix);
            let eq_chg = if rec.entry_equity_usd > 0.0 && equity_usd > 0.0 {
                (equity_usd - rec.entry_equity_usd) / rec.entry_equity_usd * 100.0
            } else {
                0.0
            };
            let sym_chg = if rec.entry_symbol_px > 0.0 {
                (sym_px - rec.entry_symbol_px) / rec.entry_symbol_px * 100.0
            } else {
                0.0
            };
            if rec.hit_4h.is_none() && elapsed >= 4 * 3600 {
                let h4 = evaluate_outcome_hit(
                    &rec.verdict,
                    &rec.target_plan,
                    rec.entry_equity_usd,
                    eq_chg,
                    sym_chg,
                );
                rec.hit_4h = Some(h4);
                if rec.brier_score.is_none() {
                    rec.brier_score = Some(compute_brier_score(rec.raw_confidence, h4));
                }
            }
            if rec.hit_24h.is_none() && elapsed >= 24 * 3600 {
                let h24 = evaluate_outcome_hit(
                    &rec.verdict,
                    &rec.target_plan,
                    rec.entry_equity_usd,
                    eq_chg,
                    sym_chg,
                );
                rec.hit_24h = Some(h24);
                rec.brier_score = Some(compute_brier_score(rec.raw_confidence, h24));
            }
        }
    }

    pub(super) async fn emit_pg_periodic_snapshots(
        &mut self,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let mark_prices: HashMap<String, f64> = markets
            .iter()
            .filter(|(_, m)| m.mark_px.is_finite() && m.mark_px > 0.0)
            .map(|(k, m)| (k.clone(), m.mark_px))
            .collect();
        let eq_now = self.last_account.account_value_usd;

        if now_unix.saturating_sub(self.last_pg_equity_snap_unix) >= config.pg_equity_snapshot_secs
        {
            self.last_pg_equity_snap_unix = now_unix;
            self.resolve_local_ai_outcomes(now_unix, eq_now, &mark_prices);

            if self.pg_store.is_configured() {
                let dd_pct = if self.peak_equity_usd > 0.0 && eq_now > 0.0 {
                    ((self.peak_equity_usd - eq_now) / self.peak_equity_usd * 100.0).max(0.0)
                } else {
                    0.0
                };
                let pos_json: Value = self
                    .last_account
                    .positions
                    .iter()
                    .map(|p| {
                        json!({
                            "coin": p.coin,
                            "szi": p.szi,
                            "entry_px": p.entry_px,
                            "upnl_usd": p.unrealized_pnl_usd,
                        })
                    })
                    .collect();
                let sub_plan = if self.strategy_mode == HlStrategyMode::AiCommittee {
                    self.ai_committee_sub_plan.clone()
                } else if self.strategy_mode == HlStrategyMode::AutoPredict {
                    self.auto_predict_sub_mode.clone()
                } else {
                    self.preset_id.clone()
                };
                self.pg_store
                    .enqueue(PgWriteEvent::EquitySnapshot(PgEquitySnapshotRecord {
                        recorded_unix: now_unix,
                        account_value_usd: eq_now,
                        withdrawable_usd: self.last_account.withdrawable_usd,
                        total_margin_used_usd: self.last_account.total_margin_used_usd,
                        drawdown_pct: dd_pct,
                        positions_json: pos_json,
                        strategy_mode: self.strategy_mode.id().to_string(),
                        sub_plan,
                        preset_id: self.preset_id.clone(),
                        regime_id: self.current_regime.id().to_string(),
                        fear_greed_value: self.last_fear_greed_value,
                    }));
                self.pg_store.enqueue(PgWriteEvent::ResolveOutcomes {
                    now_unix,
                    equity_usd: eq_now,
                    mark_prices: mark_prices.clone(),
                });
            }
        }

        if self.pg_store.is_configured()
            && now_unix.saturating_sub(self.last_pg_sim_snap_unix) >= config.pg_sim_snapshot_secs
        {
            self.last_pg_sim_snap_unix = now_unix;
            let snap = self.simulator.build_snapshot(now_unix, markets);
            let rows = snap
                .lanes
                .into_iter()
                .map(|l| PgSimSnapshotRecord {
                    recorded_unix: now_unix,
                    lane_id: l.id,
                    strategy: l.strategy,
                    symbol: l.symbol,
                    leverage: l.leverage as i32,
                    equity_usd: l.equity_usd,
                    pnl_pct: l.pnl_pct,
                    realized_pnl_usd: l.realized_pnl_usd,
                    unrealized_pnl_usd: l.unrealized_pnl_usd,
                    fees_usd: l.fees_usd,
                    fills_count: l.fills_count,
                    max_drawdown_pct: l.max_drawdown_pct,
                    stop_loss_count: l.stop_loss_count,
                    status_note: l.status_note,
                })
                .collect();
            self.pg_store.enqueue(PgWriteEvent::SimSnapshots(rows));
        }

        if self.pg_store.is_configured()
            && self.last_pg_fills_poll_at.elapsed() >= Duration::from_secs(60)
        {
            if let Some(user) = self.account_address {
                self.last_pg_fills_poll_at = Instant::now();
                if let Ok(fills) = self.client.fetch_user_fills(user).await {
                    self.enqueue_pg_fills(&fills);
                }
            }
        }
    }

    pub(super) async fn trigger_ai_committee_debate(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        is_manual: bool,
    ) -> Result<()> {
        if let Some(reason) = self.ai_debate_disabled_reason() {
            return Err(anyhow!(reason));
        }
        let Some(raw_api_key) = config.gemini_api_key.as_deref() else {
            return Err(anyhow!(
                "GEMINI_API_KEY が未設定のため Gemini 議論を実行できません"
            ));
        };
        let api_key = raw_api_key.trim().to_string();
        if api_key.is_empty() {
            return Err(anyhow!(
                "GEMINI_API_KEY が空文字のため Gemini 議論を実行できません"
            ));
        }
        if self.ai_debate_job.is_some() {
            return Err(anyhow!(
                "現在バックグラウンドで AI 議論を実行中です。完了まで数秒お待ちください"
            ));
        }

        let log = self.ai_activity.begin(AiFeature::Debate, if is_manual {
            "手動議論を開始し、市場データを準備しています。"
        } else {
            "定期議論を開始し、市場データを準備しています。"
        });
        for &coin in MONITORED_HL_COINS {
            let needs_bars = self
                .mn_candles
                .get(coin)
                .map(|c| c.len() < 175)
                .unwrap_or(true);
            if needs_bars {
                let _ = self.ensure_coin_candles(coin, 200, 360).await;
            }
        }
        self.evaluate_guards_and_regime(unix_now_secs(), markets);

        let now_unix = unix_now_secs();
        let coins: Vec<AiCoinMetric> = MONITORED_HL_COINS
            .iter()
            .filter_map(|&coin| {
                let m = markets.get(coin)?;
                let scan = self
                    .last_auto_predict_eval
                    .coins
                    .iter()
                    .find(|c| c.coin == coin);
                let candles = self.mn_candles.get(coin).map(|v| v.as_slice()).unwrap_or(&[]);
                Some(AiCoinMetric {
                    coin: coin.to_string(),
                    mark_px: m.mark_px,
                    chg_1h_pct: pct_return_from_bars(candles, 1, m.mark_px),
                    chg_4h_pct: pct_return_from_bars(candles, 4, m.mark_px),
                    chg_24h_pct: scan
                        .map(|s| s.ret_24h_pct)
                        .unwrap_or_else(|| pct_return_from_bars(candles, 24, m.mark_px)),
                    chg_7d_pct: pct_return_from_bars(candles, 168, m.mark_px),
                    atr_14_pct: scan.map(|s| s.atr_14_pct).unwrap_or(0.0),
                    er_12: scan.map(|s| s.er_12).unwrap_or(0.0),
                    er_24: scan.map(|s| s.er_24).unwrap_or(0.0),
                    funding_apr_pct: m.funding_apr_pct,
                })
            })
            .collect();

        let eq_now = self.last_account.account_value_usd;
        let dd_pct = if self.peak_equity_usd > 0.0 && eq_now > 0.0 {
            ((self.peak_equity_usd - eq_now) / self.peak_equity_usd * 100.0).max(0.0)
        } else {
            0.0
        };
        let mut sim_snap = self.simulator.build_snapshot(now_unix, markets);
        sim_snap
            .lanes
            .sort_by(|a, b| b.pnl_pct.total_cmp(&a.pnl_pct));
        let sim_top_lanes: Vec<AiSimLaneBrief> = sim_snap
            .lanes
            .into_iter()
            .filter(|lane| lane.grid_placement.matches_live(self.grid_placement.mode))
            .take(8)
            .map(|l| AiSimLaneBrief {
                lane_id: l.id,
                strategy: l.strategy,
                symbol: l.symbol,
                pnl_pct: l.pnl_pct,
                max_drawdown_pct: l.max_drawdown_pct,
                fills_count: l.fills_count,
            })
            .collect();

        let recent_outcomes_summary: Vec<String> = self
            .ai_committee_local_outcomes
            .iter()
            .rev()
            .filter_map(|o| {
                let hit = o.hit_24h.or(o.hit_4h)?;
                Some(format!(
                    "{} {} ({}) conf={}% -> {}",
                    o.target_plan,
                    o.target_symbol,
                    o.verdict,
                    o.raw_confidence,
                    if hit { "HIT" } else { "MISS" }
                ))
            })
            .take(5)
            .collect();

        let mut context = AiMarketContextPack {
            timestamp_unix: now_unix,
            regime_id: self.current_regime.id().to_string(),
            regime_label: self.current_regime.label().to_string(),
            current_sub_plan: self.ai_committee_sub_plan.clone(),
            current_symbol: self.symbol.clone(),
            fear_greed_value: None,
            fear_greed_label: None,
            coins,
            news_headlines: Vec::new(),
            account: AiAccountSnapshot {
                account_value_usd: eq_now,
                withdrawable_usd: self.last_account.withdrawable_usd,
                total_margin_used_usd: self.last_account.total_margin_used_usd,
                drawdown_pct: dd_pct,
                stop_loss_pct: self.effective_stop_loss_pct(config),
                daily_realized_pnl_usd: self.live_realized_pnl_usd,
                positions: self
                    .last_account
                    .positions
                    .iter()
                    .map(|p| AiPositionBrief {
                        coin: p.coin.clone(),
                        szi: p.szi,
                        entry_px: p.entry_px,
                        mark_px: markets
                            .get(&p.coin)
                            .map(|m| m.mark_px)
                            .unwrap_or(p.entry_px),
                        unrealized_pnl_usd: p.unrealized_pnl_usd,
                    })
                    .collect(),
            },
            sim_top_lanes,
            recent_outcomes_summary,
        };

        let ai_settings = self.ai_committee_settings(config).clone();
        let models = ai_settings.models;
        let thinking = ai_settings.thinking;
        let started_for_auto_execution = self.ai_committee_auto_execute
            && self.is_live()
            && self.strategy_mode == HlStrategyMode::AiCommittee;
        let mark_px_map: HashMap<String, f64> = markets
            .iter()
            .filter(|(_, m)| m.mark_px.is_finite() && m.mark_px > 0.0)
            .map(|(k, m)| (k.clone(), m.mark_px))
            .collect();

        let hub_http = self.client.http_client().clone();
        let gemini_http = self.gemini_http.clone();
        let hub_url = config.dashboard_hub_url.clone();
        let tx = self.ai_result_tx.clone();
        self.ai_debate_job_id = self.ai_debate_job_id.wrapping_add(1);
        let job_id = self.ai_debate_job_id;
        self.ai_committee_last_run_unix = now_unix;
        self.ai_committee_retry_after_unix = 0;
        self.last_status_message = Some(format!(
            "🧠 AI 議論を実行中 ({} / Bull∥Bear={} / Judge={})...",
            if is_manual { "手動" } else { "定期" },
            models.bull,
            models.judge
        ));

        self.ai_debate_job = Some(tokio::spawn(async move {
            log.record("", AiEventKind::Progress, "ニュースと市場心理指標を取得しています。");
            let (headlines, fng) = fetch_news_and_fng(&hub_http, &hub_url).await;
            context.news_headlines = headlines;
            let fng_val_i32 = fng.as_ref().map(|(v, _)| *v as i32);
            if let Some((v, lbl)) = fng {
                context.fear_greed_value = Some(v);
                context.fear_greed_label = Some(lbl);
            }
            let input_summary_json = serde_json::to_value(&context).unwrap_or_else(|_| json!({}));
            let res = run_committee_debate(
                GeminiEndpoint { client: &gemini_http, base_url: GEMINI_API_BASE_URL, api_key: &api_key },
                &models,
                &thinking,
                &context,
                &log,
            )
            .await;
            let outcome = match res {
                Ok(debate) => {
                    let sym_key = debate.judge.target_symbol.trim().to_ascii_uppercase();
                    let entry_symbol_px = mark_px_map
                        .get(&sym_key)
                        .or_else(|| mark_px_map.get("SOL"))
                        .copied()
                        .unwrap_or(0.0);
                    AiCommitteeRunOutcome::Success(Box::new(AiCommitteeSuccessOutcome {
                        run_unix: now_unix,
                        requested_models: models,
                        requested_thinking: thinking,
                        started_for_auto_execution,
                        models: debate.used_models,
                        thinking: debate.used_thinking,
                        fallback_notes: debate.fallback_notes,
                        input_summary_json,
                        analyst: debate.analyst,
                        bull: debate.bull,
                        bear: debate.bear,
                        bull_rebuttal: debate.bull_rebuttal,
                        judge: debate.judge,
                        usage: debate.usage,
                        entry_equity_usd: eq_now,
                        entry_symbol_px,
                        fear_greed_value: fng_val_i32,
                    }))
                }
                Err(err) => {
                    let is_rl = matches!(err, crate::ai_committee::GeminiCallError::RateLimited(_));
                    let msg = err.to_string();
                    let is_transient = matches!(
                        err,
                        crate::ai_committee::GeminiCallError::ServerError(_)
                    ) || msg.contains("[timeout")
                        || msg.contains("[connect");
                    AiCommitteeRunOutcome::Failed {
                        at_unix: unix_now_secs(),
                        message: msg,
                        is_rate_limited: is_rl,
                        is_transient_server_error: is_transient,
                    }
                }
            };
            let _ = tx.send((job_id, outcome));
        }));

        Ok(())
    }

    pub async fn apply_ai_committee_outcome(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        job_id: u64,
        outcome: AiCommitteeRunOutcome,
    ) {
        if self.ai_debate_disabled_reason().is_some() || job_id != self.ai_debate_job_id || self.ai_debate_job.take().is_none() {
            return;
        }
        match outcome {
            AiCommitteeRunOutcome::Failed {
                at_unix,
                message,
                is_rate_limited,
                is_transient_server_error,
            } => {
                self.ai_activity.finish(AiFeature::Debate, AiRunStatus::Failed, &message);
                self.ai_committee_last_error = Some(message.clone());
                self.ai_committee_last_error_unix = at_unix;
                if is_transient_server_error && !is_rate_limited {
                    let short_wait = crate::ai_committee::AI_TRANSIENT_RETRY_INTERVAL_SECS
                        .min(self.ai_committee_settings(config).debate_interval_secs);
                    self.ai_committee_retry_after_unix = at_unix.saturating_add(short_wait);
                } else {
                    self.ai_committee_retry_after_unix = 0;
                }
                let retry_note = if self.strategy_mode == HlStrategyMode::AiCommittee
                    && self.ai_committee_retry_after_unix > at_unix
                {
                    let mins = self
                        .ai_committee_retry_after_unix
                        .saturating_sub(at_unix)
                        .div_ceil(60)
                        .max(1);
                    format!(" ({mins}分後に自動再試行)")
                } else {
                    String::new()
                };
                warn!(
                    rate_limited = is_rate_limited,
                    transient_5xx = is_transient_server_error,
                    retry_after_unix = self.ai_committee_retry_after_unix,
                    error = %message,
                    "AI committee debate failed; failing closed and keeping current position/plan"
                );
                self.last_status_message = Some(format!(
                    "⚠️ [AI 議論 Fail-Closed] 現状維持・既存ポジション保護{retry_note} ({message})"
                ));
                self.persist_live_state_checked(config, markets, "ai_debate_failed")
                    .await;
            }
            AiCommitteeRunOutcome::Success(outcome_box) => {
                let AiCommitteeSuccessOutcome {
                    run_unix,
                    requested_models,
                    requested_thinking,
                    started_for_auto_execution,
                    models,
                    thinking,
                    fallback_notes,
                    input_summary_json,
                    analyst,
                    bull,
                    bear,
                    bull_rebuttal,
                    judge,
                    usage,
                    entry_equity_usd,
                    entry_symbol_px,
                    fear_greed_value,
                } = *outcome_box;
                if let Some(fg) = fear_greed_value {
                    self.last_fear_greed_value = Some(fg);
                }
                self.ai_committee_last_error = None;
                self.ai_committee_retry_after_unix = 0;
                let now_unix = unix_now_secs();
                let eq_now = self.last_account.account_value_usd;
                let dd_pct = if self.peak_equity_usd > 0.0 && eq_now > 0.0 {
                    ((self.peak_equity_usd - eq_now) / self.peak_equity_usd * 100.0).max(0.0)
                } else {
                    0.0
                };
                let elapsed_switch = if self.ai_committee_last_switch_unix > 0 {
                    Some(now_unix.saturating_sub(self.ai_committee_last_switch_unix))
                } else {
                    None
                };

                let guard_input = HardGuardInput {
                    current_sub_plan: self.ai_committee_sub_plan.clone(),
                    current_symbol: self.symbol.clone(),
                    user_leverage: self.leverage,
                    user_budget_usd: self.budget_usd,
                    current_dd_pct: dd_pct,
                    stop_loss_pct: self.effective_stop_loss_pct(config),
                    elapsed_since_last_switch_secs: elapsed_switch,
                    daily_switches_used: self.ai_committee_daily_switches,
                    calibration: self.effective_calibration_stats(),
                };
                let guard = apply_hard_guards(&judge, &bear, &guard_input);

                let current_settings = self.ai_committee_settings(config);
                let same_settings = requested_models == current_settings.models
                    && requested_thinking == current_settings.thinking;
                let wants_switch = started_for_auto_execution
                    && same_settings
                    && self.ai_committee_auto_execute
                    && self.mode == HlExecutionMode::Live
                    && self.strategy_mode == HlStrategyMode::AiCommittee
                    && guard.final_verdict != "NO_GO"
                    && (guard.adopted_plan != self.ai_committee_sub_plan
                        || (guard.adopted_plan != "cash_wait"
                            && !guard.adopted_symbol.eq_ignore_ascii_case(&self.symbol))
                        || (guard.budget_scale - self.ai_committee_budget_scale).abs() > 0.05);

                let mut execution_note = if wants_switch {
                    format!(
                        "ソフト撤退→{} ({}) へ自動切替開始 (予算{:.1}x / 最大{}x)",
                        guard.adopted_plan,
                        guard.adopted_symbol,
                        guard.budget_scale,
                        guard.effective_leverage
                    )
                } else if guard.final_verdict == "NO_GO" {
                    if judge.verdict.trim().eq_ignore_ascii_case("NO_GO") {
                        "裁定で見送り、現行プランを継続".to_string()
                    } else {
                        format!("ハードガードにより現状維持 ({})", guard.reasons.join("; "))
                    }
                } else if !self.ai_committee_auto_execute {
                    "自動切替 OFF のため提案＋記録のみ".to_string()
                } else if self.mode != HlExecutionMode::Live {
                    "DRY_RUN 中のため提案＋記録のみ".to_string()
                } else if !same_settings {
                    "モデル・思考深度の変更前の議論結果として記録。新しい設定は次回から適用".to_string()
                } else if !started_for_auto_execution {
                    "議論開始時の運用状態により提案と記録".to_string()
                } else {
                    format!("現在稼働中の {} を継続", self.ai_committee_sub_plan)
                };
                if !fallback_notes.is_empty() {
                    execution_note.push_str(&format!(" [自動調整: {}]", fallback_notes.join("; ")));
                }

                let summary = AiCommitteeRunSummary {
                    run_unix,
                    models: models.clone(),
                    thinking,
                    analyst: analyst.clone(),
                    bull: bull.clone(),
                    bear: bear.clone(),
                    bull_rebuttal: bull_rebuttal.clone(),
                    judge: judge.clone(),
                    guard: guard.clone(),
                    usage,
                    auto_executed: wants_switch,
                    execution_note: execution_note.clone(),
                };

                self.ai_committee_total_runs = self.ai_committee_total_runs.saturating_add(1);
                self.ai_committee_total_cost_usd += usage.estimated_cost_usd;
                self.ai_committee_latest_run = Some(summary.clone());
                self.ai_committee_recent_runs.insert(
                    0,
                    AiCommitteeRunBrief {
                        run_unix,
                        judge_verdict: judge.verdict.clone(),
                        final_verdict: guard.final_verdict.clone(),
                        adopted_plan: guard.adopted_plan.clone(),
                        adopted_symbol: guard.adopted_symbol.clone(),
                        raw_confidence: guard.raw_confidence,
                        calibrated_confidence: guard.calibrated_confidence,
                        executed: wants_switch,
                        estimated_cost_usd: usage.estimated_cost_usd,
                        guard_reason: guard.reasons.first().cloned().unwrap_or_default(),
                    },
                );
                if self.ai_committee_recent_runs.len() > MAX_RECENT_RUN_BRIEFS {
                    self.ai_committee_recent_runs.truncate(MAX_RECENT_RUN_BRIEFS);
                }

                let px_for_adopted = markets
                    .get(&guard.adopted_symbol)
                    .map(|m| m.mark_px)
                    .unwrap_or(entry_symbol_px);
                self.ai_committee_local_outcomes.push(LocalAiOutcomeRecord {
                    run_unix,
                    target_plan: guard.adopted_plan.clone(),
                    target_symbol: guard.adopted_symbol.clone(),
                    verdict: guard.final_verdict.clone(),
                    raw_confidence: guard.raw_confidence,
                    entry_equity_usd,
                    entry_symbol_px: px_for_adopted,
                    hit_4h: None,
                    hit_24h: None,
                    brier_score: None,
                });
                if self.ai_committee_local_outcomes.len() > MAX_RECENT_LOCAL_OUTCOMES {
                    let drop_n = self.ai_committee_local_outcomes.len() - MAX_RECENT_LOCAL_OUTCOMES;
                    self.ai_committee_local_outcomes.drain(0..drop_n);
                }

                self.ai_activity.finish(AiFeature::Debate, AiRunStatus::Completed, &format!(
                    "裁定 {} → {}（{}） / ガード適用後 {} → {}（{}）",
                    judge.verdict, judge.target_plan, judge.target_symbol,
                    guard.final_verdict, guard.adopted_plan, guard.adopted_symbol,
                ));
                let mut bull_json = serde_json::to_value(&bull).unwrap_or(Value::Null);
                if let Some(rebuttal) = &bull_rebuttal {
                    bull_json["rebuttal"] = json!(rebuttal);
                }
                self.pg_store.enqueue(PgWriteEvent::AiCommitteeRun(Box::new(PgAiRunRecord {
                    run_unix,
                    model_analyst: models.analyst,
                    model_bull: models.bull,
                    model_bear: models.bear,
                    model_judge: models.judge,
                    input_summary_json,
                    analyst_json: serde_json::to_value(&analyst).unwrap_or(Value::Null),
                    bull_json,
                    bear_json: serde_json::to_value(&bear).unwrap_or(Value::Null),
                    judge_json: serde_json::to_value(&judge).unwrap_or(Value::Null),
                    guard_json: serde_json::to_value(&guard).unwrap_or(Value::Null),
                    judge_verdict: judge.verdict,
                    final_verdict: guard.final_verdict.clone(),
                    adopted_plan: guard.adopted_plan.clone(),
                    adopted_symbol: guard.adopted_symbol.clone(),
                    executed: wants_switch,
                    raw_confidence: guard.raw_confidence,
                    calibrated_confidence: guard.calibrated_confidence,
                    prompt_tokens: usage.prompt_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                    estimated_cost_usd: usage.estimated_cost_usd,
                    execution_note: execution_note.clone(),
                    entry_equity_usd,
                    entry_symbol_px: px_for_adopted,
                })));

                info!(
                    final_verdict = %guard.final_verdict,
                    adopted_plan = %guard.adopted_plan,
                    adopted_symbol = %guard.adopted_symbol,
                    calibrated_conf = format!("{:.1}", guard.calibrated_confidence),
                    executed = wants_switch,
                    cost_usd = format!("{:.5}", usage.estimated_cost_usd),
                    "AI committee debate completed"
                );

                if wants_switch {
                    let prev_sub = self.ai_committee_sub_plan.clone();
                    let prev_sym = self.symbol.clone();
                    self.record_switch_event(
                        "ai_committee_switch",
                        "ai_committee",
                        &prev_sub,
                        &prev_sym,
                        "ai_committee",
                        &guard.adopted_plan,
                        &guard.adopted_symbol,
                        &execution_note,
                    );
                    self.ai_committee_pending_switch = Some(AiCommitteePendingSwitch {
                        target_plan: guard.adopted_plan.clone(),
                        target_symbol: guard.adopted_symbol.clone(),
                        budget_scale: guard.budget_scale,
                        reason: execution_note.clone(),
                    });
                    if self.auto_predict_unwind_started_unix == 0 {
                        self.auto_predict_unwind_started_unix = now_unix;
                    }
                    let _ = self.advance_ai_committee_pending_switch(config, markets, now_unix).await;
                } else {
                    self.last_status_message = Some(format!(
                        "[🧠 AI 議論完了] 判定 {} → {} ({}) | 確信度 {:.0}% | {execution_note}",
                        guard.final_verdict,
                        guard.adopted_plan,
                        guard.adopted_symbol,
                        guard.calibrated_confidence
                    ));
                }

                let _ = self.tick_simulator(now_unix, markets);
                self.save_sim_state_logged("ai_debate_completed");
                self.persist_live_state_checked(config, markets, "ai_debate_success")
                    .await;
            }
        }
    }

    async fn advance_ai_committee_pending_switch(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        now_unix: u64,
    ) -> Result<()> {
        let Some(pending) = self.ai_committee_pending_switch.clone() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        let pos = self
            .last_account
            .positions
            .iter()
            .find(|p| p.szi.abs() > 1e-8)
            .cloned();

        let eff_sl = self.effective_stop_loss_pct(config);
        let eq_now = self.last_account.account_value_usd;
        let dd_pct = if self.peak_equity_usd > 0.0 && eq_now > 0.0 {
            ((self.peak_equity_usd - eq_now) / self.peak_equity_usd * 100.0).max(0.0)
        } else {
            0.0
        };
        let sl_breached = dd_pct >= eff_sl;
        if self.auto_predict_unwind_started_unix == 0 {
            self.auto_predict_unwind_started_unix = now_unix;
        }

        match evaluate_soft_unwind_action(
            pos.is_some(),
            sl_breached,
            self.auto_predict_unwind_started_unix,
            now_unix,
            AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS,
        ) {
            SoftUnwindAction::CompleteNoPosition => {
                let _cancelled = self.cancel_all_open_orders(markets).await?;
                self.auto_predict_unwind_started_unix = 0;
                self.auto_predict_unwind_order_oid = None;
                self.auto_predict_unwind_order_px = 0.0;
                self.ai_committee_pending_switch = None;
                self.activate_ai_committee_sub_plan(config, markets, &pending, now_unix)
                    .await?;
                return Ok(());
            }
            SoftUnwindAction::ForceIocStopLoss | SoftUnwindAction::ForceIocTimeout => {
                let (_cancelled, _closed) = self.close_all_orders_and_positions(markets).await?;
                let synced = self
                    .sync_account_checked(config, markets, "ai_switch_force_ioc")
                    .await;
                if synced
                    && !self
                        .last_account
                        .positions
                        .iter()
                        .any(|p| p.szi.abs() > 1e-8)
                {
                    self.auto_predict_unwind_started_unix = 0;
                    self.auto_predict_unwind_order_oid = None;
                    self.auto_predict_unwind_order_px = 0.0;
                    self.ai_committee_pending_switch = None;
                    self.activate_ai_committee_sub_plan(config, markets, &pending, now_unix)
                        .await?;
                } else {
                    self.last_status_message = Some(format!(
                        "[🧠 AI 切替ソフト撤退中] {} への移行前に IOC 決済確認待ち",
                        pending.target_plan
                    ));
                }
                return Ok(());
            }
            SoftUnwindAction::KeepMakerUnwind => {}
        }

        let Some(p) = pos else {
            return Ok(());
        };
        let Some(mkt) = markets.get(&p.coin).cloned() else {
            return Ok(());
        };
        let is_buy_close = p.szi < 0.0;
        let base_px = if mkt.mid_px > 0.0 && mkt.mid_px.is_finite() {
            mkt.mid_px
        } else {
            mkt.mark_px
        };
        if !base_px.is_finite() || base_px <= 0.0 {
            return Ok(());
        }
        let target_px = if is_buy_close {
            base_px * 0.9997
        } else {
            base_px * 1.0003
        };
        let sz_str = format_hl_size(p.szi.abs(), mkt.sz_decimals);
        if sz_str == "0" {
            let (_c, _cl) = self.close_all_orders_and_positions(markets).await?;
            return Ok(());
        }
        let existing_open = self.auto_predict_unwind_order_oid.and_then(|oid| {
            self.last_open_orders
                .iter()
                .find(|o| o.oid == oid && o.coin.eq_ignore_ascii_case(&mkt.coin))
                .cloned()
        });
        let keep_existing = existing_open.as_ref().is_some_and(|o| {
            ((o.limit_px - target_px) / target_px).abs() <= 0.0025
                && (o.sz - p.szi.abs()).abs() <= 1e-4
        });
        let rem_min = AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS
            .saturating_sub(now_unix.saturating_sub(self.auto_predict_unwind_started_unix))
            .div_ceil(60);
        if keep_existing {
            self.last_status_message = Some(format!(
                "[🧠 AI ソフト撤退待機] {} → {} へ切替前に Maker Reduce-Only @ ${:.4} (残り約{}分)",
                mkt.coin, pending.target_plan, self.auto_predict_unwind_order_px, rem_min
            ));
            return Ok(());
        }

        let _cancelled = self.cancel_all_open_orders(markets).await?;
        let wire = HlOrderWire {
            asset: mkt.asset_index,
            is_buy: is_buy_close,
            price: format_hl_price(target_px, mkt.sz_decimals),
            size: sz_str,
            reduce_only: true,
            tif: "Alo",
        };
        if let Ok(HlOrderResult::Resting { oid }) = self.client.place_order(&signer, &wire).await {
            self.daily_orders_placed += 1;
            self.auto_predict_unwind_order_oid = Some(oid);
            self.auto_predict_unwind_order_px = target_px;
            self.last_status_message = Some(format!(
                "[🧠 AI ソフト撤退発注] {} Reduce-Only Alo @ ${:.4} → 完了後 {} 開始 (残り約{}分)",
                mkt.coin, target_px, pending.target_plan, rem_min
            ));
            self.persist_live_state_checked(config, markets, "ai_soft_unwind_rest")
                .await;
        }
        Ok(())
    }

    async fn activate_ai_committee_sub_plan(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        pending: &AiCommitteePendingSwitch,
        now_unix: u64,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        let switched_plan = pending.target_plan != self.ai_committee_sub_plan
            || (pending.target_plan != "cash_wait"
                && !pending.target_symbol.eq_ignore_ascii_case(&self.symbol));

        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.grid_out_of_range_since_unix = None;
        self.tracked_orders.clear();
        self.trend_peak_px = 0.0;
        self.strategy_entry_unix = 0;
        self.auto_predict_sub_mode = "cash".to_string();
        self.auto_predict_active_coin.clear();
        self.auto_predict_grid_half_pct = 0.0;
        self.directional_grid_bias = None;
        self.directional_grid_ema168 = None;
        self.ai_committee_budget_scale = pending.budget_scale.clamp(0.0, 1.0);

        match pending.target_plan.as_str() {
            "grid_tight" | "grid_std" | "grid_wide" => {
                self.symbol = pending.target_symbol.clone();
                self.preset_id = pending.target_plan.clone();
                if let Some(mkt) = markets.get(&self.symbol).cloned() {
                    let safe_lev = self.effective_trading_leverage(mkt.max_leverage);
                    let budget = self.effective_trading_budget_usd();
                    let atr = self.mn_candles.get(&mkt.coin).and_then(|c| compute_atr_14_pct(c));
                    if let Ok(plan) = self.plan_grid(
                        &self.preset_id,
                        &mkt,
                        budget,
                        safe_lev,
                        mkt.mark_px,
                        atr,
                    ) {
                        let _ = self
                            .client
                            .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                            .await;
                        let (buys, sells) = self
                            .populate_grid_orders(
                                config,
                                &mkt,
                                plan.lower_usd,
                                plan.upper_usd,
                                plan.grid_count,
                                plan.order_size,
                            )
                            .await?;
                        self.grid_lower_usd = Some(plan.lower_usd);
                        self.grid_upper_usd = Some(plan.upper_usd);
                        self.grid_count = plan.grid_count;
                        self.order_size = plan.order_size;
                        self.ai_committee_sub_plan = pending.target_plan.clone();
                        self.last_status_message = Some(format!(
                            "[🧠 AI 切替完了] {} {} ({}x / 買{buys}・売{sells}本 / 予算{:.1}x)",
                            self.symbol, self.preset_id, safe_lev, self.ai_committee_budget_scale
                        ));
                    } else {
                        self.ai_committee_sub_plan = "cash_wait".to_string();
                        self.last_status_message = Some(format!(
                            "[🧠 AI 切替保留] {} {} が最小注文額未満のため cash_wait へ退避",
                            self.symbol, pending.target_plan
                        ));
                    }
                }
            }
            "directional_grid" => {
                self.symbol = pending.target_symbol.clone();
                self.preset_id = "grid_std".to_string();
                let _ = self.ensure_coin_candles(&self.symbol.clone(), 175, 220).await;
                if let Some(mkt) = markets.get(&self.symbol).cloned() {
                    let bars_opt = self.mn_candles.get(&mkt.coin);
                    if let Some(ev) = bars_opt.and_then(|b| {
                        evaluate_grid_ema168_bias(
                            b,
                            mkt.mid_px,
                            None,
                            self.strategy_params.dir_grid_ema_band_pct,
                        )
                    }) {
                        let safe_lev = self.effective_trading_leverage(mkt.max_leverage);
                        let budget = self.effective_trading_budget_usd();
                        let atr = bars_opt.and_then(|c| compute_atr_14_pct(c));
                        if let Ok(plan) = self.plan_grid(
                            "grid_std",
                            &mkt,
                            budget,
                            safe_lev,
                            mkt.mark_px,
                            atr,
                        ) {
                            let _ = self
                                .client
                                .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                                .await;
                            let (buys, sells) = self
                                .populate_grid_orders_with_opts(
                                    config,
                                    &mkt,
                                    plan.lower_usd,
                                    plan.upper_usd,
                                    plan.grid_count,
                                    plan.order_size,
                                    false,
                                    ev.bias,
                                )
                                .await?;
                            self.directional_grid_bias = Some(ev.bias);
                            self.directional_grid_ema168 = Some(ev.ema_168);
                            self.grid_lower_usd = Some(plan.lower_usd);
                            self.grid_upper_usd = Some(plan.upper_usd);
                            self.grid_count = plan.grid_count;
                            self.order_size = plan.order_size;
                            self.ai_committee_sub_plan = "directional_grid".to_string();
                            self.last_status_message = Some(format!(
                                "[🧠 AI 方向限定グリッド開始] {} {} ({}x / 買{buys}・売{sells}本)",
                                mkt.coin,
                                ev.bias.label(),
                                safe_lev
                            ));
                        } else {
                            self.ai_committee_sub_plan = "cash_wait".to_string();
                        }
                    } else {
                        self.ai_committee_sub_plan = "cash_wait".to_string();
                    }
                }
            }
            "bb_reversion" => {
                self.symbol = pending.target_symbol.clone();
                self.preset_id = "grid_std".to_string();
                let _ = self.ensure_coin_candles(&self.symbol.clone(), 48, 96).await;
                self.ai_committee_sub_plan = "bb_reversion".to_string();
                self.last_status_message = Some(format!(
                    "[🧠 AI BB逆張り切替完了] {} (最大{}x / 予算{:.1}x)",
                    self.symbol,
                    self.leverage.min(AI_MAX_LEVERAGE),
                    self.ai_committee_budget_scale
                ));
            }
            "auto_predict" => {
                for &c in MONITORED_HL_COINS {
                    let _ = self.ensure_coin_candles(c, 200, 360).await;
                }
                self.preset_id = "grid_std".to_string();
                self.ai_committee_sub_plan = "auto_predict".to_string();
                self.last_status_message = Some(format!(
                    "[🧠 AI 相場予測フェーズ移行] 7銘柄 AutoPredict 開始 (予算{:.1}x)",
                    self.ai_committee_budget_scale
                ));
            }
            _ => {
                self.ai_committee_sub_plan = "cash_wait".to_string();
                self.last_status_message = Some(format!(
                    "[🧠 AI 現金待機] cash_wait へ移行 ({})",
                    pending.reason
                ));
            }
        }

        if switched_plan {
            self.ai_committee_last_switch_unix = now_unix;
            self.ai_committee_daily_switches = self.ai_committee_daily_switches.saturating_add(1);
        }
        let _synced = self
            .sync_account_checked(config, markets, "ai_activate_sub_plan")
            .await;
        self.persist_live_state_checked(config, markets, "ai_activate_sub_plan")
            .await;
        Ok(())
    }

    pub(super) async fn tick_live_ai_committee(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let now_unix = unix_now_secs();
        if self.ai_committee_pending_switch.is_some() {
            return self
                .advance_ai_committee_pending_switch(config, markets, now_unix)
                .await;
        }
        match self.ai_committee_sub_plan.as_str() {
            "grid_tight" | "grid_std" | "grid_wide" | "directional_grid" => {
                self.tick_live_grid(config, markets).await
            }
            "bb_reversion" => self.tick_live_bb_reversion(config, markets).await,
            "auto_predict" => self.tick_live_auto_predict(config, markets).await,
            _ => {
                if let Some(reason) = self.ai_debate_disabled_reason() {
                    self.last_status_message = Some(format!("[AI議論・現金待機] {reason}"));
                } else if self.ai_debate_job.is_none() {
                    self.last_status_message = Some(format!(
                        "[🧠 AI 議論・現金待機] サブプラン=cash_wait (次回議論まで待機中 / 日次切替 {}/{})",
                        self.ai_committee_daily_switches,
                        crate::ai_committee::AI_MAX_DAILY_SWITCHES
                    ));
                }
                Ok(())
            }
        }
    }
}
