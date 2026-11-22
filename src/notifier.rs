use tracing::{info, warn};

use crate::{
    simulator::{DryRunVerification, SimulationReport},
    state::BotState,
};

/// Prints a structured dry-run liquidation report to stdout logs.
pub fn report_simulation(report: &SimulationReport) {
    let ev = &report.evaluation;

    let verification_label = match &report.verification {
        DryRunVerification::PassedAaveChecksReachedTokenTransfer { .. } => {
            "PASS (Aave checks passed; reached ERC20 transfer)"
        }
        DryRunVerification::Succeeded => "PASS (eth_call succeeded)",
        DryRunVerification::RevertedAaveError { code, description } => {
            return log_aave_rejected(report, code, description);
        }
        DryRunVerification::RevertedOther { raw_reason } => {
            warn!(
                block = report.block_number,
                borrower = %ev.user,
                hf = format!("{:.4}", ev.health_factor),
                pair = format!("{} -> {}", ev.debt_symbol, ev.collateral_symbol),
                debt_cover_usd = format!("{:.2}", ev.debt_to_cover_usd),
                net_profit_usd = format!("{:.4}", ev.net_profit_usd),
                revert = %raw_reason,
                "[DRY-RUN CANDIDATE - UNEXPECTED REVERT]"
            );
            return;
        }
        DryRunVerification::RpcError { message } => {
            warn!(
                block = report.block_number,
                borrower = %ev.user,
                error = %message,
                "[DRY-RUN CANDIDATE - ETH_CALL RPC ERROR]"
            );
            return;
        }
    };

    if ev.is_profitable {
        info!(
            block = report.block_number,
            borrower = %ev.user,
            hf = format!("{:.4}", ev.health_factor),
            collateral = %ev.collateral_symbol,
            debt = %ev.debt_symbol,
            close_factor_pct = format!("{:.0}%", ev.close_factor_pct),
            bonus_bps = ev.liquidation_bonus_bps,
            protocol_fee_bps = ev.liquidation_protocol_fee_bps,
            debt_cover_usd = format!("{:.2}", ev.debt_to_cover_usd),
            gross_bonus_usd = format!("{:.4}", ev.gross_bonus_usd),
            protocol_fee_usd = format!("{:.4}", ev.protocol_fee_usd),
            flashloan_fee_usd = format!("{:.4}", ev.flashloan_fee_usd),
            slippage_usd = format!("{:.4}", ev.slippage_cost_usd),
            gas_cost_usd = format!("{:.4}", ev.gas_cost_usd),
            net_profit_usd = format!("{:.4}", ev.net_profit_usd),
            eth_call = verification_label,
            "[DRY-RUN OPPORTUNITY - PROFITABLE]"
        );
    } else {
        info!(
            block = report.block_number,
            borrower = %ev.user,
            hf = format!("{:.4}", ev.health_factor),
            collateral = %ev.collateral_symbol,
            debt = %ev.debt_symbol,
            debt_cover_usd = format!("{:.2}", ev.debt_to_cover_usd),
            gross_bonus_usd = format!("{:.4}", ev.gross_bonus_usd),
            gas_cost_usd = format!("{:.4}", ev.gas_cost_usd),
            net_profit_usd = format!("{:.4}", ev.net_profit_usd),
            eth_call = verification_label,
            "[DRY-RUN CANDIDATE - UNPROFITABLE]"
        );
    }
}

fn log_aave_rejected(report: &SimulationReport, code: &str, description: &str) {
    let ev = &report.evaluation;
    info!(
        block = report.block_number,
        borrower = %ev.user,
        hf = format!("{:.4}", ev.health_factor),
        collateral = %ev.collateral_symbol,
        debt = %ev.debt_symbol,
        debt_cover_usd = format!("{:.2}", ev.debt_to_cover_usd),
        net_profit_usd = format!("{:.4}", ev.net_profit_usd),
        aave_code = code,
        aave_reason = description,
        "[DRY-RUN SIMULATION - AAVE REJECTED (NOT LIQUIDATABLE)]"
    );
}

/// Logs periodic scanner health metrics for 24/7 monitoring.
pub fn log_heartbeat(state: &BotState) {
    let (unknown, hot, warm, cold) = state.tier_counts();
    let lowest_hf = state
        .lowest_hf()
        .map(|v| format!("{v:.4}"))
        .unwrap_or_else(|| "N/A".to_string());

    info!(
        block = state.latest_block_number,
        base_fee_gwei = format!("{:.4}", state.latest_base_fee_wei as f64 / 1e9),
        eth_usd = format!("{:.2}", state.eth_price_usd),
        tracked = state.borrowers.len(),
        tiers = format!("unknown={unknown},hot={hot},warm={warm},cold={cold}"),
        lowest_hf,
        "Heartbeat"
    );
}
