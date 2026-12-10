use std::collections::{HashMap, VecDeque};

use super::*;
use crate::{
    client::{HlAssetMarket, HlCandle},
    config::{HlStrategyMode, MN_UNIVERSE_COINS, MONITORED_HL_COINS},
};


#[test]
fn mm_inventory_skew_shifts_quotes_to_unwind_position() {
    let spec = mm_preset_spec("mm_std");
    // Flat inventory => symmetric around mid
    let flat = compute_mm_quote(spec, 100.0, 0.0, 150.0, 0.002, 0.0);
    let flat_bid = flat.bid_px.unwrap();
    let flat_ask = flat.ask_px.unwrap();
    assert!((100.0 - flat_bid - (flat_ask - 100.0)).abs() < 1e-6);

    // Long inventory (q = +0.5) => lowers both bid & ask so ask gets closer to mid to take profit
    let long = compute_mm_quote(spec, 100.0, 0.75, 150.0, 0.002, 0.0);
    assert!(long.bid_px.unwrap() < flat_bid);
    assert!(long.ask_px.unwrap() < flat_ask);
    assert!(long.ask_px.unwrap() > 100.0);

    // Hard 85% long cap => stops bidding, keeps asking
    let capped = compute_mm_quote(spec, 100.0, 1.30, 150.0, 0.002, 0.0);
    assert!(capped.bid_px.is_none());
    assert!(capped.ask_px.is_some());
}

#[test]
fn mm_defensive_pauses_knife_catching_on_sharp_drop() {
    let spec = mm_preset_spec("mm_defensive");
    // Sharp -0.8% drop while flat => pauses buy side, keeps sell side
    let q = compute_mm_quote(spec, 100.0, 0.0, 150.0, 0.003, -0.008);
    assert!(q.bid_px.is_none());
    assert!(q.paused_buy);
    assert!(q.ask_px.is_some());

    // Same drop while already short => allows buy side so we can take profit on short!
    let q_short = compute_mm_quote(spec, 100.0, -0.4, 150.0, 0.003, -0.008);
    assert!(q_short.bid_px.is_some());
    assert!(!q_short.paused_buy);
}

#[test]
fn mm_requote_deadband_suppresses_tiny_jitter() {
    assert!(!needs_requote(Some(100.0), Some(100.05), 12.0)); // 5 bps < 12 bps
    assert!(needs_requote(Some(100.0), Some(100.15), 12.0)); // 15 bps >= 12 bps
    assert!(needs_requote(None, Some(100.0), 12.0));
    assert!(!needs_requote(None, None, 12.0));
}

#[test]
fn mn_plan_ranks_momentum_and_enforces_dollar_neutral_floor() {
    let mut candles_by_coin = HashMap::new();
    let mut fr_map = HashMap::new();
    for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
        // Give each coin a distinct steady drift so ranking is deterministic
        let drift = (idx as f64 - 5.5) * 0.0008;
        let mut px = 100.0;
        let mut vec = Vec::with_capacity(360);
        for step in 0..360 {
            // Tiny deterministic oscillation so vol_48h > 0
            let osc = if step % 2 == 0 { 0.004 } else { -0.004 };
            px *= 1.0 + drift + osc;
            vec.push(HlCandle {
                open_time_ms: 0,
                high: px * 1.005,
                low: px * 0.995,
                close: px,
            });
        }
        candles_by_coin.insert(coin.to_string(), vec);
        fr_map.insert(coin.to_string(), 10.0);
    }

    // $60 gross => 2L / 2S, each >= $10.50, total long == total short == $30
    let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 60.0, 2).unwrap();
    assert_eq!(plan.top_k, 2);
    assert_eq!(plan.longs.len(), 2);
    assert_eq!(plan.shorts.len(), 2);
    assert_eq!(plan.longs[0].coin, "NEAR"); // highest idx drift
    assert_eq!(plan.shorts[0].coin, "BTC"); // lowest idx drift
    let sum_l: f64 = plan.longs.iter().map(|a| a.target_notional_usd).sum();
    let sum_s: f64 = plan.shorts.iter().map(|a| a.target_notional_usd).sum();
    assert!((sum_l - 30.0).abs() < 1e-6);
    assert!((sum_s - 30.0).abs() < 1e-6);
    assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
    assert!(plan.shorts.iter().all(|a| a.target_notional_usd >= 10.50));

    // $120 gross => automatically scales up to 3L / 3S
    let plan3 = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 120.0, 2).unwrap();
    assert_eq!(plan3.top_k, 3);
    assert_eq!(plan3.longs.len(), 3);
    assert_eq!(plan3.shorts.len(), 3);

    // Under $46 gross => clean error
    assert!(compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 30.0, 2).is_err());
}

#[test]
fn mn_plan_balances_volatile_longs_vs_calm_shorts_within_40_60_risk_parity() {
    let mut candles_by_coin = HashMap::new();
    let mut fr_map = HashMap::new();
    for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
        // Top coins (longs) have positive drift AND 3x higher volatility than bottom coins (shorts)
        let is_top = idx >= 6;
        let drift = (idx as f64 - 5.5) * 0.0015;
        let amp = if is_top { 0.015 } else { 0.004 };
        let mut px = 100.0;
        let mut vec = Vec::with_capacity(360);
        for step in 0..360 {
            let osc = if step % 2 == 0 { amp } else { -amp };
            px *= 1.0 + drift + osc;
            vec.push(HlCandle {
                open_time_ms: 0,
                high: px * (1.0 + amp),
                low: px * (1.0 - amp),
                close: px,
            });
        }
        candles_by_coin.insert(coin.to_string(), vec);
        fr_map.insert(coin.to_string(), 10.0);
    }

    // $350 gross (3L/3S): high-vol longs should be scaled down to 40% ($140), calm shorts up to 60% ($210)
    let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 350.0, 2).unwrap();
    let sum_l: f64 = plan.longs.iter().map(|a| a.target_notional_usd).sum();
    let sum_s: f64 = plan.shorts.iter().map(|a| a.target_notional_usd).sum();
    assert!((sum_l + sum_s - 350.0).abs() < 1e-6);
    assert!(sum_l < sum_s);
    assert!((350.0 * 0.399..=350.0 * 0.45).contains(&sum_l));
    assert!((350.0 * 0.55..=350.0 * 0.601).contains(&sum_s));
    assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
    assert!(plan.shorts.iter().all(|a| a.target_notional_usd >= 10.50));

    // Small $48 gross (2L/2S): respects strict $10.50 floor per leg even under vol skew
    let plan_sm = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 48.0, 2).unwrap();
    assert!(plan_sm.longs.iter().all(|a| a.target_notional_usd >= 10.50 - 1e-9));
    assert!(plan_sm.shorts.iter().all(|a| a.target_notional_usd >= 10.50 - 1e-9));
}

