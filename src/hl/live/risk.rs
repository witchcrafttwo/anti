use super::*;

pub fn should_trip_critical_error_breaker(streak: u32, max_streak: u32) -> bool {
    max_streak > 0 && streak >= max_streak
}

impl HlLiveManager {
    pub(super) fn evaluate_guards_and_regime(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let current_px = markets
            .get(&self.symbol)
            .map(|m| m.mid_px)
            .unwrap_or(0.0);
        let active_candles = self.mn_candles.get(&self.symbol).map(|v| v.as_slice());

        let prev_active = self.crash_shield_eval.active;
        let prev_squeeze = self.crash_shield_eval.squeeze_active;
        let eval = evaluate_crash_shield(
            &self.crash_shield_config,
            now_unix,
            &self.symbol,
            current_px,
            &self.price_history,
            active_candles,
            prev_active,
            self.crash_shield_eval.active_until_unix,
            prev_squeeze,
            self.crash_shield_eval.squeeze_until_unix,
        );
        if self.crash_shield_config.enabled && !prev_active && eval.active {
            self.crash_shield_activations = self.crash_shield_activations.saturating_add(1);
            self.record_switch_event(
                "crash_shield",
                self.strategy_mode.id(),
                &self.preset_id,
                &self.symbol,
                self.strategy_mode.id(),
                &self.preset_id,
                &self.symbol,
                eval.reason.as_deref().unwrap_or("急落買停止ガード発動"),
            );
        }
        if self.crash_shield_config.squeeze_enabled && !prev_squeeze && eval.squeeze_active {
            self.squeeze_shield_activations = self.squeeze_shield_activations.saturating_add(1);
            self.record_switch_event(
                "squeeze_shield",
                self.strategy_mode.id(),
                &self.preset_id,
                &self.symbol,
                self.strategy_mode.id(),
                &self.preset_id,
                &self.symbol,
                eval.squeeze_reason.as_deref().unwrap_or("急騰売停止ガード発動"),
            );
        }
        self.crash_shield_eval = eval;

        let (vol_1m, _) = self.short_vol_and_mom(&self.symbol);
        let safe_mn_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };
        let mn_feasible = base_eq * (safe_mn_lev as f64) >= 48.0 && self.mn_candles.len() >= 8;

