use super::*;

fn grid_restore_price_is_passive(px: f64, mid_px: f64, is_buy: bool) -> bool {
    if is_buy {
        px < mid_px * 0.9985
    } else {
        px > mid_px * 1.0015
    }
}

fn mn_first_maker_price(best_bid: f64, best_ask: f64, is_buy: bool, advice: Option<GridAdvice>) -> f64 {
    let rule_price = if is_buy { best_bid } else { best_ask };
    if best_bid <= 0.0 || best_ask <= best_bid {
        return rule_price;
    }
    let mid = best_bid + (best_ask - best_bid) * 0.5;
    advice.map_or(rule_price, |advice| mid + (rule_price - mid) * advice.maker_chase_width(is_buy))
}

#[cfg(test)]
#[test]
fn neutral_maker_adjustment_stays_between_top_of_book_and_mid() {
    let advice = serde_json::from_value(serde_json::json!({
        "buy_width_multiplier": 0.8, "sell_width_multiplier": 1.2,
    })).unwrap();
    assert_eq!(mn_first_maker_price(99.0, 101.0, true, None), 99.0);
    assert_eq!(mn_first_maker_price(99.0, 101.0, true, Some(advice)), 99.2);
    assert_eq!(mn_first_maker_price(99.0, 101.0, false, Some(advice)), 101.0);
}

