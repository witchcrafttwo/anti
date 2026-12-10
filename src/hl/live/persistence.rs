use super::*;

impl HlLiveManager {
    pub(super) fn record_price_samples(&mut self, now_unix: u64, markets: &HashMap<String, HlAssetMarket>) {
        for &coin in MONITORED_HL_COINS {
            let Some(mkt) = markets.get(coin) else {
                continue;
            };
            if !mkt.mid_px.is_finite() || mkt.mid_px <= 0.0 {
                continue;
            }
            let ring = self
                .price_history
                .entry(coin.to_string())
                .or_insert_with(|| VecDeque::with_capacity(910));
            // Keep high-resolution 5s spacing on WS frames so 900 samples span ~75 full minutes
            if let Some(&(last_ts, _)) = ring.back() {
                if now_unix.saturating_sub(last_ts) < 5 {
                    continue;
                }
            }
            ring.push_back((now_unix, mkt.mid_px));
            while ring.len() > 900 {
                ring.pop_front();
            }
        }
    }

    pub(super) fn tick_simulator(
        &mut self,
        now_unix: u64,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> bool {
        let mut vol_mom_by_coin = HashMap::new();
        for &coin in MONITORED_HL_COINS {
            vol_mom_by_coin.insert(coin.to_string(), self.short_vol_and_mom(coin));
        }
        let ai_signal = self
            .ai_committee_latest_run
            .as_ref()
            .filter(|_| self.ai_debate_disabled_reason().is_none())
            .map(|r| AiCommitteeSimSignal {
                run_unix: r.run_unix,
                judge_verdict: r.judge.verdict.clone(),
                final_verdict: r.guard.final_verdict.clone(),
                adopted_plan: r.guard.adopted_plan.clone(),
                adopted_symbol: r.guard.adopted_symbol.clone(),
                budget_scale: r.guard.budget_scale,
                calibrated_confidence: r.guard.calibrated_confidence,
                guard_reasons: r.guard.reasons.clone(),
            });
        let grid_advice = markets.iter().filter_map(|(coin, market)| {
            self.grid_placement.advice(coin, market.mid_px, now_unix).map(|advice| (coin.clone(), advice))
        }).collect();
        self.simulator.on_tick(
            now_unix,
            markets,
            &vol_mom_by_coin,
            &self.price_history,
            &self.crash_shield_config,
            &self.mn_candles,
            &self.strategy_params,
            ai_signal.as_ref(),
            &grid_advice,
            self.ai_enabled.then_some(self.grid_placement.mode),
        )
    }

    /// Keeps 1h candles for the active symbol (including HYPE), BTC, and any custom simulator coins
    /// fresh within 5 minutes so Crash Shield, Regime, and Trend lanes always have up-to-date bars.
    pub(super) async fn refresh_active_candles_if_needed(&mut self) {
        let mut targets: Vec<String> = vec![self.symbol.clone()];
        if self.strategy_mode == HlStrategyMode::PairTrade {
            let alt = resolve_pair_alt_coin(&self.symbol).to_string();
            if !targets.iter().any(|c| c == &alt) {
                targets.push(alt);
            }
        }
        if !targets.iter().any(|c| c == "BTC") {
            targets.push("BTC".to_string());
        }
        for &coin in MONITORED_HL_COINS {
            if !targets.iter().any(|c| c == coin) {
                targets.push(coin.to_string());
            }
        }
        for coin in self.simulator.required_candle_coins() {
            if !targets.iter().any(|c| c == &coin) {
                targets.push(coin);
            }
        }
        let min_bars_for = |coin: &str| -> usize {
            let mut min_b = self.simulator.required_candle_min_bars(coin);
            if MONITORED_HL_COINS.contains(&coin) {
                min_b = min_b.max(220);
            }
            if MN_UNIVERSE_COINS.contains(&coin) {
                min_b = min_b.max(338);
            }
            if coin.eq_ignore_ascii_case(&self.symbol) {
                match self.strategy_mode {
                    HlStrategyMode::MacroTrend => min_b = min_b.max(338),
                    HlStrategyMode::DirectionalGrid => min_b = min_b.max(175),
                    HlStrategyMode::DipBuyer | HlStrategyMode::PairTrade => min_b = min_b.max(74),
                    _ => {}
                }
            }
            if self.strategy_mode == HlStrategyMode::PairTrade
                && (coin == "BTC" || coin.eq_ignore_ascii_case(resolve_pair_alt_coin(&self.symbol)))
            {
                min_b = min_b.max(74);
            }
            min_b
        };
        let missing_any = targets.iter().any(|c| {
            let need = min_bars_for(c);
            match self.mn_candles.get(c) {
                None => true,
                Some(bars) => bars.len() < need,
            }
        });
        if !missing_any && self.last_active_candles_at.elapsed() < Duration::from_secs(300) {
            return;
        }
        let mut ok_any = false;
        for coin in targets {
            let need = min_bars_for(&coin);
            let fetch_bars = if need >= 200 {
                360
            } else if need >= 65 {
                96
            } else {
                48
            };
            if let Ok(bars) = self.client.fetch_candles_1h(&coin, fetch_bars).await {
                if bars.len() >= 26 {
                    self.mn_candles.insert(coin, bars);
                    ok_any = true;
                }
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        if ok_any {
            self.last_active_candles_at = Instant::now();
        }
    }

    pub(super) async fn ensure_coin_candles(
        &mut self,
        coin: &str,
        min_bars: usize,
        fetch_bars: u64,
    ) -> Result<()> {
        if self.mn_candles.get(coin).is_some_and(|v| v.len() >= min_bars) {
            return Ok(());
        }
        let bars = self
            .client
            .fetch_candles_1h(coin, fetch_bars)
            .await
            .with_context(|| format!("{coin} の 1時間足 ({fetch_bars}本) 取得に失敗しました"))?;
        if bars.len() < min_bars {
            return Err(anyhow!(
                "{coin} の 1時間足履歴が不足しています ({}/{}本)",
                bars.len(),
                min_bars
            ));
        }
        self.mn_candles.insert(coin.to_string(), bars);
        Ok(())
    }

    pub(super) fn short_vol_and_mom(&self, coin: &str) -> (f64, f64) {
        let Some(ring) = self.price_history.get(coin) else {
            return (0.002, 0.0);
        };
        let slice: Vec<(u64, f64)> = ring.iter().copied().collect();
        compute_short_vol_and_mom(&slice)
    }

    pub(super) async fn refresh_mn_candles_if_needed(&mut self, force: bool) {
        if !force
            && self.mn_candles.len() >= 10
            && self.last_mn_candles_at.elapsed() < Duration::from_secs(3600)
        {
            return;
        }
        let mut updated = 0usize;
        for &coin in MN_UNIVERSE_COINS {
            match self.client.fetch_candles_1h(coin, 360).await {
                Ok(bars) if bars.len() >= 176 => {
                    self.mn_candles.insert(coin.to_string(), bars);
                    updated += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin, error = %err, "Failed fetching MN 1h candles");
                }
            }
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        if updated >= 8 {
            self.last_mn_candles_at = Instant::now();
        }
    }

    pub(super) fn refresh_dry_run_preview(&mut self, markets: &HashMap<String, HlAssetMarket>) {
        match self.strategy_mode {
            HlStrategyMode::DynamicMm => {
                let Some(mkt) = markets.get(&self.symbol) else {
                    return;
                };
                let spec = mm_preset_spec(&self.preset_id);
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let base_eq = if self.last_account.account_value_usd > 0.0 {
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                } else {
                    self.budget_usd
                };
                let max_ntl = (base_eq * safe_lev as f64).max(21.0);
                let pos_szi = self
                    .last_account
                    .positions
                    .iter()
                    .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
                    .map(|p| p.szi)
                    .unwrap_or(0.0);
                let (vol_1m, mom_10m) = self.short_vol_and_mom(&mkt.coin);
                let mut dec = compute_mm_quote(spec, mkt.mid_px, pos_szi, max_ntl, vol_1m, mom_10m);
                if let Some(advice) = self.live_placement_advice(mkt) {
                    advice.adjust_mm_quote(&mut dec, mkt.mid_px, 0.0);
                }
                self.mm_preview_bid_usd = dec.bid_px;
                self.mm_preview_ask_usd = dec.ask_px;
                self.mm_inventory_ratio = dec.inventory_ratio;
                self.mm_half_spread_pct = dec.half_spread_pct;
                self.mm_vol_pct = dec.vol_1m_pct;
            }
            HlStrategyMode::AutoPredict => {
                let ev = &self.last_auto_predict_eval;
                if self.mode != HlExecutionMode::Live {
                    self.last_status_message = Some(format!(
                        "[7銘柄・相場予測] {} | {}",
                        ev.phase_label, ev.reason
                    ));
                }
            }
            HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal => {
                if self.mn_candles.len() < 8 {
                    return;
                }
                let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
                let base_eq = if self.last_account.account_value_usd > 0.0 {
                    self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                } else {
                    self.budget_usd
                };
                let target_gross = (base_eq * safe_lev as f64).max(48.0);
                let (_, buffer_k, _) = mn_preset_spec(&self.preset_id);
                if let Ok(braked) =
                    self.evaluate_and_apply_mn_plan(markets, target_gross, safe_lev, buffer_k)
                {
                    self.mn_target_longs =
                        braked.plan.longs.iter().map(|a| a.coin.clone()).collect();
                    self.mn_target_shorts =
                        braked.plan.shorts.iter().map(|a| a.coin.clone()).collect();
                }
            }
            HlStrategyMode::DirectionalGrid => {
                let Some(mkt) = markets.get(&self.symbol) else {
                    return;
                };
                if let Some(candles) = self.mn_candles.get(&self.symbol) {
                    if let Some(ev) = evaluate_grid_ema168_bias(
                        candles,
                        mkt.mid_px,
                        self.directional_grid_bias,
                        self.strategy_params.dir_grid_ema_band_pct,
                    ) {
                        self.directional_grid_bias = Some(ev.bias);
                        self.directional_grid_ema168 = Some(ev.ema_168);
                    }
                }
            }
            HlStrategyMode::CashCarry => {
                let Some(mkt) = markets.get(&self.symbol) else {
                    return;
                };
                let spot_opt = self.spot_markets.get(&mkt.coin);
                if self.mode != HlExecutionMode::Live {
                    if let Some(spot) = spot_opt {
                        let safe_lev = self.leverage.clamp(1, MAX_HL_CASH_CARRY_LEVERAGE);
                        let eq = if self.last_account.account_value_usd > 0.0 {
                            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                        } else {
                            self.budget_usd
                        };
                        let leg = compute_cash_carry_leg_notional(eq, safe_lev);
                        let ev = evaluate_cash_carry_entry(
                            mkt.funding_apr_pct,
                            spot.mid_px,
                            mkt.mid_px,
                            spot.day_ntl_vlm,
                            &self.strategy_params,
                        );
                        self.last_status_message = Some(format!(
                            "[Cash & Carry 試算] {} ({}) FR {:+.1}% | 片足目安 ${:.1} ({}x) | {}",
                            mkt.coin, spot.base_token, mkt.funding_apr_pct, leg, safe_lev, ev.reason
                        ));
                    } else {
                        self.last_status_message = Some(format!(
                            "[Cash & Carry 待機] {} は Spot 未対応です ({} で利用可)",
                            mkt.coin,
                            CASH_CARRY_ELIGIBLE_COINS.join("/")
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.utc_day {
            self.utc_day = today;
            self.daily_orders_placed = 0;
            self.daily_auto_regime_switches = 0;
            self.ai_committee_daily_switches = 0;
        }
    }

    pub(super) fn load_from_disk(&mut self, path: &Path) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let d: HlLiveDiskState = serde_json::from_str(&raw)?;
        self.strategy_mode = HlStrategyMode::from_str_loose(&d.strategy_mode);
        if MONITORED_HL_COINS.contains(&d.symbol.as_str()) {
            self.symbol = d.symbol;
        }
        self.leverage = d.leverage.clamp(1, MAX_HL_LEVERAGE);
        self.budget_usd = d.budget_usd.max(10.0);
        self.preset_id = normalize_hl_preset_id(&d.preset_id, self.strategy_mode);
        self.grid_placement.mode = d.grid_placement_mode;
        self.ai_enabled = d.ai_enabled;
        self.ai_debate_enabled = d.ai_debate_enabled;
        self.grid_lower_usd = d.grid_lower_usd;
        self.grid_upper_usd = d.grid_upper_usd;
        self.grid_out_of_range_since_unix = d.grid_out_of_range_since_unix;
        self.grid_count = d.grid_count.max(2);
        self.order_size = d.order_size;
        self.tracked_orders = d.tracked_orders;
        self.live_fills_count = d.live_fills_count;
        self.live_realized_pnl_usd = d.live_realized_pnl_usd;
        self.initial_equity_usd = d.initial_equity_usd;
        self.peak_equity_usd = d.peak_equity_usd;
        if d.utc_day == self.utc_day {
            self.daily_orders_placed = d.daily_orders_placed;
            self.daily_auto_regime_switches = d.daily_auto_regime_switches;
            self.ai_committee_daily_switches = d.ai_committee_daily_switches;
        }
        self.trend_peak_px = d.trend_peak_px;
        self.trend_last_exit_unix = d.trend_last_exit_unix;
        self.strategy_entry_unix = d.strategy_entry_unix;
        self.mm_bid_order = d.mm_bid_order;
        self.mm_ask_order = d.mm_ask_order;
        self.mn_last_rebal_unix = d.mn_last_rebal_unix;
        self.mn_basket_base_equity_usd = d.mn_basket_base_equity_usd;
        self.mn_basket_peak_pnl_pct = d.mn_basket_peak_pnl_pct;
        self.mn_locked_until_rebal_unix = d.mn_locked_until_rebal_unix;
        self.mn_target_longs = d.mn_target_longs;
        self.mn_target_shorts = d.mn_target_shorts;
        self.crash_shield_config = d.crash_shield_config;
        self.ws_enabled = d.ws_enabled;
        self.ws_telemetry.enabled = d.ws_enabled;
        self.auto_regime_enabled = d.auto_regime_enabled;
        self.auto_regime_allow_mn = d.auto_regime_allow_mn;
        self.auto_regime_auto_grid_width = d.auto_regime_auto_grid_width;
        self.auto_regime_trend_directional_grid = d.auto_regime_trend_directional_grid;
        self.auto_regime_max_daily_switches = d.auto_regime_max_daily_switches.clamp(1, 10);
        self.last_grid_width_switch_unix = d.last_grid_width_switch_unix;
        self.volatile_action = d.volatile_action;
        self.range_return_action = d.range_return_action;
        self.auto_entered_mn = d.auto_entered_mn;
        self.portfolio_config = d.portfolio_config;
        self.portfolio_config.parallel_enabled = false;
        self.max_daily_orders_override = d.max_daily_orders_override;
        self.stop_loss_pct_override = d.stop_loss_pct_override.map(|v| v.clamp(3.0, 25.0));
        self.strategy_params = d.strategy_params;
        self.strategy_params.sanitize();
        self.auto_best_config = d.auto_best_config;
        self.auto_best_config.sanitize();
        self.last_auto_best_switch_unix = d.last_auto_best_switch_unix;
        self.auto_best_switches = d.auto_best_switches;
        self.auto_predict_sub_mode = if d.auto_predict_sub_mode.is_empty() {
            "cash".to_string()
        } else {
            d.auto_predict_sub_mode
        };
        self.auto_predict_active_coin = d.auto_predict_active_coin;
        self.auto_predict_sl_pct = if d.auto_predict_sl_pct > 0.0 {
            d.auto_predict_sl_pct
        } else {
            2.5
        };
        self.auto_predict_trail_pct = if d.auto_predict_trail_pct > 0.0 {
            d.auto_predict_trail_pct
        } else {
            3.2
        };
        self.auto_predict_grid_center = d.auto_predict_grid_center;
        self.auto_predict_grid_half_pct = if d.auto_predict_grid_half_pct.is_finite() {
            d.auto_predict_grid_half_pct.max(0.0)
        } else {
            0.0
        };
        self.auto_predict_grid_start_equity_usd = d.auto_predict_grid_start_equity_usd;
        self.auto_predict_last_switch_unix = d.auto_predict_last_switch_unix;
        self.auto_predict_switches = d.auto_predict_switches;
        self.auto_predict_unwind_started_unix = d.auto_predict_unwind_started_unix;
        self.auto_predict_unwind_order_oid = d.auto_predict_unwind_order_oid;
        self.auto_predict_unwind_order_px = if d.auto_predict_unwind_order_px.is_finite() {
            d.auto_predict_unwind_order_px.max(0.0)
        } else {
            0.0
        };
        self.directional_grid_bias = d.directional_grid_bias;
        self.cash_carry_coin = d.cash_carry_coin;
        self.cash_carry_spot_base_token = d.cash_carry_spot_base_token;
        self.cash_carry_spot_qty = if d.cash_carry_spot_qty.is_finite() {
            d.cash_carry_spot_qty.max(0.0)
        } else {
            0.0
        };
        self.cash_carry_spot_entry_px = d.cash_carry_spot_entry_px;
        self.cash_carry_perp_entry_px = d.cash_carry_perp_entry_px;
        self.cash_carry_entry_unix = d.cash_carry_entry_unix;
        self.cash_carry_low_fr_since_unix = d.cash_carry_low_fr_since_unix;
        self.pending_cash_carry_spot_unwind = d.pending_cash_carry_spot_unwind;
        self.pair_trade_pending_reconcile = d.pair_trade_pending_reconcile;
        self.mn_vol_brake_enabled = d.mn_vol_brake_enabled;
        self.mn_maker_fills_count = d.mn_maker_fills_count;
        self.mn_ioc_fills_count = d.mn_ioc_fills_count;
        self.auto_resume_live = d.auto_resume_live;
        self.circuit_breaker_tripped = d.last_breaker_tripped;
        self.circuit_breaker_reason = if d.last_breaker_tripped {
            d.circuit_breaker_reason
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some("再起動前のサーキットブレーカー発動状態を維持".to_string()))
        } else {
            None
        };
        if self.circuit_breaker_tripped {
            self.mode = HlExecutionMode::DryRun;
        }
        // Never auto-resume if the previous session stopped due to circuit breaker
        self.was_live = d.was_live && !d.last_breaker_tripped;
        if let Some(ae) = d.ai_committee_auto_execute {
            self.ai_committee_auto_execute = ae;
        }
        self.ai_committee_settings_override = d
            .ai_committee_settings_override
            .and_then(|settings| match settings.validated() {
                Ok(settings) => Some(settings),
                Err(reason) => {
                    warn!(%reason, "Invalid saved AI committee settings, using environment defaults");
                    None
                }
            });
        if let Some(settings) = d.grid_ai_settings.and_then(|settings| match settings.validated() {
            Ok(settings) => Some(settings),
            Err(reason) => {
                warn!(%reason, "Invalid saved placement AI settings");
                None
            }
        }) {
            self.grid_ai_settings = settings;
        } else if let Some(settings) = &self.ai_committee_settings_override {
            self.grid_ai_settings = GridAiSettings::from_judge(settings);
        }
        if !d.ai_committee_sub_plan.trim().is_empty() {
            self.ai_committee_sub_plan = d.ai_committee_sub_plan;
        }
        if d.ai_committee_budget_scale.is_finite() && d.ai_committee_budget_scale >= 0.0 {
            self.ai_committee_budget_scale = d.ai_committee_budget_scale.clamp(0.0, 1.0);
        }
        self.ai_committee_last_run_unix = d.ai_committee_last_run_unix;
        self.ai_committee_retry_after_unix = d.ai_committee_retry_after_unix;
        self.ai_committee_last_switch_unix = d.ai_committee_last_switch_unix;
        self.ai_committee_total_runs = d.ai_committee_total_runs;
        if d.ai_committee_total_cost_usd.is_finite() && d.ai_committee_total_cost_usd >= 0.0 {
            self.ai_committee_total_cost_usd = d.ai_committee_total_cost_usd;
        }
        self.ai_committee_last_error = d.ai_committee_last_error;
        self.ai_committee_last_error_unix = d.ai_committee_last_error_unix;
        self.ai_committee_latest_run = d.ai_committee_latest_run;
        self.ai_committee_recent_runs = d.ai_committee_recent_runs;
        self.ai_committee_local_outcomes = d.ai_committee_local_outcomes;
        self.ai_committee_pending_switch = d.ai_committee_pending_switch;
        Ok(true)
    }

    pub(super) fn save_to_disk(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = HlLiveDiskState {
            strategy_mode: self.strategy_mode.id().to_string(),
            symbol: self.symbol.clone(),
            leverage: self.leverage,
            budget_usd: self.budget_usd,
            preset_id: self.preset_id.clone(),
            grid_placement_mode: self.grid_placement.mode,
            ai_enabled: self.ai_enabled,
            ai_debate_enabled: self.ai_debate_enabled,
            grid_ai_settings: Some(self.grid_ai_settings.clone()),
            grid_lower_usd: self.grid_lower_usd,
            grid_upper_usd: self.grid_upper_usd,
            grid_out_of_range_since_unix: self.grid_out_of_range_since_unix,
            grid_count: self.grid_count,
            order_size: self.order_size,
            tracked_orders: self.tracked_orders.clone(),
            live_fills_count: self.live_fills_count,
            live_realized_pnl_usd: self.live_realized_pnl_usd,
            initial_equity_usd: self.initial_equity_usd,
            peak_equity_usd: self.peak_equity_usd,
            utc_day: self.utc_day,
            daily_orders_placed: self.daily_orders_placed,
            trend_peak_px: self.trend_peak_px,
            trend_last_exit_unix: self.trend_last_exit_unix,
            strategy_entry_unix: self.strategy_entry_unix,
            mm_bid_order: self.mm_bid_order.clone(),
            mm_ask_order: self.mm_ask_order.clone(),
            mn_last_rebal_unix: self.mn_last_rebal_unix,
            mn_basket_base_equity_usd: self.mn_basket_base_equity_usd,
            mn_basket_peak_pnl_pct: self.mn_basket_peak_pnl_pct,
            mn_locked_until_rebal_unix: self.mn_locked_until_rebal_unix,
            mn_target_longs: self.mn_target_longs.clone(),
            mn_target_shorts: self.mn_target_shorts.clone(),
            crash_shield_config: self.crash_shield_config.clone(),
            ws_enabled: self.ws_enabled,
            auto_regime_enabled: self.auto_regime_enabled,
            auto_regime_allow_mn: self.auto_regime_allow_mn,
            auto_regime_auto_grid_width: self.auto_regime_auto_grid_width,
            auto_regime_trend_directional_grid: self.auto_regime_trend_directional_grid,
            auto_regime_max_daily_switches: self.auto_regime_max_daily_switches,
            daily_auto_regime_switches: self.daily_auto_regime_switches,
            last_grid_width_switch_unix: self.last_grid_width_switch_unix,
            volatile_action: self.volatile_action,
            range_return_action: self.range_return_action,
            auto_entered_mn: self.auto_entered_mn,
            portfolio_config: self.portfolio_config.clone(),
            max_daily_orders_override: self.max_daily_orders_override,
            stop_loss_pct_override: self.stop_loss_pct_override,
            strategy_params: self.strategy_params.clone(),
            auto_best_config: self.auto_best_config.clone(),
            last_auto_best_switch_unix: self.last_auto_best_switch_unix,
            auto_best_switches: self.auto_best_switches,
            auto_predict_sub_mode: self.auto_predict_sub_mode.clone(),
            auto_predict_active_coin: self.auto_predict_active_coin.clone(),
            auto_predict_sl_pct: self.auto_predict_sl_pct,
            auto_predict_trail_pct: self.auto_predict_trail_pct,
            auto_predict_grid_center: self.auto_predict_grid_center,
            auto_predict_grid_half_pct: self.auto_predict_grid_half_pct,
            auto_predict_grid_start_equity_usd: self.auto_predict_grid_start_equity_usd,
            auto_predict_last_switch_unix: self.auto_predict_last_switch_unix,
            auto_predict_switches: self.auto_predict_switches,
            auto_predict_unwind_started_unix: self.auto_predict_unwind_started_unix,
            auto_predict_unwind_order_oid: self.auto_predict_unwind_order_oid,
            auto_predict_unwind_order_px: self.auto_predict_unwind_order_px,
            directional_grid_bias: self.directional_grid_bias,
            cash_carry_coin: self.cash_carry_coin.clone(),
            cash_carry_spot_base_token: self.cash_carry_spot_base_token.clone(),
            cash_carry_spot_qty: self.cash_carry_spot_qty,
            cash_carry_spot_entry_px: self.cash_carry_spot_entry_px,
            cash_carry_perp_entry_px: self.cash_carry_perp_entry_px,
            cash_carry_entry_unix: self.cash_carry_entry_unix,
            cash_carry_low_fr_since_unix: self.cash_carry_low_fr_since_unix,
            pending_cash_carry_spot_unwind: self.pending_cash_carry_spot_unwind.clone(),
            pair_trade_pending_reconcile: self.pair_trade_pending_reconcile.clone(),
            mn_vol_brake_enabled: self.mn_vol_brake_enabled,
            mn_maker_fills_count: self.mn_maker_fills_count,
            mn_ioc_fills_count: self.mn_ioc_fills_count,
            auto_resume_live: self.auto_resume_live,
            was_live: self.mode == HlExecutionMode::Live && !self.circuit_breaker_tripped,
            last_breaker_tripped: self.circuit_breaker_tripped,
            circuit_breaker_reason: self.circuit_breaker_reason.clone(),
            ai_committee_auto_execute: Some(self.ai_committee_auto_execute),
            ai_committee_settings_override: self.ai_committee_settings_override.clone(),
            ai_committee_sub_plan: self.ai_committee_sub_plan.clone(),
            ai_committee_budget_scale: self.ai_committee_budget_scale,
            ai_committee_last_run_unix: self.ai_committee_last_run_unix,
            ai_committee_retry_after_unix: self.ai_committee_retry_after_unix,
            ai_committee_last_switch_unix: self.ai_committee_last_switch_unix,
            ai_committee_daily_switches: self.ai_committee_daily_switches,
            ai_committee_total_runs: self.ai_committee_total_runs,
            ai_committee_total_cost_usd: self.ai_committee_total_cost_usd,
            ai_committee_last_error: self.ai_committee_last_error.clone(),
            ai_committee_last_error_unix: self.ai_committee_last_error_unix,
            ai_committee_latest_run: self.ai_committee_latest_run.clone(),
            ai_committee_recent_runs: self.ai_committee_recent_runs.clone(),
            ai_committee_local_outcomes: self.ai_committee_local_outcomes.clone(),
            ai_committee_pending_switch: self.ai_committee_pending_switch.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)?;
        let tmp = path.with_extension("json.tmp");
        let write_res = (|| -> Result<()> {
            use std::io::Write;
            let mut file = fs::File::create(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            if let Err(remove_err) = fs::remove_file(&tmp) {
                warn!(
                    path = %tmp.display(),
                    error = %remove_err,
                    "Failed cleaning up temporary state file after atomic save error"
                );
            }
            return Err(err);
        }
        Ok(())
    }
}

/// Returns `true` when an IOC order filled at least `min_fill_ratio` of requested size.
pub fn is_ioc_fill_complete(filled_sz: f64, requested_sz: f64, min_fill_ratio: f64) -> bool {
    requested_sz.is_finite()
        && requested_sz > 0.0
        && filled_sz.is_finite()
        && filled_sz >= requested_sz * min_fill_ratio
}

/// Re-baselines peak equity on live start only on clean initial starts (never after losses or while holding positions).
pub fn should_rebaseline_peak_on_start(
    initial_equity: Option<f64>,
    peak_equity: f64,
    current_equity: f64,
    has_open_positions: bool,
    live_fills_count: u64,
) -> bool {
    if initial_equity.is_none() || peak_equity <= 0.0 {
        return true;
    }
    !has_open_positions && live_fills_count == 0 && current_equity > 0.0 && peak_equity > current_equity * 1.20
}

pub fn should_auto_resume_live(
    auto_resume_live: bool,
    was_live: bool,
    breaker_tripped: bool,
) -> bool {
    auto_resume_live && was_live && !breaker_tripped
}

pub fn hl_preset_spec(id: &str) -> (f64, usize, &'static str) {
    match id {
        "grid_tight" => (4.0, 8, "攻め・狭め (±4% / 8本)"),
        "grid_wide" => (12.0, 10, "広め (±12% / 10本)"),
        _ => (7.0, 10, "標準 (±7% / 10本)"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingOrderDisposition {
    Filled,
    CancelledNotFilled,
    IndeterminateSyncFailed,
}

/// Classifies a tracked grid order missing from `openOrders` using `userFills` OID confirmation.
pub fn classify_missing_grid_order(
    oid: u64,
    filled_oids: Option<&HashSet<u64>>,
) -> MissingOrderDisposition {
    match filled_oids {
        None => MissingOrderDisposition::IndeterminateSyncFailed,
        Some(set) if set.contains(&oid) => MissingOrderDisposition::Filled,
        Some(_) => MissingOrderDisposition::CancelledNotFilled,
    }
}

/// A side is restored once it has an order and no eligible rung remains to be placed.
pub fn should_clear_shield_restore_flag(
    side_has_order: bool,
    missing_eligible_rungs: usize,
    restored_rungs: usize,
    hit_daily_limit: bool,
) -> bool {
    side_has_order && !hit_daily_limit && restored_rungs >= missing_eligible_rungs
}

/// Validates that every Hyperliquid grid rung (including the lowest buy rung at `-half_pct`)
/// satisfies Hyperliquid's >= $10 minimum notional and rounds cleanly to `sz_decimals`.
pub fn validate_hl_grid_feasibility(
    coin: &str,
    budget_usd: f64,
    leverage: u32,
    grid_count: usize,
    half_pct: f64,
    mark_px: f64,
    sz_decimals: u32,
) -> Result<f64> {
    if !mark_px.is_finite() || mark_px <= 0.0 {
        return Err(anyhow!("{coin} の価格をまだ取得できていません"));
    }
    let safe_lev = leverage.clamp(1, MAX_HL_LEVERAGE);
    let total_notional = budget_usd * (safe_lev as f64);
    let per_rung_usd = total_notional / (grid_count.max(2) as f64);
    if per_rung_usd < 10.5 {
        let min_budget = ((10.5 * grid_count as f64) / (safe_lev as f64)).ceil();
        return Err(anyhow!(
            "Hyperliquid は 1 注文あたり $10 以上必要です（現在 1本 ${per_rung_usd:.2}）。{}x / {}本なら証拠金 ${min_budget:.0} 以上（口座残高は10%余力含む）、または「FR金利獲得」モード（$10〜可）を選んでください。",
            safe_lev,
            grid_count
        ));
    }
    let scale = 10_f64.powi(sz_decimals as i32);
    let step_sz = 1.0 / scale;
    let lowest_px = mark_px * (1.0 - half_pct / 100.0);
    let mut sz = ((per_rung_usd / mark_px) * scale).floor() / scale;
    // Ensure even the lowest buy rung clears Hyperliquid's strict $10 minimum notional
    if sz * lowest_px < 10.10 {
        let bumped = sz + step_sz;
        if bumped * mark_px * (grid_count as f64) <= total_notional * 1.15 {
            sz = bumped;
        }
    }
    if sz * lowest_px < 10.05 {
        return Err(anyhow!(
            "{coin} の最安値買い注文が最小 $10 未満になるため、証拠金予算を少し上げるか銘柄を変更してください"
        ));
    }
    Ok(sz)
}

/// Selects the largest feasible grid rung count in `[10, 8, 6, 4]` capped by `target_rungs` that satisfies HL minimums.
pub fn select_feasible_hl_grid_rungs(
    coin: &str,
    budget_usd: f64,
    leverage: u32,
    target_rungs: usize,
    half_pct: f64,
    mark_px: f64,
    sz_decimals: u32,
) -> Option<(usize, f64)> {
    let cap = target_rungs.clamp(4, 10);
    for rungs in [10usize, 8, 6, 4] {
        if rungs > cap {
            continue;
        }
        if let Ok(sz) = validate_hl_grid_feasibility(
            coin,
            budget_usd,
            leverage,
            rungs,
            half_pct,
            mark_px,
            sz_decimals,
        ) {
            return Some((rungs, sz));
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
pub struct TrendSignal {
    pub high_20h: f64,
    pub low_20h: f64,
    pub ema_20: f64,
    pub entry_is_long: Option<bool>,
}

/// Evaluates a 20-hour Donchian channel breakout confirmed by completed-bar close, EMA-20, and ER12 >= 0.40.
pub fn evaluate_trend_breakout(candles: &[HlCandle], current_px: f64) -> Option<TrendSignal> {
    if candles.len() < 23 || !current_px.is_finite() || current_px <= 0.0 {
        return None;
    }
    // Exclude the currently forming last candle
    let completed = &candles[..candles.len() - 1];
    let last_idx = completed.len() - 1;
    let last_close = completed[last_idx].close;
    let window = &completed[completed.len() - 21..last_idx];
    let mut high_20h = f64::NEG_INFINITY;
    let mut low_20h = f64::INFINITY;
    for c in window {
        if c.high > high_20h {
            high_20h = c.high;
        }
        if c.low < low_20h {
            low_20h = c.low;
        }
    }
    let alpha = 2.0 / (20.0 + 1.0);
    let mut ema = completed[0].close;
    for c in &completed[1..] {
        ema = c.close * alpha + ema * (1.0 - alpha);
    }
    let er_start = completed.len() - 13;
    let mut path_12 = 0.0;
    for k in (er_start + 1)..completed.len() {
        path_12 += (completed[k].close - completed[k - 1].close).abs();
    }
    let net_12 = (last_close - completed[er_start].close).abs();
    let er_12 = if path_12 > 0.0 { net_12 / path_12 } else { 0.0 };

    let entry_is_long = if er_12 >= 0.40
        && last_close > high_20h
        && current_px > high_20h
        && current_px > ema * 1.002
    {
        Some(true)
    } else if er_12 >= 0.40
        && last_close < low_20h
        && current_px < low_20h
        && current_px < ema * 0.998
    {
        Some(false)
    } else {
        None
    };
    Some(TrendSignal {
        high_20h,
        low_20h,
        ema_20: ema,
        entry_is_long,
    })
}

pub const TREND_TRAIL_ACTIVATE_PROFIT_PCT: f64 = 1.5;
pub const TREND_BREAKEVEN_FEE_BUFFER_PCT: f64 = 0.10;
pub const AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS: u64 = 20 * 60;
pub const GRID_MAX_INVENTORY_EQUITY_MULT: f64 = 1.20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrendExitStatus {
    pub should_exit: bool,
    pub reason: &'static str,
    pub trail_activated: bool,
    pub trail_stop_px: Option<f64>,
    pub effective_sl_px: f64,
    pub activation_px: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftUnwindAction {
    CompleteNoPosition,
    ForceIocStopLoss,
    ForceIocTimeout,
    KeepMakerUnwind,
}

/// Decides whether an unwinding AutoPredict grid position can settle cleanly via Maker reduce-only
/// or requires immediate IOC closure due to SL breach or 20-minute timeout.
pub fn evaluate_soft_unwind_action(
    has_position: bool,
    sl_breached: bool,
    unwind_started_unix: u64,
    now_unix: u64,
    timeout_secs: u64,
) -> SoftUnwindAction {
    if !has_position {
        return SoftUnwindAction::CompleteNoPosition;
    }
    if sl_breached {
        return SoftUnwindAction::ForceIocStopLoss;
    }
    if unwind_started_unix > 0 && now_unix.saturating_sub(unwind_started_unix) >= timeout_secs {
        return SoftUnwindAction::ForceIocTimeout;
    }
    SoftUnwindAction::KeepMakerUnwind
}

/// Checks whether a grid position has reached the conservative inventory ceiling
/// (`min(85% of leveraged budget, 120% of account equity)`).
pub fn grid_inventory_caps_reached(
    pos_szi: f64,
    mid_px: f64,
    account_value_usd: f64,
    max_notional_usd: f64,
) -> (bool, bool) {
    if !pos_szi.is_finite() || !mid_px.is_finite() || mid_px <= 0.0 {
        return (false, false);
    }
    let pos_notional = pos_szi.abs() * mid_px;
    let lev_cap = if max_notional_usd.is_finite() && max_notional_usd > 0.0 {
        max_notional_usd * 0.85
    } else {
        f64::INFINITY
    };
    let equity_cap = if account_value_usd.is_finite() && account_value_usd > 0.0 {
        account_value_usd * GRID_MAX_INVENTORY_EQUITY_MULT
    } else {
        f64::INFINITY
    };
    let effective_cap = lev_cap.min(equity_cap);
    if !effective_cap.is_finite() {
        return (false, false);
    }
    (
        pos_szi > 0.0 && pos_notional >= effective_cap,
        pos_szi < 0.0 && pos_notional >= effective_cap,
    )
}

/// Evaluates trailing take-profit (armed only after +1.5% gain, lifting SL to breakeven ±0.10%) and hard stop-loss.
pub fn evaluate_trend_exit_status(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    trail_pct: f64,
    sl_pct: f64,
) -> TrendExitStatus {
    let tr = trail_pct / 100.0;
    let sl = sl_pct / 100.0;
    let act = TREND_TRAIL_ACTIVATE_PROFIT_PCT / 100.0;
    let fee_buf = TREND_BREAKEVEN_FEE_BUFFER_PCT / 100.0;
    if is_long {
        let hard_stop = entry_px * (1.0 - sl);
        let activation_px = entry_px * (1.0 + act);
        let peak_profit_pct = if entry_px > 0.0 && entry_px.is_finite() {
            ((peak_px - entry_px) / entry_px) * 100.0
        } else {
            0.0
        };
        if current_px <= hard_stop {
            return TrendExitStatus {
                should_exit: true,
                reason: "損切",
                trail_activated: false,
                trail_stop_px: None,
                effective_sl_px: hard_stop,
                activation_px,
            };
        }
        if peak_profit_pct < TREND_TRAIL_ACTIVATE_PROFIT_PCT {
            return TrendExitStatus {
                should_exit: false,
                reason: "",
                trail_activated: false,
                trail_stop_px: None,
                effective_sl_px: hard_stop,
                activation_px,
            };
        }
        let raw_trail = peak_px * (1.0 - tr);
        let breakeven_stop = entry_px * (1.0 + fee_buf);
        let effective_trail = raw_trail.max(breakeven_stop);
        let reason = if raw_trail > breakeven_stop {
            "トレーリング利確"
        } else {
            "建値撤退"
        };
        TrendExitStatus {
            should_exit: current_px <= effective_trail,
            reason: if current_px <= effective_trail {
                reason
            } else {
                ""
            },
            trail_activated: true,
            trail_stop_px: Some(effective_trail),
            effective_sl_px: breakeven_stop,
            activation_px,
        }
    } else {
        let hard_stop = entry_px * (1.0 + sl);
        let activation_px = entry_px * (1.0 - act);
        let peak_profit_pct = if entry_px > 0.0 && entry_px.is_finite() {
            ((entry_px - peak_px) / entry_px) * 100.0
        } else {
            0.0
        };
        if current_px >= hard_stop {
            return TrendExitStatus {
                should_exit: true,
                reason: "損切",
                trail_activated: false,
                trail_stop_px: None,
                effective_sl_px: hard_stop,
                activation_px,
            };
        }
        if peak_profit_pct < TREND_TRAIL_ACTIVATE_PROFIT_PCT {
            return TrendExitStatus {
                should_exit: false,
                reason: "",
                trail_activated: false,
                trail_stop_px: None,
                effective_sl_px: hard_stop,
                activation_px,
            };
        }
        let raw_trail = peak_px * (1.0 + tr);
        let breakeven_stop = entry_px * (1.0 - fee_buf);
        let effective_trail = raw_trail.min(breakeven_stop);
        let reason = if raw_trail < breakeven_stop {
            "トレーリング利確"
        } else {
            "建値撤退"
        };
        TrendExitStatus {
            should_exit: current_px >= effective_trail,
            reason: if current_px >= effective_trail {
                reason
            } else {
                ""
            },
            trail_activated: true,
            trail_stop_px: Some(effective_trail),
            effective_sl_px: breakeven_stop,
            activation_px,
        }
    }
}

/// Evaluates trailing take-profit (activated only after +1.5% gain with breakeven floor) and hard stop-loss.
#[allow(dead_code)]
pub fn check_trend_exit_with_pcts(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
    trail_pct: f64,
    sl_pct: f64,
) -> (bool, &'static str, f64, f64) {
    let st = evaluate_trend_exit_status(is_long, entry_px, peak_px, current_px, trail_pct, sl_pct);
    (
        st.should_exit,
        st.reason,
        st.trail_stop_px.unwrap_or(st.effective_sl_px),
        st.effective_sl_px,
    )
}

/// Evaluates trailing take-profit (3.0% from peak/trough) and hard stop-loss (2.5% from entry).
#[allow(dead_code)]
pub fn check_trend_exit(
    is_long: bool,
    entry_px: f64,
    peak_px: f64,
    current_px: f64,
) -> (bool, &'static str, f64, f64) {
    check_trend_exit_with_pcts(is_long, entry_px, peak_px, current_px, 3.0, 2.5)
}

pub const GRID_RECENTER_DWELL_SECS: u64 = 1800;

/// Computes geometric grid rung price `lo * (hi / lo)^(lvl_idx / grid_count)` so per-rung percentage profit
/// remains uniform across the entire price range.
pub fn hl_grid_level_price(lower: f64, upper: f64, grid_count: usize, lvl_idx: usize) -> f64 {
    let count = grid_count.max(1) as f64;
    if lower.is_finite() && upper.is_finite() && lower > 0.0 && upper > lower {
        lower * (upper / lower).powf((lvl_idx as f64) / count)
    } else {
        let step = (upper - lower) / count;
        lower + step * (lvl_idx as f64)
    }
}

pub fn build_hl_grid_levels(
    lower: f64,
    upper: f64,
    grid_count: usize,
    mid_px: f64,
) -> Vec<(usize, f64)> {
    let count = grid_count.max(1);
    let anchor = if lower.is_finite()
        && upper.is_finite()
        && mid_px.is_finite()
        && lower > 0.0
        && upper > lower
        && mid_px > 0.0
    {
        ((mid_px / lower).ln() / (upper / lower).ln() * (count as f64))
            .round()
            .clamp(0.0, count as f64) as usize
    } else {
        let step = (upper - lower) / count as f64;
        if step.abs() > 1e-12 {
            ((mid_px - lower) / step).round().clamp(0.0, count as f64) as usize
        } else {
            0
        }
    };
    (0..=count)
        .filter(|&lvl| lvl != anchor)
        .map(|lvl| (lvl, hl_grid_level_price(lower, upper, count, lvl)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridOrderSkew {
    pub inv_ratio: f64,
    pub adjusted_size: f64,
    pub price_mult: f64,
    pub is_adding: bool,
    pub is_reducing: bool,
}

/// Applies inventory-coupled asymmetric skew: shrinks inventory-adding order sizes (while respecting
/// Hyperliquid's $10 minimum notional floor) and tightens inventory-reducing take-profit prices toward `mid_px`.
#[allow(clippy::too_many_arguments)]
pub fn compute_grid_inventory_skew(
    pos_szi: f64,
    mid_px: f64,
    account_value_usd: f64,
    max_notional_usd: f64,
    is_buy: bool,
    order_px: f64,
    base_size: f64,
    sz_decimals: u32,
) -> GridOrderSkew {
    let is_adding = (pos_szi > 1e-8 && is_buy) || (pos_szi < -1e-8 && !is_buy);
    let is_reducing = (pos_szi > 1e-8 && !is_buy) || (pos_szi < -1e-8 && is_buy);

    let lev_cap = if max_notional_usd.is_finite() && max_notional_usd > 0.0 {
        max_notional_usd * 0.85
    } else {
        f64::INFINITY
    };
    let equity_cap = if account_value_usd.is_finite() && account_value_usd > 0.0 {
        account_value_usd * GRID_MAX_INVENTORY_EQUITY_MULT
    } else {
        f64::INFINITY
    };
    let effective_cap = lev_cap.min(equity_cap);
    let inv_ratio = if pos_szi.is_finite()
        && mid_px.is_finite()
        && mid_px > 0.0
        && effective_cap.is_finite()
        && effective_cap > 0.0
    {
        ((pos_szi * mid_px) / effective_cap).clamp(-1.0, 1.0)
    } else {
        0.0
    };

    if !base_size.is_finite() || base_size <= 0.0 {
        return GridOrderSkew {
            inv_ratio,
            adjusted_size: 0.0,
            price_mult: 1.0,
            is_adding,
            is_reducing,
        };
    }

    let abs_inv = inv_ratio.abs();
    let size_mult = if !is_adding || abs_inv < 0.30 {
        1.0
    } else if abs_inv < 0.50 {
        0.85
    } else if abs_inv < 0.75 {
        0.65
    } else {
        0.50
    };

    let scale = 10_f64.powi(sz_decimals as i32);
    let mut adjusted_size = if is_adding {
        ((base_size * size_mult) * scale).floor() / scale
    } else {
        base_size
    };

    if is_adding
        && size_mult < 1.0
        && order_px.is_finite()
        && order_px > 0.0
        && adjusted_size * order_px < 10.15
    {
        let min_valid_sz = ((10.15 / order_px) * scale).ceil() / scale;
        adjusted_size = if min_valid_sz <= base_size + 1e-12 {
            min_valid_sz.min(base_size)
        } else {
            base_size
        };
    }

    let tighten_pct = if !is_reducing || abs_inv < 0.30 {
        0.0
    } else if abs_inv < 0.50 {
        0.08
    } else if abs_inv < 0.75 {
        0.15
    } else {
        0.20
    };
    let price_mult = if is_reducing && !is_buy {
        1.0 - tighten_pct / 100.0
    } else if is_reducing && is_buy {
        1.0 + tighten_pct / 100.0
    } else {
        1.0
    };

    GridOrderSkew {
        inv_ratio,
        adjusted_size,
        price_mult,
        is_adding,
        is_reducing,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DynamicGridPlan {
    pub lower_usd: f64,
    pub upper_usd: f64,
    pub half_pct: f64,
    pub grid_count: usize,
    pub order_size: f64,
    pub fr_center_shift_pct: f64,
    pub atr_14_pct: Option<f64>,
    pub preset_name: &'static str,
}

/// Computes ATR-adapted range width, Funding-Rate center bias, equity-compounding rung count,
/// and validates every rung (down to the shifted lower bound) against Hyperliquid's $10 minimum.
#[allow(clippy::too_many_arguments)]
pub fn compute_dynamic_grid_plan(
    preset_id: &str,
    coin: &str,
    effective_budget_usd: f64,
    leverage: u32,
    anchor_px: f64,
    sz_decimals: u32,
    atr_14_pct: Option<f64>,
    funding_apr_pct: f64,
) -> Result<DynamicGridPlan> {
    if !anchor_px.is_finite() || anchor_px <= 0.0 {
        return Err(anyhow!("{coin} の価格をまだ取得できていません"));
    }

    let (base_half_pct, base_count, preset_name) = hl_preset_spec(preset_id);
    let is_major = coin.eq_ignore_ascii_case("BTC") || coin.eq_ignore_ascii_case("ETH");
    let valid_atr = atr_14_pct.filter(|v| v.is_finite() && *v > 0.05);

    let half_pct = if let Some(atr) = valid_atr {
        match preset_id {
            "grid_tight" => {
                if is_major {
                    (atr * 4.5).clamp(3.5, 5.5)
                } else {
                    (atr * 5.0).clamp(5.0, 9.0)
                }
            }
            "grid_wide" => (atr * 7.5).clamp(9.0, 15.0),
            _ => (atr * 5.0).clamp(4.0, 12.0),
        }
    } else if preset_id == "grid_tight" && !is_major {
        5.5
    } else {
        base_half_pct
    };

    let fr_center_shift_pct = if funding_apr_pct.is_finite() && funding_apr_pct.abs() >= 15.0 {
        let raw_shift = (0.6 + (funding_apr_pct.abs() - 15.0) * 0.03).min(2.0);
        raw_shift.min(half_pct * 0.25).copysign(funding_apr_pct)
    } else {
        0.0
    };

    let biased_center = anchor_px * (1.0 + fr_center_shift_pct / 100.0);
    let lower_usd = biased_center * (1.0 - half_pct / 100.0);
    let upper_usd = biased_center * (1.0 + half_pct / 100.0);
    let effective_lower_pct = (((anchor_px - lower_usd) / anchor_px) * 100.0).max(0.0);

    let target_step_pct = if preset_id == "grid_wide" { 1.6 } else { 1.0 };
    let mut raw_target = ((2.0 * half_pct) / target_step_pct).round() as usize;
    if raw_target % 2 == 1 {
        raw_target += 1;
    }
    let clamped_target = match preset_id {
        "grid_tight" => raw_target.clamp(8, 12),
        "grid_wide" => raw_target.clamp(10, 16),
        _ => raw_target.clamp(10, 14),
    };

    let safe_lev = leverage.clamp(1, MAX_HL_LEVERAGE);
    let total_notional = effective_budget_usd * (safe_lev as f64);
    let comfortable_rungs = ((total_notional / 18.0).floor() as usize / 2) * 2;
    let start_cand = clamped_target.min(comfortable_rungs.max(base_count));
    let start_even = if start_cand % 2 == 1 {
        start_cand.saturating_sub(1).max(6)
    } else {
        start_cand.max(6)
    };

    let mut cand = start_even;
    while cand >= 6 {
        if let Ok(order_size) = validate_hl_grid_feasibility(
            coin,
            effective_budget_usd,
            safe_lev,
            cand,
            effective_lower_pct,
            anchor_px,
            sz_decimals,
        ) {
            return Ok(DynamicGridPlan {
                lower_usd,
                upper_usd,
                half_pct,
                grid_count: cand,
                order_size,
                fr_center_shift_pct,
                atr_14_pct: valid_atr,
                preset_name,
            });
        }
        cand = cand.saturating_sub(2);
    }

    let order_size = validate_hl_grid_feasibility(
        coin,
        effective_budget_usd,
        safe_lev,
        base_count,
        effective_lower_pct,
        anchor_px,
        sz_decimals,
    )?;
    Ok(DynamicGridPlan {
        lower_usd,
        upper_usd,
        half_pct,
        grid_count: base_count,
        order_size,
        fr_center_shift_pct,
        atr_14_pct: valid_atr,
        preset_name,
    })
}

/// Tracks continuous out-of-range dwell time before permitting a grid recenter.
/// Returns `(next_since_unix, dwell_confirmed, state_changed)`.
pub fn update_grid_out_of_range_dwell(
    prev_since_unix: Option<u64>,
    is_out_of_range: bool,
    now_unix: u64,
    dwell_secs: u64,
) -> (Option<u64>, bool, bool) {
    if !is_out_of_range {
        (None, false, prev_since_unix.is_some())
    } else if let Some(since) = prev_since_unix {
        (Some(since), now_unix.saturating_sub(since) >= dwell_secs, false)
    } else {
        (Some(now_unix), dwell_secs == 0, true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsolidatedTpOrder {
    pub level_idx: usize,
    pub is_buy: bool,
    pub price_usd: f64,
    pub size: f64,
    pub reduce_only: bool,
}

/// When 2+ same-side grid orders fill in a single tick (skip-fill / gap move), consolidates their
/// take-profit into a single `reduce_only` order anchored strictly on the profitable side of `pos_entry_px`.
#[allow(clippy::too_many_arguments)]
pub fn plan_skip_fill_consolidated_tp(
    filled_were_buys: bool,
    filled_levels_and_sizes: &[(usize, f64)],
    lo: f64,
    hi: f64,
    grid_count: usize,
    mid_px: f64,
    pos_szi: f64,
    pos_entry_px: f64,
    sz_decimals: u32,
) -> Option<ConsolidatedTpOrder> {
    if filled_levels_and_sizes.len() < 2
        || !mid_px.is_finite()
        || mid_px <= 0.0
        || !pos_entry_px.is_finite()
        || pos_entry_px <= 0.0
        || grid_count < 2
    {
        return None;
    }

    let total_filled_sz: f64 = filled_levels_and_sizes
        .iter()
        .map(|(_, s)| if s.is_finite() { s.max(0.0) } else { 0.0 })
        .sum();
    let scale = 10_f64.powi(sz_decimals as i32);

    if filled_were_buys {
        if !pos_szi.is_finite() || pos_szi <= 1e-8 {
            return None;
        }
        let target_px = (pos_entry_px * 1.003).max(mid_px * 1.0015);
        let (chosen_lvl, chosen_px) = (1..=grid_count)
            .find_map(|lvl| {
                let px = hl_grid_level_price(lo, hi, grid_count, lvl);
                (px >= target_px).then_some((lvl, px))
            })
            .unwrap_or((grid_count, target_px));
        let sz = ((total_filled_sz.min(pos_szi)) * scale).floor() / scale;
        if sz <= 0.0 || sz * chosen_px < 10.10 {
            return None;
        }
        Some(ConsolidatedTpOrder {
            level_idx: chosen_lvl,
            is_buy: false,
            price_usd: chosen_px,
            size: sz,
            reduce_only: true,
        })
    } else {
        if !pos_szi.is_finite() || pos_szi >= -1e-8 {
            return None;
        }
        let target_px = (pos_entry_px * 0.997).min(mid_px * 0.9985);
        let (chosen_lvl, chosen_px) = (0..grid_count)
            .rev()
            .find_map(|lvl| {
                let px = hl_grid_level_price(lo, hi, grid_count, lvl);
                (px <= target_px).then_some((lvl, px))
            })
            .unwrap_or((0, target_px));
        let sz = ((total_filled_sz.min(pos_szi.abs())) * scale).floor() / scale;
        if sz <= 0.0 || sz * chosen_px < 10.10 {
            return None;
        }
        Some(ConsolidatedTpOrder {
            level_idx: chosen_lvl,
            is_buy: true,
            price_usd: chosen_px,
            size: sz,
            reduce_only: true,
        })
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

pub(super) fn derive_sim_state_path(live_state_path: &Path) -> PathBuf {
    match live_state_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("hyperliquid_sim_state.json"),
        _ => PathBuf::from("data/hl/hyperliquid_sim_state.json"),
    }
}

pub(super) fn current_utc_day() -> u64 {
    unix_now_secs() / 86_400
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_hyperliquid_10_usd_min_notional_per_grid_rung() {
        // $30 * 3x = $90 / 8 rungs = $11.25/rung >= $10.5 -> OK even at lowest -4% buy rung!
        let sz = validate_hl_grid_feasibility("SOL", 30.0, 3, 8, 4.0, 70.0, 2).unwrap();
        assert!((sz - 0.16).abs() < 1e-9);
        assert!(sz * (70.0 * 0.96) >= 10.10);

        // Edge case where floor at mark_px is $10.50 -> lowest -4% rung is $10.08 -> bumps by 0.01 SOL to clear $10.10
        let sz_edge = validate_hl_grid_feasibility("SOL", 30.0, 3, 8, 4.0, 105.0, 2).unwrap();
        assert!(sz_edge * (105.0 * 0.96) >= 10.10);

        // High leverage up to MAX_HL_LEVERAGE (40x) scales per-rung notional cleanly
        let sz_high = validate_hl_grid_feasibility("BTC", 30.0, 40, 8, 4.0, 60_000.0, 5).unwrap();
        assert!((sz_high - 0.0025).abs() < 1e-6);

        // $20 * 2x = $40 / 8 rungs = $5/rung < $10.5 -> Rejected cleanly with hint
        let err = validate_hl_grid_feasibility("SOL", 20.0, 2, 8, 4.0, 70.0, 2)
            .unwrap_err()
            .to_string();
        assert!(err.contains("$10"));
        assert!(err.contains("FR金利獲得"));
    }

    #[test]
    fn builds_strictly_increasing_hl_grid_levels() {
        let lvls = build_hl_grid_levels(67.2, 72.8, 8, 70.0);
        assert_eq!(lvls.len(), 8);
        assert!(!lvls.iter().any(|(i, _)| *i == 4));
        for w in lvls.windows(2) {
            assert!(w[1].1 > w[0].1);
        }
    }

    #[test]
    fn detects_trend_breakout_and_trailing_stop_cleanly() {
        let mut candles = Vec::new();
        for _ in 0..24 {
            candles.push(HlCandle {
                open_time_ms: 0,
                high: 72.0,
                low: 68.0,
                close: 70.0,
            });
        }
        // Inside channel -> no signal
        let s_none = evaluate_trend_breakout(&candles, 71.0).unwrap();
        assert_eq!(s_none.entry_is_long, None);
        // Intrabar wick-only poke (completed last_close == 70.0 still inside channel) -> suppressed
        let s_wick = evaluate_trend_breakout(&candles, 73.5).unwrap();
        assert_eq!(s_wick.entry_is_long, None);

        // Completed bar closes cleanly above 72.0 with high ER12 -> LONG
        let mut up_candles = candles.clone();
        let form = up_candles.pop().unwrap();
        up_candles.push(HlCandle {
            open_time_ms: 0,
            high: 73.0,
            low: 70.0,
            close: 72.8,
        });
        up_candles.push(form);
        let s_long = evaluate_trend_breakout(&up_candles, 73.1).unwrap();
        assert_eq!(s_long.entry_is_long, Some(true));

        // Completed bar closes cleanly below 68.0 with high ER12 -> SHORT
        let mut dn_candles = candles;
        let form_dn = dn_candles.pop().unwrap();
        dn_candles.push(HlCandle {
            open_time_ms: 0,
            high: 70.0,
            low: 67.0,
            close: 67.2,
        });
        dn_candles.push(form_dn);
        let s_short = evaluate_trend_breakout(&dn_candles, 66.9).unwrap();
        assert_eq!(s_short.entry_is_long, Some(false));

        // Long entered at 72.5, rallied to 80.0, pulled back to 77.5 (<= 77.6) -> trailing exit!
        let (exit_trail, reason_t, _, _) = check_trend_exit(true, 72.5, 80.0, 77.5);
        assert!(exit_trail);
        assert!(reason_t.contains("トレーリング"));
        // Long entered at 72.5, dropped to 70.5 (<= 70.6875) -> hard stop!
        let (exit_sl, reason_s, _, _) = check_trend_exit(true, 72.5, 72.5, 70.5);
        assert!(exit_sl);
        assert!(reason_s.contains("損切"));
    }

    #[test]
    fn auto_resume_live_guards_against_manual_stop_and_breaker() {
        assert!(should_auto_resume_live(true, true, false));
        assert!(!should_auto_resume_live(false, true, false));
        assert!(!should_auto_resume_live(true, false, false));
        assert!(!should_auto_resume_live(true, true, true));
    }

    #[test]
    fn pair_entry_outcome_classifies_both_none_and_single_leg_states() {
        assert_eq!(classify_pair_entry_outcome(true, true), PairEntryOutcome::BothFilled);
        assert_eq!(classify_pair_entry_outcome(false, false), PairEntryOutcome::NoneFilled);
        assert_eq!(classify_pair_entry_outcome(true, false), PairEntryOutcome::RollbackAltOnly);
        assert_eq!(classify_pair_entry_outcome(false, true), PairEntryOutcome::RollbackBtcOnly);
    }

    #[test]
    fn critical_error_streak_trips_breaker_at_configured_threshold() {
        assert!(!should_trip_critical_error_breaker(0, 3));
        assert!(!should_trip_critical_error_breaker(2, 3));
        assert!(should_trip_critical_error_breaker(3, 3));
        assert!(should_trip_critical_error_breaker(5, 3));
        assert!(!should_trip_critical_error_breaker(3, 0));
    }

    #[test]
    fn activates_breakeven_and_trailing_only_after_profit_threshold() {
        // Before +1.5% profit, trailing is disarmed (`trail_stop_px == None`) and only hard SL (-2.5%) applies
        let st_pre = evaluate_trend_exit_status(true, 100.0, 101.0, 100.0, 0.5, 2.5);
        assert!(!st_pre.should_exit);
        assert!(!st_pre.trail_activated);
        assert_eq!(st_pre.trail_stop_px, None);
        assert!((st_pre.effective_sl_px - 97.5).abs() < 1e-6);
        let (exit_pre, _, pre_trail_compat, pre_sl_compat) =
            check_trend_exit_with_pcts(true, 100.0, 101.0, 100.0, 0.5, 2.5);
        assert!(!exit_pre);
        assert!((pre_trail_compat - pre_sl_compat).abs() < 1e-6);

        // Once peak hits +1.8% (>= +1.5%), SL lifts to breakeven (+0.10%) and trailing arms
        let st_be = evaluate_trend_exit_status(true, 100.0, 101.8, 100.05, 3.2, 2.5);
        assert!(st_be.trail_activated);
        assert!((st_be.effective_sl_px - 100.1).abs() < 1e-6);
        assert!(st_be.should_exit);
        assert_eq!(st_be.reason, "建値撤退");
        let (exit_be, reason_be, stop_be, _) =
            check_trend_exit_with_pcts(true, 100.0, 101.8, 100.05, 3.2, 2.5);
        assert!(exit_be);
        assert_eq!(reason_be, "建値撤退");
        assert!((stop_be - 100.1).abs() < 1e-6);

        // Once peak reaches +6.0%, trailing stop (106 * 0.968 = 102.608 > 100.1) is binding
        let (exit_tr, reason_tr, stop_tr, be_sl) =
            check_trend_exit_with_pcts(true, 100.0, 106.0, 102.5, 3.2, 2.5);
        assert!(exit_tr);
        assert_eq!(reason_tr, "トレーリング利確");
        assert!((stop_tr - 102.608).abs() < 1e-6);
        assert!((be_sl - 100.1).abs() < 1e-6);

        // Short symmetry: pre-arm hides trail & keeps hard SL; peak down -2.0% arms breakeven floor at 99.9
        let st_short_pre = evaluate_trend_exit_status(false, 100.0, 99.0, 99.8, 3.2, 2.5);
        assert!(!st_short_pre.trail_activated);
        assert_eq!(st_short_pre.trail_stop_px, None);
        assert!((st_short_pre.effective_sl_px - 102.5).abs() < 1e-6);

        let (exit_short_be, reason_short_be, stop_short_be, short_be_sl) =
            check_trend_exit_with_pcts(false, 100.0, 98.0, 99.95, 3.2, 2.5);
        assert!(exit_short_be);
        assert_eq!(reason_short_be, "建値撤退");
        assert!((stop_short_be - 99.9).abs() < 1e-6);
        assert!((short_be_sl - 99.9).abs() < 1e-6);
    }

    #[test]
    fn soft_unwind_waits_20m_for_maker_then_forces_ioc_on_timeout_or_sl() {
        assert_eq!(
            evaluate_soft_unwind_action(false, false, 1_000, 1_500, AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS),
            SoftUnwindAction::CompleteNoPosition
        );
        assert_eq!(
            evaluate_soft_unwind_action(true, false, 1_000, 1_000 + 1_199, AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS),
            SoftUnwindAction::KeepMakerUnwind
        );
        assert_eq!(
            evaluate_soft_unwind_action(true, false, 1_000, 1_000 + 1_200, AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS),
            SoftUnwindAction::ForceIocTimeout
        );
        assert_eq!(
            evaluate_soft_unwind_action(true, true, 1_000, 1_015, AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS),
            SoftUnwindAction::ForceIocStopLoss
        );
    }

    #[test]
    fn enforces_grid_inventory_cap_at_1_2x_equity() {
        // Equity $164.48 -> 1.2x cap = $197.376; HYPE long ~$216 ($58.74 * 3.68) hits cap
        let (at_long, at_short) = grid_inventory_caps_reached(3.68, 58.74, 164.48, 296.0);
        assert!(at_long);
        assert!(!at_short);

        // Smaller long ($180 < $197.376) stays below cap
        let (at_long_ok, at_short_ok) = grid_inventory_caps_reached(3.0, 60.0, 164.48, 296.0);
        assert!(!at_long_ok);
        assert!(!at_short_ok);

        // Short > 1.2x equity hits short cap only
        let (at_long_s, at_short_s) = grid_inventory_caps_reached(-3.5, 60.0, 164.48, 296.0);
        assert!(!at_long_s);
        assert!(at_short_s);
    }

    #[test]
    fn supports_grid_wide_preset_spec_and_normalization() {
        assert_eq!(
            normalize_hl_preset_id("grid_wide", HlStrategyMode::Grid),
            "grid_wide"
        );
        assert_eq!(
            normalize_hl_preset_id("wide", HlStrategyMode::Grid),
            "grid_wide"
        );
        let (half_pct, count, label) = hl_preset_spec("grid_wide");
        assert!((half_pct - 12.0).abs() < 1e-9);
        assert_eq!(count, 10);
        assert!(label.contains("12%"));
    }

    #[test]
    fn classifies_missing_grid_orders_against_user_fills_safely() {
        let mut fills = HashSet::new();
        fills.insert(42);
        assert_eq!(
            classify_missing_grid_order(42, Some(&fills)),
            MissingOrderDisposition::Filled
        );
        assert_eq!(
            classify_missing_grid_order(99, Some(&fills)),
            MissingOrderDisposition::CancelledNotFilled
        );
        assert_eq!(
            classify_missing_grid_order(42, None),
            MissingOrderDisposition::IndeterminateSyncFailed
        );
    }

    #[test]
    fn clears_shield_restore_flag_only_when_all_missing_rungs_restored() {
        assert!(!should_clear_shield_restore_flag(false, 0, 0, false));
        assert!(!should_clear_shield_restore_flag(true, 4, 2, true));
        assert!(!should_clear_shield_restore_flag(true, 4, 3, false));
        assert!(should_clear_shield_restore_flag(true, 4, 4, false));
        assert!(should_clear_shield_restore_flag(true, 0, 0, false));
    }

    #[test]
    fn checks_ioc_partial_vs_complete_fill_threshold() {
        assert!(is_ioc_fill_complete(1.0, 1.0, 0.95));
        assert!(is_ioc_fill_complete(0.96, 1.0, 0.95));
        assert!(!is_ioc_fill_complete(0.50, 1.0, 0.95));
        assert!(!is_ioc_fill_complete(0.0, 1.0, 0.95));
        assert!(!is_ioc_fill_complete(1.0, 0.0, 0.95));
    }

    #[test]
    fn preserves_peak_equity_drawdown_baseline_after_losses_or_open_positions() {
        // Initial start -> baseline
        assert!(should_rebaseline_peak_on_start(None, 0.0, 200.0, false, 0));
        // Realized losses with prior fills -> preserve previous peak even below SL threshold
        assert!(!should_rebaseline_peak_on_start(Some(200.0), 210.0, 160.0, false, 5));
        // Holding an open position with unrealized loss -> preserve previous peak
        assert!(!should_rebaseline_peak_on_start(Some(200.0), 210.0, 160.0, true, 0));
        // Clean flat external withdrawal (>20% drop with 0 fills and 0 positions) -> safe to re-baseline
        assert!(should_rebaseline_peak_on_start(Some(200.0), 210.0, 150.0, false, 0));
    }

    #[test]
    fn persists_and_restores_circuit_breaker_state_atomically() {
        let dir = std::env::temp_dir().join(format!("hl_breaker_test_{}", unix_now_secs()));
        let _ = fs::create_dir_all(&dir);
        let state_path = dir.join("hl_state.json");

        let mut cfg = HlBotConfig::from_env().unwrap();
        cfg.live_state_path = state_path.clone();

        let mut mgr = HlLiveManager::initialize(Client::new(), &cfg).unwrap();
        mgr.circuit_breaker_tripped = true;
        mgr.circuit_breaker_reason = Some("テスト安全停止理由".to_string());
        mgr.save_to_disk(&state_path).unwrap();
        assert!(!state_path.with_extension("json.tmp").exists());

        let mut restored = HlLiveManager::initialize(Client::new(), &cfg).unwrap();
        restored.mode = HlExecutionMode::Live;
        assert!(restored.load_from_disk(&state_path).unwrap());
        assert!(restored.circuit_breaker_tripped);
        assert_eq!(
            restored.circuit_breaker_reason.as_deref(),
            Some("テスト安全停止理由")
        );
        assert_eq!(restored.mode, HlExecutionMode::DryRun);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disabling_ai_discards_running_work_and_preserves_the_grid_preference() {
        let dir = std::env::temp_dir().join(format!(
            "hl_ai_power_{}_{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut config = HlBotConfig::from_env().unwrap();
        config.live_state_path = dir.join("hl_state.json");
        config.gemini_api_key = None;
        config.database_url = None;
        let mut manager = HlLiveManager::initialize(Client::new(), &config).unwrap();
        assert!(manager.ai_enabled);
        manager.grid_placement.mode = GridPlacementMode::Ai;
        manager.ai_debate_job = Some(tokio::spawn(std::future::pending()));
        manager.ai_debate_job_id = 1;

        manager.set_ai_enabled(&config, false).unwrap();
        let snapshot = manager.build_telemetry(&config);
        assert!(!snapshot.ai_committee.enabled);
        assert!(!snapshot.ai_committee.debate_in_progress);
        assert_eq!(snapshot.ai_committee.next_debate_in_secs, None);
        let placement = serde_json::to_value(snapshot.grid_placement).unwrap();
        assert_eq!(placement["mode"], "ai");
        assert_eq!(placement["effective_mode"], "standard");
        let markets = HashMap::new();
        assert!(manager.trigger_ai_committee_debate(&config, &markets, true).await.unwrap_err().to_string().contains("OFF"));
        assert!(manager.update_grid_placement(&config, GridPlacementMode::Ai).unwrap_err().contains("ON"));

        let restored = HlLiveManager::initialize(Client::new(), &config).unwrap();
        assert!(!restored.ai_enabled);
        assert_eq!(restored.grid_placement.mode, GridPlacementMode::Ai);

        manager.set_ai_enabled(&config, true).unwrap();
        manager.ai_debate_job_id = 2;
        manager.ai_debate_job = Some(tokio::spawn(std::future::pending()));
        manager.apply_ai_committee_outcome(&config, &markets, 1, crate::ai_committee::AiCommitteeRunOutcome::Failed {
            at_unix: 100,
            message: "stale job".to_string(),
            is_rate_limited: false,
            is_transient_server_error: false,
        }).await;
        assert!(manager.ai_debate_job.is_some());
        assert!(manager.ai_committee_last_error.is_none());
        manager.set_ai_enabled(&config, false).unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn debate_pause_leaves_placement_ai_running_and_persists_independent_settings() {
        use crate::{ai_activity::AiEventKind, ai_committee::AiThinkingLevel};

        let dir = std::env::temp_dir().join(format!(
            "hl_ai_preferences_{}_{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut config = HlBotConfig::from_env().unwrap();
        config.live_state_path = dir.join("hl_state.json");
        config.gemini_api_key = None;
        config.database_url = None;
        let mut manager = HlLiveManager::initialize(Client::new(), &config).unwrap();
        let mut old_debate_settings = config.ai_committee_settings.clone();
        old_debate_settings.models.judge = "gemini-legacy-judge".to_string();
        manager.ai_committee_settings_override = Some(old_debate_settings);
        manager.grid_placement.mode = GridPlacementMode::Ai;
        manager.save_to_disk(&config.live_state_path).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&config.live_state_path).unwrap()).unwrap();
        let legacy_fields = legacy.as_object_mut().unwrap();
        legacy_fields.remove("ai_debate_enabled");
        legacy_fields.remove("grid_ai_settings");
        fs::write(&config.live_state_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let mut manager = HlLiveManager::initialize(Client::new(), &config).unwrap();
        assert!(manager.ai_debate_enabled);
        assert_eq!(manager.grid_ai_settings.model, "gemini-legacy-judge");
        let placement_log = manager.ai_activity.begin(AiFeature::Placement, "range request");
        let debate_log = manager.ai_activity.begin(AiFeature::Debate, "debate request");
        manager.ai_debate_job = Some(tokio::spawn(std::future::pending()));
        let advice = serde_json::from_value(serde_json::json!({"buy_width_multiplier":0.85,"sell_width_multiplier":1.1})).unwrap();
        manager.grid_placement.receive_test_advice("SOL", 100.0, advice);

        manager.apply_ai_preference(&config, HlAiPreference::DebateEnabled(false)).unwrap();
        assert!(manager.ai_enabled);
        assert!(manager.ai_debate_job.is_none());
        assert!(manager.grid_placement.advice("SOL", 100.0, unix_now_secs()).is_some());
        assert!(manager.trigger_ai_committee_debate(&config, &HashMap::new(), true).await.unwrap_err().to_string().contains("AI議論がOFF"));
        debate_log.record("Judge", AiEventKind::Result, "late result");
        placement_log.record("Placement", AiEventKind::Result, "range still running");
        let status = serde_json::to_value(manager.build_telemetry(&config)).unwrap();
        assert_eq!(status["ai_activity"][0]["status"], "stopped");
        assert!(!status["ai_activity"][0].to_string().contains("late result"));
        assert_eq!(status["ai_activity"][1]["status"], "running");
        assert!(status["ai_activity"][1].to_string().contains("range still running"));
        assert_eq!(status["grid_placement"]["effective_mode"], "ai");

        manager.apply_ai_preference(&config, HlAiPreference::PlacementSettings(GridAiSettings {
            model: "models/gemini-grid-mock".to_string(),
            thinking: AiThinkingLevel::Low,
        })).unwrap();
        assert!(manager.grid_placement.advice("SOL", 100.0, unix_now_secs()).is_none());
        let restored = HlLiveManager::initialize(Client::new(), &config).unwrap();
        assert!(!restored.ai_debate_enabled);
        assert!(restored.ai_enabled);
        assert_eq!(restored.grid_ai_settings.model, "gemini-grid-mock");
        assert_eq!(restored.grid_ai_settings.thinking, AiThinkingLevel::Low);
        assert_eq!(restored.ai_committee_settings(&config).models.judge, "gemini-legacy-judge");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ai_committee_settings_survive_restart_and_failed_updates() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("hl_ai_settings_{}_{unique}", std::process::id()));
        let mut config = HlBotConfig::from_env().unwrap();
        config.live_state_path = dir.join("hl_state.json");
        config.gemini_api_key = None;
        config.database_url = None;
        config.ai_committee_auto_execute = false;

        let mut manager = HlLiveManager::initialize(Client::new(), &config).unwrap();
        let markets = HashMap::new();
        let mut settings = config.ai_committee_settings.clone();
        settings.models.analyst = "  models/gemini-test-analyst  ".to_string();
        settings.models.fallback = None;
        settings.thinking = crate::ai_committee::AiCommitteeThinking {
            analyst: crate::ai_committee::AiThinkingLevel::Low,
            bull: crate::ai_committee::AiThinkingLevel::Medium,
            bear: crate::ai_committee::AiThinkingLevel::High,
            judge: crate::ai_committee::AiThinkingLevel::Xhigh,
        };
        let expected_thinking = settings.thinking;
        settings.debate_interval_secs = 900;
        let saved = manager
            .handle_control_command(
                &config,
                &markets,
                HlControlAction::UpdateAiCommittee {
                    auto_execute: Some(true),
                    settings: Some(settings),
                    reset_settings: false,
                },
            )
            .await
            .unwrap()
            .ai_committee;
        assert!(saved.auto_execute && saved.settings_overridden);
        assert_eq!(saved.models.analyst, "gemini-test-analyst");
        assert_eq!(saved.models.fallback, None);
        assert_eq!(saved.thinking, expected_thinking);
        assert_eq!(saved.debate_interval_secs, 900);

        let mut restored = HlLiveManager::initialize(Client::new(), &config).unwrap();
        let after_restart = restored.build_telemetry(&config).ai_committee;
        assert!(after_restart.auto_execute && after_restart.settings_overridden);
        assert_eq!(after_restart.models, saved.models);
        assert_eq!(after_restart.thinking, saved.thinking);
        assert_eq!(after_restart.debate_interval_secs, 900);

        let mut invalid = restored.ai_committee_settings(&config).clone();
        invalid.debate_interval_secs = 299;
        assert!(restored
            .handle_control_command(
                &config,
                &markets,
                HlControlAction::UpdateAiCommittee {
                    auto_execute: Some(false),
                    settings: Some(invalid),
                    reset_settings: false,
                },
            )
            .await
            .is_err());

        let mut unwritable = config.clone();
        unwritable.live_state_path = config.live_state_path.join("state.json");
        assert!(restored
            .handle_control_command(
                &unwritable,
                &markets,
                HlControlAction::UpdateAiCommittee {
                    auto_execute: Some(false),
                    settings: None,
                    reset_settings: true,
                },
            )
            .await
            .is_err());
        let after_failure = restored.build_telemetry(&config).ai_committee;
        assert!(after_failure.auto_execute && after_failure.settings_overridden);
        assert_eq!(after_failure.models, saved.models);
        assert_eq!(after_failure.thinking, saved.thinking);
        assert_eq!(after_failure.debate_interval_secs, 900);

        // Legacy persisted state JSON where `thinking` is absent inside `ai_committee_settings_override`
        let raw_json = fs::read_to_string(&config.live_state_path).unwrap();
        let mut raw_val: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
        raw_val
            .get_mut("ai_committee_settings_override")
            .and_then(|v| v.as_object_mut())
            .unwrap()
            .remove("thinking");
        fs::write(
            &config.live_state_path,
            serde_json::to_string_pretty(&raw_val).unwrap(),
        )
        .unwrap();
        let legacy_override = HlLiveManager::initialize(Client::new(), &config)
            .unwrap()
            .build_telemetry(&config)
            .ai_committee;
        assert!(legacy_override.settings_overridden);
        assert_eq!(
            legacy_override.thinking,
            crate::ai_committee::AiCommitteeThinking::default()
        );

        let reset = restored
            .handle_control_command(
                &config,
                &markets,
                HlControlAction::UpdateAiCommittee {
                    auto_execute: None,
                    settings: None,
                    reset_settings: true,
                },
            )
            .await
            .unwrap()
            .ai_committee;
        assert!(reset.auto_execute && !reset.settings_overridden);
        assert_eq!(reset.models, config.ai_committee_settings.models);
        assert_eq!(reset.thinking, config.ai_committee_settings.thinking);
        assert_eq!(reset.debate_interval_secs, config.ai_committee_settings.debate_interval_secs);

        let after_reset = HlLiveManager::initialize(Client::new(), &config).unwrap()
            .build_telemetry(&config)
            .ai_committee;
        assert!(after_reset.auto_execute && !after_reset.settings_overridden);
        fs::remove_file(&config.live_state_path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn builds_uniform_percentage_geometric_grid_levels() {
        let lo: f64 = 88.0;
        let hi: f64 = 112.0;
        let count = 10usize;
        let expected_ratio = (hi / lo).powf(1.0 / (count as f64));
        for i in 0..count {
            let p0 = hl_grid_level_price(lo, hi, count, i);
            let p1 = hl_grid_level_price(lo, hi, count, i + 1);
            assert!(((p1 / p0) - expected_ratio).abs() < 1e-12);
        }
        let lvls = build_hl_grid_levels(lo, hi, count, 100.0);
        assert_eq!(lvls.len(), count);
        assert!(lvls.windows(2).all(|w| w[0].1 < w[1].1));
        assert!(!lvls.iter().any(|&(idx, _)| idx == 5));
    }

    #[test]
    fn applies_inventory_asymmetric_skew_with_hl_10_usd_floor() {
        // Neutral inventory: unchanged size and price
        let neutral = compute_grid_inventory_skew(0.0, 40.0, 163.0, 300.0, true, 38.0, 0.50, 2);
        assert!((neutral.inv_ratio - 0.0).abs() < 1e-9);
        assert!((neutral.adjusted_size - 0.50).abs() < 1e-9);
        assert!((neutral.price_mult - 1.0).abs() < 1e-9);
        assert!(!neutral.is_adding && !neutral.is_reducing);

        // Long inventory ~61% (effective_cap = min(300*0.85, 163*1.2) = 195.6; pos = 120.0)
        let add_buy = compute_grid_inventory_skew(3.0, 40.0, 163.0, 300.0, true, 38.0, 1.00, 2);
        assert!(add_buy.is_adding);
        assert!((add_buy.adjusted_size - 0.65).abs() < 1e-9);
        assert!((add_buy.price_mult - 1.0).abs() < 1e-9);

        let tp_sell = compute_grid_inventory_skew(3.0, 40.0, 163.0, 300.0, false, 42.0, 1.00, 2);
        assert!(tp_sell.is_reducing);
        assert!((tp_sell.adjusted_size - 1.00).abs() < 1e-9);
        assert!((tp_sell.price_mult - 0.9985).abs() < 1e-12);

        // Short inventory > 75% (pos = -160.0 / 195.6 = -0.818)
        let add_sell = compute_grid_inventory_skew(-4.0, 40.0, 163.0, 300.0, false, 42.0, 1.00, 2);
        assert!(add_sell.is_adding);
        assert!((add_sell.adjusted_size - 0.50).abs() < 1e-9);

        let tp_buy = compute_grid_inventory_skew(-4.0, 40.0, 163.0, 300.0, true, 38.0, 1.00, 2);
        assert!(tp_buy.is_reducing);
        assert!((tp_buy.price_mult - 1.0020).abs() < 1e-12);

        // Min $10 notional floor clamp: 0.35 * 0.65 = 0.22 ($8.36 < $10.15) -> clamps up to 0.27 ($10.26)
        let floored = compute_grid_inventory_skew(3.0, 40.0, 163.0, 300.0, true, 38.0, 0.35, 2);
        assert!((floored.adjusted_size - 0.27).abs() < 1e-9);
        assert!(floored.adjusted_size * 38.0 >= 10.15);
        assert!(floored.adjusted_size < 0.35);
    }

    #[test]
    fn computes_dynamic_atr_fr_and_compounding_grid_plan() {
        // High ATR widens grid_std, low ATR BTC stays tight
        let high_atr = compute_dynamic_grid_plan("grid_std", "HYPE", 170.0, 2, 40.0, 2, Some(2.0), 0.0).unwrap();
        assert!((high_atr.half_pct - 10.0).abs() < 1e-9);
        let btc_low = compute_dynamic_grid_plan("grid_std", "BTC", 170.0, 2, 95_000.0, 5, Some(0.8), 0.0).unwrap();
        assert!((btc_low.half_pct - 4.0).abs() < 1e-9);

        // grid_tight stays narrow on BTC and widens automatically on alts
        let btc_tight = compute_dynamic_grid_plan("grid_tight", "BTC", 170.0, 2, 95_000.0, 5, Some(0.8), 0.0).unwrap();
        assert!((btc_tight.half_pct - 3.6).abs() < 1e-9);
        let alt_tight = compute_dynamic_grid_plan("grid_tight", "HYPE", 170.0, 2, 40.0, 2, Some(0.9), 0.0).unwrap();
        assert!(alt_tight.half_pct >= 5.0);

        // FR bias shifts center up on high positive APR (more sells) and down on negative APR (more buys)
        let fr_pos = compute_dynamic_grid_plan("grid_std", "HYPE", 170.0, 2, 40.0, 2, Some(1.4), 30.0).unwrap();
        assert!(fr_pos.fr_center_shift_pct > 0.0);
        let lvls_pos = build_hl_grid_levels(fr_pos.lower_usd, fr_pos.upper_usd, fr_pos.grid_count, 40.0);
        let buys_pos = lvls_pos.iter().filter(|&&(_, p)| p < 40.0 * 0.999).count();
        let sells_pos = lvls_pos.iter().filter(|&&(_, p)| p > 40.0 * 1.001).count();
        assert!(sells_pos > buys_pos);

        let fr_neg = compute_dynamic_grid_plan("grid_std", "XRP", 170.0, 2, 2.5, 1, Some(1.4), -30.0).unwrap();
        assert!(fr_neg.fr_center_shift_pct < 0.0);
        let lvls_neg = build_hl_grid_levels(fr_neg.lower_usd, fr_neg.upper_usd, fr_neg.grid_count, 2.5);
        let buys_neg = lvls_neg.iter().filter(|&&(_, p)| p < 2.5 * 0.999).count();
        let sells_neg = lvls_neg.iter().filter(|&&(_, p)| p > 2.5 * 1.001).count();
        assert!(buys_neg > sells_neg);
        assert!(fr_neg.order_size * fr_neg.lower_usd >= 10.05);

        // Equity compounding scales rung count up: 10 -> 12 -> 14
        let p100 = compute_dynamic_grid_plan("grid_std", "HYPE", 100.0, 2, 40.0, 2, Some(1.4), 0.0).unwrap();
        let p125 = compute_dynamic_grid_plan("grid_std", "HYPE", 125.0, 2, 40.0, 2, Some(1.4), 0.0).unwrap();
        let p170 = compute_dynamic_grid_plan("grid_std", "HYPE", 170.0, 2, 40.0, 2, Some(1.4), 0.0).unwrap();
        assert_eq!(p100.grid_count, 10);
        assert_eq!(p125.grid_count, 12);
        assert_eq!(p170.grid_count, 14);
    }

    #[test]
    fn requires_continuous_dwell_before_recenter_and_resets_on_reentry() {
        // Breakout starts timer
        let (since, ready, changed) =
            update_grid_out_of_range_dwell(None, true, 1_000, GRID_RECENTER_DWELL_SECS);
        assert_eq!(since, Some(1_000));
        assert!(!ready);
        assert!(changed);

        // 1 second short of 30m: not ready yet
        let (since2, ready2, changed2) =
            update_grid_out_of_range_dwell(since, true, 2_799, GRID_RECENTER_DWELL_SECS);
        assert_eq!(since2, Some(1_000));
        assert!(!ready2);
        assert!(!changed2);

        // Price returns inside range: clears timer
        let (since3, ready3, changed3) =
            update_grid_out_of_range_dwell(since2, false, 2_800, GRID_RECENTER_DWELL_SECS);
        assert_eq!(since3, None);
        assert!(!ready3);
        assert!(changed3);

        // Fresh breakout must dwell full 1800s
        let (since4, _, _) =
            update_grid_out_of_range_dwell(since3, true, 3_000, GRID_RECENTER_DWELL_SECS);
        assert_eq!(since4, Some(3_000));
        let (since5, ready5, changed5) =
            update_grid_out_of_range_dwell(since4, true, 4_800, GRID_RECENTER_DWELL_SECS);
        assert_eq!(since5, Some(3_000));
        assert!(ready5);
        assert!(!changed5);
    }

    #[test]
    fn consolidates_skip_fill_tp_profitably_above_entry_px() {
        // Single fill never consolidates
        assert!(plan_skip_fill_consolidated_tp(
            true,
            &[(2, 0.5)],
            35.0,
            45.0,
            10,
            37.8,
            0.5,
            37.5,
            2
        )
        .is_none());

        // 2 buys filled -> single reduce_only sell strictly above entry_px * 1.003 and mid * 1.0015
        let tp_long = plan_skip_fill_consolidated_tp(
            true,
            &[(2, 0.5), (3, 0.5)],
            35.0,
            45.0,
            10,
            37.8,
            1.2,
            40.5,
            2,
        )
        .unwrap();
        assert!(!tp_long.is_buy);
        assert!(tp_long.reduce_only);
        assert!((tp_long.size - 1.0).abs() < 1e-9);
        assert!(tp_long.price_usd >= 40.5 * 1.003);
        assert!(tp_long.price_usd >= 37.8 * 1.0015);

        // 2 sells filled -> single reduce_only buy capped by abs(pos_szi) and below entry_px * 0.997
        let tp_short = plan_skip_fill_consolidated_tp(
            false,
            &[(7, 0.4), (8, 0.4)],
            35.0,
            45.0,
            10,
            41.2,
            -0.6,
            39.0,
            2,
        )
        .unwrap();
        assert!(tp_short.is_buy);
        assert!(tp_short.reduce_only);
        assert!((tp_short.size - 0.6).abs() < 1e-9);
        assert!(tp_short.price_usd <= 39.0 * 0.997);
        assert!(tp_short.price_usd <= 41.2 * 0.9985);
    }

    #[test]
    fn persists_grid_out_of_range_since_unix_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hl_dwell_test_{}", unix_now_secs()));
        let _ = fs::create_dir_all(&dir);
        let state_path = dir.join("hl_state.json");

        let mut cfg = HlBotConfig::from_env().unwrap();
        cfg.live_state_path = state_path.clone();

        let mut mgr = HlLiveManager::initialize(Client::new(), &cfg).unwrap();
        mgr.grid_out_of_range_since_unix = Some(1_765_000_000);
        mgr.auto_regime_auto_grid_width = true;
        mgr.auto_regime_trend_directional_grid = true;
        mgr.auto_regime_max_daily_switches = 3;
        mgr.daily_auto_regime_switches = 1;
        mgr.auto_predict_unwind_started_unix = 1_765_000_123;
        mgr.auto_predict_grid_half_pct = 12.0;
        mgr.ai_committee_auto_execute = true;
        mgr.ai_committee_sub_plan = "grid_wide".to_string();
        mgr.ai_committee_budget_scale = 0.5;
        mgr.ai_committee_total_runs = 4;
        mgr.ai_committee_retry_after_unix = 1_765_000_999;
        mgr.ai_committee_total_cost_usd = 0.0025;
        mgr.save_to_disk(&state_path).unwrap();

        let mut restored = HlLiveManager::initialize(Client::new(), &cfg).unwrap();
        assert!(restored.load_from_disk(&state_path).unwrap());
        assert_eq!(restored.grid_out_of_range_since_unix, Some(1_765_000_000));
        assert!(restored.auto_regime_auto_grid_width);
        assert!(restored.auto_regime_trend_directional_grid);
        assert_eq!(restored.auto_regime_max_daily_switches, 3);
        assert_eq!(restored.daily_auto_regime_switches, 1);
        assert_eq!(restored.auto_predict_unwind_started_unix, 1_765_000_123);
        assert!((restored.auto_predict_grid_half_pct - 12.0).abs() < 1e-9);
        assert!(restored.ai_committee_auto_execute);
        assert_eq!(restored.ai_committee_sub_plan, "grid_wide");
        assert!((restored.ai_committee_budget_scale - 0.5).abs() < 1e-9);
        assert_eq!(restored.ai_committee_total_runs, 4);
        assert_eq!(restored.ai_committee_retry_after_unix, 1_765_000_999);

        // Legacy state file without newly added top-level or nested fields loads cleanly with defaults
        let raw = fs::read_to_string(&state_path).unwrap();
        let mut val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let obj = val.as_object_mut().unwrap();
        for key in [
            "grid_out_of_range_since_unix",
            "auto_regime_auto_grid_width",
            "auto_regime_trend_directional_grid",
            "auto_regime_max_daily_switches",
            "daily_auto_regime_switches",
            "last_grid_width_switch_unix",
            "auto_predict_unwind_started_unix",
            "auto_predict_unwind_order_oid",
            "auto_predict_unwind_order_px",
            "auto_predict_grid_half_pct",
            "ai_committee_auto_execute",
            "ai_committee_settings_override",
            "ai_committee_sub_plan",
            "ai_committee_budget_scale",
            "ai_committee_last_run_unix",
            "ai_committee_retry_after_unix",
            "ai_committee_last_switch_unix",
            "ai_committee_daily_switches",
            "ai_committee_total_runs",
            "ai_committee_total_cost_usd",
            "ai_committee_last_error",
            "ai_committee_last_error_unix",
            "ai_committee_latest_run",
            "ai_committee_recent_runs",
            "ai_committee_local_outcomes",
            "ai_committee_pending_switch",
        ] {
            obj.remove(key);
        }
        if let Some(sp) = obj.get_mut("strategy_params").and_then(|v| v.as_object_mut()) {
            sp.remove("auto_predict_allow_directional_grid");
        }
        if let Some(ab) = obj.get_mut("auto_best_config").and_then(|v| v.as_object_mut()) {
            ab.remove("allowed_strategies");
        }
        fs::write(&state_path, serde_json::to_string_pretty(&val).unwrap()).unwrap();

        let mut legacy = HlLiveManager::initialize(Client::new(), &cfg).unwrap();
        assert!(legacy.load_from_disk(&state_path).unwrap());
        assert_eq!(legacy.grid_out_of_range_since_unix, None);
        assert!(!legacy.auto_regime_auto_grid_width);
        assert!(!legacy.auto_regime_trend_directional_grid);
        assert_eq!(legacy.auto_regime_max_daily_switches, 2);
        assert_eq!(legacy.daily_auto_regime_switches, 0);
        assert!((legacy.auto_predict_grid_half_pct - 0.0).abs() < 1e-9);
        assert!(legacy.strategy_params.auto_predict_allow_directional_grid);
        assert!(!legacy.auto_best_config.allowed_strategies.is_empty());
        assert_eq!(legacy.ai_committee_sub_plan, "cash_wait");
        assert_eq!(legacy.ai_committee_settings(&cfg), &cfg.ai_committee_settings);
        assert!((legacy.ai_committee_budget_scale - 1.0).abs() < 1e-9);
        assert_eq!(legacy.ai_committee_total_runs, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_feasible_hl_grid_rungs_falls_back_from_10_to_4_for_small_budgets() {
        assert_eq!(
            select_feasible_hl_grid_rungs("SOL", 60.0, 2, 10, 7.0, 100.0, 2).map(|(r, _)| r),
            Some(10)
        );
        assert_eq!(
            select_feasible_hl_grid_rungs("SOL", 60.0, 2, 8, 4.0, 100.0, 2).map(|(r, _)| r),
            Some(8)
        );
        assert_eq!(
            select_feasible_hl_grid_rungs("SOL", 45.0, 2, 10, 7.0, 100.0, 2).map(|(r, _)| r),
            Some(8)
        );
        assert_eq!(
            select_feasible_hl_grid_rungs("SOL", 35.0, 2, 10, 12.0, 100.0, 2).map(|(r, _)| r),
            Some(6)
        );
        assert_eq!(
            select_feasible_hl_grid_rungs("SOL", 25.0, 2, 10, 12.0, 100.0, 2).map(|(r, _)| r),
            Some(4)
        );
        assert!(select_feasible_hl_grid_rungs("SOL", 15.0, 2, 10, 12.0, 100.0, 2).is_none());
    }

    #[test]
    fn next_ai_debate_due_unix_prioritizes_transient_retry_then_resumes_interval() {
        assert_eq!(next_ai_debate_due_unix(0, 0, 14_400), None);
        assert_eq!(next_ai_debate_due_unix(1_000, 0, 14_400), Some(15_400));
        assert_eq!(next_ai_debate_due_unix(1_000, 1_900, 14_400), Some(1_900));
    }
}