        let atr_14_pct = active_candles.and_then(compute_atr_14_pct);
        let assessment = evaluate_market_regime_with_opts(
            self.current_regime,
            &self.crash_shield_eval,
            vol_1m * 100.0,
            current_px,
            active_candles,
            self.auto_regime_allow_mn,
            mn_feasible,
            self.volatile_action,
            self.range_return_action,
            self.auto_regime_auto_grid_width,
            atr_14_pct,
            Some(&self.preset_id),
            self.auto_regime_trend_directional_grid,
        );
        self.current_regime = assessment.regime;
        self.last_regime_eval = assessment;
        self.last_auto_predict_eval =
            evaluate_auto_predict(markets, &self.mn_candles, &self.strategy_params);
    }

    pub(super) fn crash_buy_pause_effective(&self, pos_szi: f64) -> bool {
        // Short-aware rule: NEVER block buy orders when holding a short (those buys are take-profit!)
        self.crash_shield_config.enabled && self.crash_shield_eval.active && pos_szi >= -1e-12
    }

    pub(super) fn squeeze_sell_pause_effective(&self, pos_szi: f64) -> bool {
        // Long-aware rule: NEVER block sell orders when holding a long (those sells are take-profit!)
        self.crash_shield_config.squeeze_enabled
            && self.crash_shield_eval.squeeze_active
            && pos_szi <= 1e-12
    }

    pub(super) fn refresh_auto_best_eval(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let snap = self.simulator.build_snapshot(now_unix, markets);
        let inputs: Vec<AutoBestLaneInput> = snap
            .lanes
            .into_iter()
            .map(|l| AutoBestLaneInput {
                lane_id: l.id,
                display_name: l.name,
                sim_strategy: l.strategy,
                sim_symbol: l.symbol,
                pnl_pct: l.pnl_pct,
                max_drawdown_pct: l.max_drawdown_pct,
                fills_count: l.fills_count,
                elapsed_secs: l.elapsed_secs,
            })
            .collect();
        self.last_auto_best_eval = evaluate_auto_best(
            &self.auto_best_config,
            &inputs,
            self.strategy_mode,
            &self.preset_id,
            &self.symbol,
            now_unix,
            self.last_auto_best_switch_unix,
        );
    }

    pub(super) async fn maybe_auto_switch_best(
        &mut self,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if self.mode != HlExecutionMode::Live
            || self.circuit_breaker_tripped
            || self.strategy_mode == HlStrategyMode::AiCommittee
            || !self.auto_best_config.enabled
            || !self.last_auto_best_eval.should_switch
        {
            return;
        }
        if self.auto_regime_max_daily_switches > 0
            && self.daily_auto_regime_switches >= self.auto_regime_max_daily_switches
        {
            return;
        }
        let Some(cand) = self.last_auto_best_eval.best_candidate.clone() else {
            return;
        };
        if let Err(err) = self
            .apply_auto_best_candidate(&cand, now_unix, config, markets, false)
            .await
        {
            warn!(error = %err, target = %cand.display_name, "Auto-Best switch failed");
        }
    }

    pub(super) async fn apply_auto_best_candidate(
        &mut self,
        cand: &AutoBestCandidate,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        is_manual: bool,
    ) -> Result<(), String> {
        let prev_strategy = self.strategy_mode.id().to_string();
        let prev_preset = self.preset_id.clone();
        let prev_symbol = self.symbol.clone();
        let was_live = self.mode == HlExecutionMode::Live;
        let next_mode = HlStrategyMode::from_str_loose(&cand.strategy_mode);
        let next_preset = normalize_hl_preset_id(&cand.preset_id, next_mode);
        let next_symbol = if matches!(
            next_mode,
            HlStrategyMode::MarketNeutral
                | HlStrategyMode::ShortTermReversal
                | HlStrategyMode::AutoPredict
                | HlStrategyMode::AiCommittee
        ) {
            self.symbol.clone()
        } else {
            cand.symbol.clone()
        };
        let safe_lev = self
            .leverage
            .clamp(1, self.auto_best_config.max_leverage.clamp(1, 3));

        if was_live {
            if let Err(err) = self.close_all_orders_and_positions(markets).await {
                let msg = format!("{err:#}");
                self.record_critical_exec_error(config, markets, "apply_auto_best_candidate", &msg)
                    .await;
                return Err(format!(
                    "既存建玉の決済・注文取消に失敗したため戦略切替を中断しました: {msg}"
                ));
            }
            self.critical_exec_error_streak = 0;
            let synced = self
                .sync_account_checked(config, markets, "apply_auto_best_candidate")
                .await;
            if !synced
                || self.last_account.positions.iter().any(|p| p.szi.abs() > 1e-8)
                || self.cash_carry_spot_qty > 1e-8
            {
                return Err(
                    "決済後の口座同期失敗または建玉が残留しているため戦略切替を中断しました"
                        .to_string(),
                );
            }
        }

        self.strategy_mode = next_mode;
        self.preset_id = next_preset;
        self.symbol = next_symbol;
        self.leverage = safe_lev;
        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.grid_out_of_range_since_unix = None;
        self.mm_bid_order = None;
        self.mm_ask_order = None;
        self.mn_last_rebal_unix = 0;
        self.mn_basket_base_equity_usd = 0.0;
        self.mn_basket_peak_pnl_pct = 0.0;
        self.mn_locked_until_rebal_unix = 0;
        self.trend_peak_px = 0.0;
        self.trend_last_exit_unix = 0;
        self.strategy_entry_unix = 0;
        self.auto_entered_mn = false;
        self.auto_predict_sub_mode = "cash".to_string();
        self.auto_predict_active_coin.clear();
        self.auto_predict_grid_half_pct = 0.0;
        self.auto_predict_last_switch_unix = 0;
        self.auto_predict_unwind_started_unix = 0;
        self.auto_predict_unwind_order_oid = None;
        self.auto_predict_unwind_order_px = 0.0;
        self.directional_grid_bias = None;
        self.directional_grid_ema168 = None;
        self.cash_carry_coin = None;
        self.cash_carry_spot_base_token = None;
        self.cash_carry_spot_qty = 0.0;
        self.cash_carry_spot_entry_px = 0.0;
        self.cash_carry_perp_entry_px = 0.0;
        self.cash_carry_entry_unix = 0;
        self.cash_carry_low_fr_since_unix = None;
        self.ai_committee_pending_switch = None;
        self.ai_committee_sub_plan = "cash_wait".to_string();
        self.ai_committee_budget_scale = 1.0;

        let tag = if is_manual {
            "手動1クリック・ベスト切替"
        } else {
            "自動ベスト戦略切替"
        };

        if was_live {
            if let Err(err) = self.start_live_strategy(config, markets).await {
                self.mode = HlExecutionMode::DryRun;
                let msg = format!(
                    "[{tag} 開始失敗 → DRY_RUN] {} への切替失敗: {err:#}",
                    cand.display_name
                );
                self.last_status_message = Some(msg.clone());
                self.persist_live_state_checked(config, markets, "risk_regime_best").await;
                return Err(msg);
            }
        } else {
            self.refresh_dry_run_preview(markets);
        }

        self.last_auto_best_switch_unix = now_unix;
        self.auto_best_switches = self.auto_best_switches.saturating_add(1);
        if !is_manual {
            self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
        }
        self.last_status_message = Some(format!(
            "[{tag}完了] {} ({} {}x / スコア {:+.2}・損益 {:+.2}%) へ移行しました{}",
            cand.display_name,
            self.symbol,
            self.leverage,
            cand.score,
            cand.pnl_pct,
            if was_live { " (LIVE継続)" } else { " (DRY_RUN設定反映)" }
        ));
        self.record_switch_event(
            if is_manual { "auto_best_manual" } else { "auto_best_auto" },
            &prev_strategy,
            &prev_preset,
            &prev_symbol,
            self.strategy_mode.id(),
            &self.preset_id,
            &self.symbol,
            &format!("{} (score {:+.2})", cand.display_name, cand.score),
        );
        self.persist_live_state_checked(config, markets, "risk_regime_best").await;
        Ok(())
    }

    pub(super) async fn maybe_auto_switch_regime(
        &mut self,
        now_unix: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if !self.auto_regime_enabled
            || self.mode != HlExecutionMode::Live
            || self.strategy_mode == HlStrategyMode::AiCommittee
        {
            return;
        }
        let safe_mn_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };
        let mn_feasible = base_eq * (safe_mn_lev as f64) >= 48.0 && self.mn_candles.len() >= 8;
        let elapsed_since_last = if self.last_regime_switch_unix > 0 {
            Some(now_unix.saturating_sub(self.last_regime_switch_unix))
        } else {
            None
        };
        let atr_14_pct = self
            .mn_candles
            .get(&self.symbol)
            .and_then(|c| compute_atr_14_pct(c));
        let elapsed_since_width = if self.last_grid_width_switch_unix > 0 {
            Some(now_unix.saturating_sub(self.last_grid_width_switch_unix))
        } else {
            None
        };

        let decision = decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
            current_strategy: self.strategy_mode,
            current_preset: &self.preset_id,
            regime: self.current_regime,
            volatile_action: self.volatile_action,
            range_return_action: self.range_return_action,
            allow_mn: self.auto_regime_allow_mn,
            auto_entered_mn: self.auto_entered_mn,
            mn_feasible,
            elapsed_since_last_switch_secs: elapsed_since_last,
            trend_to_directional_grid: self.auto_regime_trend_directional_grid,
            auto_grid_width: self.auto_regime_auto_grid_width,
            atr_14_pct,
            elapsed_since_last_grid_width_switch_secs: elapsed_since_width,
            daily_switches_used: self.daily_auto_regime_switches,
            max_daily_switches: self.auto_regime_max_daily_switches,
        });
        if decision == RegimeSwitchDecision::NoChange {
            return;
        }

        let reason = self.last_regime_eval.reason.clone();
        let prev_strategy = self.strategy_mode.id().to_string();
        let prev_preset = self.preset_id.clone();
        let prev_symbol = self.symbol.clone();
        match decision {
            RegimeSwitchDecision::NoChange => {}
            RegimeSwitchDecision::EvacuateToUsdc => {
                match self.close_all_orders_and_positions(markets).await {
                    Ok((cancelled, closed)) => {
                        self.critical_exec_error_streak = 0;
                        let synced = self
                            .sync_account_checked(config, markets, "regime_evacuate")
                            .await;
                        if !synced || self.last_account.positions.iter().any(|p| p.szi.abs() > 1e-8) {
                            self.trip_breaker_and_close_all(
                                config,
                                markets,
                                format!("急変退避後に建玉残留を検知したため安全停止 ({reason})"),
                            )
                            .await;
                            return;
                        }
                        self.mode = HlExecutionMode::DryRun;
                        self.grid_lower_usd = None;
                        self.grid_upper_usd = None;
                        self.grid_out_of_range_since_unix = None;
                        self.mm_bid_order = None;
                        self.mm_ask_order = None;
                        self.crash_shield_cancelled_buys = false;
                        self.squeeze_shield_cancelled_sells = false;
                        self.auto_entered_mn = false;
                        self.last_regime_switch_unix = now_unix;
                        self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                        self.last_auto_evacuate_unix = now_unix;
                        self.last_auto_evacuate_reason = Some(reason.clone());
                        self.last_status_message = Some(format!(
                            "[急変退避 → USDC待機] 急変検知のため注文 {cancelled}件取消・建玉 {closed}件決済し DRY_RUN へ安全停止 ({reason})"
                        ));
                        self.record_switch_event(
                            "auto_regime_evacuate",
                            &prev_strategy,
                            &prev_preset,
                            &prev_symbol,
                            "dry_run",
                            "evacuate",
                            &self.symbol,
                            &reason,
                        );
                        self.persist_live_state_checked(config, markets, "risk_regime_best")
                            .await;
                    }
                    Err(err) => {
                        self.trip_breaker_and_close_all(
                            config,
                            markets,
                            format!("急変退避決済に失敗したため安全停止 ({reason}): {err:#}"),
                        )
                        .await;
                    }
                }
            }
            RegimeSwitchDecision::SwitchToMmDefensive => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                // Validate MM feasibility BEFORE cancelling existing grid orders
                if validate_hl_mm_order_size(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                )
                .is_err()
                {
                    return;
                }
                let foreign_positions: Vec<HlPosition> = self
                    .last_account
                    .positions
                    .iter()
                    .filter(|p| p.szi.abs() > 1e-8 && !p.coin.eq_ignore_ascii_case(&mkt.coin))
                    .cloned()
                    .collect();
                if !foreign_positions.is_empty() {
                    let Some(signer) = self.signer.clone() else {
                        return;
                    };
                    for fpos in &foreign_positions {
                        let Some(fmkt) = markets.get(&fpos.coin).cloned() else {
                            let msg = format!(
                                "DynamicMm 移行前の他銘柄建玉 {} の市場情報が無く決済不可",
                                fpos.coin
                            );
                            self.record_critical_exec_error(
                                config,
                                markets,
                                "regime_switch_foreign_close",
                                &msg,
                            )
                            .await;
                            return;
                        };
                        match self.close_single_position_ioc(&signer, &fmkt, fpos).await {
                            Ok(true) => {
                                self.daily_orders_placed += 1;
                                self.live_fills_count += 1;
                            }
                            Ok(false) => {
                                let msg = format!(
                                    "DynamicMm 移行前の他銘柄建玉 {} の IOC 全量決済に失敗",
                                    fpos.coin
                                );
                                self.record_critical_exec_error(
                                    config,
                                    markets,
                                    "regime_switch_foreign_close",
                                    &msg,
                                )
                                .await;
                                return;
                            }
                            Err(err) => {
                                let msg = format!(
                                    "DynamicMm 移行前の他銘柄建玉 {} 決済エラー: {err:#}",
                                    fpos.coin
                                );
                                self.record_critical_exec_error(
                                    config,
                                    markets,
                                    "regime_switch_foreign_close",
                                    &msg,
                                )
                                .await;
                                return;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let synced = self
                        .sync_account_checked(config, markets, "regime_switch_foreign_verify")
                        .await;
                    if !synced
                        || self
                            .last_account
                            .positions
                            .iter()
                            .any(|p| p.szi.abs() > 1e-8 && !p.coin.eq_ignore_ascii_case(&mkt.coin))
                    {
                        self.record_critical_exec_error(
                            config,
                            markets,
                            "regime_switch_foreign_verify",
                            "DynamicMm 移行前の他銘柄建玉が残留しているため切替を中断しました",
                        )
                        .await;
                        return;
                    }
                }
                let _cancelled = self.cancel_all_open_orders_checked(config, markets, "regime_switch").await;
                if let Some(signer) = self.signer.clone() {
                    if let Err(err) = self
                        .client
                        .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                        .await
                    {
                        warn!(
                            coin = %mkt.coin,
                            leverage = safe_lev,
                            error = %err,
                            "Failed updating leverage during auto-regime switch to DynamicMm"
                        );
                    }
                }
                self.strategy_mode = HlStrategyMode::DynamicMm;
                self.preset_id = "mm_defensive".to_string();
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                self.auto_entered_mn = false;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                let _synced = self.sync_account_checked(config, markets, "risk_regime_best").await;
                self.last_status_message = Some(format!(
                    "[自動レジーム切替 → 防御 MM] 既存建玉を保持したまま動的防御へ移行 ({reason})"
                ));
                self.record_switch_event(
                    "auto_regime_switch",
                    &prev_strategy,
                    &prev_preset,
                    &prev_symbol,
                    self.strategy_mode.id(),
                    &self.preset_id,
                    &self.symbol,
                    &reason,
                );
                self.persist_live_state_checked(config, markets, "risk_regime_best").await;
            }
            RegimeSwitchDecision::AdjustGridWidth { preset_id } => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let Ok(plan) = compute_dynamic_grid_plan(
                    preset_id,
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                    atr_14_pct,
                    mkt.funding_apr_pct,
                ) else {
                    return;
                };
                let prev_preset = self.preset_id.clone();
                let _cancelled = self
                    .cancel_all_open_orders_checked(config, markets, "regime_adjust_grid_width")
                    .await;
                self.preset_id = preset_id.to_string();
                self.grid_lower_usd = Some(plan.lower_usd);
                self.grid_upper_usd = Some(plan.upper_usd);
                self.grid_out_of_range_since_unix = None;
                self.grid_count = plan.grid_count;
                self.order_size = plan.order_size;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                if let Err(err) = self
                    .populate_grid_orders(
                        config,
                        &mkt,
                        plan.lower_usd,
                        plan.upper_usd,
                        plan.grid_count,
                        plan.order_size,
                    )
                    .await
                {
                    let msg = format!("{err:#}");
                    self.record_critical_exec_error(
                        config,
                        markets,
                        "regime_width_grid_populate",
                        &msg,
                    )
                    .await;
                } else {
                    self.critical_exec_error_streak = 0;
                }
                self.last_grid_width_switch_unix = now_unix;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                let _synced = self.sync_account_checked(config, markets, "risk_regime_best").await;
                self.last_status_message = Some(format!(
                    "[自動グリッド幅調整] {} ATR {:.2}% に合わせ {} → {} へ更新",
                    mkt.coin,
                    atr_14_pct.unwrap_or(0.0),
                    prev_preset,
                    preset_id
                ));
                self.record_switch_event(
                    "auto_regime_width_adjust",
                    &prev_strategy,
                    &prev_preset,
                    &mkt.coin,
                    self.strategy_mode.id(),
                    preset_id,
                    &mkt.coin,
                    &format!("ATR {:.2}%", atr_14_pct.unwrap_or(0.0)),
                );
                self.persist_live_state_checked(config, markets, "risk_regime_best").await;
            }
            RegimeSwitchDecision::SwitchToDirectionalGrid => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let Some(bars) = self.mn_candles.get(&mkt.coin) else {
                    return;
                };
                let Some(ev) = evaluate_grid_ema168_bias(
                    bars,
                    mkt.mid_px,
                    self.directional_grid_bias,
                    self.strategy_params.dir_grid_ema_band_pct,
                ) else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, 2)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let Ok(plan) = compute_dynamic_grid_plan(
                    "grid_std",
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                    atr_14_pct,
                    mkt.funding_apr_pct,
                ) else {
                    return;
                };
                if self.strategy_mode == HlStrategyMode::MarketNeutral {
                    if let Err(err) = self.close_all_orders_and_positions(markets).await {
                        let msg = format!("{err:#}");
                        self.record_critical_exec_error(
                            config,
                            markets,
                            "regime_switch_mn_to_dir_grid",
                            &msg,
                        )
                        .await;
                        return;
                    }
                    self.critical_exec_error_streak = 0;
                    let synced = self
                        .sync_account_checked(config, markets, "regime_switch_mn_to_dir_grid_sync")
                        .await;
                    if !synced || self.last_account.positions.iter().any(|p| p.szi.abs() > 1e-8) {
                        return;
                    }
                } else {
                    let _cancelled = self
                        .cancel_all_open_orders_checked(config, markets, "regime_switch_dir_grid")
                        .await;
                }
                if let Some(signer) = self.signer.clone() {
                    if let Err(err) = self
                        .client
                        .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                        .await
                    {
                        warn!(
                            coin = %mkt.coin,
                            leverage = safe_lev,
                            error = %err,
                            "Failed updating leverage during auto-regime switch to DirectionalGrid"
                        );
                    }
                }
                self.strategy_mode = HlStrategyMode::DirectionalGrid;
                self.preset_id = "grid_std".to_string();
                self.leverage = safe_lev;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.auto_entered_mn = false;
                self.directional_grid_bias = Some(ev.bias);
                self.directional_grid_ema168 = Some(ev.ema_168);
                self.grid_lower_usd = Some(plan.lower_usd);
                self.grid_upper_usd = Some(plan.upper_usd);
                self.grid_out_of_range_since_unix = None;
                self.grid_count = plan.grid_count;
                self.order_size = plan.order_size;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                if let Err(err) = self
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
                    .await
                {
                    let msg = format!("{err:#}");
                    self.record_critical_exec_error(
                        config,
                        markets,
                        "regime_switch_dir_grid_populate",
                        &msg,
                    )
                    .await;
                } else {
                    self.critical_exec_error_streak = 0;
                }
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                let _synced = self.sync_account_checked(config, markets, "risk_regime_best").await;
                self.last_status_message = Some(format!(
                    "[自動レジーム切替 → 方向限定グリッド] {} {} {}x ±7% へ移行 ({reason})",
                    mkt.coin,
                    ev.bias.label(),
                    safe_lev
                ));
                self.record_switch_event(
                    "auto_regime_switch",
                    &prev_strategy,
                    &prev_preset,
                    &prev_symbol,
                    self.strategy_mode.id(),
                    &self.preset_id,
                    &self.symbol,
                    &reason,
                );
                self.persist_live_state_checked(config, markets, "risk_regime_best").await;
            }
            RegimeSwitchDecision::SwitchToMarketNeutral { from_volatile } => {
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let target_gross = effective_budget * (safe_mn_lev as f64);
                if self.mn_candles.len() < 8 || target_gross < 48.0 {
                    return;
                }
                let (_, buffer_k, _) = mn_preset_spec("mn_24h");
                let fr_map: HashMap<String, f64> = markets
                    .iter()
                    .map(|(k, m)| (k.clone(), m.funding_apr_pct))
                    .collect();
                let cur_signed: HashMap<String, f64> = self
                    .last_account
                    .positions
                    .iter()
                    .map(|p| (p.coin.clone(), p.szi))
                    .collect();
                // Pre-validate MN basket plan BEFORE cancelling existing orders
                if compute_mn_plan(&self.mn_candles, &fr_map, &cur_signed, target_gross, buffer_k)
                    .is_err()
                {
                    return;
                }
                let _cancelled = self.cancel_all_open_orders_checked(config, markets, "regime_switch").await;
                let _synced = self.sync_account_checked(config, markets, "risk_regime_best").await;
                self.strategy_mode = HlStrategyMode::MarketNeutral;
                self.preset_id = "mn_24h".to_string();
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.crash_shield_cancelled_buys = false;
                self.squeeze_shield_cancelled_sells = false;
                self.auto_entered_mn = true;
                self.mn_last_rebal_unix = 0;
                self.mn_basket_base_equity_usd = 0.0;
                self.mn_basket_peak_pnl_pct = 0.0;
                self.mn_locked_until_rebal_unix = 0;
                self.last_regime_switch_unix = now_unix;
                self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                let trigger_label = if from_volatile {
                    "急変検知により"
                } else {
                    "持続トレンド検知により"
                };
                self.last_status_message = Some(format!(
                    "[自動レジーム切替 → マーケットニュートラル] {trigger_label}12銘柄MNへ移行 ({reason})"
                ));
                self.record_switch_event(
                    "auto_regime_switch",
                    &prev_strategy,
                    &prev_preset,
                    &prev_symbol,
                    self.strategy_mode.id(),
                    &self.preset_id,
                    &self.symbol,
                    &reason,
                );
                self.persist_live_state_checked(config, markets, "risk_regime_best").await;
            }
            RegimeSwitchDecision::SwitchToGrid { preset_id } => {
                let Some(mkt) = markets.get(&self.symbol).cloned() else {
                    return;
                };
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let effective_budget =
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90);
                let atr_14_pct = self
                    .mn_candles
                    .get(&mkt.coin)
                    .and_then(|c| compute_atr_14_pct(c));
                let Ok(plan) = compute_dynamic_grid_plan(
                    preset_id,
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                    atr_14_pct,
                    mkt.funding_apr_pct,
                ) else {
                    return;
                };
                if self.strategy_mode == HlStrategyMode::MarketNeutral {
                    if let Err(err) = self.close_all_orders_and_positions(markets).await {
                        let msg = format!("{err:#}");
                        self.record_critical_exec_error(
                            config,
                            markets,
                            "regime_switch_to_mn_close",
                            &msg,
                        )
                        .await;
                        return;
                    }
                    self.critical_exec_error_streak = 0;
                    let _synced = self
                        .sync_account_checked(config, markets, "regime_switch_to_mn")
                        .await;
                    self.strategy_mode = HlStrategyMode::Grid;
                    self.preset_id = preset_id.to_string();
                    self.mm_bid_order = None;
                    self.mm_ask_order = None;
                    self.auto_entered_mn = false;
                    self.directional_grid_bias = None;
                    self.directional_grid_ema168 = None;
                    if let Err(err) = self.start_live_strategy(config, markets).await {
                        warn!(error = %err, "Failed transitioning MN -> Grid on Range");
                        self.mode = HlExecutionMode::DryRun;
                        self.last_status_message = Some(format!(
                            "[自動レジーム切替エラー] MN 決済後のグリッド再配置に失敗したため DRY_RUN 停止: {err:#}"
                        ));
                        self.persist_live_state_checked(config, markets, "risk_regime_best").await;
                        return;
                    }
                    self.last_grid_width_switch_unix = now_unix;
                    self.last_regime_switch_unix = now_unix;
                    self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                    self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                    self.last_status_message = Some(format!(
                        "[自動レジーム切替 → 固定グリッド] レンジ安定を検知し MN からグリッド ({preset_id}) へ復帰 ({reason})"
                    ));
                    self.record_switch_event(
                        "auto_regime_switch",
                        &prev_strategy,
                        &prev_preset,
                        &prev_symbol,
                        self.strategy_mode.id(),
                        &self.preset_id,
                        &self.symbol,
                        &reason,
                    );
                    self.persist_live_state_checked(config, markets, "risk_regime_best").await;
                } else {
                    let _cancelled = self.cancel_all_open_orders_checked(config, markets, "regime_switch").await;
                    self.strategy_mode = HlStrategyMode::Grid;
                    self.preset_id = preset_id.to_string();
                    self.directional_grid_bias = None;
                    self.directional_grid_ema168 = None;
                    self.grid_lower_usd = Some(plan.lower_usd);
                    self.grid_upper_usd = Some(plan.upper_usd);
                    self.grid_out_of_range_since_unix = None;
                    self.grid_count = plan.grid_count;
                    self.order_size = plan.order_size;
                    self.crash_shield_cancelled_buys = false;
                    self.squeeze_shield_cancelled_sells = false;
                    self.auto_entered_mn = false;
                    if let Err(err) = self
                        .populate_grid_orders(
                            config,
                            &mkt,
                            plan.lower_usd,
                            plan.upper_usd,
                            plan.grid_count,
                            plan.order_size,
                        )
                        .await
                    {
                        let msg = format!("{err:#}");
                        self.record_critical_exec_error(
                            config,
                            markets,
                            "regime_switch_grid_populate",
                            &msg,
                        )
                        .await;
                    } else {
                        self.critical_exec_error_streak = 0;
                    }
                    let _synced = self.sync_account_checked(config, markets, "risk_regime_best").await;
                    self.last_grid_width_switch_unix = now_unix;
                    self.last_regime_switch_unix = now_unix;
                    self.auto_regime_switches = self.auto_regime_switches.saturating_add(1);
                    self.daily_auto_regime_switches = self.daily_auto_regime_switches.saturating_add(1);
                    self.last_status_message = Some(format!(
                        "[自動レジーム切替 → 固定グリッド] レンジ安定を検知しグリッド ({preset_id}) へ復帰 ({reason})"
                    ));
                    self.record_switch_event(
                        "auto_regime_switch",
                        &prev_strategy,
                        &prev_preset,
                        &prev_symbol,
                        self.strategy_mode.id(),
                        &self.preset_id,
                        &self.symbol,
                        &reason,
                    );
                    self.persist_live_state_checked(config, markets, "risk_regime_best").await;
                }
            }
        }
    }

    pub(super) async fn sync_account(&mut self) -> Result<()> {
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("HL_PRIVATE_KEY / HL_ACCOUNT_ADDRESS が未設定です"))?;
        let (acc_res, ord_res) = tokio::join!(
            self.client
                .fetch_clearinghouse_state(user, &self.spot_px_by_base, &self.perp_px_cache),
            self.client.fetch_open_orders(user),
        );
        let acc = acc_res?;
        let ord = ord_res?;
        self.last_account = acc;
        self.last_open_orders = ord;
        self.last_sync_at = Instant::now();
        Ok(())
    }

    pub(super) async fn record_critical_exec_error(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        context: &str,
        err_msg: &str,
    ) {
        self.critical_exec_error_streak = self.critical_exec_error_streak.saturating_add(1);
        error!(
            context,
            streak = self.critical_exec_error_streak,
            max_streak = MAX_CONSECUTIVE_CRITICAL_EXEC_ERRORS,
            error = %err_msg,
            "Hyperliquid critical execution operation failed"
        );
        self.last_status_message = Some(format!(
            "⚠️ 重要操作エラー [{context}] ({}/{}回目): {err_msg}",
            self.critical_exec_error_streak,
            MAX_CONSECUTIVE_CRITICAL_EXEC_ERRORS,
        ));
        if self.mode == HlExecutionMode::Live
            && !self.circuit_breaker_tripped
            && should_trip_critical_error_breaker(
                self.critical_exec_error_streak,
                MAX_CONSECUTIVE_CRITICAL_EXEC_ERRORS,
            )
        {
            self.trip_breaker_and_close_all(
                config,
                markets,
                format!(
                    "重要操作 ({context}) が {} 回連続失敗したため安全停止: {err_msg}",
                    self.critical_exec_error_streak
                ),
            )
            .await;
        }
    }

    pub(super) async fn cancel_all_open_orders_checked(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        context: &str,
    ) -> usize {
        match self.cancel_all_open_orders(markets).await {
            Ok(n) => {
                self.critical_exec_error_streak = 0;
                n
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.record_critical_exec_error(config, markets, context, &msg)
                    .await;
                0
            }
        }
    }

    pub(super) async fn close_all_orders_and_positions_checked(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        context: &str,
    ) -> (usize, usize) {
        match self.close_all_orders_and_positions(markets).await {
            Ok((c, p)) => {
                self.critical_exec_error_streak = 0;
                (c, p)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.record_critical_exec_error(config, markets, context, &msg)
                    .await;
                (0, 0)
            }
        }
    }

    pub(super) async fn sync_account_checked(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        context: &str,
    ) -> bool {
        match self.sync_account().await {
            Ok(()) => {
                self.sync_error_streak = 0;
                true
            }
            Err(err) => {
                self.sync_error_streak = self.sync_error_streak.saturating_add(1);
                error!(
                    context,
                    streak = self.sync_error_streak,
                    error = %err,
                    "Hyperliquid account sync failed"
                );
                if self.mode == HlExecutionMode::Live
                    && !self.circuit_breaker_tripped
                    && should_trip_critical_error_breaker(self.sync_error_streak, 5)
                {
                    self.trip_breaker_and_close_all(
                        config,
                        markets,
                        format!(
                            "口座同期 ({context}) が {} 回連続失敗したため安全停止: {err:#}",
                            self.sync_error_streak
                        ),
                    )
                    .await;
                }
                false
            }
        }
    }

    pub(super) async fn sync_account_logged(&mut self, context: &str) -> bool {
        match self.sync_account().await {
            Ok(()) => {
                self.sync_error_streak = 0;
                true
            }
            Err(err) => {
                self.sync_error_streak = self.sync_error_streak.saturating_add(1);
                warn!(
                    context,
                    streak = self.sync_error_streak,
                    error = %err,
                    "Hyperliquid account sync failed"
                );
                false
            }
        }
    }

    pub(super) async fn persist_live_state_checked(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        context: &str,
    ) -> bool {
        match self.save_to_disk(&config.live_state_path) {
            Ok(()) => {
                self.disk_save_error_streak = 0;
                true
            }
            Err(err) => {
                self.disk_save_error_streak = self.disk_save_error_streak.saturating_add(1);
                error!(
                    context,
                    path = %config.live_state_path.display(),
                    streak = self.disk_save_error_streak,
                    error = %err,
                    "Failed saving HL live state to disk"
                );
                if self.mode == HlExecutionMode::Live
                    && !self.circuit_breaker_tripped
                    && should_trip_critical_error_breaker(
                        self.disk_save_error_streak,
                        MAX_CONSECUTIVE_DISK_SAVE_ERRORS,
                    )
                {
                    self.trip_breaker_and_close_all(
                        config,
                        markets,
                        format!(
                            "状態保存 ({context}) が {} 回連続失敗したため安全停止: {err:#}",
                            self.disk_save_error_streak
                        ),
                    )
                    .await;
                }
                false
            }
        }
    }

    pub(super) fn save_live_state_logged(&mut self, path: &Path, context: &str) {
        match self.save_to_disk(path) {
            Ok(()) => self.disk_save_error_streak = 0,
            Err(err) => {
                self.disk_save_error_streak = self.disk_save_error_streak.saturating_add(1);
                error!(
                    context,
                    path = %path.display(),
                    streak = self.disk_save_error_streak,
                    error = %err,
                    "Failed saving HL live state to disk"
                );
            }
        }
    }

    pub(super) fn save_sim_state_logged(&self, context: &str) {
        if let Err(err) = self.simulator.save_to_disk(&self.sim_state_path) {
            warn!(
                context,
                path = %self.sim_state_path.display(),
                error = %err,
                "Failed saving HL paper simulator state to disk"
            );
        }
    }
}