#[test]
fn mn_plan_rewards_btc_beta_residual_alpha_and_vol_brake_triggers_only_in_storms() {
    let mut candles_by_coin = HashMap::new();
    let mut fr_map = HashMap::new();
    // Build BTC with a strong cyclic wave so beta regression is well-conditioned
    let mut btc_rets = Vec::with_capacity(360);
    for step in 0..360 {
        let wave = ((step as f64) * 0.25).sin() * 0.008;
        btc_rets.push(wave);
    }
    for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
        let mut px = 100.0;
        let mut vec = Vec::with_capacity(360);
        // Give NEAR strong idiosyncratic alpha (+0.002/h above beta*BTC),
        // while ADA has strong negative idiosyncratic alpha (-0.002/h below beta*BTC).
        let (beta, idio) = match coin {
            "BTC" => (1.0, 0.0),
            "NEAR" => (1.0, 0.0022),
            "SOL" => (1.2, 0.0014),
            "UNI" => (1.1, 0.0010),
            "ADA" => (1.0, -0.0022),
            "XRP" => (1.1, -0.0014),
            "LINK" => (1.0, -0.0010),
            _ => (1.0, (idx as f64 - 5.5) * 0.0001),
        };
        for &rb in &btc_rets {
            let r = beta * rb + idio;
            px *= 1.0 + r;
            vec.push(HlCandle {
                open_time_ms: 0,
                high: px * 1.005,
                low: px * 0.995,
                close: px,
            });
        }
        candles_by_coin.insert(coin.to_string(), vec);
        fr_map.insert(coin.to_string(), 8.0);
    }

    let plan = compute_mn_plan(&candles_by_coin, &fr_map, &HashMap::new(), 350.0, 2).unwrap();
    assert_eq!(plan.longs[0].coin, "NEAR");
    assert_eq!(plan.shorts[0].coin, "ADA");

    // Calm basket (wave cancels out across L/S) => Vol-Brake must stay inactive (scale == 1.0)
    let vb_calm = compute_mn_vol_brake(&candles_by_coin, &plan, 350.0, 2.0, 35.0);
    assert!(!vb_calm.active);
    assert!((vb_calm.scale - 1.0).abs() < 1e-9);
    assert!((vb_calm.effective_leverage - 2.0).abs() < 1e-9);

    // Inject extreme diverging storm into NEAR (+3%/-3% opposite to ADA) => Vol-Brake must scale down toward 1.0x
    let mut storm_candles = candles_by_coin.clone();
    for (coin, sign) in [("NEAR", 1.0_f64), ("SOL", 1.0), ("UNI", 1.0), ("ADA", -1.0), ("XRP", -1.0), ("LINK", -1.0)] {
        let mut px = 100.0;
        let mut vec = Vec::with_capacity(360);
        for step in 0..360 {
            let shock = if step % 2 == 0 { 0.014 * sign } else { -0.014 * sign };
            let drift = 0.0020 * sign;
            px *= 1.0 + drift + shock;
            vec.push(HlCandle {
                open_time_ms: 0,
                high: px * 1.02,
                low: px * 0.98,
                close: px,
            });
        }
        storm_candles.insert(coin.to_string(), vec);
    }
    let vb_storm = compute_mn_vol_brake(&storm_candles, &plan, 350.0, 2.0, 35.0);
    assert!(vb_storm.active);
    assert!(vb_storm.realized_ann_vol_pct > 35.0);
    assert!(vb_storm.scale >= 0.5 && vb_storm.scale < 0.95);
    assert!(vb_storm.effective_leverage >= 1.0 - 1e-9 && vb_storm.effective_leverage < 2.0);

    // Unified wrapper: enabled=true scales gross down & decorates summary; enabled=false preserves vol telemetry without braking
    let braked_on = compute_mn_plan_with_vol_brake(
        &storm_candles,
        &fr_map,
        &HashMap::new(),
        350.0,
        2,
        MnVolBrakeOpts {
            enabled: true,
            base_leverage: 2.0,
            threshold_ann_vol_pct: DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT,
        },
    )
    .unwrap();
    assert!(braked_on.brake_active);
    assert!(braked_on.effective_leverage < 2.0);
    assert!(braked_on.summary_with_brake.contains("ボラ減速"));
    let gross_on: f64 = braked_on
        .plan
        .longs
        .iter()
        .chain(braked_on.plan.shorts.iter())
        .map(|l| l.target_notional_usd)
        .sum();
    assert!(gross_on < 340.0);

    let braked_off = compute_mn_plan_with_vol_brake(
        &storm_candles,
        &fr_map,
        &HashMap::new(),
        350.0,
        2,
        MnVolBrakeOpts {
            enabled: false,
            base_leverage: 2.0,
            threshold_ann_vol_pct: DEFAULT_MN_VOL_BRAKE_THRESHOLD_ANN_PCT,
        },
    )
    .unwrap();
    assert!(!braked_off.brake_active);
    assert!((braked_off.effective_leverage - 2.0).abs() < 1e-9);
    assert!(braked_off.vol_brake.realized_ann_vol_pct > 35.0);
}

#[test]
fn auto_best_selector_filters_ranks_and_enforces_hysteresis_and_cooldown() {
    let mut cfg = AutoBestConfig {
        enabled: true,
        min_elapsed_hours: 12,
        min_fills: 2,
        min_score_advantage_pct: 1.5,
        cooldown_hours: 12,
        dd_penalty_weight: 0.5,
        require_positive_pnl: true,
        max_leverage: 2,
        allowed_strategies: vec![
            "grid_tight".into(),
            "grid_std".into(),
            "macro_trend".into(),
            "market_neutral".into(),
        ],
    };
    cfg.sanitize();

    let lanes = vec![
        // Too young (2h) -> filtered out even with huge PnL
        AutoBestLaneInput {
            lane_id: "l_young".into(),
            display_name: "young".into(),
            sim_strategy: "grid_tight".into(),
            sim_symbol: "HYPE".into(),
            pnl_pct: 10.0,
            max_drawdown_pct: 0.5,
            fills_count: 5,
            elapsed_secs: 2 * 3600,
        },
        // Current strategy: grid_std SOL -> score = 1.0 - 0.5*0.4 = 0.8
        AutoBestLaneInput {
            lane_id: "l_cur".into(),
            display_name: "標準グリッド SOL".into(),
            sim_strategy: "grid_std".into(),
            sim_symbol: "SOL".into(),
            pnl_pct: 1.0,
            max_drawdown_pct: 0.4,
            fills_count: 6,
            elapsed_secs: 20 * 3600,
        },
        // High PnL but huge DD -> score = 4.0 - 0.5*6.0 = 1.0
        AutoBestLaneInput {
            lane_id: "l_risky".into(),
            display_name: "ハイリスク".into(),
            sim_strategy: "macro_trend".into(),
            sim_symbol: "BTC".into(),
            pnl_pct: 4.0,
            max_drawdown_pct: 6.0,
            fills_count: 4,
            elapsed_secs: 24 * 3600,
        },
        // Stable winner: MN -> score = 3.2 - 0.5*0.8 = 2.8 (advantage +2.0 >= 1.5!)
        AutoBestLaneInput {
            lane_id: "l_mn".into(),
            display_name: "MN v2.5".into(),
            sim_strategy: "market_neutral".into(),
            sim_symbol: "12銘柄".into(),
            pnl_pct: 3.2,
            max_drawdown_pct: 0.8,
            fills_count: 3,
            elapsed_secs: 24 * 3600,
        },
    ];

    // 1. Enabled + no cooldown -> picks MN over risky BTC & triggers switch
    let ev1 = evaluate_auto_best(
        &cfg,
        &lanes,
        HlStrategyMode::Grid,
        "grid_std",
        "SOL",
        100_000,
        0,
    );
    assert!(ev1.should_switch);
    assert_eq!(ev1.qualified_count, 3);
    let best = ev1.best_candidate.as_ref().unwrap();
    assert_eq!(best.strategy_mode, "market_neutral");
    assert_eq!(best.preset_id, "mn_24h");

    // 2. Active cooldown (switched 2h ago) -> blocks switch
    let ev2 = evaluate_auto_best(
        &cfg,
        &lanes,
        HlStrategyMode::Grid,
        "grid_std",
        "SOL",
        100_000,
        100_000 - 2 * 3600,
    );
    assert!(!ev2.should_switch);
    assert!(ev2.cooldown_remaining_secs > 9 * 3600);

    // 3. Already running MN -> no switch
    let ev3 = evaluate_auto_best(
        &cfg,
        &lanes,
        HlStrategyMode::MarketNeutral,
        "mn_24h",
        "BTC",
        100_000,
        0,
    );
    assert!(!ev3.should_switch);
    assert!(ev3.is_same_as_current);

    // 4. Disabled -> do not rank or expose a switch candidate
    let mut cfg_off = cfg.clone();
    cfg_off.enabled = false;
    let ev4 = evaluate_auto_best(
        &cfg_off,
        &lanes,
        HlStrategyMode::Grid,
        "grid_std",
        "SOL",
        100_000,
        0,
    );
    assert!(!ev4.should_switch);
    assert!(ev4.best_candidate.is_none());
    assert!(ev4.current_score.is_none());
    assert_eq!(ev4.qualified_count, 0);
}

