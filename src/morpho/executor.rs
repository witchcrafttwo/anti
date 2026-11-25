use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy::{
    eips::eip2718::Encodable2718,
    network::{EthereumWallet, NetworkTransactionBuilder, TransactionBuilder},
    primitives::{Address, Bytes, FixedBytes, U256},
    providers::{DynProvider, Provider, ProviderBuilder},
    rpc::types::TransactionRequest,
    signers::local::PrivateKeySigner,
    sol_types::{SolCall, SolError},
};
use anyhow::{anyhow, Context, Result};
use futures_util::future::join_all;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use crate::{
    config::{redact_url, ExecutionMode, MorphoBotConfig},
    contracts::{IMorpho, IMorphoFlashLiquidator, IMulticall3, MarketParams, IERC20},
    graphql::{u256_to_f64, MorphoMarketMeta},
    notify::DiscordNotifier,
    scanner::{NearLiquidationCandidate, SimulatedMorphoLiquidation},
    swap::{build_swap_http_client, fetch_swap_quote, SwapQuote},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionTelemetry {
    pub mode: String,
    pub can_simulate: bool,
    pub can_go_live: bool,
    pub discord_enabled: bool,
    pub liquidator_contract: Option<String>,
    pub executor_address: Option<String>,
    pub executor_native_balance: Option<f64>,
    pub execution_rpc: Option<String>,
    pub execution_rpcs_count: usize,
    pub auto_gas_refill_enabled: bool,
    pub simulations_passed: u64,
    pub simulations_failed: u64,
    pub quote_cache_hits: u64,
    pub live_txs_sent: u64,
    pub live_txs_succeeded: u64,
    pub live_txs_reverted: u64,
    pub gas_refills_succeeded: u64,
    pub realized_profit_usd: f64,
    pub daily_gas_spent_usd: f64,
    pub max_daily_gas_spend_usd: f64,
    pub consecutive_reverts: u32,
    pub circuit_breaker_tripped: bool,
    pub circuit_breaker_reason: Option<String>,
    pub last_tx_hash: Option<String>,
    pub last_dispatch_latency_ms: Option<u64>,
    pub last_status_message: Option<String>,
}

impl ExecutionTelemetry {
    pub fn from_config(config: &MorphoBotConfig, executor_address: Option<Address>) -> Self {
        let can_simulate = config.liquidator_contract.is_some();
        let can_go_live =
            config.liquidator_contract.is_some() && config.executor_private_key.is_some();
        let exec_rpc_label = if config.execution_rpc_urls.is_empty() {
            None
        } else {
            Some(
                config
                    .execution_rpc_urls
                    .iter()
                    .map(|u| redact_url(u))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };
        Self {
            mode: config.execution_mode.label().to_string(),
            can_simulate,
            can_go_live,
            discord_enabled: config.discord_webhook_url.is_some(),
            liquidator_contract: config.liquidator_contract.map(|a| format!("{a:#x}")),
            executor_address: executor_address.map(|a| format!("{a:#x}")),
            executor_native_balance: None,
            execution_rpc: exec_rpc_label,
            execution_rpcs_count: config.execution_rpc_urls.len(),
            auto_gas_refill_enabled: config.auto_gas_refill_enabled,
            simulations_passed: 0,
            simulations_failed: 0,
            quote_cache_hits: 0,
            live_txs_sent: 0,
            live_txs_succeeded: 0,
            live_txs_reverted: 0,
            gas_refills_succeeded: 0,
            realized_profit_usd: 0.0,
            daily_gas_spent_usd: 0.0,
            max_daily_gas_spend_usd: config.max_daily_gas_spend_usd,
            consecutive_reverts: 0,
            circuit_breaker_tripped: false,
            circuit_breaker_reason: None,
            last_tx_hash: None,
            last_dispatch_latency_ms: None,
            last_status_message: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    max_daily_gas_spend_usd: f64,
    max_consecutive_reverts: u32,
    cooldown_secs: u64,
    utc_day: u64,
    pub daily_gas_spent_usd: f64,
    pub consecutive_reverts: u32,
    pub tripped_reason: Option<String>,
    cooldowns: HashMap<String, Instant>,
    sim_fail_strikes: HashMap<String, u32>,
}

impl CircuitBreaker {
    pub fn new(max_daily_gas_spend_usd: f64, max_consecutive_reverts: u32, cooldown_secs: u64) -> Self {
        Self {
            max_daily_gas_spend_usd,
            max_consecutive_reverts,
            cooldown_secs,
            utc_day: current_utc_day(),
            daily_gas_spent_usd: 0.0,
            consecutive_reverts: 0,
            tripped_reason: None,
            cooldowns: HashMap::new(),
            sim_fail_strikes: HashMap::new(),
        }
    }

    pub fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.utc_day {
            self.utc_day = today;
            self.daily_gas_spent_usd = 0.0;
            // Clear daily-cap trip automatically on a new UTC day (keep revert trip manual)
            if self
                .tripped_reason
                .as_deref()
                .is_some_and(|r| r.contains("daily gas"))
            {
                self.tripped_reason = None;
            }
        }
    }

    pub fn check_can_attempt(&mut self, key: &str) -> Result<(), String> {
        self.maybe_rollover_day();
        if let Some(ref reason) = self.tripped_reason {
            return Err(format!("Circuit breaker active: {reason}"));
        }
        if self.daily_gas_spent_usd >= self.max_daily_gas_spend_usd {
            let reason = format!(
                "daily gas limit reached (${:.2} / ${:.2})",
                self.daily_gas_spent_usd, self.max_daily_gas_spend_usd
            );
            self.tripped_reason = Some(reason.clone());
            return Err(reason);
        }
        if let Some(&expires_at) = self.cooldowns.get(key) {
            if Instant::now() < expires_at {
                return Err("position in cooldown".to_string());
            }
        }
        Ok(())
    }

    pub fn mark_attempt(&mut self, key: &str) {
        let now = Instant::now();
        self.cooldowns
            .insert(key.to_string(), now + Duration::from_secs(self.cooldown_secs));
        if self.cooldowns.len() > 512 {
            self.cooldowns.retain(|_, expires_at| *expires_at > now);
        }
    }

    /// Applies escalating per-position cooldown after `eth_call`/quote failure so dead/broken
    /// markets do not waste RPC budget or block other candidates (1m -> 3m -> 10m).
    pub fn mark_sim_failure(&mut self, key: &str) -> u64 {
        let strikes = {
            let entry = self.sim_fail_strikes.entry(key.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        let backoff_secs = match strikes {
            1 => self.cooldown_secs.max(60),
            2 => self.cooldown_secs.max(180),
            _ => self.cooldown_secs.max(600),
        };
        let now = Instant::now();
        self.cooldowns
            .insert(key.to_string(), now + Duration::from_secs(backoff_secs));
        if self.sim_fail_strikes.len() > 512 {
            self.cooldowns.retain(|_, expires_at| *expires_at > now);
            self.sim_fail_strikes
                .retain(|k, _| self.cooldowns.contains_key(k));
        }
        backoff_secs
    }

    pub fn clear_sim_failures(&mut self, key: &str) {
        self.sim_fail_strikes.remove(key);
    }

    pub fn record_tx_outcome(&mut self, succeeded: bool, gas_spent_usd: f64) {
        self.maybe_rollover_day();
        self.daily_gas_spent_usd += gas_spent_usd.max(0.0);
        if succeeded {
            self.consecutive_reverts = 0;
        } else {
            self.consecutive_reverts += 1;
            if self.consecutive_reverts >= self.max_consecutive_reverts {
                self.tripped_reason = Some(format!(
                    "{} consecutive reverts reached (auto-paused for gas protection)",
                    self.consecutive_reverts
                ));
            }
        }
        if self.daily_gas_spent_usd >= self.max_daily_gas_spend_usd && self.tripped_reason.is_none()
        {
            self.tripped_reason = Some(format!(
                "daily gas limit reached (${:.2} / ${:.2})",
                self.daily_gas_spent_usd, self.max_daily_gas_spend_usd
            ));
        }
    }
}

#[derive(Debug, Clone)]
struct CachedSwapQuote {
    quote: SwapQuote,
    amount_in: U256,
    fetched_at: Instant,
}

pub struct MorphoExecutor {
    mode: ExecutionMode,
    liquidator_contract: Option<Address>,
    executor_address: Option<Address>,
    signer: Option<PrivateKeySigner>,
    wallet_provider: Option<DynProvider>,
    broadcast_providers: Vec<(String, DynProvider)>,
    swap_client: Client,
    market_params_cache: HashMap<FixedBytes<32>, MarketParams>,
    swap_quote_cache: HashMap<FixedBytes<32>, CachedSwapQuote>,
    last_quote_prewarm_at: Instant,
    tracked_loan_tokens: HashSet<Address>,
    breaker: CircuitBreaker,
    notifier: DiscordNotifier,
    discord_notify_all: bool,
    pub telemetry: ExecutionTelemetry,
    last_gas_refill_check: Instant,
}

impl MorphoExecutor {
    pub fn initialize(config: &MorphoBotConfig, initial_mode: ExecutionMode) -> Result<Self> {
        let swap_client = build_swap_http_client()?;
        let notifier = DiscordNotifier::new(
            config.discord_webhook_url.clone(),
            config.chain.name(),
            config.chain.explorer_url(),
        )?;
        let mut executor_address = config.executor_address_override;
        let mut signer_opt: Option<PrivateKeySigner> = None;
        let mut wallet_provider: Option<DynProvider> = None;
        let mut broadcast_providers: Vec<(String, DynProvider)> = Vec::new();

        if let Some(ref raw_key) = config.executor_private_key {
            let signer = PrivateKeySigner::from_str(raw_key)
                .context("Invalid EXECUTOR_PRIVATE_KEY format (expected 64-hex private key)")?;
            executor_address = Some(signer.address());

            // Pre-initialize wallet and raw-broadcast providers whenever a private key is present so
            // toggling DRY_RUN -> LIVE from the dashboard works instantaneously without restart.
            // Zero transactions are ever sent unless `self.mode == ExecutionMode::Live`.
            for exec_url_str in &config.execution_rpc_urls {
                let parsed_url: reqwest::Url = exec_url_str.parse().with_context(|| {
                    format!("Invalid EXECUTION_RPC_URL: {}", redact_url(exec_url_str))
                })?;
                if wallet_provider.is_none() {
                    let wallet = EthereumWallet::from(signer.clone());
                    let wp = ProviderBuilder::new()
                        .wallet(wallet)
                        .connect_http(parsed_url.clone());
                    wallet_provider = Some(wp.erased());
                }
                let raw_p = ProviderBuilder::new().connect_http(parsed_url);
                broadcast_providers.push((redact_url(exec_url_str), raw_p.erased()));
            }
            signer_opt = Some(signer);
        }

        let mut telemetry = ExecutionTelemetry::from_config(config, executor_address);
        telemetry.mode = initial_mode.label().to_string();
        telemetry.can_simulate = config.liquidator_contract.is_some();
        telemetry.can_go_live =
            config.liquidator_contract.is_some() && wallet_provider.is_some();
        telemetry.execution_rpcs_count = broadcast_providers.len();

        let breaker = CircuitBreaker::new(
            config.max_daily_gas_spend_usd,
            config.max_consecutive_reverts,
            config.liq_cooldown_secs,
        );

        if initial_mode != ExecutionMode::DryRun || telemetry.can_simulate {
            info!(
                mode = initial_mode.label(),
                chain = config.chain.name(),
                liquidator = ?config.liquidator_contract,
                executor = ?executor_address,
                can_simulate = telemetry.can_simulate,
                can_go_live = telemetry.can_go_live,
                exec_rpcs = ?telemetry.execution_rpc,
                broadcast_endpoints = broadcast_providers.len(),
                min_live_profit_usd = config.min_live_profit_usd,
                max_daily_gas_usd = config.max_daily_gas_spend_usd,
                auto_gas_refill = config.auto_gas_refill_enabled,
                "Initialized Morpho Phase 2 turbo execution engine"
            );
        }

        Ok(Self {
            mode: initial_mode,
            liquidator_contract: config.liquidator_contract,
            executor_address,
            signer: signer_opt,
            wallet_provider,
            broadcast_providers,
            swap_client,
            market_params_cache: HashMap::new(),
            swap_quote_cache: HashMap::new(),
            last_quote_prewarm_at: Instant::now() - Duration::from_secs(30),
            tracked_loan_tokens: HashSet::new(),
            breaker,
            notifier,
            discord_notify_all: config.discord_notify_all,
            telemetry,
            last_gas_refill_check: Instant::now() - Duration::from_secs(120),
        })
    }

    pub async fn send_discord_test(&self, native_symbol: &str) -> Result<(), String> {
        let bal_str = self
            .telemetry
            .executor_native_balance
            .map(|b| format!("{b:.5} {native_symbol}"))
            .unwrap_or_else(|| "未設定 / -".to_string());
        self.notifier
            .send_test(&self.telemetry.mode, &bal_str)
            .await
            .map_err(|e| e.to_string())
    }

    pub fn notify_dry_run_opportunity(&self, opp: &SimulatedMorphoLiquidation) {
        self.notifier.notify_dry_run_opportunity(
            &opp.pair_symbol,
            opp.health_factor,
            opp.net_profit_usd,
            opp.repaid_usd,
        );
    }

    pub fn current_mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Switches execution mode at runtime from the web dashboard with strict prerequisite checks.
    pub fn set_mode(&mut self, new_mode: ExecutionMode) -> Result<(), String> {
        match new_mode {
            ExecutionMode::DryRun => {
                self.mode = ExecutionMode::DryRun;
                self.telemetry.last_status_message =
                    Some("管理画面から DRY_RUN（実取引停止）へ切り替えました".to_string());
                self.sync_breaker_telemetry();
                if self.discord_notify_all {
                    self.notifier.notify_mode_changed("DRY_RUN");
                }
                warn!("Execution mode switched to DRY_RUN via dashboard");
                Ok(())
            }
            ExecutionMode::SimulateContract => {
                if self.liquidator_contract.is_none() {
                    return Err(
                        "LIQUIDATOR_CONTRACT_ADDRESS が未設定です。先にコントラクトをデプロイして .env に記入してください。"
                            .to_string(),
                    );
                }
                self.mode = ExecutionMode::SimulateContract;
                self.telemetry.last_status_message = Some(
                    "管理画面から SIMULATE_CONTRACT（eth_call検証・ガス$0）へ切り替えました"
                        .to_string(),
                );
                self.sync_breaker_telemetry();
                if self.discord_notify_all {
                    self.notifier.notify_mode_changed("SIMULATE_CONTRACT");
                }
                info!("Execution mode switched to SIMULATE_CONTRACT via dashboard");
                Ok(())
            }
            ExecutionMode::Live => {
                if self.liquidator_contract.is_none() {
                    return Err(
                        "LIQUIDATOR_CONTRACT_ADDRESS が未設定です。先にコントラクトをデプロイして .env に記入してください。"
                            .to_string(),
                    );
                }
                if self.wallet_provider.is_none() {
                    return Err(
                        "EXECUTOR_PRIVATE_KEY が未設定です。.env.morpho.<chain> にガス専用ウォレットの秘密鍵を設定して再起動してください。"
                            .to_string(),
                    );
                }
                self.mode = ExecutionMode::Live;
                self.telemetry.last_status_message =
                    Some("管理画面から LIVE（本番フラッシュ清算 ON）へ切り替えました".to_string());
                self.sync_breaker_telemetry();
                if self.discord_notify_all {
                    self.notifier.notify_mode_changed("LIVE");
                }
                warn!("Execution mode switched to LIVE (real transactions ENABLED) via dashboard");
                Ok(())
            }
        }
    }

    pub fn reset_circuit_breaker(&mut self) {
        self.breaker.consecutive_reverts = 0;
        self.breaker.tripped_reason = None;
        self.telemetry.last_status_message =
            Some("サーキットブレーカーを管理画面からリセットしました".to_string());
        self.sync_breaker_telemetry();
        warn!("Circuit breaker manually reset via dashboard");
    }

    /// Resets cumulative profit and simulation/execution counters while preserving daily gas-spend protection.
    pub fn reset_stats(&mut self) {
        self.telemetry.simulations_passed = 0;
        self.telemetry.simulations_failed = 0;
        self.telemetry.quote_cache_hits = 0;
        self.telemetry.live_txs_sent = 0;
        self.telemetry.live_txs_succeeded = 0;
        self.telemetry.live_txs_reverted = 0;
        self.telemetry.gas_refills_succeeded = 0;
        self.telemetry.realized_profit_usd = 0.0;
        self.telemetry.last_tx_hash = None;
        self.telemetry.last_dispatch_latency_ms = None;
        self.telemetry.last_status_message =
            Some("累計利益・履歴を管理画面からリセットしました".to_string());
        info!("Cumulative stats and execution counters reset via dashboard");
    }

    pub fn is_enabled(&self) -> bool {
        self.mode != ExecutionMode::DryRun && self.liquidator_contract.is_some()
    }

    pub async fn refresh_executor_balance(
        &mut self,
        read_provider: &DynProvider,
        config: &MorphoBotConfig,
        base_fee_wei: u128,
        native_price_usd: f64,
    ) {
        let Some(exec_addr) = self.executor_address else {
            return;
        };
        match read_provider.get_balance(exec_addr).await {
            Ok(bal) => {
                let bal_native = u256_to_f64(bal) / 1e18;
                self.telemetry.executor_native_balance = Some(bal_native);
                if self.mode == ExecutionMode::Live
                    && config.auto_gas_refill_enabled
                    && bal_native < config.auto_gas_refill_trigger_native
                    && self.last_gas_refill_check.elapsed() >= Duration::from_secs(60)
                {
                    self.last_gas_refill_check = Instant::now();
                    self.maybe_refill_gas_from_retained_profits(
                        read_provider,
                        config,
                        base_fee_wei,
                        native_price_usd,
                    )
                    .await;
                }
            }
            Err(err) => {
                warn!(error = %err, "Failed to refresh executor native gas balance");
            }
        }
    }

    /// Evaluates profitable live liquidation candidates through `eth_call` simulation against
    /// `MorphoFlashLiquidator`, and in `LIVE` mode submits signed EIP-1559 transactions.
    pub async fn process_opportunities(
        &mut self,
        read_provider: &DynProvider,
        config: &MorphoBotConfig,
        opportunities: &[SimulatedMorphoLiquidation],
        base_fee_wei: u128,
        native_price_usd: f64,
    ) {
        if !self.is_enabled() || opportunities.is_empty() {
            return;
        }
        let Some(liquidator_addr) = self.liquidator_contract else {
            return;
        };

        // Process highest net-profit eligible opportunities first, skipping cooled-down or
        // failing candidates so they never starve valid lower-ranked positions (max 3 attempts).
        let mut sorted = opportunities.to_vec();
        sorted.sort_by(|a, b| b.net_profit_usd.total_cmp(&a.net_profit_usd));

        let mut attempted = 0usize;
        for opp in sorted {
            if attempted >= 3 {
                break;
            }
            if opp.net_profit_usd < config.min_live_profit_usd {
                continue;
            }
            let key = format!("{}|{}", opp.market_id, opp.borrower);
            if let Err(reason) = self.breaker.check_can_attempt(&key) {
                self.sync_breaker_telemetry();
                if self.breaker.tripped_reason.is_some() {
                    warn!(reason = %reason, "Execution halted by circuit breaker");
                    break;
                }
                continue;
            }

            let base_fee_gwei = base_fee_wei as f64 / 1e9;
            if base_fee_gwei + config.priority_fee_gwei > config.max_gas_price_gwei {
                self.telemetry.last_status_message = Some(format!(
                    "ガス上限超過で待機中 ({:.2} > {:.2} Gwei)",
                    base_fee_gwei + config.priority_fee_gwei,
                    config.max_gas_price_gwei
                ));
                break;
            }

            attempted += 1;
            self.breaker.mark_attempt(&key);

            match self
                .attempt_one_liquidation(
                    read_provider,
                    config,
                    liquidator_addr,
                    &opp,
                    base_fee_wei,
                    native_price_usd,
                )
                .await
            {
                Ok(()) => {
                    self.breaker.clear_sim_failures(&key);
                }
                Err(err) => {
                    let backoff_secs = self.breaker.mark_sim_failure(&key);
                    warn!(
                        pair = %opp.pair_symbol,
                        borrower = %opp.borrower,
                        backoff_secs,
                        error = %err,
                        "Phase 2 liquidation attempt did not execute"
                    );
                    self.telemetry.last_status_message = Some(format!(
                        "{} 検証スキップ ({}秒待機): {}",
                        opp.pair_symbol,
                        backoff_secs,
                        summarize_revert_error(&err.to_string())
                    ));
                }
            }
            self.sync_breaker_telemetry();
        }
    }

    /// Pre-warms DEX swap calldata for imminent positions (`1.00 <= HF <= 1.02`) using zero RPC
    /// calls, so hitting `HF < 1.0` dispatches in ~0ms quote latency.
    pub async fn prewarm_near_quotes(
        &mut self,
        config: &MorphoBotConfig,
        near: &[NearLiquidationCandidate],
    ) {
        if !self.is_enabled()
            || near.is_empty()
            || self.last_quote_prewarm_at.elapsed() < Duration::from_secs(4)
        {
            return;
        }
        let Some(liquidator_addr) = self.liquidator_contract else {
            return;
        };
        self.last_quote_prewarm_at = Instant::now();

        let slippage = config.slippage_bps.max(50);
        let mut tasks = Vec::new();
        for cand in near.iter().take(3) {
            let Some(params) = self.market_params_cache.get(&cand.market_id).cloned() else {
                continue;
            };
            let amount_in = (cand.seized_coll_raw * U256::from(9985u64)) / U256::from(10_000u64);
            if amount_in.is_zero() {
                continue;
            }
            let client = self.swap_client.clone();
            let chain = config.chain;
            let routers = config.allowed_routers.clone();
            let market_id = cand.market_id;
            tasks.push(async move {
                let res = fetch_swap_quote(
                    &client,
                    chain,
                    params.collateralToken,
                    params.loanToken,
                    amount_in,
                    liquidator_addr,
                    slippage,
                    &routers,
                )
                .await;
                (market_id, amount_in, res)
            });
        }

        if tasks.is_empty() {
            return;
        }

        let results = join_all(tasks).await;
        let now = Instant::now();
        for (market_id, amount_in, res) in results {
            if let Ok(quote) = res {
                self.swap_quote_cache.insert(
                    market_id,
                    CachedSwapQuote {
                        quote,
                        amount_in,
                        fetched_at: now,
                    },
                );
            }
        }
        self.swap_quote_cache
            .retain(|_, v| v.fetched_at.elapsed() <= Duration::from_secs(15));
    }

    async fn attempt_one_liquidation(
        &mut self,
        read_provider: &DynProvider,
        config: &MorphoBotConfig,
        liquidator_addr: Address,
        opp: &SimulatedMorphoLiquidation,
        base_fee_wei: u128,
        native_price_usd: f64,
    ) -> Result<()> {
        let attempt_started = Instant::now();
        let market_params = self
            .resolve_market_params(read_provider, opp.morpho_address, opp.market_id)
            .await?;
        self.tracked_loan_tokens.insert(market_params.loanToken);

        // Apply a tiny 0.15% haircut to seizedAssets so 1-block rounding never exceeds borrower's debt shares
        let max_seized_assets = (opp.seized_coll_raw * U256::from(9985u64)) / U256::from(10_000u64);
        if max_seized_assets.is_zero() {
            return Err(anyhow!("Calculated seizedAssets is zero"));
        }

        let (seized_assets, quote, cache_hit) = if let Some((cached_amt, cached_quote)) =
            lookup_cached_quote(
                &self.swap_quote_cache,
                opp.market_id,
                max_seized_assets,
                Duration::from_secs(10),
            ) {
            self.telemetry.quote_cache_hits += 1;
            (cached_amt, cached_quote, true)
        } else {
            let fresh = fetch_swap_quote(
                &self.swap_client,
                config.chain,
                market_params.collateralToken,
                market_params.loanToken,
                max_seized_assets,
                liquidator_addr,
                config.slippage_bps.max(50),
                &config.allowed_routers,
            )
            .await
            .context("Failed to fetch DEX swap route")?;
            (max_seized_assets, fresh, false)
        };

        let min_profit_raw = usd_to_token_raw(
            config.min_live_profit_usd,
            opp.loan_price_usd,
            opp.loan_decimals,
        );

        let call_data = IMorphoFlashLiquidator::executeLiquidationCall {
            marketParams: market_params.clone(),
            borrower: opp.borrower,
            seizedAssets: seized_assets,
            repaidShares: U256::ZERO,
            swapRouter: quote.router,
            swapCalldata: quote.calldata.clone(),
            minProfit: min_profit_raw,
        }
        .abi_encode();

        let mut sim_tx = TransactionRequest::default()
            .to(liquidator_addr)
            .input(Bytes::from(call_data.clone()).into());
        if let Some(exec_addr) = self.executor_address {
            sim_tx = sim_tx.from(exec_addr);
        }

        // Mandatory pre-flight full EVM simulation (`eth_call`, 0 gas cost).
        // In LIVE mode, race `eth_call` + `estimate_gas` + `pending nonce` in ONE single parallel RTT!
        let (call_res, est_gas_opt, nonce_opt) = if self.mode == ExecutionMode::Live {
            let exec_addr = self.executor_address;
            let nonce_fut = async move {
                match exec_addr {
                    Some(addr) => read_provider.get_transaction_count(addr).pending().await.ok(),
                    None => None,
                }
            };
            let (c_res, g_res, n_opt) = tokio::join!(
                read_provider.call(sim_tx.clone()),
                read_provider.estimate_gas(sim_tx.clone()),
                nonce_fut
            );
            (c_res, g_res.ok(), n_opt)
        } else {
            (read_provider.call(sim_tx.clone()).await, None, None)
        };

        let raw_ret = match call_res {
            Ok(bytes) => bytes,
            Err(err) => {
                self.telemetry.simulations_failed += 1;
                return Err(anyhow!("eth_call pre-flight reverted: {err}"));
            }
        };

        let decoded = IMorphoFlashLiquidator::executeLiquidationCall::abi_decode_returns(&raw_ret)
            .context("Failed to decode executeLiquidation eth_call return tuple")?;
        let sim_profit_usd =
            token_raw_to_usd(decoded.profit, opp.loan_price_usd, opp.loan_decimals);

        self.telemetry.simulations_passed += 1;
        info!(
            mode = self.mode.label(),
            pair = %opp.pair_symbol,
            borrower = %opp.borrower,
            router = %quote.provider_name,
            cache_hit,
            sim_profit_usd = format!("{sim_profit_usd:.4}"),
            elapsed_ms = attempt_started.elapsed().as_millis() as u64,
            "[PHASE 2 CONTRACT ETH_CALL SIMULATION PASSED]"
        );

        if self.mode == ExecutionMode::SimulateContract {
            let elapsed_ms = attempt_started.elapsed().as_millis() as u64;
            self.telemetry.last_dispatch_latency_ms = Some(elapsed_ms);
            self.telemetry.last_status_message = Some(format!(
                "[eth_call 検証合格] {} 予想純利益 ${:.3} (via {}, {}ms)",
                opp.pair_symbol, sim_profit_usd, quote.provider_name, elapsed_ms
            ));
            if self.discord_notify_all {
                self.notifier.notify_sim_passed(
                    &opp.pair_symbol,
                    sim_profit_usd,
                    &quote.provider_name,
                    elapsed_ms,
                );
            }
            return Ok(());
        }

        // LIVE MODE: verify net profit covers estimated gas, then sign once & broadcast to all endpoints
        let Some(ref wallet_provider) = self.wallet_provider else {
            return Err(anyhow!("Wallet provider not initialized for LIVE mode"));
        };

        let est_gas = est_gas_opt.unwrap_or(config.estimated_gas);
        let gas_limit = ((est_gas as f64) * 1.25).ceil() as u64;
        let priority_wei = (config.priority_fee_gwei.max(0.001) * 1e9) as u128;
        let max_cap_wei = (config.max_gas_price_gwei * 1e9) as u128;
        let max_fee_wei = (base_fee_wei.saturating_mul(2).saturating_add(priority_wei))
            .min(max_cap_wei)
            .max(priority_wei);

        let est_gas_usd = ((gas_limit as f64) * (base_fee_wei + priority_wei) as f64 / 1e18)
            * native_price_usd;
        if sim_profit_usd <= est_gas_usd + config.min_live_profit_usd {
            self.telemetry.last_status_message = Some(format!(
                "{} ガス控除後の純利益不足 (利益 ${:.3} <= ガス ${:.3} + 閾値)",
                opp.pair_symbol, sim_profit_usd, est_gas_usd
            ));
            return Ok(());
        }

        let live_tx = TransactionRequest::default()
            .to(liquidator_addr)
            .input(Bytes::from(call_data).into())
            .with_chain_id(config.chain.chain_id())
            .gas_limit(gas_limit)
            .max_priority_fee_per_gas(priority_wei)
            .max_fee_per_gas(max_fee_wei);

        self.telemetry.live_txs_sent += 1;

        let pending = if let (Some(signer), Some(nonce)) =
            (self.signer.as_ref(), nonce_opt)
        {
            if self.broadcast_providers.len() > 1 {
                let signed_tx = live_tx.clone().with_nonce(nonce);
                let wallet = EthereumWallet::from(signer.clone());
                match signed_tx.build(&wallet).await {
                    Ok(envelope) => {
                        let raw_bytes = envelope.encoded_2718();
                        let bcast_futs = self.broadcast_providers.iter().map(|(lbl, p)| {
                            let bytes = raw_bytes.clone();
                            let provider = p.clone();
                            let label = lbl.clone();
                            async move {
                                let r = provider.send_raw_transaction(&bytes).await;
                                (label, r)
                            }
                        });
                        let results = join_all(bcast_futs).await;
                        let mut winner = None;
                        let mut ok_count = 0usize;
                        let mut first_err = None;
                        for (lbl, res) in results {
                            match res {
                                Ok(p) => {
                                    ok_count += 1;
                                    if winner.is_none() {
                                        winner = Some(p);
                                    }
                                }
                                Err(e) => {
                                    debug!(rpc = %lbl, error = %e, "Parallel execution RPC broadcast returned non-OK");
                                    if first_err.is_none() {
                                        first_err = Some(e);
                                    }
                                }
                            }
                        }
                        match winner {
                            Some(p) => {
                                info!(
                                    endpoints_ok = ok_count,
                                    endpoints_total = self.broadcast_providers.len(),
                                    cache_hit,
                                    "Multi-RPC raw liquidation TX broadcast completed"
                                );
                                p
                            }
                            None => {
                                return Err(anyhow!(
                                    "All {} execution RPC broadcasts failed: {:?}",
                                    self.broadcast_providers.len(),
                                    first_err
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Local raw TX build failed; falling back to single send_transaction");
                        wallet_provider
                            .send_transaction(live_tx)
                            .await
                            .context("Failed to broadcast signed liquidation transaction")?
                    }
                }
            } else {
                wallet_provider
                    .send_transaction(live_tx.with_nonce(nonce))
                    .await
                    .context("Failed to broadcast signed liquidation transaction")?
            }
        } else {
            wallet_provider
                .send_transaction(live_tx)
                .await
                .context("Failed to broadcast signed liquidation transaction")?
        };

        let dispatch_ms = attempt_started.elapsed().as_millis() as u64;
        self.telemetry.last_dispatch_latency_ms = Some(dispatch_ms);
        let tx_hash = *pending.tx_hash();
        self.telemetry.last_tx_hash = Some(format!("{tx_hash:#x}"));

        info!(
            tx_hash = %tx_hash,
            pair = %opp.pair_symbol,
            borrower = %opp.borrower,
            sim_profit_usd = format!("{sim_profit_usd:.4}"),
            gas_limit,
            dispatch_ms,
            cache_hit,
            "[PHASE 2 LIVE TX BROADCASTED]"
        );

        match tokio::time::timeout(Duration::from_secs(45), pending.get_receipt()).await {
            Ok(Ok(receipt)) => {
                let gas_used = receipt.gas_used;
                let eff_price = receipt.effective_gas_price;
                let actual_gas_usd =
                    ((gas_used as f64) * (eff_price as f64) / 1e18) * native_price_usd;

                if receipt.status() {
                    self.telemetry.live_txs_succeeded += 1;
                    let net_realized = (sim_profit_usd - actual_gas_usd).max(0.0);
                    self.telemetry.realized_profit_usd += net_realized;
                    self.breaker.record_tx_outcome(true, actual_gas_usd);
                    self.telemetry.last_status_message = Some(format!(
                        "[本番清算成功] {} 純利益 +${:.3} (ガス ${:.4})",
                        opp.pair_symbol, net_realized, actual_gas_usd
                    ));
                    self.notifier.notify_live_success(
                        &opp.pair_symbol,
                        net_realized,
                        actual_gas_usd,
                        self.telemetry.realized_profit_usd,
                        dispatch_ms,
                        cache_hit,
                        &format!("{tx_hash:#x}"),
                    );
                    info!(
                        tx_hash = %tx_hash,
                        pair = %opp.pair_symbol,
                        gas_used,
                        actual_gas_usd = format!("{actual_gas_usd:.4}"),
                        net_realized_usd = format!("{net_realized:.4}"),
                        "[PHASE 2 LIVE LIQUIDATION SUCCEEDED]"
                    );
                } else {
                    self.telemetry.live_txs_reverted += 1;
                    self.breaker.record_tx_outcome(false, actual_gas_usd);
                    self.telemetry.last_status_message = Some(format!(
                        "[TXリバート] {} (他Bot先着等 / 消費ガス ${:.4})",
                        opp.pair_symbol, actual_gas_usd
                    ));
                    if self.discord_notify_all {
                        self.notifier.notify_live_revert(
                            &opp.pair_symbol,
                            actual_gas_usd,
                            self.breaker.consecutive_reverts,
                            &format!("{tx_hash:#x}"),
                        );
                    }
                    if let Some(ref reason) = self.breaker.tripped_reason {
                        self.notifier.notify_circuit_breaker(
                            reason,
                            self.breaker.daily_gas_spent_usd,
                            config.max_daily_gas_spend_usd,
                        );
                    }
                    warn!(
                        tx_hash = %tx_hash,
                        pair = %opp.pair_symbol,
                        gas_used,
                        actual_gas_usd = format!("{actual_gas_usd:.4}"),
                        consecutive_reverts = self.breaker.consecutive_reverts,
                        "[PHASE 2 LIVE LIQUIDATION REVERTED ON-CHAIN]"
                    );
                }
            }
            Ok(Err(err)) => {
                error!(tx_hash = %tx_hash, error = %err, "Failed while waiting for liquidation receipt");
            }
            Err(_) => {
                warn!(
                    tx_hash = %tx_hash,
                    "Liquidation TX receipt wait timed out after 45s (may be dropped by private RPC with 0 gas loss)"
                );
            }
        }

        Ok(())
    }

    /// Automatically swaps retained ERC20 profit inside `MorphoFlashLiquidator` into native gas
    /// for `executor` whenever executor's native balance falls below `auto_gas_refill_trigger_native`.
    async fn maybe_refill_gas_from_retained_profits(
        &mut self,
        read_provider: &DynProvider,
        config: &MorphoBotConfig,
        base_fee_wei: u128,
        native_price_usd: f64,
    ) {
        let Some(liquidator_addr) = self.liquidator_contract else {
            return;
        };
        let Some(ref wallet_provider) = self.wallet_provider else {
            return;
        };
        let Some(wrapped_native) = config.chain.wrapped_native_address() else {
            return;
        };
        if self.breaker.tripped_reason.is_some() {
            return;
        }

        // Check wrapped_native first, then any tracked loan tokens held in the liquidator contract
        let mut candidates = vec![wrapped_native];
        for &tok in &self.tracked_loan_tokens {
            if tok != wrapped_native {
                candidates.push(tok);
            }
        }

        for token in candidates {
            let bal = match IERC20::new(token, read_provider)
                .balanceOf(liquidator_addr)
                .call()
                .await
            {
                Ok(b) if !b.is_zero() => b,
                _ => continue,
            };

            let (router, calldata, min_native_out) = if token == wrapped_native {
                (Address::ZERO, Bytes::new(), bal)
            } else {
                match fetch_swap_quote(
                    &self.swap_client,
                    config.chain,
                    token,
                    wrapped_native,
                    bal,
                    liquidator_addr,
                    100, // 1% slippage tolerance for gas refill swap
                    &config.allowed_routers,
                )
                .await
                {
                    Ok(q) if !q.expected_amount_out.is_zero() => {
                        let min_out = (q.expected_amount_out * U256::from(98u64)) / U256::from(100u64);
                        (q.router, q.calldata, min_out)
                    }
                    _ => continue,
                }
            };

            // Require refill output to be at least 0.0005 native (avoid wasting gas on tiny dust)
            let dust_floor = U256::from(500_000_000_000_000u64);
            if min_native_out < dust_floor {
                continue;
            }

            let call_data = IMorphoFlashLiquidator::refillGasFromTokenCall {
                token,
                amountIn: bal,
                swapRouter: router,
                swapCalldata: calldata,
                minNativeOut: min_native_out,
            }
            .abi_encode();

            let mut sim_tx = TransactionRequest::default()
                .to(liquidator_addr)
                .input(Bytes::from(call_data.clone()).into());
            if let Some(exec_addr) = self.executor_address {
                sim_tx = sim_tx.from(exec_addr);
            }

            if read_provider.call(sim_tx.clone()).await.is_err() {
                continue;
            }

            let est_gas = read_provider.estimate_gas(sim_tx).await.unwrap_or(280_000);
            let gas_limit = ((est_gas as f64) * 1.25).ceil() as u64;
            let priority_wei = (config.priority_fee_gwei.max(0.001) * 1e9) as u128;
            let max_cap_wei = (config.max_gas_price_gwei * 1e9) as u128;
            let max_fee_wei = (base_fee_wei.saturating_mul(2).saturating_add(priority_wei))
                .min(max_cap_wei)
                .max(priority_wei);

            let tx = TransactionRequest::default()
                .to(liquidator_addr)
                .input(Bytes::from(call_data).into())
                .gas_limit(gas_limit)
                .max_priority_fee_per_gas(priority_wei)
                .max_fee_per_gas(max_fee_wei);

            if let Ok(pending) = wallet_provider.send_transaction(tx).await {
                if let Ok(Ok(receipt)) =
                    tokio::time::timeout(Duration::from_secs(45), pending.get_receipt()).await
                {
                    let gas_usd = ((receipt.gas_used as f64)
                        * (receipt.effective_gas_price as f64)
                        / 1e18)
                        * native_price_usd;
                    if receipt.status() {
                        self.telemetry.gas_refills_succeeded += 1;
                        let tx_hex = format!("{:#x}", receipt.transaction_hash);
                        self.telemetry.last_status_message = Some(format!(
                            "[ガス自動補充完了] 利益トークンからガス代を補充しました (TX: {tx_hex})"
                        ));
                        if self.discord_notify_all {
                            self.notifier.notify_gas_refill(token, &tx_hex);
                        }
                        info!(
                            tx = %receipt.transaction_hash,
                            token = %token,
                            "Automatically refilled executor native gas from retained liquidation profit"
                        );
                    }
                    self.breaker.record_tx_outcome(receipt.status(), gas_usd);
                    self.sync_breaker_telemetry();
                    break;
                }
            }
        }
    }

    /// Pre-warms `MarketParams` cache for all active markets in batched parallel `Multicall3` calls
    /// so live liquidation dispatch pays zero extra RPC latency when HF drops below 1.0.
    pub async fn prewarm_market_params(
        &mut self,
        read_provider: &DynProvider,
        config: &MorphoBotConfig,
        markets: &HashMap<FixedBytes<32>, MorphoMarketMeta>,
    ) -> usize {
        let missing: Vec<(FixedBytes<32>, Address)> = markets
            .iter()
            .filter(|(id, _)| !self.market_params_cache.contains_key(*id))
            .map(|(id, meta)| (*id, meta.morpho_address))
            .collect();

        if missing.is_empty() {
            return 0;
        }

        let calls: Vec<IMulticall3::Call3> = missing
            .iter()
            .map(|&(id, morpho_addr)| IMulticall3::Call3 {
                target: morpho_addr,
                allowFailure: true,
                callData: Bytes::from(IMorpho::idToMarketParamsCall { id }.abi_encode()),
            })
            .collect();

        let mc_addr = config.chain.multicall3_address();
        let chunk_futs = calls.chunks(120).map(|chunk| {
            let multicall = IMulticall3::new(mc_addr, read_provider);
            let batch = chunk.to_vec();
            async move { multicall.aggregate3(batch).call().await }
        });

        let Ok(chunk_results) = futures_util::future::try_join_all(chunk_futs).await else {
            warn!(
                chain = config.chain.name(),
                missing = missing.len(),
                "MarketParams pre-warm Multicall3 failed (will fall back to lazy lookup)"
            );
            return 0;
        };

        let mut cached = 0usize;
        for ((id, _), res) in missing
            .iter()
            .zip(chunk_results.into_iter().flat_map(|r| r.into_iter()))
        {
            if !res.success {
                continue;
            }
            if let Ok(ret) = IMorpho::idToMarketParamsCall::abi_decode_returns(&res.returnData) {
                let params = MarketParams {
                    loanToken: ret.loanToken,
                    collateralToken: ret.collateralToken,
                    oracle: ret.oracle,
                    irm: ret.irm,
                    lltv: ret.lltv,
                };
                self.tracked_loan_tokens.insert(params.loanToken);
                self.market_params_cache.insert(*id, params);
                cached += 1;
            }
        }

        if cached > 0 {
            debug!(
                chain = config.chain.name(),
                newly_cached = cached,
                total_cached = self.market_params_cache.len(),
                "Pre-warmed Morpho MarketParams cache"
            );
        }
        cached
    }

    async fn resolve_market_params(
        &mut self,
        read_provider: &DynProvider,
        morpho_address: Address,
        market_id: FixedBytes<32>,
    ) -> Result<MarketParams> {
        if let Some(cached) = self.market_params_cache.get(&market_id) {
            return Ok(cached.clone());
        }
        let morpho = IMorpho::new(morpho_address, read_provider);
        let ret = morpho
            .idToMarketParams(market_id)
            .call()
            .await
            .context("IMorpho.idToMarketParams on-chain lookup failed")?;
        let params = MarketParams {
            loanToken: ret.loanToken,
            collateralToken: ret.collateralToken,
            oracle: ret.oracle,
            irm: ret.irm,
            lltv: ret.lltv,
        };
        self.market_params_cache.insert(market_id, params.clone());
        Ok(params)
    }

    fn sync_breaker_telemetry(&mut self) {
        self.telemetry.daily_gas_spent_usd = self.breaker.daily_gas_spent_usd;
        self.telemetry.consecutive_reverts = self.breaker.consecutive_reverts;
        self.telemetry.circuit_breaker_tripped = self.breaker.tripped_reason.is_some();
        self.telemetry.circuit_breaker_reason = self.breaker.tripped_reason.clone();
        if self.telemetry.circuit_breaker_tripped {
            self.telemetry.mode = "CIRCUIT_BREAKER".to_string();
        } else {
            self.telemetry.mode = self.mode.label().to_string();
        }
    }
}

fn lookup_cached_quote(
    cache: &HashMap<FixedBytes<32>, CachedSwapQuote>,
    market_id: FixedBytes<32>,
    max_seizable: U256,
    ttl: Duration,
) -> Option<(U256, SwapQuote)> {
    let entry = cache.get(&market_id)?;
    if entry.fetched_at.elapsed() > ttl || entry.amount_in.is_zero() {
        return None;
    }
    if entry.amount_in <= max_seizable
        && entry.amount_in * U256::from(1000u64) >= max_seizable * U256::from(970u64)
    {
        Some((entry.amount_in, entry.quote.clone()))
    } else {
        None
    }
}

fn usd_to_token_raw(usd: f64, token_price_usd: f64, decimals: u8) -> U256 {
    if usd <= 0.0 || token_price_usd <= 0.0 || !usd.is_finite() || !token_price_usd.is_finite() {
        return U256::ZERO;
    }
    let tokens = usd / token_price_usd;
    let raw_f64 = (tokens * 10f64.powi(decimals as i32)).ceil();
    if raw_f64 <= 0.0 || !raw_f64.is_finite() {
        return U256::ZERO;
    }
    if raw_f64 >= u128::MAX as f64 {
        return U256::from(u128::MAX);
    }
    U256::from(raw_f64 as u128)
}

fn token_raw_to_usd(raw: U256, token_price_usd: f64, decimals: u8) -> f64 {
    if token_price_usd <= 0.0 {
        return 0.0;
    }
    (u256_to_f64(raw) / 10f64.powi(decimals as i32)) * token_price_usd
}

fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

fn selector_hex(sel: [u8; 4]) -> String {
    format!("0x{:02x}{:02x}{:02x}{:02x}", sel[0], sel[1], sel[2], sel[3])
}

fn summarize_revert_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains(&selector_hex(IMorphoFlashLiquidator::InsufficientProfit::SELECTOR))
        || lower.contains("insufficientprofit")
    {
        return "利益不足リバート (DEX実売赤字)".to_string();
    }
    if lower.contains(&selector_hex(IMorphoFlashLiquidator::OnlyExecutor::SELECTOR))
        || lower.contains("onlyexecutor")
    {
        return "権限エラー (EXECUTOR_ADDRESS未設定)".to_string();
    }
    if lower.contains(&selector_hex(IMorphoFlashLiquidator::RouterNotAllowed::SELECTOR))
        || lower.contains("routernotallowed")
    {
        return "未許可ルーター拒否".to_string();
    }
    if lower.contains(&selector_hex(IMorphoFlashLiquidator::SwapFailed::SELECTOR))
        || lower.contains("swapfailed")
    {
        return "DEXスワップ失敗 (流動性/スリッページ不足)".to_string();
    }
    if lower.contains("failed to fetch dex swap route") {
        return "DEX経路なし (流動性不足)".to_string();
    }
    if lower.contains("position is healthy") {
        return "既に健康/清算済 (競合負け)".to_string();
    }
    truncate_msg(raw, 95)
}

fn truncate_msg(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circuit_breaker_enforces_cooldown_daily_gas_and_consecutive_reverts() {
        let mut cb = CircuitBreaker::new(5.0, 3, 30);
        assert!(cb.check_can_attempt("mkt|user").is_ok());

        cb.mark_attempt("mkt|user");
        assert!(cb.check_can_attempt("mkt|user").is_err());
        assert!(cb.check_can_attempt("mkt|other").is_ok());

        cb.record_tx_outcome(false, 1.0);
        cb.record_tx_outcome(false, 1.0);
        assert!(cb.tripped_reason.is_none());

        // 3rd consecutive revert trips breaker
        cb.record_tx_outcome(false, 1.0);
        assert!(cb.tripped_reason.is_some());
        assert!(cb.check_can_attempt("mkt|third").is_err());

        // Daily gas limit test
        let mut cb2 = CircuitBreaker::new(2.0, 5, 10);
        cb2.record_tx_outcome(true, 2.5);
        assert!(cb2.tripped_reason.is_some());
        assert!(cb2.check_can_attempt("any").is_err());
    }

    #[test]
    fn circuit_breaker_applies_exponential_backoff_on_sim_failures() {
        let mut cb = CircuitBreaker::new(5.0, 3, 30);
        let key = "0xmarket|0xborrower";

        assert!(cb.check_can_attempt(key).is_ok());
        assert_eq!(cb.mark_sim_failure(key), 60);
        assert!(cb.check_can_attempt(key).is_err());

        assert_eq!(cb.mark_sim_failure(key), 180);
        assert_eq!(cb.mark_sim_failure(key), 600);
        assert_eq!(cb.mark_sim_failure(key), 600);

        cb.clear_sim_failures(key);
        assert_eq!(cb.mark_sim_failure(key), 60);
    }

    #[test]
    fn converts_usd_to_token_raw_and_back_for_6_and_18_decimals() {
        // $1.50 USDC (6 decimals, $1.00) -> 1_500_000
        let usdc_raw = usd_to_token_raw(1.50, 1.0, 6);
        assert_eq!(usdc_raw, U256::from(1_500_000u64));
        assert!((token_raw_to_usd(usdc_raw, 1.0, 6) - 1.50).abs() < 1e-6);

        // $25.00 WETH (18 decimals, $2500.00) -> 0.01 ETH = 1e16 wei
        let eth_raw = usd_to_token_raw(25.0, 2_500.0, 18);
        assert_eq!(eth_raw, U256::from(10_000_000_000_000_000u64));
        assert!((token_raw_to_usd(eth_raw, 2_500.0, 18) - 25.0).abs() < 1e-6);
    }

    #[test]
    fn runtime_mode_switching_enforces_prerequisites() {
        use crate::config::{LogFormat, MorphoChainPreset};
        use alloy::primitives::address;
        use std::path::PathBuf;

        let base_cfg = MorphoBotConfig {
            chain: MorphoChainPreset::Base,
            rpc_wss_urls: Vec::new(),
            rpc_http_urls: vec!["https://base-rpc.publicnode.com".to_string()],
            graphql_url: "https://blue-api.morpho.org/graphql".to_string(),
            graphql_refresh_secs: 30,
            seed_hf_min: 0.8,
            seed_hf_max: 1.12,
            max_seed_fetch: 2000,
            max_scan_positions: 350,
            scan_interval_ms: 2000,
            hot_scan_interval_ms: 400,
            hot_scan_limit: 25,
            min_debt_usd: 10.0,
            min_profit_usd: 0.3,
            slippage_bps: 40,
            estimated_gas: 350_000,
            priority_fee_gwei: 0.01,
            gas_buffer_bps: 1500,
            max_zombie_blocks: 30,
            stale_block_timeout_secs: 60,
            history_path: PathBuf::from("data/morpho/test.json"),
            dashboard_bind: "0.0.0.0:18080".to_string(),
            log_format: LogFormat::Pretty,
            execution_mode: ExecutionMode::DryRun,
            liquidator_contract: None,
            executor_private_key: None,
            executor_address_override: None,
            execution_rpc_urls: vec!["https://base-rpc.publicnode.com".to_string()],
            allowed_routers: Vec::new(),
            min_live_profit_usd: 0.5,
            max_gas_price_gwei: 20.0,
            max_daily_gas_spend_usd: 5.0,
            max_consecutive_reverts: 3,
            liq_cooldown_secs: 30,
            auto_gas_refill_enabled: true,
            auto_gas_refill_trigger_native: 0.005,
            discord_webhook_url: None,
            discord_notify_dry_run: false,
            discord_notify_all: false,
        };

        // 1. Missing contract & key -> cannot simulate or go live
        let mut exec_empty = MorphoExecutor::initialize(&base_cfg, ExecutionMode::DryRun).unwrap();
        assert!(!exec_empty.telemetry.can_simulate);
        assert!(!exec_empty.telemetry.can_go_live);
        assert!(exec_empty.set_mode(ExecutionMode::SimulateContract).is_err());
        assert!(exec_empty.set_mode(ExecutionMode::Live).is_err());
        assert_eq!(exec_empty.current_mode(), ExecutionMode::DryRun);

        // 2. Contract set without private key -> can simulate, cannot go live
        let mut sim_cfg = base_cfg.clone();
        sim_cfg.liquidator_contract = Some(address!("1111111111111111111111111111111111111111"));
        let mut exec_sim = MorphoExecutor::initialize(&sim_cfg, ExecutionMode::DryRun).unwrap();
        assert!(exec_sim.telemetry.can_simulate);
        assert!(!exec_sim.telemetry.can_go_live);
        assert!(exec_sim.set_mode(ExecutionMode::SimulateContract).is_ok());
        assert_eq!(exec_sim.telemetry.mode, "SIMULATE_CONTRACT");
        assert!(exec_sim.set_mode(ExecutionMode::Live).is_err());

        // 3. Contract + private key -> can start DRY_RUN and toggle LIVE <-> DRY_RUN + reset breaker
        let mut live_cfg = sim_cfg;
        live_cfg.executor_private_key = Some(
            "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        );
        let mut exec_ready = MorphoExecutor::initialize(&live_cfg, ExecutionMode::DryRun).unwrap();
        assert!(exec_ready.telemetry.can_simulate);
        assert!(exec_ready.telemetry.can_go_live);
        assert!(exec_ready.executor_address.is_some());
        assert!(exec_ready.set_mode(ExecutionMode::Live).is_ok());
        assert_eq!(exec_ready.current_mode(), ExecutionMode::Live);
        assert_eq!(exec_ready.telemetry.mode, "LIVE");

        exec_ready.breaker.record_tx_outcome(false, 1.0);
        exec_ready.breaker.record_tx_outcome(false, 1.0);
        exec_ready.breaker.record_tx_outcome(false, 1.0);
        exec_ready.sync_breaker_telemetry();
        assert!(exec_ready.telemetry.circuit_breaker_tripped);
        assert_eq!(exec_ready.telemetry.mode, "CIRCUIT_BREAKER");

        exec_ready.reset_circuit_breaker();
        assert!(!exec_ready.telemetry.circuit_breaker_tripped);
        assert_eq!(exec_ready.telemetry.mode, "LIVE");

        exec_ready.telemetry.simulations_passed = 4;
        exec_ready.telemetry.realized_profit_usd = 42.5;
        exec_ready.reset_stats();
        assert_eq!(exec_ready.telemetry.simulations_passed, 0);
        assert_eq!(exec_ready.telemetry.realized_profit_usd, 0.0);
        assert!((exec_ready.breaker.daily_gas_spent_usd - 3.0).abs() < 1e-9);

        assert!(exec_ready.set_mode(ExecutionMode::DryRun).is_ok());
        assert_eq!(exec_ready.telemetry.mode, "DRY_RUN");
    }

    #[test]
    fn cached_quote_matches_exact_wei_within_tolerance_and_expires() {
        use alloy::primitives::address;

        let mut cache = HashMap::new();
        let mkt = FixedBytes::from([0x77; 32]);
        let amt = U256::from(9_800u64);
        cache.insert(
            mkt,
            CachedSwapQuote {
                quote: SwapQuote {
                    provider_name: "kyberswap".to_string(),
                    router: address!("6131B5fae19EA4f9D964eAc0408E4408b66337b5"),
                    calldata: Bytes::from_static(&[0xaa, 0xbb]),
                    expected_amount_out: U256::from(5_000u64),
                },
                amount_in: amt,
                fetched_at: Instant::now(),
            },
        );

        // Within 3% below max_seizable -> cache HIT returning exact cached amount_in
        let hit = lookup_cached_quote(&cache, mkt, U256::from(10_000u64), Duration::from_secs(10));
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().0, amt);

        // Cached amount exceeds max_seizable -> MISS (must not fail seizing more than available)
        assert!(
            lookup_cached_quote(&cache, mkt, U256::from(9_700u64), Duration::from_secs(10))
                .is_none()
        );

        // Too much below max_seizable (>3%) -> MISS (refetch full profit)
        assert!(
            lookup_cached_quote(&cache, mkt, U256::from(11_000u64), Duration::from_secs(10))
                .is_none()
        );

        // Expired TTL -> MISS
        cache.get_mut(&mkt).unwrap().fetched_at = Instant::now() - Duration::from_secs(20);
        assert!(
            lookup_cached_quote(&cache, mkt, U256::from(10_000u64), Duration::from_secs(10))
                .is_none()
        );
    }

    #[test]
    fn decodes_liquidator_custom_revert_selectors() {
        let only_exec = selector_hex(IMorphoFlashLiquidator::OnlyExecutor::SELECTOR);
        let insuff = selector_hex(IMorphoFlashLiquidator::InsufficientProfit::SELECTOR);
        let swap_fail = selector_hex(IMorphoFlashLiquidator::SwapFailed::SELECTOR);

        assert!(summarize_revert_error(&format!("execution reverted: custom error {only_exec}"))
            .contains("EXECUTOR_ADDRESS"));
        assert!(summarize_revert_error(&format!("server returned error 3: data: {insuff}0000"))
            .contains("利益不足リバート"));
        assert!(summarize_revert_error(&format!("execution reverted: {swap_fail}"))
            .contains("スワップ失敗"));
        assert!(summarize_revert_error("Failed to fetch DEX swap route: timeout")
            .contains("DEX経路なし"));
    }
}