impl HlLiveManager {
    pub(super) async fn cancel_tracked_grid_side(
        &mut self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        open_oids: &HashSet<u64>,
        cancel_buys: bool,
    ) -> usize {
        let rungs: Vec<(usize, HlTrackedOrder)> = self
            .tracked_orders
            .iter()
            .filter(|(_, o)| o.is_buy == cancel_buys && open_oids.contains(&o.oid))
            .map(|(lvl, o)| (*lvl, o.clone()))
            .collect();
        let mut cancelled_cnt = 0usize;
        for (lvl_idx, ord) in rungs {
            let mut res = self.client.cancel_order(signer, mkt.asset_index, ord.oid).await;
            if res.is_err() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                res = self.client.cancel_order(signer, mkt.asset_index, ord.oid).await;
            }
            if res.is_ok() {
                self.tracked_orders.remove(&lvl_idx);
                cancelled_cnt += 1;
            }
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        cancelled_cnt
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_grid_alo_with_retry(
        &mut self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        level_idx: usize,
        is_buy: bool,
        initial_px: f64,
        size: f64,
        reduce_only: bool,
    ) -> Option<HlTrackedOrder> {
        let sz_str = format_hl_size(size, mkt.sz_decimals);
        if sz_str == "0" || (!reduce_only && size * initial_px < 10.05) {
            return None;
        }
        let mut safe_px = initial_px;
        let mut placed = self
            .client
            .place_order(
                signer,
                &HlOrderWire {
                    asset: mkt.asset_index,
                    is_buy,
                    price: format_hl_price(safe_px, mkt.sz_decimals),
                    size: sz_str.clone(),
                    reduce_only,
                    tif: "Alo",
                },
            )
            .await;
        // If price moved during HTTP transit and Post-Only (Alo) crossed the book, back off 0.20% and retry once.
        if placed.is_err() {
            safe_px = if is_buy {
                safe_px.min(mkt.mid_px * 0.9980)
            } else {
                safe_px.max(mkt.mid_px * 1.0020)
            };
            placed = self
                .client
                .place_order(
                    signer,
                    &HlOrderWire {
                        asset: mkt.asset_index,
                        is_buy,
                        price: format_hl_price(safe_px, mkt.sz_decimals),
                        size: sz_str,
                        reduce_only,
                        tif: "Alo",
                    },
                )
                .await;
        }
        if let Ok(HlOrderResult::Resting { oid }) = placed {
            self.daily_orders_placed += 1;
            let ord = HlTrackedOrder {
                oid,
                level_idx,
                is_buy,
                price_usd: safe_px,
                size,
            };
            self.tracked_orders.insert(level_idx, ord.clone());
            Some(ord)
        } else {
            None
        }
    }

    pub(super) fn is_active_directional_grid(&self) -> bool {
        self.strategy_mode == HlStrategyMode::DirectionalGrid
            || (self.strategy_mode == HlStrategyMode::AutoPredict
                && self.auto_predict_sub_mode == "directional_grid")
            || (self.strategy_mode == HlStrategyMode::AiCommittee
                && (self.ai_committee_sub_plan == "directional_grid"
                    || (self.ai_committee_sub_plan == "auto_predict"
                        && self.auto_predict_sub_mode == "directional_grid")))
    }

    async fn restore_tracked_grid_side(
        &mut self,
        config: &HlBotConfig,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        levels: &[(usize, f64)],
        restore_buys: bool,
    ) -> (usize, bool) {
        if self.order_size <= 0.0 {
            return (0, false);
        }
        if self.is_active_directional_grid() {
            match self.directional_grid_bias {
                Some(GridDirectionBias::LongOnly) if !restore_buys => return (0, true),
                Some(GridDirectionBias::ShortOnly) if restore_buys => return (0, true),
                _ => {}
            }
        }
        if format_hl_size(self.order_size, mkt.sz_decimals) == "0" {
            return (0, false);
        }
        let pos_szi = self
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
        let max_notional =
            self.budget_usd.min(self.last_account.account_value_usd * 0.90) * (safe_lev as f64);
        let max_daily = self.effective_max_daily_orders(config);
        let mut missing_eligible = 0usize;
        let mut restored = 0usize;
        let mut hit_daily_limit = false;
        let mut side_has_order = self.tracked_orders.values().any(|o| o.is_buy == restore_buys);

        for &(lvl_idx, px) in levels {
            if !grid_restore_price_is_passive(px, mkt.mid_px, restore_buys)
                || self.tracked_orders.contains_key(&lvl_idx)
            {
                continue;
            }
            if self.tracked_orders.len() >= self.grid_count {
                return (restored, side_has_order);
            }
            missing_eligible += 1;
            let skew = compute_grid_inventory_skew(
                pos_szi,
                mkt.mid_px,
                self.last_account.account_value_usd,
                max_notional,
                restore_buys,
                px,
                self.order_size,
                mkt.sz_decimals,
            );
            let skewed_px = if restore_buys {
                (px * skew.price_mult).min(mkt.mid_px * 0.9990)
            } else {
                (px * skew.price_mult).max(mkt.mid_px * 1.0010)
            };
            let rung_sz = skew.adjusted_size;
            let sz_str = format_hl_size(rung_sz, mkt.sz_decimals);
            if sz_str == "0" || rung_sz * skewed_px < 10.05 {
                continue;
            }
            if self.daily_orders_placed >= max_daily {
                hit_daily_limit = true;
                break;
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy: restore_buys,
                price: format_hl_price(skewed_px, mkt.sz_decimals),
                size: sz_str,
                reduce_only: false,
                tif: "Alo",
            };
            if let Ok(HlOrderResult::Resting { oid }) =
                self.client.place_order(signer, &wire).await
            {
                self.daily_orders_placed += 1;
                self.tracked_orders.insert(
                    lvl_idx,
                    HlTrackedOrder {
                        oid,
                        level_idx: lvl_idx,
                        is_buy: restore_buys,
                        price_usd: skewed_px,
                        size: rung_sz,
                    },
                );
                side_has_order = true;
                restored += 1;
            }
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        let cleared = should_clear_shield_restore_flag(
            side_has_order,
            missing_eligible,
            restored,
            hit_daily_limit,
        );
        (restored, cleared)
    }

    async fn restore_grid_after_guards(
        &mut self,
        config: &HlBotConfig,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        (lo, hi): (f64, f64),
        blocked: [bool; 2],
        flat_two_sided_grid: bool,
    ) -> bool {
        let pending = [
            self.crash_shield_cancelled_buys,
            self.squeeze_shield_cancelled_sells,
        ];
        if (!pending[0] || blocked[0]) && (!pending[1] || blocked[1]) {
            return false;
        }

        // A flat neutral grid needs both sides, even if earlier guards left only
        // one side on the exchange when the latest guard intervened.
        let repair_both_sides = flat_two_sided_grid && !blocked[0] && !blocked[1];
        let mut remaining = if repair_both_sides { [true; 2] } else { pending };
        let levels = build_hl_grid_levels(lo, hi, self.grid_count, mkt.mid_px);
        let in_range = mkt.mid_px >= lo && mkt.mid_px <= hi;
        let has_no_passive_side = repair_both_sides
            && [true, false].into_iter().any(|is_buy| {
                !levels
                    .iter()
                    .any(|&(_, px)| grid_restore_price_is_passive(px, mkt.mid_px, is_buy))
            });
        if !in_range || has_no_passive_side {
            self.last_status_message = Some(format!(
                "[グリッド復旧待ち] {} 旧レンジ内で指値を置ける価格を待機中",
                mkt.coin
            ));
            return false;
        }

        let mut placed = [0; 2];
        for (index, is_buy) in [true, false].into_iter().enumerate() {
            if remaining[index] && !blocked[index] {
                let (restored, complete) = self
                    .restore_tracked_grid_side(config, signer, mkt, &levels, is_buy)
                    .await;
                placed[index] = restored;
                remaining[index] = !complete;
            }
        }
        [self.crash_shield_cancelled_buys, self.squeeze_shield_cancelled_sells] = remaining;
        let [buys, sells] = placed;
        let complete = !remaining[0] && !remaining[1];
        if buys > 0 || sells > 0 {
            tracing::info!(
                coin = %mkt.coin,
                buys,
                sells,
                complete,
                "Replenished Hyperliquid grid after price guard"
            );
        }
        self.last_status_message = Some(if complete {
            format!("[グリッド復旧完了] {} 買{buys}・売{sells}本を補充", mkt.coin)
        } else {
            format!(
                "[グリッド復旧継続中] {} 買{buys}・売{sells}本を補充。残りは注文条件・受付結果を再確認",
                mkt.coin
            )
        });
        buys > 0 || sells > 0
    }

    pub(super) async fn tick_live_grid(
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
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("No account address configured"))?;
        let open_oids: HashSet<u64> = self.last_open_orders.iter().map(|o| o.oid).collect();
        let missing: Vec<(usize, HlTrackedOrder)> = self
            .tracked_orders
            .iter()
            .filter(|(_, o)| !open_oids.contains(&o.oid))
            .map(|(lvl, o)| (*lvl, o.clone()))
            .collect();

        let mut changed = false;
        let Some((lo, hi)) = self.grid_lower_usd.zip(self.grid_upper_usd) else {
            return Ok(());
        };
        let standalone_directional_grid = self.strategy_mode == HlStrategyMode::DirectionalGrid
            || (self.strategy_mode == HlStrategyMode::AiCommittee
                && self.ai_committee_sub_plan == "directional_grid");
        let is_directional_grid = self.is_active_directional_grid();
        let mut bias = if is_directional_grid {
            self.directional_grid_bias
                .unwrap_or(GridDirectionBias::Neutral)
        } else {
            GridDirectionBias::Neutral
        };
        if standalone_directional_grid {
            let Some(candles) = self.mn_candles.get(&mkt.coin) else {
                self.last_status_message = Some(format!(
                    "[方向限定グリッド準備中] {} の 1時間足 (EMA168) データを収集中...",
                    mkt.coin
                ));
                return Ok(());
            };
            let Some(ev) = evaluate_grid_ema168_bias(
                candles,
                mkt.mid_px,
                self.directional_grid_bias,
                self.strategy_params.dir_grid_ema_band_pct,
            ) else {
                self.last_status_message = Some(format!(
                    "[方向限定グリッド準備中] {} の EMA168 1h足が不足しています ({}/170本)",
                    mkt.coin,
                    candles.len()
                ));
                return Ok(());
            };
            let prev_bias = self.directional_grid_bias;
            bias = ev.bias;
            self.directional_grid_bias = Some(bias);
            self.directional_grid_ema168 = Some(ev.ema_168);

            if let Some(prev) = prev_bias {
                if prev != bias {
                    // Trend flipped across EMA168 band: cancel forbidden entries and redeploy new direction cleanly
                    let max_daily = self.effective_max_daily_orders(config);
                    if self.daily_orders_placed.saturating_add(self.grid_count as u32) <= max_daily {
                        let atr_14_pct = self
                            .mn_candles
                            .get(&mkt.coin)
                            .and_then(|c| compute_atr_14_pct(c));
                        let effective_budget = self.effective_trading_budget_usd();
                        let safe_lev_flip = self.effective_trading_leverage(mkt.max_leverage);
                        if let Ok(plan) = self.plan_grid(
                            &self.preset_id,
                            &mkt,
                            effective_budget,
                            safe_lev_flip,
                            mkt.mid_px,
                            atr_14_pct,
                        ) {
                            if self.cancel_all_open_orders(markets).await.is_ok() {
                                if let Ok((buys, sells)) = self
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
                                    .await
                                {
                                    self.order_size = plan.order_size;
                                    self.grid_lower_usd = Some(plan.lower_usd);
                                    self.grid_upper_usd = Some(plan.upper_usd);
                                    self.grid_out_of_range_since_unix = None;
                                    self.grid_count = plan.grid_count;
                                    self.last_status_message = Some(format!(
                                        "[EMA168 トレンド反転再配置] {} {} → {} (EMA168 ${:.4} / {:+.2}%) | 買{buys}・売{sells}本",
                                        mkt.coin,
                                        prev.label(),
                                        bias.label(),
                                        ev.ema_168,
                                        ev.dist_pct
                                    ));
                                    self.persist_live_state_checked(config, markets, "mm_mn").await;
                                    return Ok(());
                                }
                            }
                        }
                    }
                    // Fallback if daily order cap or recenter skipped: cancel newly forbidden side at least
                    let cancel_buys = bias == GridDirectionBias::ShortOnly;
                    let cancelled_cnt = self
                        .cancel_tracked_grid_side(&signer, &mkt, &open_oids, cancel_buys)
                        .await;
                    if cancelled_cnt > 0 {
                        changed = true;
                        self.last_status_message = Some(format!(
                            "[EMA168 方向切替] {} → {} | 逆方向指値 {}本を停止",
                            mkt.coin,
                            bias.label(),
                            cancelled_cnt
                        ));
                    }
                }
            }
        }
        let (pos_szi, pos_entry_px, pos_upnl) = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| (p.szi, p.entry_px, p.unrealized_pnl_usd))
            .unwrap_or((0.0, 0.0, 0.0));
        let safe_lev = self.effective_trading_leverage(mkt.max_leverage);
        let max_notional = self.effective_trading_budget_usd() * (safe_lev as f64);
        let (at_max_long, at_max_short) = grid_inventory_caps_reached(
            pos_szi,
            mkt.mid_px,
            self.last_account.account_value_usd,
            max_notional,
        );
        let pause_buys = self.crash_buy_pause_effective(pos_szi);
        let pause_sells = self.squeeze_sell_pause_effective(pos_szi);

        // Inventory ceiling guard (<= 1.2x account equity): cancel resting side & allow auto-restore once exposure drops
        if at_max_long {
            self.crash_shield_cancelled_buys = true;
            let cancelled_cnt = self
                .cancel_tracked_grid_side(&signer, &mkt, &open_oids, true)
                .await;
            if cancelled_cnt > 0 {
                changed = true;
                let sell_left = self.tracked_orders.values().filter(|o| !o.is_buy).count();
                self.last_status_message = Some(format!(
                    "[在庫上限ガード 1.2x] {} 建玉が上限到達のため買指値 {}本を停止（売利確 {}本は維持）",
                    mkt.coin, cancelled_cnt, sell_left
                ));
            }
        }
        if at_max_short {
            self.squeeze_shield_cancelled_sells = true;
            let cancelled_cnt = self
                .cancel_tracked_grid_side(&signer, &mkt, &open_oids, false)
                .await;
            if cancelled_cnt > 0 {
                changed = true;
                let buy_left = self.tracked_orders.values().filter(|o| o.is_buy).count();
                self.last_status_message = Some(format!(
                    "[在庫上限ガード 1.2x] {} 売建玉が上限到達のため売指値 {}本を停止（買利確 {}本は維持）",
                    mkt.coin, cancelled_cnt, buy_left
                ));
            }
        }

        // Feature 1: Crash-Buy-Pause Shield — cancel resting BUY rungs while keeping SELL take-profits intact
        if pause_buys {
            let cancelled_cnt = self
                .cancel_tracked_grid_side(&signer, &mkt, &open_oids, true)
                .await;
            if cancelled_cnt > 0 {
                self.crash_shield_cancelled_buys = true;
                changed = true;
                let reason = self
                    .crash_shield_eval
                    .reason
                    .as_deref()
                    .unwrap_or("急落検知");
                let sell_left = self.tracked_orders.values().filter(|o| !o.is_buy).count();
                self.last_status_message = Some(format!(
                    "[急落買停止ガード発動] {} 買指値 {}本を一時取消（売利確 {}本は維持）| 理由: {reason}",
                    mkt.coin, cancelled_cnt, sell_left
                ));
            }
        }

        // Feature 1b: Upward Squeeze-Sell-Pause Shield — cancel resting SELL rungs when flat/short on V-rebounds
        if pause_sells {
            let cancelled_cnt = self
                .cancel_tracked_grid_side(&signer, &mkt, &open_oids, false)
                .await;
            if cancelled_cnt > 0 {
                self.squeeze_shield_cancelled_sells = true;
                changed = true;
                let reason = self
                    .crash_shield_eval
                    .squeeze_reason
                    .as_deref()
                    .unwrap_or("急反発検知");
                let buy_left = self.tracked_orders.values().filter(|o| o.is_buy).count();
                self.last_status_message = Some(format!(
                    "[急騰売停止ガード発動] {} 売指値 {}本を一時取消（買指値 {}本は維持）| 理由: {reason}",
                    mkt.coin, cancelled_cnt, buy_left
                ));
            }
        }

        let filled_oids: Option<HashSet<u64>> = if missing.is_empty() {
            None
        } else {
            match self.client.fetch_user_fills(user).await {
                Ok(fills) => {
                    self.enqueue_pg_fills(&fills);
                    Some(fills.into_iter().map(|f| f.oid).collect())
                }
                Err(err) => {
                    warn!(
                        coin = %mkt.coin,
                        error = %err,
                        "Failed fetching Hyperliquid userFills; deferring missing grid order classification"
                    );
                    None
                }
            }
        };

        let mut filled_buys: Vec<(usize, HlTrackedOrder)> = Vec::new();
        let mut filled_sells: Vec<(usize, HlTrackedOrder)> = Vec::new();

        for (lvl_idx, old_ord) in missing {
            if !self.tracked_orders.contains_key(&lvl_idx) {
                continue;
            }
            match classify_missing_grid_order(old_ord.oid, filled_oids.as_ref()) {
                MissingOrderDisposition::IndeterminateSyncFailed => continue,
                MissingOrderDisposition::Filled => {
                    self.tracked_orders.remove(&lvl_idx);
                    changed = true;
                    self.live_fills_count += 1;
                    if !old_ord.is_buy && lvl_idx > 0 {
                        let prev_px = hl_grid_level_price(lo, hi, self.grid_count, lvl_idx - 1);
                        self.live_realized_pnl_usd += (old_ord.price_usd - prev_px).max(0.0) * old_ord.size;
                    } else if bias == GridDirectionBias::ShortOnly
                        && old_ord.is_buy
                        && lvl_idx < self.grid_count
                    {
                        let next_px = hl_grid_level_price(lo, hi, self.grid_count, lvl_idx + 1);
                        self.live_realized_pnl_usd += (next_px - old_ord.price_usd).max(0.0) * old_ord.size;
                    }
                    if old_ord.is_buy {
                        filled_buys.push((lvl_idx, old_ord));
                    } else {
                        filled_sells.push((lvl_idx, old_ord));
                    }
                }
                MissingOrderDisposition::CancelledNotFilled => {
                    self.tracked_orders.remove(&lvl_idx);
                    changed = true;
                    warn!(
                        coin = %mkt.coin,
                        level = lvl_idx,
                        oid = old_ord.oid,
                        is_buy = old_ord.is_buy,
                        "Tracked grid order vanished without fill in userFills; treating as external cancel"
                    );
                    let side_allowed_by_bias = match bias {
                        GridDirectionBias::Neutral => true,
                        GridDirectionBias::LongOnly => old_ord.is_buy || pos_szi > 1e-8,
                        GridDirectionBias::ShortOnly => !old_ord.is_buy || pos_szi < -1e-8,
                    };
                    let external_reduce_only = match bias {
                        GridDirectionBias::LongOnly => !old_ord.is_buy && pos_szi > 1e-8,
                        GridDirectionBias::ShortOnly => old_ord.is_buy && pos_szi < -1e-8,
                        GridDirectionBias::Neutral => false,
                    };
                    let blocked_same_side = !side_allowed_by_bias
                        || if old_ord.is_buy {
                            pause_buys || (!external_reduce_only && at_max_long)
                        } else {
                            pause_sells || (!external_reduce_only && at_max_short)
                        };
                    let raw_same_px = hl_grid_level_price(lo, hi, self.grid_count, lvl_idx);
                    let base_sz = if self.order_size > 0.0 {
                        self.order_size
                    } else {
                        old_ord.size
                    };
                    let skew = compute_grid_inventory_skew(
                        pos_szi,
                        mkt.mid_px,
                        self.last_account.account_value_usd,
                        max_notional,
                        old_ord.is_buy,
                        raw_same_px,
                        base_sz,
                        mkt.sz_decimals,
                    );
                    let same_px = if old_ord.is_buy {
                        (raw_same_px * skew.price_mult).min(mkt.mid_px * 0.9992)
                    } else {
                        (raw_same_px * skew.price_mult).max(mkt.mid_px * 1.0008)
                    };
                    let passive_ok = if old_ord.is_buy {
                        raw_same_px < mkt.mid_px * 0.999
                    } else {
                        raw_same_px > mkt.mid_px * 1.001
                    };
                    let mut sz_use = skew.adjusted_size;
                    if external_reduce_only {
                        let scale = 10_f64.powi(mkt.sz_decimals as i32);
                        sz_use = (sz_use.min(pos_szi.abs()) * scale).floor() / scale;
                    }
                    let sz_str = format_hl_size(sz_use, mkt.sz_decimals);
                    if !blocked_same_side
                        && passive_ok
                        && sz_str != "0"
                        && (external_reduce_only || sz_use * same_px >= 10.05)
                        && self.daily_orders_placed < self.effective_max_daily_orders(config)
                    {
                        let wire = HlOrderWire {
                            asset: mkt.asset_index,
                            is_buy: old_ord.is_buy,
                            price: format_hl_price(same_px, mkt.sz_decimals),
                            size: sz_str,
                            reduce_only: external_reduce_only,
                            tif: "Alo",
                        };
                        if let Ok(HlOrderResult::Resting { oid }) =
                            self.client.place_order(&signer, &wire).await
                        {
                            self.daily_orders_placed += 1;
                            self.tracked_orders.insert(
                                lvl_idx,
                                HlTrackedOrder {
                                    oid,
                                    level_idx: lvl_idx,
                                    is_buy: old_ord.is_buy,
                                    price_usd: same_px,
                                    size: sz_use,
                                },
                            );
                            self.last_status_message = Some(format!(
                                "[HL外部取消検知・同段再配置] {} {} 段{} @ ${:.4}",
                                mkt.coin,
                                if old_ord.is_buy { "BUY" } else { "SELL" },
                                lvl_idx,
                                same_px
                            ));
                        }
                    } else {
                        if old_ord.is_buy && (pause_buys || at_max_long) {
                            self.crash_shield_cancelled_buys = true;
                        }
                        if !old_ord.is_buy && (pause_sells || at_max_short) {
                            self.squeeze_shield_cancelled_sells = true;
                        }
                        self.last_status_message = Some(format!(
                            "[HL外部取消検知] {} {} 段{} (oid={}) は未約定取消のため反対注文せず除外",
                            mkt.coin,
                            if old_ord.is_buy { "BUY" } else { "SELL" },
                            lvl_idx,
                            old_ord.oid
                        ));
                    }
                }
            }
        }

        let max_daily = self.effective_max_daily_orders(config);
        for (filled_were_buys, filled_batch) in [(true, filled_buys), (false, filled_sells)] {
            if filled_batch.is_empty() {
                continue;
            }
            let counter_is_buy = !filled_were_buys;
            let counter_reduce_only = (bias == GridDirectionBias::LongOnly && !counter_is_buy)
                || (bias == GridDirectionBias::ShortOnly && counter_is_buy);
            if counter_reduce_only && pos_szi.abs() <= 1e-8 {
                continue;
            }
            if counter_is_buy && (pause_buys || (!counter_reduce_only && at_max_long)) {
                self.crash_shield_cancelled_buys = true;
                continue;
            }
            if !counter_is_buy && (pause_sells || (!counter_reduce_only && at_max_short)) {
                self.squeeze_shield_cancelled_sells = true;
                continue;
            }

            // Skip-fill TP consolidation: when 2+ same-side rungs fill in one tick, consolidate TP
            // strictly on the profitable side of `pos_entry_px` if possible.
            if filled_batch.len() >= 2 && self.daily_orders_placed < max_daily {
                let lvl_sz: Vec<(usize, f64)> =
                    filled_batch.iter().map(|(l, o)| (*l, o.size)).collect();
                if let Some(tp) = plan_skip_fill_consolidated_tp(
                    filled_were_buys,
                    &lvl_sz,
                    lo,
                    hi,
                    self.grid_count,
                    mkt.mid_px,
                    pos_szi,
                    pos_entry_px,
                    mkt.sz_decimals,
                ) {
                    let chosen_slot = if !self.tracked_orders.contains_key(&tp.level_idx) {
                        Some((tp.level_idx, tp.price_usd))
                    } else if !tp.is_buy {
                        ((tp.level_idx + 1)..=self.grid_count)
                            .find(|l| !self.tracked_orders.contains_key(l))
                            .map(|l| {
                                (
                                    l,
                                    hl_grid_level_price(lo, hi, self.grid_count, l).max(tp.price_usd),
                                )
                            })
                    } else {
                        (0..tp.level_idx)
                            .rev()
                            .find(|l| !self.tracked_orders.contains_key(l))
                            .map(|l| {
                                (
                                    l,
                                    hl_grid_level_price(lo, hi, self.grid_count, l).min(tp.price_usd),
                                )
                            })
                    };
                    if let Some((slot_lvl, slot_px)) = chosen_slot {
                        if let Some(placed_ord) = self
                            .place_grid_alo_with_retry(
                                &signer,
                                &mkt,
                                slot_lvl,
                                tp.is_buy,
                                slot_px,
                                tp.size,
                                tp.reduce_only,
                            )
                            .await
                        {
                            self.last_status_message = Some(format!(
                                "[HL段飛び集約TP] {} {}倍約定({}件) → reduce_only {} {:.4} @ ${:.4} (累計確定 {:+.2}$)",
                                mkt.coin,
                                if filled_were_buys { "BUY" } else { "SELL" },
                                filled_batch.len(),
                                if tp.is_buy { "BUY" } else { "SELL" },
                                placed_ord.size,
                                placed_ord.price_usd,
                                self.live_realized_pnl_usd
                            ));
                            continue;
                        }
                    }
                }
            }

            // Standard per-rung counter-orders using geometric prices and asymmetric inventory skew
            for (lvl_idx, old_ord) in filled_batch {
                if self.daily_orders_placed >= max_daily {
                    break;
                }
                let counter_lvl = if old_ord.is_buy {
                    lvl_idx + 1
                } else if lvl_idx > 0 {
                    lvl_idx - 1
                } else {
                    continue;
                };
                if counter_lvl > self.grid_count || self.tracked_orders.contains_key(&counter_lvl) {
                    continue;
                }
                let raw_px = hl_grid_level_price(lo, hi, self.grid_count, counter_lvl);
                let base_sz = if self.order_size > 0.0 {
                    self.order_size
                } else {
                    old_ord.size
                };
                let skew = compute_grid_inventory_skew(
                    pos_szi,
                    mkt.mid_px,
                    self.last_account.account_value_usd,
                    max_notional,
                    counter_is_buy,
                    raw_px,
                    base_sz,
                    mkt.sz_decimals,
                );
                let mut counter_sz = if skew.is_reducing && old_ord.size > 0.0 && old_ord.size * raw_px >= 10.10 {
                    old_ord.size
                } else {
                    skew.adjusted_size
                };
                if counter_reduce_only {
                    let scale = 10_f64.powi(mkt.sz_decimals as i32);
                    counter_sz = (counter_sz.min(pos_szi.abs()) * scale).floor() / scale;
                    if counter_sz <= 0.0 {
                        continue;
                    }
                }
                let initial_px = if counter_is_buy {
                    (raw_px * skew.price_mult).min(mkt.mid_px * 0.9992)
                } else {
                    (raw_px * skew.price_mult).max(mkt.mid_px * 1.0008)
                };
                if let Some(placed_ord) = self
                    .place_grid_alo_with_retry(
                        &signer,
                        &mkt,
                        counter_lvl,
                        counter_is_buy,
                        initial_px,
                        counter_sz,
                        counter_reduce_only,
                    )
                    .await
                {
                    self.last_status_message = Some(format!(
                        "[HL約定＆反対注文] {} {} @ ${:.4} → {} {:.4} @ ${:.4} (累計確定 {:+.2}$)",
                        mkt.coin,
                        if old_ord.is_buy { "BUY" } else { "SELL" },
                        old_ord.price_usd,
                        if counter_is_buy { "BUY" } else { "SELL" },
                        placed_ord.size,
                        placed_ord.price_usd,
                        self.live_realized_pnl_usd
                    ));
                }
            }
        }

        changed |= self
            .restore_grid_after_guards(
                config,
                &signer,
                &mkt,
                (lo, hi),
                [pause_buys || at_max_long, pause_sells || at_max_short],
                !is_directional_grid && pos_szi.abs() <= 1e-8,
            )
            .await;

        // Auto-recenter grid only after continuous out-of-range dwell confirmation (>= 30m)
        // to filter transient breakout wicks; adapt width/rungs/bias dynamically and shrink adding side when underwater.
        let broke_down = mkt.mid_px < lo * 0.985;
        let broke_up = mkt.mid_px > hi * 1.015;
        let now_unix = unix_now_secs();
        let (new_since, dwell_ready, dwell_changed) = update_grid_out_of_range_dwell(
            self.grid_out_of_range_since_unix,
            broke_down || broke_up,
            now_unix,
            GRID_RECENTER_DWELL_SECS,
        );
        self.grid_out_of_range_since_unix = new_since;
        if dwell_changed {
            changed = true;
            if let Some(since) = new_since {
                tracing::info!(
                    coin = %mkt.coin,
                    mid_px = mkt.mid_px,
                    lo,
                    hi,
                    since,
                    "Started 30m out-of-range dwell confirmation timer before grid recenter"
                );
            }
        }
        let flat_follow_up = bias == GridDirectionBias::LongOnly && pos_szi.abs() <= 1e-8;
        let flat_follow_down = bias == GridDirectionBias::ShortOnly && pos_szi.abs() <= 1e-8;
        if dwell_ready
            && ((broke_down && ((!pause_buys && !at_max_long) || flat_follow_down))
                || (broke_up && ((!pause_sells && !at_max_short) || flat_follow_up)))
        {
            let atr_14_pct = self
                .mn_candles
                .get(&mkt.coin)
                .and_then(|c| compute_atr_14_pct(c));
            let effective_budget = self.effective_trading_budget_usd();
            match self.plan_grid(
                &self.preset_id,
                &mkt,
                effective_budget,
                safe_lev,
                mkt.mid_px,
                atr_14_pct,
            ) {
                Err(err) => {
                    warn!(
                        coin = %mkt.coin,
                        mid_px = mkt.mid_px,
                        effective_budget,
                        error = %err,
                        "Skipping grid recenter: recomputed size below HL $10 minimum; keeping existing orders"
                    );
                    self.last_status_message = Some(format!(
                        "⚠️ [HL自動リセンター見送り] 現在価格 ${:.4} で最小注文額($10)未満となるため既存注文を維持: {err:#}",
                        mkt.mid_px
                    ));
                }
                Ok(plan) => {
                    if self.daily_orders_placed.saturating_add(plan.grid_count as u32) <= max_daily {
                        let underwater_recenter = pos_upnl < 0.0 && pos_szi.abs() > 1e-8;
                        match self.cancel_all_open_orders(markets).await {
                            Err(err) => {
                                let msg = format!("{err:#}");
                                self.record_critical_exec_error(config, markets, "grid_recenter_cancel", &msg)
                                    .await;
                            }
                            Ok(_) => {
                                self.critical_exec_error_streak = 0;
                                match self
                                    .populate_grid_orders_with_opts(
                                        config,
                                        &mkt,
                                        plan.lower_usd,
                                        plan.upper_usd,
                                        plan.grid_count,
                                        plan.order_size,
                                        underwater_recenter,
                                        bias,
                                    )
                                    .await
                                {
                                    Ok((buys, sells)) => {
                                        self.critical_exec_error_streak = 0;
                                        self.order_size = plan.order_size;
                                        self.grid_lower_usd = Some(plan.lower_usd);
                                        self.grid_upper_usd = Some(plan.upper_usd);
                                        self.grid_out_of_range_since_unix = None;
                                        self.grid_count = plan.grid_count;
                                        changed = true;
                                        let mode_note = if underwater_recenter {
                                            " | 含み損縮小再配置"
                                        } else {
                                            ""
                                        };
                                        let fr_note = if plan.fr_center_shift_pct.abs() >= 0.1 {
                                            format!(" | FR偏重 {:+.1}%", plan.fr_center_shift_pct)
                                        } else {
                                            String::new()
                                        };
                                        self.last_status_message = Some(format!(
                                            "[HL自動リセンター] {} {} (±{:.1}% {}本{}{}) | 新レンジ ${:.4}〜${:.4} (買{}・売{}本 / lot {:.4})",
                                            mkt.coin,
                                            plan.preset_name,
                                            plan.half_pct,
                                            plan.grid_count,
                                            mode_note,
                                            fr_note,
                                            plan.lower_usd,
                                            plan.upper_usd,
                                            buys,
                                            sells,
                                            plan.order_size
                                        ));
                                        self.record_switch_event(
                                            "grid_recenter",
                                            self.strategy_mode.id(),
                                            &self.preset_id,
                                            &mkt.coin,
                                            self.strategy_mode.id(),
                                            &self.preset_id,
                                            &mkt.coin,
                                            &format!(
                                                "auto recenter ${:.4}..${:.4}",
                                                plan.lower_usd, plan.upper_usd
                                            ),
                                        );
                                    }
                                    Err(err) => {
                                        let msg = format!("{err:#}");
                                        self.record_critical_exec_error(
                                            config,
                                            markets,
                                            "grid_recenter_populate",
                                            &msg,
                                        )
                                        .await;
                                        if !self.circuit_breaker_tripped {
                                            match self
                                                .populate_grid_orders_with_opts(
                                                    config,
                                                    &mkt,
                                                    lo,
                                                    hi,
                                                    self.grid_count,
                                                    plan.order_size,
                                                    underwater_recenter,
                                                    bias,
                                                )
                                                .await
                                            {
                                                Ok((rb, rs)) => {
                                                    self.order_size = plan.order_size;
                                                    changed = true;
                                                    self.last_status_message = Some(format!(
                                                        "⚠️ [HLリセンター失敗→旧レンジ復旧] {} 買{rb}・売{rs}本を復元 ({msg})",
                                                        mkt.coin
                                                    ));
                                                }
                                                Err(rec_err) => {
                                                    self.last_status_message = Some(format!(
                                                        "⚠️ [HL自動リセンター・復旧両失敗] 新規失敗: {msg} / 復旧失敗: {rec_err:#}"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if changed {
            self.persist_live_state_checked(config, markets, "mm_mn").await;
        }
        Ok(())
    }

    pub(super) async fn tick_live_dynamic_mm(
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
        let spec = mm_preset_spec(&self.preset_id);
        let safe_lev = self
            .leverage
            .clamp(1, MAX_HL_LEVERAGE)
            .min(mkt.max_leverage.max(1));
        let equity = self.last_account.account_value_usd;
        let effective_budget = self.budget_usd.min(equity * 0.90);
        let (order_sz, max_notional) = validate_hl_mm_order_size(
            &mkt.coin,
            effective_budget,
            safe_lev,
            mkt.mark_px,
            mkt.sz_decimals,
        )?;
        self.order_size = order_sz;

        let pos_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);

        let open_oids: HashSet<u64> = self.last_open_orders.iter().map(|o| o.oid).collect();
        let mut changed = false;

        if let Some(old_bid) = self.mm_bid_order.clone() {
            if !open_oids.contains(&old_bid.oid) {
                self.live_fills_count += 1;
                if pos_szi <= 0.0 && self.mm_half_spread_pct > 0.0 {
                    self.live_realized_pnl_usd +=
                        old_bid.size * old_bid.price_usd * (self.mm_half_spread_pct / 100.0);
                }
                self.mm_bid_order = None;
                changed = true;
            }
        }
        if let Some(old_ask) = self.mm_ask_order.clone() {
            if !open_oids.contains(&old_ask.oid) {
                self.live_fills_count += 1;
                if pos_szi >= 0.0 && self.mm_half_spread_pct > 0.0 {
                    self.live_realized_pnl_usd +=
                        old_ask.size * old_ask.price_usd * (self.mm_half_spread_pct / 100.0);
                }
                self.mm_ask_order = None;
                changed = true;
            }
        }

        let (vol_1m, mom_10m) = self.short_vol_and_mom(&mkt.coin);
        let mut dec = compute_mm_quote(spec, mkt.mid_px, pos_szi, max_notional, vol_1m, mom_10m);
        if let Some(advice) = self.live_placement_advice(&mkt) {
            advice.adjust_mm_quote(&mut dec, mkt.mid_px, 10.10 / order_sz);
        }
        // Apply Feature 1 Crash-Buy-Pause (short-aware) & Squeeze-Sell-Pause (long-aware) to Dynamic MM
        if self.crash_buy_pause_effective(pos_szi) {
            dec.bid_px = None;
            dec.paused_buy = true;
        }
        if self.squeeze_sell_pause_effective(pos_szi) {
            dec.ask_px = None;
            dec.paused_sell = true;
        }
        self.mm_preview_bid_usd = dec.bid_px;
        self.mm_preview_ask_usd = dec.ask_px;
        self.mm_inventory_ratio = dec.inventory_ratio;
        self.mm_half_spread_pct = dec.half_spread_pct;
        self.mm_vol_pct = dec.vol_1m_pct;

        let mm_daily_limit = self.effective_max_daily_orders(config);
        let sz_str = format_hl_size(order_sz, mkt.sz_decimals);
        let force_requote = self.take_mm_requote_request(&mkt);
        let drift = if force_requote { f64::EPSILON } else { spec.requote_drift_bps };
        let mut incomplete = false;

        // Update Bid side if drifted beyond deadband or missing
        let cur_bid_px = self.mm_bid_order.as_ref().map(|o| o.price_usd);
        let can_place_buy = self.daily_orders_placed < mm_daily_limit || pos_szi < -1e-12;
        if needs_requote(cur_bid_px, dec.bid_px, drift) && (!force_requote || can_place_buy || dec.bid_px.is_none()) {
            let mut cancelled = true;
            if let Some(old) = self.mm_bid_order.take() {
                let mut res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                if res.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                }
                if res.is_err() {
                    warn!(coin = %mkt.coin, oid = old.oid, "MM bid cancel failed");
                    self.mm_bid_order = Some(old);
                    cancelled = false;
                    incomplete = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                changed = true;
            }
            if let Some(tgt_px) = dec.bid_px.filter(|_| cancelled) {
                if can_place_buy {
                    let mut safe_px = tgt_px.min(mkt.mid_px * 0.9994);
                    let mut placed = self
                        .client
                        .place_order(
                            &signer,
                            &HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: true,
                                price: format_hl_price(safe_px, mkt.sz_decimals),
                                size: sz_str.clone(),
                                reduce_only: false,
                                tif: "Alo",
                            },
                        )
                        .await;
                    if placed.is_err() {
                        safe_px = safe_px.min(mkt.mid_px * 0.9980);
                        placed = self
                            .client
                            .place_order(
                                &signer,
                                &HlOrderWire {
                                    asset: mkt.asset_index,
                                    is_buy: true,
                                    price: format_hl_price(safe_px, mkt.sz_decimals),
                                    size: sz_str.clone(),
                                    reduce_only: false,
                                    tif: "Alo",
                                },
                            )
                            .await;
                    }
                    if let Ok(HlOrderResult::Resting { oid }) = placed {
                        self.daily_orders_placed += 1;
                        self.mm_bid_order = Some(HlTrackedOrder {
                            oid,
                            level_idx: 0,
                            is_buy: true,
                            price_usd: safe_px,
                            size: order_sz,
                        });
                        changed = true;
                    } else {
                        incomplete = true;
                    }
                }
            }
        } else if force_requote && dec.bid_px.is_some() && !can_place_buy {
            incomplete = true;
        }

        // Update Ask side if drifted beyond deadband or missing
        let cur_ask_px = self.mm_ask_order.as_ref().map(|o| o.price_usd);
        let can_place_sell = self.daily_orders_placed < mm_daily_limit || pos_szi > 1e-12;
        if needs_requote(cur_ask_px, dec.ask_px, drift) && (!force_requote || can_place_sell || dec.ask_px.is_none()) {
            let mut cancelled = true;
            if let Some(old) = self.mm_ask_order.take() {
                let mut res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                if res.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    res = self.client.cancel_order(&signer, mkt.asset_index, old.oid).await;
                }
                if res.is_err() {
                    warn!(coin = %mkt.coin, oid = old.oid, "MM ask cancel failed");
                    self.mm_ask_order = Some(old);
                    cancelled = false;
                    incomplete = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                changed = true;
            }
            if let Some(tgt_px) = dec.ask_px.filter(|_| cancelled) {
                if can_place_sell {
                    let mut safe_px = tgt_px.max(mkt.mid_px * 1.0006);
                    let mut placed = self
                        .client
                        .place_order(
                            &signer,
                            &HlOrderWire {
                                asset: mkt.asset_index,
                                is_buy: false,
                                price: format_hl_price(safe_px, mkt.sz_decimals),
                                size: sz_str.clone(),
                                reduce_only: false,
                                tif: "Alo",
                            },
                        )
                        .await;
                    if placed.is_err() {
                        safe_px = safe_px.max(mkt.mid_px * 1.0020);
                        placed = self
                            .client
                            .place_order(
                                &signer,
                                &HlOrderWire {
                                    asset: mkt.asset_index,
                                    is_buy: false,
                                    price: format_hl_price(safe_px, mkt.sz_decimals),
                                    size: sz_str,
                                    reduce_only: false,
                                    tif: "Alo",
                                },
                            )
                            .await;
                    }
                    if let Ok(HlOrderResult::Resting { oid }) = placed {
                        self.daily_orders_placed += 1;
                        self.mm_ask_order = Some(HlTrackedOrder {
                            oid,
                            level_idx: 1,
                            is_buy: false,
                            price_usd: safe_px,
                            size: order_sz,
                        });
                        changed = true;
                    } else {
                        incomplete = true;
                    }
                }
            }
        } else if force_requote && dec.ask_px.is_some() && !can_place_sell {
            incomplete = true;
        }
        if force_requote {
            self.report_mm_requote(&mkt.coin, incomplete);
        }

        let bid_disp = self
            .mm_bid_order
            .as_ref()
            .map(|o| format!("${:.4}", o.price_usd))
            .unwrap_or_else(|| if dec.paused_buy { "急落停止".to_string() } else { "休止".to_string() });
        let ask_disp = self
            .mm_ask_order
            .as_ref()
            .map(|o| format!("${:.4}", o.price_usd))
            .unwrap_or_else(|| if dec.paused_sell { "急騰停止".to_string() } else { "休止".to_string() });
        self.last_status_message = Some(format!(
            "[LIVE 動的 MM] {} {}x {} | Bid {bid_disp} / Ask {ask_disp} | 幅±{:.2}% | 在庫 {:+.0}% | ボラ {:.2}%",
            mkt.coin,
            safe_lev,
            spec.label,
            dec.half_spread_pct,
            dec.inventory_ratio * 100.0,
            dec.vol_1m_pct
        ));

        if changed {
            let _synced = self.sync_account_checked(config, markets, "mm_mn").await;
            self.persist_live_state_checked(config, markets, "mm_mn").await;
        }
        Ok(())
    }

    /// Executes a single Market Neutral leg via Post-Only Maker (`Alo`) top-of-book chase
    /// (up to 3 attempts × 4.5s) with authoritative position verification after every cancel
    /// to prevent double-fills, falling back to `Ioc` only for any meaningful unfilled remainder.
    pub(super) async fn execute_mn_maker_chase_order(
        &mut self,
        signer: &PrivateKeySigner,
        mkt: &HlAssetMarket,
        is_buy: bool,
        target_sz: f64,
        reduce_only: bool,
        max_daily_orders: u32,
    ) -> Result<MnExecResult> {
        let user = self
            .account_address
            .ok_or_else(|| anyhow!("No account address configured"))?;
        let scale = 10_f64.powi(mkt.sz_decimals as i32);
        let step_sz = 1.0 / scale;
        let mut remaining_sz = (target_sz * scale).floor() / scale;
        if remaining_sz < step_sz {
            return Ok(MnExecResult {
                filled: false,
                used_maker: false,
                used_ioc: false,
            });
        }

        let start_szi = self
            .last_account
            .positions
            .iter()
            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
            .map(|p| p.szi)
            .unwrap_or(0.0);

        let mut used_maker = false;
        let mut used_ioc = false;
        let mut filled_any = false;

        for attempt in 0..MN_MAKER_MAX_ATTEMPTS {
            if !reduce_only && self.daily_orders_placed >= max_daily_orders {
                break;
            }
            if remaining_sz < step_sz {
                break;
            }
            if !reduce_only && remaining_sz * mkt.mark_px < 10.10 {
                break;
            }
            let Ok((best_bid, best_ask)) = self.client.fetch_l2_best_bid_ask(&mkt.coin).await else {
                break;
            };
            let adding_exposure = if is_buy { start_szi >= 0.0 } else { start_szi <= 0.0 };
            let advice = if attempt == 0 && !reduce_only && adding_exposure {
                self.live_placement_advice(mkt)
            } else {
                None
            };
            let maker_px = mn_first_maker_price(best_bid, best_ask, is_buy, advice);
            let sz_str = format_hl_size(remaining_sz, mkt.sz_decimals);
            if sz_str == "0" {
                break;
            }
            let mut price = format_hl_price(maker_px, mkt.sz_decimals);
            if advice.is_some() && !price.parse::<f64>().is_ok_and(|px| {
                px * remaining_sz >= 10.05 && (if is_buy { px < best_ask } else { px > best_bid })
            }) {
                price = format_hl_price(if is_buy { best_bid } else { best_ask }, mkt.sz_decimals);
            }
            let wire = HlOrderWire {
                asset: mkt.asset_index,
                is_buy,
                price,
                size: sz_str,
                reduce_only,
                tif: "Alo",
            };
            match self.client.place_order(signer, &wire).await {
                Ok(HlOrderResult::Filled { .. }) => {
                    self.daily_orders_placed += 1;
                    used_maker = true;
                    filled_any = true;
                    remaining_sz = 0.0;
                    break;
                }
                Ok(HlOrderResult::Resting { oid }) => {
                    self.daily_orders_placed += 1;
                    tokio::time::sleep(Duration::from_millis(MN_MAKER_WAIT_MS)).await;
                    let still_open = match self.client.fetch_open_orders(user).await {
                        Ok(orders) => orders.iter().any(|o| o.oid == oid),
                        Err(_) => true,
                    };
                    if !still_open {
                        used_maker = true;
                        filled_any = true;
                        remaining_sz = 0.0;
                        break;
                    }
                    // Cancel unfilled remainder before next chase attempt or IOC fallback
                    if self.client.cancel_order(signer, mkt.asset_index, oid).await.is_err() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        if let Err(err) = self.client.cancel_order(signer, mkt.asset_index, oid).await {
                            warn!(
                                coin = %mkt.coin,
                                oid,
                                error = %err,
                                "Retry cancel_order failed during MN maker chase"
                            );
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    // Authoritative exchange position check prevents race-condition double fills
                    if self.sync_account().await.is_ok() {
                        let cur_szi = self
                            .last_account
                            .positions
                            .iter()
                            .find(|p| p.coin.eq_ignore_ascii_case(&mkt.coin))
                            .map(|p| p.szi)
                            .unwrap_or(0.0);
                        let progress = if is_buy {
                            (cur_szi - start_szi).max(0.0)
                        } else {
                            (start_szi - cur_szi).max(0.0)
                        };
                        if progress >= step_sz * 0.5 {
                            used_maker = true;
                            filled_any = true;
                        }
                        remaining_sz = ((target_sz - progress).max(0.0) * scale).floor() / scale;
                        if reduce_only {
                            let max_close = (cur_szi.abs() * scale).floor() / scale;
                            remaining_sz = remaining_sz.min(max_close);
                        }
                        if remaining_sz < step_sz {
                            break;
                        }
                    }
                }
                Err(err) => {
                    if attempt + 1 == MN_MAKER_MAX_ATTEMPTS {
                        warn!(coin = %mkt.coin, attempt, error = %err, "MN Maker Alo attempt rejected; falling back to IOC");
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }

        // IOC fallback ONLY for actionable unfilled remainder so hedge is never left one-sided
        let need_ioc = remaining_sz >= step_sz
            && (reduce_only || remaining_sz * mkt.mark_px >= 10.05)
            && (reduce_only || self.daily_orders_placed < max_daily_orders);
        if need_ioc {
            let sz_str = format_hl_size(remaining_sz, mkt.sz_decimals);
            if sz_str != "0" {
                let ref_px = match self.client.fetch_l2_best_bid_ask(&mkt.coin).await {
                    Ok((bid, ask)) => {
                        if is_buy {
                            ask
                        } else {
                            bid
                        }
                    }
                    Err(_) => mkt.mark_px,
                };
                let slip = if reduce_only { 0.008 } else { 0.006 };
                let px = if is_buy {
                    ref_px * (1.0 + slip)
                } else {
                    ref_px * (1.0 - slip)
                };
                let wire = HlOrderWire {
                    asset: mkt.asset_index,
                    is_buy,
                    price: format_hl_price(px, mkt.sz_decimals),
                    size: sz_str,
                    reduce_only,
                    tif: "Ioc",
                };
                match self.client.place_order(signer, &wire).await {
                    Ok(_) => {
                        self.daily_orders_placed += 1;
                        used_ioc = true;
                        filled_any = true;
                    }
                    Err(err) => {
                        if !filled_any {
                            return Err(err);
                        }
                        warn!(coin = %mkt.coin, error = %err, "MN IOC remainder fallback failed after partial maker fill");
                    }
                }
            }
        }

        Ok(MnExecResult {
            filled: filled_any,
            used_maker,
            used_ioc,
        })
    }

    pub(super) fn build_mn_inputs(
        &self,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> (HashMap<String, f64>, HashMap<String, f64>) {
        let fr_map = markets
            .iter()
            .map(|(k, m)| (k.clone(), m.funding_apr_pct))
            .collect();
        let cur_signed = self
            .last_account
            .positions
            .iter()
            .map(|p| (p.coin.clone(), p.szi))
            .collect();
        (fr_map, cur_signed)
    }

    pub(super) fn evaluate_and_apply_mn_plan(
        &mut self,
        markets: &HashMap<String, HlAssetMarket>,
        base_target_gross: f64,
        safe_lev: u32,
        buffer_k: usize,
    ) -> Result<BrakedMnPlan> {
        let (fr_map, cur_signed) = self.build_mn_inputs(markets);
        let brake_opts = MnVolBrakeOpts {
            enabled: self.mn_vol_brake_enabled,
            base_leverage: safe_lev as f64,
            threshold_ann_vol_pct: self.strategy_params.mn_vol_brake_threshold_pct,
        };
        let braked = if self.strategy_mode == HlStrategyMode::ShortTermReversal {
            compute_reversal_plan_with_vol_brake(
                &self.mn_candles,
                &fr_map,
                &cur_signed,
                base_target_gross,
                buffer_k,
                self.strategy_params.rev_max_drop_24h_pct,
                brake_opts,
            )?
        } else {
            compute_mn_plan_with_vol_brake(
                &self.mn_candles,
                &fr_map,
                &cur_signed,
                base_target_gross,
                buffer_k,
                brake_opts,
            )?
        };
        self.mn_basket_ann_vol_pct = braked.vol_brake.realized_ann_vol_pct;
        self.mn_vol_brake_active = braked.brake_active;
        self.mn_effective_leverage = braked.effective_leverage;
        self.mn_preview_summary = Some(braked.summary_with_brake.clone());
        Ok(braked)
    }

    pub(super) async fn tick_live_market_neutral(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let now_unix = unix_now_secs();
        let is_rev = self.strategy_mode == HlStrategyMode::ShortTermReversal;
        let strat_tag = if is_rev { "短期平均回帰" } else { "MN" };
        let (rebal_secs, buffer_k, preset_label) = mn_preset_spec(&self.preset_id);
        let due = self.mn_last_rebal_unix == 0
            || now_unix.saturating_sub(self.mn_last_rebal_unix) >= rebal_secs;

        if !due {
            // Keep 12-coin 1h candles fresh (<= 1x/hr) so live 7d basket vol & Vol-Brake telemetry stay up to date
            self.refresh_mn_candles_if_needed(false).await;
            if self.mn_candles.len() >= 8 {
                let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
                let base_eq = self
                    .budget_usd
                    .min(self.last_account.account_value_usd * 0.90)
                    .max(10.0);
                let target_gross = (base_eq * safe_lev as f64).max(48.0);
                let _applied = self.evaluate_and_apply_mn_plan(markets, target_gross, safe_lev, buffer_k);
            }
            let rem = rebal_secs.saturating_sub(now_unix.saturating_sub(self.mn_last_rebal_unix));

            // If profit-lock or basket SL already triggered in this cycle, stay 100% cash until next scheduled rebalance
            if self.mn_locked_until_rebal_unix > now_unix && self.last_account.positions.is_empty() {
                self.last_status_message = Some(format!(
                    "[LIVE {strat_tag} 勝ち逃げ/防御 現金待機中] {} | 建玉 0件 (現金100%待機) | 次回リバランス {}h{:02}m後",
                    preset_label,
                    rem / 3600,
                    (rem % 3600) / 60
                ));
                return Ok(());
            }

            let mn_positions: Vec<_> = self
                .last_account
                .positions
                .iter()
                .filter(|p| {
                    MN_UNIVERSE_COINS
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&p.coin))
                })
                .cloned()
                .collect();
            let pos_count = mn_positions.len();
            let upnl: f64 = mn_positions.iter().map(|p| p.unrealized_pnl_usd).sum();

            // Check intraday basket trailing profit-lock (+2.0% -> -0.7% pullback) & hard SL (-2.5%)
            if pos_count > 0 {
                let cycle_base_eq = if self.mn_basket_base_equity_usd > 1.0 {
                    self.mn_basket_base_equity_usd
                } else {
                    self.last_account.account_value_usd.max(1.0)
                };
                let basket_pnl_pct = (upnl / cycle_base_eq) * 100.0;
                if basket_pnl_pct > self.mn_basket_peak_pnl_pct {
                    self.mn_basket_peak_pnl_pct = basket_pnl_pct;
                }
                let (should_lock, lock_reason) = check_mn_basket_exit_with_params(
                    basket_pnl_pct,
                    self.mn_basket_peak_pnl_pct,
                    &self.strategy_params,
                );
                if should_lock {
                    if !self.last_open_orders.is_empty() {
                        let _cancelled = self.cancel_all_open_orders_checked(config, markets, "mm_mn").await;
                    }
                    let max_daily = self.effective_max_daily_orders(config);
                    let mut closed_legs = 0usize;
                    for pos in mn_positions {
                        let Some(mkt) = markets.get(&pos.coin).cloned() else {
                            continue;
                        };
                        let is_buy = pos.szi < 0.0;
                        match self
                            .execute_mn_maker_chase_order(
                                &signer,
                                &mkt,
                                is_buy,
                                pos.szi.abs(),
                                true,
                                max_daily,
                            )
                            .await
                        {
                            Ok(res) if res.filled => {
                                self.live_fills_count += 1;
                                self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                                if res.used_maker {
                                    self.mn_maker_fills_count += 1;
                                }
                                if res.used_ioc {
                                    self.mn_ioc_fills_count += 1;
                                }
                                closed_legs += 1;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                warn!(coin = %pos.coin, error = %err, "MN basket lock close failed");
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    self.mn_locked_until_rebal_unix = self.mn_last_rebal_unix.saturating_add(rebal_secs);
                    self.mn_basket_peak_pnl_pct = 0.0;
                    let _synced = self.sync_account_checked(config, markets, "mm_mn").await;
                    if !self.last_open_orders.is_empty() {
                        let _cancelled = self.cancel_all_open_orders_checked(config, markets, "mm_mn").await;
                        let _synced = self.sync_account_checked(config, markets, "mm_mn").await;
                    }
                    self.last_status_message = Some(format!(
                        "[LIVE MN {lock_reason}] 確定 {:+.2}$ ({:+.2}%) | 決済 {closed_legs}件 → 次回リバランス ({}h{:02}m後) まで現金待機",
                        upnl,
                        basket_pnl_pct,
                        rem / 3600,
                        (rem % 3600) / 60
                    ));
                    self.persist_live_state_checked(config, markets, "mm_mn").await;
                    return Ok(());
                }
            }

            let brake_tag = if self.mn_vol_brake_active {
                format!(
                    " | ボラ減速 {:.2}x (7d {:.0}%)",
                    self.mn_effective_leverage, self.mn_basket_ann_vol_pct
                )
            } else {
                String::new()
            };
            let lock_tag = if self.strategy_params.mn_profit_lock_enabled
                && self.mn_basket_peak_pnl_pct >= self.strategy_params.mn_trail_activate_pct
            {
                format!(
                    " | 🎯トレール稼働 (最高 {:+.2}% / 利確 {:+.2}%)",
                    self.mn_basket_peak_pnl_pct,
                    self.mn_basket_peak_pnl_pct - self.strategy_params.mn_trail_pullback_pct
                )
            } else {
                String::new()
            };
            self.last_status_message = Some(format!(
                "[LIVE {strat_tag}] {} | L:[{}] / S:[{}] | 建玉 {}件 (含み {:+.2}$){}{} | 次回リバランス {}h{}m後",
                preset_label,
                self.mn_target_longs.join(","),
                self.mn_target_shorts.join(","),
                pos_count,
                upnl,
                brake_tag,
                lock_tag,
                rem / 3600,
                (rem % 3600) / 60
            ));
            return Ok(());
        }

        // Refresh 12-coin 1h candles before rebalancing
        self.refresh_mn_candles_if_needed(true).await;

        let equity = self.last_account.account_value_usd;
        let safe_lev = self.leverage.clamp(1, MAX_HL_MN_LEVERAGE);
        let effective_budget = self.budget_usd.min(equity * 0.90);
        let base_target_gross = effective_budget * (safe_lev as f64);

        let braked =
            self.evaluate_and_apply_mn_plan(markets, base_target_gross, safe_lev, buffer_k)?;
        let plan = braked.plan;
        let summary_with_brake = braked.summary_with_brake;

        let mut desired: HashMap<String, f64> = HashMap::new();
        for a in &plan.longs {
            desired.insert(a.coin.clone(), a.target_notional_usd);
        }
        for a in &plan.shorts {
            desired.insert(a.coin.clone(), -a.target_notional_usd);
        }

        // Clear any stray open orders first
        if !self.last_open_orders.is_empty() {
            let _cancelled = self.cancel_all_open_orders_checked(config, markets, "mm_mn").await;
        }

        let max_daily = self.effective_max_daily_orders(config);
        let mut executed = 0usize;
        let mut maker_legs = 0usize;
        let mut ioc_legs = 0usize;

        // Step 1: Close positions dropped from basket or flipped in direction (Post-Only Maker chase + IOC fallback)
        let existing_positions = self.last_account.positions.clone();
        for pos in existing_positions {
            let target_signed = desired.get(&pos.coin).copied().unwrap_or(0.0);
            let should_close = target_signed == 0.0 || target_signed.signum() != pos.szi.signum();
            if !should_close {
                continue;
            }
            let Some(mkt) = markets.get(&pos.coin).cloned() else {
                continue;
            };
            let is_buy = pos.szi < 0.0;
            match self
                .execute_mn_maker_chase_order(&signer, &mkt, is_buy, pos.szi.abs(), true, max_daily)
                .await
            {
                Ok(res) if res.filled => {
                    self.live_fills_count += 1;
                    self.live_realized_pnl_usd += pos.unrealized_pnl_usd;
                    if res.used_maker {
                        self.mn_maker_fills_count += 1;
                        maker_legs += 1;
                    }
                    if res.used_ioc {
                        self.mn_ioc_fills_count += 1;
                        ioc_legs += 1;
                    }
                    executed += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin = %pos.coin, error = %err, "MN close position failed");
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let _synced = self.sync_account_checked(config, markets, "mm_mn").await;

        // Step 2: Interleave Long & Short allocations (L0, S0, L1, S1, ...) to prevent one-sided exposure
        let max_pairs = plan.longs.len().max(plan.shorts.len());
        let mut ordered_legs = Vec::with_capacity(plan.longs.len() + plan.shorts.len());
        for idx in 0..max_pairs {
            if let Some(a) = plan.longs.get(idx) {
                ordered_legs.push(a.clone());
            }
            if let Some(a) = plan.shorts.get(idx) {
                ordered_legs.push(a.clone());
            }
        }

        for leg in ordered_legs {
            if self.daily_orders_placed >= max_daily {
                break;
            }
            let Some(mkt) = markets.get(&leg.coin).cloned() else {
                continue;
            };
            let coin_lev = safe_lev.min(mkt.max_leverage.max(1));
            if let Err(err) = self
                .client
                .update_leverage(&signer, mkt.asset_index, true, coin_lev)
                .await
            {
                warn!(
                    coin = %mkt.coin,
                    leverage = coin_lev,
                    error = %err,
                    "Failed updating MN leg leverage"
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;

            let target_signed = if leg.is_long {
                leg.target_notional_usd
            } else {
                -leg.target_notional_usd
            };
            let cur_ntl = self
                .last_account
                .positions
                .iter()
                .find(|p| p.coin.eq_ignore_ascii_case(&leg.coin))
                .map(|p| p.szi * mkt.mark_px)
                .unwrap_or(0.0);
            let delta_usd = target_signed - cur_ntl;

            // Skip tiny adjustments below Hyperliquid $10.50 minimum or < 10% deadband of target leg
            if delta_usd.abs() < 10.50
                || (cur_ntl.abs() > 1.0 && delta_usd.abs() < target_signed.abs() * MN_REBAL_DEADBAND_PCT)
            {
                continue;
            }

            let scale = 10_f64.powi(mkt.sz_decimals as i32);
            let step_sz = 1.0 / scale;
            let mut sz = ((delta_usd.abs() / mkt.mark_px) * scale).floor() / scale;
            if sz * mkt.mark_px < 10.10 {
                sz += step_sz;
            }
            if sz * mkt.mark_px < 10.05 {
                continue;
            }

            let is_buy = delta_usd > 0.0;
            match self
                .execute_mn_maker_chase_order(&signer, &mkt, is_buy, sz, false, max_daily)
                .await
            {
                Ok(res) if res.filled => {
                    self.live_fills_count += 1;
                    if res.used_maker {
                        self.mn_maker_fills_count += 1;
                        maker_legs += 1;
                    }
                    if res.used_ioc {
                        self.mn_ioc_fills_count += 1;
                        ioc_legs += 1;
                    }
                    executed += 1;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(coin = %leg.coin, error = %err, "MN leg order failed");
                }
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        self.mn_last_rebal_unix = now_unix;
        self.mn_target_longs = plan.longs.iter().map(|a| a.coin.clone()).collect();
        self.mn_target_shorts = plan.shorts.iter().map(|a| a.coin.clone()).collect();
        let _synced = self.sync_account_checked(config, markets, "mm_mn").await;
        // Defensive cleanup: never leave any stray open limit order after rebalance finishes
        if !self.last_open_orders.is_empty() {
            let _cancelled = self.cancel_all_open_orders_checked(config, markets, "mm_mn").await;
            let _synced = self.sync_account_checked(config, markets, "mm_mn").await;
        }
        self.mn_basket_base_equity_usd = self.last_account.account_value_usd.max(1.0);
        self.mn_basket_peak_pnl_pct = 0.0;
        self.mn_locked_until_rebal_unix = 0;
        self.last_status_message = Some(format!(
            "[LIVE {strat_tag} リバランス完了] {} ({}L/{}S, 実効{:.2}x, 執行{}件: Maker {}/IOC {}) | {}",
            preset_label,
            plan.top_k,
            plan.top_k,
            self.mn_effective_leverage,
            executed,
            maker_legs,
            ioc_legs,
            summary_with_brake
        ));
        self.persist_live_state_checked(config, markets, "mm_mn").await;
        Ok(())
    }
}
