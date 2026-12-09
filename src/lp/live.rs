use std::{
    fs,
    io::Write as _,
    path::Path,
    str::FromStr,
    time::{Duration, Instant},
};

use alloy::{
    network::{EthereumWallet, NetworkTransactionBuilder, TransactionBuilder},
    primitives::{
        aliases::{I24, U160, U24},
        keccak256, Address, Bytes, B256, U256,
    },
    providers::{DynProvider, Provider},
    rpc::types::{TransactionReceipt, TransactionRequest},
    signers::local::PrivateKeySigner,
    sol_types::SolCall,
};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::{
    config::{LpBotConfig, LpExecutionMode, LpPoolSpec},
    contracts::{INonfungiblePositionManager, ISwapRouter02, IUniswapV3Pool, IERC20, IWETH},
    simulator::{
        aligned_range_ticks, calc_liquidity_for_usd, calc_position_amounts, display_price_range,
        pool_token_usd_prices_for_spec, sqrt_price_x96_to_raw, tick_to_sqrt_price_raw,
        unix_now_secs, LpState,
    },
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LpLiveTelemetry {
    pub mode: String,
    pub can_go_live: bool,
    pub wallet_address: Option<String>,
    pub selected_pool_id: String,
    pub selected_preset_index: usize,
    pub selected_preset_name: String,
    pub max_capital_usd: f64,
    pub min_eth_gas_reserve: f64,
    pub max_slippage_bps: u64,
    pub eth_balance: f64,
    pub weth_balance: f64,
    pub usdc_balance: f64,
    pub cbbtc_balance: f64,
    pub aero_balance: f64,
    pub virtual_balance: f64,
    pub wallet_total_usd: f64,
    pub active_token_id: Option<u64>,
    pub position_pool_id: Option<String>,
    pub position_pool_label: Option<String>,
    pub position_tick_lower: Option<i32>,
    pub position_tick_upper: Option<i32>,
    pub position_price_lower: Option<f64>,
    pub position_price_upper: Option<f64>,
    pub position_price_unit: Option<String>,
    pub position_liquidity: Option<String>,
    pub position_value_usd: f64,
    pub position_in_range: bool,
    pub position_out_of_range_secs: u64,
    #[serde(default)]
    pub position_awaiting_initial_range_entry: bool,
    pub uncollected_fee0: f64,
    pub uncollected_fee1: f64,
    pub uncollected_fees_usd: f64,
    pub live_mints: u64,
    pub live_rebalances: u64,
    pub live_collects: u64,
    pub daily_rebalances: u32,
    pub max_daily_rebalances: u32,
    pub daily_gas_spent_usd: f64,
    pub max_daily_gas_usd: f64,
    pub consecutive_failures: u32,
    pub circuit_breaker_tripped: bool,
    pub circuit_breaker_reason: Option<String>,
    pub last_tx_hash: Option<String>,
    pub last_status_message: Option<String>,
}

impl LpLiveTelemetry {
    pub fn from_config(config: &LpBotConfig) -> Self {
        let wallet_address = config
            .private_key
            .as_deref()
            .and_then(|pk| PrivateKeySigner::from_str(pk).ok())
            .map(|s| format!("{:#x}", s.address()));
        let preset_name = config
            .pools
            .iter()
            .find(|p| p.id == config.live_pool_id)
            .and_then(|p| p.presets.get(config.live_preset_index))
            .map(|pr| pr.name.to_string())
            .unwrap_or_else(|| "標準 (±8%)".to_string());

        Self {
            mode: config.execution_mode.label().to_string(),
            can_go_live: wallet_address.is_some(),
            wallet_address,
            selected_pool_id: config.live_pool_id.clone(),
            selected_preset_index: config.live_preset_index,
            selected_preset_name: preset_name,
            max_capital_usd: config.live_max_capital_usd,
            min_eth_gas_reserve: config.min_eth_gas_reserve,
            max_slippage_bps: config.max_slippage_bps,
            eth_balance: 0.0,
            weth_balance: 0.0,
            usdc_balance: 0.0,
            cbbtc_balance: 0.0,
            aero_balance: 0.0,
            virtual_balance: 0.0,
            wallet_total_usd: 0.0,
            active_token_id: None,
            position_pool_id: None,
            position_pool_label: None,
            position_tick_lower: None,
            position_tick_upper: None,
            position_price_lower: None,
            position_price_upper: None,
            position_price_unit: None,
            position_liquidity: None,
            position_value_usd: 0.0,
            position_in_range: false,
            position_out_of_range_secs: 0,
            position_awaiting_initial_range_entry: false,
            uncollected_fee0: 0.0,
            uncollected_fee1: 0.0,
            uncollected_fees_usd: 0.0,
            live_mints: 0,
            live_rebalances: 0,
            live_collects: 0,
            daily_rebalances: 0,
            max_daily_rebalances: config.max_daily_rebalances,
            daily_gas_spent_usd: 0.0,
            max_daily_gas_usd: config.max_daily_gas_usd,
            consecutive_failures: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            last_tx_hash: None,
            last_status_message: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRebalanceState {
    pub pool_id: String,
    #[serde(default)]
    pub token0: String,
    #[serde(default)]
    pub token1: String,
    #[serde(default)]
    pub fee_tier_ppm: u32,
    #[serde(default)]
    pub closed_token_id: Option<u64>,
    #[serde(default)]
    pub pre_existing_pool_token_ids: Vec<u64>,
    #[serde(default)]
    pub single_sided_above: Option<bool>,
    #[serde(default)]
    pub expected_tick_lower: Option<i32>,
    #[serde(default)]
    pub expected_tick_upper: Option<i32>,
    #[serde(default)]
    pub mint_tx_hash: Option<String>,
    #[serde(default)]
    pub mint_nonce: Option<u64>,
    #[serde(default)]
    pub started_at_unix: u64,
}

impl PendingRebalanceState {
    fn from_pool_spec(
        spec: &LpPoolSpec,
        closed_token_id: Option<u64>,
        pre_existing_pool_token_ids: Vec<u64>,
        single_sided_above: Option<bool>,
        started_at_unix: u64,
    ) -> Self {
        Self {
            pool_id: spec.id.to_string(),
            token0: format!("{:#x}", spec.token0),
            token1: format!("{:#x}", spec.token1),
            fee_tier_ppm: spec.fee_tier_ppm,
            closed_token_id,
            pre_existing_pool_token_ids,
            single_sided_above,
            expected_tick_lower: None,
            expected_tick_upper: None,
            mint_tx_hash: None,
            mint_nonce: None,
            started_at_unix,
        }
    }

    fn from_legacy(
        pool_id: String,
        single_sided_above: Option<bool>,
        config: &LpBotConfig,
    ) -> Self {
        if let Some(spec) = config.pools.iter().find(|p| p.id == pool_id) {
            Self::from_pool_spec(spec, None, Vec::new(), single_sided_above, 0)
        } else {
            Self {
                pool_id,
                token0: String::new(),
                token1: String::new(),
                fee_tier_ppm: 0,
                closed_token_id: None,
                pre_existing_pool_token_ids: Vec::new(),
                single_sided_above,
                expected_tick_lower: None,
                expected_tick_upper: None,
                mint_tx_hash: None,
                mint_nonce: None,
                started_at_unix: 0,
            }
        }
    }

    fn matches_new_position(&self, pos: &OnchainPositionInfo, config: &LpBotConfig) -> bool {
        if pos.pool_id != self.pool_id {
            return false;
        }
        if self.closed_token_id == Some(pos.token_id) {
            return false;
        }
        if self.pre_existing_pool_token_ids.contains(&pos.token_id) {
            return false;
        }
        if !self.token0.is_empty() && !self.token1.is_empty() {
            let Some(spec) = config.pools.iter().find(|p| p.id == pos.pool_id) else {
                return false;
            };
            if !format!("{:#x}", spec.token0).eq_ignore_ascii_case(&self.token0)
                || !format!("{:#x}", spec.token1).eq_ignore_ascii_case(&self.token1)
                || spec.fee_tier_ppm != self.fee_tier_ppm
            {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialRangeSide {
    BelowRange,
    AboveRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialRangeEntryWait {
    pub token_id: u64,
    pub pool_id: String,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub initial_side: InitialRangeSide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeMonitorDecision {
    InRange { cleared_initial_wait: bool },
    AwaitingInitialRangeEntry,
    OutOfRangeNormal { cleared_initial_wait: bool },
}

fn evaluate_lp_range_monitor(
    pos: &OnchainPositionInfo,
    current_tick: i32,
    wait: Option<&InitialRangeEntryWait>,
) -> RangeMonitorDecision {
    if current_tick >= pos.tick_lower && current_tick < pos.tick_upper {
        return RangeMonitorDecision::InRange {
            cleared_initial_wait: wait.is_some(),
        };
    }
    let current_side = if current_tick < pos.tick_lower {
        InitialRangeSide::BelowRange
    } else {
        InitialRangeSide::AboveRange
    };
    if wait.is_some_and(|w| {
        w.token_id == pos.token_id && w.pool_id == pos.pool_id && w.initial_side == current_side
    }) {
        RangeMonitorDecision::AwaitingInitialRangeEntry
    } else {
        RangeMonitorDecision::OutOfRangeNormal {
            cleared_initial_wait: wait.is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LpLiveDiskState {
    selected_pool_id: String,
    selected_preset_index: usize,
    live_mints: u64,
    live_rebalances: u64,
    live_collects: u64,
    utc_day: u64,
    daily_rebalances: u32,
    daily_gas_spent_usd: f64,
    out_of_range_since_unix: Option<u64>,
    #[serde(default)]
    last_compound_unix: u64,
    last_tx_hash: Option<String>,
    #[serde(default)]
    pending_rebalance_pool_id: Option<String>,
    #[serde(default)]
    pending_rebalance_single_sided: Option<bool>,
    #[serde(default)]
    pending_rebalance: Option<PendingRebalanceState>,
    #[serde(default)]
    awaiting_initial_range_entry: Option<InitialRangeEntryWait>,
    #[serde(default)]
    circuit_breaker_tripped: bool,
    #[serde(default)]
    circuit_breaker_reason: Option<String>,
}

#[derive(Debug)]
pub enum LpControlAction {
    SetMode(LpExecutionMode),
    SelectConfig {
        pool_id: Option<String>,
        preset_index: Option<usize>,
    },
    Verify,
    CollectFees,
    ClosePosition,
    ResetBreaker,
}

#[derive(Debug)]
pub struct LpModeCommand {
    pub action: LpControlAction,
    pub reply_tx: oneshot::Sender<Result<LpLiveTelemetry, String>>,
}

use tokio::sync::oneshot;

#[derive(Debug, Clone)]
struct OnchainPositionInfo {
    token_id: u64,
    pool_id: String,
    tick_lower: i32,
    tick_upper: i32,
    liquidity: u128,
    tokens_owed0: u128,
    tokens_owed1: u128,
}

#[derive(Debug, Clone)]
struct WalletRawBalances {
    eth_wei: U256,
    weth: U256,
    usdc: U256,
    cbbtc: U256,
    aero: U256,
    virtual_tok: U256,
}

pub struct LpLiveManager {
    signer: Option<PrivateKeySigner>,
    mode: LpExecutionMode,
    selected_pool_id: String,
    selected_preset_index: usize,
    live_mints: u64,
    live_rebalances: u64,
    live_collects: u64,
    utc_day: u64,
    daily_rebalances: u32,
    daily_gas_spent_usd: f64,
    consecutive_failures: u32,
    circuit_breaker_tripped: bool,
    circuit_breaker_reason: Option<String>,
    out_of_range_since_unix: Option<u64>,
    last_compound_unix: u64,
    last_tx_hash: Option<String>,
    last_status_message: Option<String>,
    last_sync_at: Instant,
    cached_balances: Option<WalletRawBalances>,
    cached_positions: Vec<OnchainPositionInfo>,
    cached_position: Option<OnchainPositionInfo>,
    pending_rebalance: Option<PendingRebalanceState>,
    awaiting_initial_range_entry: Option<InitialRangeEntryWait>,
    last_sent_nonce: Option<u64>,
    receipt_poll_attempts: usize,
    receipt_poll_interval: Duration,
}

impl LpLiveManager {
    pub fn initialize(config: &LpBotConfig) -> Result<Self> {
        let signer = match config.private_key.as_deref() {
            Some(pk) => Some(
                PrivateKeySigner::from_str(pk)
                    .context("Failed to initialize LP wallet signer from LP_PRIVATE_KEY")?,
            ),
            None => None,
        };

        let mut mgr = Self {
            signer,
            mode: if config.execution_mode == LpExecutionMode::Live && config.private_key.is_some()
            {
                LpExecutionMode::Live
            } else {
                LpExecutionMode::DryRun
            },
            selected_pool_id: config.live_pool_id.clone(),
            selected_preset_index: config.live_preset_index.min(2),
            live_mints: 0,
            live_rebalances: 0,
            live_collects: 0,
            utc_day: current_utc_day(),
            daily_rebalances: 0,
            daily_gas_spent_usd: 0.0,
            consecutive_failures: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            out_of_range_since_unix: None,
            last_compound_unix: 0,
            last_tx_hash: None,
            last_status_message: None,
            last_sync_at: Instant::now() - Duration::from_secs(120),
            cached_balances: None,
            cached_positions: Vec::new(),
            cached_position: None,
            pending_rebalance: None,
            awaiting_initial_range_entry: None,
            last_sent_nonce: None,
            receipt_poll_attempts: 30,
            receipt_poll_interval: Duration::from_millis(1500),
        };

        let _ = mgr.load_from_disk(&config.live_state_path, config);
        if mgr.signer.is_none() {
            mgr.mode = LpExecutionMode::DryRun;
            mgr.last_status_message = Some(
                "未設定: .env.lp.base に LP_PRIVATE_KEY を設定するとワンボタンで Base 本番 LP 運用ができます".to_string(),
            );
        } else if let Some(ref pending) = mgr.pending_rebalance {
            mgr.last_status_message = Some(format!(
                "リバランス復旧待ち ({}): 新規 NFT の作成/TX 照会を継続します",
                pending.pool_id
            ));
        } else {
            mgr.last_status_message = Some(match mgr.mode {
                LpExecutionMode::Live => "本番 LP 自動管理 (LIVE) 有効".to_string(),
                LpExecutionMode::DryRun => {
                    "準備完了: 「残高・契約確認」または「本番 LP 開始」ボタンからすぐ起動できます".to_string()
                }
            });
        }

        Ok(mgr)
    }

    pub fn build_telemetry(&self, config: &LpBotConfig, sim: &LpState) -> LpLiveTelemetry {
        let mut t = LpLiveTelemetry::from_config(config);
        t.mode = if self.circuit_breaker_tripped {
            "CIRCUIT_BREAKER".to_string()
        } else {
            self.mode.label().to_string()
        };
        t.can_go_live = self.signer.is_some();
        t.wallet_address = self.signer.as_ref().map(|s| format!("{:#x}", s.address()));
        t.selected_pool_id = self.selected_pool_id.clone();
        t.selected_preset_index = self.selected_preset_index;
        t.selected_preset_name = config
            .pools
            .iter()
            .find(|p| p.id == self.selected_pool_id)
            .and_then(|p| p.presets.get(self.selected_preset_index))
            .map(|pr| pr.name.to_string())
            .unwrap_or_else(|| "標準".to_string());

        if let Some(ref bal) = self.cached_balances {
            t.eth_balance = raw_to_f64(bal.eth_wei, 18);
            t.weth_balance = raw_to_f64(bal.weth, 18);
            t.usdc_balance = raw_to_f64(bal.usdc, 6);
            t.cbbtc_balance = raw_to_f64(bal.cbbtc, 8);
            t.aero_balance = raw_to_f64(bal.aero, 18);
            t.virtual_balance = raw_to_f64(bal.virtual_tok, 18);
            let aero_usd = config
                .pools
                .iter()
                .find(|p| p.id == "aero-weth-3000")
                .and_then(|spec| sim.pools.get(spec.id).map(|ps| (spec, ps)))
                .map(|(spec, ps)| {
                    pool_token_usd_prices_for_spec(spec, ps.sqrt_p_raw, sim.eth_price_usd, sim.btc_price_usd).1
                })
                .unwrap_or(0.0);
            let virtual_usd = config
                .pools
                .iter()
                .find(|p| p.id == "virtual-weth-3000")
                .and_then(|spec| sim.pools.get(spec.id).map(|ps| (spec, ps)))
                .map(|(spec, ps)| {
                    pool_token_usd_prices_for_spec(spec, ps.sqrt_p_raw, sim.eth_price_usd, sim.btc_price_usd).0
                })
                .unwrap_or(0.0);
            t.wallet_total_usd = (t.eth_balance + t.weth_balance) * sim.eth_price_usd
                + t.usdc_balance
                + t.cbbtc_balance * sim.btc_price_usd
                + t.aero_balance * aero_usd
                + t.virtual_balance * virtual_usd;
        }

        if let Some(ref pos) = self.cached_position {
            t.active_token_id = Some(pos.token_id);
            t.position_pool_id = Some(pos.pool_id.clone());
            t.position_tick_lower = Some(pos.tick_lower);
            t.position_tick_upper = Some(pos.tick_upper);
            t.position_liquidity = Some(pos.liquidity.to_string());

            if let (Some(spec), Some(pool_sim)) = (
                config.pools.iter().find(|p| p.id == pos.pool_id),
                sim.pools.get(&pos.pool_id),
            ) {
                t.position_pool_label = Some(spec.label.to_string());
                t.position_price_unit = Some(spec.display_price_unit.to_string());
                let (pl, pu) = display_price_range(
                    pos.tick_lower,
                    pos.tick_upper,
                    spec.token0_decimals,
                    spec.token1_decimals,
                    spec.invert_display_price,
                );
                t.position_price_lower = Some(pl);
                t.position_price_upper = Some(pu);
                t.position_in_range =
                    pool_sim.current_tick >= pos.tick_lower && pool_sim.current_tick < pos.tick_upper;
                t.position_awaiting_initial_range_entry = matches!(
                    evaluate_lp_range_monitor(
                        pos,
                        pool_sim.current_tick,
                        self.awaiting_initial_range_entry.as_ref(),
                    ),
                    RangeMonitorDecision::AwaitingInitialRangeEntry
                );
                t.position_out_of_range_secs =
                    if t.position_in_range || t.position_awaiting_initial_range_entry {
                        0
                    } else {
                        self.out_of_range_since_unix
                            .map(|ts| unix_now_secs().saturating_sub(ts))
                            .unwrap_or(0)
                    };

                let (amt0, amt1) = calc_position_amounts(
                    pos.liquidity as f64,
                    pool_sim.sqrt_p_raw,
                    tick_to_sqrt_price_raw(pos.tick_lower),
                    tick_to_sqrt_price_raw(pos.tick_upper),
                    spec.token0_decimals,
                    spec.token1_decimals,
                );
                let (p0_usd, p1_usd) = pool_token_usd_prices_for_spec(
                    spec,
                    pool_sim.sqrt_p_raw,
                    sim.eth_price_usd,
                    sim.btc_price_usd,
                );
                let fee0 = raw_to_f64(U256::from(pos.tokens_owed0), spec.token0_decimals);
                let fee1 = raw_to_f64(U256::from(pos.tokens_owed1), spec.token1_decimals);
                t.uncollected_fee0 = fee0;
                t.uncollected_fee1 = fee1;
                t.uncollected_fees_usd = fee0 * p0_usd + fee1 * p1_usd;
                t.position_value_usd = amt0 * p0_usd + amt1 * p1_usd + t.uncollected_fees_usd;
            }
        }

        t.live_mints = self.live_mints;
        t.live_rebalances = self.live_rebalances;
        t.live_collects = self.live_collects;
        t.daily_rebalances = self.daily_rebalances;
        t.daily_gas_spent_usd = self.daily_gas_spent_usd;
        t.consecutive_failures = self.consecutive_failures;
        t.circuit_breaker_tripped = self.circuit_breaker_tripped;
        t.circuit_breaker_reason = self.circuit_breaker_reason.clone();
        t.last_tx_hash = self.last_tx_hash.clone();
        t.last_status_message = self.last_status_message.clone();
        t
    }

    pub async fn handle_control_command(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        action: LpControlAction,
    ) -> Result<LpLiveTelemetry, String> {
        self.maybe_rollover_day();

        match action {
            LpControlAction::SelectConfig {
                pool_id,
                preset_index,
            } => {
                if let Some(pid) = pool_id {
                    if let Some(ref pending) = self.pending_rebalance {
                        if pid != pending.pool_id {
                            return Err(format!(
                                "プール {} のリバランス復旧完了前にプールを {} へ切り替えられません",
                                pending.pool_id, pid
                            ));
                        }
                    }
                    if config.pools.iter().any(|p| p.id == pid) {
                        self.selected_pool_id = pid;
                    } else {
                        return Err(format!("未知のプール ID: {pid}"));
                    }
                }
                if let Some(idx) = preset_index {
                    self.selected_preset_index = idx.min(2);
                }
                self.last_status_message = Some(format!(
                    "運用設定を更新しました: {} / プリセット #{}",
                    self.selected_pool_id,
                    self.selected_preset_index + 1
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::ResetBreaker => {
                self.circuit_breaker_tripped = false;
                self.circuit_breaker_reason = None;
                self.consecutive_failures = 0;
                self.pending_rebalance = None;
                self.awaiting_initial_range_entry = None;
                self.last_sent_nonce = None;
                self.last_status_message =
                    Some("サーキットブレーカーを手動解除しました（DRY_RUN待機中）".to_string());
                self.mode = LpExecutionMode::DryRun;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::Verify => {
                if self.signer.is_none() {
                    return Err(
                        ".env.lp.base に LP_PRIVATE_KEY が未設定のため残高・契約確認できません"
                            .to_string(),
                    );
                }
                self.sync_wallet_and_positions(provider, config, sim)
                    .await
                    .map_err(|e| format!("Base RPC 残高確認エラー: {e:#}"))?;
                let tel = self.build_telemetry(config, sim);
                self.last_status_message = Some(format!(
                    "[残高確認 OK] 合計 ${:.2} (ETH {:.5}, WETH {:.5}, USDC {:.2}, cbBTC {:.6}){}",
                    tel.wallet_total_usd,
                    tel.eth_balance,
                    tel.weth_balance,
                    tel.usdc_balance,
                    tel.cbbtc_balance,
                    tel.active_token_id
                        .map(|id| format!(" | 稼働中NFT #{id}"))
                        .unwrap_or_default()
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::SetMode(LpExecutionMode::DryRun) => {
                self.mode = LpExecutionMode::DryRun;
                self.last_status_message = Some(
                    "DRY_RUN（自動執行停止）へ切り替えました（既存NFTは維持されます）".to_string(),
                );
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::SetMode(LpExecutionMode::Live) => {
                if self.signer.is_none() {
                    return Err(
                        ".env.lp.base に LP_PRIVATE_KEY を設定してから本番 LP を開始してください"
                            .to_string(),
                    );
                }
                if self.circuit_breaker_tripped {
                    return Err(format!(
                        "サーキットブレーカー停止中のため LIVE 化できません: {}",
                        self.circuit_breaker_reason.as_deref().unwrap_or("上限到達")
                    ));
                }
                if let Some(pool_id) = self.pending_rebalance.as_ref().map(|p| p.pool_id.clone()) {
                    self.selected_pool_id = pool_id;
                }
                self.sync_wallet_and_positions(provider, config, sim)
                    .await
                    .map_err(|e| format!("本番前残高確認エラー: {e:#}"))?;

                let eth_bal = self
                    .cached_balances
                    .as_ref()
                    .map(|b| raw_to_f64(b.eth_wei, 18))
                    .unwrap_or(0.0);
                if eth_bal < config.min_eth_gas_reserve {
                    return Err(format!(
                        "Base ガス用 ETH 残高不足 ({:.5} ETH < 最低維持 {:.5} ETH)",
                        eth_bal, config.min_eth_gas_reserve
                    ));
                }

                if self.pending_rebalance.is_some() {
                    self.mode = LpExecutionMode::Live;
                    self.recover_pending_rebalance(provider, config, sim, unix_now_secs())
                        .await
                        .map_err(|e| {
                            self.mode = LpExecutionMode::DryRun;
                            let _ = self.save_to_disk(&config.live_state_path);
                            format!("中断中リバランスの復旧に失敗しました: {e:#}")
                        })?;
                    let _ = self.save_to_disk(&config.live_state_path);
                    return Ok(self.build_telemetry(config, sim));
                }

                let tel = self.build_telemetry(config, sim);
                let has_selected_pos = tel
                    .position_pool_id
                    .as_deref()
                    .is_some_and(|pid| pid == self.selected_pool_id);

                if !has_selected_pos && tel.wallet_total_usd < 5.0 {
                    return Err(format!(
                        "運用資金不足です（現在ウォレット合計 ${:.2} < 最小 $5.00）。Base チェーンに USDC または ETH を送金してください。",
                        tel.wallet_total_usd
                    ));
                }

                self.mode = LpExecutionMode::Live;
                if !has_selected_pos {
                    if let Err(err) = self.mint_selected_position(provider, config, sim).await {
                        self.mode = LpExecutionMode::DryRun;
                        return Err(format!("初回 LP 作成に失敗しました: {err:#}"));
                    }
                    self.pending_rebalance = None;
                } else {
                    self.last_status_message = Some(format!(
                        "本番 LP 自動監視 ON（稼働中 NFT #{} のレンジ外監視を再開しました）",
                        tel.active_token_id.unwrap_or(0)
                    ));
                }
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::CollectFees => {
                if self.signer.is_none() {
                    return Err("LP_PRIVATE_KEY が未設定です".to_string());
                }
                self.sync_wallet_and_positions(provider, config, sim)
                    .await
                    .map_err(|e| format!("ポジション確認エラー: {e:#}"))?;
                let Some(pos) = self.cached_position.clone() else {
                    return Err("現在アクティブな LP NFT ポジションが見つかりません".to_string());
                };
                self.collect_position_fees(provider, config, sim, &pos)
                    .await
                    .map_err(|e| format!("手数料回収エラー: {e:#}"))?;
                let _ = self.sync_wallet_and_positions(provider, config, sim).await;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
            LpControlAction::ClosePosition => {
                if self.signer.is_none() {
                    return Err("LP_PRIVATE_KEY が未設定です".to_string());
                }
                self.sync_wallet_and_positions(provider, config, sim)
                    .await
                    .map_err(|e| format!("ポジション確認エラー: {e:#}"))?;
                let Some(pos) = self.cached_position.clone() else {
                    return Err("現在アクティブな LP NFT ポジションが見つかりません".to_string());
                };
                self.mode = LpExecutionMode::DryRun;
                self.close_position(provider, config, sim, &pos)
                    .await
                    .map_err(|e| format!("全額撤退 (Close LP) エラー: {e:#}"))?;
                self.out_of_range_since_unix = None;
                self.pending_rebalance = None;
                self.awaiting_initial_range_entry = None;
                let _ = self.sync_wallet_and_positions(provider, config, sim).await;
                self.last_status_message = Some(format!(
                    "NFT #{} の流動性を全額回収し DRY_RUN（停止）へ戻しました",
                    pos.token_id
                ));
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(self.build_telemetry(config, sim))
            }
        }
    }

    pub async fn on_tick(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
    ) {
        self.on_tick_at(provider, config, sim, unix_now_secs()).await;
    }

    pub(crate) async fn on_tick_at(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        now_unix: u64,
    ) {
        if self.signer.is_none() {
            return;
        }
        self.maybe_rollover_day();

        let sync_interval = if self.mode == LpExecutionMode::Live {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(60)
        };
        if self.last_sync_at.elapsed() < sync_interval {
            return;
        }

        if let Err(err) = self.sync_wallet_and_positions(provider, config, sim).await {
            warn!(error = %err, "Failed syncing Base LP wallet/position state");
            return;
        }

        if self.mode != LpExecutionMode::Live || self.circuit_breaker_tripped {
            return;
        }

        if self.daily_gas_spent_usd >= config.max_daily_gas_usd {
            self.trip_breaker(
                config,
                format!(
                    "日次ガス上限に到達 (${:.3} / ${:.2})",
                    self.daily_gas_spent_usd, config.max_daily_gas_usd
                ),
            );
            return;
        }

        if self.pending_rebalance.is_some() {
            let _ = self
                .recover_pending_rebalance(provider, config, sim, now_unix)
                .await;
            return;
        }

        let Some(pos) = self.cached_position.clone() else {
            return;
        };
        if pos.pool_id != self.selected_pool_id {
            return;
        }

        let Some(spec) = config.pools.iter().find(|p| p.id == pos.pool_id) else {
            return;
        };
        let Some(pool_sim) = sim.pools.get(&pos.pool_id) else {
            return;
        };

        match evaluate_lp_range_monitor(
            &pos,
            pool_sim.current_tick,
            self.awaiting_initial_range_entry.as_ref(),
        ) {
            RangeMonitorDecision::AwaitingInitialRangeEntry => {
                if self.out_of_range_since_unix.is_some() {
                    self.out_of_range_since_unix = None;
                    let _ = self.save_to_disk(&config.live_state_path);
                }
                return;
            }
            RangeMonitorDecision::InRange {
                cleared_initial_wait,
            } => {
                let mut state_changed = false;
                if cleared_initial_wait {
                    self.awaiting_initial_range_entry = None;
                    self.last_status_message = Some(format!(
                        "[本番 LP 稼働中] {} NFT #{} が初回レンジ進入を完了し通常監視へ移行しました",
                        spec.label, pos.token_id
                    ));
                    state_changed = true;
                }
                if self.out_of_range_since_unix.is_some() {
                    self.out_of_range_since_unix = None;
                    state_changed = true;
                }
                if state_changed {
                    let _ = self.save_to_disk(&config.live_state_path);
                }
                // In-range atomic auto-compound (collect + increaseLiquidity in 1 multicall TX)
                let (p0_usd, p1_usd) = pool_token_usd_prices_for_spec(
                    spec,
                    pool_sim.sqrt_p_raw,
                    sim.eth_price_usd,
                    sim.btc_price_usd,
                );
                let fee0 = raw_to_f64(U256::from(pos.tokens_owed0), spec.token0_decimals);
                let fee1 = raw_to_f64(U256::from(pos.tokens_owed1), spec.token1_decimals);
                let fees_usd = fee0 * p0_usd + fee1 * p1_usd;
                let est_gas_usd = (((sim.latest_base_fee_wei as f64
                    + config.priority_fee_gwei.max(0.001) * 1e9)
                    * 250_000.0)
                    / 1e18)
                    * sim.eth_price_usd.max(1500.0);
                if should_auto_compound(
                    fees_usd,
                    est_gas_usd,
                    now_unix.saturating_sub(self.last_compound_unix),
                ) {
                    match self
                        .compound_position_fees(provider, config, sim, &pos, spec, fees_usd)
                        .await
                    {
                        Ok(()) => {
                            self.last_compound_unix = now_unix;
                            self.consecutive_failures = 0;
                            let _ = self.save_to_disk(&config.live_state_path);
                        }
                        Err(err) => {
                            warn!(error = %err, token_id = pos.token_id, "In-range LP auto-compound skipped");
                        }
                    }
                }
                return;
            }
            RangeMonitorDecision::OutOfRangeNormal {
                cleared_initial_wait,
            } => {
                if cleared_initial_wait {
                    self.awaiting_initial_range_entry = None;
                    let _ = self.save_to_disk(&config.live_state_path);
                }
            }
        }

        let out_since = match self.out_of_range_since_unix {
            Some(ts) => ts,
            None => {
                self.out_of_range_since_unix = Some(now_unix);
                if let Err(err) = self.save_to_disk(&config.live_state_path) {
                    warn!(error = %err, "Failed persisting out_of_range_since_unix");
                }
                now_unix
            }
        };
        let delay = spec
            .presets
            .get(self.selected_preset_index)
            .map(|p| p.rebalance_delay_secs)
            .unwrap_or(1800);

        if now_unix.saturating_sub(out_since) < delay {
            return;
        }

        if self.daily_rebalances >= config.max_daily_rebalances {
            self.trip_breaker(
                config,
                format!(
                    "日次リバランス回数上限に到達 ({} / {}回)",
                    self.daily_rebalances, config.max_daily_rebalances
                ),
            );
            return;
        }

        info!(
            token_id = pos.token_id,
            pool = %pos.pool_id,
            current_tick = pool_sim.current_tick,
            lower = pos.tick_lower,
            upper = pos.tick_upper,
            "Executing live Base Uniswap v3 LP auto-rebalance"
        );

        match self
            .execute_live_rebalance(provider, config, sim, &pos, now_unix)
            .await
        {
            Ok(()) => {
                self.consecutive_failures = 0;
                self.daily_rebalances += 1;
                self.live_rebalances += 1;
                self.out_of_range_since_unix = None;
                let _ = self.save_to_disk(&config.live_state_path);
            }
            Err(err) => {
                self.consecutive_failures += 1;
                error!(
                    error = %err,
                    consecutive_failures = self.consecutive_failures,
                    "Live LP auto-rebalance failed"
                );
                self.last_status_message = Some(format!(
                    "リバランス失敗 ({}回目): {err:#}",
                    self.consecutive_failures
                ));
                if self.consecutive_failures >= 3 {
                    self.trip_breaker(
                        config,
                        format!("連続実行失敗 ({}回) により安全停止", self.consecutive_failures),
                    );
                } else {
                    let _ = self.save_to_disk(&config.live_state_path);
                }
            }
        }
    }

    async fn finalize_recovered_rebalance(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        pending: &PendingRebalanceState,
        new_pos: OnchainPositionInfo,
        query_receipt_for_gas: bool,
    ) -> Result<()> {
        if query_receipt_for_gas {
            if let Some(ref tx_hash_str) = pending.mint_tx_hash {
                if let Ok(tx_hash) = B256::from_str(tx_hash_str.trim()) {
                    if let Ok(Some(receipt)) = provider.get_transaction_receipt(tx_hash).await {
                        if receipt.status() {
                            self.record_gas_cost(&receipt, sim);
                            self.live_mints += 1;
                            self.last_tx_hash = Some(tx_hash_str.clone());
                        }
                    }
                }
            }
        }
        let current_tick = sim
            .pools
            .get(&new_pos.pool_id)
            .map(|p| p.current_tick)
            .unwrap_or(new_pos.tick_lower);
        self.cached_position = Some(new_pos.clone());
        self.apply_post_mint_range_wait(
            Some(&new_pos),
            pending.single_sided_above,
            current_tick,
        );
        self.pending_rebalance = None;
        self.consecutive_failures = 0;
        self.daily_rebalances += 1;
        self.live_rebalances += 1;
        self.out_of_range_since_unix = None;
        self.last_status_message = Some(format!(
            "[リバランス復旧完了] {} の新規 NFT #{} を確認しました{}",
            pending.pool_id,
            new_pos.token_id,
            if self.awaiting_initial_range_entry.is_some() {
                " (初回レンジ進入待ち)"
            } else {
                ""
            }
        ));
        let _ = self.save_to_disk(&config.live_state_path);
        Ok(())
    }

    async fn recover_pending_rebalance(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        now_unix: u64,
    ) -> Result<()> {
        let Some(pending) = self.pending_rebalance.clone() else {
            return Ok(());
        };
        self.selected_pool_id = pending.pool_id.clone();

        // Step A: Target pool's newly created NFT is already visible on-chain (unrelated pool NFTs excluded)
        if let Some(new_pos) = self
            .cached_positions
            .iter()
            .rfind(|p| pending.matches_new_position(p, config))
            .cloned()
        {
            return self
                .finalize_recovered_rebalance(provider, config, sim, &pending, new_pos, true)
                .await;
        }

        // Step B: If a mint TX was previously broadcast, reconcile its receipt / mempool state before minting again
        if let Some(ref tx_hash_str) = pending.mint_tx_hash {
            if let Ok(tx_hash) = B256::from_str(tx_hash_str.trim()) {
                match provider.get_transaction_receipt(tx_hash).await {
                    Ok(Some(receipt)) => {
                        if receipt.status() {
                            self.sync_wallet_and_positions(provider, config, sim).await?;
                            let wallet_addr = self
                                .signer
                                .as_ref()
                                .ok_or_else(|| anyhow!("No signer configured"))?
                                .address();
                            let minted_id = extract_minted_token_id_from_receipt(
                                &receipt,
                                config.npm_address,
                                wallet_addr,
                            );
                            let maybe_pos = minted_id
                                .and_then(|id| {
                                    self.cached_positions
                                        .iter()
                                        .find(|p| {
                                            p.token_id == id
                                                && p.pool_id == pending.pool_id
                                                && pending.closed_token_id != Some(p.token_id)
                                        })
                                        .cloned()
                                })
                                .or_else(|| {
                                    self.cached_positions
                                        .iter()
                                        .rfind(|p| pending.matches_new_position(p, config))
                                        .cloned()
                                });
                            if let Some(new_pos) = maybe_pos {
                                self.record_gas_cost(&receipt, sim);
                                self.live_mints += 1;
                                self.last_tx_hash = Some(tx_hash_str.clone());
                                return self
                                    .finalize_recovered_rebalance(
                                        provider, config, sim, &pending, new_pos, false,
                                    )
                                    .await;
                            }
                            self.last_status_message = Some(format!(
                                "リバランス作成TX ({tx_hash_str}) は確定済みのため NFT 反映を待機中（二重作成防止）"
                            ));
                            let _ = self.save_to_disk(&config.live_state_path);
                            return Ok(());
                        } else {
                            warn!(
                                pool = %pending.pool_id,
                                tx_hash = %tx_hash_str,
                                "Pending rebalance mint TX reverted on-chain; clearing stale tx hash for retry"
                            );
                            self.record_gas_cost(&receipt, sim);
                            if let Some(ref mut cur) = self.pending_rebalance {
                                cur.mint_tx_hash = None;
                                cur.mint_nonce = None;
                            }
                            let _ = self.save_to_disk(&config.live_state_path);
                        }
                    }
                    Ok(None) => {
                        let in_mempool = matches!(
                            provider.get_transaction_by_hash(tx_hash).await,
                            Ok(Some(_))
                        );
                        if in_mempool {
                            self.last_status_message = Some(format!(
                                "リバランス作成TX ({tx_hash_str}) のブロック確定待ち中（二重作成防止）"
                            ));
                            let _ = self.save_to_disk(&config.live_state_path);
                            return Ok(());
                        }
                        let wallet_addr = self
                            .signer
                            .as_ref()
                            .ok_or_else(|| anyhow!("No signer configured"))?
                            .address();
                        let latest_nonce = provider
                            .get_transaction_count(wallet_addr)
                            .latest()
                            .await
                            .ok();
                        let nonce_superseded = pending
                            .mint_nonce
                            .zip(latest_nonce)
                            .is_some_and(|(mint_n, chain_n)| chain_n > mint_n);
                        if nonce_superseded {
                            self.sync_wallet_and_positions(provider, config, sim).await?;
                            if let Some(new_pos) = self
                                .cached_positions
                                .iter()
                                .rfind(|p| pending.matches_new_position(p, config))
                                .cloned()
                            {
                                return self
                                    .finalize_recovered_rebalance(
                                        provider, config, sim, &pending, new_pos, true,
                                    )
                                    .await;
                            }
                            warn!(
                                pool = %pending.pool_id,
                                tx_hash = %tx_hash_str,
                                "Pending mint nonce superseded without target NFT; clearing mint_tx_hash for retry"
                            );
                            if let Some(ref mut cur) = self.pending_rebalance {
                                cur.mint_tx_hash = None;
                                cur.mint_nonce = None;
                            }
                            let _ = self.save_to_disk(&config.live_state_path);
                        } else {
                            self.last_status_message = Some(format!(
                                "リバランス作成TX ({tx_hash_str}) の状況未確認のため待機中（二重作成防止）"
                            ));
                            let _ = self.save_to_disk(&config.live_state_path);
                            return Ok(());
                        }
                    }
                    Err(err) => {
                        warn!(
                            pool = %pending.pool_id,
                            tx_hash = %tx_hash_str,
                            error = %err,
                            "Failed querying pending mint TX receipt; holding recovery"
                        );
                        self.last_status_message = Some(format!(
                            "リバランス作成TX ({tx_hash_str}) 照会エラーのため待機中（二重作成防止）"
                        ));
                        let _ = self.save_to_disk(&config.live_state_path);
                        return Ok(());
                    }
                }
            } else if let Some(ref mut cur) = self.pending_rebalance {
                cur.mint_tx_hash = None;
                cur.mint_nonce = None;
            }
        }

        // Step C: No unknown/pending mint TX -> execute fresh mint for target pool
        if self.daily_rebalances >= config.max_daily_rebalances {
            self.trip_breaker(
                config,
                format!(
                    "日次リバランス回数上限に到達 ({} / {}回)",
                    self.daily_rebalances, config.max_daily_rebalances
                ),
            );
            return Err(anyhow!(
                "日次リバランス回数上限に到達 ({} / {}回)",
                self.daily_rebalances,
                config.max_daily_rebalances
            ));
        }

        let single_sided = self
            .pending_rebalance
            .as_ref()
            .and_then(|p| p.single_sided_above);
        warn!(
            pool = %pending.pool_id,
            closed_token_id = ?pending.closed_token_id,
            ?single_sided,
            "Retrying incomplete rebalance mint after previous close_position"
        );
        match self
            .mint_position_inner(provider, config, sim, single_sided, now_unix)
            .await
        {
            Ok(()) => {
                self.pending_rebalance = None;
                self.consecutive_failures = 0;
                self.daily_rebalances += 1;
                self.live_rebalances += 1;
                self.out_of_range_since_unix = None;
                let _ = self.save_to_disk(&config.live_state_path);
                Ok(())
            }
            Err(err) => {
                self.consecutive_failures += 1;
                error!(
                    error = %err,
                    pool = %pending.pool_id,
                    consecutive_failures = self.consecutive_failures,
                    "Incomplete rebalance mint retry failed"
                );
                self.last_status_message = Some(format!(
                    "再構築リトライ失敗 ({}回目): {err:#}",
                    self.consecutive_failures
                ));
                if self.consecutive_failures >= 3 {
                    self.trip_breaker(
                        config,
                        format!(
                            "連続実行失敗 ({}回) により安全停止",
                            self.consecutive_failures
                        ),
                    );
                } else {
                    let _ = self.save_to_disk(&config.live_state_path);
                }
                Err(err)
            }
        }
    }

    fn apply_post_mint_range_wait(
        &mut self,
        minted_pos: Option<&OnchainPositionInfo>,
        single_sided_above: Option<bool>,
        current_tick: i32,
    ) {
        self.out_of_range_since_unix = None;
        let Some(place_above) = single_sided_above else {
            self.awaiting_initial_range_entry = None;
            return;
        };
        let Some(pos) = minted_pos else {
            self.awaiting_initial_range_entry = None;
            return;
        };
        let already_in_range = current_tick >= pos.tick_lower && current_tick < pos.tick_upper;
        let crossed_to_opposite = (place_above && current_tick >= pos.tick_upper)
            || (!place_above && current_tick < pos.tick_lower);
        if already_in_range || crossed_to_opposite {
            self.awaiting_initial_range_entry = None;
        } else {
            let initial_side = if place_above {
                InitialRangeSide::BelowRange
            } else {
                InitialRangeSide::AboveRange
            };
            self.awaiting_initial_range_entry = Some(InitialRangeEntryWait {
                token_id: pos.token_id,
                pool_id: pos.pool_id.clone(),
                tick_lower: pos.tick_lower,
                tick_upper: pos.tick_upper,
                initial_side,
            });
        }
    }

    async fn sync_wallet_and_positions(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        _sim: &LpState,
    ) -> Result<()> {
        let wallet_addr = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("No signer configured"))?
            .address();

        let weth_c = IERC20::new(crate::config::BASE_WETH, provider);
        let usdc_c = IERC20::new(crate::config::BASE_USDC, provider);
        let cbbtc_c = IERC20::new(crate::config::BASE_CBBTC, provider);
        let aero_c = IERC20::new(crate::config::BASE_AERO, provider);
        let virtual_c = IERC20::new(crate::config::BASE_VIRTUAL, provider);
        let npm = INonfungiblePositionManager::new(config.npm_address, provider);

        let c_weth = weth_c.balanceOf(wallet_addr);
        let c_usdc = usdc_c.balanceOf(wallet_addr);
        let c_cbbtc = cbbtc_c.balanceOf(wallet_addr);
        let c_aero = aero_c.balanceOf(wallet_addr);
        let c_virtual = virtual_c.balanceOf(wallet_addr);
        let c_nft = npm.balanceOf(wallet_addr);

        let (eth_res, weth_res, usdc_res, cbbtc_res, aero_res, virtual_res, nft_cnt_res) = tokio::join!(
            provider.get_balance(wallet_addr),
            c_weth.call(),
            c_usdc.call(),
            c_cbbtc.call(),
            c_aero.call(),
            c_virtual.call(),
            c_nft.call()
        );

        let balances = WalletRawBalances {
            eth_wei: eth_res.context("get_balance failed")?,
            weth: weth_res.context("WETH balanceOf failed")?,
            usdc: usdc_res.context("USDC balanceOf failed")?,
            cbbtc: cbbtc_res.context("cbBTC balanceOf failed")?,
            aero: aero_res.context("AERO balanceOf failed")?,
            virtual_tok: virtual_res.context("VIRTUAL balanceOf failed")?,
        };
        self.cached_balances = Some(balances);

        let nft_count: usize = nft_cnt_res
            .context("NPM balanceOf failed")?
            .try_into()
            .unwrap_or(0usize);
        let scan_start = nft_count.saturating_sub(50);

        let mut found: Vec<OnchainPositionInfo> = Vec::new();
        for idx in (scan_start..nft_count).rev() {
            let token_id_u256 = npm
                .tokenOfOwnerByIndex(wallet_addr, U256::from(idx))
                .call()
                .await
                .with_context(|| format!("NPM tokenOfOwnerByIndex({idx}) failed"))?;
            let pos = npm
                .positions(token_id_u256)
                .call()
                .await
                .with_context(|| format!("NPM positions({token_id_u256}) failed"))?;
            if pos.liquidity == 0 {
                continue;
            }
            let fee_u32: u32 = pos.fee.to::<u32>();
            let Some(spec) = config.pools.iter().find(|p| {
                p.token0 == pos.token0 && p.token1 == pos.token1 && p.fee_tier_ppm == fee_u32
            }) else {
                continue;
            };
            // Query live uncheckpointed accrued fees via zero-gas static collect() eth_call
            let (owed0, owed1) = match npm
                .collect(INonfungiblePositionManager::CollectParams {
                    tokenId: token_id_u256,
                    recipient: wallet_addr,
                    amount0Max: u128::MAX,
                    amount1Max: u128::MAX,
                })
                .from(wallet_addr)
                .call()
                .await
            {
                Ok(res) => (
                    u128::try_from(res.amount0).unwrap_or(pos.tokensOwed0),
                    u128::try_from(res.amount1).unwrap_or(pos.tokensOwed1),
                ),
                Err(_) => (pos.tokensOwed0, pos.tokensOwed1),
            };
            found.push(OnchainPositionInfo {
                token_id: token_id_u256.to::<u64>(),
                pool_id: spec.id.to_string(),
                tick_lower: pos.tickLower.as_i32(),
                tick_upper: pos.tickUpper.as_i32(),
                liquidity: pos.liquidity,
                tokens_owed0: owed0,
                tokens_owed1: owed1,
            });
        }

        found.sort_by_key(|p| p.token_id);
        self.cached_positions = found;

        // Strictly scope active position to recovery target pool (excluding pre-existing/closed NFTs)
        // or to currently selected pool. Never fall back to an unrelated pool's NFT.
        self.cached_position = if let Some(ref pending) = self.pending_rebalance {
            self.cached_positions
                .iter()
                .rfind(|p| pending.matches_new_position(p, config))
                .cloned()
        } else {
            self.cached_positions
                .iter()
                .rfind(|p| p.pool_id == self.selected_pool_id)
                .cloned()
        };
        self.last_sync_at = Instant::now();
        Ok(())
    }

    async fn execute_live_rebalance(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        pos: &OnchainPositionInfo,
        now_unix: u64,
    ) -> Result<()> {
        let spec = config
            .pools
            .iter()
            .find(|p| p.id == pos.pool_id)
            .cloned()
            .ok_or_else(|| anyhow!("Unknown pool {} for rebalance", pos.pool_id))?;
        let current_tick = sim
            .pools
            .get(&pos.pool_id)
            .map(|p| p.current_tick)
            .ok_or_else(|| anyhow!("Pool {} state unavailable for rebalance", pos.pool_id))?;
        let broke_below = current_tick < pos.tick_lower;
        let broke_above = current_tick >= pos.tick_upper;
        let pre_existing_pool_token_ids: Vec<u64> = self
            .cached_positions
            .iter()
            .filter(|p| p.pool_id == pos.pool_id && p.token_id != pos.token_id)
            .map(|p| p.token_id)
            .collect();

        // 1. Atomically close old LP NFT in 1 multicall TX (decreaseLiquidity + collect + burn)
        self.close_position(provider, config, sim, pos).await?;
        self.awaiting_initial_range_entry = None;
        self.pending_rebalance = Some(PendingRebalanceState::from_pool_spec(
            &spec,
            Some(pos.token_id),
            pre_existing_pool_token_ids,
            None,
            now_unix,
        ));
        let _ = self.save_to_disk(&config.live_state_path);
        self.sync_wallet_and_positions(provider, config, sim).await?;
        self.selected_pool_id = pos.pool_id.clone();

        // 2. Prefer zero-swap single-sided reposition to avoid swap fees & bottom-selling IL realization
        let single_sided_dir = if let (Some(bal), Some(pool_sim)) = (
            self.cached_balances.as_ref(),
            sim.pools.get(&self.selected_pool_id),
        ) {
            let (p0_usd, p1_usd) = pool_token_usd_prices_for_spec(
                &spec,
                pool_sim.sqrt_p_raw,
                sim.eth_price_usd,
                sim.btc_price_usd,
            );
            let (avail0, avail1) = pool_token_amounts(&spec, bal);
            if broke_below && avail0 * p0_usd >= 5.0 {
                // Holding ~100% token0 after downward breakout -> place range strictly ABOVE current price (0 swap)
                Some(true)
            } else if broke_above && avail1 * p1_usd >= 5.0 {
                // Holding ~100% token1 after upward breakout -> place range strictly BELOW current price (0 swap)
                Some(false)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(ref mut pending) = self.pending_rebalance {
            pending.single_sided_above = single_sided_dir;
        }
        let _ = self.save_to_disk(&config.live_state_path);

        self.mint_position_inner(provider, config, sim, single_sided_dir, now_unix)
            .await?;
        self.pending_rebalance = None;
        Ok(())
    }

    async fn close_position(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        pos: &OnchainPositionInfo,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let wallet_addr = signer.address();
        let spec = config
            .pools
            .iter()
            .find(|p| p.id == pos.pool_id)
            .ok_or_else(|| anyhow!("Unknown pool {}", pos.pool_id))?;
        let pool_sim = sim
            .pools
            .get(&pos.pool_id)
            .ok_or_else(|| anyhow!("Pool {} state not initialized yet", pos.pool_id))?;

        let pool_contract = IUniswapV3Pool::new(spec.pool_address, provider);
        let sqrt_p_raw = match pool_contract.slot0().call().await {
            Ok(s0) => {
                let sqrt_u256 = U256::from_be_slice(&s0.sqrtPriceX96.to_be_bytes::<20>());
                let raw = sqrt_price_x96_to_raw(sqrt_u256);
                if raw.is_finite() && raw > 0.0 {
                    raw
                } else {
                    pool_sim.sqrt_p_raw
                }
            }
            Err(err) => {
                warn!(
                    pool = %pos.pool_id,
                    error = %err,
                    "Failed querying live slot0 in close_position; falling back to cached sqrt_p_raw"
                );
                pool_sim.sqrt_p_raw
            }
        };

        let (amt0, amt1) = calc_position_amounts(
            pos.liquidity as f64,
            sqrt_p_raw,
            tick_to_sqrt_price_raw(pos.tick_lower),
            tick_to_sqrt_price_raw(pos.tick_upper),
            spec.token0_decimals,
            spec.token1_decimals,
        );
        let slip_factor = 1.0 - (config.max_slippage_bps as f64 / 10_000.0);
        let min0 = f64_to_u256_floor(amt0 * slip_factor, spec.token0_decimals);
        let min1 = f64_to_u256_floor(amt1 * slip_factor, spec.token1_decimals);
        let deadline = U256::from(unix_now_secs() + 600);
        let token_id = U256::from(pos.token_id);

        let mut calls: Vec<Bytes> = Vec::with_capacity(3);
        if pos.liquidity > 0 {
            let dec_call = INonfungiblePositionManager::decreaseLiquidityCall {
                params: INonfungiblePositionManager::DecreaseLiquidityParams {
                    tokenId: token_id,
                    liquidity: pos.liquidity,
                    amount0Min: min0,
                    amount1Min: min1,
                    deadline,
                },
            };
            calls.push(Bytes::from(dec_call.abi_encode()));
        }

        let col_call = INonfungiblePositionManager::collectCall {
            params: INonfungiblePositionManager::CollectParams {
                tokenId: token_id,
                recipient: wallet_addr,
                amount0Max: u128::MAX,
                amount1Max: u128::MAX,
            },
        };
        calls.push(Bytes::from(col_call.abi_encode()));

        let burn_call = INonfungiblePositionManager::burnCall { tokenId: token_id };
        calls.push(Bytes::from(burn_call.abi_encode()));

        let multi_call = INonfungiblePositionManager::multicallCall { data: calls };
        let tx_hash = self
            .send_tx(
                provider,
                &signer,
                config.chain_id,
                config.npm_address,
                multi_call.abi_encode(),
                U256::ZERO,
                sim,
                config.priority_fee_gwei,
            )
            .await
            .context("Atomic multicall close (decreaseLiquidity + collect + burn) failed")?;

        self.cached_position = None;
        self.cached_positions.retain(|p| p.token_id != pos.token_id);
        self.last_tx_hash = Some(tx_hash);
        Ok(())
    }

    async fn compound_position_fees(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        pos: &OnchainPositionInfo,
        spec: &LpPoolSpec,
        fees_usd: f64,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let wallet_addr = signer.address();
        let fee0_u256 = U256::from(pos.tokens_owed0);
        let fee1_u256 = U256::from(pos.tokens_owed1);
        if fee0_u256 == U256::ZERO && fee1_u256 == U256::ZERO {
            return Ok(());
        }

        if fee0_u256 > U256::ZERO {
            self.ensure_allowance(
                provider,
                &signer,
                config,
                sim,
                spec.token0,
                config.npm_address,
                fee0_u256,
            )
            .await?;
        }
        if fee1_u256 > U256::ZERO {
            self.ensure_allowance(
                provider,
                &signer,
                config,
                sim,
                spec.token1,
                config.npm_address,
                fee1_u256,
            )
            .await?;
        }

        let token_id = U256::from(pos.token_id);
        let col_call = INonfungiblePositionManager::collectCall {
            params: INonfungiblePositionManager::CollectParams {
                tokenId: token_id,
                recipient: wallet_addr,
                amount0Max: u128::MAX,
                amount1Max: u128::MAX,
            },
        };
        let inc_call = INonfungiblePositionManager::increaseLiquidityCall {
            params: INonfungiblePositionManager::IncreaseLiquidityParams {
                tokenId: token_id,
                amount0Desired: fee0_u256,
                amount1Desired: fee1_u256,
                amount0Min: U256::ZERO,
                amount1Min: U256::ZERO,
                deadline: U256::from(unix_now_secs() + 600),
            },
        };
        let multi_call = INonfungiblePositionManager::multicallCall {
            data: vec![
                Bytes::from(col_call.abi_encode()),
                Bytes::from(inc_call.abi_encode()),
            ],
        };

        let tx_hash = self
            .send_tx(
                provider,
                &signer,
                config.chain_id,
                config.npm_address,
                multi_call.abi_encode(),
                U256::ZERO,
                sim,
                config.priority_fee_gwei,
            )
            .await
            .context("Atomic multicall auto-compound (collect + increaseLiquidity) failed")?;

        self.live_collects += 1;
        self.last_tx_hash = Some(tx_hash.clone());
        let _ = self.sync_wallet_and_positions(provider, config, sim).await;
        self.last_status_message = Some(format!(
            "[自動複利完了] NFT #{} の未回収手数料 ${:.2} を 1TX で元本へ再投資しました (TX: {tx_hash})",
            pos.token_id, fees_usd
        ));
        info!(
            token_id = pos.token_id,
            fees_usd = format!("{fees_usd:.2}"),
            tx_hash = %tx_hash,
            "Auto-compounded Base UniV3 LP fees atomically"
        );
        Ok(())
    }

    async fn collect_position_fees(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        pos: &OnchainPositionInfo,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let col_call = INonfungiblePositionManager::collectCall {
            params: INonfungiblePositionManager::CollectParams {
                tokenId: U256::from(pos.token_id),
                recipient: signer.address(),
                amount0Max: u128::MAX,
                amount1Max: u128::MAX,
            },
        };
        let tx_hash = self
            .send_tx(
                provider,
                &signer,
                config.chain_id,
                config.npm_address,
                col_call.abi_encode(),
                U256::ZERO,
                sim,
                config.priority_fee_gwei,
            )
            .await?;
        self.live_collects += 1;
        self.last_tx_hash = Some(tx_hash.clone());
        self.last_status_message = Some(format!(
            "NFT #{} の手数料をウォレットへ回収しました (TX: {tx_hash})",
            pos.token_id
        ));
        Ok(())
    }

    async fn mint_selected_position(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
    ) -> Result<()> {
        self.mint_position_inner(provider, config, sim, None, unix_now_secs())
            .await
    }

    async fn mint_position_inner(
        &mut self,
        provider: &DynProvider,
        config: &LpBotConfig,
        sim: &LpState,
        single_sided_above: Option<bool>,
        now_unix: u64,
    ) -> Result<()> {
        let signer = self
            .signer
            .clone()
            .ok_or_else(|| anyhow!("No signer configured"))?;
        let wallet_addr = signer.address();

        let spec = config
            .pools
            .iter()
            .find(|p| p.id == self.selected_pool_id)
            .ok_or_else(|| anyhow!("Unknown selected pool {}", self.selected_pool_id))?;
        let preset = spec
            .presets
            .get(self.selected_preset_index)
            .ok_or_else(|| anyhow!("Invalid preset index"))?;
        let pool_sim = sim
            .pools
            .get(spec.id)
            .ok_or_else(|| anyhow!("Pool {} state not synced yet", spec.id))?;
        let (p0_usd, p1_usd) = pool_token_usd_prices_for_spec(
            spec,
            pool_sim.sqrt_p_raw,
            sim.eth_price_usd,
            sim.btc_price_usd,
        );

        let (tick_lower, tick_upper) = match single_sided_above {
            Some(place_above) => aligned_single_sided_ticks(
                pool_sim.current_tick,
                preset.half_width_pct,
                spec.tick_spacing,
                place_above,
            ),
            None => aligned_range_ticks(
                pool_sim.current_tick,
                preset.half_width_pct,
                spec.tick_spacing,
            ),
        };
        let sqrt_pa = tick_to_sqrt_price_raw(tick_lower);
        let sqrt_pb = tick_to_sqrt_price_raw(tick_upper);
        let minted_pool_id = spec.id.to_string();
        let minted_pool_label = spec.label.to_string();
        let minted_preset_name = preset.name.to_string();
        let minted_current_tick = pool_sim.current_tick;

        if let Some(ref mut pending) = self.pending_rebalance {
            pending.expected_tick_lower = Some(tick_lower);
            pending.expected_tick_upper = Some(tick_upper);
            let _ = self.save_to_disk(&config.live_state_path);
        }

        // 1. If centered mint uses WETH and excess native ETH above gas reserve is available, wrap needed amount
        if single_sided_above.is_none() {
            self.maybe_wrap_excess_eth(provider, &signer, config, sim, spec)
                .await?;
        }

        // 2. For centered mint, rebalance swap to target ratio; for single-sided rebalance, ZERO swap!
        self.sync_wallet_and_positions(provider, config, sim).await?;
        let bal = self
            .cached_balances
            .clone()
            .ok_or_else(|| anyhow!("Wallet balances unavailable"))?;
        let (mut avail0, mut avail1) = pool_token_amounts(spec, &bal);

        let (_, unit0, _) = calc_liquidity_for_usd(
            1.0,
            pool_sim.sqrt_p_raw,
            sqrt_pa,
            sqrt_pb,
            spec.token0_decimals,
            spec.token1_decimals,
            p0_usd,
            p1_usd,
        );
        let target_share0 = (unit0 * p0_usd).clamp(0.0, 1.0);

        if single_sided_above.is_none() {
            if let Some((swap_token0_to_1, swap_amount_human)) = compute_rebalance_swap(
                avail0,
                avail1,
                p0_usd,
                p1_usd,
                config.live_max_capital_usd,
                target_share0,
            ) {
                let (token_in, token_out, dec_in, dec_out, px_in, px_out) = if swap_token0_to_1 {
                    (
                        spec.token0,
                        spec.token1,
                        spec.token0_decimals,
                        spec.token1_decimals,
                        p0_usd,
                        p1_usd,
                    )
                } else {
                    (
                        spec.token1,
                        spec.token0,
                        spec.token1_decimals,
                        spec.token0_decimals,
                        p1_usd,
                        p0_usd,
                    )
                };
                let amount_in_u256 = f64_to_u256_floor(swap_amount_human, dec_in);
                if amount_in_u256 > U256::ZERO {
                    self.ensure_allowance(
                        provider,
                        &signer,
                        config,
                        sim,
                        token_in,
                        config.swap_router,
                        amount_in_u256,
                    )
                    .await?;

                    let expected_out_human = (swap_amount_human * px_in / px_out)
                        * (1.0 - spec.fee_tier_ppm as f64 / 1_000_000.0)
                        * (1.0 - config.max_slippage_bps as f64 / 10_000.0);
                    let amount_out_min = f64_to_u256_floor(expected_out_human.max(0.0), dec_out);

                    let swap_call = ISwapRouter02::exactInputSingleCall {
                        params: ISwapRouter02::ExactInputSingleParams {
                            tokenIn: token_in,
                            tokenOut: token_out,
                            fee: U24::from(spec.fee_tier_ppm),
                            recipient: wallet_addr,
                            amountIn: amount_in_u256,
                            amountOutMinimum: amount_out_min,
                            sqrtPriceLimitX96: U160::ZERO,
                        },
                    };
                    let swap_multicall = ISwapRouter02::multicallCall {
                        deadline: U256::from(unix_now_secs() + 300),
                        data: vec![Bytes::from(swap_call.abi_encode())],
                    };
                    self.send_tx(
                        provider,
                        &signer,
                        config.chain_id,
                        config.swap_router,
                        swap_multicall.abi_encode(),
                        U256::ZERO,
                        sim,
                        config.priority_fee_gwei,
                    )
                    .await
                    .context("SwapRouter02 multicall exactInputSingle rebalance failed")?;

                    self.sync_wallet_and_positions(provider, config, sim).await?;
                    if let Some(ref b2) = self.cached_balances {
                        let (a0, a1) = pool_token_amounts(spec, b2);
                        avail0 = a0;
                        avail1 = a1;
                    }
                }
            }
        }

        let Some((desired0, desired1, min0, min1)) = compute_mint_desired_and_min(
            avail0,
            avail1,
            config.live_max_capital_usd,
            pool_sim.sqrt_p_raw,
            sqrt_pa,
            sqrt_pb,
            spec.token0_decimals,
            spec.token1_decimals,
            p0_usd,
            p1_usd,
            config.max_slippage_bps,
        ) else {
            return Err(anyhow!(
                "Mint 可能なトークン残高がありません（avail0={avail0:.6}, avail1={avail1:.6}）"
            ));
        };

        if desired0 > U256::ZERO {
            self.ensure_allowance(
                provider,
                &signer,
                config,
                sim,
                spec.token0,
                config.npm_address,
                desired0,
            )
            .await?;
        }
        if desired1 > U256::ZERO {
            self.ensure_allowance(
                provider,
                &signer,
                config,
                sim,
                spec.token1,
                config.npm_address,
                desired1,
            )
            .await?;
        }

        let mint_call = INonfungiblePositionManager::mintCall {
            params: INonfungiblePositionManager::MintParams {
                token0: spec.token0,
                token1: spec.token1,
                fee: U24::from(spec.fee_tier_ppm),
                tickLower: I24::try_from(tick_lower).context("tickLower out of int24 range")?,
                tickUpper: I24::try_from(tick_upper).context("tickUpper out of int24 range")?,
                amount0Desired: desired0,
                amount1Desired: desired1,
                amount0Min: min0,
                amount1Min: min1,
                recipient: wallet_addr,
                deadline: U256::from(unix_now_secs().max(now_unix) + 600),
            },
        };

        let (tx_hash, tx_hash_str, nonce, raw_bytes) = self
            .prepare_and_sign_tx(
                provider,
                &signer,
                config.chain_id,
                config.npm_address,
                mint_call.abi_encode(),
                U256::ZERO,
                sim,
                config.priority_fee_gwei,
            )
            .await
            .context("NonfungiblePositionManager::mint failed")?;

        if let Some(ref mut pending) = self.pending_rebalance {
            pending.mint_tx_hash = Some(tx_hash_str.clone());
            pending.mint_nonce = Some(nonce);
            self.last_tx_hash = Some(tx_hash_str.clone());
            let _ = self.save_to_disk(&config.live_state_path);
        }

        if let Err(err) = self.broadcast_signed_tx(provider, &raw_bytes, nonce).await {
            if is_definite_rpc_tx_rejection(&err) {
                if let Some(ref mut pending) = self.pending_rebalance {
                    pending.mint_tx_hash = None;
                    pending.mint_nonce = None;
                    let _ = self.save_to_disk(&config.live_state_path);
                }
            }
            return Err(err).context("NonfungiblePositionManager::mint failed");
        }

        let receipt = match self
            .wait_for_tx_receipt_raw(provider, tx_hash, &tx_hash_str, sim)
            .await
        {
            Ok(r) => r,
            Err(err) => {
                // Receipt timed out / RPC unavailable: keep mint_tx_hash & mint_nonce persisted so
                // recovery reconciles the in-flight TX instead of sending a duplicate mint.
                return Err(err).context("NonfungiblePositionManager::mint failed");
            }
        };

        if !receipt.status() {
            if let Some(ref mut pending) = self.pending_rebalance {
                pending.mint_tx_hash = None;
                pending.mint_nonce = None;
                let _ = self.save_to_disk(&config.live_state_path);
            }
            return Err(anyhow!(
                "NonfungiblePositionManager::mint TX {tx_hash_str} がオンチェーンでリバートしました"
            ));
        }

        let minted_token_id =
            extract_minted_token_id_from_receipt(&receipt, config.npm_address, wallet_addr);

        self.live_mints += 1;
        self.last_tx_hash = Some(tx_hash_str.clone());
        self.sync_wallet_and_positions(provider, config, sim).await?;

        let minted_pos = minted_token_id
            .and_then(|id| {
                self.cached_positions
                    .iter()
                    .find(|p| p.token_id == id && p.pool_id == minted_pool_id)
                    .cloned()
            })
            .or_else(|| self.cached_position.clone());
        if let Some(ref pos) = minted_pos {
            self.cached_position = Some(pos.clone());
        }

        self.apply_post_mint_range_wait(
            minted_pos.as_ref(),
            single_sided_above,
            minted_current_tick,
        );
        let _ = self.save_to_disk(&config.live_state_path);

        let nft_str = minted_pos
            .as_ref()
            .map(|p| format!("NFT #{}", p.token_id))
            .unwrap_or_else(|| "新規NFT".to_string());
        let mode_note = match (single_sided_above, self.awaiting_initial_range_entry.is_some()) {
            (Some(true), true) => "片側リバランス(スワップ0・上側配置・初回レンジ進入待ち)",
            (Some(true), false) => "片側リバランス(スワップ0・上側配置)",
            (Some(false), true) => "片側リバランス(スワップ0・下側配置・初回レンジ進入待ち)",
            (Some(false), false) => "片側リバランス(スワップ0・下側配置)",
            (None, _) => "中心レンジ作成",
        };
        self.last_status_message = Some(format!(
            "[本番 LP 稼働中] {minted_pool_label} {minted_preset_name} {mode_note} ({nft_str}, TX: {tx_hash_str})"
        ));
        Ok(())
    }

    async fn maybe_wrap_excess_eth(
        &mut self,
        provider: &DynProvider,
        signer: &PrivateKeySigner,
        config: &LpBotConfig,
        sim: &LpState,
        spec: &LpPoolSpec,
    ) -> Result<()> {
        if spec.token0 != crate::config::BASE_WETH && spec.token1 != crate::config::BASE_WETH {
            return Ok(());
        }
        let Some(ref bal) = self.cached_balances else {
            return Ok(());
        };
        let eth_bal = raw_to_f64(bal.eth_wei, 18);
        let sqrt_p_raw = sim
            .pools
            .get(spec.id)
            .map(|ps| ps.sqrt_p_raw)
            .unwrap_or(1.0);
        let (p0_usd, p1_usd) = pool_token_usd_prices_for_spec(
            spec,
            sqrt_p_raw,
            sim.eth_price_usd,
            sim.btc_price_usd,
        );
        let (a0, a1) = pool_token_amounts(spec, bal);
        let paired_erc20_usd = a0 * p0_usd + a1 * p1_usd;
        // Keep an extra 0.0003 ETH cushion above min_eth_gas_reserve when wrapping so subsequent
        // wrap/approve/swap/mint gas never drops native ETH below the LIVE start threshold.
        let wrap_keep_eth = config.min_eth_gas_reserve + WRAP_GAS_BUFFER_ETH;
        let wrappable_eth = compute_wrappable_eth(
            eth_bal,
            wrap_keep_eth,
            paired_erc20_usd,
            sim.eth_price_usd,
            config.live_max_capital_usd,
        );
        if wrappable_eth <= 0.0002 {
            return Ok(());
        }
        let wrap_wei = f64_to_u256_floor(wrappable_eth, 18);
        if wrap_wei == U256::ZERO {
            return Ok(());
        }
        let call = IWETH::depositCall {};
        self.send_tx(
            provider,
            signer,
            config.chain_id,
            crate::config::BASE_WETH,
            call.abi_encode(),
            wrap_wei,
            sim,
            config.priority_fee_gwei,
        )
        .await
        .context("WETH deposit failed")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_allowance(
        &mut self,
        provider: &DynProvider,
        signer: &PrivateKeySigner,
        config: &LpBotConfig,
        sim: &LpState,
        token: Address,
        spender: Address,
        needed: U256,
    ) -> Result<()> {
        let erc20 = IERC20::new(token, provider);
        let current = erc20
            .allowance(signer.address(), spender)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        if current >= needed {
            return Ok(());
        }
        let approve_call = IERC20::approveCall {
            spender,
            amount: U256::MAX,
        };
        self.send_tx(
            provider,
            signer,
            config.chain_id,
            token,
            approve_call.abi_encode(),
            U256::ZERO,
            sim,
            config.priority_fee_gwei,
        )
        .await
        .with_context(|| format!("ERC20 approve failed for token {token:#x}"))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_and_sign_tx(
        &self,
        read_provider: &DynProvider,
        signer: &PrivateKeySigner,
        chain_id: u64,
        to: Address,
        calldata: Vec<u8>,
        value: U256,
        sim: &LpState,
        priority_fee_gwei: f64,
    ) -> Result<(B256, String, u64, Vec<u8>)> {
        let from = signer.address();
        let preflight = TransactionRequest::default()
            .from(from)
            .to(to)
            .value(value)
            .input(Bytes::from(calldata.clone()).into());

        // Mandatory zero-gas eth_call / estimate_gas pre-flight check before spending gas
        let est_gas = read_provider
            .estimate_gas(preflight)
            .await
            .context("Pre-flight estimate_gas reverted (0 gas spent)")?;
        let rpc_nonce = read_provider
            .get_transaction_count(from)
            .pending()
            .await
            .context("Failed to fetch pending nonce")?;
        let nonce = select_next_lp_nonce(rpc_nonce, self.last_sent_nonce);

        let gas_limit = ((est_gas as f64) * 1.25).ceil() as u64;
        let min_priority_wei = (priority_fee_gwei.max(0.001) * 1e9) as u128;
        let fallback_max_fee_wei = sim
            .latest_base_fee_wei
            .max(1_000_000)
            .saturating_mul(2)
            .saturating_add(min_priority_wei);
        let (priority_wei, max_fee_wei) = match read_provider.estimate_eip1559_fees().await {
            Ok(est) => {
                let p = est.max_priority_fee_per_gas.max(min_priority_wei);
                let m = est
                    .max_fee_per_gas
                    .max(fallback_max_fee_wei)
                    .max(p.saturating_add(1_000_000));
                (p, m)
            }
            Err(err) => {
                warn!(error = %err, "Failed estimating live EIP-1559 fees; using cached base_fee fallback");
                (min_priority_wei, fallback_max_fee_wei)
            }
        };

        let tx_req = TransactionRequest::default()
            .from(from)
            .to(to)
            .value(value)
            .input(Bytes::from(calldata).into())
            .with_chain_id(chain_id)
            .with_nonce(nonce)
            .gas_limit(gas_limit)
            .max_priority_fee_per_gas(priority_wei)
            .max_fee_per_gas(max_fee_wei);

        let wallet = EthereumWallet::from(signer.clone());
        let envelope = tx_req
            .build(&wallet)
            .await
            .context("Failed to sign LP transaction")?;
        let raw_bytes = {
            use alloy::eips::eip2718::Encodable2718;
            envelope.encoded_2718()
        };
        let tx_hash = keccak256(&raw_bytes);
        let tx_hash_str = format!("{tx_hash:#x}");
        Ok((tx_hash, tx_hash_str, nonce, raw_bytes))
    }

    async fn broadcast_signed_tx(
        &mut self,
        read_provider: &DynProvider,
        raw_bytes: &[u8],
        nonce: u64,
    ) -> Result<B256> {
        let pending = read_provider
            .send_raw_transaction(raw_bytes)
            .await
            .context("Failed to broadcast signed LP transaction")?;
        self.last_sent_nonce = Some(nonce);
        Ok(*pending.tx_hash())
    }

    fn record_gas_cost(&mut self, receipt: &TransactionReceipt, sim: &LpState) {
        let gas_usd = ((receipt.gas_used as f64) * (receipt.effective_gas_price as f64) / 1e18)
            * sim.eth_price_usd.max(1500.0);
        self.daily_gas_spent_usd += gas_usd.max(0.0);
    }

    async fn wait_for_tx_receipt_raw(
        &mut self,
        read_provider: &DynProvider,
        tx_hash: B256,
        tx_hash_str: &str,
        sim: &LpState,
    ) -> Result<TransactionReceipt> {
        let mut receipt = None;
        let attempts = self.receipt_poll_attempts.max(1);
        for idx in 0..attempts {
            if let Ok(Some(r)) = read_provider.get_transaction_receipt(tx_hash).await {
                receipt = Some(r);
                break;
            }
            if idx + 1 < attempts && !self.receipt_poll_interval.is_zero() {
                tokio::time::sleep(self.receipt_poll_interval).await;
            }
        }

        let Some(r) = receipt else {
            self.last_sent_nonce = None;
            return Err(anyhow!(
                "TX {tx_hash_str} 確認タイムアウト（Basescan で状況を確認してください）"
            ));
        };

        self.record_gas_cost(&r, sim);
        Ok(r)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_tx(
        &mut self,
        read_provider: &DynProvider,
        signer: &PrivateKeySigner,
        chain_id: u64,
        to: Address,
        calldata: Vec<u8>,
        value: U256,
        sim: &LpState,
        priority_fee_gwei: f64,
    ) -> Result<String> {
        let (tx_hash, tx_hash_str, nonce, raw_bytes) = self
            .prepare_and_sign_tx(
                read_provider,
                signer,
                chain_id,
                to,
                calldata,
                value,
                sim,
                priority_fee_gwei,
            )
            .await?;
        let broadcast_hash = self
            .broadcast_signed_tx(read_provider, &raw_bytes, nonce)
            .await?;
        let effective_hash = if broadcast_hash != B256::ZERO {
            broadcast_hash
        } else {
            tx_hash
        };
        let effective_hash_str = format!("{effective_hash:#x}");
        let r = self
            .wait_for_tx_receipt_raw(
                read_provider,
                effective_hash,
                if effective_hash == tx_hash {
                    &tx_hash_str
                } else {
                    &effective_hash_str
                },
                sim,
            )
            .await?;

        if !r.status() {
            return Err(anyhow!("TX {effective_hash_str} がオンチェーンでリバートしました"));
        }

        Ok(effective_hash_str)
    }

    fn trip_breaker(&mut self, config: &LpBotConfig, reason: String) {
        self.circuit_breaker_tripped = true;
        self.circuit_breaker_reason = Some(reason.clone());
        self.mode = LpExecutionMode::DryRun;
        self.last_status_message = Some(format!("安全装置停止: {reason}"));
        let _ = self.save_to_disk(&config.live_state_path);
    }

    fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.utc_day {
            self.utc_day = today;
            self.daily_rebalances = 0;
            self.daily_gas_spent_usd = 0.0;
        }
    }

    fn load_from_disk(&mut self, path: &Path, config: &LpBotConfig) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            return Ok(false);
        }
        let d: LpLiveDiskState = serde_json::from_str(&raw)?;
        if config.pools.iter().any(|p| p.id == d.selected_pool_id) {
            self.selected_pool_id = d.selected_pool_id;
        }
        self.selected_preset_index = d.selected_preset_index.min(2);
        self.live_mints = d.live_mints;
        self.live_rebalances = d.live_rebalances;
        self.live_collects = d.live_collects;
        if d.utc_day == self.utc_day {
            self.daily_rebalances = d.daily_rebalances;
            self.daily_gas_spent_usd = d.daily_gas_spent_usd;
        }
        self.out_of_range_since_unix = d.out_of_range_since_unix;
        self.last_compound_unix = d.last_compound_unix;
        self.last_tx_hash = d.last_tx_hash;
        self.pending_rebalance = d.pending_rebalance.or_else(|| {
            d.pending_rebalance_pool_id
                .map(|pid| PendingRebalanceState::from_legacy(pid, d.pending_rebalance_single_sided, config))
        });
        self.awaiting_initial_range_entry = d.awaiting_initial_range_entry;
        self.circuit_breaker_tripped = d.circuit_breaker_tripped;
        self.circuit_breaker_reason = d.circuit_breaker_reason;
        if self.circuit_breaker_tripped {
            self.mode = LpExecutionMode::DryRun;
        }
        Ok(true)
    }

    fn save_to_disk(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = LpLiveDiskState {
            selected_pool_id: self.selected_pool_id.clone(),
            selected_preset_index: self.selected_preset_index,
            live_mints: self.live_mints,
            live_rebalances: self.live_rebalances,
            live_collects: self.live_collects,
            utc_day: self.utc_day,
            daily_rebalances: self.daily_rebalances,
            daily_gas_spent_usd: self.daily_gas_spent_usd,
            out_of_range_since_unix: self.out_of_range_since_unix,
            last_compound_unix: self.last_compound_unix,
            last_tx_hash: self.last_tx_hash.clone(),
            pending_rebalance_pool_id: self.pending_rebalance.as_ref().map(|p| p.pool_id.clone()),
            pending_rebalance_single_sided: self
                .pending_rebalance
                .as_ref()
                .and_then(|p| p.single_sided_above),
            pending_rebalance: self.pending_rebalance.clone(),
            awaiting_initial_range_entry: self.awaiting_initial_range_entry.clone(),
            circuit_breaker_tripped: self.circuit_breaker_tripped,
            circuit_breaker_reason: self.circuit_breaker_reason.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)?;
        let tmp = path.with_extension("json.tmp");
        let write_atomic = (|| -> Result<()> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if write_atomic.is_err() {
            fs::write(path, &json)?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_receipt_poll_config(&mut self, attempts: usize, interval: Duration) {
        self.receipt_poll_attempts = attempts.max(1);
        self.receipt_poll_interval = interval;
    }

    #[cfg(test)]
    pub(crate) fn force_next_sync(&mut self) {
        self.last_sync_at = Instant::now() - Duration::from_secs(120);
    }
}

fn is_definite_rpc_tx_rejection(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("insufficient funds")
        || msg.contains("intrinsic gas too low")
        || msg.contains("max fee per gas less than block base fee")
        || msg.contains("oversized data")
        || msg.contains("transaction type not supported")
}

fn extract_minted_token_id_from_receipt(
    receipt: &TransactionReceipt,
    npm_address: Address,
    recipient: Address,
) -> Option<u64> {
    let transfer_topic = keccak256("Transfer(address,address,uint256)".as_bytes());
    let zero_topic = B256::ZERO;
    let recipient_topic = B256::left_padding_from(recipient.as_slice());
    for log in receipt.inner.logs() {
        if log.address() != npm_address {
            continue;
        }
        let topics = log.topics();
        if topics.len() == 4
            && topics[0] == transfer_topic
            && topics[1] == zero_topic
            && topics[2] == recipient_topic
        {
            let token_u256 = U256::from_be_bytes(topics[3].0);
            if let Ok(id) = u64::try_from(token_u256) {
                return Some(id);
            }
        }
    }
    None
}

fn current_utc_day() -> u64 {
    unix_now_secs() / 86_400
}

fn pool_token_amounts(spec: &LpPoolSpec, bal: &WalletRawBalances) -> (f64, f64) {
    let amt_for = |addr: Address, dec: u8| -> f64 {
        if addr == crate::config::BASE_WETH {
            raw_to_f64(bal.weth, dec)
        } else if addr == crate::config::BASE_USDC {
            raw_to_f64(bal.usdc, dec)
        } else if addr == crate::config::BASE_CBBTC {
            raw_to_f64(bal.cbbtc, dec)
        } else if addr == crate::config::BASE_AERO {
            raw_to_f64(bal.aero, dec)
        } else if addr == crate::config::BASE_VIRTUAL {
            raw_to_f64(bal.virtual_tok, dec)
        } else {
            0.0
        }
    };
    (
        amt_for(spec.token0, spec.token0_decimals),
        amt_for(spec.token1, spec.token1_decimals),
    )
}

pub fn raw_to_f64(val: U256, decimals: u8) -> f64 {
    let mut out = 0.0_f64;
    for &limb in val.as_limbs().iter().rev() {
        out = out * 18_446_744_073_709_551_616.0_f64 + (limb as f64);
    }
    out / 10_f64.powi(decimals as i32)
}

pub fn f64_to_u256_floor(amount: f64, decimals: u8) -> U256 {
    if !amount.is_finite() || amount <= 0.0 {
        return U256::ZERO;
    }
    let scaled = (amount * 10_f64.powi(decimals as i32)).floor();
    if !scaled.is_finite() || scaled <= 0.0 || scaled >= u128::MAX as f64 {
        return U256::ZERO;
    }
    U256::from(scaled as u128)
}

pub const WRAP_GAS_BUFFER_ETH: f64 = 0.0003;

pub fn compute_wrappable_eth(
    eth_bal: f64,
    min_eth_gas_reserve: f64,
    paired_erc20_usd: f64,
    eth_usd: f64,
    max_capital_usd: f64,
) -> f64 {
    if eth_bal <= min_eth_gas_reserve || eth_usd <= 0.0 {
        return 0.0;
    }
    let excess_eth = (eth_bal - min_eth_gas_reserve).max(0.0);
    let remaining_cap_usd = (max_capital_usd - paired_erc20_usd.max(0.0)).max(0.0);
    if remaining_cap_usd < 1.0 {
        return 0.0;
    }
    excess_eth.min(remaining_cap_usd / eth_usd)
}

/// Decides whether a single SwapRouter02 swap is needed before minting so `[token0, token1]`
/// matches the target range ratio, never over-swapping when total wallet > `max_capital_usd`.
/// Returns `(swap_token0_to_1, swap_amount_in_human)`.
pub fn compute_rebalance_swap(
    avail0: f64,
    avail1: f64,
    p0_usd: f64,
    p1_usd: f64,
    max_capital_usd: f64,
    target_share0: f64,
) -> Option<(bool, f64)> {
    if p0_usd <= 0.0 || p1_usd <= 0.0 || max_capital_usd <= 0.0 {
        return None;
    }
    let v0 = (avail0 * p0_usd).max(0.0);
    let v1 = (avail1 * p1_usd).max(0.0);
    let total_v = (v0 + v1).min(max_capital_usd);
    if total_v < 2.0 {
        return None;
    }
    let s0 = target_share0.clamp(0.0, 1.0);
    let target_v0 = total_v * s0;
    let target_v1 = total_v * (1.0 - s0);
    let min_swap_usd = (total_v * 0.08).max(1.0);

    // Only swap if one side is SHORT of its target while the other side has surplus
    if v0 < target_v0 && v1 > target_v1 {
        let swap_usd = (target_v0 - v0).min((v1 - target_v1).max(0.0)).min(v1 * 0.99);
        if swap_usd >= min_swap_usd {
            return Some((false, swap_usd / p1_usd));
        }
    } else if v1 < target_v1 && v0 > target_v0 {
        let swap_usd = (target_v1 - v1).min((v0 - target_v0).max(0.0)).min(v0 * 0.99);
        if swap_usd >= min_swap_usd {
            return Some((true, swap_usd / p0_usd));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn compute_mint_desired_and_min(
    avail0: f64,
    avail1: f64,
    max_capital_usd: f64,
    sqrt_p: f64,
    sqrt_pa: f64,
    sqrt_pb: f64,
    dec0: u8,
    dec1: u8,
    p0_usd: f64,
    p1_usd: f64,
    max_slippage_bps: u64,
) -> Option<(U256, U256, U256, U256)> {
    let (_, unit0, unit1) = calc_liquidity_for_usd(
        1.0, sqrt_p, sqrt_pa, sqrt_pb, dec0, dec1, p0_usd, p1_usd,
    );
    let total_avail_usd = (avail0 * p0_usd + avail1 * p1_usd).min(max_capital_usd);
    if total_avail_usd < 1.0 {
        return None;
    }
    let max_usd_by_0 = if unit0 > 1e-18 {
        avail0 / unit0
    } else {
        f64::INFINITY
    };
    let max_usd_by_1 = if unit1 > 1e-18 {
        avail1 / unit1
    } else {
        f64::INFINITY
    };
    let deploy_usd = total_avail_usd.min(max_usd_by_0).min(max_usd_by_1);
    if !deploy_usd.is_finite() || deploy_usd < 1.0 {
        return None;
    }
    let d0 = (deploy_usd * unit0).min(avail0);
    let d1 = (deploy_usd * unit1).min(avail1);
    let slip = 1.0 - (max_slippage_bps as f64 / 10_000.0);

    let desired0 = f64_to_u256_floor(d0, dec0);
    let desired1 = f64_to_u256_floor(d1, dec1);
    if desired0 == U256::ZERO && desired1 == U256::ZERO {
        return None;
    }
    let min0 = f64_to_u256_floor(d0 * slip, dec0);
    let min1 = f64_to_u256_floor(d1 * slip, dec1);
    Some((desired0, desired1, min0, min1))
}

/// Computes a strictly single-sided tick range `[tick_lower, tick_upper]` aligned to `tick_spacing`
/// with a 2-spacing buffer from `current_tick` so Mint requires 100% of one token and 0% of the other
/// (zero swap fee & avoids realizing IL by selling at the bottom).
pub fn aligned_single_sided_ticks(
    current_tick: i32,
    width_pct: f64,
    tick_spacing: i32,
    place_above: bool,
) -> (i32, i32) {
    let spacing = tick_spacing.max(1);
    let factor = 1.0 + (width_pct.abs() / 100.0);
    let width_ticks = (factor.ln() / 1.0001_f64.ln()).round() as i32;
    let width_steps = ((width_ticks as f64 / spacing as f64).round() as i32).max(2);

    if place_above {
        // Strictly ABOVE current_tick (100% token0, 0% token1) with >= 2*spacing safety buffer
        let lower = (current_tick.div_euclid(spacing) + 2) * spacing;
        let upper = lower + width_steps * spacing;
        (lower, upper)
    } else {
        // Strictly BELOW current_tick (0% token0, 100% token1) with >= 2*spacing safety buffer
        let upper = (current_tick.div_euclid(spacing) - 2) * spacing;
        let lower = upper - width_steps * spacing;
        (lower, upper)
    }
}

/// Returns true when accrued uncollected LP fees are large enough to justify atomic auto-compounding
/// (at least $1.50, >= 50x estimated Base gas cost, and at least 1 hour since last compound).
pub fn should_auto_compound(fees_usd: f64, est_gas_usd: f64, secs_since_last: u64) -> bool {
    fees_usd.is_finite()
        && est_gas_usd.is_finite()
        && fees_usd >= 1.50
        && fees_usd >= est_gas_usd.max(0.0001) * 50.0
        && secs_since_last >= 3600
}

fn select_next_lp_nonce(rpc_pending_nonce: u64, last_sent_nonce: Option<u64>) -> u64 {
    match last_sent_nonce {
        Some(prev) => rpc_pending_nonce.max(prev.saturating_add(1)),
        None => rpc_pending_nonce,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_aligned_single_sided_ranges_with_zero_inactive_token() {
        let current_tick = -200_311; // ~$2,000 WETH/USDC
        let spacing = 10;
        let sqrt_p = tick_to_sqrt_price_raw(current_tick);

        // 1. Place strictly ABOVE current_tick (100% WETH, 0% USDC)
        let (lo_a, hi_a) = aligned_single_sided_ticks(current_tick, 8.0, spacing, true);
        assert_eq!(lo_a.rem_euclid(spacing), 0);
        assert_eq!(hi_a.rem_euclid(spacing), 0);
        assert!(lo_a >= current_tick + spacing);
        assert!(hi_a > lo_a);
        let (d0_a, d1_a, m0_a, m1_a) = compute_mint_desired_and_min(
            0.025,
            0.0, // 0 USDC!
            50.0,
            sqrt_p,
            tick_to_sqrt_price_raw(lo_a),
            tick_to_sqrt_price_raw(hi_a),
            18,
            6,
            2_000.0,
            1.0,
            100,
        )
        .expect("single-sided token0 mint must succeed with 0 token1");
        assert!(d0_a > U256::ZERO && m0_a > U256::ZERO);
        assert_eq!(d1_a, U256::ZERO);
        assert_eq!(m1_a, U256::ZERO);

        // 2. Place strictly BELOW current_tick (0% WETH, 100% USDC)
        let (lo_b, hi_b) = aligned_single_sided_ticks(current_tick, 8.0, spacing, false);
        assert_eq!(lo_b.rem_euclid(spacing), 0);
        assert_eq!(hi_b.rem_euclid(spacing), 0);
        assert!(hi_b <= current_tick - spacing);
        assert!(lo_b < hi_b);
        let (d0_b, d1_b, m0_b, m1_b) = compute_mint_desired_and_min(
            0.0, // 0 WETH!
            50.0,
            50.0,
            sqrt_p,
            tick_to_sqrt_price_raw(lo_b),
            tick_to_sqrt_price_raw(hi_b),
            18,
            6,
            2_000.0,
            1.0,
            100,
        )
        .expect("single-sided token1 mint must succeed with 0 token0");
        assert_eq!(d0_b, U256::ZERO);
        assert_eq!(m0_b, U256::ZERO);
        assert!(d1_b > U256::ZERO && m1_b > U256::ZERO);
    }

    #[test]
    fn evaluates_auto_compound_thresholds_and_cooldown() {
        assert!(!should_auto_compound(1.49, 0.005, 7200)); // below $1.50 floor
        assert!(!should_auto_compound(2.00, 0.05, 7200)); // < 50x gas ($2.50)
        assert!(!should_auto_compound(3.00, 0.005, 1800)); // cooldown < 3600s
        assert!(should_auto_compound(1.50, 0.005, 3600)); // passes cleanly
    }

    #[test]
    fn preserves_eth_gas_reserve_when_computing_wrappable_eth() {
        // Have 0.0009 ETH <= reserve 0.001 -> must wrap 0
        assert_eq!(
            compute_wrappable_eth(0.0009, 0.001, 20.0, 2000.0, 50.0),
            0.0
        );
        // Have 0.02 ETH, reserve 0.001 -> excess 0.019 ETH ($38), max_cap $50, paired $20 USDC -> wrap $30 worth = 0.015 ETH
        // Wrapping with min_eth_gas_reserve + WRAP_GAS_BUFFER_ETH keeps a safety cushion above reserve
        let wrap_buf = compute_wrappable_eth(0.001, 0.0005 + WRAP_GAS_BUFFER_ETH, 0.0, 2000.0, 50.0);
        assert!((wrap_buf - 0.0002).abs() < 1e-9);
        assert_eq!(
            compute_wrappable_eth(0.00075, 0.0005 + WRAP_GAS_BUFFER_ETH, 0.0, 2000.0, 50.0),
            0.0
        );
    }

    #[test]
    fn computes_exact_rebalance_swap_delta() {
        // 100% USDC ($50), 0 WETH, target_share0 = 0.50 -> swap $25 USDC to WETH
        let res = compute_rebalance_swap(0.0, 50.0, 2000.0, 1.0, 50.0, 0.50);
        let (zero_to_one, amt_in) = res.expect("swap expected");
        assert!(!zero_to_one);
        assert!((amt_in - 25.0).abs() < 1e-6);

        // Wallet > max_capital_usd: $100 USDC, 0 WETH, max_cap $50 -> must only swap $25 USDC (not $75!)
        let res_over = compute_rebalance_swap(0.0, 100.0, 2000.0, 1.0, 50.0, 0.50);
        let (zero_to_one_o, amt_in_o) = res_over.expect("swap expected");
        assert!(!zero_to_one_o);
        assert!((amt_in_o - 25.0).abs() < 1e-6);

        // Both sides already >= target ($40 WETH + $40 USDC vs max_cap $50 -> target $25/$25) -> skip swap!
        assert!(compute_rebalance_swap(0.02, 40.0, 2000.0, 1.0, 50.0, 0.50).is_none());

        // Already balanced ($25 WETH + $25 USDC) -> skip swap cleanly
        assert!(compute_rebalance_swap(0.0125, 25.0, 2000.0, 1.0, 50.0, 0.50).is_none());
    }

    #[test]
    fn computes_slippage_protected_mint_desired_and_min() {
        let sqrt_p = (2_000.0_f64 * 1e-12_f64).sqrt();
        let sqrt_pa = (1_840.0_f64 * 1e-12_f64).sqrt();
        let sqrt_pb = (2_160.0_f64 * 1e-12_f64).sqrt();
        let (d0, d1, m0, m1) = compute_mint_desired_and_min(
            0.02,
            40.0,
            50.0,
            sqrt_p,
            sqrt_pa,
            sqrt_pb,
            18,
            6,
            2_000.0,
            1.0,
            100, // 1% slippage
        )
        .expect("mint amounts valid");
        assert!(d0 > U256::ZERO && d1 > U256::ZERO);
        assert!(m0 < d0 && m1 < d1);
        let usd0 = raw_to_f64(d0, 18) * 2_000.0;
        let usd1 = raw_to_f64(d1, 6);
        assert!(usd0 + usd1 <= 50.01);
        assert!(usd0 + usd1 >= 45.0);
    }

    #[test]
    fn handles_circuit_breaker_and_daily_rollover() {
        let cfg = LpBotConfig::from_env().unwrap();
        let mut mgr = LpLiveManager::initialize(&cfg).unwrap();
        mgr.daily_rebalances = 5;
        mgr.daily_gas_spent_usd = 1.5;
        mgr.trip_breaker(&cfg, "test breaker".to_string());
        assert!(mgr.circuit_breaker_tripped);
        assert_eq!(mgr.mode, LpExecutionMode::DryRun);

        // New day resets daily counters
        mgr.utc_day = mgr.utc_day.saturating_sub(1);
        mgr.maybe_rollover_day();
        assert_eq!(mgr.daily_rebalances, 0);
        assert_eq!(mgr.daily_gas_spent_usd, 0.0);
    }

    #[test]
    fn encodes_swap_router02_multicall_with_deadline() {
        let inner = ISwapRouter02::exactInputSingleCall {
            params: ISwapRouter02::ExactInputSingleParams {
                tokenIn: crate::config::BASE_USDC,
                tokenOut: crate::config::BASE_WETH,
                fee: U24::from(500u32),
                recipient: Address::ZERO,
                amountIn: U256::from(10_000_000u64),
                amountOutMinimum: U256::from(1u64),
                sqrtPriceLimitX96: U160::ZERO,
            },
        };
        let mc = ISwapRouter02::multicallCall {
            deadline: U256::from(1_800_000_000u64),
            data: vec![Bytes::from(inner.abi_encode())],
        };
        let encoded = mc.abi_encode();
        assert_eq!(&encoded[..4], &[0x5a, 0xe4, 0x01, 0xdc]);
        let decoded = ISwapRouter02::multicallCall::abi_decode(&encoded).unwrap();
        assert_eq!(decoded.deadline, U256::from(1_800_000_000u64));
        assert_eq!(decoded.data.len(), 1);
        let decoded_inner =
            ISwapRouter02::exactInputSingleCall::abi_decode(&decoded.data[0]).unwrap();
        assert_eq!(decoded_inner.params.amountIn, U256::from(10_000_000u64));
    }

    #[test]
    fn selects_monotonic_lp_nonce_when_rpc_lags() {
        assert_eq!(select_next_lp_nonce(10, None), 10);
        assert_eq!(select_next_lp_nonce(10, Some(10)), 11);
        assert_eq!(select_next_lp_nonce(12, Some(10)), 12);
    }

    #[test]
    fn persists_pending_rebalance_and_out_of_range_state_roundtrip() {
        let cfg = LpBotConfig::from_env().unwrap();
        let tmp_dir = std::env::temp_dir().join(format!("lp_live_test_{}", std::process::id()));
        let state_path = tmp_dir.join("lp_state.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        let mut mgr = LpLiveManager::initialize(&cfg).unwrap();
        mgr.out_of_range_since_unix = Some(1_795_000_000);
        let pool_spec = cfg.pools.iter().find(|p| p.id == "weth-usdc-500").unwrap();
        let mut pending = PendingRebalanceState::from_pool_spec(
            pool_spec,
            Some(100),
            vec![99],
            Some(true),
            1_795_000_100,
        );
        pending.expected_tick_lower = Some(-200_000);
        pending.expected_tick_upper = Some(-199_200);
        pending.mint_tx_hash = Some(
            "0x1111111111111111111111111111111111111111111111111111111111111111".to_string(),
        );
        pending.mint_nonce = Some(7);
        mgr.pending_rebalance = Some(pending.clone());
        mgr.awaiting_initial_range_entry = Some(InitialRangeEntryWait {
            token_id: 101,
            pool_id: "weth-usdc-500".to_string(),
            tick_lower: -200_000,
            tick_upper: -199_200,
            initial_side: InitialRangeSide::BelowRange,
        });
        mgr.circuit_breaker_tripped = true;
        mgr.circuit_breaker_reason = Some("test".to_string());
        mgr.save_to_disk(&state_path).unwrap();

        let mut loaded = LpLiveManager::initialize(&cfg).unwrap();
        loaded.mode = LpExecutionMode::Live;
        assert!(loaded.load_from_disk(&state_path, &cfg).unwrap());
        assert_eq!(loaded.out_of_range_since_unix, Some(1_795_000_000));
        assert_eq!(loaded.pending_rebalance, Some(pending));
        assert_eq!(
            loaded.awaiting_initial_range_entry,
            Some(InitialRangeEntryWait {
                token_id: 101,
                pool_id: "weth-usdc-500".to_string(),
                tick_lower: -200_000,
                tick_upper: -199_200,
                initial_side: InitialRangeSide::BelowRange,
            })
        );
        assert!(loaded.circuit_breaker_tripped);
        assert_eq!(loaded.circuit_breaker_reason.as_deref(), Some("test"));
        assert_eq!(loaded.mode, LpExecutionMode::DryRun);

        // Legacy pending_rebalance_pool_id migrates automatically into PendingRebalanceState
        let legacy_pending_path = tmp_dir.join("legacy_pending.json");
        fs::write(
            &legacy_pending_path,
            r#"{
  "selected_pool_id": "weth-usdc-500",
  "selected_preset_index": 1,
  "live_mints": 1,
  "live_rebalances": 2,
  "live_collects": 0,
  "utc_day": 0,
  "daily_rebalances": 0,
  "daily_gas_spent_usd": 0.0,
  "out_of_range_since_unix": null,
  "last_tx_hash": null,
  "pending_rebalance_pool_id": "weth-usdc-500",
  "pending_rebalance_single_sided": true
}"#,
        )
        .unwrap();
        let mut legacy_pending = LpLiveManager::initialize(&cfg).unwrap();
        assert!(legacy_pending
            .load_from_disk(&legacy_pending_path, &cfg)
            .unwrap());
        let migrated = legacy_pending
            .pending_rebalance
            .expect("legacy pending_rebalance_pool_id should migrate");
        assert_eq!(migrated.pool_id, "weth-usdc-500");
        assert_eq!(migrated.single_sided_above, Some(true));
        assert_eq!(migrated.fee_tier_ppm, 500);

        // Legacy JSON without any new fields still deserializes cleanly via #[serde(default)]
        let legacy_path = tmp_dir.join("legacy.json");
        fs::write(
            &legacy_path,
            r#"{
  "selected_pool_id": "weth-usdc-500",
  "selected_preset_index": 1,
  "live_mints": 1,
  "live_rebalances": 2,
  "live_collects": 0,
  "utc_day": 0,
  "daily_rebalances": 0,
  "daily_gas_spent_usd": 0.0,
  "out_of_range_since_unix": null,
  "last_tx_hash": null
}"#,
        )
        .unwrap();
        let mut legacy = LpLiveManager::initialize(&cfg).unwrap();
        assert!(legacy.load_from_disk(&legacy_path, &cfg).unwrap());
        assert!(legacy.pending_rebalance.is_none());
        assert!(legacy.awaiting_initial_range_entry.is_none());
        assert!(!legacy.circuit_breaker_tripped);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[derive(Debug, Clone)]
    struct MockNftPosition {
        token0: Address,
        token1: Address,
        fee: u32,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: u128,
    }

    #[derive(Clone)]
    struct DeferredMintTx {
        tx_hash: B256,
        nonce: u64,
        params: INonfungiblePositionManager::MintParams,
    }

    struct MockLpRpcState {
        wallet: Address,
        npm_address: Address,
        chain_id: u64,
        confirmed_nonce: u64,
        next_token_id: u64,
        eth_balance_wei: U256,
        erc20_balances: std::collections::HashMap<Address, U256>,
        pool_ticks: std::collections::HashMap<Address, i32>,
        positions: std::collections::BTreeMap<u64, MockNftPosition>,
        receipts: std::collections::HashMap<String, serde_json::Value>,
        txs: std::collections::HashMap<String, serde_json::Value>,
        deferred_mints: Vec<DeferredMintTx>,
        burned_token_ids: Vec<u64>,
        minted_token_ids: Vec<u64>,
        mint_broadcast_count: usize,
        fail_mint_estimate_gas: bool,
        defer_mint_confirmation: bool,
        hide_mempool_tx: bool,
    }

    impl MockLpRpcState {
        fn new(wallet: Address, npm_address: Address) -> Self {
            let mut erc20_balances = std::collections::HashMap::new();
            erc20_balances.insert(crate::config::BASE_WETH, U256::from(50_000_000_000_000_000u64)); // 0.05 WETH
            erc20_balances.insert(crate::config::BASE_USDC, U256::ZERO);
            erc20_balances.insert(crate::config::BASE_CBBTC, U256::ZERO);
            erc20_balances.insert(crate::config::BASE_AERO, U256::ZERO);
            erc20_balances.insert(crate::config::BASE_VIRTUAL, U256::ZERO);
            Self {
                wallet,
                npm_address,
                chain_id: 8453,
                confirmed_nonce: 5,
                next_token_id: 101,
                eth_balance_wei: U256::from(700_000_000_000_000u64), // 0.0007 ETH
                erc20_balances,
                pool_ticks: std::collections::HashMap::new(),
                positions: std::collections::BTreeMap::new(),
                receipts: std::collections::HashMap::new(),
                txs: std::collections::HashMap::new(),
                deferred_mints: Vec::new(),
                burned_token_ids: Vec::new(),
                minted_token_ids: Vec::new(),
                mint_broadcast_count: 0,
                fail_mint_estimate_gas: false,
                defer_mint_confirmation: false,
                hide_mempool_tx: false,
            }
        }

        fn pending_nonce(&self) -> u64 {
            self.confirmed_nonce + (self.deferred_mints.len() as u64)
        }

        fn build_tx_json(&self, tx_hash: B256, nonce: u64, to: Address, calldata: &[u8]) -> serde_json::Value {
            serde_json::json!({
                "hash": format!("{tx_hash:#x}"),
                "nonce": format!("{nonce:#x}"),
                "blockHash": null,
                "blockNumber": null,
                "transactionIndex": null,
                "from": format!("{:#x}", self.wallet),
                "to": format!("{to:#x}"),
                "value": "0x0",
                "gas": "0x493e0",
                "gasPrice": "0x3b9aca00",
                "maxFeePerGas": "0x77359400",
                "maxPriorityFeePerGas": "0x3b9aca00",
                "input": format!("0x{}", hex_encode(calldata)),
                "chainId": format!("{:#x}", self.chain_id),
                "accessList": [],
                "type": "0x2",
                "yParity": "0x0",
                "v": "0x0",
                "r": "0x1",
                "s": "0x1"
            })
        }

        fn build_receipt_json(
            &self,
            tx_hash: B256,
            to: Address,
            minted_token_id: Option<u64>,
        ) -> serde_json::Value {
            let block_hash =
                "0x1111111111111111111111111111111111111111111111111111111111111111";
            let tx_hash_hex = format!("{tx_hash:#x}");
            let logs = if let Some(tid) = minted_token_id {
                let transfer_topic = keccak256("Transfer(address,address,uint256)".as_bytes());
                let recipient_topic = B256::left_padding_from(self.wallet.as_slice());
                let token_topic = B256::from(U256::from(tid).to_be_bytes::<32>());
                vec![serde_json::json!({
                    "address": format!("{:#x}", self.npm_address),
                    "topics": [
                        format!("{transfer_topic:#x}"),
                        format!("{:#x}", B256::ZERO),
                        format!("{recipient_topic:#x}"),
                        format!("{token_topic:#x}"),
                    ],
                    "data": "0x",
                    "blockHash": block_hash,
                    "blockNumber": "0x3e8",
                    "transactionHash": tx_hash_hex,
                    "transactionIndex": "0x0",
                    "logIndex": "0x0",
                    "removed": false
                })]
            } else {
                Vec::new()
            };
            serde_json::json!({
                "transactionHash": tx_hash_hex,
                "transactionIndex": "0x0",
                "blockHash": block_hash,
                "blockNumber": "0x3e8",
                "from": format!("{:#x}", self.wallet),
                "to": format!("{to:#x}"),
                "cumulativeGasUsed": "0x5208",
                "gasUsed": "0x5208",
                "effectiveGasPrice": "0x3b9aca00",
                "contractAddress": null,
                "logs": logs,
                "logsBloom": format!("0x{}", "0".repeat(512)),
                "type": "0x2",
                "status": "0x1"
            })
        }

        fn apply_mint_params(
            &mut self,
            tx_hash: B256,
            nonce: u64,
            params: &INonfungiblePositionManager::MintParams,
        ) -> u64 {
            let token_id = self.next_token_id;
            self.next_token_id += 1;
            self.positions.insert(
                token_id,
                MockNftPosition {
                    token0: params.token0,
                    token1: params.token1,
                    fee: params.fee.to::<u32>(),
                    tick_lower: params.tickLower.as_i32(),
                    tick_upper: params.tickUpper.as_i32(),
                    liquidity: 1_000_000_000_000_u128,
                },
            );
            self.minted_token_ids.push(token_id);
            self.confirmed_nonce = self.confirmed_nonce.max(nonce + 1);
            let hash_key = format!("{tx_hash:#x}").to_ascii_lowercase();
            let rec = self.build_receipt_json(tx_hash, self.npm_address, Some(token_id));
            self.receipts.insert(hash_key, rec);
            token_id
        }

        fn mine_deferred_mints(&mut self) -> Vec<u64> {
            let pending = std::mem::take(&mut self.deferred_mints);
            let mut ids = Vec::with_capacity(pending.len());
            for item in pending {
                let id = self.apply_mint_params(item.tx_hash, item.nonce, &item.params);
                ids.push(id);
            }
            self.defer_mint_confirmation = false;
            self.hide_mempool_tx = false;
            ids
        }
    }

    fn hex_encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    fn hex_decode(hex_str: &str) -> Result<Vec<u8>> {
        let s = hex_str.trim().trim_start_matches("0x").trim_start_matches("0X");
        if !s.len().is_multiple_of(2) {
            return Err(anyhow!("odd hex length"));
        }
        let mut out = Vec::with_capacity(s.len() / 2);
        for i in (0..s.len()).step_by(2) {
            let byte = u8::from_str_radix(&s[i..i + 2], 16)?;
            out.push(byte);
        }
        Ok(out)
    }

    fn abi_word_u256(val: U256) -> [u8; 32] {
        val.to_be_bytes::<32>()
    }

    fn abi_word_addr(addr: Address) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[12..32].copy_from_slice(addr.as_slice());
        word
    }

    fn abi_word_i24(tick: i32) -> [u8; 32] {
        let fill = if tick < 0 { 0xff_u8 } else { 0x00_u8 };
        let mut word = [fill; 32];
        word[28..32].copy_from_slice(&tick.to_be_bytes());
        word
    }

    fn rlp_next_item(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
        let b = *buf.get(pos)?;
        if b < 0x80 {
            Some((&buf[pos..pos + 1], pos + 1))
        } else if b <= 0xb7 {
            let len = (b - 0x80) as usize;
            let start = pos + 1;
            let end = start.checked_add(len)?;
            Some((buf.get(start..end)?, end))
        } else if b <= 0xbf {
            let lb = (b - 0xb7) as usize;
            let len_slice = buf.get(pos + 1..pos + 1 + lb)?;
            let mut len = 0usize;
            for &x in len_slice {
                len = (len << 8) | (x as usize);
            }
            let start = pos + 1 + lb;
            let end = start.checked_add(len)?;
            Some((buf.get(start..end)?, end))
        } else if b <= 0xf7 {
            let len = (b - 0xc0) as usize;
            let start = pos + 1;
            let end = start.checked_add(len)?;
            Some((buf.get(start..end)?, end))
        } else {
            let lb = (b - 0xf7) as usize;
            let len_slice = buf.get(pos + 1..pos + 1 + lb)?;
            let mut len = 0usize;
            for &x in len_slice {
                len = (len << 8) | (x as usize);
            }
            let start = pos + 1 + lb;
            let end = start.checked_add(len)?;
            Some((buf.get(start..end)?, end))
        }
    }

    /// Minimal EIP-1559 raw transaction parser returning `(nonce, to, calldata)`.
    fn decode_eip1559_raw_tx(raw: &[u8]) -> Option<(u64, Address, Vec<u8>)> {
        if *raw.first()? != 0x02 {
            return None;
        }
        let body = &raw[1..];
        let b0 = *body.first()?;
        let mut pos = if b0 >= 0xf8 {
            1 + ((b0 - 0xf7) as usize)
        } else if b0 >= 0xc0 {
            1
        } else {
            return None;
        };
        let mut items: Vec<&[u8]> = Vec::with_capacity(8);
        for _ in 0..8 {
            let (slice, next) = rlp_next_item(body, pos)?;
            items.push(slice);
            pos = next;
        }
        let mut nonce = 0u64;
        for &b in items[1] {
            nonce = (nonce << 8) | (b as u64);
        }
        if items[5].len() != 20 {
            return None;
        }
        let to = Address::from_slice(items[5]);
        let calldata = items[7].to_vec();
        Some((nonce, to, calldata))
    }

    fn contains_npm_mint(calldata: &[u8]) -> Option<INonfungiblePositionManager::MintParams> {
        if calldata.len() >= 4 && calldata[..4] == INonfungiblePositionManager::mintCall::SELECTOR {
            if let Ok(decoded) = INonfungiblePositionManager::mintCall::abi_decode(calldata) {
                return Some(decoded.params);
            }
        }
        if calldata.len() >= 4
            && calldata[..4] == INonfungiblePositionManager::multicallCall::SELECTOR
        {
            if let Ok(mc) = INonfungiblePositionManager::multicallCall::abi_decode(calldata) {
                for inner in &mc.data {
                    if let Some(m) = contains_npm_mint(inner) {
                        return Some(m);
                    }
                }
            }
        }
        None
    }

    fn handle_single_rpc_call(
        state: &mut MockLpRpcState,
        req: &serde_json::Value,
    ) -> serde_json::Value {
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req
            .get("params")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let ok = |res: serde_json::Value| -> serde_json::Value {
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": res })
        };
        let err = |code: i64, msg: &str| -> serde_json::Value {
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
        };

        match method {
            "eth_chainId" => ok(serde_json::json!(format!("{:#x}", state.chain_id))),
            "eth_blockNumber" => ok(serde_json::json!("0x3e8")),
            "eth_getBalance" => ok(serde_json::json!(format!("{:#x}", state.eth_balance_wei))),
            "eth_getTransactionCount" => {
                let tag = params.get(1).and_then(|v| v.as_str()).unwrap_or("latest");
                let nonce = if tag == "pending" {
                    state.pending_nonce()
                } else {
                    state.confirmed_nonce
                };
                ok(serde_json::json!(format!("{nonce:#x}")))
            }
            "eth_feeHistory" | "eth_maxPriorityFeePerGas" | "eth_getBlockByNumber" => {
                err(-32601, "unsupported optional fee query in mock")
            }
            "eth_estimateGas" => {
                let to_opt = params
                    .first()
                    .and_then(|o| o.get("to"))
                    .and_then(|v| v.as_str())
                    .and_then(|s| Address::from_str(s).ok());
                let data_hex = params
                    .first()
                    .and_then(|o| o.get("data").or_else(|| o.get("input")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("0x");
                let calldata = hex_decode(data_hex).unwrap_or_default();
                if state.fail_mint_estimate_gas
                    && to_opt == Some(state.npm_address)
                    && contains_npm_mint(&calldata).is_some()
                {
                    return err(-32000, "mock mint estimate_gas reverted");
                }
                ok(serde_json::json!("0x493e0"))
            }
            "eth_call" => {
                let to = params
                    .first()
                    .and_then(|o| o.get("to"))
                    .and_then(|v| v.as_str())
                    .and_then(|s| Address::from_str(s).ok())
                    .unwrap_or(Address::ZERO);
                let data_hex = params
                    .first()
                    .and_then(|o| o.get("data").or_else(|| o.get("input")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("0x");
                let calldata = hex_decode(data_hex).unwrap_or_default();
                if calldata.len() < 4 {
                    return ok(serde_json::json!("0x"));
                }
                let sel: [u8; 4] = calldata[..4].try_into().unwrap();
                let out_bytes: Vec<u8> = if to == state.npm_address
                    && sel == INonfungiblePositionManager::balanceOfCall::SELECTOR
                {
                    abi_word_u256(U256::from(state.positions.len())).to_vec()
                } else if sel == IERC20::balanceOfCall::SELECTOR {
                    let bal = state
                        .erc20_balances
                        .get(&to)
                        .copied()
                        .unwrap_or(U256::ZERO);
                    abi_word_u256(bal).to_vec()
                } else if sel == IERC20::allowanceCall::SELECTOR {
                    abi_word_u256(U256::MAX).to_vec()
                } else if sel == IUniswapV3Pool::slot0Call::SELECTOR {
                    let tick = state.pool_ticks.get(&to).copied().unwrap_or(0);
                    let sqrt_p = tick_to_sqrt_price_raw(tick);
                    let sqrt_x96 =
                        U256::from((sqrt_p * 79_228_162_514_264_337_593_543_950_336.0) as u128);
                    let mut out = Vec::with_capacity(7 * 32);
                    out.extend_from_slice(&abi_word_u256(sqrt_x96));
                    out.extend_from_slice(&abi_word_i24(tick));
                    for _ in 0..4 {
                        out.extend_from_slice(&[0u8; 32]);
                    }
                    out.extend_from_slice(&abi_word_u256(U256::from(1u64)));
                    out
                } else if to == state.npm_address
                    && sel == INonfungiblePositionManager::tokenOfOwnerByIndexCall::SELECTOR
                {
                    let idx: usize = INonfungiblePositionManager::tokenOfOwnerByIndexCall::abi_decode(
                        &calldata,
                    )
                    .ok()
                    .and_then(|c| usize::try_from(c.index).ok())
                    .unwrap_or(0);
                    let tid = state
                        .positions
                        .keys()
                        .nth(idx)
                        .copied()
                        .unwrap_or(0);
                    abi_word_u256(U256::from(tid)).to_vec()
                } else if to == state.npm_address
                    && sel == INonfungiblePositionManager::positionsCall::SELECTOR
                {
                    let tid: u64 =
                        INonfungiblePositionManager::positionsCall::abi_decode(&calldata)
                            .ok()
                            .and_then(|c| u64::try_from(c.tokenId).ok())
                            .unwrap_or(0);
                    let pos = state.positions.get(&tid);
                    let mut out = Vec::with_capacity(12 * 32);
                    out.extend_from_slice(&[0u8; 32]); // nonce
                    out.extend_from_slice(&abi_word_addr(Address::ZERO)); // operator
                    if let Some(p) = pos {
                        out.extend_from_slice(&abi_word_addr(p.token0));
                        out.extend_from_slice(&abi_word_addr(p.token1));
                        out.extend_from_slice(&abi_word_u256(U256::from(p.fee)));
                        out.extend_from_slice(&abi_word_i24(p.tick_lower));
                        out.extend_from_slice(&abi_word_i24(p.tick_upper));
                        out.extend_from_slice(&abi_word_u256(U256::from(p.liquidity)));
                    } else {
                        for _ in 0..6 {
                            out.extend_from_slice(&[0u8; 32]);
                        }
                    }
                    for _ in 0..4 {
                        out.extend_from_slice(&[0u8; 32]);
                    }
                    out
                } else if to == state.npm_address
                    && sel == INonfungiblePositionManager::collectCall::SELECTOR
                {
                    vec![0u8; 64]
                } else {
                    Vec::new()
                };
                ok(serde_json::json!(format!("0x{}", hex_encode(&out_bytes))))
            }
            "eth_sendRawTransaction" => {
                let raw_hex = params.first().and_then(|v| v.as_str()).unwrap_or("0x");
                let raw_bytes = match hex_decode(raw_hex) {
                    Ok(b) => b,
                    Err(e) => return err(-32602, &format!("invalid raw tx hex: {e}")),
                };
                let tx_hash = keccak256(&raw_bytes);
                let hash_key = format!("{tx_hash:#x}").to_ascii_lowercase();
                let Some((nonce, to, calldata)) = decode_eip1559_raw_tx(&raw_bytes) else {
                    return err(-32602, "failed decoding eip1559 raw tx");
                };
                let tx_json = state.build_tx_json(tx_hash, nonce, to, &calldata);
                state.txs.insert(hash_key.clone(), tx_json);

                if to == state.npm_address {
                    if let Some(mint_params) = contains_npm_mint(&calldata) {
                        state.mint_broadcast_count += 1;
                        if state.defer_mint_confirmation {
                            state.deferred_mints.push(DeferredMintTx {
                                tx_hash,
                                nonce,
                                params: mint_params,
                            });
                            return ok(serde_json::json!(format!("{tx_hash:#x}")));
                        }
                        state.apply_mint_params(tx_hash, nonce, &mint_params);
                        return ok(serde_json::json!(format!("{tx_hash:#x}")));
                    }
                    if calldata.len() >= 4
                        && calldata[..4] == INonfungiblePositionManager::multicallCall::SELECTOR
                    {
                        if let Ok(mc) =
                            INonfungiblePositionManager::multicallCall::abi_decode(&calldata)
                        {
                            for inner in &mc.data {
                                if inner.len() >= 4
                                    && inner[..4]
                                        == INonfungiblePositionManager::burnCall::SELECTOR
                                {
                                    if let Ok(b) =
                                        INonfungiblePositionManager::burnCall::abi_decode(inner)
                                    {
                                        if let Ok(tid) = u64::try_from(b.tokenId) {
                                            state.positions.remove(&tid);
                                            state.burned_token_ids.push(tid);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                state.confirmed_nonce = state.confirmed_nonce.max(nonce + 1);
                let rec = state.build_receipt_json(tx_hash, to, None);
                state.receipts.insert(hash_key, rec);
                ok(serde_json::json!(format!("{tx_hash:#x}")))
            }
            "eth_getTransactionReceipt" => {
                let h = params
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let res = state
                    .receipts
                    .get(&h)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                ok(res)
            }
            "eth_getTransactionByHash" => {
                if state.hide_mempool_tx {
                    return ok(serde_json::Value::Null);
                }
                let h = params
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let res = state
                    .txs
                    .get(&h)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                ok(res)
            }
            other => err(-32601, &format!("unsupported mock method {other}")),
        }
    }

    async fn spawn_mock_lp_rpc_server(
        state: std::sync::Arc<std::sync::Mutex<MockLpRpcState>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        async fn rpc_handler(
            axum::extract::State(st): axum::extract::State<
                std::sync::Arc<std::sync::Mutex<MockLpRpcState>>,
            >,
            axum::Json(payload): axum::Json<serde_json::Value>,
        ) -> axum::Json<serde_json::Value> {
            let mut guard = st.lock().unwrap();
            if let Some(arr) = payload.as_array() {
                let responses: Vec<serde_json::Value> = arr
                    .iter()
                    .map(|req| handle_single_rpc_call(&mut guard, req))
                    .collect();
                axum::Json(serde_json::Value::Array(responses))
            } else {
                axum::Json(handle_single_rpc_call(&mut guard, &payload))
            }
        }

        let app = axum::Router::new()
            .route("/", axum::routing::post(rpc_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    fn build_test_lp_config_and_sim(
        state_path: std::path::PathBuf,
        test_pk: &str,
        pool_a_tick: i32,
        pool_b_tick: i32,
    ) -> (LpBotConfig, LpState) {
        let mut cfg = LpBotConfig::from_env().unwrap();
        cfg.private_key = Some(test_pk.to_string());
        cfg.execution_mode = LpExecutionMode::Live;
        cfg.live_pool_id = "weth-usdc-500".to_string();
        cfg.live_preset_index = 1; // 標準 (±8%), rebalance_delay_secs = 1800
        cfg.live_max_capital_usd = 50.0;
        cfg.min_eth_gas_reserve = 0.0005;
        cfg.live_state_path = state_path;

        let mut pools = std::collections::HashMap::new();
        for (pid, tick) in [
            ("weth-usdc-500", pool_a_tick),
            ("weth-cbbtc-500", pool_b_tick),
        ] {
            pools.insert(
                pid.to_string(),
                crate::simulator::PoolSimState {
                    pool_id: pid.to_string(),
                    current_tick: tick,
                    sqrt_p_raw: tick_to_sqrt_price_raw(tick),
                    pool_active_liquidity: 1_000_000_000_000.0,
                    last_fg0_hex: "0x0".to_string(),
                    last_fg1_hex: "0x0".to_string(),
                    last_update_unix: 1_795_000_000,
                    strategies: Vec::new(),
                },
            );
        }
        let sim = LpState {
            latest_block_number: 1000,
            latest_base_fee_wei: 1_000_000,
            eth_price_usd: 2_000.0,
            btc_price_usd: 90_000.0,
            usd_jpy_rate: 150.0,
            last_block_received_at: Instant::now(),
            pools,
            recent_rebalances: Vec::new(),
            last_saved_at: Instant::now(),
        };
        (cfg, sim)
    }

    #[tokio::test]
    async fn rebalance_recovery_ignores_other_pool_nft_across_restart_and_reconciles_unknown_mint_tx()
    {
        let test_pk = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let wallet = PrivateKeySigner::from_str(test_pk).unwrap().address();

        let tmp_dir = std::env::temp_dir().join(format!(
            "lp_live_fix6_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let state_path = tmp_dir.join("lp_state.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        // Pool A: weth-usdc-500 (tick broke below old #100 range [-198000, -196000])
        // Pool B: weth-cbbtc-500 (unrelated existing NFT #200 already in wallet)
        let tick_a = -200_311;
        let tick_b = 34_000;
        let (cfg, sim) = build_test_lp_config_and_sim(state_path.clone(), test_pk, tick_a, tick_b);
        let pool_a = cfg.pools.iter().find(|p| p.id == "weth-usdc-500").unwrap();
        let pool_b = cfg.pools.iter().find(|p| p.id == "weth-cbbtc-500").unwrap();

        let mock_state = std::sync::Arc::new(std::sync::Mutex::new(MockLpRpcState::new(
            wallet,
            cfg.npm_address,
        )));
        {
            let mut g = mock_state.lock().unwrap();
            g.pool_ticks.insert(pool_a.pool_address, tick_a);
            g.pool_ticks.insert(pool_b.pool_address, tick_b);
            g.positions.insert(
                100,
                MockNftPosition {
                    token0: pool_a.token0,
                    token1: pool_a.token1,
                    fee: pool_a.fee_tier_ppm,
                    tick_lower: -198_000,
                    tick_upper: -196_000,
                    liquidity: 500_000_000_000,
                },
            );
            g.positions.insert(
                200,
                MockNftPosition {
                    token0: pool_b.token0,
                    token1: pool_b.token1,
                    fee: pool_b.fee_tier_ppm,
                    tick_lower: 33_500,
                    tick_upper: 34_500,
                    liquidity: 800_000_000_000,
                },
            );
            // Force Pool A mint failure after closing #100
            g.fail_mint_estimate_gas = true;
        }

        let (rpc_url, server_handle) = spawn_mock_lp_rpc_server(mock_state.clone()).await;
        let provider: DynProvider = alloy::providers::ProviderBuilder::new()
            .connect_http(rpc_url.parse().unwrap())
            .erased();

        let t0 = 1_795_100_000u64;
        let mut mgr = LpLiveManager::initialize(&cfg).unwrap();
        mgr.set_receipt_poll_config(2, Duration::from_millis(10));
        // Seed prior out-of-range detection past 1800s delay so this tick triggers rebalance
        mgr.out_of_range_since_unix = Some(t0 - 2000);
        mgr.on_tick_at(&provider, &cfg, &sim, t0).await;

        {
            let g = mock_state.lock().unwrap();
            assert_eq!(g.burned_token_ids, vec![100], "Pool A #100 must be closed");
            assert!(g.positions.contains_key(&200), "Pool B #200 must stay untouched");
            assert_eq!(g.mint_broadcast_count, 0);
        }
        let pending = mgr
            .pending_rebalance
            .clone()
            .expect("pending_rebalance for Pool A must be persisted after mint failure");
        assert_eq!(pending.pool_id, "weth-usdc-500");
        assert_eq!(pending.closed_token_id, Some(100));
        assert!(pending.mint_tx_hash.is_none());

        // Restart #1: Pool B #200 is STILL in the wallet; now Pool A mint broadcasts TX #1 but receipt times out
        {
            let mut g = mock_state.lock().unwrap();
            g.fail_mint_estimate_gas = false;
            g.defer_mint_confirmation = true;
        }
        let mut restarted1 = LpLiveManager::initialize(&cfg).unwrap();
        restarted1.set_receipt_poll_config(2, Duration::from_millis(10));
        assert_eq!(
            restarted1
                .pending_rebalance
                .as_ref()
                .map(|p| p.pool_id.as_str()),
            Some("weth-usdc-500")
        );
        restarted1.on_tick_at(&provider, &cfg, &sim, t0 + 20).await;

        // Pool B #200 MUST NOT clear Pool A's pending_rebalance or receive any close/collect TX
        assert!(restarted1.pending_rebalance.is_some());
        let saved_mint_hash = restarted1
            .pending_rebalance
            .as_ref()
            .and_then(|p| p.mint_tx_hash.clone())
            .expect("mint_tx_hash must be persisted before awaiting receipt");
        assert!(restarted1.cached_position.is_none());
        {
            let g = mock_state.lock().unwrap();
            assert_eq!(g.mint_broadcast_count, 1);
            assert_eq!(g.burned_token_ids, vec![100]);
            assert!(g.positions.contains_key(&200));
        }

        // Next tick while TX #1 is still in mempool / unknown outcome -> MUST NOT broadcast a 2nd mint
        restarted1.force_next_sync();
        restarted1.on_tick_at(&provider, &cfg, &sim, t0 + 35).await;
        assert_eq!(mock_state.lock().unwrap().mint_broadcast_count, 1);

        // Even if RPC temporarily omits TX from mempool (propagation lag, latest nonce not superseded) -> NO duplicate mint
        {
            let mut g = mock_state.lock().unwrap();
            g.hide_mempool_tx = true;
        }
        restarted1.force_next_sync();
        restarted1.on_tick_at(&provider, &cfg, &sim, t0 + 50).await;
        assert_eq!(mock_state.lock().unwrap().mint_broadcast_count, 1);

        // Restart #2 after TX #1 finally confirms on-chain and creates Pool A NFT #101
        {
            let mut g = mock_state.lock().unwrap();
            let ids = g.mine_deferred_mints();
            assert_eq!(ids, vec![101]);
        }
        let mut restarted2 = LpLiveManager::initialize(&cfg).unwrap();
        restarted2.set_receipt_poll_config(2, Duration::from_millis(10));
        assert_eq!(
            restarted2
                .pending_rebalance
                .as_ref()
                .and_then(|p| p.mint_tx_hash.as_deref()),
            Some(saved_mint_hash.as_str())
        );
        restarted2.on_tick_at(&provider, &cfg, &sim, t0 + 65).await;

        assert!(
            restarted2.pending_rebalance.is_none(),
            "recovery must finish once Pool A #101 is confirmed"
        );
        assert_eq!(
            restarted2.cached_position.as_ref().map(|p| (p.pool_id.as_str(), p.token_id)),
            Some(("weth-usdc-500", 101))
        );
        {
            let g = mock_state.lock().unwrap();
            assert_eq!(
                g.mint_broadcast_count, 1,
                "TX reconciliation must prevent duplicate mint broadcasts"
            );
            assert_eq!(g.minted_token_ids, vec![101]);
            assert_eq!(g.burned_token_ids, vec![100]);
            assert!(g.positions.contains_key(&200), "Pool B #200 must remain completely untouched");
        }

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn single_sided_lp_waits_for_initial_range_entry_in_sideways_market_across_restart() {
        let test_pk = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let wallet = PrivateKeySigner::from_str(test_pk).unwrap().address();

        let tmp_dir = std::env::temp_dir().join(format!(
            "lp_live_fix7_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let state_path = tmp_dir.join("lp_state.json");
        let _ = fs::remove_dir_all(&tmp_dir);

        // Old NFT #100 was [-198000, -196000]; price broke below to -200311
        let sideways_tick = -200_311;
        let (cfg, mut sim) =
            build_test_lp_config_and_sim(state_path.clone(), test_pk, sideways_tick, 34_000);
        let pool_a = cfg.pools.iter().find(|p| p.id == "weth-usdc-500").unwrap();

        let mock_state = std::sync::Arc::new(std::sync::Mutex::new(MockLpRpcState::new(
            wallet,
            cfg.npm_address,
        )));
        {
            let mut g = mock_state.lock().unwrap();
            g.pool_ticks.insert(pool_a.pool_address, sideways_tick);
            g.positions.insert(
                100,
                MockNftPosition {
                    token0: pool_a.token0,
                    token1: pool_a.token1,
                    fee: pool_a.fee_tier_ppm,
                    tick_lower: -198_000,
                    tick_upper: -196_000,
                    liquidity: 500_000_000_000,
                },
            );
        }

        let (rpc_url, server_handle) = spawn_mock_lp_rpc_server(mock_state.clone()).await;
        let provider: DynProvider = alloy::providers::ProviderBuilder::new()
            .connect_http(rpc_url.parse().unwrap())
            .erased();

        let t0 = 1_795_200_000u64;
        let mut mgr = LpLiveManager::initialize(&cfg).unwrap();
        mgr.set_receipt_poll_config(2, Duration::from_millis(10));
        mgr.out_of_range_since_unix = Some(t0 - 2000);
        mgr.on_tick_at(&provider, &cfg, &sim, t0).await;

        // First rebalance created single-sided NFT #101 strictly ABOVE current_tick (-200311 < lower)
        let pos101 = mgr
            .cached_position
            .clone()
            .expect("single-sided NFT #101 must be active");
        assert_eq!(pos101.token_id, 101);
        assert!(
            sideways_tick < pos101.tick_lower,
            "single-sided mint after drop must place range strictly above sideways_tick"
        );
        assert_eq!(
            mgr.awaiting_initial_range_entry,
            Some(InitialRangeEntryWait {
                token_id: 101,
                pool_id: "weth-usdc-500".to_string(),
                tick_lower: pos101.tick_lower,
                tick_upper: pos101.tick_upper,
                initial_side: InitialRangeSide::BelowRange,
            })
        );
        assert!(mgr.out_of_range_since_unix.is_none());
        let tel_wait = mgr.build_telemetry(&cfg, &sim);
        assert!(tel_wait.position_awaiting_initial_range_entry);
        assert_eq!(tel_wait.position_out_of_range_secs, 0);

        // Stay sideways for 1x rebalance delay (1800s) -> timer must NOT start and 0 burns/mints
        mgr.force_next_sync();
        mgr.on_tick_at(&provider, &cfg, &sim, t0 + 1_900).await;
        assert!(mgr.out_of_range_since_unix.is_none());
        {
            let g = mock_state.lock().unwrap();
            assert_eq!(g.burned_token_ids.len(), 1);
            assert_eq!(g.minted_token_ids.len(), 1);
        }

        // Restart mid-sideways wait and advance well past 2x rebalance delay (> 3600s total)
        let mut restarted = LpLiveManager::initialize(&cfg).unwrap();
        restarted.set_receipt_poll_config(2, Duration::from_millis(10));
        assert!(
            restarted.awaiting_initial_range_entry.is_some(),
            "awaiting_initial_range_entry must survive restart"
        );
        restarted.on_tick_at(&provider, &cfg, &sim, t0 + 4_000).await;
        restarted.force_next_sync();
        restarted.on_tick_at(&provider, &cfg, &sim, t0 + 4_200).await;

        assert!(restarted.out_of_range_since_unix.is_none());
        assert!(restarted.awaiting_initial_range_entry.is_some());
        {
            let g = mock_state.lock().unwrap();
            assert_eq!(g.burned_token_ids, vec![100]);
            assert_eq!(g.minted_token_ids, vec![101]);
        }

        // Price now moves INSIDE [pos101.tick_lower, pos101.tick_upper) -> transitions to normal monitoring
        let in_range_tick = (pos101.tick_lower + pos101.tick_upper) / 2;
        {
            mock_state
                .lock()
                .unwrap()
                .pool_ticks
                .insert(pool_a.pool_address, in_range_tick);
            let ps = sim.pools.get_mut("weth-usdc-500").unwrap();
            ps.current_tick = in_range_tick;
            ps.sqrt_p_raw = tick_to_sqrt_price_raw(in_range_tick);
        }
        restarted.force_next_sync();
        restarted.on_tick_at(&provider, &cfg, &sim, t0 + 5_000).await;
        assert!(
            restarted.awaiting_initial_range_entry.is_none(),
            "entering range must clear awaiting_initial_range_entry"
        );
        let tel_in = restarted.build_telemetry(&cfg, &sim);
        assert!(tel_in.position_in_range);
        assert!(!tel_in.position_awaiting_initial_range_entry);

        // Price now leaves range again (even back to the lower side!) -> starts normal out-of-range timer
        let exit_tick = pos101.tick_lower - 50;
        {
            mock_state
                .lock()
                .unwrap()
                .pool_ticks
                .insert(pool_a.pool_address, exit_tick);
            let ps = sim.pools.get_mut("weth-usdc-500").unwrap();
            ps.current_tick = exit_tick;
            ps.sqrt_p_raw = tick_to_sqrt_price_raw(exit_tick);
        }
        restarted.force_next_sync();
        restarted.on_tick_at(&provider, &cfg, &sim, t0 + 6_000).await;
        assert_eq!(restarted.out_of_range_since_unix, Some(t0 + 6_000));
        assert_eq!(mock_state.lock().unwrap().burned_token_ids, vec![100]);

        // After normal delay (1800s) -> exactly 1 normal rebalance executes (#101 closed, #102 minted)
        restarted.force_next_sync();
        restarted.on_tick_at(&provider, &cfg, &sim, t0 + 7_800).await;
        {
            let g = mock_state.lock().unwrap();
            assert_eq!(g.burned_token_ids, vec![100, 101]);
            assert_eq!(g.minted_token_ids, vec![101, 102]);
        }
        assert_eq!(
            restarted.cached_position.as_ref().map(|p| p.token_id),
            Some(102)
        );

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