#[test]
fn mn_basket_profit_lock_and_stop_loss_behave_cleanly() {
    assert!(!check_mn_basket_exit(1.5, 1.5).0);
    assert!(!check_mn_basket_exit(2.4, 2.4).0); // still at peak
    assert!(!check_mn_basket_exit(1.85, 2.4).0); // pullback 0.55% < 0.7%
    let (hit_tp, reason_tp) = check_mn_basket_exit(1.65, 2.4); // pullback 0.75% >= 0.7%
    assert!(hit_tp && reason_tp.contains("トレール"));
    let (hit_sl, reason_sl) = check_mn_basket_exit(-2.6, 0.5);
    assert!(hit_sl && reason_sl.contains("損切"));
    assert!(!check_mn_basket_exit(f64::NAN, 3.0).0);

    // Custom params sanitize & disable behavior
    let mut custom = HlStrategyParams {
        mn_profit_lock_enabled: false,
        mn_vol_brake_threshold_pct: 999.0,
        macro_cooldown_hours: 0,
        pair_entry_z: 3.0,
        pair_sl_z: 2.0,
        funding_entry_apr_pct: 20.0,
        funding_exit_apr_pct: 25.0,
        ..HlStrategyParams::default()
    };
    custom.sanitize();
    assert!((custom.mn_vol_brake_threshold_pct - 80.0).abs() < 1e-9);
    assert_eq!(custom.macro_cooldown_hours, 1);
    assert!(custom.pair_sl_z > custom.pair_entry_z);
    assert!(custom.funding_exit_apr_pct < custom.funding_entry_apr_pct);
    assert!(!check_mn_basket_exit_with_params(-5.0, 4.0, &custom).0);
}

#[test]
fn macro_tsmom_detects_sustained_trends_and_holds_in_chop() {
    // Too short -> None
    let short_bars: Vec<HlCandle> = (0..100)
        .map(|_| HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 })
        .collect();
    assert!(evaluate_macro_tsmom(&short_bars, 100.0).is_none());

    // Sustained downtrend (-0.05%/hr over 350h => ~-8% 7d / -16% 14d) -> SHORT (-1)
    let mut down_bars = Vec::with_capacity(350);
    let mut px = 100.0;
    for _ in 0..350 {
        px *= 0.9995;
        down_bars.push(HlCandle { open_time_ms: 0, high: px * 1.005, low: px * 0.995, close: px });
    }
    let sig_down = evaluate_macro_tsmom(&down_bars, px).unwrap();
    assert_eq!(sig_down.signal_dir, Some(-1));
    assert!(sig_down.ret_7d_pct < -2.0 && sig_down.ret_14d_pct < -2.0);

    // Sustained uptrend (+0.05%/hr) -> LONG (+1)
    let mut up_bars = Vec::with_capacity(350);
    let mut px_u = 100.0;
    for _ in 0..350 {
        px_u *= 1.0005;
        up_bars.push(HlCandle { open_time_ms: 0, high: px_u * 1.005, low: px_u * 0.995, close: px_u });
    }
    let sig_up = evaluate_macro_tsmom(&up_bars, px_u).unwrap();
    assert_eq!(sig_up.signal_dir, Some(1));
    assert!(sig_up.ret_7d_pct > 2.0 && sig_up.ret_14d_pct > 2.0);

    // Flat / choppy -> None (hold)
    let flat_bars: Vec<HlCandle> = (0..350)
        .map(|i| {
            let p = if i % 2 == 0 { 100.4 } else { 99.6 };
            HlCandle { open_time_ms: 0, high: p + 0.5, low: p - 0.5, close: p }
        })
        .collect();
    let sig_flat = evaluate_macro_tsmom(&flat_bars, 100.0).unwrap();
    assert_eq!(sig_flat.signal_dir, None);

    // Mild +3.0% 7d/14d move (< ±6.0% threshold) must stay neutral, and EMA20 bounce against downtrend stays None
    let mut mild_up = Vec::with_capacity(350);
    let mut px_m = 100.0;
    for _ in 0..350 {
        px_m *= 1.00018;
        mild_up.push(HlCandle { open_time_ms: 0, high: px_m * 1.003, low: px_m * 0.997, close: px_m });
    }
    assert_eq!(evaluate_macro_tsmom(&mild_up, px_m).unwrap().signal_dir, None);
    assert_eq!(evaluate_macro_tsmom(&down_bars, 120.0).unwrap().signal_dir, None);

    // Protective brake: SHORT squeeze hard stop (+6%) & wide trailing stop (+7% from trough)
    let (hold_s, _, stop_s) = check_macro_trend_exit(false, 50_000.0, 50_000.0, 52_000.0);
    assert!(!hold_s);
    assert!((stop_s - 53_000.0).abs() < 1e-6);

    let (sl_s, reason_sl_s, _) = check_macro_trend_exit(false, 50_000.0, 50_000.0, 53_100.0);
    assert!(sl_s && reason_sl_s.contains("損切"));

    // Profitable SHORT from 50k -> 40k trough -> bounces to 42.9k (>= 42.8k) => trailing profit exit!
    let (tr_s, reason_tr_s, stop_tr_s) =
        check_macro_trend_exit(false, 50_000.0, 40_000.0, 42_900.0);
    assert!(tr_s && reason_tr_s.contains("トレーリング"));
    assert!((stop_tr_s - 42_800.0).abs() < 1e-6);

    // Protective brake: LONG flash crash hard stop (-6%) & trailing stop (-7% from peak)
    let (sl_l, reason_sl_l, _) = check_macro_trend_exit(true, 100.0, 100.0, 93.5);
    assert!(sl_l && reason_sl_l.contains("損切"));
    let (tr_l, reason_tr_l, _) = check_macro_trend_exit(true, 100.0, 130.0, 120.5);
    assert!(tr_l && reason_tr_l.contains("トレーリング"));
}

#[test]
fn wick_catcher_triggers_only_on_4pct_plunge_and_respects_exits() {
    let bars = vec![
        HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
        HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
        HlCandle { open_time_ms: 0, high: 100.0, low: 95.0, close: 95.5 },
    ];
    let mild = evaluate_wick_catcher(&bars, 97.5).unwrap();
    assert!(!mild.trigger_buy);
    // Falling knife still pinned at wick low (0% bounce) must NOT trigger
    let falling = evaluate_wick_catcher(&bars, 95.0).unwrap();
    assert!(!falling.trigger_buy);
    // Plunge <= -4% followed by +0.84% bounce off 95.0 wick low triggers LONG
    let crash = evaluate_wick_catcher(&bars, 95.8).unwrap();
    assert!(crash.trigger_buy);

    // Inverted R:R: TP +3.0% / SL -2.5%
    assert!(!check_wick_exit(95.8, 95.8 * 1.026, 600).0);
    assert!(check_wick_exit(95.8, 95.8 * 1.031, 600).0);
    assert!(check_wick_exit(95.8, 95.8 * 0.974, 600).0);
    assert!(check_wick_exit(95.8, 96.0, 6 * 3600).0);
    assert!(!check_wick_exit(95.8, 96.5, 3600).0);
}

#[test]
fn dip_buyer_blocks_downtrend_and_fires_on_uptrend_rsi_rebound() {
    // Steady uptrend to 150, then brief pullback dipping RSI <= 35, then 1 green bounce bar still > EMA60
    let mut bars = Vec::new();
    let mut px = 100.0;
    for _ in 0..70 {
        px += 0.9; // rises smoothly to ~163
        bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });
    }
    // Pull back gently for 14 bars (still above EMA60 ~140) so RSI drops below 35
    for _ in 0..14 {
        px -= 1.0;
        bars.push(HlCandle { open_time_ms: 0, high: px + 0.3, low: px - 0.3, close: px });
    }
    // Rebound bar (+8.0) pushing RSI from 0.0 above 35 (~38.1) while staying > EMA60
    px += 8.0;
    bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });
    // Forming candle
    bars.push(HlCandle { open_time_ms: 0, high: px + 0.5, low: px - 0.5, close: px });

    let sig_up = evaluate_dip_buyer(&bars, px).unwrap();
    assert!(sig_up.uptrend);
    assert!(sig_up.rsi_14 > 35.0);
    assert!(sig_up.trigger_buy);

    // Same candle history evaluated BELOW EMA60 must NOT buy falling knives!
    let sig_below = evaluate_dip_buyer(&bars, 110.0).unwrap();
    assert!(!sig_below.uptrend);
    assert!(!sig_below.trigger_buy);

    // +2.0% peak activates breakeven floor (entry * 1.001)
    assert!(!check_dip_buyer_exit(100.0, 101.5, 100.05, 50.0).0);
    let (be_exit, be_reason, be_px, _) = check_dip_buyer_exit(100.0, 102.2, 100.05, 50.0);
    assert!(be_exit);
    assert_eq!(be_reason, "建値撤退");
    assert!((be_px - 100.1).abs() < 1e-9);
}

