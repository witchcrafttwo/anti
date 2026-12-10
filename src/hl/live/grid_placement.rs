use super::*;
use crate::ai_committee::{call_gemini_json_with_thinking, GeminiEndpoint, GEMINI_API_BASE_URL};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

const REFRESH_SECS: u64 = 120 * 60;
const RETRY_SECS: u64 = 15 * 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GridPlacementMode {
    #[default]
    Standard,
    Ai,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct GridAdvice {
    buy_width_multiplier: f64,
    sell_width_multiplier: f64,
}

impl GridAdvice {
    fn valid(self) -> bool {
        (0.8..=1.2).contains(&self.buy_width_multiplier)
            && (0.8..=1.2).contains(&self.sell_width_multiplier)
    }

    pub(crate) fn adjust(self, mid: f64, lower: f64, upper: f64, within_base: bool) -> (f64, f64) {
        let scale = |factor: f64| if within_base { factor.min(1.0) } else { factor };
        (
            mid - (mid - lower) * scale(self.buy_width_multiplier),
            mid + (upper - mid) * scale(self.sell_width_multiplier),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveGrid {
    coin: String,
    strategy: HlStrategyMode,
    preset: String,
    phase: String,
    started_unix: u64,
    auto_predict: bool,
}

struct AdviceBatch {
    observed_unix: u64,
    by_coin: HashMap<String, (f64, GridAdvice)>,
}

#[derive(Default)]
pub(super) struct GridPlacement {
    pub(super) mode: GridPlacementMode,
    task: Option<JoinHandle<Result<AdviceBatch>>>,
    advice: Option<AdviceBatch>,
    next_request_unix: u64,
    rebuild: Option<ActiveGrid>,
    status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GridPlacementTelemetry {
    mode: GridPlacementMode,
    effective_mode: GridPlacementMode,
    updating: bool,
    status: Option<String>,
}

impl GridPlacement {
    pub(super) fn effective_mode(&self, ai_enabled: bool) -> GridPlacementMode {
        if ai_enabled { self.mode } else { GridPlacementMode::Standard }
    }

    pub(super) fn stop_ai(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.advice = None;
        self.next_request_unix = 0;
        if self.mode == GridPlacementMode::Ai {
            self.rebuild = None;
            self.status = None;
        }
    }
    #[cfg(test)]
    pub(super) fn receive_test_advice(&mut self, coin: &str, mid: f64, advice: GridAdvice) {
        let now = unix_now_secs();
        self.advice = Some(AdviceBatch {
            observed_unix: now,
            by_coin: HashMap::from([(coin.to_string(), (mid, advice))]),
        });
        self.next_request_unix = now + REFRESH_SECS;
    }

    pub(super) fn telemetry(&self, ai_enabled: bool) -> GridPlacementTelemetry {
        GridPlacementTelemetry {
            mode: self.mode,
            effective_mode: self.effective_mode(ai_enabled),
            updating: self.rebuild.is_some(),
            status: self.status.clone(),
        }
    }

    pub(super) fn advice(&self, coin: &str, mid: f64, now: u64) -> Option<GridAdvice> {
        let batch = self.advice.as_ref()?;
        let &(observed_mid, advice) = batch.by_coin.get(coin)?;
        (now.saturating_sub(batch.observed_unix) <= REFRESH_SECS + RETRY_SECS
            && (mid / observed_mid - 1.0).abs() <= 0.025)
            .then_some(advice)
    }
}

impl HlLiveManager {
    fn uses_auto_predict_grid(&self) -> bool {
        self.strategy_mode == HlStrategyMode::AutoPredict
            || (self.strategy_mode == HlStrategyMode::AiCommittee
                && self.ai_committee_sub_plan == "auto_predict"
                && self.ai_committee_pending_switch.is_none())
    }

    fn active_grid(&self) -> Option<ActiveGrid> {
        let auto_predict = self.uses_auto_predict_grid();
        let phase = match self.strategy_mode {
            HlStrategyMode::Grid | HlStrategyMode::DirectionalGrid => "grid",
            HlStrategyMode::AutoPredict | HlStrategyMode::AiCommittee
                if auto_predict
                    && matches!(
                        self.auto_predict_sub_mode.as_str(),
                        "grid" | "directional_grid"
                    ) =>
            {
                &self.auto_predict_sub_mode
            }
            HlStrategyMode::AiCommittee
                if self.ai_committee_pending_switch.is_none()
                    && matches!(
                        self.ai_committee_sub_plan.as_str(),
                        "grid_std" | "grid_tight" | "grid_wide" | "directional_grid"
                    ) =>
            {
                &self.ai_committee_sub_plan
            }
            _ => return None,
        };
        (self.is_live() && self.grid_lower_usd.is_some() && self.grid_upper_usd.is_some()).then(
            || ActiveGrid {
                coin: self.symbol.clone(),
                strategy: self.strategy_mode,
                preset: self.preset_id.clone(),
                phase: phase.to_string(),
                started_unix: if auto_predict {
                    self.auto_predict_last_switch_unix
                } else if self.strategy_mode == HlStrategyMode::AiCommittee {
                    self.ai_committee_last_switch_unix
                } else {
                    self.strategy_entry_unix
                },
                auto_predict,
            },
        )
    }

    pub(super) fn update_grid_placement(
        &mut self,
        config: &HlBotConfig,
        mode: GridPlacementMode,
    ) -> Result<(), String> {
        if mode == GridPlacementMode::Ai && !self.ai_enabled {
            return Err("AI機能をONにしてからAI判断を選んでください。".to_string());
        }
        if mode == GridPlacementMode::Ai && config.gemini_api_key.is_none() {
            return Err("AI判断を使うには Gemini API の設定が必要です。".to_string());
        }
        let previous = self.grid_placement.mode;
        self.grid_placement.mode = mode;
        if let Err(err) = self.save_to_disk(&config.live_state_path) {
            self.grid_placement.mode = previous;
            return Err(format!("グリッド配置方式を保存できませんでした（{err:#}）"));
        }
        self.disk_save_error_streak = 0;
        if mode == GridPlacementMode::Ai || !self.simulator.has_ai_grid_lane() {
            if let Some(task) = self.grid_placement.task.take() {
                task.abort();
            }
            self.grid_placement.next_request_unix = 0;
        }
        self.grid_placement.rebuild = self.active_grid();
        self.grid_placement.status = Some(
            match (mode, self.grid_placement.rebuild.is_some()) {
                (GridPlacementMode::Ai, true) => {
                    "AIで新しいレンジを計算してから、現在のグリッドを置き直します。"
                }
                (GridPlacementMode::Standard, true) => "ルールで計算し、現在のグリッドを置き直します。",
                _ => "配置方式を保存しました。次のグリッド配置から適用します。",
            }
            .to_string(),
        );
        Ok(())
    }

    pub(super) async fn refresh_grid_advice(
        &mut self,
        now: u64,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        if !self.ai_enabled {
            return;
        }
        let live_ai = self.grid_placement.mode == GridPlacementMode::Ai;
        if !live_ai && !self.simulator.has_ai_grid_lane() {
            if let Some(task) = self.grid_placement.task.take() {
                task.abort();
            }
            return;
        }
        if self
            .grid_placement
            .task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            let task = self
                .grid_placement
                .task
                .take()
                .expect("finished grid advice task");
            match task
                .await
                .context("Grid advice task failed")
                .and_then(|result| result)
            {
                Ok(batch) => {
                    self.grid_placement.advice = Some(batch);
                    self.grid_placement.next_request_unix = now.saturating_add(REFRESH_SECS);
                    if live_ai && self.grid_placement.rebuild.is_none() {
                        self.grid_placement.status = Some(
                            "AIの配置案を取得しました。次のグリッド配置に使います。".to_string(),
                        );
                    }
                }
                Err(err) => {
                    warn!(error = %err, "Could not refresh AI grid range advice");
                    self.grid_placement.next_request_unix = now.saturating_add(RETRY_SECS);
                    if live_ai {
                        self.grid_placement.rebuild = None;
                        self.grid_placement.status = Some("AIの配置案を取得できませんでした。有効な案がない場合はルールで計算します。".to_string());
                    }
                }
            }
        }
        if self.grid_placement.task.is_some() || now < self.grid_placement.next_request_unix {
            return;
        }
        let Some(key) = config.gemini_api_key.clone() else {
            return;
        };
        let mut inputs = BTreeMap::new();
        let mut mids = HashMap::new();
        for (coin, market) in markets {
            if !market.mid_px.is_finite() || market.mid_px <= 0.0 {
                continue;
            }
            let Some(candles) = self.mn_candles.get(coin) else {
                continue;
            };
            let start = candles.len().saturating_sub(24);
            if candles.len() - start < 12 {
                continue;
            }
            let bars: Vec<_> = candles[start..]
                .iter()
                .map(|bar| [bar.high, bar.low, bar.close])
                .collect();
            inputs.insert(coin.clone(), json!({"mid":market.mid_px,"funding_apr_pct":market.funding_apr_pct,"hourly_high_low_close":bars}));
            mids.insert(coin.clone(), market.mid_px);
        }
        if inputs.is_empty() {
            return;
        }
        let settings = self.ai_committee_settings(config);
        let model = settings.models.judge.clone();
        let thinking = settings.thinking.judge;
        let client = self.gemini_http.clone();
        self.grid_placement.task = Some(tokio::spawn(async move {
            let prompt = "Propose the buy-side and sell-side width of an existing perpetual grid using the latest range, support and resistance, and funding. Use independent multipliers of the existing distances from mid, between 0.8 and 1.2 inclusive. Use 1.0 on each side when evidence is weak. Never choose size, leverage, or direction. Return only a JSON object keyed by the supplied coin symbols. Each value must be {\"buy_width_multiplier\": number, \"sell_width_multiplier\": number}.";
            let payload: Value = json!({"markets": inputs});
            let (answer, _, _) = tokio::time::timeout(
                Duration::from_secs(60),
                call_gemini_json_with_thinking::<HashMap<String, GridAdvice>>(
                    GeminiEndpoint {
                        client: &client,
                        base_url: GEMINI_API_BASE_URL,
                        api_key: &key,
                    },
                    &model,
                    "Grid range",
                    prompt,
                    &payload,
                    thinking,
                    &[],
                ),
            )
            .await
            .context("Gemini grid advice timed out")?
            .map_err(|err| anyhow!("{err}"))?;
            let by_coin: HashMap<_, _> = answer
                .into_iter()
                .filter_map(|(coin, advice)| {
                    mids.get(&coin)
                        .copied()
                        .filter(|_| advice.valid())
                        .map(|mid| (coin, (mid, advice)))
                })
                .collect();
            if by_coin.is_empty() {
                return Err(anyhow!("Gemini did not return a valid grid range"));
            }
            Ok(AdviceBatch {
                observed_unix: now,
                by_coin,
            })
        }));
    }

    pub(super) fn apply_grid_advice(
        &self,
        mkt: &HlAssetMarket,
        anchor: f64,
        lower: f64,
        upper: f64,
        size: f64,
        within_base: bool,
    ) -> Option<(f64, f64)> {
        if self.grid_placement.effective_mode(self.ai_enabled) != GridPlacementMode::Ai {
            return None;
        }
        let advice = self
            .grid_placement
            .advice(&mkt.coin, mkt.mid_px, unix_now_secs())?;
        let (lo, hi) = advice.adjust(anchor, lower, upper, within_base);
        (lo < mkt.mid_px * 0.999 && hi > mkt.mid_px * 1.001 && lo * size >= 10.10)
            .then_some((lo, hi))
    }

    pub(super) fn plan_grid(
        &self,
        preset: &str,
        mkt: &HlAssetMarket,
        budget: f64,
        leverage: u32,
        anchor: f64,
        atr: Option<f64>,
    ) -> Result<DynamicGridPlan> {
        let mut plan = compute_dynamic_grid_plan(
            preset,
            &mkt.coin,
            budget,
            leverage,
            anchor,
            mkt.sz_decimals,
            atr,
            mkt.funding_apr_pct,
        )?;
        let within_base = self.uses_auto_predict_grid();
        if let Some((lo, hi)) = self.apply_grid_advice(
            mkt,
            anchor,
            plan.lower_usd,
            plan.upper_usd,
            plan.order_size,
            within_base,
        ) {
            plan.lower_usd = lo;
            plan.upper_usd = hi;
        }
        Ok(plan)
    }

    pub(super) async fn apply_requested_grid_placement(
        &mut self,
        config: &HlBotConfig,
        markets: &HashMap<String, HlAssetMarket>,
    ) {
        let Some(target) = self.grid_placement.rebuild.clone() else {
            return;
        };
        if self.active_grid().as_ref() != Some(&target) {
            self.grid_placement.rebuild = None;
            self.grid_placement.status = Some(
                "戦略または銘柄が変わりました。保存した方式は次の配置に使います。".to_string(),
            );
            return;
        }
        if (self.grid_placement.mode == GridPlacementMode::Ai && self.grid_placement.task.is_some())
            || self.crash_shield_eval.active
            || self.crash_shield_eval.squeeze_active
        {
            return;
        }
        if self.grid_placement.mode == GridPlacementMode::Ai
            && self.grid_placement.next_request_unix == 0
        {
            return;
        }
        let Some(mkt) = markets.get(&target.coin) else {
            return;
        };
        self.grid_placement.rebuild = None;
        let result = self.rebuild_active_grid(config, mkt, &target).await;
        self.grid_placement.status = Some(match result {
            Ok((buys, sells)) => format!(
                "{} のグリッドを置き直しました（買{buys}・売{sells}本）。",
                mkt.coin
            ),
            Err(err) => {
                warn!(error = %err, coin = %mkt.coin, "Could not rebuild active grid after changing placement mode");
                format!("グリッド再配置を完了できませんでした（{err:#}）")
            }
        });
        self.persist_live_state_checked(config, markets, "grid_placement")
            .await;
    }

    async fn rebuild_active_grid(
        &mut self,
        config: &HlBotConfig,
        mkt: &HlAssetMarket,
        target: &ActiveGrid,
    ) -> Result<(usize, usize)> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("取引署名が未設定"))?;
        let bias = if self.is_active_directional_grid() {
            self.directional_grid_bias
                .ok_or_else(|| anyhow!("方向限定グリッドの方向を再確認中です"))?
        } else {
            GridDirectionBias::Neutral
        };
        self.sync_account()
            .await
            .context("注文と建玉の確認に失敗しました")?;
        let budget = self.effective_trading_budget_usd();
        let leverage = self.effective_trading_leverage(mkt.max_leverage);
        let atr = self
            .mn_candles
            .get(&mkt.coin)
            .and_then(|bars| compute_atr_14_pct(bars));
        let auto_predict = target.auto_predict;
        let (lower, upper, count, size) = if auto_predict {
            let (half_pct, rungs) = if target.phase == "directional_grid" {
                (7.0, 10)
            } else {
                let (_, half_pct, rungs) = resolve_calm_grid_atr_spec(atr);
                (half_pct, rungs)
            };
            let (count, size) = select_feasible_hl_grid_rungs(
                &mkt.coin,
                budget,
                leverage.min(2),
                rungs,
                half_pct,
                mkt.mid_px,
                mkt.sz_decimals,
            )
            .ok_or_else(|| anyhow!("現在の予算では最小注文額を満たせません"))?;
            (
                mkt.mid_px * (1.0 - half_pct / 100.0),
                mkt.mid_px * (1.0 + half_pct / 100.0),
                count,
                size,
            )
        } else {
            let plan = compute_dynamic_grid_plan(
                &target.preset,
                &mkt.coin,
                budget,
                leverage,
                mkt.mid_px,
                mkt.sz_decimals,
                atr,
                mkt.funding_apr_pct,
            )?;
            (
                plan.lower_usd,
                plan.upper_usd,
                plan.grid_count,
                plan.order_size,
            )
        };
        let (mut lower, mut upper) = match self.grid_placement.mode {
            GridPlacementMode::Standard => (lower, upper),
            GridPlacementMode::Ai => self
                .apply_grid_advice(mkt, mkt.mid_px, lower, upper, size, auto_predict)
                .ok_or_else(|| anyhow!("現在価格と注文額に合うAIの配置案がありません"))?,
        };
        if auto_predict
            && self.auto_predict_grid_center > 0.0
            && self.auto_predict_grid_half_pct > 0.0
        {
            let stop_distance = self.auto_predict_grid_half_pct / 100.0;
            lower = lower.max(self.auto_predict_grid_center * (1.0 - stop_distance));
            upper = upper.min(self.auto_predict_grid_center * (1.0 + stop_distance));
        }
        if lower >= mkt.mid_px * 0.999 || upper <= mkt.mid_px * 1.001 {
            return Err(anyhow!("現在価格の上下に有効なグリッド幅を確保できません"));
        }
        if self.daily_orders_placed.saturating_add(count as u32)
            > self.effective_max_daily_orders(config)
        {
            return Err(anyhow!("日次発注枠が不足しています"));
        }

        let open_oids: HashSet<u64> = self
            .last_open_orders
            .iter()
            .filter(|order| order.coin == mkt.coin)
            .map(|order| order.oid)
            .collect();
        let tracked_oids: HashSet<u64> = self
            .tracked_orders
            .values()
            .map(|order| order.oid)
            .collect();
        self.cancel_tracked_grid_side(&signer, mkt, &open_oids, true)
            .await;
        self.cancel_tracked_grid_side(&signer, mkt, &open_oids, false)
            .await;
        // Keep the prior range and allow the normal grid repair if cancellation is partial.
        self.crash_shield_cancelled_buys = true;
        self.squeeze_shield_cancelled_sells = true;
        self.sync_account()
            .await
            .context("旧注文の取消を確認できませんでした")?;
        if self
            .last_open_orders
            .iter()
            .any(|order| tracked_oids.contains(&order.oid))
        {
            return Err(anyhow!("取消が未確認のグリッド注文があります"));
        }
        let other_oids: HashSet<u64> = self
            .last_open_orders
            .iter()
            .map(|order| order.oid)
            .collect();
        self.tracked_orders.clear();
        self.crash_shield_cancelled_buys = false;
        self.squeeze_shield_cancelled_sells = false;
        let underwater = self
            .last_account
            .positions
            .iter()
            .any(|pos| pos.coin == mkt.coin && pos.unrealized_pnl_usd < 0.0);
        let placed = self
            .populate_grid_orders_with_opts(
                config, mkt, lower, upper, count, size, underwater, bias,
            )
            .await;
        let placed = match placed {
            Ok(placed) => placed,
            Err(err) => {
                // A lost placement response can still leave an order at Hyperliquid.
                // Only restore the old grid if the new attempt left no open orders there.
                if self.sync_account().await.is_ok()
                    && self
                        .last_open_orders
                        .iter()
                        .all(|order| order.coin != mkt.coin || other_oids.contains(&order.oid))
                {
                    self.crash_shield_cancelled_buys = true;
                    self.squeeze_shield_cancelled_sells = true;
                }
                return Err(err);
            }
        };
        self.grid_lower_usd = Some(lower);
        self.grid_upper_usd = Some(upper);
        self.grid_count = count;
        self.order_size = size;
        self.grid_out_of_range_since_unix = None;
        Ok(placed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_grid_advice_is_bounded_and_rejected_when_stale_or_price_drifts() {
        let adjustment = GridAdvice {
            buy_width_multiplier: 1.2,
            sell_width_multiplier: 0.8,
        };
        assert!(adjustment.valid());
        assert_eq!(adjustment.adjust(100.0, 95.0, 105.0, false), (94.0, 104.0));
        assert_eq!(adjustment.adjust(100.0, 95.0, 105.0, true), (95.0, 104.0));
        assert!(!GridAdvice {
            buy_width_multiplier: 1.21,
            ..adjustment
        }
        .valid());

        let state = GridPlacement {
            mode: GridPlacementMode::Ai,
            advice: Some(AdviceBatch {
                observed_unix: 100,
                by_coin: HashMap::from([("SOL".to_string(), (100.0, adjustment))]),
            }),
            ..GridPlacement::default()
        };
        assert!(state.advice("SOL", 101.0, 101).is_some());
        assert!(state.advice("SOL", 103.0, 101).is_none());
        assert!(state.advice("BTC", 100.0, 101).is_none());
        assert!(state
            .advice("SOL", 100.0, 101 + REFRESH_SECS + RETRY_SECS)
            .is_none());
    }
}
