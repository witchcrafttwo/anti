use super::*;

impl HlLiveManager {
    pub(super) async fn tick_live_funding(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
            return Ok(());
        }
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                let now_unix = unix_now_secs();
                let cd_left = FUNDING_SL_COOLDOWN_SECS
                    .saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[FR損切冷却中 {}分] {} 現在FR {:+.1}%（急騰損切後の再突入待機）",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.funding_apr_pct
                    ));
                    return Ok(());
                }
                let entry_apr = self.strategy_params.funding_entry_apr_pct;
                let peak_out_ok = funding_short_entry_allowed(
                    self.mn_candles.get(&mkt.coin).map(|v| v.as_slice()),
                    mkt.mark_px,
                );
                if mkt.funding_apr_pct >= entry_apr && !peak_out_ok {
                    self.last_status_message = Some(format!(
                        "[FR過熱待機中] {} FR年率 {:+.1}% ≥ {:.0}% だが EMA20 上側のためピークアウト待ち",
                        mkt.coin, mkt.funding_apr_pct, entry_apr
                    ));
                    return Ok(());
                }
                if mkt.funding_apr_pct >= entry_apr && peak_out_ok {
                    let safe_lev = self.leverage.clamp(1, 2);
                    let notional = (self.budget_usd * safe_lev as f64)
                        .min(self.last_account.account_value_usd * safe_lev as f64 * 0.90);
                    if notional >= 10.5 && self.daily_orders_placed < self.effective_max_daily_orders(config) {
                        let sz = notional / mkt.mark_px;
                        let sz_str = format_hl_size(sz, mkt.sz_decimals);
                        if sz_str != "0" {
                            let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
                            let wire = HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: false, // SHORT to collect positive funding
                                price: format_hl_price(mkt.mark_px * 0.994, mkt.sz_decimals),
                                size: sz_str,
                                reduce_only: false,
                                tif: "Ioc",
                            };
                            match self.client.place_order(&signer, &wire).await? {
                                HlOrderResult::Filled { total_sz, .. } if total_sz > 0.0 => {
                                    if !is_ioc_fill_complete(total_sz, req_sz, 0.95) {
                                        warn!(
                                            coin = %mkt.coin,
                                            filled_sz = total_sz,
                                            requested_sz = req_sz,
                                            "Funding IOC short entry only partially filled"
                                        );
                                    }
                                    self.daily_orders_placed += 1;
                                    self.live_fills_count += 1;
                                    self.last_status_message = Some(format!(
                                        "[FRショート構築] {} FR年率 {:+.1}% ≥ {:.0}% & EMA20下抜け → {}x ショート (${:.1}) / 防御SL +{:.1}%",
                                        mkt.coin,
                                        mkt.funding_apr_pct,
                                        entry_apr,
                                        safe_lev,
                                        notional,
                                        self.strategy_params.funding_sl_pct
                                    ));
                                    let _synced = self.sync_account_checked(config, markets, "directional").await;
                                }
                                HlOrderResult::Filled { .. } => {
                                    warn!(coin = %mkt.coin, "Funding IOC entry reported 0 filled size");
                                }
                                HlOrderResult::Resting { oid } => {
                                    warn!(
                                        coin = %mkt.coin,
                                        oid,
                                        "Funding IOC entry unexpectedly returned Resting; cancelling"
                                    );
                                    if let Err(err) = self
                                        .client
                                        .cancel_order(&signer, mkt.asset_index, oid)
                                        .await
                                    {
                                        warn!(coin = %mkt.coin, oid, error = %err, "Failed cancelling unexpected Resting FR order");
                                    }
                                }
                            }
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[FR待機中] {} 現在 FR年率 {:+.1}% < 参入基準 +{:.0}%（高金利発生を待機中）",
                        mkt.coin, mkt.funding_apr_pct, entry_apr
                    ));
                }
            }
            Some(pos) => {
                let exit_apr = self.strategy_params.funding_exit_apr_pct;
                if pos.szi > 0.0 {
                    warn!(
                        coin = %mkt.coin,
                        szi = pos.szi,
                        "Detected unexpected LONG position while running Funding Short strategy; closing"
                    );
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd +=
                            pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                        self.last_status_message = Some(format!(
                            "[FR想定外ロング決済] {} 不要ロング {:.4} を安全決済しました",
                            mkt.coin, pos.szi
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                    }
                } else if pos.szi < 0.0 {
                    let (should_exit, reason, sl_px) = check_funding_short_exit_with_params(
                        pos.entry_px,
                        mkt.mark_px,
                        mkt.funding_apr_pct,
                        &self.strategy_params,
                    );
                    if should_exit {
                        if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.live_realized_pnl_usd +=
                                pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                            if reason.contains("損切") {
                                self.trend_last_exit_unix = unix_now_secs();
                            }
                            self.last_status_message = Some(format!(
                                "[{reason}] {} FR年率 {:+.1}% | 建値 ${:.4} / 現在 ${:.4} / 防御SL ${:.4}",
                                mkt.coin, mkt.funding_apr_pct, pos.entry_px, mkt.mark_px, sl_px
                            ));
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                        } else {
                            warn!(
                                coin = %mkt.coin,
                                reason,
                                "Funding IOC close did not completely fill; will retry on next tick"
                            );
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                        }
                    } else {
                        self.last_status_message = Some(format!(
                            "[FR金利獲得中] {} ショート {:.4} | 現在FR {:+.1}% (決済<{:.1}% / SL ${:.4}) | 含み {:+.2}$",
                            mkt.coin, pos.szi.abs(), mkt.funding_apr_pct, exit_apr, sl_px, pos.unrealized_pnl_usd
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_trend(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
            return Ok(());
        }
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        // Refresh 1h candles at most once per 60s (or when symbol changes)
        if self.cached_candles_coin != mkt.coin
            || self.cached_candles.len() < 22
            || self.last_candles_at.elapsed() >= Duration::from_secs(60)
        {
            self.cached_candles = self.client.fetch_candles_1h(&mkt.coin, 48).await?;
            self.cached_candles_coin = mkt.coin.clone();
            self.last_candles_at = Instant::now();
        }

        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let Some(sig) = evaluate_trend_breakout(&self.cached_candles, mkt.mark_px) else {
                    self.last_status_message = Some(format!(
                        "[トレンド準備中] {} の 1時間足データを収集中...",
                        mkt.coin
                    ));
                    return Ok(());
                };
                let now_unix = unix_now_secs();
                let cd_secs = self.strategy_params.trend_cooldown_hours.saturating_mul(3600);
                let cooldown_left = cd_secs.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cooldown_left > 0 {
                    self.last_status_message = Some(format!(
                        "[トレンド冷却中 {}分] {} ${:.4} | 上抜 ${:.4} / 下抜 ${:.4}",
                        cooldown_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.high_20h,
                        sig.low_20h
                    ));
                    return Ok(());
                }

                if let Some(is_long) = sig.entry_is_long {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional = (self.budget_usd.min(self.last_account.account_value_usd * 0.90))
                        * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                    {
                        if self
                            .place_macro_ioc_order(&signer, &mkt, is_long, notional)
                            .await?
                        {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.trend_peak_px = mkt.mark_px;
                            self.last_status_message = Some(format!(
                                "[トレンド{}突入] {} {}x @ ${:.4} (${:.1}) | トレーリング {:.1}% / 損切 {:.1}%",
                                if is_long { "ロング" } else { "ショート" },
                                mkt.coin,
                                safe_lev,
                                mkt.mark_px,
                                notional,
                                self.strategy_params.trend_trail_pct,
                                self.strategy_params.trend_sl_pct
                            ));
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                            self.persist_live_state_checked(config, markets, "directional").await;
                        } else {
                            warn!(
                                coin = %mkt.coin,
                                is_long,
                                "Trend IOC entry did not fill; keeping cash state"
                            );
                            self.last_status_message = Some(format!(
                                "[トレンド未約定] {} {} IOC未約定のため待機継続",
                                mkt.coin,
                                if is_long { "ロング" } else { "ショート" }
                            ));
                        }
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[トレンド監視中] {} ${:.4} | 上抜ロング > ${:.4} / 下抜ショート < ${:.4} (EMA20 ${:.4})",
                        mkt.coin, mkt.mark_px, sig.high_20h, sig.low_20h, sig.ema_20
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                if self.trend_peak_px <= 0.0 {
                    self.trend_peak_px = pos.entry_px.max(mkt.mark_px);
                    if !is_long {
                        self.trend_peak_px = pos.entry_px.min(mkt.mark_px);
                    }
                }
                if (is_long && mkt.mark_px > self.trend_peak_px)
                    || (!is_long && mkt.mark_px < self.trend_peak_px)
                {
                    self.trend_peak_px = mkt.mark_px;
                    self.persist_live_state_checked(config, markets, "directional").await;
                }

                let st = evaluate_trend_exit_status(
                    is_long,
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    self.strategy_params.trend_trail_pct,
                    self.strategy_params.trend_sl_pct,
                );

                if st.should_exit {
                    let reason = st.reason;
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        let net_upnl = pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += net_upnl;
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = unix_now_secs();
                        self.last_status_message = Some(format!(
                            "[トレンド決済: {reason}] {} {} @ ${:.4} (確定 {:+.2}$ / 1時間冷却)",
                            mkt.coin,
                            if is_long { "LONG" } else { "SHORT" },
                            mkt.mark_px,
                            net_upnl
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    } else {
                        warn!(
                            coin = %mkt.coin,
                            reason,
                            "Trend IOC close did not confirm fill; retaining position for retry"
                        );
                        self.last_status_message = Some(format!(
                            "[トレンド決済待ち] {} {reason} IOC未約定・再試行中",
                            mkt.coin
                        ));
                        let _synced = self
                            .sync_account_checked(config, markets, "trend_close_retry")
                            .await;
                    }
                } else {
                    let stop_summary = if let Some(trail_px) = st.trail_stop_px {
                        format!(
                            "トレール利確 ${:.4} / 建値SL ${:.4}",
                            trail_px, st.effective_sl_px
                        )
                    } else {
                        format!(
                            "損切 ${:.4} (トレール未発動 / +{:.1}%到達 ${:.4} で建値SL+開始)",
                            st.effective_sl_px, TREND_TRAIL_ACTIVATE_PROFIT_PCT, st.activation_px
                        )
                    };
                    self.last_status_message = Some(format!(
                        "[トレンド{}保有中] {} {:.4} | 現在 ${:.4} (含み {:+.2}$) | {stop_summary}",
                        if is_long { "ロング" } else { "ショート" },
                        mkt.coin,
                        pos.szi.abs(),
                        mkt.mark_px,
                        pos.unrealized_pnl_usd,
                    ));
                }
            }
        }
        Ok(())
    }

    fn reset_auto_predict_to_cash(&mut self, set_cooldown_now: Option<u64>) {
        self.auto_predict_sub_mode = "cash".to_string();
        self.auto_predict_active_coin.clear();
        self.auto_predict_grid_half_pct = 0.0;
        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.grid_out_of_range_since_unix = None;
        self.tracked_orders.clear();
        self.directional_grid_bias = None;
        self.directional_grid_ema168 = None;
        self.auto_predict_unwind_started_unix = 0;
        self.auto_predict_unwind_order_oid = None;
        self.auto_predict_unwind_order_px = 0.0;
        if let Some(now_unix) = set_cooldown_now {
            self.auto_predict_last_switch_unix = now_unix;
        }
    }

    async fn step_auto_predict_soft_unwind(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        signer: &PrivateKeySigner,
        now_unix: u64,
    ) -> Result<()> {
        let pos = if !self.auto_predict_active_coin.is_empty() {
            self.last_account
                .positions
                .iter()
                .find(|p| {
                    p.coin.eq_ignore_ascii_case(&self.auto_predict_active_coin)
                        && p.szi.abs() > 1e-8
                })
                .cloned()
        } else {
            None
        }
        .or_else(|| {
            self.last_account
                .positions
                .iter()
                .find(|p| p.szi.abs() > 1e-8)
                .cloned()
        });

        let eq_now = self.last_account.account_value_usd;
        let eq_chg_pct = if self.auto_predict_grid_start_equity_usd > 0.0 && eq_now > 0.0 {
            (eq_now - self.auto_predict_grid_start_equity_usd)
                / self.auto_predict_grid_start_equity_usd
                * 100.0
        } else {
            0.0
        };
        let sl_breached = eq_chg_pct <= -self.strategy_params.auto_predict_grid_stop_pct;

        match evaluate_soft_unwind_action(
            pos.is_some(),
            sl_breached,
            self.auto_predict_unwind_started_unix,
            now_unix,
            AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS,
        ) {
            SoftUnwindAction::CompleteNoPosition => {
                let _cancelled = self.cancel_all_open_orders(markets).await?;
                let coin_lbl = self.auto_predict_active_coin.clone();
                self.reset_auto_predict_to_cash(Some(now_unix));
                self.last_status_message = Some(format!(
                    "[予測・ソフト撤退完了] {} 既存建玉のMaker決済完了 → 現金待機へ",
                    if coin_lbl.is_empty() {
                        &self.symbol
                    } else {
                        &coin_lbl
                    }
                ));
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
                return Ok(());
            }
            SoftUnwindAction::ForceIocStopLoss | SoftUnwindAction::ForceIocTimeout => {
                let reason = if sl_breached {
                    format!("安全SL到達 ({eq_chg_pct:+.1}%)")
                } else {
                    "Maker撤退20分タイムアウト".to_string()
                };
                let (_cancelled, _closed) = self.close_all_orders_and_positions(markets).await?;
                let synced = self
                    .sync_account_checked(config, markets, "auto_predict_soft_unwind_force")
                    .await;
                if !synced
                    || self
                        .last_account
                        .positions
                        .iter()
                        .any(|p| p.szi.abs() > 1e-8)
                {
                    warn!(
                        synced,
                        reason = %reason,
                        "AutoPredict soft unwind IOC fallback left residual position; retrying"
                    );
                    self.last_status_message = Some(format!(
                        "[予測・ソフト撤退 ({reason})] IOC再試行・約定確認待ち"
                    ));
                    return Ok(());
                }
                let coin_lbl = self.auto_predict_active_coin.clone();
                self.reset_auto_predict_to_cash(Some(now_unix));
                self.last_status_message = Some(format!(
                    "[予測・強制撤退完了: {reason}] {} → 現金待機へ",
                    if coin_lbl.is_empty() {
                        &self.symbol
                    } else {
                        &coin_lbl
                    }
                ));
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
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
        self.symbol = mkt.coin.clone();
        self.auto_predict_active_coin = mkt.coin.clone();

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
            let (_cancelled, _closed) = self.close_all_orders_and_positions(markets).await?;
            let synced = self
                .sync_account_checked(config, markets, "auto_predict_unwind_dust")
                .await;
            if synced
                && !self
                    .last_account
                    .positions
                    .iter()
                    .any(|x| x.szi.abs() > 1e-8)
            {
                self.reset_auto_predict_to_cash(Some(now_unix));
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
            }
            return Ok(());
        }

        let existing_open = self.auto_predict_unwind_order_oid.and_then(|oid| {
            self.last_open_orders
                .iter()
                .find(|o| o.oid == oid && o.coin.eq_ignore_ascii_case(&mkt.coin))
                .cloned()
        });
        let tick_tol = 10_f64.powi(-(mkt.sz_decimals as i32)) * 2.0;
        let keep_existing = existing_open.as_ref().is_some_and(|o| {
            let px_drift = ((o.limit_px - target_px) / target_px).abs();
            let sz_diff = (o.sz - p.szi.abs()).abs();
            px_drift <= 0.0025 && sz_diff <= tick_tol.max(1e-6)
        });

        let rem_secs = AUTO_PREDICT_SOFT_UNWIND_TIMEOUT_SECS
            .saturating_sub(now_unix.saturating_sub(self.auto_predict_unwind_started_unix));
        let rem_min = rem_secs.div_ceil(60);

        if keep_existing {
            self.last_status_message = Some(format!(
                "[予測・Maker縮小撤退中] {} {:.4} Reduce-Only 指値 @ ${:.4} (残り約{}分 / 期限切れ時IOC)",
                mkt.coin, p.szi.abs(), self.auto_predict_unwind_order_px, rem_min
            ));
            return Ok(());
        }

        let _cancelled = self.cancel_all_open_orders(markets).await?;
        self.auto_predict_unwind_order_oid = None;

        let mut order_px = target_px;
        let wire1 = HlOrderWire {
            asset: mkt.asset_index,
            is_buy: is_buy_close,
            price: format_hl_price(order_px, mkt.sz_decimals),
            size: sz_str.clone(),
            reduce_only: true,
            tif: "Alo",
        };
        let placed = match self.client.place_order(signer, &wire1).await {
            Ok(res) => Ok(res),
            Err(first_err) => {
                warn!(
                    coin = %mkt.coin,
                    error = %first_err,
                    "Reduce-Only Alo soft-unwind rejected; backing off 0.10%"
                );
                order_px = if is_buy_close {
                    base_px * 0.9990
                } else {
                    base_px * 1.0010
                };
                let wire2 = HlOrderWire {
                    asset: mkt.asset_index,
                    is_buy: is_buy_close,
                    price: format_hl_price(order_px, mkt.sz_decimals),
                    size: sz_str,
                    reduce_only: true,
                    tif: "Alo",
                };
                self.client.place_order(signer, &wire2).await
            }
        };

        match placed {
            Ok(HlOrderResult::Filled { total_sz, .. }) => {
                self.daily_orders_placed += 1;
                if total_sz > 0.0 {
                    self.live_fills_count += 1;
                }
                let synced = self
                    .sync_account_checked(config, markets, "auto_predict_soft_unwind_fill")
                    .await;
                if synced
                    && !self
                        .last_account
                        .positions
                        .iter()
                        .any(|x| x.szi.abs() > 1e-8)
                {
                    self.reset_auto_predict_to_cash(Some(now_unix));
                    self.last_status_message = Some(format!(
                        "[予測・ソフト撤退完了] {} Reduce-Only Maker約定 → 現金待機へ",
                        mkt.coin
                    ));
                }
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
            }
            Ok(HlOrderResult::Resting { oid }) => {
                self.daily_orders_placed += 1;
                self.auto_predict_unwind_order_oid = Some(oid);
                self.auto_predict_unwind_order_px = order_px;
                self.last_status_message = Some(format!(
                    "[予測・Maker縮小撤退中] {} {:.4} Reduce-Only 指値 @ ${:.4} (残り約{}分)",
                    mkt.coin, p.szi.abs(), order_px, rem_min
                ));
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
            }
            Err(err) => {
                warn!(
                    coin = %mkt.coin,
                    error = %err,
                    "Failed placing Reduce-Only Alo soft-unwind order; will retry next tick"
                );
                self.last_status_message = Some(format!(
                    "[予測・Maker撤退再試行中] {} 残り約{}分: {err:#}",
                    mkt.coin, rem_min
                ));
            }
        }
        Ok(())
    }

    /// Cancels all grid orders cleanly and starts a up-to-20m Reduce-Only Maker unwind if a position remains.
    /// Returns `Ok(true)` if soft unwind is active (`"unwinding"`), or `Ok(false)` if already flat & reset to `"cash"`.
    async fn begin_auto_predict_soft_unwind(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
        signer: &PrivateKeySigner,
        now_unix: u64,
        reason: &str,
        set_cooldown_when_flat: bool,
    ) -> Result<bool> {
        let _cancelled = self.cancel_all_open_orders(markets).await?;
        let synced = self
            .sync_account_checked(config, markets, "auto_predict_soft_unwind_begin")
            .await;
        let has_pos = self
            .last_account
            .positions
            .iter()
            .any(|p| p.szi.abs() > 1e-8);
        if !synced {
            self.last_status_message = Some(format!(
                "[予測・グリッド終了待機] 口座同期確認待ちのため再試行 ({reason})"
            ));
            return Ok(true);
        }
        if !has_pos {
            self.reset_auto_predict_to_cash(if set_cooldown_when_flat {
                Some(now_unix)
            } else {
                None
            });
            self.persist_live_state_checked(config, markets, "directional")
                .await;
            return Ok(false);
        }
        self.auto_predict_sub_mode = "unwinding".to_string();
        self.auto_predict_grid_half_pct = 0.0;
        self.grid_lower_usd = None;
        self.grid_upper_usd = None;
        self.grid_out_of_range_since_unix = None;
        self.tracked_orders.clear();
        self.directional_grid_bias = None;
        self.directional_grid_ema168 = None;
        self.auto_predict_unwind_started_unix = now_unix;
        self.auto_predict_unwind_order_oid = None;
        self.auto_predict_unwind_order_px = 0.0;
        self.persist_live_state_checked(config, markets, "directional")
            .await;
        self.step_auto_predict_soft_unwind(config, markets, signer, now_unix)
            .await?;
        Ok(true)
    }

    pub(super) async fn tick_live_auto_predict(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let eval = evaluate_auto_predict(markets, &self.mn_candles, &self.strategy_params);
        self.last_auto_predict_eval = eval.clone();

        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let base_eq = if self.last_account.account_value_usd > 0.0 {
            self.budget_usd
                .min(self.last_account.account_value_usd * 0.90)
        } else {
            self.budget_usd
        };

        if self.auto_predict_sub_mode == "trend" {
            let active_coin = self.auto_predict_active_coin.clone();
            let existing = if active_coin.is_empty() {
                None
            } else {
                self.last_account
                    .positions
                    .iter()
                    .find(|p| p.coin.eq_ignore_ascii_case(&active_coin) && p.szi.abs() > 1e-8)
                    .cloned()
            };
            if let Some(pos) = existing {
                if let Some(mkt) = markets.get(&pos.coin).cloned() {
                    let is_long = pos.szi > 0.0;
                    if self.trend_peak_px <= 0.0 {
                        self.trend_peak_px = if is_long {
                            pos.entry_px.max(mkt.mark_px)
                        } else {
                            pos.entry_px.min(mkt.mark_px)
                        };
                    }
                    if (is_long && mkt.mark_px > self.trend_peak_px)
                        || (!is_long && mkt.mark_px < self.trend_peak_px)
                    {
                        self.trend_peak_px = mkt.mark_px;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                    let sl_pct = if self.auto_predict_sl_pct > 0.0 {
                        self.auto_predict_sl_pct
                    } else {
                        2.5
                    };
                    let trail_pct = if self.auto_predict_trail_pct > 0.0 {
                        self.auto_predict_trail_pct
                    } else {
                        3.2
                    };
                    let st = evaluate_trend_exit_status(
                        is_long,
                        pos.entry_px,
                        self.trend_peak_px,
                        mkt.mark_px,
                        trail_pct,
                        sl_pct,
                    );
                    if st.should_exit {
                        let reason = st.reason;
                        let closed = self.close_single_position_ioc(&signer, &mkt, &pos).await?;
                        if closed {
                            let net_upnl = pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.live_realized_pnl_usd += net_upnl;
                            self.trend_peak_px = 0.0;
                            self.reset_auto_predict_to_cash(Some(now_unix));
                            self.last_status_message = Some(format!(
                                "[予測・トレンド決済: {reason}] {} {} @ ${:.4} (確定目安 {:+.2}$) → 現金待機へ",
                                mkt.coin,
                                if is_long { "LONG" } else { "SHORT" },
                                mkt.mark_px,
                                net_upnl
                            ));
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                            self.persist_live_state_checked(config, markets, "directional").await;
                        } else {
                            warn!(
                                coin = %mkt.coin,
                                reason,
                                "AutoPredict trend IOC close failed; keeping position managed for retry"
                            );
                            self.last_status_message = Some(format!(
                                "[予測・トレンド決済待ち] {} {reason} IOC未約定・建玉維持して再試行中",
                                mkt.coin
                            ));
                            let _synced = self
                                .sync_account_checked(config, markets, "auto_predict_trend_close_retry")
                                .await;
                        }
                    } else {
                        let stop_summary = if let Some(trail_px) = st.trail_stop_px {
                            format!(
                                "トレール利確 ${:.4} / 建値SL ${:.4}",
                                trail_px, st.effective_sl_px
                            )
                        } else {
                            format!(
                                "損切 ${:.4} (トレール未発動 / +{:.1}%到達 ${:.4} で建値SL+開始)",
                                st.effective_sl_px, TREND_TRAIL_ACTIVATE_PROFIT_PCT, st.activation_px
                            )
                        };
                        self.last_status_message = Some(format!(
                            "[予測・トレンド{}保有中] {} {:.4} | 現在 ${:.4} (含み {:+.2}$) | {stop_summary}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            pos.szi.abs(),
                            mkt.mark_px,
                            pos.unrealized_pnl_usd,
                        ));
                    }
                    return Ok(());
                }
            } else {
                self.trend_peak_px = 0.0;
                self.reset_auto_predict_to_cash(Some(now_unix));
                self.persist_live_state_checked(config, markets, "directional").await;
            }
        }

        if self.auto_predict_sub_mode == "unwinding" {
            self.step_auto_predict_soft_unwind(config, markets, &signer, now_unix)
                .await?;
            return Ok(());
        }

        let cd_secs = (self.strategy_params.auto_predict_cooldown_hours as u64).saturating_mul(3600);
        let can_switch = self.auto_predict_last_switch_unix == 0
            || now_unix.saturating_sub(self.auto_predict_last_switch_unix) >= cd_secs;

        if matches!(
            self.auto_predict_sub_mode.as_str(),
            "grid" | "directional_grid"
        ) {
            let is_dir_sub = self.auto_predict_sub_mode == "directional_grid";
            if !self.auto_predict_active_coin.is_empty() {
                self.symbol = self.auto_predict_active_coin.clone();
            }
            let eq_now = self.last_account.account_value_usd;
            let eq_chg_pct = if self.auto_predict_grid_start_equity_usd > 0.0 && eq_now > 0.0 {
                (eq_now - self.auto_predict_grid_start_equity_usd)
                    / self.auto_predict_grid_start_equity_usd
                    * 100.0
            } else {
                0.0
            };
            let mark_px = markets
                .get(&self.symbol)
                .map(|m| m.mark_px)
                .unwrap_or(0.0);
            let drift_pct = if self.auto_predict_grid_center > 0.0 && mark_px > 0.0 {
                ((mark_px - self.auto_predict_grid_center) / self.auto_predict_grid_center).abs()
                    * 100.0
            } else {
                0.0
            };
            let active_half_pct = if self.auto_predict_grid_half_pct > 0.0 {
                self.auto_predict_grid_half_pct
            } else if is_dir_sub {
                7.0
            } else {
                4.5
            };
            let max_drift_pct = active_half_pct + 0.5;

            // Immediate hard IOC exit only on SL / range-drift breach
            if eq_chg_pct <= -self.strategy_params.auto_predict_grid_stop_pct
                || drift_pct > max_drift_pct
            {
                let (_cancelled, _closed) = self.close_all_orders_and_positions(markets).await?;
                let synced = self
                    .sync_account_checked(config, markets, "auto_predict_grid_exit")
                    .await;
                if !synced
                    || self
                        .last_account
                        .positions
                        .iter()
                        .any(|p| p.szi.abs() > 1e-8)
                {
                    warn!(
                        synced,
                        "AutoPredict grid SL exit left residual position; retrying next tick"
                    );
                    self.last_status_message = Some(
                        "[予測・グリッドSL撤退中] 全建玉の決済確認待ち・再試行します"
                            .to_string(),
                    );
                    return Ok(());
                }
                let exited_coin = self.symbol.clone();
                let kind_lbl = if is_dir_sub { "方向限定グリッド" } else { "静穏グリッド" };
                self.reset_auto_predict_to_cash(Some(now_unix));
                self.last_status_message = Some(format!(
                    "[予測・{kind_lbl}SL撤退] {exited_coin} 損益 {eq_chg_pct:+.1}% / 中心乖離 {drift_pct:.1}% → 現金待機"
                ));
                self.persist_live_state_checked(config, markets, "directional")
                    .await;
                return Ok(());
            }

            let shield_paused =
                self.crash_shield_eval.active || self.crash_shield_eval.squeeze_active;
            let same_phase_valid = if is_dir_sub {
                eval.phase == "DIRECTIONAL_GRID"
                    && self.strategy_params.auto_predict_allow_directional_grid
                    && !shield_paused
                    && eval.best_directional_grid.as_ref().is_some_and(|dg| {
                        let next_bias = if dg.is_long {
                            GridDirectionBias::LongOnly
                        } else {
                            GridDirectionBias::ShortOnly
                        };
                        dg.coin.eq_ignore_ascii_case(&self.symbol)
                            && self.directional_grid_bias == Some(next_bias)
                    })
            } else {
                eval.phase == "CALM_GRID"
                    && self.strategy_params.auto_predict_allow_calm_grid
                    && eval
                        .best_grid
                        .as_ref()
                        .is_some_and(|bg| bg.coin.eq_ignore_ascii_case(&self.symbol))
            };

            if same_phase_valid {
                self.tick_live_grid(config, markets).await?;
                return Ok(());
            }

            // Phase changed (non-SL): attempt soft Maker reduce-only landing first (up to 20m)
            let enter_trend_immediately = eval.best_trend.is_some() && can_switch;
            let still_unwinding = self
                .begin_auto_predict_soft_unwind(
                    config,
                    markets,
                    &signer,
                    now_unix,
                    &eval.phase,
                    !enter_trend_immediately,
                )
                .await?;
            if still_unwinding || !enter_trend_immediately {
                return Ok(());
            }
        }

        if let (Some(cand), true) = (eval.best_trend.as_ref(), can_switch) {
            if let Some(mkt) = markets.get(&cand.coin).cloned() {
                if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
                    return Ok(());
                }
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    .min(mkt.max_leverage.max(1));
                let eff_lev = auto_predict_effective_leverage(
                    self.strategy_params.auto_predict_risk_pct,
                    cand.sl_pct,
                    safe_lev,
                );
                let target_notional = base_eq * eff_lev * 0.92;
                if target_notional >= 10.5
                    && self.daily_orders_placed < self.effective_max_daily_orders(config)
                {
                    let sz_str = format_hl_size(target_notional / mkt.mark_px, mkt.sz_decimals);
                    if is_valid_hl_order_size(&sz_str) {
                        self.client
                            .update_leverage(&signer, mkt.asset_index, true, safe_lev)
                            .await
                            .context("Failed setting AutoPredict trend leverage")?;
                        if let Some(fill_px) = self
                            .place_post_only_entry_with_timeout(
                                &signer,
                                &mkt,
                                cand.is_long,
                                target_notional,
                                20,
                            )
                            .await?
                        {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.auto_predict_sub_mode = "trend".to_string();
                            self.auto_predict_active_coin = cand.coin.clone();
                            self.symbol = cand.coin.clone();
                            self.trend_peak_px = fill_px;
                            self.auto_predict_sl_pct = cand.sl_pct;
                            self.auto_predict_trail_pct = cand.trail_pct;
                            self.grid_lower_usd = None;
                            self.grid_upper_usd = None;
                            self.grid_out_of_range_since_unix = None;
                            self.tracked_orders.clear();
                            self.auto_predict_last_switch_unix = now_unix;
                            self.auto_predict_switches = self.auto_predict_switches.saturating_add(1);
                            self.last_status_message = Some(format!(
                                "[予測・トレンド{}突入 (Post-Only Maker)] {} 実効{:.2}x (${:.1} @ ${:.4}) | ATR損切 -{:.1}%・建値(+1.5%で開始)+トレール -{:.1}%",
                                if cand.is_long { "ロング" } else { "ショート" },
                                mkt.coin,
                                eff_lev,
                                target_notional,
                                fill_px,
                                cand.sl_pct,
                                cand.trail_pct
                            ));
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                            self.persist_live_state_checked(config, markets, "directional").await;
                        } else {
                            self.reset_auto_predict_to_cash(Some(now_unix));
                            self.last_status_message = Some(format!(
                                "[予測・Maker見送り] {} {} は20秒以内にPost-Only約定しなかったため見送り（Taker追従回避）",
                                mkt.coin,
                                if cand.is_long { "ロング" } else { "ショート" }
                            ));
                            self.persist_live_state_checked(config, markets, "directional").await;
                        }
                        return Ok(());
                    }
                }
            }
        } else if eval.phase == "CALM_GRID" && self.strategy_params.auto_predict_allow_calm_grid {
            if let Some(bg) = eval.best_grid.as_ref() {
                if self.auto_predict_sub_mode != "grid" && can_switch {
                    if let Some(mkt) = markets.get(&bg.coin).cloned() {
                        let grid_lev = self
                            .leverage
                            .clamp(1, 2)
                            .min(mkt.max_leverage.max(1));
                        let (preset_id, half_pct, target_rungs) = resolve_calm_grid_atr_spec(
                            (bg.atr_14_pct > 0.0).then_some(bg.atr_14_pct),
                        );
                        if let Some((rungs, order_sz)) = select_feasible_hl_grid_rungs(
                            &mkt.coin,
                            base_eq,
                            grid_lev,
                            target_rungs,
                            half_pct,
                            mkt.mid_px,
                            mkt.sz_decimals,
                        ) {
                            let _cancelled = self.cancel_all_open_orders(markets).await?;
                            self.client
                                .update_leverage(&signer, mkt.asset_index, true, grid_lev)
                                .await
                                .context("Failed setting AutoPredict grid leverage")?;
                            self.symbol = mkt.coin.clone();
                            let lower = mkt.mid_px * (1.0 - half_pct / 100.0);
                            let upper = mkt.mid_px * (1.0 + half_pct / 100.0);
                            self.grid_lower_usd = Some(lower);
                            self.grid_upper_usd = Some(upper);
                            self.grid_out_of_range_since_unix = None;
                            self.grid_count = rungs;
                            self.order_size = order_sz;
                            self.directional_grid_bias = None;
                            self.directional_grid_ema168 = None;
                            let (buys, sells) = self
                                .populate_grid_orders(config, &mkt, lower, upper, rungs, order_sz)
                                .await?;
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                            self.auto_predict_sub_mode = "grid".to_string();
                            self.auto_predict_active_coin = mkt.coin.clone();
                            self.auto_predict_grid_center = mkt.mark_px;
                            self.auto_predict_grid_half_pct = half_pct;
                            self.auto_predict_grid_start_equity_usd =
                                self.last_account.account_value_usd;
                            self.auto_predict_last_switch_unix = now_unix;
                            self.auto_predict_switches = self.auto_predict_switches.saturating_add(1);
                            self.last_status_message = Some(format!(
                                "[予測・静穏グリッド開始] {} {}x {} ±{:.0}% ({rungs}本 / 買{buys}・売{sells}本 | ATR {:.2}% | 安全SL -{:.1}%)",
                                mkt.coin,
                                grid_lev,
                                preset_id,
                                half_pct,
                                bg.atr_14_pct,
                                self.strategy_params.auto_predict_grid_stop_pct
                            ));
                            self.persist_live_state_checked(config, markets, "directional").await;
                            return Ok(());
                        } else {
                            self.last_status_message = Some(format!(
                                "[予測・静穏レンジ] {} 候補も運用予算 ${:.0} が4本グリッド最小額未満のため現金待機",
                                mkt.coin, base_eq
                            ));
                            return Ok(());
                        }
                    }
                }
            }
        } else if eval.phase == "DIRECTIONAL_GRID"
            && self.strategy_params.auto_predict_allow_directional_grid
            && !self.crash_shield_eval.active
            && !self.crash_shield_eval.squeeze_active
        {
            if let Some(dg) = eval.best_directional_grid.as_ref() {
                if self.auto_predict_sub_mode != "directional_grid" && can_switch {
                    if let Some(mkt) = markets.get(&dg.coin).cloned() {
                        let grid_lev = self
                            .leverage
                            .clamp(1, 2)
                            .min(mkt.max_leverage.max(1));
                        let half_pct = 7.0;
                        if let Some((rungs, order_sz)) = select_feasible_hl_grid_rungs(
                            &mkt.coin,
                            base_eq,
                            grid_lev,
                            10,
                            half_pct,
                            mkt.mid_px,
                            mkt.sz_decimals,
                        ) {
                            let bias = if dg.is_long {
                                GridDirectionBias::LongOnly
                            } else {
                                GridDirectionBias::ShortOnly
                            };
                            let _cancelled = self.cancel_all_open_orders(markets).await?;
                            self.client
                                .update_leverage(&signer, mkt.asset_index, true, grid_lev)
                                .await
                                .context("Failed setting AutoPredict directional grid leverage")?;
                            self.symbol = mkt.coin.clone();
                            let lower = mkt.mid_px * (1.0 - half_pct / 100.0);
                            let upper = mkt.mid_px * (1.0 + half_pct / 100.0);
                            self.grid_lower_usd = Some(lower);
                            self.grid_upper_usd = Some(upper);
                            self.grid_out_of_range_since_unix = None;
                            self.grid_count = rungs;
                            self.order_size = order_sz;
                            self.directional_grid_bias = Some(bias);
                            self.directional_grid_ema168 = Some(dg.ema_168);
                            let (buys, sells) = self
                                .populate_grid_orders_with_opts(
                                    config, &mkt, lower, upper, rungs, order_sz, false, bias,
                                )
                                .await?;
                            let _synced = self.sync_account_checked(config, markets, "directional").await;
                            self.auto_predict_sub_mode = "directional_grid".to_string();
                            self.auto_predict_active_coin = mkt.coin.clone();
                            self.auto_predict_grid_center = mkt.mark_px;
                            self.auto_predict_grid_half_pct = half_pct;
                            self.auto_predict_grid_start_equity_usd =
                                self.last_account.account_value_usd;
                            self.auto_predict_last_switch_unix = now_unix;
                            self.auto_predict_switches = self.auto_predict_switches.saturating_add(1);
                            self.last_status_message = Some(format!(
                                "[予測・方向限定グリッド開始 (Maker)] {} {} {}x ±7.0% ({rungs}本 / 買{buys}・売{sells}本 | 安全SL -{:.1}%)",
                                mkt.coin,
                                bias.label(),
                                grid_lev,
                                self.strategy_params.auto_predict_grid_stop_pct
                            ));
                            self.persist_live_state_checked(config, markets, "directional").await;
                            return Ok(());
                        } else {
                            self.last_status_message = Some(format!(
                                "[予測・方向限定グリッド] {} 候補も運用予算 ${:.0} が最小グリッド額未満のため現金待機",
                                mkt.coin, base_eq
                            ));
                            return Ok(());
                        }
                    }
                }
            }
        }

        self.last_status_message = Some(format!(
            "[予測モード: {}] {}",
            eval.phase_label, eval.reason
        ));
        Ok(())
    }

    pub(super) async fn tick_live_macro_trend(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;

        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message = Some(format!(
                "[長期マクロ順張り 準備中] {} の 1時間足 (338本) を取得中...",
                mkt.coin
            ));
            return Ok(());
        };
        let Some(sig) =
            evaluate_macro_tsmom_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            self.last_status_message = Some(format!(
                "[長期マクロ順張り 準備中] {} の 1時間足履歴が不足しています",
                mkt.coin
            ));
            return Ok(());
        };

        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let now_unix = unix_now_secs();
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let cd_secs = self.strategy_params.macro_cooldown_hours.saturating_mul(3600);
                let cd_left = cd_secs.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    let hrs = cd_left / 3600;
                    let mins = (cd_left % 3600) / 60;
                    self.last_status_message = Some(format!(
                        "[長期マクロ順張り ブレーキ冷却中 {}h{:02}m] {} ${:.4} | 7d {:+.1}% / 14d {:+.1}%",
                        hrs, mins, mkt.coin, mkt.mark_px, sig.ret_7d_pct, sig.ret_14d_pct
                    ));
                    return Ok(());
                }
                if let Some(dir) = sig.signal_dir {
                    let is_long = dir > 0;
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, is_long, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.trend_peak_px = mkt.mark_px;
                        let (_, _, stop_px) = check_macro_trend_exit_with_params(
                            is_long,
                            mkt.mark_px,
                            mkt.mark_px,
                            mkt.mark_px,
                            &self.strategy_params,
                        );
                        self.last_status_message = Some(format!(
                            "[長期マクロ順張り {}開始] {} {}x @ ${:.4} (${:.1}) | 7d {:+.1}% / 14d {:+.1}% | 防御SL ${:.4}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            safe_lev,
                            mkt.mark_px,
                            notional,
                            sig.ret_7d_pct,
                            sig.ret_14d_pct,
                            stop_px
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[長期マクロ順張り 待機中] {} ${:.4} | 7d {:+.1}% / 14d {:+.1}% (両指標 ±{:.1}%超で突入)",
                        mkt.coin, mkt.mark_px, sig.ret_7d_pct, sig.ret_14d_pct, self.strategy_params.macro_threshold_pct
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                let cur_dir: i8 = if is_long { 1 } else { -1 };
                if self.trend_peak_px <= 0.0 {
                    self.trend_peak_px = if is_long {
                        pos.entry_px.max(mkt.mark_px)
                    } else {
                        pos.entry_px.min(mkt.mark_px)
                    };
                }
                if (is_long && mkt.mark_px > self.trend_peak_px)
                    || (!is_long && mkt.mark_px < self.trend_peak_px)
                {
                    self.trend_peak_px = mkt.mark_px;
                }

                // 1. Protective brake: custom hard SL or wide trailing stop
                let (should_brake, brake_reason, stop_px) = check_macro_trend_exit_with_params(
                    is_long,
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    &self.strategy_params,
                );
                if should_brake {
                    if self
                        .close_single_position_ioc(&signer, &mkt, &pos)
                        .await?
                    {
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[長期マクロ順張り {brake_reason}] {} @ ${:.4} (確定 {:+.2}$ / {}h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd, self.strategy_params.macro_cooldown_hours
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                    return Ok(());
                }

                // 2. Normal 7d + 14d macro reversal flip
                if let Some(target_dir) = sig.signal_dir {
                    if target_dir != cur_dir
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                    {
                        let closed_ok = self
                            .close_single_position_ioc(&signer, &mkt, &pos)
                            .await?;
                        if !closed_ok {
                            warn!(
                                coin = %mkt.coin,
                                "MacroTrend close IOC did not confirm fill before flip; deferring reverse leg"
                            );
                            let _synced = self
                                .sync_account_checked(config, markets, "macro_trend_close_defer")
                                .await;
                            return Ok(());
                        }
                        let synced = self
                            .sync_account_checked(config, markets, "macro_trend_flip_sync")
                            .await;
                        if !synced {
                            warn!(
                                coin = %mkt.coin,
                                "MacroTrend account sync failed after close IOC; deferring reverse leg"
                            );
                            self.trend_peak_px = 0.0;
                            self.last_status_message = Some(format!(
                                "[長期マクロ順張り 同期失敗] {} 決済後の口座確認に失敗したため反転発注を保留",
                                mkt.coin
                            ));
                            self.persist_live_state_checked(config, markets, "directional").await;
                            return Ok(());
                        }
                        let new_is_long = target_dir > 0;
                        let notional =
                            self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                                * (safe_lev as f64);
                        let entered_reverse = notional >= 10.5
                            && self.daily_orders_placed < self.effective_max_daily_orders(config)
                            && self
                                .place_macro_ioc_order(&signer, &mkt, new_is_long, notional)
                                .await?;
                        if entered_reverse {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            self.trend_peak_px = mkt.mark_px;
                            self.last_status_message = Some(format!(
                                "[長期マクロ順張り 反転→{}] {} {}x @ ${:.4} | 7d {:+.1}% / 14d {:+.1}%",
                                if new_is_long { "ロング" } else { "ショート" },
                                mkt.coin,
                                safe_lev,
                                mkt.mark_px,
                                sig.ret_7d_pct,
                                sig.ret_14d_pct
                            ));
                        } else {
                            self.trend_peak_px = 0.0;
                            self.last_status_message = Some(format!(
                                "[長期マクロ順張り 決済完了（反転見送り）] {} → {} 反転IOC未約定/スキップ | 7d {:+.1}% / 14d {:+.1}%",
                                mkt.coin,
                                if new_is_long { "LONG" } else { "SHORT" },
                                sig.ret_7d_pct,
                                sig.ret_14d_pct
                            ));
                        }
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                        return Ok(());
                    }
                }
                self.last_status_message = Some(format!(
                    "[長期マクロ順張り {}保有中] {} {:.4} (含み {:+.2}$) | 7d {:+.1}% / 14d {:+.1}% | 防御ストップ ${:.4}",
                    if cur_dir > 0 { "ロング" } else { "ショート" },
                    mkt.coin,
                    pos.szi.abs(),
                    pos.unrealized_pnl_usd,
                    sig.ret_7d_pct,
                    sig.ret_14d_pct,
                    stop_px
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_wick_catcher(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        if !mkt.mark_px.is_finite() || mkt.mark_px <= 0.0 {
            return Ok(());
        }
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                let Some(bars) = self.mn_candles.get(&mkt.coin) else {
                    self.last_status_message =
                        Some(format!("[ヒゲ刈り準備中] {} の 1時間足取得待ち...", mkt.coin));
                    return Ok(());
                };
                let Some(sig) =
                    evaluate_wick_catcher_with_params(bars, mkt.mark_px, &self.strategy_params)
                else {
                    return Ok(());
                };
                let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り冷却中 {}分] {} ${:.4} (1h前比 {:+.2}%)",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.drop_pct
                    ));
                    return Ok(());
                }
                if sig.trigger_buy {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, true, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.strategy_entry_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[ヒゲ刈り突入] {} LONG {}x @ ${:.4} (急落 {:+.2}% 検知 | 利確+2.5% / 損切-3.0% / 6h撤退)",
                            mkt.coin, safe_lev, mkt.mark_px, sig.drop_pct
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り待ち伏せ中 (現金100%)] {} ${:.4} (1h前比 {:+.2}% / 発動条件 ≤ -{:.1}%)",
                        mkt.coin, mkt.mark_px, sig.drop_pct, self.strategy_params.wick_drop_pct
                    ));
                }
            }
            Some(pos) => {
                if pos.szi < 0.0 {
                    warn!(
                        coin = %mkt.coin,
                        szi = pos.szi,
                        "WickCatcher detected unexpected short position; closing"
                    );
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        let net_upnl = pos.unrealized_pnl_usd - pos.cum_funding_since_open;
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += net_upnl;
                        self.strategy_entry_unix = 0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[ヒゲ刈り想定外ショート解消] {} @ ${:.4} (確定 {:+.2}$)",
                            mkt.coin, mkt.mark_px, net_upnl
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                    return Ok(());
                }
                if self.strategy_entry_unix == 0 {
                    self.strategy_entry_unix = now_unix;
                }
                let held = now_unix.saturating_sub(self.strategy_entry_unix);
                let (should_exit, reason, tp_px, sl_px) = check_wick_exit_with_params(
                    pos.entry_px,
                    mkt.mark_px,
                    held,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.strategy_entry_unix = 0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[ヒゲ刈り決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 2h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[ヒゲ刈り保有中 {}分] {} LONG (含み {:+.2}$) | 利確 ${:.4} / 損切 ${:.4}",
                        held / 60,
                        mkt.coin,
                        pos.unrealized_pnl_usd,
                        tp_px,
                        sl_px
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_dip_buyer(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message = Some(format!(
                "[上昇押し目買い 準備中] {} の 1時間足 (65本) 取得待ち...",
                mkt.coin
            ));
            return Ok(());
        };
        let Some(sig) =
            evaluate_dip_buyer_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            return Ok(());
        };
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                self.trend_peak_px = 0.0;
                let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[押し目買い冷却中 {}分] {} ${:.4} | EMA60 ${:.4} / RSI {:.1}",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.ema_60,
                        sig.rsi_14
                    ));
                    return Ok(());
                }
                if sig.trigger_buy {
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, true, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.trend_peak_px = mkt.mark_px;
                        self.last_status_message = Some(format!(
                            "[上昇押し目買い突入] {} LONG {}x @ ${:.4} | EMA60 ${:.4} / RSI {:.1}",
                            mkt.coin, safe_lev, mkt.mark_px, sig.ema_60, sig.rsi_14
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else if !sig.uptrend {
                    self.last_status_message = Some(format!(
                        "[押し目買い 防衛待機 (下落相場)] {} ${:.4} ≤ EMA60 ${:.4} (RSI {:.1})",
                        mkt.coin, mkt.mark_px, sig.ema_60, sig.rsi_14
                    ));
                } else {
                    self.last_status_message = Some(format!(
                        "[上昇押し目待ち] {} ${:.4} > EMA60 ${:.4} | RSI {:.1} (≤35反発で突入)",
                        mkt.coin, mkt.mark_px, sig.ema_60, sig.rsi_14
                    ));
                }
            }
            Some(pos) => {
                if self.trend_peak_px <= 0.0 || mkt.mark_px > self.trend_peak_px {
                    self.trend_peak_px = pos.entry_px.max(mkt.mark_px);
                }
                let (should_exit, reason, trail_px, hard_px) = check_dip_buyer_exit_with_params(
                    pos.entry_px,
                    self.trend_peak_px,
                    mkt.mark_px,
                    sig.rsi_14,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.trend_peak_px = 0.0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[押し目買い決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 2h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[押し目買い保有中] {} LONG (含み {:+.2}$) | RSI {:.1} (≥68利確) / トレール ${:.4} / 損切 ${:.4}",
                        mkt.coin, pos.unrealized_pnl_usd, sig.rsi_14, trail_px, hard_px
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_bb_reversion(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let Some(bars) = self.mn_candles.get(&mkt.coin) else {
            self.last_status_message =
                Some(format!("[BB逆張り準備中] {} の 1時間足取得待ち...", mkt.coin));
            return Ok(());
        };
        let Some(sig) =
            evaluate_bb_reversion_with_params(bars, mkt.mark_px, &self.strategy_params)
        else {
            return Ok(());
        };
        let existing = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .cloned();

        match existing {
            None => {
                let cd_left = 3600u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
                if cd_left > 0 {
                    self.last_status_message = Some(format!(
                        "[BB逆張り冷却中 {}分] {} ${:.4} | 下限 ${:.4} / 中央 ${:.4} / 上限 ${:.4}",
                        cd_left.div_ceil(60),
                        mkt.coin,
                        mkt.mark_px,
                        sig.lower_bb,
                        sig.sma_20,
                        sig.upper_bb
                    ));
                    return Ok(());
                }
                if let Some(dir) = sig.entry_dir {
                    let is_long = dir > 0;
                    let safe_lev = self
                        .leverage
                        .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                        .min(mkt.max_leverage.max(1));
                    let notional =
                        self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                            * (safe_lev as f64);
                    if notional >= 10.5
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                        && self
                            .place_macro_ioc_order(&signer, &mkt, is_long, notional)
                            .await?
                    {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.strategy_entry_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[BB 2.2σ 逆張り{}突入] {} {}x @ ${:.4} | 目標SMA20 ${:.4} / RSI {:.1}",
                            if is_long { "ロング" } else { "ショート" },
                            mkt.coin,
                            safe_lev,
                            mkt.mark_px,
                            sig.sma_20,
                            sig.rsi_14
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[BB 2.2σ 監視中] {} ${:.4} | L<${:.4} / 中央 ${:.4} / S>${:.4} (RSI {:.1})",
                        mkt.coin, mkt.mark_px, sig.lower_bb, sig.sma_20, sig.upper_bb, sig.rsi_14
                    ));
                }
            }
            Some(pos) => {
                let is_long = pos.szi > 0.0;
                if self.strategy_entry_unix == 0 {
                    self.strategy_entry_unix = now_unix;
                }
                let held = now_unix.saturating_sub(self.strategy_entry_unix);
                let (should_exit, reason) = check_bb_reversion_exit_with_params(
                    is_long,
                    pos.entry_px,
                    mkt.mark_px,
                    sig.sma_20,
                    held,
                    &self.strategy_params,
                );
                if should_exit {
                    if self.close_single_position_ioc(&signer, &mkt, &pos).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                        self.strategy_entry_unix = 0;
                        self.trend_last_exit_unix = now_unix;
                        self.last_status_message = Some(format!(
                            "[BB逆張り決済: {reason}] {} @ ${:.4} (確定 {:+.2}$ / 1h冷却)",
                            mkt.coin, mkt.mark_px, pos.unrealized_pnl_usd
                        ));
                        let _synced = self.sync_account_checked(config, markets, "directional").await;
                        self.persist_live_state_checked(config, markets, "directional").await;
                    }
                } else {
                    self.last_status_message = Some(format!(
                        "[BB逆張り{}保有中] {} (含み {:+.2}$) | 回帰目標 SMA20 ${:.4} / 損切 2.5%",
                        if is_long { "L" } else { "S" },
                        mkt.coin,
                        pos.unrealized_pnl_usd,
                        sig.sma_20
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_pair_trade(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let alt_coin = resolve_pair_alt_coin(&self.symbol).to_string();
        let (Some(alt_mkt), Some(btc_mkt)) =
            (markets.get(&alt_coin).cloned(), markets.get("BTC").cloned())
        else {
            return Ok(());
        };
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let (Some(alt_bars), Some(btc_bars)) =
            (self.mn_candles.get(&alt_coin), self.mn_candles.get("BTC"))
        else {
            self.last_status_message = Some(format!(
                "[ペアトレード準備中] {alt_coin}/BTC の 72h 履歴取得待ち..."
            ));
            return Ok(());
        };
        let Some(sig) = evaluate_pair_spread_with_params(
            alt_bars,
            btc_bars,
            alt_mkt.mark_px,
            btc_mkt.mark_px,
            &self.strategy_params,
        ) else {
            return Ok(());
        };

        let alt_pos = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&alt_coin))
            .cloned();
        let btc_pos = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case("BTC"))
            .cloned();

        if alt_pos.is_none() && btc_pos.is_none() {
            let cd_left = 7200u64.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix));
            if cd_left > 0 {
                self.last_status_message = Some(format!(
                    "[ペアトレード冷却中 {}分] {alt_coin}/BTC z={:+.2}",
                    cd_left.div_ceil(60),
                    sig.z_score
                ));
                return Ok(());
            }
            if let Some(dir) = sig.entry_dir {
                let is_long_alt = dir > 0;
                let safe_lev = self
                    .leverage
                    .clamp(1, MAX_HL_MACRO_TREND_LEVERAGE)
                    .min(alt_mkt.max_leverage.max(1))
                    .min(btc_mkt.max_leverage.max(1));
                let leg_ntl = (self.budget_usd.min(self.last_account.account_value_usd * 0.90)
                    * (safe_lev as f64))
                    * 0.5;
                if leg_ntl >= 10.5
                    && self.daily_orders_placed + 1 < self.effective_max_daily_orders(config)
                {
                    let alt_ok = self
                        .place_macro_ioc_order(&signer, &alt_mkt, is_long_alt, leg_ntl)
                        .await?;
                    if !alt_ok {
                        tracing::info!(
                            alt = %alt_coin,
                            z = sig.z_score,
                            "PairTrade ALT IOC unfilled; skipping BTC leg"
                        );
                        self.last_status_message = Some(format!(
                            "[ペアトレード見送り] {alt_coin} 側未約定のため BTC 発注を中止 | z={:+.2}",
                            sig.z_score
                        ));
                        let _synced = self
                            .sync_account_checked(config, markets, "pair_entry_alt_unfilled")
                            .await;
                        return Ok(());
                    }
                    let btc_res = self
                        .place_macro_ioc_order(&signer, &btc_mkt, !is_long_alt, leg_ntl)
                        .await;
                    let btc_ok = match btc_res {
                        Ok(ok) => ok,
                        Err(err) => {
                            error!(
                                coin = %alt_coin,
                                error = %err,
                                "PairTrade BTC leg order errored after ALT attempt; checking rollback"
                            );
                            if alt_ok {
                                self.daily_orders_placed += 1;
                                self.live_fills_count += 1;
                                let rolled = self
                                    .rollback_pair_single_leg(&signer, &alt_mkt, is_long_alt, leg_ntl)
                                    .await
                                    .unwrap_or(false);
                                if !rolled {
                                    self.trip_breaker_and_close_all(
                                        config,
                                        markets,
                                        format!(
                                            "ペアトレード片足約定ロールバック失敗 ({alt_coin}/BTC: BTC注文エラー後 {alt_coin} 残留)"
                                        ),
                                    )
                                    .await;
                                } else {
                                    self.daily_orders_placed += 1;
                                    self.live_fills_count += 1;
                                    self.trend_last_exit_unix = now_unix;
                                    self.last_status_message = Some(format!(
                                        "[ペアトレード片足補償] BTC 注文エラーのため成立した {alt_coin} を即時決済ロールバックしました"
                                    ));
                                    self.persist_live_state_checked(config, markets, "pair_btc_err_rollback")
                                        .await;
                                }
                            }
                            return Err(err);
                        }
                    };
                    match classify_pair_entry_outcome(alt_ok, btc_ok) {
                        PairEntryOutcome::BothFilled => {
                            self.daily_orders_placed += 2;
                            self.live_fills_count += 2;
                            self.strategy_entry_unix = now_unix;
                            self.last_status_message = Some(format!(
                                "[ペアトレード突入] {alt_coin}{} / BTC{} (各${leg_ntl:.1}) | z={:+.2}",
                                if is_long_alt { "ロング" } else { "ショート" },
                                if is_long_alt { "ショート" } else { "ロング" },
                                sig.z_score
                            ));
                            let _synced = self
                                .sync_account_checked(config, markets, "pair_entry_both")
                                .await;
                            self.persist_live_state_checked(config, markets, "pair_entry_both")
                                .await;
                        }
                        PairEntryOutcome::NoneFilled => {
                            warn!(
                                alt = %alt_coin,
                                z = sig.z_score,
                                "PairTrade IOC entry did not fill on either leg"
                            );
                            self.last_status_message = Some(format!(
                                "[ペアトレード未約定] {alt_coin}/BTC 両足とも約定せず待機継続 | z={:+.2}",
                                sig.z_score
                            ));
                        }
                        PairEntryOutcome::RollbackAltOnly => {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            warn!(
                                alt = %alt_coin,
                                "PairTrade single-leg fill on ALT only (BTC unfilled); initiating rollback"
                            );
                            let rolled = self
                                .rollback_pair_single_leg(&signer, &alt_mkt, is_long_alt, leg_ntl)
                                .await
                                .unwrap_or(false);
                            if !rolled {
                                self.trip_breaker_and_close_all(
                                    config,
                                    markets,
                                    format!(
                                        "ペアトレード片足約定ロールバック失敗 ({alt_coin}/BTC: {alt_coin} 単独約定)"
                                    ),
                                )
                                .await;
                            } else {
                                self.daily_orders_placed += 1;
                                self.live_fills_count += 1;
                                self.trend_last_exit_unix = now_unix;
                                self.last_status_message = Some(format!(
                                    "[ペアトレード片足補償] BTC未約定のため成立した {alt_coin} を即時決済ロールバックしました"
                                ));
                                self.persist_live_state_checked(config, markets, "pair_rollback_alt")
                                    .await;
                            }
                        }
                        PairEntryOutcome::RollbackBtcOnly => {
                            self.daily_orders_placed += 1;
                            self.live_fills_count += 1;
                            warn!(
                                alt = %alt_coin,
                                "PairTrade single-leg fill on BTC only (ALT unfilled); initiating rollback"
                            );
                            let rolled = self
                                .rollback_pair_single_leg(&signer, &btc_mkt, !is_long_alt, leg_ntl)
                                .await
                                .unwrap_or(false);
                            if !rolled {
                                self.trip_breaker_and_close_all(
                                    config,
                                    markets,
                                    format!(
                                        "ペアトレード片足約定ロールバック失敗 ({alt_coin}/BTC: BTC 単独約定)"
                                    ),
                                )
                                .await;
                            } else {
                                self.daily_orders_placed += 1;
                                self.live_fills_count += 1;
                                self.trend_last_exit_unix = now_unix;
                                self.last_status_message = Some(format!(
                                    "[ペアトレード片足補償] {alt_coin}未約定のため成立した BTC を即時決済ロールバックしました"
                                ));
                                self.persist_live_state_checked(config, markets, "pair_rollback_btc")
                                    .await;
                            }
                        }
                    }
                }
            } else {
                self.last_status_message = Some(format!(
                    "[ペアトレード監視中] {alt_coin}/BTC z={:+.2} (|z|≥2.0 で両建てサヤ取り突入)",
                    sig.z_score
                ));
            }
        } else {
            let is_long_alt = alt_pos
                .as_ref()
                .map(|p| p.szi > 0.0)
                .unwrap_or_else(|| btc_pos.as_ref().is_some_and(|p| p.szi < 0.0));
            if self.strategy_entry_unix == 0 {
                self.strategy_entry_unix = now_unix;
            }
            let held = now_unix.saturating_sub(self.strategy_entry_unix);
            let (should_exit, reason) = check_pair_exit_with_params(
                is_long_alt,
                sig.z_score,
                held,
                &self.strategy_params,
            );
            let pair_upnl = alt_pos.as_ref().map(|p| p.unrealized_pnl_usd).unwrap_or(0.0)
                + btc_pos.as_ref().map(|p| p.unrealized_pnl_usd).unwrap_or(0.0);
            if should_exit {
                let mut alt_closed = alt_pos.is_none();
                let mut btc_closed = btc_pos.is_none();
                let mut closed_upnl = 0.0;
                if let Some(p) = &alt_pos {
                    if self.close_single_position_ioc(&signer, &alt_mkt, p).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        closed_upnl += p.unrealized_pnl_usd - p.cum_funding_since_open;
                        alt_closed = true;
                    }
                }
                if let Some(p) = &btc_pos {
                    if self.close_single_position_ioc(&signer, &btc_mkt, p).await? {
                        self.daily_orders_placed += 1;
                        self.live_fills_count += 1;
                        closed_upnl += p.unrealized_pnl_usd - p.cum_funding_since_open;
                        btc_closed = true;
                    }
                }
                self.live_realized_pnl_usd += closed_upnl;
                if should_finalize_pair_exit(alt_closed, btc_closed) {
                    self.strategy_entry_unix = 0;
                    self.trend_last_exit_unix = now_unix;
                    self.last_status_message = Some(format!(
                        "[ペアトレード決済: {reason}] {alt_coin}/BTC z={:+.2} (確定 {:+.2}$ / 2h冷却)",
                        sig.z_score, closed_upnl
                    ));
                } else {
                    error!(
                        alt = %alt_coin,
                        alt_closed,
                        btc_closed,
                        "PairTrade partial close failure; retaining strategy state for retry"
                    );
                    self.last_status_message = Some(format!(
                        "[ペアトレード決済未完了・再試行中] {alt_coin}済:{alt_closed} BTC済:{btc_closed}"
                    ));
                }
                let _synced = self.sync_account_checked(config, markets, "directional").await;
                self.persist_live_state_checked(config, markets, "directional").await;
            } else {
                self.last_status_message = Some(format!(
                    "[ペアトレード保有中] {alt_coin}{} / BTC{} | z={:+.2} (含み {:+.2}$ / |z|≤0.35 で利確)",
                    if is_long_alt { "L" } else { "S" },
                    if is_long_alt { "S" } else { "L" },
                    sig.z_score,
                    pair_upnl
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn tick_live_cash_carry(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let Some(perp_mkt) = markets.get(&self.symbol).cloned() else {
            return Ok(());
        };
        if !perp_mkt.mark_px.is_finite() || perp_mkt.mark_px <= 0.0 {
            return Ok(());
        }
        if !self.last_account.is_unified_account {
            self.last_status_message = Some(
                "[Cash & Carry 停止中] Unified Account が無効のため Spot+Perp 両建てを実行できません"
                    .to_string(),
            );
            return Ok(());
        }
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();

        let active_coin = self
            .cash_carry_coin
            .clone()
            .unwrap_or_else(|| perp_mkt.coin.clone());
        let active_perp_mkt = markets.get(&active_coin).cloned().unwrap_or(perp_mkt.clone());
        let active_spot_mkt = self.spot_markets.get(&active_coin).cloned();
        let perp_pos_opt = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&active_coin) && p.szi < -1e-8)
            .cloned();

        let has_spot_leg = self.cash_carry_spot_qty > 1e-8;
        if has_spot_leg || perp_pos_opt.is_some() {
            // Holding or recovering an active Cash & Carry leg
            if !has_spot_leg || perp_pos_opt.is_none() {
                warn!(
                    coin = %active_coin,
                    spot_qty = self.cash_carry_spot_qty,
                    has_perp = perp_pos_opt.is_some(),
                    "Cash & Carry leg imbalance detected; closing surviving leg"
                );
                let perp_ok = if let Some(ppos) = perp_pos_opt {
                    self.close_single_position_ioc(&signer, &active_perp_mkt, &ppos)
                        .await
                        .unwrap_or(false)
                } else {
                    true
                };
                let spot_ok = if self.cash_carry_spot_qty > 1e-8 {
                    self.close_cash_carry_spot_leg_ioc(&signer, 0.025)
                        .await
                        .map(|(ok, _, _)| ok)
                        .unwrap_or(false)
                } else {
                    true
                };
                let synced = self
                    .sync_account_checked(config, markets, "cash_carry_imbalance_close")
                    .await;
                if synced && perp_ok && spot_ok {
                    self.cash_carry_coin = None;
                    self.cash_carry_spot_base_token = None;
                    self.cash_carry_spot_qty = 0.0;
                    self.cash_carry_spot_entry_px = 0.0;
                    self.cash_carry_perp_entry_px = 0.0;
                    self.cash_carry_entry_unix = 0;
                    self.cash_carry_low_fr_since_unix = None;
                    self.trend_last_exit_unix = now_unix;
                    self.last_status_message = Some(format!(
                        "[Cash & Carry 片足検知 → 安全解消完了] {active_coin} の不均衡を全決済しました"
                    ));
                } else {
                    self.record_critical_exec_error(
                        config,
                        markets,
                        "cash_carry_imbalance",
                        &format!("{active_coin} 片足残留解消に失敗 (perp={perp_ok}, spot={spot_ok})"),
                    )
                    .await;
                }
                self.persist_live_state_checked(config, markets, "directional").await;
                return Ok(());
            }

            let perp_pos = perp_pos_opt.unwrap();
            let spot_px = active_spot_mkt
                .as_ref()
                .map(|s| s.mark_px)
                .unwrap_or(active_perp_mkt.mark_px);
            let spot_upnl = (spot_px - self.cash_carry_spot_entry_px) * self.cash_carry_spot_qty;
            // On Hyperliquid cum_funding_since_open > 0 means paid by user; negate for net earned funding.
            let combined_upnl = spot_upnl + perp_pos.unrealized_pnl_usd - perp_pos.cum_funding_since_open;

            let (should_exit, reason, next_low_since) = check_cash_carry_exit_with_params(
                active_perp_mkt.funding_apr_pct,
                active_perp_mkt.mark_px,
                perp_pos.liquidation_px,
                self.cash_carry_low_fr_since_unix,
                now_unix,
                &self.strategy_params,
            );
            let dwell_changed = next_low_since != self.cash_carry_low_fr_since_unix;
            self.cash_carry_low_fr_since_unix = next_low_since;

            if should_exit {
                let perp_closed = self
                    .close_single_position_ioc(&signer, &active_perp_mkt, &perp_pos)
                    .await
                    .unwrap_or(false);
                let (spot_closed, spot_filled, spot_exit_px) = self
                    .close_cash_carry_spot_leg_ioc(&signer, 0.015)
                    .await
                    .unwrap_or((false, 0.0, 0.0));
                if spot_filled > 0.0 {
                    self.daily_orders_placed += 1;
                    self.live_fills_count += 1;
                }
                if perp_closed {
                    self.daily_orders_placed += 1;
                    self.live_fills_count += 1;
                }
                let synced = self
                    .sync_account_checked(config, markets, "cash_carry_exit")
                    .await;
                let perp_gone = synced
                    && !self
                        .last_account
                        .positions
                        .iter()
                        .any(|p| p.coin.eq_ignore_ascii_case(&active_coin) && p.szi.abs() > 1e-8);
                if perp_closed && spot_closed && perp_gone {
                    let realized_spot = if spot_exit_px > 0.0 && self.cash_carry_spot_entry_px > 0.0 {
                        (spot_exit_px - self.cash_carry_spot_entry_px) * spot_filled
                    } else {
                        spot_upnl
                    };
                    let total_closed_pnl =
                        realized_spot + perp_pos.unrealized_pnl_usd - perp_pos.cum_funding_since_open;
                    self.live_realized_pnl_usd += total_closed_pnl;
                    self.cash_carry_coin = None;
                    self.cash_carry_spot_base_token = None;
                    self.cash_carry_spot_qty = 0.0;
                    self.cash_carry_spot_entry_px = 0.0;
                    self.cash_carry_perp_entry_px = 0.0;
                    self.cash_carry_entry_unix = 0;
                    self.cash_carry_low_fr_since_unix = None;
                    self.trend_last_exit_unix = now_unix;
                    self.last_status_message = Some(format!(
                        "[Cash & Carry {reason}] {active_coin} 両足決済完了 (確定目安 {:+.2}$ / FR {:+.1}%)",
                        total_closed_pnl, active_perp_mkt.funding_apr_pct
                    ));
                } else {
                    self.record_critical_exec_error(
                        config,
                        markets,
                        "cash_carry_exit",
                        &format!("{active_coin} 両足決済未完了 (perp={perp_closed}, spot={spot_closed})"),
                    )
                    .await;
                }
                self.persist_live_state_checked(config, markets, "directional").await;
                return Ok(());
            }

            let net_delta = self.cash_carry_spot_qty + perp_pos.szi;
            self.last_status_message = Some(format!(
                "[Cash & Carry 保有中] {active_coin} Spot+{:.4} / Perp{:.4} (Δ{:+.4}) | FR {:+.1}% | 実質含み {:+.2}$",
                self.cash_carry_spot_qty,
                perp_pos.szi,
                net_delta,
                active_perp_mkt.funding_apr_pct,
                combined_upnl
            ));
            if dwell_changed {
                self.persist_live_state_checked(config, markets, "directional").await;
            }
            return Ok(());
        }

        // Flat: evaluate new Cash & Carry entry
        let cd_left = if self.trend_last_exit_unix > 0 {
            CASH_CARRY_COOLDOWN_SECS.saturating_sub(now_unix.saturating_sub(self.trend_last_exit_unix))
        } else {
            0
        };
        if cd_left > 0 {
            self.last_status_message = Some(format!(
                "[Cash & Carry 冷却中 {}分] {} FR {:+.1}%",
                cd_left.div_ceil(60),
                perp_mkt.coin,
                perp_mkt.funding_apr_pct
            ));
            return Ok(());
        }
        let Some(spot_mkt) = self.spot_markets.get(&perp_mkt.coin).cloned() else {
            self.last_status_message = Some(format!(
                "[Cash & Carry 待機] {} は Spot/USDC 市場がありません (HYPE/BTC/ETH/SOL で利用可)",
                perp_mkt.coin
            ));
            return Ok(());
        };
        let spot_ask = self
            .client
            .fetch_l2_best_bid_ask(&spot_mkt.pair_name)
            .await
            .map(|(_, a)| a)
            .unwrap_or(spot_mkt.mid_px);
        let perp_bid = self
            .client
            .fetch_l2_best_bid_ask(&perp_mkt.coin)
            .await
            .map(|(b, _)| b)
            .unwrap_or(perp_mkt.mid_px);
        let eval = evaluate_cash_carry_entry(
            perp_mkt.funding_apr_pct,
            spot_ask,
            perp_bid,
            spot_mkt.day_ntl_vlm,
            &self.strategy_params,
        );
        if !eval.allow {
            self.last_status_message = Some(format!(
                "[Cash & Carry 待機中] {} | {}",
                perp_mkt.coin, eval.reason
            ));
            return Ok(());
        }

        if self.daily_orders_placed.saturating_add(2) > self.effective_max_daily_orders(config) {
            return Ok(());
        }
        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_CASH_CARRY_LEVERAGE)
            .min(perp_mkt.max_leverage.max(1));
        let effective_budget = self
            .budget_usd
            .min(self.last_account.account_value_usd * 0.90);
        let leg_notional = compute_cash_carry_leg_notional(effective_budget, safe_lev);
        let common_sz_dec = spot_mkt.sz_decimals.min(perp_mkt.sz_decimals);
        let sz_str = format_hl_size(leg_notional / spot_ask, common_sz_dec);
        let req_sz = sz_str.parse::<f64>().unwrap_or(0.0);
        if sz_str == "0" || req_sz * spot_ask < 10.5 || req_sz * perp_bid < 10.5 {
            self.last_status_message = Some(format!(
                "[Cash & Carry 見送り] {} 片足 ${leg_notional:.1} では最小 $10.5 未満です",
                perp_mkt.coin
            ));
            return Ok(());
        }

        // Step A: Execute Spot BUY leg first (Unified Spot collateral immediately strengthens Perp margin)
        let (spot_ok, filled_spot_sz, spot_fill_px) = self
            .execute_spot_order_ioc(&signer, &spot_mkt, true, req_sz, 0.006)
            .await?;
        if filled_spot_sz > 0.0 {
            self.daily_orders_placed += 1;
        }
        if !spot_ok || filled_spot_sz <= 0.0 {
            if filled_spot_sz > 0.0 {
                let _ = self
                    .execute_spot_order_ioc(&signer, &spot_mkt, false, filled_spot_sz, 0.015)
                    .await;
            }
            self.last_status_message = Some(format!(
                "[Cash & Carry 現物未約定] {} 現物買い不成立のため参入見送り",
                perp_mkt.coin
            ));
            return Ok(());
        }

        // Step B: Hedge immediately with matching Perp SHORT IOC of exact Spot size
        let hedge_sz_str = format_hl_size(filled_spot_sz, common_sz_dec);
        let hedge_req_sz = hedge_sz_str.parse::<f64>().unwrap_or(0.0);
        let perp_wire = HlOrderWire {
            asset: perp_mkt.asset_index,
            is_buy: false,
            price: format_hl_price(perp_bid * 0.994, perp_mkt.sz_decimals),
            size: hedge_sz_str,
            reduce_only: false,
            tif: "Ioc",
        };
        let perp_res = self.client.place_order(&signer, &perp_wire).await;
        let (perp_ok, perp_fill_px) = match perp_res {
            Ok(HlOrderResult::Filled { total_sz, avg_px }) => {
                self.daily_orders_placed += 1;
                (
                    is_ioc_fill_complete(total_sz, hedge_req_sz, 0.95),
                    if avg_px > 0.0 { avg_px } else { perp_bid },
                )
            }
            Ok(HlOrderResult::Resting { oid }) => {
                let _ = self
                    .client
                    .cancel_order(&signer, perp_mkt.asset_index, oid)
                    .await;
                (false, 0.0)
            }
            Err(err) => {
                warn!(coin = %perp_mkt.coin, error = %err, "Cash & Carry Perp short leg failed; rolling back Spot buy");
                (false, 0.0)
            }
        };

        if !perp_ok {
            // Close any partial Perp fill first, then roll back Spot buy leg atomically
            if self.sync_account_logged("cash_carry_partial_perp_check").await {
                if let Some(ppos) = self
                    .last_account
                    .positions
                    .iter()
                    .find(|p| p.coin.eq_ignore_ascii_case(&perp_mkt.coin) && p.szi.abs() > 1e-8)
                    .cloned()
                {
                    let _ = self
                        .close_single_position_ioc(&signer, &perp_mkt, &ppos)
                        .await;
                }
            }
            let mut rolled_back = false;
            for _attempt in 0..3 {
                if let Ok((rb_ok, _, _)) = self
                    .execute_spot_order_ioc(&signer, &spot_mkt, false, filled_spot_sz, 0.025)
                    .await
                {
                    if rb_ok {
                        rolled_back = true;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if !rolled_back {
                // Record remaining Spot quantity so subsequent ticks NEVER orphan it!
                self.cash_carry_coin = Some(perp_mkt.coin.clone());
                self.cash_carry_spot_base_token = Some(spot_mkt.base_token.clone());
                self.cash_carry_spot_qty = filled_spot_sz;
                self.cash_carry_spot_entry_px = spot_fill_px;
                self.cash_carry_perp_entry_px = 0.0;
                self.cash_carry_entry_unix = now_unix;
                self.record_critical_exec_error(
                    config,
                    markets,
                    "cash_carry_rollback",
                    &format!("{} Perpショート失敗後のSpot現物ロールバックに失敗", perp_mkt.coin),
                )
                .await;
            } else {
                self.last_status_message = Some(format!(
                    "[Cash & Carry 片足ロールバック] {} Perp不成立のため現物買いを即座に売却戻ししました",
                    perp_mkt.coin
                ));
            }
            let _synced = self
                .sync_account_checked(config, markets, "cash_carry_rollback")
                .await;
            self.persist_live_state_checked(config, markets, "directional").await;
            return Ok(());
        }

        // Both Spot BUY + Perp SHORT verified filled
        self.cash_carry_coin = Some(perp_mkt.coin.clone());
        self.cash_carry_spot_base_token = Some(spot_mkt.base_token.clone());
        self.cash_carry_spot_qty = filled_spot_sz;
        self.cash_carry_spot_entry_px = spot_fill_px;
        self.cash_carry_perp_entry_px = perp_fill_px;
        self.cash_carry_entry_unix = now_unix;
        self.cash_carry_low_fr_since_unix = None;
        self.live_fills_count += 2;
        self.last_status_message = Some(format!(
            "[Cash & Carry 構築完了] {} Spot買い {:.4} (@ ${:.4}) + Perpショート (@ ${:.4}) | FR {:+.1}% / ベーシス {:+.3}%",
            perp_mkt.coin,
            filled_spot_sz,
            spot_fill_px,
            perp_fill_px,
            perp_mkt.funding_apr_pct,
            eval.basis_cost_pct
        ));
        let _synced = self
            .sync_account_checked(config, markets, "cash_carry_enter")
            .await;
        self.persist_live_state_checked(config, markets, "directional").await;
        Ok(())
    }
}

pub(super) fn is_valid_hl_order_size(sz_str: &str) -> bool {
    sz_str != "0" && sz_str.parse::<f64>().unwrap_or(0.0) > 0.0
}

pub(super) fn should_finalize_pair_exit(alt_closed: bool, btc_closed: bool) -> bool {
    alt_closed && btc_closed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_hl_order_size_strings_against_zero_decimals() {
        assert!(!is_valid_hl_order_size("0"));
        assert!(!is_valid_hl_order_size("0.0"));
        assert!(!is_valid_hl_order_size("0.00"));
        assert!(!is_valid_hl_order_size("invalid"));
        assert!(is_valid_hl_order_size("0.01"));
        assert!(is_valid_hl_order_size("10"));
    }

    #[test]
    fn finalizes_pair_exit_only_when_both_legs_confirm_closed() {
        assert!(should_finalize_pair_exit(true, true));
        assert!(!should_finalize_pair_exit(true, false));
        assert!(!should_finalize_pair_exit(false, true));
        assert!(!should_finalize_pair_exit(false, false));
    }
}