#[test]
fn bb_reversion_and_pair_spread_signals_behave_symmetrically() {
    // Monotonic downward band-walk (ER24 = 1.0 >= 0.35) must be suppressed
    let mut bw_bars = Vec::new();
    for _ in 0..12 {
        bw_bars.push(HlCandle { open_time_ms: 0, high: 100.3, low: 99.7, close: 100.0 });
    }
    for k in 1..=14 {
        let p = 100.0 - (k as f64) * 0.18;
        bw_bars.push(HlCandle { open_time_ms: 0, high: p + 0.2, low: p - 0.2, close: p });
    }
    bw_bars.push(HlCandle { open_time_ms: 0, high: 97.5, low: 96.8, close: 97.0 });
    assert_eq!(evaluate_bb_reversion(&bw_bars, 96.2).unwrap().entry_dir, None);

    // Choppy range (15 alternating 100.5/99.5 + 10 small dips -0.25 -> ER24 ~0.18 < 0.35, RSI ~28.6 <= 32, px < lower_bb)
    let mut bb_bars = Vec::new();
    for i in 0..15 {
        let p = if i % 2 == 0 { 100.5 } else { 99.5 };
        bb_bars.push(HlCandle { open_time_ms: 0, high: p + 0.3, low: p - 0.3, close: p });
    }
    for k in 1..=10 {
        let p = 100.0 - (k as f64) * 0.25;
        bb_bars.push(HlCandle { open_time_ms: 0, high: p + 0.2, low: p - 0.2, close: p });
    }
    bb_bars.push(HlCandle { open_time_ms: 0, high: 97.5, low: 96.8, close: 97.0 }); // forming
    let bb_sig = evaluate_bb_reversion(&bb_bars, 96.2).unwrap();
    assert_eq!(bb_sig.entry_dir, Some(1));
    assert!(check_bb_reversion_exit(true, 96.2, bb_sig.sma_20 + 0.1, bb_sig.sma_20, 1200).0);

    // Pair trade: timestamp-aligned and OLS-beta-hedged (missing middle BTC bar + 2x beta alt)
    let mut alt_c = Vec::new();
    let mut btc_c = Vec::new();
    for i in 0..80u64 {
        let b = 50_000.0 * (1.0 + 0.01 * ((i as f64) * 0.3).sin());
        let osc = if i % 2 == 0 { 1.004 } else { 0.996 };
        // 2.0x beta sensitivity to BTC move around 0.03 * 50k ratio
        let a = 1500.0 * (b / 50_000.0).powf(2.0) * osc;
        let ts = 1_700_000_000_000u64 + i * 3_600_000;
        alt_c.push(HlCandle { open_time_ms: ts, high: a + 5.0, low: a - 5.0, close: a });
        if i != 35 {
            btc_c.push(HlCandle { open_time_ms: ts, high: b + 100.0, low: b - 100.0, close: b });
        }
    }
    // BTC rallied +4% at entry, 2x-beta alt unchanged -> spread underperformed steeply -> LONG ALT (z <= -2.3)
    let pair_sig = evaluate_pair_spread(&alt_c, &btc_c, 1500.0, 52_000.0).unwrap();
    assert_eq!(pair_sig.entry_dir, Some(1));
    assert!(pair_sig.z_score < -2.3);
    assert!(check_pair_exit(true, -0.2, 3600).0);
    assert!(check_pair_exit(true, -4.5, 3600).0);
    assert!(!check_pair_exit(true, -1.5, 3600).0);
    assert_eq!(resolve_pair_alt_coin("BTC"), "ETH");
    assert_eq!(resolve_pair_alt_coin("SOL"), "SOL");
}

#[test]
fn funding_short_requires_ema20_peak_out_and_enforces_hard_sl() {
    let mut bars = Vec::new();
    for i in 0..25 {
        let p = 100.0 + (i as f64) * 0.5;
        bars.push(HlCandle { open_time_ms: 0, high: p + 0.3, low: p - 0.3, close: p });
    }
    // Uptrend still above EMA20 -> must NOT enter naked FR short
    assert!(!funding_short_entry_allowed(Some(&bars), 115.0));
    // Peaked out below EMA20 -> allowed
    assert!(funding_short_entry_allowed(Some(&bars), 102.0));
    assert!(!funding_short_entry_allowed(None, 102.0));

    let params = HlStrategyParams::default();
    // +5.6% squeeze from 100.0 triggers hard SL even if FR is still high (+40%)
    let (sl_exit, sl_reason, sl_px) = check_funding_short_exit_with_params(100.0, 105.6, 40.0, &params);
    assert!(sl_exit);
    assert!(sl_reason.contains("損切"));
    assert!((sl_px - 105.5).abs() < 1e-9);

    // FR cooling below 5% triggers clean exit
    let (fr_exit, fr_reason, _) = check_funding_short_exit_with_params(100.0, 100.5, 4.2, &params);
    assert!(fr_exit);
    assert!(fr_reason.contains("FR低下"));
}

#[test]
fn crash_shield_triggers_on_btc_drop_and_respects_hold_and_recovery() {
    let cfg = CrashShieldConfig::default();
    let mut hist: HashMap<String, VecDeque<(u64, f64)>> = HashMap::new();
    let mut btc = VecDeque::new();
    btc.push_back((1000, 60_000.0));
    btc.push_back((1900, 59_100.0)); // -1.5% in 15m -> triggers BTC 1.2% guard
    hist.insert("BTC".to_string(), btc);
    let mut eth = VecDeque::new();
    eth.push_back((1000, 1650.0));
    eth.push_back((1900, 1638.0));
    hist.insert("ETH".to_string(), eth);

    let ev = evaluate_crash_shield(&cfg, 1900, "ETH", 1638.0, &hist, None, false, 0, false, 0);
    assert!(ev.active);
    assert!(!ev.squeeze_active);
    assert!(ev.active_until_unix >= 1900 + cfg.hold_secs);
    assert!(ev.reason.as_deref().unwrap_or("").contains("BTC"));

    // Stabilized prices BEFORE hold expires -> still paused
    hist.get_mut("BTC").unwrap().push_back((2500, 59_200.0));
    hist.get_mut("ETH").unwrap().push_back((2500, 1640.0));
    let ev_hold = evaluate_crash_shield(
        &cfg,
        2500,
        "ETH",
        1640.0,
        &hist,
        None,
        true,
        ev.active_until_unix,
        false,
        0,
    );
    assert!(ev_hold.active);

    // After hold expires with flat/rebounding prices -> resumes cleanly
    let resume_ts = ev.active_until_unix + 60;
    hist.get_mut("BTC").unwrap().push_back((resume_ts - 900, 59_200.0));
    hist.get_mut("BTC").unwrap().push_back((resume_ts, 59_350.0));
    hist.get_mut("ETH").unwrap().push_back((resume_ts - 900, 1640.0));
    hist.get_mut("ETH").unwrap().push_back((resume_ts, 1645.0));
    let ev_resumed = evaluate_crash_shield(
        &cfg,
        resume_ts,
        "ETH",
        1645.0,
        &hist,
        None,
        true,
        ev.active_until_unix,
        false,
        0,
    );
    assert!(!ev_resumed.active);
}

#[test]
fn squeeze_shield_triggers_on_sharp_rally_and_recovers_cleanly() {
    let cfg = CrashShieldConfig::default();
    let mut hist: HashMap<String, VecDeque<(u64, f64)>> = HashMap::new();
    let mut btc = VecDeque::new();
    btc.push_back((1000, 52_000.0));
    btc.push_back((1900, 52_200.0));
    hist.insert("BTC".to_string(), btc);
    let mut eth = VecDeque::new();
    eth.push_back((1000, 1500.0));
    eth.push_back((1900, 1527.0)); // +1.8% in 15m -> triggers ETH 1.5% squeeze sell-pause
    hist.insert("ETH".to_string(), eth);

    let ev = evaluate_crash_shield(&cfg, 1900, "ETH", 1527.0, &hist, None, false, 0, false, 0);
    assert!(!ev.active);
    assert!(ev.squeeze_active);
    assert!(ev.squeeze_until_unix >= 1900 + cfg.hold_secs);
    assert!(ev.squeeze_reason.as_deref().unwrap_or("").contains("ETH"));

    // At +31m, 1h return is still +1.73% (> +1.0%) -> stays protected until 1h momentum cools
    let mid_ts = ev.squeeze_until_unix + 60;
    hist.get_mut("BTC").unwrap().push_back((mid_ts - 900, 52_200.0));
    hist.get_mut("BTC").unwrap().push_back((mid_ts, 52_220.0));
    hist.get_mut("ETH").unwrap().push_back((mid_ts - 900, 1527.0));
    hist.get_mut("ETH").unwrap().push_back((mid_ts, 1526.0));
    let ev_still_hot = evaluate_crash_shield(
        &cfg,
        mid_ts,
        "ETH",
        1526.0,
        &hist,
        None,
        false,
        0,
        true,
        ev.squeeze_until_unix,
    );
    assert!(ev_still_hot.squeeze_active);

    // Once 1h price stabilizes (no longer > +1.0%/1h) -> squeeze clears cleanly
    let resume_ts = mid_ts + 2200;
    hist.get_mut("BTC").unwrap().push_back((resume_ts - 900, 52_220.0));
    hist.get_mut("BTC").unwrap().push_back((resume_ts, 52_230.0));
    hist.get_mut("ETH").unwrap().push_back((resume_ts - 900, 1526.0));
    hist.get_mut("ETH").unwrap().push_back((resume_ts, 1525.0));
    let ev_done = evaluate_crash_shield(
        &cfg,
        resume_ts,
        "ETH",
        1525.0,
        &hist,
        None,
        false,
        0,
        true,
        ev.squeeze_until_unix,
    );
    assert!(!ev_done.squeeze_active);
}

