use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{Address, Bytes, U256},
    sol_types::SolCall,
};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    config::LpBotConfig,
    contracts::{decode_slot0_raw, IMulticall3, IUniswapV3Pool},
    live::LpLiveTelemetry,
};

const Q96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0; // 2^96
const Q128_F64: f64 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0; // 2^128

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebalanceRecord {
    pub timestamp_unix: u64,
    pub pool_label: String,
    pub strategy_name: String,
    pub price_display: f64,
    pub price_unit: String,
    pub collected_fees_usd: f64,
    pub gas_cost_usd: f64,
    pub swap_fee_usd: f64,
    pub new_price_lower: f64,
    pub new_price_upper: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualLpStrategy {
    pub preset_index: usize,
    pub name: String,
    pub half_width_pct: f64,
    pub rebalance_delay_secs: u64,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: f64,
    pub initial_capital_usd: f64,
    pub orig_amt0: f64,
    pub orig_amt1: f64,
    pub uncollected_fee0_usd: f64,
    pub uncollected_fee1_usd: f64,
    pub total_fees_usd: f64,
    pub total_rebalance_cost_usd: f64,
    pub rebalance_count: u64,
    pub active_elapsed_secs: u64,
    pub in_range_secs: u64,
    pub out_of_range_since_unix: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolSimState {
    pub pool_id: String,
    pub current_tick: i32,
    pub sqrt_p_raw: f64,
    pub pool_active_liquidity: f64,
    pub last_fg0_hex: String,
    pub last_fg1_hex: String,
    pub last_update_unix: u64,
    pub strategies: Vec<VirtualLpStrategy>,
}

#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize)]
struct LpDiskState {
    capital_usd: f64,
    eth_price_usd: f64,
    btc_price_usd: f64,
    pools: HashMap<String, PoolSimState>,
    recent_rebalances: Vec<RebalanceRecord>,
}

pub struct LpState {
    pub latest_block_number: u64,
    pub latest_base_fee_wei: u128,
    pub eth_price_usd: f64,
    pub btc_price_usd: f64,
    pub usd_jpy_rate: f64,
    pub last_block_received_at: Instant,
    pub pools: HashMap<String, PoolSimState>,
    pub recent_rebalances: Vec<RebalanceRecord>,
    #[allow(dead_code)]
    pub last_saved_at: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct LpPoolView {
    pub id: String,
    pub label: String,
    pub address: Address,
    pub fee_tier_pct: f64,
    pub current_tick: i32,
    pub price_display: f64,
    pub price_unit: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LpStrategyView {
    pub pool_id: String,
    pub pool_label: String,
    pub strategy_name: String,
    pub half_width_pct: f64,
    pub rebalance_delay_secs: u64,
    pub price_lower: f64,
    pub price_upper: f64,
    pub current_price: f64,
    pub price_unit: String,
    pub in_range: bool,
    pub in_range_pct: f64,
    pub out_of_range_secs: u64,
    pub position_value_usd: f64,
    pub uncollected_fees_usd: f64,
    pub total_fees_usd: f64,
    pub realized_fee_apr_pct: f64,
    pub il_usd: f64,
    pub total_rebalance_cost_usd: f64,
    pub rebalance_count: u64,
    pub net_pnl_usd: f64,
    pub net_pnl_pct: f64,
    pub hodl_value_usd: f64,
    pub vs_hodl_usd: f64,
    pub elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LpDashboardSnapshot {
    pub chain: String,
    pub chain_id: u64,
    pub explorer_url: String,
    pub status: String,
    pub status_detail: String,
    pub uptime_secs: u64,
    pub server_time_unix: u64,
    pub latest_block_number: u64,
    pub last_block_age_secs: u64,
    pub stale_block_timeout_secs: u64,
    pub base_fee_gwei: f64,
    pub eth_price_usd: f64,
    pub btc_price_usd: f64,
    pub initial_capital_usd: f64,
    pub usd_jpy_rate: f64,
    pub scan_interval_secs: u64,
    pub pools: Vec<LpPoolView>,
    pub strategies: Vec<LpStrategyView>,
    pub recent_rebalances: Vec<RebalanceRecord>,
    pub live: LpLiveTelemetry,
}

impl LpDashboardSnapshot {
    pub fn initializing(config: &LpBotConfig, detail: impl Into<String>) -> Self {
        Self {
            chain: config.chain.clone(),
            chain_id: config.chain_id,
            explorer_url: config.explorer_url.clone(),
            status: "INITIALIZING".to_string(),
            status_detail: detail.into(),
            uptime_secs: 0,
            server_time_unix: unix_now_secs(),
            latest_block_number: 0,
            last_block_age_secs: 0,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: 0.0,
            eth_price_usd: 0.0,
            btc_price_usd: 0.0,
            initial_capital_usd: config.capital_usd,
            usd_jpy_rate: config.usd_jpy_rate,
            scan_interval_secs: config.scan_interval_secs,
            pools: Vec::new(),
            strategies: Vec::new(),
            recent_rebalances: Vec::new(),
            live: LpLiveTelemetry::from_config(config),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PoolOnchainSample {
    pub sqrt_p_raw: f64,
    pub tick: i32,
    pub active_liquidity: f64,
    pub fg0: U256,
    pub fg1: U256,
}

impl LpState {
    pub fn new() -> Self {
        Self {
            latest_block_number: 0,
            latest_base_fee_wei: 10_000_000,
            eth_price_usd: 0.0,
            btc_price_usd: 0.0,
            usd_jpy_rate: 155.0,
            last_block_received_at: Instant::now(),
            pools: HashMap::new(),
            recent_rebalances: Vec::new(),
            last_saved_at: Instant::now(),
        }
    }

    pub fn reset(&mut self) {
        self.pools.clear();
        self.recent_rebalances.clear();
    }

    #[allow(dead_code)]
    pub fn load_from_disk(&mut self, path: &Path, expected_capital_usd: f64) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read LP state {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let disk: LpDiskState = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse LP state {}", path.display()))?;
        if (disk.capital_usd - expected_capital_usd).abs() > 0.01 {
            info!(
                old_capital = disk.capital_usd,
                new_capital = expected_capital_usd,
                "LP_CAPITAL_USD changed; starting fresh simulation"
            );
            return Ok(false);
        }
        self.eth_price_usd = disk.eth_price_usd;
        self.btc_price_usd = disk.btc_price_usd;
        self.pools = disk.pools;
        self.recent_rebalances = disk.recent_rebalances;
        self.recent_rebalances.truncate(100);
        Ok(!self.pools.is_empty())
    }

    #[allow(dead_code)]
    pub fn save_to_disk(&mut self, path: &Path, capital_usd: f64) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = LpDiskState {
            capital_usd,
            eth_price_usd: self.eth_price_usd,
            btc_price_usd: self.btc_price_usd,
            pools: self.pools.clone(),
            recent_rebalances: self.recent_rebalances.clone(),
        };
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&payload)?;
        if fs::write(&tmp_path, &serialized).is_err() || fs::rename(&tmp_path, path).is_err() {
            fs::write(path, &serialized)
                .with_context(|| format!("Failed to write LP state {}", path.display()))?;
            let _ = fs::remove_file(&tmp_path);
        }
        self.last_saved_at = Instant::now();
        Ok(())
    }

    /// Applies one on-chain scan tick across all configured Base Uniswap v3 pools.
    /// Returns `true` if a rebalance occurred (so caller can persist immediately).
    pub fn apply_samples(
        &mut self,
        config: &LpBotConfig,
        samples: &HashMap<&'static str, PoolOnchainSample>,
        now_unix: u64,
    ) -> bool {
        if let (Some(spec), Some(s)) = (
            config.pools.iter().find(|p| p.id == "weth-usdc-500"),
            samples.get("weth-usdc-500"),
        ) {
            let px = raw_to_display_price(
                s.sqrt_p_raw,
                spec.token0_decimals,
                spec.token1_decimals,
                spec.invert_display_price,
            );
            if px > 100.0 && px.is_finite() {
                self.eth_price_usd = px;
            }
        }
        if let (Some(spec), Some(s)) = (
            config.pools.iter().find(|p| p.id == "cbbtc-usdc-500"),
            samples.get("cbbtc-usdc-500"),
        ) {
            let px = raw_to_display_price(
                s.sqrt_p_raw,
                spec.token0_decimals,
                spec.token1_decimals,
                spec.invert_display_price,
            );
            if px > 1_000.0 && px.is_finite() {
                self.btc_price_usd = px;
            }
        }

        if self.eth_price_usd <= 0.0 || self.btc_price_usd <= 0.0 {
            return false;
        }

        let mut rebalanced_any = false;
        let max_continuous_gap = config.scan_interval_secs.saturating_mul(6).max(120);

        for spec in &config.pools {
            let Some(sample) = samples.get(spec.id) else {
                continue;
            };
            let (p0_usd, p1_usd) = pool_token_usd_prices(spec.id, self.eth_price_usd, self.btc_price_usd);

            if !self.pools.contains_key(spec.id) {
                let strategies = spec
                    .presets
                    .iter()
                    .enumerate()
                    .map(|(idx, preset)| {
                        let (tl, tu) = aligned_range_ticks(
                            sample.tick,
                            preset.half_width_pct,
                            spec.tick_spacing,
                        );
                        let sqrt_pa = tick_to_sqrt_price_raw(tl);
                        let sqrt_pb = tick_to_sqrt_price_raw(tu);
                        let (liq, amt0, amt1) = calc_liquidity_for_usd(
                            config.capital_usd,
                            sample.sqrt_p_raw,
                            sqrt_pa,
                            sqrt_pb,
                            spec.token0_decimals,
                            spec.token1_decimals,
                            p0_usd,
                            p1_usd,
                        );
                        VirtualLpStrategy {
                            preset_index: idx,
                            name: preset.name.to_string(),
                            half_width_pct: preset.half_width_pct,
                            rebalance_delay_secs: preset.rebalance_delay_secs,
                            tick_lower: tl,
                            tick_upper: tu,
                            liquidity: liq,
                            initial_capital_usd: config.capital_usd,
                            orig_amt0: amt0,
                            orig_amt1: amt1,
                            uncollected_fee0_usd: 0.0,
                            uncollected_fee1_usd: 0.0,
                            total_fees_usd: 0.0,
                            total_rebalance_cost_usd: 0.0,
                            rebalance_count: 0,
                            active_elapsed_secs: 0,
                            in_range_secs: 0,
                            out_of_range_since_unix: None,
                        }
                    })
                    .collect();

                self.pools.insert(
                    spec.id.to_string(),
                    PoolSimState {
                        pool_id: spec.id.to_string(),
                        current_tick: sample.tick,
                        sqrt_p_raw: sample.sqrt_p_raw,
                        pool_active_liquidity: sample.active_liquidity,
                        last_fg0_hex: format!("{:#x}", sample.fg0),
                        last_fg1_hex: format!("{:#x}", sample.fg1),
                        last_update_unix: now_unix,
                        strategies,
                    },
                );
                continue;
            }

            let pool_state = self.pools.get_mut(spec.id).expect("exists");
            let prev_tick = pool_state.current_tick;
            let prev_fg0 = parse_u256_hex(&pool_state.last_fg0_hex);
            let prev_fg1 = parse_u256_hex(&pool_state.last_fg1_hex);
            let dt_secs = now_unix.saturating_sub(pool_state.last_update_unix);
            let continuous = dt_secs > 0 && dt_secs <= max_continuous_gap;

            for strat in &mut pool_state.strategies {
                let prev_in = prev_tick >= strat.tick_lower && prev_tick < strat.tick_upper;
                let curr_in = sample.tick >= strat.tick_lower && sample.tick < strat.tick_upper;

                if continuous {
                    strat.active_elapsed_secs += dt_secs;
                    if curr_in {
                        strat.in_range_secs += dt_secs;
                    }
                    let weight = match (prev_in, curr_in) {
                        (true, true) => 1.0,
                        (true, false) | (false, true) => 0.5,
                        (false, false) => 0.0,
                    };
                    if weight > 0.0 {
                        let (f0_usd, f1_usd) = compute_interval_fees_usd(
                            strat.liquidity,
                            prev_fg0,
                            sample.fg0,
                            prev_fg1,
                            sample.fg1,
                            spec.token0_decimals,
                            spec.token1_decimals,
                            p0_usd,
                            p1_usd,
                        );
                        let tick_fee = (f0_usd + f1_usd) * weight;
                        // Sanity guard against corrupted RPC responses
                        if tick_fee.is_finite() && tick_fee >= 0.0 && tick_fee <= strat.initial_capital_usd * 0.20 {
                            strat.uncollected_fee0_usd += f0_usd * weight;
                            strat.uncollected_fee1_usd += f1_usd * weight;
                            strat.total_fees_usd += tick_fee;
                        }
                    }
                }

                if curr_in {
                    strat.out_of_range_since_unix = None;
                } else {
                    let start_out = *strat.out_of_range_since_unix.get_or_insert(now_unix);
                    if now_unix.saturating_sub(start_out) >= strat.rebalance_delay_secs {
                        let (amt0, amt1) = calc_position_amounts(
                            strat.liquidity,
                            sample.sqrt_p_raw,
                            tick_to_sqrt_price_raw(strat.tick_lower),
                            tick_to_sqrt_price_raw(strat.tick_upper),
                            spec.token0_decimals,
                            spec.token1_decimals,
                        );
                        let v0_now = amt0 * p0_usd + strat.uncollected_fee0_usd;
                        let v1_now = amt1 * p1_usd + strat.uncollected_fee1_usd;
                        let gross_before = v0_now + v1_now;

                        let gas_usd = estimate_rebalance_gas_usd(
                            self.latest_base_fee_wei,
                            config.priority_fee_gwei,
                            config.rebalance_gas,
                            self.eth_price_usd,
                        );

                        let (new_lower, new_upper) = aligned_range_ticks(
                            sample.tick,
                            strat.half_width_pct,
                            spec.tick_spacing,
                        );
                        let new_pa = tick_to_sqrt_price_raw(new_lower);
                        let new_pb = tick_to_sqrt_price_raw(new_upper);
                        let (_, unit0, _unit1) = calc_liquidity_for_usd(
                            1.0,
                            sample.sqrt_p_raw,
                            new_pa,
                            new_pb,
                            spec.token0_decimals,
                            spec.token1_decimals,
                            p0_usd,
                            p1_usd,
                        );
                        let target_share0 = (unit0 * p0_usd).clamp(0.0, 1.0);
                        let gross_after_gas = (gross_before - gas_usd).max(0.0);
                        let swap_vol_usd = (v0_now - gross_after_gas * target_share0).abs();
                        let swap_fee_usd = swap_vol_usd * (spec.fee_tier_ppm as f64 / 1_000_000.0);
                        let total_cost = gas_usd + swap_fee_usd;

                        if gross_before > total_cost + 0.05 {
                            let new_cap = gross_before - total_cost;
                            let (new_liq, _, _) = calc_liquidity_for_usd(
                                new_cap,
                                sample.sqrt_p_raw,
                                new_pa,
                                new_pb,
                                spec.token0_decimals,
                                spec.token1_decimals,
                                p0_usd,
                                p1_usd,
                            );
                            let collected = strat.uncollected_fee0_usd + strat.uncollected_fee1_usd;
                            strat.liquidity = new_liq;
                            strat.tick_lower = new_lower;
                            strat.tick_upper = new_upper;
                            strat.uncollected_fee0_usd = 0.0;
                            strat.uncollected_fee1_usd = 0.0;
                            strat.out_of_range_since_unix = None;
                            strat.rebalance_count += 1;
                            strat.total_rebalance_cost_usd += total_cost;

                            let (disp_low, disp_high) = display_price_range(
                                new_lower,
                                new_upper,
                                spec.token0_decimals,
                                spec.token1_decimals,
                                spec.invert_display_price,
                            );
                            let curr_disp = raw_to_display_price(
                                sample.sqrt_p_raw,
                                spec.token0_decimals,
                                spec.token1_decimals,
                                spec.invert_display_price,
                            );
                            self.recent_rebalances.insert(
                                0,
                                RebalanceRecord {
                                    timestamp_unix: now_unix,
                                    pool_label: spec.label.to_string(),
                                    strategy_name: strat.name.clone(),
                                    price_display: curr_disp,
                                    price_unit: spec.display_price_unit.to_string(),
                                    collected_fees_usd: collected,
                                    gas_cost_usd: gas_usd,
                                    swap_fee_usd,
                                    new_price_lower: disp_low,
                                    new_price_upper: disp_high,
                                },
                            );
                            self.recent_rebalances.truncate(100);
                            rebalanced_any = true;
                        }
                    }
                }
            }

            pool_state.current_tick = sample.tick;
            pool_state.sqrt_p_raw = sample.sqrt_p_raw;
            pool_state.pool_active_liquidity = sample.active_liquidity;
            pool_state.last_fg0_hex = format!("{:#x}", sample.fg0);
            pool_state.last_fg1_hex = format!("{:#x}", sample.fg1);
            pool_state.last_update_unix = now_unix;
        }

        rebalanced_any
    }

    pub fn build_dashboard_snapshot(
        &self,
        config: &LpBotConfig,
        started_at: Instant,
        status_override: Option<(&str, &str)>,
        live: LpLiveTelemetry,
    ) -> LpDashboardSnapshot {
        let now = Instant::now();
        let now_unix = unix_now_secs();
        let last_block_age_secs = now.duration_since(self.last_block_received_at).as_secs();

        let (status, status_detail) = if let Some((s, d)) = status_override {
            (s.to_string(), d.to_string())
        } else if self.latest_block_number == 0 || self.pools.is_empty() {
            (
                "INITIALIZING".to_string(),
                "Base Uniswap v3 プールの初期データを取得中...".to_string(),
            )
        } else if last_block_age_secs > config.stale_block_timeout_secs {
            (
                "STALE".to_string(),
                format!(
                    "新規ブロックが {}秒間未受信 (閾値: {}秒)",
                    last_block_age_secs, config.stale_block_timeout_secs
                ),
            )
        } else {
            (
                "HEALTHY".to_string(),
                format!(
                    "Base Uniswap v3 集中流動性シミュレーター稼働中 ({}プール × 3レンジ幅 / {}秒間隔)",
                    config.pools.len(),
                    config.scan_interval_secs
                ),
            )
        };

        let mut pool_views = Vec::new();
        let mut strat_views = Vec::new();

        for spec in &config.pools {
            let Some(pstate) = self.pools.get(spec.id) else {
                continue;
            };
            let curr_disp = raw_to_display_price(
                pstate.sqrt_p_raw,
                spec.token0_decimals,
                spec.token1_decimals,
                spec.invert_display_price,
            );
            pool_views.push(LpPoolView {
                id: spec.id.to_string(),
                label: spec.label.to_string(),
                address: spec.pool_address,
                fee_tier_pct: spec.fee_tier_ppm as f64 / 10_000.0,
                current_tick: pstate.current_tick,
                price_display: curr_disp,
                price_unit: spec.display_price_unit.to_string(),
            });

            let (p0_usd, p1_usd) = pool_token_usd_prices(spec.id, self.eth_price_usd, self.btc_price_usd);

            for strat in &pstate.strategies {
                let (amt0, amt1) = calc_position_amounts(
                    strat.liquidity,
                    pstate.sqrt_p_raw,
                    tick_to_sqrt_price_raw(strat.tick_lower),
                    tick_to_sqrt_price_raw(strat.tick_upper),
                    spec.token0_decimals,
                    spec.token1_decimals,
                );
                let uncollected_fees_usd = strat.uncollected_fee0_usd + strat.uncollected_fee1_usd;
                let total_position_usd = amt0 * p0_usd + amt1 * p1_usd + uncollected_fees_usd;
                let hodl_value_usd = strat.orig_amt0 * p0_usd + strat.orig_amt1 * p1_usd;
                let net_pnl_usd = total_position_usd - strat.initial_capital_usd;
                let net_pnl_pct = if strat.initial_capital_usd > 0.0 {
                    (net_pnl_usd / strat.initial_capital_usd) * 100.0
                } else {
                    0.0
                };
                let vs_hodl_usd = total_position_usd - hodl_value_usd;
                // Total deviation relative to HODL excluding fee gains and rebalance costs
                let il_usd = vs_hodl_usd - strat.total_fees_usd + strat.total_rebalance_cost_usd;

                let in_range =
                    pstate.current_tick >= strat.tick_lower && pstate.current_tick < strat.tick_upper;
                let in_range_pct = if strat.active_elapsed_secs > 0 {
                    (strat.in_range_secs as f64 / strat.active_elapsed_secs as f64) * 100.0
                } else if in_range {
                    100.0
                } else {
                    0.0
                };
                let realized_fee_apr_pct =
                    if strat.active_elapsed_secs >= 30 && strat.initial_capital_usd > 0.0 {
                        (strat.total_fees_usd / strat.initial_capital_usd)
                            * (31_536_000.0 / strat.active_elapsed_secs as f64)
                            * 100.0
                    } else {
                        0.0
                    };
                let out_of_range_secs = strat
                    .out_of_range_since_unix
                    .map(|ts| now_unix.saturating_sub(ts))
                    .unwrap_or(0);
                let (price_lower, price_upper) = display_price_range(
                    strat.tick_lower,
                    strat.tick_upper,
                    spec.token0_decimals,
                    spec.token1_decimals,
                    spec.invert_display_price,
                );

                strat_views.push(LpStrategyView {
                    pool_id: spec.id.to_string(),
                    pool_label: spec.label.to_string(),
                    strategy_name: strat.name.clone(),
                    half_width_pct: strat.half_width_pct,
                    rebalance_delay_secs: strat.rebalance_delay_secs,
                    price_lower,
                    price_upper,
                    current_price: curr_disp,
                    price_unit: spec.display_price_unit.to_string(),
                    in_range,
                    in_range_pct,
                    out_of_range_secs,
                    position_value_usd: total_position_usd,
                    uncollected_fees_usd,
                    total_fees_usd: strat.total_fees_usd,
                    realized_fee_apr_pct,
                    il_usd,
                    total_rebalance_cost_usd: strat.total_rebalance_cost_usd,
                    rebalance_count: strat.rebalance_count,
                    net_pnl_usd,
                    net_pnl_pct,
                    hodl_value_usd,
                    vs_hodl_usd,
                    elapsed_secs: strat.active_elapsed_secs,
                });
            }
        }

        LpDashboardSnapshot {
            chain: config.chain.clone(),
            chain_id: config.chain_id,
            explorer_url: config.explorer_url.clone(),
            status,
            status_detail,
            uptime_secs: started_at.elapsed().as_secs(),
            server_time_unix: now_unix,
            latest_block_number: self.latest_block_number,
            last_block_age_secs,
            stale_block_timeout_secs: config.stale_block_timeout_secs,
            base_fee_gwei: self.latest_base_fee_wei as f64 / 1e9,
            eth_price_usd: self.eth_price_usd,
            btc_price_usd: self.btc_price_usd,
            initial_capital_usd: config.capital_usd,
            usd_jpy_rate: if self.usd_jpy_rate > 0.0 {
                self.usd_jpy_rate
            } else {
                config.usd_jpy_rate
            },
            scan_interval_secs: config.scan_interval_secs,
            pools: pool_views,
            strategies: strat_views,
            recent_rebalances: self.recent_rebalances.clone(),
            live,
        }
    }
}

/// Fetches `slot0`, `liquidity`, `feeGrowthGlobal0X128`, and `feeGrowthGlobal1X128`
/// for every configured Base Uniswap v3 pool in a single Multicall3 HTTP request.
pub async fn fetch_all_pool_samples(
    provider: &alloy::providers::DynProvider,
    config: &LpBotConfig,
) -> Result<HashMap<&'static str, PoolOnchainSample>> {
    let mut calls = Vec::with_capacity(config.pools.len() * 4);
    for spec in &config.pools {
        calls.push(IMulticall3::Call3 {
            target: spec.pool_address,
            allowFailure: true,
            callData: Bytes::from(IUniswapV3Pool::slot0Call {}.abi_encode()),
        });
        calls.push(IMulticall3::Call3 {
            target: spec.pool_address,
            allowFailure: true,
            callData: Bytes::from(IUniswapV3Pool::liquidityCall {}.abi_encode()),
        });
        calls.push(IMulticall3::Call3 {
            target: spec.pool_address,
            allowFailure: true,
            callData: Bytes::from(IUniswapV3Pool::feeGrowthGlobal0X128Call {}.abi_encode()),
        });
        calls.push(IMulticall3::Call3 {
            target: spec.pool_address,
            allowFailure: true,
            callData: Bytes::from(IUniswapV3Pool::feeGrowthGlobal1X128Call {}.abi_encode()),
        });
    }

    let multicall = IMulticall3::new(config.multicall3, provider);
    let results = multicall
        .aggregate3(calls)
        .call()
        .await
        .context("Multicall3 failed fetching Uniswap v3 pool state")?;

    if results.len() != config.pools.len() * 4 {
        return Err(anyhow!(
            "Unexpected Multicall3 length: expected {}, got {}",
            config.pools.len() * 4,
            results.len()
        ));
    }

    let mut out = HashMap::new();
    for (idx, spec) in config.pools.iter().enumerate() {
        let base = idx * 4;
        let r_s0 = &results[base];
        let r_liq = &results[base + 1];
        let r_fg0 = &results[base + 2];
        let r_fg1 = &results[base + 3];
        if !(r_s0.success && r_liq.success && r_fg0.success && r_fg1.success) {
            continue;
        }
        let Some((sqrt_x96, tick)) = decode_slot0_raw(&r_s0.returnData) else {
            continue;
        };
        let Ok(liq) = IUniswapV3Pool::liquidityCall::abi_decode_returns(&r_liq.returnData) else {
            continue;
        };
        let Ok(fg0) = IUniswapV3Pool::feeGrowthGlobal0X128Call::abi_decode_returns(&r_fg0.returnData)
        else {
            continue;
        };
        let Ok(fg1) = IUniswapV3Pool::feeGrowthGlobal1X128Call::abi_decode_returns(&r_fg1.returnData)
        else {
            continue;
        };

        let sqrt_p_raw = sqrt_price_x96_to_raw(sqrt_x96);
        if sqrt_p_raw <= 0.0 || !sqrt_p_raw.is_finite() {
            continue;
        }
        out.insert(
            spec.id,
            PoolOnchainSample {
                sqrt_p_raw,
                tick,
                active_liquidity: liq as f64,
                fg0,
                fg1,
            },
        );
    }
    Ok(out)
}

pub fn pool_token_usd_prices(pool_id: &str, eth_usd: f64, btc_usd: f64) -> (f64, f64) {
    match pool_id {
        "weth-usdc-500" | "weth-usdc-3000" => (eth_usd, 1.0),
        "cbbtc-usdc-500" => (1.0, btc_usd),
        "weth-cbbtc-500" => (eth_usd, btc_usd),
        _ => (eth_usd.max(1.0), 1.0),
    }
}

/// Derives live USD prices `(token0_usd, token1_usd)` for any Base Uniswap v3 pool from
/// `eth_usd`, `btc_usd`, and the pool's on-chain `sqrt_p_raw`.
pub fn pool_token_usd_prices_for_spec(
    spec: &crate::config::LpPoolSpec,
    sqrt_p_raw: f64,
    eth_usd: f64,
    btc_usd: f64,
) -> (f64, f64) {
    use crate::config::{BASE_CBBTC, BASE_USDC, BASE_WETH};
    let human_t1_per_t0 =
        (sqrt_p_raw * sqrt_p_raw) * 10_f64.powi(spec.token0_decimals as i32 - spec.token1_decimals as i32);
    if spec.token0 == BASE_WETH && spec.token1 == BASE_USDC {
        return (eth_usd, 1.0);
    }
    if spec.token0 == BASE_USDC && spec.token1 == BASE_CBBTC {
        return (1.0, btc_usd);
    }
    if spec.token0 == BASE_WETH && spec.token1 == BASE_CBBTC {
        return (eth_usd, btc_usd);
    }
    if spec.token0 == BASE_WETH {
        let p1 = if human_t1_per_t0 > 0.0 && human_t1_per_t0.is_finite() {
            eth_usd / human_t1_per_t0
        } else {
            0.0
        };
        return (eth_usd, p1);
    }
    if spec.token1 == BASE_WETH {
        let p0 = if human_t1_per_t0 > 0.0 && human_t1_per_t0.is_finite() {
            eth_usd * human_t1_per_t0
        } else {
            0.0
        };
        return (p0, eth_usd);
    }
    if spec.token0 == BASE_USDC {
        let p1 = if human_t1_per_t0 > 0.0 && human_t1_per_t0.is_finite() {
            1.0 / human_t1_per_t0
        } else {
            0.0
        };
        return (1.0, p1);
    }
    if spec.token1 == BASE_USDC {
        let p0 = if human_t1_per_t0 > 0.0 && human_t1_per_t0.is_finite() {
            human_t1_per_t0
        } else {
            0.0
        };
        return (p0, 1.0);
    }
    pool_token_usd_prices(spec.id, eth_usd, btc_usd)
}

pub fn sqrt_price_x96_to_raw(sqrt_price_x96: U256) -> f64 {
    u256_to_f64(sqrt_price_x96) / Q96_F64
}

pub fn tick_to_sqrt_price_raw(tick: i32) -> f64 {
    1.0001_f64.powf(tick as f64 / 2.0)
}

pub fn raw_to_display_price(
    sqrt_p_raw: f64,
    dec0: u8,
    dec1: u8,
    invert_display: bool,
) -> f64 {
    let raw_price = sqrt_p_raw * sqrt_p_raw;
    let human_price = raw_price * 10_f64.powi(dec0 as i32 - dec1 as i32);
    if human_price <= 0.0 || !human_price.is_finite() {
        return 0.0;
    }
    if invert_display {
        1.0 / human_price
    } else {
        human_price
    }
}

pub fn display_price_range(
    tick_lower: i32,
    tick_upper: i32,
    dec0: u8,
    dec1: u8,
    invert_display: bool,
) -> (f64, f64) {
    let p_a = raw_to_display_price(tick_to_sqrt_price_raw(tick_lower), dec0, dec1, invert_display);
    let p_b = raw_to_display_price(tick_to_sqrt_price_raw(tick_upper), dec0, dec1, invert_display);
    (p_a.min(p_b), p_a.max(p_b))
}

pub fn aligned_range_ticks(current_tick: i32, half_width_pct: f64, tick_spacing: i32) -> (i32, i32) {
    let spacing = tick_spacing.max(1);
    let factor = 1.0 + (half_width_pct.abs() / 100.0);
    let tick_delta = (factor.ln() / 1.0001_f64.ln()).round() as i32;
    let half_steps = ((tick_delta as f64 / spacing as f64).round() as i32).max(1);
    let center = (current_tick as f64 / spacing as f64).round() as i32 * spacing;
    let mut lower = center - half_steps * spacing;
    let mut upper = center + half_steps * spacing;
    while lower > current_tick {
        lower -= spacing;
    }
    while upper <= current_tick {
        upper += spacing;
    }
    (lower, upper)
}

#[allow(clippy::too_many_arguments)]
pub fn calc_liquidity_for_usd(
    capital_usd: f64,
    sqrt_p: f64,
    sqrt_pa: f64,
    sqrt_pb: f64,
    dec0: u8,
    dec1: u8,
    p0_usd: f64,
    p1_usd: f64,
) -> (f64, f64, f64) {
    if capital_usd <= 0.0 || sqrt_p <= 0.0 || sqrt_pa <= 0.0 || sqrt_pb <= sqrt_pa {
        return (0.0, 0.0, 0.0);
    }
    let scale0 = 10_f64.powi(dec0 as i32);
    let scale1 = 10_f64.powi(dec1 as i32);
    let (unit0_raw, unit1_raw) = if sqrt_p <= sqrt_pa {
        ((sqrt_pb - sqrt_pa) / (sqrt_pa * sqrt_pb), 0.0)
    } else if sqrt_p >= sqrt_pb {
        (0.0, sqrt_pb - sqrt_pa)
    } else {
        ((sqrt_pb - sqrt_p) / (sqrt_p * sqrt_pb), sqrt_p - sqrt_pa)
    };
    let usd_per_l = (unit0_raw / scale0) * p0_usd + (unit1_raw / scale1) * p1_usd;
    if usd_per_l <= 0.0 || !usd_per_l.is_finite() {
        return (0.0, 0.0, 0.0);
    }
    let l = capital_usd / usd_per_l;
    let amt0 = l * unit0_raw / scale0;
    let amt1 = l * unit1_raw / scale1;
    (l, amt0, amt1)
}

pub fn calc_position_amounts(
    liquidity: f64,
    sqrt_p: f64,
    sqrt_pa: f64,
    sqrt_pb: f64,
    dec0: u8,
    dec1: u8,
) -> (f64, f64) {
    if liquidity <= 0.0 || sqrt_p <= 0.0 || sqrt_pa <= 0.0 || sqrt_pb <= sqrt_pa {
        return (0.0, 0.0);
    }
    let scale0 = 10_f64.powi(dec0 as i32);
    let scale1 = 10_f64.powi(dec1 as i32);
    let (amt0_raw, amt1_raw) = if sqrt_p <= sqrt_pa {
        (liquidity * (sqrt_pb - sqrt_pa) / (sqrt_pa * sqrt_pb), 0.0)
    } else if sqrt_p >= sqrt_pb {
        (0.0, liquidity * (sqrt_pb - sqrt_pa))
    } else {
        (
            liquidity * (sqrt_pb - sqrt_p) / (sqrt_p * sqrt_pb),
            liquidity * (sqrt_p - sqrt_pa),
        )
    };
    (amt0_raw / scale0, amt1_raw / scale1)
}

#[allow(clippy::too_many_arguments)]
pub fn compute_interval_fees_usd(
    liquidity: f64,
    prev_fg0: U256,
    curr_fg0: U256,
    prev_fg1: U256,
    curr_fg1: U256,
    dec0: u8,
    dec1: u8,
    p0_usd: f64,
    p1_usd: f64,
) -> (f64, f64) {
    if liquidity <= 0.0 {
        return (0.0, 0.0);
    }
    let d0 = curr_fg0.wrapping_sub(prev_fg0);
    let d1 = curr_fg1.wrapping_sub(prev_fg1);
    let f0_raw = liquidity * (u256_to_f64(d0) / Q128_F64);
    let f1_raw = liquidity * (u256_to_f64(d1) / Q128_F64);
    let f0_usd = (f0_raw / 10_f64.powi(dec0 as i32)) * p0_usd;
    let f1_usd = (f1_raw / 10_f64.powi(dec1 as i32)) * p1_usd;
    (f0_usd.max(0.0), f1_usd.max(0.0))
}

fn estimate_rebalance_gas_usd(
    base_fee_wei: u128,
    priority_fee_gwei: f64,
    rebalance_gas: u64,
    eth_price_usd: f64,
) -> f64 {
    let total_wei = base_fee_wei as f64 + priority_fee_gwei.max(0.0) * 1e9;
    ((total_wei * rebalance_gas as f64) / 1e18) * eth_price_usd
}

pub fn u256_to_f64(val: U256) -> f64 {
    let limbs = val.as_limbs();
    let mut out = 0.0_f64;
    for &limb in limbs.iter().rev() {
        out = out * 18_446_744_073_709_551_616.0_f64 + (limb as f64);
    }
    out
}

fn parse_u256_hex(hex: &str) -> U256 {
    let clean = hex
        .trim()
        .strip_prefix("0x")
        .or_else(|| hex.trim().strip_prefix("0X"))
        .unwrap_or(hex.trim());
    U256::from_str_radix(clean, 16).unwrap_or(U256::ZERO)
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculates_exact_liquidity_and_il_across_price_moves() {
        // WETH (18) / USDC (6) at $2,000 -> human_price = 2000, raw_price = 2000 * 1e6 / 1e18 = 2e-9
        let sqrt_p = (2_000.0_f64 * 1e-12_f64).sqrt();
        let sqrt_pa = (1_800.0_f64 * 1e-12_f64).sqrt();
        let sqrt_pb = (2_200.0_f64 * 1e-12_f64).sqrt();

        let (liq, amt0, amt1) = calc_liquidity_for_usd(33.0, sqrt_p, sqrt_pa, sqrt_pb, 18, 6, 2_000.0, 1.0);
        assert!(liq > 0.0);
        let init_usd = amt0 * 2_000.0 + amt1 * 1.0;
        assert!((init_usd - 33.0).abs() < 1e-6);

        // Price drops below range ($1,700) -> 100% WETH (token0), 0 USDC
        let sqrt_low = (1_700.0_f64 * 1e-12_f64).sqrt();
        let (a0_low, a1_low) = calc_position_amounts(liq, sqrt_low, sqrt_pa, sqrt_pb, 18, 6);
        assert!(a0_low > amt0);
        assert_eq!(a1_low, 0.0);
        let lp_low_usd = a0_low * 1_700.0;
        let hodl_low_usd = amt0 * 1_700.0 + amt1;
        assert!(lp_low_usd < hodl_low_usd); // Impermanent loss

        // Price rises above range ($2,300) -> 0 WETH, 100% USDC
        let sqrt_high = (2_300.0_f64 * 1e-12_f64).sqrt();
        let (a0_high, a1_high) = calc_position_amounts(liq, sqrt_high, sqrt_pa, sqrt_pb, 18, 6);
        assert_eq!(a0_high, 0.0);
        assert!(a1_high > amt1);
        let lp_high_usd = a1_high;
        let hodl_high_usd = amt0 * 2_300.0 + amt1;
        assert!(lp_high_usd < hodl_high_usd); // Impermanent loss
    }

    #[test]
    fn computes_exact_q128_fee_growth_including_wraparound() {
        let q128 = U256::from(1u128) << 128;
        // Liquidity = 1e6; delta_fg1 = 2 * 2^128 -> fee1_raw = 2e6 -> 2.0 USDC ($2.00)
        let prev_fg1 = U256::MAX - q128 + U256::from(1u64); // wrapped near U256::MAX
        let curr_fg1 = q128; // wrapping_sub gives 2 * 2^128
        let (f0, f1) = compute_interval_fees_usd(
            1e6,
            U256::ZERO,
            U256::ZERO,
            prev_fg1,
            curr_fg1,
            18,
            6,
            2_000.0,
            1.0,
        );
        assert_eq!(f0, 0.0);
        assert!((f1 - 2.0).abs() < 1e-6);
    }

    #[test]
    fn triggers_delayed_rebalance_and_compounds_fees_minus_costs() {
        let cfg = LpBotConfig::from_env().unwrap();
        let mut st = LpState::new();
        st.latest_base_fee_wei = 10_000_000; // 0.01 gwei

        // Tick 0 corresponds to sqrt_p = 1.0 raw -> with WETH(18)/USDC(6): human price = 1e12 (not realistic),
        // Instead use realistic tick for $2,000 WETH/USDC: raw = 2e-9 -> tick = ln(2e-9)/ln(1.0001) = -200311
        let t0 = -200311;
        let btc_t0 = 36567; // cbBTC(8)/USDC(6) ~$70k: raw = (1/70000)/1e-2 = 0.0014285 -> tick ~ -65514? Use exact helper:
        let btc_sqrt = (1.0_f64 / 70_000.0_f64 * 100.0_f64).sqrt();
        let eth_sqrt = tick_to_sqrt_price_raw(t0);
        let ratio_sqrt = ((2_000.0_f64 / 70_000.0_f64) * 1e-10_f64).sqrt();

        let make_samples = |eth_tick: i32, fg1: U256| {
            let mut m = HashMap::new();
            m.insert(
                "weth-usdc-500",
                PoolOnchainSample {
                    sqrt_p_raw: tick_to_sqrt_price_raw(eth_tick),
                    tick: eth_tick,
                    active_liquidity: 1e17,
                    fg0: U256::ZERO,
                    fg1,
                },
            );
            m.insert(
                "cbbtc-usdc-500",
                PoolOnchainSample {
                    sqrt_p_raw: btc_sqrt,
                    tick: -65500.max(btc_t0 - 102081),
                    active_liquidity: 1e12,
                    fg0: U256::ZERO,
                    fg1: U256::ZERO,
                },
            );
            m.insert(
                "weth-cbbtc-500",
                PoolOnchainSample {
                    sqrt_p_raw: ratio_sqrt,
                    tick: -265000,
                    active_liquidity: 1e17,
                    fg0: U256::ZERO,
                    fg1: U256::ZERO,
                },
            );
            m
        };

        let s0 = make_samples(t0, U256::ZERO);
        assert!(!st.apply_samples(&cfg, &s0, 1_000));

        // 15s later still in range + earn realistic fees (~$0.50)
        let fg_step = U256::from(1u128 << 104);
        let s1 = make_samples(t0 + 5, fg_step);
        assert!(!st.apply_samples(&cfg, &s1, 1_015));
        assert!(st.pools["weth-usdc-500"].strategies[0].total_fees_usd > 0.0);

        // Move price +10% (out of ±4% narrow range, ~954 ticks higher); verify < 1800s dwell ignores transient wicks
        let out_tick = t0 + 1_200;
        let s2 = make_samples(out_tick, fg_step);
        assert!(!st.apply_samples(&cfg, &s2, 1_030));
        assert_eq!(st.pools["weth-usdc-500"].strategies[0].rebalance_count, 0);

        let mut ts = 1_045;
        while ts <= 2_000 {
            let step = make_samples(out_tick, fg_step);
            assert!(!st.apply_samples(&cfg, &step, ts));
            ts += 15;
        }
        assert_eq!(st.pools["weth-usdc-500"].strategies[0].rebalance_count, 0);

        // Continue waiting past the 30-minute (1800s) dwell threshold -> executes delayed rebalance
        let mut rebalanced = false;
        while ts <= 2_900 {
            let step = make_samples(out_tick, fg_step);
            if st.apply_samples(&cfg, &step, ts) {
                rebalanced = true;
                break;
            }
            ts += 15;
        }
        assert!(rebalanced);
        let narrow = &st.pools["weth-usdc-500"].strategies[0];
        assert_eq!(narrow.rebalance_count, 1);
        assert!(narrow.total_rebalance_cost_usd > 0.0);
        assert!(out_tick >= narrow.tick_lower && out_tick < narrow.tick_upper);
        assert!(!st.recent_rebalances.is_empty());
        let _ = eth_sqrt;
    }

    #[test]
    fn persists_and_reloads_lp_state_roundtrip() {
        let mut st = LpState::new();
        st.eth_price_usd = 1750.0;
        st.btc_price_usd = 70000.0;
        st.recent_rebalances.push(RebalanceRecord {
            timestamp_unix: 1_700_000_000,
            pool_label: "WETH/USDC (0.05%)".to_string(),
            strategy_name: "標準 (±8%)".to_string(),
            price_display: 1850.0,
            price_unit: "USD".to_string(),
            collected_fees_usd: 0.42,
            gas_cost_usd: 0.01,
            swap_fee_usd: 0.01,
            new_price_lower: 1702.0,
            new_price_upper: 1998.0,
        });
        st.pools.insert(
            "weth-usdc-500".to_string(),
            PoolSimState {
                pool_id: "weth-usdc-500".to_string(),
                current_tick: -201640,
                sqrt_p_raw: 0.0000418,
                pool_active_liquidity: 5e17,
                last_fg0_hex: "0x10".to_string(),
                last_fg1_hex: "0x20".to_string(),
                last_update_unix: 1_700_000_000,
                strategies: Vec::new(),
            },
        );

        let tmp = std::env::temp_dir().join(format!("lp_state_test_{}.json", std::process::id()));
        st.save_to_disk(&tmp, 33.0).unwrap();

        let mut loaded = LpState::new();
        assert!(loaded.load_from_disk(&tmp, 33.0).unwrap());
        assert!((loaded.eth_price_usd - 1750.0).abs() < 1e-9);
        assert_eq!(loaded.recent_rebalances.len(), 1);
        assert!(loaded.pools.contains_key("weth-usdc-500"));

        // Changing capital starts fresh cleanly
        let mut changed = LpState::new();
        assert!(!changed.load_from_disk(&tmp, 100.0).unwrap());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn propagates_usd_jpy_rate_into_dashboard_snapshot() {
        let mut cfg = LpBotConfig::from_env().unwrap();
        cfg.usd_jpy_rate = 152.4;

        let init_snap = LpDashboardSnapshot::initializing(&cfg, "init");
        assert!((init_snap.usd_jpy_rate - 152.4).abs() < 1e-9);

        let mut st = LpState::new();
        st.usd_jpy_rate = 159.45;
        let snap = st.build_dashboard_snapshot(&cfg, Instant::now(), None, LpLiveTelemetry::from_config(&cfg));
        assert!((snap.usd_jpy_rate - 159.45).abs() < 1e-9);
    }
}
