use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairEntryOutcome {
    BothFilled,
    NoneFilled,
    RollbackAltOnly,
    RollbackBtcOnly,
}

pub fn classify_pair_entry_outcome(alt_filled: bool, btc_filled: bool) -> PairEntryOutcome {
    match (alt_filled, btc_filled) {
        (true, true) => PairEntryOutcome::BothFilled,
        (false, false) => PairEntryOutcome::NoneFilled,
        (true, false) => PairEntryOutcome::RollbackAltOnly,
        (false, true) => PairEntryOutcome::RollbackBtcOnly,
    }
}

impl HlLiveManager {
    pub(super) async fn start_live_strategy(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        self.sync_account().await?;

        if self.last_account.account_value_usd < 10.0 {
            return Err(anyhow!(
                "Hyperliquid 口座残高不足です（現在 ${:.2} < 最小 $10.00）。Arbitrum 等から USDC を入金してください。",
                self.last_account.account_value_usd
            ));
        }

        let equity = self.last_account.account_value_usd;
        if should_rebaseline_peak_on_start(
            self.initial_equity_usd,
            self.peak_equity_usd,
            equity,
            !self.last_account.positions.is_empty(),
            self.live_fills_count,
        ) {
            self.initial_equity_usd = Some(equity);
            self.peak_equity_usd = equity;
        } else if equity > self.peak_equity_usd {
            self.peak_equity_usd = equity;
        }

        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        if self.strategy_mode == HlStrategyMode::AutoPredict {
            let effective_budget = self.budget_usd.min(equity * 0.90);
            if effective_budget < 12.0 {
                return Err(anyhow!(
                    "運用予算が不足しています（実質証拠金 ${effective_budget:.1} < $12）"
                ));
            }
            for &coin in MONITORED_HL_COINS {
                self.ensure_coin_candles(coin, 200, 360).await?;
            }
            self.cancel_all_open_orders(markets).await?;
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.grid_out_of_range_since_unix = None;
            self.tracked_orders.clear();
            self.trend_peak_px = 0.0;
            self.auto_predict_sub_mode = "cash".to_string();
            self.auto_predict_active_coin.clear();
            self.auto_predict_grid_half_pct = 0.0;
            self.auto_predict_last_switch_unix = 0;
            self.auto_predict_unwind_started_unix = 0;
            self.auto_predict_unwind_order_oid = None;
            self.auto_predict_unwind_order_px = 0.0;
            self.directional_grid_bias = None;
            self.directional_grid_ema168 = None;
            self.mode = HlExecutionMode::Live;
            self.tick_live_auto_predict(config, markets).await?;
            self.persist_live_state_checked(config, markets, "start_live_strategy").await;
            return Ok(());
        }

        if self.strategy_mode == HlStrategyMode::AiCommittee {
            if config.gemini_api_key.is_none() {
                return Err(anyhow!(
                    "GEMINI_API_KEY が未設定のため 🧠 AI 議論・自動切替モードを LIVE 開始できません。.env.hl に GEMINI_API_KEY を設定してください"
                ));
            }
            let effective_budget = self.budget_usd.min(equity * 0.90);
            if effective_budget < 12.0 {
                return Err(anyhow!(
                    "運用予算が不足しています（実質証拠金 ${effective_budget:.1} < $12）"
                ));
            }
            for &coin in MONITORED_HL_COINS {
                self.ensure_coin_candles(coin, 200, 360).await?;
            }
            self.cancel_all_open_orders(markets).await?;
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.grid_out_of_range_since_unix = None;
            self.tracked_orders.clear();
            self.trend_peak_px = 0.0;
            self.auto_predict_sub_mode = "cash".to_string();
            self.auto_predict_active_coin.clear();
            self.auto_predict_grid_half_pct = 0.0;
            self.auto_predict_last_switch_unix = 0;
            self.auto_predict_unwind_started_unix = 0;
            self.auto_predict_unwind_order_oid = None;
            self.auto_predict_unwind_order_px = 0.0;
            self.directional_grid_bias = None;
            self.directional_grid_ema168 = None;
            self.ai_committee_pending_switch = None;
            self.ai_committee_sub_plan = "cash_wait".to_string();
            self.ai_committee_budget_scale = 1.0;
            self.mode = HlExecutionMode::Live;
            self.record_switch_event(
                "ai_committee_live_start",
                self.strategy_mode.id(),
                &self.preset_id,
                &self.symbol,
                "ai_committee",
                "cash_wait",
                &self.symbol,
                "AI 議論・自動切替 LIVE 開始",
            );
            let _ = self.trigger_ai_committee_debate(config, markets, false).await;
            self.last_status_message = Some(format!(
                "[LIVE 🧠 AI 議論開始] 7銘柄データ・ニュース取得と4段階 Gemini 議論をバックグラウンド起動しました (自動切替={})",
                if self.ai_committee_auto_execute { "ON" } else { "提案のみ" }
            ));
            self.persist_live_state_checked(config, markets, "start_live_strategy")
                .await;
            return Ok(());
        }

        if matches!(
            self.strategy_mode,
            HlStrategyMode::MarketNeutral | HlStrategyMode::ShortTermReversal
        ) {
            self.refresh_mn_candles_if_needed(true).await;
            let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
            let effective_budget = self.budget_usd.min(equity * 0.90);
            let target_gross = effective_budget * (safe_lev as f64);
            let (_, buffer_k, _) = mn_preset_spec(&self.preset_id);
            let (fr_map, cur_pos) = self.build_mn_inputs(markets);
            // Validate feasibility BEFORE switching to LIVE
            let _validated_plan = if self.strategy_mode == HlStrategyMode::ShortTermReversal {
                compute_reversal_plan(
                    &self.mn_candles,
                    &fr_map,
                    &cur_pos,
                    target_gross,
                    buffer_k,
                    self.strategy_params.rev_max_drop_24h_pct,
                )?
            } else {
                compute_mn_plan(&self.mn_candles, &fr_map, &cur_pos, target_gross, buffer_k)?
            };

            self.cancel_all_open_orders(markets).await?;
            self.grid_lower_usd = None;
            self.grid_upper_usd = None;
            self.grid_out_of_range_since_unix = None;
            self.mn_last_rebal_unix = 0;
            self.mn_basket_base_equity_usd = 0.0;
            self.mn_basket_peak_pnl_pct = 0.0;
            self.mn_locked_until_rebal_unix = 0;
            self.mode = HlExecutionMode::Live;
            let start_tag = if self.strategy_mode == HlStrategyMode::ShortTermReversal {
                "LIVE 短期平均回帰バスケット開始"
            } else {
                "LIVE マーケットニュートラル開始"
            };
            self.last_status_message = Some(format!(
                "[{start_tag}] Post-Only Maker 追従リバランスを実行中..."
            ));
            self.persist_live_state_checked(config, markets, "start_live_strategy").await;
            return Ok(());
        }

        let mkt = markets
            .get(&self.symbol)
            .ok_or_else(|| anyhow!("{} の Hyperliquid マーケットデータを取得待ちです", self.symbol))?
            .clone();
        let max_strategy_lev = match self.strategy_mode {
            HlStrategyMode::Funding => 2,
            HlStrategyMode::CashCarry => MAX_HL_CASH_CARRY_LEVERAGE,
            HlStrategyMode::MacroTrend
            | HlStrategyMode::WickCatcher
            | HlStrategyMode::DipBuyer
            | HlStrategyMode::BbReversion
            | HlStrategyMode::PairTrade => MAX_HL_MACRO_TREND_LEVERAGE,
            _ => MAX_HL_LEVERAGE,
        };
        let safe_lev = self
            .leverage
            .clamp(1, max_strategy_lev)
            .min(mkt.max_leverage.max(1));
        self.client
            .update_leverage(&signer, mkt.asset_index, true, safe_lev)
            .await
            .context("Failed setting Hyperliquid leverage")?;

        match self.strategy_mode {
            HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid => {
                let is_dir = self.strategy_mode == HlStrategyMode::DirectionalGrid;
                if is_dir {
                    self.ensure_coin_candles(&mkt.coin, 175, 220).await?;
                } else {
                    let _ = self.ensure_coin_candles(&mkt.coin, 16, 48).await;
                }
                let (bias, bias_note) = if is_dir {
                    let bars = self
                        .mn_candles
                        .get(&mkt.coin)
                        .ok_or_else(|| anyhow!("{} の EMA168 計算用1h足が未取得です", mkt.coin))?;
                    let ev = evaluate_grid_ema168_bias(
                        bars,
                        mkt.mark_px,
                        self.directional_grid_bias,
                        self.strategy_params.dir_grid_ema_band_pct,
                    )
                    .ok_or_else(|| anyhow!("{} の EMA168 計算用1h足が不足しています", mkt.coin))?;
                    self.directional_grid_bias = Some(ev.bias);
                    self.directional_grid_ema168 = Some(ev.ema_168);
                    (
                        ev.bias,
                        format!(" | EMA168 ${:.4} ({:+.2}%) {}", ev.ema_168, ev.dist_pct, ev.bias.label()),
                    )
                } else {
                    self.directional_grid_bias = None;
                    self.directional_grid_ema168 = None;
                    (GridDirectionBias::Neutral, String::new())
                };
                let atr_14_pct = self
                    .mn_candles
                    .get(&mkt.coin)
                    .and_then(|c| compute_atr_14_pct(c));
                // Always keep >= 10% free margin cushion above grid margin allocation
                let effective_budget = self.budget_usd.min(equity * 0.90);
                let plan = compute_dynamic_grid_plan(
                    &self.preset_id,
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                    atr_14_pct,
                    mkt.funding_apr_pct,
                )?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = Some(plan.lower_usd);
                self.grid_upper_usd = Some(plan.upper_usd);
                self.grid_out_of_range_since_unix = None;
                self.grid_count = plan.grid_count;
                self.order_size = plan.order_size;
                let (buys, sells) = self
                    .populate_grid_orders_with_opts(
                        config,
                        &mkt,
                        plan.lower_usd,
                        plan.upper_usd,
                        plan.grid_count,
                        plan.order_size,
                        false,
                        bias,
                    )
                    .await?;
                let _synced = self.sync_account_checked(config, markets, "start_live_strategy").await;
                self.mode = HlExecutionMode::Live;
                let fr_note = if plan.fr_center_shift_pct.abs() >= 0.1 {
                    format!(" | FR偏重 {:+.1}%", plan.fr_center_shift_pct)
                } else {
                    String::new()
                };
                let atr_note = plan
                    .atr_14_pct
                    .map(|a| format!(" / ATR {:.2}%", a))
                    .unwrap_or_default();
                self.last_status_message = Some(format!(
                    "[LIVE {}] {} {}x {} (±{:.1}% {}本{}{}{}) | ${:.4}〜${:.4} | 買{}・売{}本 (Post-Only)",
                    self.strategy_mode.label(),
                    mkt.coin,
                    safe_lev,
                    plan.preset_name,
                    plan.half_pct,
                    plan.grid_count,
                    atr_note,
                    fr_note,
                    bias_note,
                    plan.lower_usd,
                    plan.upper_usd,
                    buys,
                    sells
                ));
            }
            HlStrategyMode::DynamicMm => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                let (order_sz, _) = validate_hl_mm_order_size(
                    &mkt.coin,
                    effective_budget,
                    safe_lev,
                    mkt.mark_px,
                    mkt.sz_decimals,
                )?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.order_size = order_sz;
                self.mm_bid_order = None;
                self.mm_ask_order = None;
                self.mode = HlExecutionMode::Live;
                self.tick_live_dynamic_mm(config, markets).await?;
            }
            HlStrategyMode::MarketNeutral
            | HlStrategyMode::ShortTermReversal
            | HlStrategyMode::AutoPredict => {}
            HlStrategyMode::MacroTrend => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "長期マクロ順張りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 338, 360).await?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.trend_peak_px = 0.0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_macro_trend(config, markets).await?;
            }
            HlStrategyMode::WickCatcher => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "暴落ヒゲ刈りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 3, 48).await?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_wick_catcher(config, markets).await?;
            }
            HlStrategyMode::DipBuyer => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "上昇押し目買いは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 65, 96).await?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.trend_peak_px = 0.0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_dip_buyer(config, markets).await?;
            }
            HlStrategyMode::BbReversion => {
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 10.5 {
                    return Err(anyhow!(
                        "ボリンジャー逆張りは建玉 $10.5 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&mkt.coin, 26, 48).await?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_bb_reversion(config, markets).await?;
            }
            HlStrategyMode::PairTrade => {
                let alt_coin = resolve_pair_alt_coin(&self.symbol).to_string();
                let alt_mkt = markets
                    .get(&alt_coin)
                    .ok_or_else(|| anyhow!("{alt_coin} のマーケットデータ取得待ちです"))?
                    .clone();
                let btc_mkt = markets
                    .get("BTC")
                    .ok_or_else(|| anyhow!("BTC のマーケットデータ取得待ちです"))?
                    .clone();
                let effective_budget = self.budget_usd.min(equity * 0.90);
                if effective_budget * (safe_lev as f64) < 22.0 {
                    return Err(anyhow!(
                        "ペアトレード ({alt_coin}/BTC 両建て) は合計建玉 $22 以上が必要です（現在 ${:.1}）",
                        effective_budget * (safe_lev as f64)
                    ));
                }
                self.ensure_coin_candles(&alt_coin, 74, 96).await?;
                self.ensure_coin_candles("BTC", 74, 96).await?;
                let alt_lev = safe_lev.min(alt_mkt.max_leverage.max(1));
                let btc_lev = safe_lev.min(btc_mkt.max_leverage.max(1));
                self.client
                    .update_leverage(&signer, alt_mkt.asset_index, true, alt_lev)
                    .await
                    .context("Failed setting PairTrade alt leverage")?;
                self.client
                    .update_leverage(&signer, btc_mkt.asset_index, true, btc_lev)
                    .await
                    .context("Failed setting PairTrade BTC leverage")?;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.strategy_entry_unix = 0;
                self.mode = HlExecutionMode::Live;
                self.tick_live_pair_trade(config, markets).await?;
            }
            HlStrategyMode::Funding => {
                let _ = self.ensure_coin_candles(&mkt.coin, 22, 48).await;
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.mode = HlExecutionMode::Live;
                self.tick_live_funding(config, markets).await?;
            }
            HlStrategyMode::CashCarry => {
                if !self.last_account.is_unified_account {
                    return Err(anyhow!(
                        "Cash & Carry (現物+Perp) には Hyperliquid の Unified Account (統合口座) が必要です"
                    ));
                }
                let spot_mkt = self
                    .spot_markets
                    .get(&mkt.coin)
                    .filter(|s| s.day_ntl_vlm >= CASH_CARRY_MIN_SPOT_DAY_VLM_USD)
                    .cloned()
                    .ok_or_else(|| {
                        anyhow!(
                            "{} に対応する流動性のある Spot/USDC 市場が見つかりません (対応: {})",
                            mkt.coin,
                            CASH_CARRY_ELIGIBLE_COINS.join(" / ")
                        )
                    })?;
                let effective_budget = self.budget_usd.min(equity * 0.90);
                let leg_notional = compute_cash_carry_leg_notional(effective_budget, safe_lev);
                if leg_notional < 11.0 {
                    return Err(anyhow!(
                        "Cash & Carry は片足 $11 以上が必要です（現在 ${leg_notional:.1}）。運用予算 $20 以上（推奨 $40 以上）に設定してください。"
                    ));
                }
                let common_sz_dec = spot_mkt.sz_decimals.min(mkt.sz_decimals);
                let sz_str = format_hl_size(leg_notional / spot_mkt.mark_px, common_sz_dec);
                let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
                if sz_str == "0"
                    || req_sz * spot_mkt.mark_px < 10.5
                    || req_sz * mkt.mark_px < 10.5
                {
                    return Err(anyhow!(
                        "{} の Spot/Perp 共通ロット ({sz_str}) が最小 $10.5 未満のため開始できません",
                        mkt.coin
                    ));
                }
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.mode = HlExecutionMode::Live;
                self.tick_live_cash_carry(config, markets).await?;
            }
            HlStrategyMode::Trend => {
                self.cancel_all_open_orders(markets).await?;
                self.grid_lower_usd = None;
                self.grid_upper_usd = None;
                self.grid_out_of_range_since_unix = None;
                self.trend_peak_px = 0.0;
                self.last_candles_at = Instant::now() - Duration::from_secs(300);
                self.mode = HlExecutionMode::Live;
                self.tick_live_trend(config, markets).await?;
            }
            HlStrategyMode::AiCommittee => {}
        }
        Ok(())
    }

    pub(super) async fn populate_grid_orders(
        &mut self,
        config: &HlBotConfig,
        mkt: &HlAssetMarket,
        lower: f64,
        upper: f64,
        grid_count: usize,
        order_sz: f64,
    ) -> Result<(usize, usize)> {
        self.populate_grid_orders_with_opts(
            config,
            mkt,
            lower,
            upper,
            grid_count,
            order_sz,
            false,
            GridDirectionBias::Neutral,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn populate_grid_orders_with_opts(
        &mut self,
        config: &HlBotConfig,
        mkt: &HlAssetMarket,
        lower: f64,
        upper: f64,
        grid_count: usize,
        order_sz: f64,
        underwater_recenter: bool,
        bias: GridDirectionBias,
    ) -> Result<(usize, usize)> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let mut levels = build_hl_grid_levels(lower, upper, grid_count, mkt.mid_px);
        let cur_pos_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);
        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let max_notional = self.budget_usd.min(self.last_account.account_value_usd * 0.90)
            * (safe_lev as f64);
        let (at_max_long, at_max_short) = grid_inventory_caps_reached(
            cur_pos_szi,
            mkt.mid_px,
            self.last_account.account_value_usd,
            max_notional,
        );
        let pause_buys = self.crash_buy_pause_effective(cur_pos_szi);
        let pause_sells = self.squeeze_sell_pause_effective(cur_pos_szi);

        // When recentering with an underwater position, keep only the 2 deepest adding rungs
        // (farther away from mid) and prioritize nearest reduce_only take-profit rungs.
        let allowed_underwater_add_levels: HashSet<usize> = if underwater_recenter {
            let mut add_lvls: Vec<usize> = levels
                .iter()
                .filter(|&&(_, px)| {
                    (cur_pos_szi > 1e-8 && px < mkt.mid_px * 0.999)
                        || (cur_pos_szi < -1e-8 && px > mkt.mid_px * 1.001)
                })
                .map(|&(lvl, _)| lvl)
                .collect();
            add_lvls.sort_unstable();
            if cur_pos_szi > 1e-8 {
                add_lvls.into_iter().take(2).collect()
            } else {
                add_lvls.into_iter().rev().take(2).collect()
            }
        } else {
            HashSet::new()
        };
        levels.sort_by(|a, b| {
            (a.1 - mkt.mid_px)
                .abs()
                .partial_cmp(&(b.1 - mkt.mid_px).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut remaining_reduce_sz = cur_pos_szi.abs();

        let mut buys = 0usize;
        let mut sells = 0usize;
        let mut last_err: Option<String> = None;

        for (lvl_idx, raw_px) in levels {
            if self.daily_orders_placed >= self.effective_max_daily_orders(config) {
                break;
            }
            let is_buy = raw_px < mkt.mid_px * 0.999;
            let is_sell = raw_px > mkt.mid_px * 1.001;
            if !is_buy && !is_sell {
                continue;
            }
            let bias_allows = match bias {
                GridDirectionBias::Neutral => true,
                GridDirectionBias::LongOnly => is_buy || (cur_pos_szi > 1e-8 && remaining_reduce_sz > 1e-8),
                GridDirectionBias::ShortOnly => !is_buy || (cur_pos_szi < -1e-8 && remaining_reduce_sz > 1e-8),
            };
            if !bias_allows {
                continue;
            }
            // Enforce strict max exposure cap (1.2x equity / 85% lev budget) & Crash/Squeeze Shield
            if (is_buy && (at_max_long || pause_buys)) || (is_sell && (at_max_short || pause_sells)) {
                if is_buy {
                    self.crash_shield_cancelled_buys = true;
                }
                if is_sell {
                    self.squeeze_shield_cancelled_sells = true;
                }
                continue;
            }
            let skew = compute_grid_inventory_skew(
                cur_pos_szi,
                mkt.mid_px,
                self.last_account.account_value_usd,
                max_notional,
                is_buy,
                raw_px,
                order_sz,
                mkt.sz_decimals,
            );
            if underwater_recenter
                && skew.is_adding
                && !allowed_underwater_add_levels.contains(&lvl_idx)
            {
                continue;
            }
            let px = if is_buy {
                (raw_px * skew.price_mult).min(mkt.mid_px * 0.9990)
            } else {
                (raw_px * skew.price_mult).max(mkt.mid_px * 1.0010)
            };
            let mut rung_sz = skew.adjusted_size;
            let bias_reduce = (bias == GridDirectionBias::LongOnly && !is_buy)
                || (bias == GridDirectionBias::ShortOnly && is_buy);
            let mut reduce_only = bias_reduce;
            if bias_reduce {
                let scale = 10_f64.powi(mkt.sz_decimals as i32);
                rung_sz = (rung_sz.min(remaining_reduce_sz) * scale).floor() / scale;
            } else if underwater_recenter && skew.is_reducing && remaining_reduce_sz >= order_sz * 0.99 {
                let scale = 10_f64.powi(mkt.sz_decimals as i32);
                let boosted = ((order_sz * 1.20).min(remaining_reduce_sz) * scale).floor() / scale;
                if boosted >= order_sz && boosted <= remaining_reduce_sz + 1e-9 {
                    rung_sz = boosted;
                }
                reduce_only = true;
            }
            let sz_str = format_hl_size(rung_sz, mkt.sz_decimals);
            if sz_str == "0" || (!reduce_only && rung_sz * px < 10.05) {
                continue;
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price: format_hl_price(px, mkt.sz_decimals),
                size: sz_str,
                reduce_only,
                tif: "Alo",
            };
            match self.client.place_order(&signer, &wire).await {
                Ok(HlOrderResult::Resting { oid }) => {
                    self.daily_orders_placed += 1;
                    if reduce_only {
                        remaining_reduce_sz = (remaining_reduce_sz - rung_sz).max(0.0);
                    }
                    if is_buy {
                        buys += 1;
                    } else {
                        sells += 1;
                    }
                    self.tracked_orders.insert(
                        lvl_idx,
                        HlTrackedOrder {
                            oid,
                            level_idx: lvl_idx,
                            is_buy,
                            price_usd: px,
                            size: rung_sz,
                        },
                    );
                }
                Ok(HlOrderResult::Filled { total_sz, .. }) => {
                    self.daily_orders_placed += 1;
                    if total_sz > 0.0 {
                        self.live_fills_count += 1;
                        if reduce_only {
                            remaining_reduce_sz = (remaining_reduce_sz - rung_sz).max(0.0);
                        }
                        if is_buy {
                            buys += 1;
                        } else {
                            sells += 1;
                        }
                    }
                    warn!(
                        level = lvl_idx,
                        coin = %mkt.coin,
                        total_sz,
                        "Grid Alo order reported immediate Filled instead of Resting"
                    );
                }
                Err(err) => {
                    warn!(level = lvl_idx, coin = %mkt.coin, error = %err, "Failed placing HL grid rung");
                    last_err = Some(format!("{err:#}"));
                }
            }
        }
        if buys == 0 && sells == 0 {
            return Err(anyhow!(
                "Hyperliquid グリッド注文の配置に失敗しました (0本): {}",
                last_err.unwrap_or_else(|| "有効な注文レベルがありません".to_string())
            ));
        }
        Ok((buys, sells))
    }

    pub(super) async fn place_macro_ioc_order(
        &self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        is_long: bool,
        notional_usd: f64,
    ) -> Result<bool> {
        if !mkt.mark_px.is_finite()
            || mkt.mark_px <= 0.0
            || !notional_usd.is_finite()
            || notional_usd <= 0.0
        {
            warn!(
                coin = %mkt.coin,
                mark_px = mkt.mark_px,
                notional_usd,
                "Aborted IOC entry order due to non-positive mark price or notional"
            );
            return Ok(false);
        }
        let sz_str = format_hl_size(notional_usd / mkt.mark_px, mkt.sz_decimals);
        let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
        if sz_str == "0" || req_sz <= 0.0 {
            return Ok(false);
        }
        let exec_px = if is_long {
            mkt.mark_px * 1.006
        } else {
            mkt.mark_px * 0.994
        };
        let wire = HlOrderWire {
            asset: mkt.asset_index,
            is_buy: is_long,
            price: format_hl_price(exec_px, mkt.sz_decimals),
            size: sz_str,
            reduce_only: false,
            tif: "Ioc",
        };
        match self.client.place_order(signer, &wire).await? {
            HlOrderResult::Filled { total_sz, .. } => {
                if total_sz > 0.0 && !is_ioc_fill_complete(total_sz, req_sz, 0.95) {
                    warn!(
                        coin = %mkt.coin,
                        filled_sz = total_sz,
                        requested_sz = req_sz,
                        "IOC entry order partially filled below 95%"
                    );
                }
                Ok(total_sz > 0.0)
            }
            HlOrderResult::Resting { oid } => {
                warn!(
                    coin = %mkt.coin,
                    oid,
                    "Expected IOC entry order to fill immediately, got Resting; cancelling immediately"
                );
                if let Err(err) = self.client.cancel_order(signer, mkt.asset_index, oid).await {
                    warn!(coin = %mkt.coin, oid, error = %err, "Failed cancelling unexpected Resting order from IOC entry");
                }
                Ok(false)
            }
        }
    }

    pub(super) async fn close_single_position_ioc(
        &self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        pos: &HlPosition,
    ) -> Result<bool> {
        if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
            warn!(coin = %mkt.coin, mark_px = mkt.mark_px, "Aborted IOC close due to non-positive mark price");
            return Ok(false);
        }
        let sz_str = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
        let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
        if sz_str == "0" || req_sz <= 0.0 {
            return Ok(false);
        }
        let is_buy = pos.szi < 0.0;
        let close_px = if is_buy {
            mkt.mark_px * 1.015
        } else {
            mkt.mark_px * 0.985
        };
        let wire = HlOrderWire {
            asset: mkt.asset_index,
            is_buy,
            price: format_hl_price(close_px, mkt.sz_decimals),
            size: sz_str,
            reduce_only: true,
            tif: "Ioc",
        };
        match self.client.place_order(signer, &wire).await? {
            HlOrderResult::Filled { total_sz, .. } => {
                if is_ioc_fill_complete(total_sz, req_sz, 0.95) {
                    Ok(true)
                } else {
                    warn!(
                        coin = %mkt.coin,
                        filled_sz = total_sz,
                        requested_sz = req_sz,
                        "IOC close order was only partially filled; treating as incomplete close"
                    );
                    Ok(false)
                }
            }
            HlOrderResult::Resting { oid } => {
                warn!(
                    coin = %mkt.coin,
                    oid,
                    "Expected IOC close order to fill immediately, got Resting; cancelling immediately"
                );
                if let Err(err) = self.client.cancel_order(signer, mkt.asset_index, oid).await {
                    warn!(coin = %mkt.coin, oid, error = %err, "Failed cancelling unexpected Resting order from IOC close");
                }
                Ok(false)
            }
        }
    }

    pub(super) async fn execute_spot_order_ioc(
        &self,
        signer: &PrivateKeySigner,
        spot_mkt: &HlSpotMarket,
        is_buy: bool,
        size: f64,
        slippage_pct: f64,
    ) -> Result<(bool, f64, f64)> {
        if !spot_mkt.mark_px.is_finite() || spot_mkt.mark_px <= 0.0 || !size.is_finite() || size <= 0.0 {
            return Ok((false, 0.0, 0.0));
        }
        let sz_str = format_hl_size(size, spot_mkt.sz_decimals);
        let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
        if sz_str == "0" || req_sz <= 0.0 {
            return Ok((false, 0.0, 0.0));
        }
        let ref_px = match self.client.fetch_l2_best_bid_ask(&spot_mkt.pair_name).await {
            Ok((bid, ask)) => if is_buy { ask } else { bid },
            Err(_) => spot_mkt.mark_px,
        };
        let exec_px = if is_buy {
            ref_px * (1.0 + slippage_pct)
        } else {
            ref_px * (1.0 - slippage_pct)
        };
        let wire = HlOrderWire {
            asset: spot_mkt.asset_id,
            is_buy,
            price: format_hl_spot_price(exec_px, spot_mkt.sz_decimals),
            size: sz_str,
            reduce_only: false, // Spot MUST NEVER set reduce_only=true
            tif: "Ioc",
        };
        match self.client.place_order(signer, &wire).await? {
            HlOrderResult::Filled { total_sz, avg_px } => {
                let complete = total_sz > 0.0 && is_ioc_fill_complete(total_sz, req_sz, 0.95);
                let fill_px = if avg_px > 0.0 { avg_px } else { ref_px };
                Ok((complete, total_sz, fill_px))
            }
            HlOrderResult::Resting { oid } => {
                warn!(
                    coin = %spot_mkt.perp_coin,
                    pair = %spot_mkt.pair_name,
                    oid,
                    "Expected Spot IOC order to fill immediately, got Resting; cancelling"
                );
                if let Err(err) = self.client.cancel_order(signer, spot_mkt.asset_id, oid).await {
                    warn!(pair = %spot_mkt.pair_name, oid, error = %err, "Failed cancelling unexpected Resting Spot IOC");
                }
                Ok((false, 0.0, 0.0))
            }
        }
    }

    pub(super) async fn close_cash_carry_spot_leg_ioc(
        &mut self,
        signer: &PrivateKeySigner,
        slippage_pct: f64,
    ) -> Result<(bool, f64, f64)> {
        let Some(coin) = self.cash_carry_coin.clone() else {
            return Ok((true, 0.0, 0.0));
        };
        if self.cash_carry_spot_qty <= 1e-8 {
            return Ok((true, 0.0, 0.0));
        }
        let Some(spot_mkt) = self.spot_markets.get(&coin).cloned() else {
            return Err(anyhow!("{coin} の Spot 市場情報が無く現物売却できません"));
        };
        let avail_bal = self
            .last_account
            .spot_balances
            .iter()
            .find(|b| {
                b.coin.eq_ignore_ascii_case(&spot_mkt.base_token)
                    || b.token == spot_mkt.base_token_index
            })
            .map(|b| (b.total - b.hold).max(0.0))
            .unwrap_or(0.0);
        // Never sell unrelated Spot holdings; clamp strictly to tracked Cash & Carry leg
        let sell_qty = self.cash_carry_spot_qty.min(avail_bal);
        let min_step = 1.0 / 10_f64.powi(spot_mkt.sz_decimals as i32);
        if sell_qty < min_step {
            if avail_bal < min_step {
                self.cash_carry_spot_qty = 0.0;
                return Ok((true, 0.0, spot_mkt.mark_px));
            }
            return Ok((false, 0.0, 0.0));
        }
        let mut res = self
            .execute_spot_order_ioc(signer, &spot_mkt, false, sell_qty, slippage_pct)
            .await;
        if res.is_err() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            res = self
                .execute_spot_order_ioc(signer, &spot_mkt, false, sell_qty, slippage_pct)
                .await;
        }
        let (complete, filled_sz, avg_px) = res?;
        if filled_sz > 0.0 {
            self.cash_carry_spot_qty = (self.cash_carry_spot_qty - filled_sz).max(0.0);
        }
        Ok((complete || self.cash_carry_spot_qty < min_step, filled_sz, avg_px))
    }

    pub(super) async fn cancel_all_open_orders(&mut self, markets: &HashMap<String, HlAssetMarket>) -> Result<usize> {
        let Some(signer) = self.signer.clone() else {
            self.tracked_orders.clear();
            return Ok(0);
        };
        if !self.sync_account_logged("cancel_all_open_orders").await {
            warn!("Proceeding with cancel_all_open_orders using cached order list after sync failure");
        }
        let orders = self.last_open_orders.clone();
        let mut count = 0usize;
        let mut failed_oids: HashSet<u64> = HashSet::new();
        let mut cancel_errors: Vec<String> = Vec::new();
        for ord in orders {
            let Some(asset_idx) = markets
                .get(&ord.coin)
                .map(|m| m.asset_index)
                .or_else(|| self.spot_asset_id_for_order_coin(&ord.coin))
            else {
                warn!(coin = %ord.coin, oid = ord.oid, "Market metadata missing during cancel_all_open_orders");
                failed_oids.insert(ord.oid);
                cancel_errors.push(format!("{} oid={}: missing market metadata", ord.coin, ord.oid));
                continue;
            };
            let mut res = self.client.cancel_order(&signer, asset_idx, ord.oid).await;
            if res.is_err() {
                tokio::time::sleep(Duration::from_millis(250)).await;
                res = self.client.cancel_order(&signer, asset_idx, ord.oid).await;
            }
            match res {
                Ok(()) => count += 1,
                Err(err) => {
                    error!(
                        coin = %ord.coin,
                        oid = ord.oid,
                        error = %err,
                        "Failed cancelling Hyperliquid open order after retry"
                    );
                    failed_oids.insert(ord.oid);
                    cancel_errors.push(format!("{} oid={}: {err:#}", ord.coin, ord.oid));
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        if failed_oids.is_empty() {
            self.tracked_orders.clear();
            self.mm_bid_order = None;
            self.mm_ask_order = None;
            Ok(count)
        } else {
            self.tracked_orders.retain(|_, o| failed_oids.contains(&o.oid));
            if self.mm_bid_order.as_ref().is_some_and(|o| !failed_oids.contains(&o.oid)) {
                self.mm_bid_order = None;
            }
            if self.mm_ask_order.as_ref().is_some_and(|o| !failed_oids.contains(&o.oid)) {
                self.mm_ask_order = None;
            }
            Err(anyhow!(
                "{} 件の注文キャンセルに失敗しました (取消成功 {count} 件): {}",
                cancel_errors.len(),
                cancel_errors.join("; ")
            ))
        }
    }

    pub(super) async fn close_all_orders_and_positions(
        &mut self,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<(usize, usize)> {
        let mut errors: Vec<String> = Vec::new();
        let cancelled = match self.cancel_all_open_orders(markets).await {
            Ok(n) => n,
            Err(err) => {
                error!(error = %err, "Failed cancelling open orders inside close_all_orders_and_positions");
                errors.push(format!("cancel: {err:#}"));
                0
            }
        };
        let Some(signer) = self.signer.clone() else {
            return if errors.is_empty() {
                Ok((cancelled, 0))
            } else {
                Err(anyhow!("{}", errors.join("; ")))
            };
        };
        if !self.sync_account_logged("close_all_orders_and_positions").await {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !self
                .sync_account_logged("close_all_orders_and_positions_retry")
                .await
            {
                errors.push("sync_account failed before emergency position close".to_string());
            }
        }
        let positions = self.last_account.positions.clone();
        let mut closed = 0usize;
        for pos in positions {
            let Some(mkt) = markets.get(&pos.coin) else {
                error!(coin = %pos.coin, "Market metadata missing during close_all_orders_and_positions");
                errors.push(format!("{}: market metadata missing", pos.coin));
                continue;
            };
            if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
                error!(coin = %pos.coin, mark_px = mkt.mark_px, "Invalid mark price during close_all_orders_and_positions");
                errors.push(format!("{}: invalid mark price ({})", pos.coin, mkt.mark_px));
                continue;
            }
            let is_buy = pos.szi < 0.0;
            // Use 3% IOC slippage envelope on emergency close-all so stop-loss fills reliably even in fast moves
            let px = if is_buy {
                mkt.mark_px * 1.03
            } else {
                mkt.mark_px * 0.97
            };
            let sz_str = format_hl_size(pos.szi.abs(), mkt.sz_decimals);
            if sz_str == "0" {
                continue;
            }
            let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price: format_hl_price(px, mkt.sz_decimals),
                size: sz_str,
                reduce_only: true,
                tif: "Ioc",
            };
            let mut attempt_res = self.client.place_order(&signer, &wire).await;
            if attempt_res.is_err() {
                tokio::time::sleep(Duration::from_millis(250)).await;
                attempt_res = self.client.place_order(&signer, &wire).await;
            }
            match attempt_res {
                Ok(HlOrderResult::Filled { total_sz, .. })
                    if is_ioc_fill_complete(total_sz, req_sz, 0.95) =>
                {
                    closed += 1;
                }
                Ok(HlOrderResult::Filled { total_sz, .. }) => {
                    warn!(
                        coin = %pos.coin,
                        filled_sz = total_sz,
                        requested_sz = req_sz,
                        "Emergency IOC close only partially filled"
                    );
                    errors.push(format!(
                        "{}: partial IOC close ({total_sz}/{req_sz})",
                        pos.coin
                    ));
                }
                Ok(HlOrderResult::Resting { oid }) => {
                    error!(coin = %pos.coin, oid, "Emergency IOC close rested unexpectedly instead of filling");
                    if let Err(err) = self.client.cancel_order(&signer, mkt.asset_index, oid).await
                    {
                        warn!(coin = %pos.coin, oid, error = %err, "Failed cancelling unexpected Resting close order");
                    }
                    errors.push(format!("{}: IOC close rested (oid={oid})", pos.coin));
                }
                Err(err) => {
                    error!(coin = %pos.coin, error = %err, "Failed emergency IOC close after retry");
                    errors.push(format!("{}: {err:#}", pos.coin));
                }
            }
        }
        // Also close tracked Cash & Carry Spot leg (never touching unrelated Spot holdings)
        if self.cash_carry_spot_qty > 1e-8 && self.cash_carry_coin.is_some() {
            match self.close_cash_carry_spot_leg_ioc(&signer, 0.03).await {
                Ok((true, filled_sz, _)) => {
                    if filled_sz > 0.0 {
                        closed += 1;
                    }
                    self.cash_carry_coin = None;
                    self.cash_carry_spot_base_token = None;
                    self.cash_carry_spot_qty = 0.0;
                    self.cash_carry_spot_entry_px = 0.0;
                    self.cash_carry_perp_entry_px = 0.0;
                    self.cash_carry_entry_unix = 0;
                    self.cash_carry_low_fr_since_unix = None;
                }
                Ok((false, _, _)) => {
                    errors.push("Cash & Carry Spot leg IOC close incomplete".to_string());
                }
                Err(err) => {
                    errors.push(format!("Cash & Carry Spot close: {err:#}"));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !self.sync_account_logged("close_all_post_verify").await {
            errors.push("post-close sync_account verification failed".to_string());
        } else {
            let residual: Vec<String> = self
                .last_account
                .positions
                .iter()
                .filter(|p| p.szi.abs() > 1e-8)
                .map(|p| format!("{}({:+.4})", p.coin, p.szi))
                .collect();
            if !residual.is_empty() {
                errors.push(format!(
                    "residual open positions remain: {}",
                    residual.join(", ")
                ));
            }
        }
        if !errors.is_empty() {
            return Err(anyhow!(
                "全決済処理で一部失敗 (取消 {cancelled}件 / 決済 {closed}件): {}",
                errors.join("; ")
            ));
        }
        Ok((cancelled, closed))
    }

    pub(super) async fn trip_breaker_and_close_all(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        reason: String,
    ) {
        self.circuit_breaker_tripped = true;
        self.circuit_breaker_reason = Some(reason.clone());
        self.mode = HlExecutionMode::DryRun;
        self.record_switch_event(
            "circuit_breaker",
            self.strategy_mode.id(),
            &self.preset_id,
            &self.symbol,
            "dry_run",
            "breaker",
            &self.symbol,
            &reason,
        );
        self.last_status_message = match self.close_all_orders_and_positions(markets).await {
            Ok((cancelled, closed)) => Some(format!(
                "安全装置発動（取消{cancelled}件・決済{closed}件）: {reason}"
            )),
            Err(err) => {
                error!(
                    error = %err,
                    reason = %reason,
                    "CRITICAL: close_all_orders_and_positions failed inside trip_breaker_and_close_all"
                );
                Some(format!(
                    "⚠️ 安全装置発動（緊急決済・取消に一部失敗 — 取引所画面で要確認）: {reason} | {err:#}"
                ))
            }
        };
        self.save_live_state_logged(&config.live_state_path, "trip_breaker_and_close_all");
    }

    pub(super) async fn rollback_pair_single_leg(
        &mut self,
        signer: &PrivateKeySigner,
        leg_mkt: &HlAssetMarket,
        filled_is_long: bool,
        leg_notional_usd: f64,
    ) -> Result<bool> {
        if !leg_mkt.mark_px.is_finite() || leg_mkt.mark_px <= 0.0 {
            error!(
                coin = %leg_mkt.coin,
                mark_px = leg_mkt.mark_px,
                "Cannot rollback PairTrade leg with invalid mark price"
            );
            return Ok(false);
        }
        for attempt in 1..=3 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let synced = self.sync_account_logged("pair_single_leg_rollback").await;
            let open_pos = self
                .last_account
                .positions
                .iter()
                .find(|p| p.coin.eq_ignore_ascii_case(&leg_mkt.coin) && p.szi.abs() > 0.0)
                .cloned();
            if let Some(pos) = open_pos {
                match self.close_single_position_ioc(signer, leg_mkt, &pos).await {
                    Ok(true) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        if self
                            .sync_account_logged("pair_single_leg_rollback_confirm")
                            .await
                        {
                            let still_open = self.last_account.positions.iter().any(|p| {
                                p.coin.eq_ignore_ascii_case(&leg_mkt.coin) && p.szi.abs() > 0.0
                            });
                            if !still_open {
                                return Ok(true);
                            }
                            warn!(
                                coin = %leg_mkt.coin,
                                attempt,
                                "PairTrade single-leg rollback filled partially or position still present"
                            );
                        } else {
                            warn!(
                                coin = %leg_mkt.coin,
                                attempt,
                                "PairTrade rollback IOC sent, but confirm sync failed; retrying verification"
                            );
                        }
                    }
                    Ok(false) => {
                        warn!(coin = %leg_mkt.coin, attempt, "PairTrade rollback IOC did not fill");
                    }
                    Err(err) => {
                        error!(coin = %leg_mkt.coin, attempt, error = %err, "PairTrade rollback IOC error");
                    }
                }
            } else if synced {
                if attempt >= 2 {
                    return Ok(true);
                }
            } else {
                let synthetic_pos = HlPosition {
                    coin: leg_mkt.coin.clone(),
                    szi: if filled_is_long {
                        leg_notional_usd / leg_mkt.mark_px.max(1e-9)
                    } else {
                        -(leg_notional_usd / leg_mkt.mark_px.max(1e-9))
                    },
                    entry_px: leg_mkt.mark_px,
                    position_value_usd: leg_notional_usd,
                    unrealized_pnl_usd: 0.0,
                    liquidation_px: None,
                    leverage_value: 1,
                    cum_funding_since_open: 0.0,
                };
                match self
                    .close_single_position_ioc(signer, leg_mkt, &synthetic_pos)
                    .await
                {
                    Ok(true) => return Ok(true),
                    Ok(false) => warn!(coin = %leg_mkt.coin, attempt, "Fallback reduce-only rollback did not fill"),
                    Err(err) => error!(coin = %leg_mkt.coin, attempt, error = %err, "Fallback reduce-only rollback failed"),
                }
            }
        }
        Ok(false)
    }

    pub(super) async fn place_post_only_entry_with_timeout(
        &mut self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        is_long: bool,
        notional_usd: f64,
        wait_secs: u64,
    ) -> Result<Option<f64>> {
        let ref_px = if mkt.mid_px > 0.0 {
            mkt.mid_px
        } else {
            mkt.mark_px
        };
        if ref_px <= 0.0 || !ref_px.is_finite() {
            return Ok(None);
        }
        let sz_str = format_hl_size(notional_usd / ref_px, mkt.sz_decimals);
        if sz_str == "0" {
            return Ok(None);
        }
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("No account address configured for Post-Only wait"))?;

        let first_px = if is_long {
            ref_px * 0.9997
        } else {
            ref_px * 1.0003
        };
        let wire1 = HlOrderWire {
            asset: mkt.asset_index,
            is_buy: is_long,
            price: format_hl_price(first_px, mkt.sz_decimals),
            size: sz_str.clone(),
            reduce_only: false,
            tif: "Alo",
        };
        let placed = match self.client.place_order(signer, &wire1).await {
            Ok(res) => Ok(res),
            Err(first_err) => {
                warn!(
                    coin = %mkt.coin,
                    error = %first_err,
                    "Initial Post-Only entry rejected; backing off 0.10% and retrying once"
                );
                tokio::time::sleep(Duration::from_millis(150)).await;
                let fallback_px = if is_long {
                    ref_px * 0.9990
                } else {
                    ref_px * 1.0010
                };
                let wire2 = HlOrderWire {
                    asset: mkt.asset_index,
                    is_buy: is_long,
                    price: format_hl_price(fallback_px, mkt.sz_decimals),
                    size: sz_str,
                    reduce_only: false,
                    tif: "Alo",
                };
                self.client.place_order(signer, &wire2).await
            }
        };

        let oid = match placed {
            Ok(HlOrderResult::Filled { total_sz, avg_px }) => {
                if total_sz > 0.0 {
                    return Ok(Some(if avg_px > 0.0 { avg_px } else { first_px }));
                }
                return Ok(None);
            }
            Ok(HlOrderResult::Resting { oid }) => oid,
            Err(err) => {
                warn!(
                    coin = %mkt.coin,
                    error = %err,
                    "Post-Only Alo entry could not rest cleanly; skipping signal without Taker chase"
                );
                return Ok(None);
            }
        };

        let polls = (wait_secs / 4).max(1);
        for _ in 0..polls {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let still_open = match self.client.fetch_open_orders(user).await {
                Ok(orders) => orders.iter().any(|o| o.oid == oid),
                Err(err) => {
                    warn!(coin = %mkt.coin, oid, error = %err, "Failed polling open orders for Post-Only entry");
                    true
                }
            };
            if !still_open {
                let _synced = self.sync_account_logged("auto_predict_maker_fill").await;
                if let Some(pos) = self.last_account.positions.iter().find(|p| {
                    p.coin.eq_ignore_ascii_case(&mkt.coin)
                        && ((is_long && p.szi > 0.0) || (!is_long && p.szi < 0.0))
                        && p.szi.abs() * ref_px >= 10.0
                }) {
                    return Ok(Some(if pos.entry_px > 0.0 {
                        pos.entry_px
                    } else {
                        first_px
                    }));
                }
                return Ok(None);
            }
        }

        // Timed out without full fill: cancel resting Alo order instead of crossing spread with IOC.
        let mut cancel_res = self.client.cancel_order(signer, mkt.asset_index, oid).await;
        if cancel_res.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel_res = self.client.cancel_order(signer, mkt.asset_index, oid).await;
        }
        if let Err(err) = cancel_res {
            warn!(
                coin = %mkt.coin,
                oid,
                error = %err,
                "Failed cancelling timed-out Post-Only entry order"
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _synced = self
            .sync_account_logged("auto_predict_maker_timeout_confirm")
            .await;
        if let Some(pos) = self.last_account.positions.iter().find(|p| {
            p.coin.eq_ignore_ascii_case(&mkt.coin)
                && ((is_long && p.szi > 0.0) || (!is_long && p.szi < 0.0))
                && p.szi.abs() * ref_px >= 10.0
        }) {
            return Ok(Some(if pos.entry_px > 0.0 {
                pos.entry_px
            } else {
                first_px
            }));
        }
        Ok(None)
    }
}