#[test]
fn market_regime_and_portfolio_readiness_work_consistently() {
    let calm_shield = CrashShieldEval {
        active: false,
        active_until_unix: 0,
        reason: None,
        squeeze_active: false,
        squeeze_until_unix: 0,
        squeeze_reason: None,
        btc_chg_15m_pct: 0.1,
        coin_chg_15m_pct: 0.2,
        coin_chg_1h_pct: 0.4,
        coin_chg_4h_pct: 0.6,
        broad_drop_count: 0,
        broad_rally_count: 0,
    };
    let r_calm = evaluate_market_regime(
        MarketRegime::Range,
        &calm_shield,
        0.15,
        1650.0,
        None,
        true,
        true,
        VolatileAction::MmDefensive,
        RangeReturnAction::GridStd,
    );
    assert_eq!(r_calm.regime, MarketRegime::Range);
    assert_eq!(r_calm.recommended_strategy, "grid");

    let r_calm_stay = evaluate_market_regime(
        MarketRegime::Range,
        &calm_shield,
        0.15,
        1650.0,
        None,
        true,
        true,
        VolatileAction::MmDefensive,
        RangeReturnAction::StayCurrent,
    );
    assert_eq!(r_calm_stay.recommended_strategy, "stay_current");

    let crash_shield = CrashShieldEval {
        active: true,
        active_until_unix: 9999,
        reason: Some("BTC急落".to_string()),
        squeeze_active: false,
        squeeze_until_unix: 0,
        squeeze_reason: None,
        btc_chg_15m_pct: -1.6,
        coin_chg_15m_pct: -2.0,
        coin_chg_1h_pct: -3.0,
        coin_chg_4h_pct: -4.5,
        broad_drop_count: 6,
        broad_rally_count: 0,
    };
    let r_crash = evaluate_market_regime(
        MarketRegime::Range,
        &crash_shield,
        0.55,
        1600.0,
        None,
        true,
        true,
        VolatileAction::MmDefensive,
        RangeReturnAction::GridStd,
    );
    assert_eq!(r_crash.regime, MarketRegime::VolatileCrash);
    assert_eq!(r_crash.recommended_strategy, "mm");
    assert_eq!(r_crash.recommended_preset, "mm_defensive");

    let r_crash_evac = evaluate_market_regime(
        MarketRegime::Range,
        &crash_shield,
        0.55,
        1600.0,
        None,
        false,
        true,
        VolatileAction::CloseAndWait,
        RangeReturnAction::GridStd,
    );
    assert_eq!(r_crash_evac.recommended_strategy, "close_and_wait");

    let p_cfg = PortfolioConfig::default(); // 60% Grid / 40% MN
    let p_small = evaluate_portfolio_readiness(&p_cfg, 50.0, 3, 2);
    assert!(!p_small.ready_for_parallel);
    let p_ready = evaluate_portfolio_readiness(&p_cfg, 200.0, 3, 2);
    assert!(p_ready.ready_for_parallel);
}

#[test]
fn auto_regime_switch_respects_volatile_action_range_return_and_manual_mn() {
    // 1. PauseOnly never switches out of Grid on VolatileCrash
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::Grid,
            "grid_std",
            MarketRegime::VolatileCrash,
            VolatileAction::PauseOnly,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            None,
        ),
        RegimeSwitchDecision::NoChange
    );

    // 2. MmDefensive switches Grid -> Defensive MM
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::Grid,
            "grid_std",
            MarketRegime::VolatileCrash,
            VolatileAction::MmDefensive,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            None,
        ),
        RegimeSwitchDecision::SwitchToMmDefensive
    );

    // 3. MarketNeutral switches Grid -> MN when feasible, and falls back to MmDefensive when not
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::Grid,
            "grid_std",
            MarketRegime::VolatileCrash,
            VolatileAction::MarketNeutral,
            RangeReturnAction::StayCurrent,
            false,
            false,
            true,
            None,
        ),
        RegimeSwitchDecision::SwitchToMarketNeutral {
            from_volatile: true
        }
    );
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::Grid,
            "grid_std",
            MarketRegime::VolatileCrash,
            VolatileAction::MarketNeutral,
            RangeReturnAction::StayCurrent,
            false,
            false,
            false,
            None,
        ),
        RegimeSwitchDecision::SwitchToMmDefensive
    );

    // 4. CloseAndWait evacuates Grid/MM immediately on VolatileCrash, but NEVER disturbs manual MN!
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::Grid,
            "grid_std",
            MarketRegime::VolatileCrash,
            VolatileAction::CloseAndWait,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            None,
        ),
        RegimeSwitchDecision::EvacuateToUsdc
    );
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            MarketRegime::VolatileCrash,
            VolatileAction::CloseAndWait,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            None,
        ),
        RegimeSwitchDecision::NoChange
    );

    // 5. Manual MN (allow_mn=false, auto_entered_mn=false) is NEVER kicked out on Range
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            MarketRegime::Range,
            VolatileAction::MmDefensive,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            Some(30_000),
        ),
        RegimeSwitchDecision::NoChange
    );

    // 6. Auto-entered MN returns to Grid after 6h when RangeReturnAction::GridStd,
    //    but stays in MN when RangeReturnAction::StayCurrent or before 6h cooldown
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            MarketRegime::Range,
            VolatileAction::MarketNeutral,
            RangeReturnAction::GridStd,
            false,
            true,
            true,
            Some(3_600),
        ),
        RegimeSwitchDecision::NoChange
    );
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            MarketRegime::Range,
            VolatileAction::MarketNeutral,
            RangeReturnAction::GridStd,
            false,
            true,
            true,
            Some(22_000),
        ),
        RegimeSwitchDecision::SwitchToGrid {
            preset_id: "grid_std"
        }
    );
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::MarketNeutral,
            "mn_24h",
            MarketRegime::Range,
            VolatileAction::MarketNeutral,
            RangeReturnAction::StayCurrent,
            false,
            true,
            true,
            Some(22_000),
        ),
        RegimeSwitchDecision::NoChange
    );

    // 7. DynamicMm stays on DynamicMm in Range when RangeReturnAction::StayCurrent
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::DynamicMm,
            "mm_defensive",
            MarketRegime::Range,
            VolatileAction::MmDefensive,
            RangeReturnAction::StayCurrent,
            false,
            false,
            true,
            Some(7_200),
        ),
        RegimeSwitchDecision::NoChange
    );
    assert_eq!(
        decide_auto_regime_switch(
            HlStrategyMode::DynamicMm,
            "mm_defensive",
            MarketRegime::Range,
            VolatileAction::MmDefensive,
            RangeReturnAction::GridStd,
            false,
            false,
            true,
            Some(7_200),
        ),
        RegimeSwitchDecision::SwitchToGrid {
            preset_id: "grid_std"
        }
    );
}

#[test]
fn auto_predict_detects_macro_aligned_breakout_and_calm_grid_coin() {
    let mut markets = HashMap::new();
    let mut candles = HashMap::new();

    for &coin in MONITORED_HL_COINS {
        let mut bars = Vec::with_capacity(185);
        for i in 0..185 {
            let close = if coin == "SOL" {
                if i < 170 {
                    100.0 + (i as f64) * 0.03
                } else {
                    105.1 + ((i - 170) as f64) * 0.45
                }
            } else {
                100.0 + if i % 2 == 0 { 0.8 } else { -0.8 }
            };
            bars.push(HlCandle {
                open_time_ms: 0,
                high: close + 0.25,
                low: close - 0.25,
                close,
            });
        }
        let last_c = bars.last().unwrap().close;
        let mark_px = if coin == "SOL" { last_c + 0.2 } else { last_c };
        candles.insert(coin.to_string(), bars);
        markets.insert(
            coin.to_string(),
            HlAssetMarket {
                coin: coin.to_string(),
                asset_index: 0,
                sz_decimals: 2,
                max_leverage: 20,
                mark_px,
                mid_px: mark_px,
                funding_1h: 0.0,
                funding_apr_pct: 5.0,
                day_ntl_vlm: 100_000_000.0,
            },
        );
    }

    let params = HlStrategyParams::default();
    assert!((params.auto_predict_min_er - 0.42).abs() < 1e-9);
    let eval_break = evaluate_auto_predict(&markets, &candles, &params);
    assert_eq!(eval_break.coins.len(), MONITORED_HL_COINS.len());
    assert_eq!(eval_break.phase, "TREND_SIGNAL");
    let bt = eval_break.best_trend.as_ref().unwrap();
    assert_eq!(bt.coin, "SOL");
    assert!(bt.is_long);
    assert!(bt.er_12 >= 0.42);

    let mut calm_candles = HashMap::new();
    let mut calm_markets = HashMap::new();
    for &coin in MONITORED_HL_COINS {
        let mut bars = Vec::with_capacity(185);
        for i in 0..185 {
            let amp = if coin == "HYPE" { 1.4 } else { 0.4 };
            let close = 100.0 + if i % 2 == 0 { amp } else { -amp };
            bars.push(HlCandle {
                open_time_ms: 0,
                high: 100.0 + amp + 0.1,
                low: 100.0 - amp - 0.1,
                close,
            });
        }
        calm_candles.insert(coin.to_string(), bars);
        calm_markets.insert(
            coin.to_string(),
            HlAssetMarket {
                coin: coin.to_string(),
                asset_index: 0,
                sz_decimals: 2,
                max_leverage: 20,
                mark_px: 100.0,
                mid_px: 100.0,
                funding_1h: 0.0,
                funding_apr_pct: 5.0,
                day_ntl_vlm: 100_000_000.0,
            },
        );
    }
    let eval_calm = evaluate_auto_predict(&calm_markets, &calm_candles, &params);
    assert_eq!(eval_calm.phase, "CALM_GRID");
    assert!(eval_calm.calm_hours >= params.auto_predict_calm_hours);
    let bg = eval_calm.best_grid.as_ref().unwrap();
    assert_eq!(bg.coin, "HYPE");
}

#[test]
fn auto_predict_rejects_wick_only_breakout_counter_trend_and_low_er() {
    let mut candles = HashMap::new();
    let mut markets = HashMap::new();
    for &coin in MONITORED_HL_COINS {
        let mut bars = Vec::with_capacity(185);
        for i in 0..185 {
            let close = if coin == "BTC" {
                // Counter-trend bounce: long downtrend where last_close rallies above 20h high while EMA20 < EMA168
                if i < 170 {
                    200.0 - (i as f64) * 0.25
                } else {
                    157.5 + ((i - 170) as f64) * 0.35
                }
            } else if coin == "ETH" {
                // Wick-only breakout: prior completed bar had high spike, current closed bar is inside 20h high even though live mark_px poked above
                100.0
            } else {
                100.0
            };
            let high = if coin == "ETH" && i == 180 {
                103.0
            } else {
                close + 0.2
            };
            bars.push(HlCandle {
                open_time_ms: 0,
                high,
                low: close - 0.2,
                close,
            });
        }
        let mark_px = if coin == "ETH" {
            104.5
        } else {
            bars.last().unwrap().close + 0.3
        };
        candles.insert(coin.to_string(), bars);
        markets.insert(
            coin.to_string(),
            HlAssetMarket {
                coin: coin.to_string(),
                asset_index: 0,
                sz_decimals: 2,
                max_leverage: 20,
                mark_px,
                mid_px: mark_px,
                funding_1h: 0.0,
                funding_apr_pct: 5.0,
                day_ntl_vlm: 100_000_000.0,
            },
        );
    }
    let params = HlStrategyParams {
        auto_predict_allow_calm_grid: false,
        auto_predict_allow_directional_grid: false,
        ..Default::default()
    };
    let eval = evaluate_auto_predict(&markets, &candles, &params);
    assert_eq!(eval.phase, "CASH_WAIT");
    assert!(eval.best_trend.is_none());
}

#[test]
fn directional_grid_ema168_bias_enforces_hysteresis_band() {
    let mut candles: Vec<HlCandle> = (0..180)
        .map(|_| HlCandle {
            open_time_ms: 0,
            high: 100.5,
            low: 99.5,
            close: 100.0,
        })
        .collect();
    // Forming bar at end doesn't distort completed EMA(168)=100.0
    candles.push(HlCandle {
        open_time_ms: 0,
        high: 110.0,
        low: 95.0,
        close: 105.0,
    });
    let up = evaluate_grid_ema168_bias(&candles, 101.2, None, 0.75).unwrap();
    assert_eq!(up.bias, GridDirectionBias::LongOnly);
    // Inside ±0.75% deadband holds previous LongOnly bias
    let hold = evaluate_grid_ema168_bias(&candles, 99.5, Some(GridDirectionBias::LongOnly), 0.75).unwrap();
    assert_eq!(hold.bias, GridDirectionBias::LongOnly);
    // Below -0.75% flips to ShortOnly
    let down = evaluate_grid_ema168_bias(&candles, 99.0, Some(GridDirectionBias::LongOnly), 0.75).unwrap();
    assert_eq!(down.bias, GridDirectionBias::ShortOnly);
}

#[test]
fn reversal_basket_longs_losers_shorts_winners_and_guards_falling_knives() {
    let mut candles = HashMap::new();
    let mut fr_map = HashMap::new();
    for (idx, &coin) in MN_UNIVERSE_COINS.iter().enumerate() {
        fr_map.insert(coin.to_string(), 5.0);
        let mut bars = Vec::with_capacity(60);
        for h in 0..60 {
            // First 35 bars gently oscillating around 100 so 48h vol >= 0.002;
            // final 24h diverges per coin.
            let osc = if h % 2 == 0 { 0.4 } else { -0.4 };
            let drift = if h < 36 {
                0.0
            } else {
                let frac = (h - 35) as f64 / 23.0;
                if coin == "DOGE" {
                    -22.0 * frac // Falling knife (-22% 24h) -> must be excluded from LONGS!
                } else if idx < 3 {
                    -6.0 * frac // Oversold moderate losers -> should be LONGS
                } else if idx >= MN_UNIVERSE_COINS.len() - 3 {
                    8.0 * frac // Overbought winners -> should be SHORTS
                } else {
                    0.0
                }
            };
            let c = 100.0 + osc + drift;
            bars.push(HlCandle {
                open_time_ms: h as u64 * 3_600_000,
                high: c + 0.5,
                low: c - 0.5,
                close: c,
            });
        }
        candles.insert(coin.to_string(), bars);
    }
    let plan = compute_reversal_plan(&candles, &fr_map, &HashMap::new(), 120.0, 1, 15.0).unwrap();
    assert_eq!(plan.top_k, 3);
    assert!(!plan.longs.iter().any(|a| a.coin == "DOGE"));
    assert!(plan.longs.iter().all(|a| a.target_notional_usd >= 10.50));
    assert!(plan.shorts.iter().any(|a| ["BNB", "UNI", "NEAR"].contains(&a.coin.as_str())));
}

#[test]
fn cash_carry_entry_and_6h_low_fr_exit_work_safely() {
    let params = HlStrategyParams::default();
    let ok = evaluate_cash_carry_entry(18.0, 58.10, 58.00, 10_000_000.0, &params);
    assert!(ok.allow);
    let bad_basis = evaluate_cash_carry_entry(18.0, 58.50, 58.00, 10_000_000.0, &params);
    assert!(!bad_basis.allow);
    let bad_vlm = evaluate_cash_carry_entry(18.0, 58.00, 58.00, 100_000.0, &params);
    assert!(!bad_vlm.allow);

    let leg_ntl = compute_cash_carry_leg_notional(162.0, 2);
    assert!((leg_ntl - 162.0 / 1.625).abs() < 1e-6);

    let (ex1, _, since1) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), None, 1_000, &params);
    assert!(!ex1);
    assert_eq!(since1, Some(1_000));
    // Still holding below 6h
    let (ex2, _, _) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), since1, 1_000 + 5 * 3600, &params);
    assert!(!ex2);
    // Exit after 6h continuous low FR
    let (ex3, r3, _) = check_cash_carry_exit_with_params(1.0, 58.0, Some(100.0), since1, 1_000 + 6 * 3600, &params);
    assert!(ex3);
    assert!(r3.contains("6h"));
    // Recovery resets timer
    let (ex4, _, since4) = check_cash_carry_exit_with_params(10.0, 58.0, Some(100.0), since1, 2_000, &params);
    assert!(!ex4);
    assert!(since4.is_none());
    // Hard negative FR exits immediately
    let (ex5, r5, _) = check_cash_carry_exit_with_params(-6.0, 58.0, Some(100.0), None, 2_000, &params);
    assert!(ex5);
    assert!(r5.contains("マイナス"));
}

#[test]
fn auto_predict_selects_directional_grid_when_trend_aligned_and_blocks_on_rapid_move() {
    let mut candles = HashMap::new();
    let mut markets = HashMap::new();
    for &coin in MONITORED_HL_COINS {
        let mut bars = Vec::with_capacity(185);
        for i in 0..185 {
            // Smooth oscillating uptrend (~+42% over 7d, so BTC 72h move blocks calm_grid
            // and 24h move >= 3.5% classifies the coin as DIR_GRID_L rather than RANGE_OK).
            // Keep final completed close slightly below recent 20h peak so TREND_SIGNAL stays off.
            let osc = if i % 2 == 0 { 0.25 } else { -0.25 };
            let close = if i == 183 {
                100.0 + (i as f64) * 0.23 - 0.6
            } else {
                100.0 + (i as f64) * 0.23 + osc
            };
            bars.push(HlCandle {
                open_time_ms: 0,
                high: close + 0.5,
                low: close - 0.5,
                close,
            });
        }
        let last_c = bars.last().unwrap().close;
        candles.insert(coin.to_string(), bars);
        markets.insert(
            coin.to_string(),
            HlAssetMarket {
                coin: coin.to_string(),
                asset_index: 0,
                sz_decimals: 2,
                max_leverage: 20,
                mark_px: last_c - 0.1,
                mid_px: last_c - 0.1,
                funding_1h: 0.0,
                funding_apr_pct: 5.0,
                day_ntl_vlm: 100_000_000.0,
            },
        );
    }

    let params = HlStrategyParams::default();
    let eval_dir = evaluate_auto_predict(&markets, &candles, &params);
    assert_eq!(eval_dir.phase, "DIRECTIONAL_GRID");
    let dg = eval_dir.best_directional_grid.as_ref().unwrap();
    assert!(dg.is_long);
    assert!(eval_dir
        .coins
        .iter()
        .any(|c| c.signal == "DIR_GRID_L"));

    // Simulate a -4.0% rapid pullback on BTC (exceeds 2.5% 1h rapid-move guard vs last closed bar)
    let btc_last = candles.get("BTC").unwrap().last().unwrap().close;
    markets.get_mut("BTC").unwrap().mark_px = btc_last * 0.96;
    markets.get_mut("BTC").unwrap().mid_px = btc_last * 0.96;
    let eval_blocked = evaluate_auto_predict(&markets, &candles, &params);
    assert_eq!(eval_blocked.phase, "CASH_WAIT");
    assert!(eval_blocked.best_directional_grid.is_none());
}

#[test]
fn atr_grid_width_auto_adjust_enforces_hysteresis_and_4h_cooldown() {
    // Fresh selection thresholds: <1.0% tight, 1.0..=2.0% std, >2.0% wide
    assert_eq!(select_atr_grid_preset(Some(0.75), None), "grid_tight");
    assert_eq!(select_atr_grid_preset(Some(1.40), None), "grid_std");
    assert_eq!(select_atr_grid_preset(Some(2.35), None), "grid_wide");
    assert_eq!(select_atr_grid_preset(None, Some("grid_tight")), "grid_tight");

    // Deadband (+/-0.15%) around 1.0% and 2.0% prevents jittery width hopping
    assert_eq!(select_atr_grid_preset(Some(0.95), Some("grid_std")), "grid_std");
    assert_eq!(select_atr_grid_preset(Some(2.05), Some("grid_std")), "grid_std");
    assert_eq!(select_atr_grid_preset(Some(0.84), Some("grid_std")), "grid_tight");
    assert_eq!(select_atr_grid_preset(Some(2.16), Some("grid_std")), "grid_wide");

    // 4h cooldown blocks early width adjustment even when ATR crosses cleanly outside deadband
    assert_eq!(
        decide_auto_grid_width_switch("grid_std", Some(2.40), Some(3 * 3600 + 1800)),
        None
    );
    assert_eq!(
        decide_auto_grid_width_switch("grid_std", Some(2.40), Some(4 * 3600)),
        Some("grid_wide")
    );
}

#[test]
fn auto_regime_switches_to_directional_grid_on_sustained_trend_and_enforces_daily_cap() {
    // 1. SustainedTrend with DirectionalGrid option enabled switches Grid -> SwitchToDirectionalGrid
    let dec1 = decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
        current_strategy: HlStrategyMode::Grid,
        current_preset: "grid_std",
        regime: MarketRegime::SustainedTrend,
        volatile_action: VolatileAction::MmDefensive,
        range_return_action: RangeReturnAction::GridStd,
        allow_mn: false,
        auto_entered_mn: false,
        mn_feasible: true,
        elapsed_since_last_switch_secs: Some(7_200),
        trend_to_directional_grid: true,
        auto_grid_width: true,
        atr_14_pct: Some(0.80),
        elapsed_since_last_grid_width_switch_secs: Some(5 * 3600),
        daily_switches_used: 0,
        max_daily_switches: 2,
    });
    assert_eq!(dec1, RegimeSwitchDecision::SwitchToDirectionalGrid);

    // 2. Range return from DirectionalGrid with auto_grid_width uses ATR-selected preset
    let dec2 = decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
        current_strategy: HlStrategyMode::DirectionalGrid,
        current_preset: "grid_std",
        regime: MarketRegime::Range,
        volatile_action: VolatileAction::DirectionalGrid,
        range_return_action: RangeReturnAction::GridStd,
        allow_mn: false,
        auto_entered_mn: false,
        mn_feasible: true,
        elapsed_since_last_switch_secs: Some(4_000),
        trend_to_directional_grid: true,
        auto_grid_width: true,
        atr_14_pct: Some(2.4),
        elapsed_since_last_grid_width_switch_secs: Some(5 * 3600),
        daily_switches_used: 1,
        max_daily_switches: 2,
    });
    assert_eq!(
        dec2,
        RegimeSwitchDecision::SwitchToGrid {
            preset_id: "grid_wide"
        }
    );

    // 3. Daily cap (2/2) blocks normal switches & ATR width adjustments...
    let blocked = decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
        current_strategy: HlStrategyMode::Grid,
        current_preset: "grid_std",
        regime: MarketRegime::Range,
        volatile_action: VolatileAction::DirectionalGrid,
        range_return_action: RangeReturnAction::GridStd,
        allow_mn: false,
        auto_entered_mn: false,
        mn_feasible: true,
        elapsed_since_last_switch_secs: Some(20_000),
        trend_to_directional_grid: true,
        auto_grid_width: true,
        atr_14_pct: Some(2.4),
        elapsed_since_last_grid_width_switch_secs: Some(20_000),
        daily_switches_used: 2,
        max_daily_switches: 2,
    });
    assert_eq!(blocked, RegimeSwitchDecision::NoChange);

    // ...except emergency CloseAndWait evacuation on VolatileCrash always bypasses daily cap
    let emergency = decide_auto_regime_switch_with_opts(&AutoRegimeDecisionInput {
        current_strategy: HlStrategyMode::Grid,
        current_preset: "grid_std",
        regime: MarketRegime::VolatileCrash,
        volatile_action: VolatileAction::CloseAndWait,
        range_return_action: RangeReturnAction::GridStd,
        allow_mn: false,
        auto_entered_mn: false,
        mn_feasible: true,
        elapsed_since_last_switch_secs: Some(10),
        trend_to_directional_grid: false,
        auto_grid_width: false,
        atr_14_pct: None,
        elapsed_since_last_grid_width_switch_secs: None,
        daily_switches_used: 2,
        max_daily_switches: 2,
    });
    assert_eq!(emergency, RegimeSwitchDecision::EvacuateToUsdc);
}

#[test]
fn auto_best_enforces_default_sample_thresholds_and_whitelist() {
    let cfg = AutoBestConfig {
        enabled: true,
        ..AutoBestConfig::default()
    };
    assert_eq!(cfg.min_elapsed_hours, 48);
    assert_eq!(cfg.min_fills, 10);
    assert_eq!(
        cfg.allowed_strategies,
        vec![
            "grid_std",
            "grid_wide",
            "grid_tight",
            "directional_grid",
            "auto_predict",
            "bb_reversion",
        ]
    );

    let lanes = vec![
        // High PnL but not in default whitelist (trend) -> excluded
        AutoBestLaneInput {
            lane_id: "l_trend".into(),
            display_name: "Trend SOL".into(),
            sim_strategy: "trend".into(),
            sim_symbol: "SOL".into(),
            pnl_pct: 12.0,
            max_drawdown_pct: 1.0,
            fills_count: 20,
            elapsed_secs: 60 * 3600,
        },
        // Whitelisted (bb_reversion) but only 9 fills (<10) -> excluded
        AutoBestLaneInput {
            lane_id: "l_low_fills".into(),
            display_name: "BB XRP".into(),
            sim_strategy: "bb_reversion".into(),
            sim_symbol: "XRP".into(),
            pnl_pct: 9.0,
            max_drawdown_pct: 1.0,
            fills_count: 9,
            elapsed_secs: 60 * 3600,
        },
        // Whitelisted (grid_tight) & 15 fills, but only 47h (<48h) -> excluded
        AutoBestLaneInput {
            lane_id: "l_young".into(),
            display_name: "Grid Tight SOL".into(),
            sim_strategy: "grid_tight".into(),
            sim_symbol: "SOL".into(),
            pnl_pct: 8.0,
            max_drawdown_pct: 1.0,
            fills_count: 15,
            elapsed_secs: 47 * 3600,
        },
        // Whitelisted (directional_grid), 12 fills, 50h -> qualifies & wins!
        AutoBestLaneInput {
            lane_id: "l_ok".into(),
            display_name: "DirGrid HYPE".into(),
            sim_strategy: "directional_grid".into(),
            sim_symbol: "HYPE".into(),
            pnl_pct: 4.5,
            max_drawdown_pct: 1.0,
            fills_count: 12,
            elapsed_secs: 50 * 3600,
        },
    ];

    let ev = evaluate_auto_best(
        &cfg,
        &lanes,
        HlStrategyMode::Grid,
        "grid_std",
        "SOL",
        200_000,
        0,
    );
    assert_eq!(ev.qualified_count, 1);
    assert!(ev.should_switch);
    assert_eq!(ev.best_candidate.as_ref().unwrap().sim_strategy, "directional_grid");
}

#[test]
fn calm_grid_selects_atr_width_and_rungs() {
    assert_eq!(resolve_calm_grid_atr_spec(Some(0.65)), ("grid_tight", 4.0, 8));
    assert_eq!(resolve_calm_grid_atr_spec(Some(1.50)), ("grid_std", 7.0, 10));
    assert_eq!(resolve_calm_grid_atr_spec(Some(2.60)), ("grid_wide", 12.0, 10));
    assert_eq!(resolve_calm_grid_atr_spec(None), ("grid_std", 7.0, 10));

    let eval_with_sol_wick = |sol_wick: f64| {
        let mut candles = HashMap::new();
        let mut markets = HashMap::new();
        for &coin in MONITORED_HL_COINS {
            let (osc_amp, wick) = if coin == "SOL" {
                (0.10, sol_wick)
            } else {
                (0.04, 0.20)
            };
            let mut bars = Vec::with_capacity(185);
            for i in 0..185 {
                let osc = if i % 2 == 0 { osc_amp } else { -osc_amp };
                let close = 100.0 + osc;
                bars.push(HlCandle {
                    open_time_ms: i as u64 * 3_600_000,
                    high: close + wick,
                    low: close - wick,
                    close,
                });
            }
            let last_c = bars.last().unwrap().close;
            candles.insert(coin.to_string(), bars);
            markets.insert(
                coin.to_string(),
                HlAssetMarket {
                    coin: coin.to_string(),
                    asset_index: 0,
                    sz_decimals: 2,
                    max_leverage: 20,
                    mark_px: last_c,
                    mid_px: last_c,
                    funding_1h: 0.0,
                    funding_apr_pct: 5.0,
                    day_ntl_vlm: 100_000_000.0,
                },
            );
        }
        evaluate_auto_predict(&markets, &candles, &HlStrategyParams::default())
    };

    let low = eval_with_sol_wick(0.20);
    assert_eq!(low.phase, "CALM_GRID");
    let bg_low = low.best_grid.as_ref().unwrap();
    assert_eq!(bg_low.coin, "SOL");
    assert_eq!(bg_low.preset_id, "grid_tight");
    assert!((bg_low.half_pct - 4.0).abs() < 1e-9);
    assert_eq!(bg_low.rungs, 8);
    assert!(bg_low.atr_14_pct < 1.0);

    let mid = eval_with_sol_wick(0.65);
    assert_eq!(mid.phase, "CALM_GRID");
    let bg_mid = mid.best_grid.as_ref().unwrap();
    assert_eq!(bg_mid.coin, "SOL");
    assert_eq!(bg_mid.preset_id, "grid_std");
    assert!((bg_mid.half_pct - 7.0).abs() < 1e-9);
    assert_eq!(bg_mid.rungs, 10);
    assert!((1.0..=2.0).contains(&bg_mid.atr_14_pct));

    let wide = eval_with_sol_wick(1.25);
    assert_eq!(wide.phase, "CALM_GRID");
    let bg_wide = wide.best_grid.as_ref().unwrap();
    assert_eq!(bg_wide.coin, "SOL");
    assert_eq!(bg_wide.preset_id, "grid_wide");
    assert!((bg_wide.half_pct - 12.0).abs() < 1e-9);
    assert_eq!(bg_wide.rungs, 10);
    assert!(bg_wide.atr_14_pct > 2.0);
}

#[test]
fn legacy_json_deserializes_strategy_structs_without_new_fields() {
    let legacy_params: HlStrategyParams =
        serde_json::from_str(r#"{"auto_predict_min_er": 0.45, "auto_predict_calm_hours": 10}"#)
            .unwrap();
    assert!((legacy_params.auto_predict_min_er - 0.45).abs() < 1e-9);
    assert_eq!(legacy_params.auto_predict_calm_hours, 10);
    assert!(legacy_params.auto_predict_allow_directional_grid);

    let legacy_best: AutoBestConfig = serde_json::from_str(
        r#"{"enabled": true, "min_elapsed_hours": 24, "min_fills": 6}"#,
    )
    .unwrap();
    assert!(legacy_best.enabled);
    assert_eq!(
        legacy_best.allowed_strategies.len(),
        DEFAULT_AUTO_BEST_ALLOWED_STRATEGIES.len()
    );
    assert!(legacy_best.is_strategy_allowed("grid_std"));

    let legacy_assess: AutoPredictAssessment = serde_json::from_str(
        r#"{
            "phase": "CALM_GRID",
            "phase_label": "calm",
            "calm_hours": 8,
            "calm_hours_required": 8,
            "avg_er_24": 0.15,
            "btc_calm": true,
            "best_trend": null,
            "best_grid": {
                "coin": "SOL",
                "grid_score": 3.2,
                "zigzag_24_pct": 4.0,
                "er_24": 0.2,
                "mark_px": 150.0
            },
            "reason": "legacy",
            "coins": []
        }"#,
    )
    .unwrap();
    let bg = legacy_assess.best_grid.as_ref().unwrap();
    assert_eq!(bg.coin, "SOL");
    assert_eq!(bg.preset_id, "");
    assert_eq!(bg.rungs, 0);
    assert!(legacy_assess.best_directional_grid.is_none());
}
