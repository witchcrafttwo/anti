use std::{collections::HashMap, fs};

use super::*;

#[test]
fn grid_lanes_can_compare_ai_and_standard_independently_of_live_mode() {
    let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 10_000);
    let standard = sim.add_lane(
        "grid_std", "SOL", 100.0, 2, true, None, SimGridPlacementMode::Standard, 10_000,
    ).unwrap();
    let ai = sim.add_lane(
        "grid_std", "SOL", 100.0, 2, true, None, SimGridPlacementMode::Ai, 10_000,
    ).unwrap();
    assert!(sim.uses_ai_placement(GridPlacementMode::Standard));
    let markets = HashMap::from([("SOL".to_string(), mk_market("SOL", 100.0))]);
    let mut advice = HashMap::new();
    sim.on_tick(
        10_001, &markets, &HashMap::new(), &HashMap::new(), &CrashShieldConfig::default(),
        &HashMap::new(), &HlStrategyParams::default(), None, &advice, Some(GridPlacementMode::Standard),
    );
    let snapshot = sim.build_snapshot(10_001, &markets);
    let standard_before = snapshot.lanes.iter().find(|lane| lane.id == standard).unwrap();
    let ai_before = snapshot.lanes.iter().find(|lane| lane.id == ai).unwrap();
    assert!(ai_before.status_note.contains("配置案を待機中"));
    assert!(standard_before.quote_summary.contains("93.00"));

    let range = serde_json::from_value(serde_json::json!({
        "buy_width_multiplier": 0.8, "sell_width_multiplier": 1.1,
    })).unwrap();
    advice.insert("SOL".to_string(), range);
    sim.on_tick(
        10_002, &markets, &HashMap::new(), &HashMap::new(), &CrashShieldConfig::default(),
        &HashMap::new(), &HlStrategyParams::default(), None, &advice, Some(GridPlacementMode::Standard),
    );
    let encoded = serde_json::to_string(&sim).unwrap();
    let restored: HlPaperSimulator = serde_json::from_str(&encoded).unwrap();
    let snapshot = restored.build_snapshot(10_002, &markets);
    let standard_after = snapshot.lanes.iter().find(|lane| lane.id == standard).unwrap();
    let ai_after = snapshot.lanes.iter().find(|lane| lane.id == ai).unwrap();
    assert_eq!(standard_after.grid_placement, SimGridPlacementMode::Standard);
    assert_eq!(standard_after.quote_summary, standard_before.quote_summary);
    assert_eq!(ai_after.grid_placement, SimGridPlacementMode::Ai);
    assert!(ai_after.quote_summary.contains("94.40"));

    sim.reset_lane(&ai, 10_003).unwrap();
    sim.on_tick(
        10_003, &markets, &HashMap::new(), &HashMap::new(), &CrashShieldConfig::default(),
        &HashMap::new(), &HlStrategyParams::default(), None, &advice, None,
    );
    let snapshot = sim.build_snapshot(10_003, &markets);
    let ai_when_disabled = snapshot.lanes.iter().find(|lane| lane.id == ai).unwrap();
    assert_eq!(ai_when_disabled.grid_placement, SimGridPlacementMode::Ai);
    assert_eq!(ai_when_disabled.quote_summary, standard_before.quote_summary);
}

#[test]
fn mm_lanes_apply_ai_quotes_and_baskets_accept_the_placement_preference() {
    let mut simulator = HlPaperSimulator::new(HlSimConfig::default(), 20_000);
    let standard = simulator.add_lane(
        "mm_std", "SOL", 100.0, 2, false, None, SimGridPlacementMode::Standard, 20_000,
    ).unwrap();
    let ai = simulator.add_lane(
        "mm_std", "SOL", 100.0, 2, false, None, SimGridPlacementMode::Ai, 20_000,
    ).unwrap();
    for strategy in ["market_neutral", "short_term_reversal"] {
        let lane = simulator.add_lane(
            strategy, "BTC", 100.0, 2, false, None, SimGridPlacementMode::Ai, 20_000,
        ).unwrap();
        assert_eq!(simulator.get_lane_spec(&lane).unwrap().grid_placement, SimGridPlacementMode::Ai);
    }
    let markets = HashMap::from([("SOL".to_string(), mk_market("SOL", 100.0))]);
    let range = serde_json::from_value(serde_json::json!({
        "buy_width_multiplier": 0.8, "sell_width_multiplier": 1.2,
    })).unwrap();
    let advice = HashMap::from([("SOL".to_string(), range)]);
    simulator.on_tick(
        20_001, &markets, &HashMap::new(), &HashMap::new(), &CrashShieldConfig::default(),
        &HashMap::new(), &HlStrategyParams::default(), None, &advice, Some(GridPlacementMode::Standard),
    );
    let mm_quotes = |id: &str| {
        let lane = simulator.lanes.iter().find(|lane| lane.spec.id == id).unwrap();
        let SimLaneEngine::Mm(mm) = &lane.engine else { panic!("Expected an MM lane") };
        (mm.bid_px.unwrap(), mm.ask_px.unwrap())
    };
    let (rule_bid, rule_ask) = mm_quotes(&standard);
    let (ai_bid, ai_ask) = mm_quotes(&ai);
    assert!((ai_bid - (100.0 - (100.0 - rule_bid) * 0.8)).abs() < 1e-9);
    assert!((ai_ask - (100.0 + (rule_ask - 100.0) * 1.2)).abs() < 1e-9);
}
use super::account::{SimMnPosition, SimSingleAssetAccount};
use super::lanes_core::{SimCashCarryLane, SimGridLane, SimMnLane};
use super::lanes_directional::SimAutoPredictLane;
use crate::{
    client::{HlAssetMarket, HlCandle},
    config::MONITORED_HL_COINS,
    strategies::GridDirectionBias,
};


fn mk_market(coin: &str, px: f64) -> HlAssetMarket {
    HlAssetMarket {
        coin: coin.to_string(),
        asset_index: 0,
        sz_decimals: 2,
        max_leverage: 20,
        mark_px: px,
        mid_px: px,
        funding_1h: 0.0000125,
        funding_apr_pct: 10.95,
        day_ntl_vlm: 100_000_000.0,
    }
}

#[test]
fn paper_sim_executes_roundtrip_profit_on_oscillating_price() {
    let mut sim = HlPaperSimulator::new(
        HlSimConfig {
            capital_usd: 100.0,
            symbol: "SOL".to_string(),
            mm_leverage: 5,
            mn_leverage: 2,
        },
        1_000_000,
    );
    let empty_candles = HashMap::new();
    let empty_hist = HashMap::new();
    let shield_cfg = CrashShieldConfig::default();
    let mut vm = HashMap::new();
    vm.insert("SOL".to_string(), (0.002, 0.0));
    let prices = [100.0, 99.5, 100.0, 100.5, 100.0, 99.5, 100.0];
    for (i, &px) in prices.iter().enumerate() {
        let mut m = HashMap::new();
        m.insert("SOL".to_string(), mk_market("SOL", px));
        sim.on_tick(
            1_000_000 + (i as u64) * 60,
            &m,
            &vm,
            &empty_hist,
            &shield_cfg,
            &empty_candles,
            &HlStrategyParams::default(),
            None,
            &HashMap::new(),
            Some(GridPlacementMode::Standard),
        );
    }
    let mut m = HashMap::new();
    m.insert("SOL".to_string(), mk_market("SOL", 100.0));
    let snap = sim.build_snapshot(1_000_600, &m);
    assert_eq!(snap.lanes.len(), 4);
    let mm_std = &snap.lanes[1];
    assert!(mm_std.fills_count >= 2);
    assert!(mm_std.realized_pnl_usd > 0.0);
    assert!(mm_std.fees_usd > 0.0);
}

#[test]
fn paper_sim_reset_updates_capital_cleanly() {
    let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_000);
    sim.reset_with(
        HlSimConfig {
            capital_usd: 250.0,
            symbol: "ETH".to_string(),
            mm_leverage: 3,
            mn_leverage: 2,
        },
        2_000,
    );
    let snap = sim.build_snapshot(2_010, &HashMap::new());
    assert!((snap.capital_usd - 250.0).abs() < 1e-9);
    assert_eq!(snap.symbol, "ETH");
    assert_eq!(snap.mm_leverage, 3);
    assert!((snap.lanes[0].equity_usd - 250.0).abs() < 1e-9);
}

#[test]
fn custom_lanes_support_add_update_reset_delete_and_trend_execution() {
    let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 10_000);
    assert_eq!(sim.build_snapshot(10_000, &HashMap::new()).lanes.len(), 4);

    // Add custom BTC Trend Breakout lane + ETH Wide Grid lane
    let trend_id = sim
        .add_lane("trend", "BTC", 200.0, 2, false, Some("BTC順張り".to_string()), SimGridPlacementMode::Inherit, 10_010)
        .unwrap();
    let grid_id = sim
        .add_lane("grid_wide", "ETH", 300.0, 2, true, None, SimGridPlacementMode::Inherit, 10_020)
        .unwrap();
    let snap = sim.build_snapshot(10_020, &HashMap::new());
    assert_eq!(snap.lanes.len(), 6);
    assert_eq!(snap.lanes[4].name, "BTC順張り");
    assert_eq!(snap.lanes[5].strategy, "grid_wide");

    // Feed 1h candles + completed breakout bar (ER12 >= 0.40) so custom Trend lane enters LONG!
    let mut candles_map = HashMap::new();
    let mut btc_bars = Vec::new();
    for _ in 0..24 {
        btc_bars.push(HlCandle {
            open_time_ms: 0,
            high: 53_000.0,
            low: 51_000.0,
            close: 52_000.0,
        });
    }
    btc_bars.push(HlCandle {
        open_time_ms: 0,
        high: 53_600.0,
        low: 52_000.0,
        close: 53_400.0,
    });
    btc_bars.push(HlCandle {
        open_time_ms: 0,
        high: 53_600.0,
        low: 53_200.0,
        close: 53_500.0,
    });
    candles_map.insert("BTC".to_string(), btc_bars);
    let mut mkts = HashMap::new();
    mkts.insert("BTC".to_string(), mk_market("BTC", 53_500.0));
    mkts.insert("ETH".to_string(), mk_market("ETH", 1_600.0));
    sim.on_tick(
        10_030,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles_map,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let snap2 = sim.build_snapshot(10_030, &mkts);
    let t_lane = snap2.lanes.iter().find(|l| l.id == trend_id).unwrap();
    assert_eq!(t_lane.fills_count, 1);
    assert!(t_lane.position_summary.contains("BTC L"));

    // Reset ONLY trend lane -> other lanes stay untouched
    sim.reset_lane(&trend_id, 10_100).unwrap();
    let snap3 = sim.build_snapshot(10_100, &mkts);
    let t_reset = snap3.lanes.iter().find(|l| l.id == trend_id).unwrap();
    assert_eq!(t_reset.fills_count, 0);
    assert!((t_reset.equity_usd - 200.0).abs() < 1e-6);

    // Update ETH grid lane to SOL mm_defensive $150 3x
    sim.update_lane(
        &grid_id,
        Some("mm_defensive".to_string()),
        Some("SOL".to_string()),
        Some(150.0),
        Some(3),
        Some(true),
        Some("SOL防御テスト".to_string()),
        None,
        10_200,
    )
    .unwrap();
    let snap4 = sim.build_snapshot(10_200, &mkts);
    let edited = snap4.lanes.iter().find(|l| l.id == grid_id).unwrap();
    assert_eq!(edited.name, "SOL防御テスト");
    assert_eq!(edited.symbol, "SOL");
    assert_eq!(edited.leverage, 3);
    assert!((edited.capital_usd - 150.0).abs() < 1e-6);

    // Remove lane cleanly
    sim.remove_lane(&grid_id).unwrap();
    assert_eq!(sim.build_snapshot(10_200, &mkts).lanes.len(), 5);
}

#[test]
fn simulator_disk_roundtrip_preserves_grid_rungs_and_custom_lanes_across_restart() {
    let mut sim = HlPaperSimulator::new(
        HlSimConfig {
            capital_usd: 100.0,
            symbol: "SOL".to_string(),
            mm_leverage: 3,
            mn_leverage: 2,
        },
        1_700_000_000,
    );
    let trend_id = sim
        .add_lane(
            "trend",
            "BTC",
            250.0,
            2,
            false,
            Some("カスタムBTC順張り".to_string()),
            SimGridPlacementMode::Inherit,
            1_700_000_010,
        )
        .unwrap();
    let fr_id = sim
        .add_lane(
            "funding",
            "ETH",
            150.0,
            2,
            false,
            Some("ETH金利枠".to_string()),
            SimGridPlacementMode::Inherit,
            1_700_000_020,
        )
        .unwrap();

    // Tick prices so SimGridLane populates its BTreeMap<usize, SimGridOrder> rungs & fills!
    let mut mkts = HashMap::new();
    mkts.insert("SOL".to_string(), mk_market("SOL", 100.0));
    mkts.insert("BTC".to_string(), mk_market("BTC", 50_000.0));
    mkts.insert("ETH".to_string(), mk_market("ETH", 1_500.0));
    let mut vm = HashMap::new();
    vm.insert("SOL".to_string(), (0.002, 0.0));
    sim.on_tick(
        1_700_000_100,
        &mkts,
        &vm,
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &HashMap::new(),
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    mkts.insert("SOL".to_string(), mk_market("SOL", 98.0));
    sim.on_tick(
        1_700_000_200,
        &mkts,
        &vm,
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &HashMap::new(),
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );

    let before = sim.build_snapshot(1_700_000_200, &mkts);
    assert_eq!(before.lanes.len(), 6);
    assert!(before.lanes[0].fills_count >= 1);

    // Save to disk and reload as if Docker restarted
    let tmp_path = std::env::temp_dir().join(format!(
        "hl_sim_roundtrip_{}.json",
        std::process::id()
    ));
    sim.save_to_disk(&tmp_path).unwrap();
    let reloaded = HlPaperSimulator::load_or_default(
        &tmp_path,
        HlSimConfig::default(),
        1_700_099_999, // Different restart timestamp — must NOT overwrite started_at_unix!
    );
    let _ = fs::remove_file(&tmp_path);

    let after = reloaded.build_snapshot(1_700_000_200, &mkts);
    assert_eq!(after.started_at_unix, 1_700_000_000);
    assert_eq!(after.lanes.len(), 6);
    assert_eq!(after.lanes[0].fills_count, before.lanes[0].fills_count);
    assert!((after.lanes[0].equity_usd - before.lanes[0].equity_usd).abs() < 1e-9);
    assert_eq!(
        after.lanes.iter().find(|l| l.id == trend_id).unwrap().name,
        "カスタムBTC順張り"
    );
    assert_eq!(
        after.lanes.iter().find(|l| l.id == fr_id).unwrap().name,
        "ETH金利枠"
    );
}

#[test]
fn macro_trend_sim_lane_enters_short_profits_on_downtrend_and_roundtrips() {
    let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_700_000_000);
    let mt_id = sim
        .add_lane(
            "macro_trend",
            "BTC",
            200.0,
            5, // should clamp to MAX_HL_MACRO_TREND_LEVERAGE (3)
            false,
            Some("長期BTCテスト".to_string()),
            SimGridPlacementMode::Inherit,
            1_700_000_000,
        )
        .unwrap();
    assert_eq!(sim.required_candle_min_bars("BTC"), 338);

    // 350h downtrend bars (-0.06%/h => ~-10% 7d / -19% 14d)
    let mut bars = Vec::with_capacity(350);
    let mut px = 60_000.0;
    for _ in 0..350 {
        px *= 0.9994;
        bars.push(HlCandle { open_time_ms: 0, high: px * 1.004, low: px * 0.996, close: px });
    }
    let mut candles = HashMap::new();
    candles.insert("BTC".to_string(), bars);
    let mut mkts = HashMap::new();
    mkts.insert("BTC".to_string(), mk_market("BTC", px));

    sim.on_tick(
        1_700_000_100,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    // Price drops another 5% -> SHORT should profit cleanly!
    mkts.insert("BTC".to_string(), mk_market("BTC", px * 0.95));
    sim.on_tick(
        1_700_000_200,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );

    let snap = sim.build_snapshot(1_700_000_200, &mkts);
    let lane = snap.lanes.iter().find(|l| l.id == mt_id).unwrap();
    assert_eq!(lane.leverage, 3);
    assert!(lane.position_summary.contains("BTC S"));
    assert!(lane.pnl_usd > 10.0);

    let json = serde_json::to_string(&sim).unwrap();
    let reloaded: HlPaperSimulator = serde_json::from_str(&json).unwrap();
    let snap2 = reloaded.build_snapshot(1_700_000_200, &mkts);
    let lane2 = snap2.lanes.iter().find(|l| l.id == mt_id).unwrap();
    assert!((lane2.equity_usd - lane.equity_usd).abs() < 1e-9);

    // Sudden +7.5% short squeeze off trough (0.95 -> 1.02125) triggers trailing brake + 6h cooldown
    mkts.insert("BTC".to_string(), mk_market("BTC", px * 0.95 * 1.075));
    sim.on_tick(
        1_700_000_300,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let snap3 = sim.build_snapshot(1_700_000_300, &mkts);
    let lane3 = snap3.lanes.iter().find(|l| l.id == mt_id).unwrap();
    assert_eq!(lane3.position_summary, "建玉なし");
    assert!(lane3.status_note.contains("ブレーキ"));

    // Still in 6h cooldown 100s later -> must stay flat even though 7d/14d bars are still down
    sim.on_tick(
        1_700_000_400,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let snap4 = sim.build_snapshot(1_700_000_400, &mkts);
    let lane4 = snap4.lanes.iter().find(|l| l.id == mt_id).unwrap();
    assert_eq!(lane4.position_summary, "建玉なし");
    assert!(lane4.status_note.contains("冷却中"));
}

#[test]
fn wick_dip_bb_and_pair_sim_lanes_execute_and_roundtrip_cleanly() {
    let mut sim = HlPaperSimulator::new(HlSimConfig::default(), 1_700_000_000);
    let wick_id = sim
        .add_lane("wick_catcher", "SOL", 200.0, 2, false, None, SimGridPlacementMode::Inherit, 1_700_000_000)
        .unwrap();
    let dip_id = sim
        .add_lane("dip_buyer", "ETH", 200.0, 2, false, None, SimGridPlacementMode::Inherit, 1_700_000_000)
        .unwrap();
    let bb_id = sim
        .add_lane("bb_reversion", "DOGE", 200.0, 2, false, None, SimGridPlacementMode::Inherit, 1_700_000_000)
        .unwrap();
    let pair_id = sim
        .add_lane("pair_trade", "ETH", 200.0, 2, false, None, SimGridPlacementMode::Inherit, 1_700_000_000)
        .unwrap();
    assert!(sim.required_candle_min_bars("ETH") >= 74);
    assert!(sim.required_candle_min_bars("BTC") >= 74);

    let mut candles = HashMap::new();
    // SOL flash plunge (-5%) for WickCatcher
    candles.insert(
        "SOL".to_string(),
        vec![
            HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
            HlCandle { open_time_ms: 0, high: 101.0, low: 99.0, close: 100.0 },
            HlCandle { open_time_ms: 0, high: 100.0, low: 94.0, close: 95.0 },
        ],
    );
    // ETH & BTC tight pair history (80h), then ETH dips 6% vs BTC for PairTrade
    let mut eth_c = Vec::new();
    let mut btc_c = Vec::new();
    for i in 0..80 {
        let b = 50_000.0;
        let e = if i % 2 == 0 { 1506.0 } else { 1494.0 };
        btc_c.push(HlCandle { open_time_ms: 0, high: b + 50.0, low: b - 50.0, close: b });
        eth_c.push(HlCandle { open_time_ms: 0, high: e + 3.0, low: e - 3.0, close: e });
    }
    candles.insert("ETH".to_string(), eth_c);
    candles.insert("BTC".to_string(), btc_c);
    // DOGE oversold BB bars inside choppy range (15 alternating 0.1005/0.0995 + 10 down -> ER24 < 0.35, RSI <= 32, px < lower_bb)
    let mut doge_c = Vec::new();
    for i in 0..15 {
        let p = if i % 2 == 0 { 0.1005 } else { 0.0995 };
        doge_c.push(HlCandle { open_time_ms: 0, high: p + 0.0003, low: p - 0.0003, close: p });
    }
    for k in 1..=10 {
        let p = 0.1000 - (k as f64) * 0.00025;
        doge_c.push(HlCandle { open_time_ms: 0, high: p + 0.0002, low: p - 0.0002, close: p });
    }
    doge_c.push(HlCandle { open_time_ms: 0, high: 0.0975, low: 0.0968, close: 0.0970 });
    candles.insert("DOGE".to_string(), doge_c);

    let mut mkts = HashMap::new();
    mkts.insert("SOL".to_string(), mk_market("SOL", 95.0)); // -5% -> triggers WickCatcher
    mkts.insert("ETH".to_string(), mk_market("ETH", 1420.0)); // z < -2 -> triggers PairTrade LONG ETH / SHORT BTC
    mkts.insert("BTC".to_string(), mk_market("BTC", 50_000.0));
    mkts.insert("DOGE".to_string(), mk_market("DOGE", 0.0960)); // < lower BB -> triggers BbReversion LONG

    sim.on_tick(
        1_700_000_100,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );

    let snap = sim.build_snapshot(1_700_000_100, &mkts);
    let w = snap.lanes.iter().find(|l| l.id == wick_id).unwrap();
    let d = snap.lanes.iter().find(|l| l.id == dip_id).unwrap();
    let b = snap.lanes.iter().find(|l| l.id == bb_id).unwrap();
    let p = snap.lanes.iter().find(|l| l.id == pair_id).unwrap();
    assert!(w.position_summary.contains("SOL L"));
    assert_eq!(d.position_summary, "建玉なし"); // ETH < EMA60 -> DipBuyer safely blocked falling knife!
    assert!(b.position_summary.contains("DOGE L"));
    assert!(p.position_summary.contains("ETH L") && p.position_summary.contains("BTC S"));

    // JSON persistence roundtrip
    let json = serde_json::to_string(&sim).unwrap();
    let reloaded: HlPaperSimulator = serde_json::from_str(&json).unwrap();
    let snap2 = reloaded.build_snapshot(1_700_000_100, &mkts);
    assert_eq!(snap2.lanes.len(), snap.lanes.len());
    assert_eq!(
        snap2.lanes.iter().find(|l| l.id == pair_id).unwrap().position_summary,
        p.position_summary
    );

    // Bulk populate_all_plans adds all remaining plan x coin combinations up to 98 and is idempotent
    let added1 = sim.populate_all_plans(200.0, 2, 1_700_000_500).unwrap();
    assert!(added1 > 80);
    assert_eq!(sim.lanes.len(), 98);
    assert!(sim.has_ai_committee_lane());
    let added2 = sim.populate_all_plans(200.0, 2, 1_700_000_600).unwrap();
    assert_eq!(added2, 0);
    assert_eq!(sim.lanes.len(), 98);
}

#[test]
fn auto_predict_sim_lane_enters_trend_breakout_and_exits_on_trailing_stop() {
    let mut candles = HashMap::new();
    let mut mkts = HashMap::new();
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
                100.0 + if i % 2 == 0 { 0.7 } else { -0.7 }
            };
            bars.push(HlCandle {
                open_time_ms: 0,
                high: close + 0.25,
                low: close - 0.25,
                close,
            });
        }
        let last_c = bars.last().unwrap().close;
        let px = if coin == "SOL" { last_c + 0.2 } else { last_c };
        candles.insert(coin.to_string(), bars);
        mkts.insert(coin.to_string(), mk_market(coin, px));
    }

    let params = HlStrategyParams::default();
    let mut lane = SimAutoPredictLane::new(200.0);
    let entered = lane.on_tick(1_700_100_000, 2, &mkts, &candles, &params, SimGridAdvice::default());
    assert!(entered);
    assert_eq!(lane.active_sub_mode, "trend");
    assert_eq!(lane.active_coin.as_deref(), Some("SOL"));
    assert!(lane.qty > 0.0);

    let entry_px = lane.avg_entry;
    mkts.insert("SOL".to_string(), mk_market("SOL", entry_px * 1.12));
    lane.on_tick(1_700_100_060, 2, &mkts, &candles, &params, SimGridAdvice::default());
    assert_eq!(lane.active_sub_mode, "trend");

    mkts.insert("SOL".to_string(), mk_market("SOL", entry_px * 1.04));
    let exited = lane.on_tick(1_700_100_120, 2, &mkts, &candles, &params, SimGridAdvice::default());
    assert!(exited);
    assert_eq!(lane.active_sub_mode, "cash");
    assert!(lane.realized_pnl_usd > 0.0);
}

#[test]
fn auto_predict_grid_keeps_fixed_step_and_guards_non_positive_close() {
    let mut lane = SimAutoPredictLane::new(200.0);
    lane.active_sub_mode = "grid".to_string();
    lane.active_coin = Some("SOL".to_string());
    lane.init_calm_grid(100.0, 200.0);
    assert_eq!(lane.grid_rungs, 8);
    assert_eq!(lane.grid_levels.len(), 8);

    // Removing half the levels must keep grid_rungs fixed at 8
    lane.grid_levels.truncate(3);
    assert_eq!(lane.grid_rungs, 8);

    // Non-positive close price must refuse to clear an open position
    lane.apply_fill(true, 1.0, 100.0, false);
    assert!(!lane.close_active(0.0));
    assert!((lane.qty - 1.0).abs() < 1e-12);
    assert!(lane.close_active(100.0));
    assert!(lane.qty.abs() < 1e-12);
    assert_eq!(lane.grid_rungs, 0);
}

#[test]
fn single_asset_account_applies_taker_slippage_and_forced_liquidation() {
    let mut acc = SimSingleAssetAccount::new(100.0);
    acc.fill(true, 2.0, 100.0, true);
    // 5 bps worse entry for taker buy
    assert!((acc.avg_entry - 100.05).abs() < 1e-9);
    assert!(acc.fees_usd > 0.0);

    // Severe crash drives equity <= 0 -> triggers forced liquidation & clamps cash >= 0
    assert!(acc.mark_and_check_sl(10.0));
    assert!(acc.qty.abs() < 1e-12);
    assert_eq!(acc.stop_loss_count, 1);
    assert!(acc.cash_usd >= 0.0);
}

#[test]
fn mn_funding_settles_on_utc_hour_boundaries_without_multi_hour_extrapolation() {
    let mut mn = SimMnLane::new(200.0);
    mn.positions.insert(
        "ETH".to_string(),
        SimMnPosition {
            qty: 1.0,
            entry_px: 2000.0,
        },
    );
    // 00:55 UTC
    let t0 = 1_700_002_500;
    let mut mkts = HashMap::new();
    let mut eth = mk_market("ETH", 2000.0);
    eth.funding_1h = 0.001; // +0.1%/h
    mkts.insert("ETH".to_string(), eth);

    // Initialize hour boundary on first call -> 0 funding
    mn.apply_hourly_funding(t0, &mkts);
    assert_eq!(mn.funding_pnl_usd, 0.0);

    // 01:02 UTC (only 7 minutes later, crossed UTC :00 boundary!) -> settles 1h funding (-$2.0)
    mn.apply_hourly_funding(t0 + 420, &mkts);
    assert!((mn.funding_pnl_usd - (-2.0)).abs() < 1e-6);

    // 01:45 UTC (same hour) -> no duplicate settlement
    mn.apply_hourly_funding(t0 + 3000, &mkts);
    assert!((mn.funding_pnl_usd - (-2.0)).abs() < 1e-6);
}

#[test]
fn cash_carry_sim_preserves_equity_on_price_surge_and_collects_funding() {
    let mut cc = SimCashCarryLane::new(200.0);
    let params = HlStrategyParams::default();
    let mut mkt = mk_market("HYPE", 50.0);
    mkt.funding_1h = 0.0005; // +0.05%/h
    mkt.funding_apr_pct = 43.8; // > 12% entry threshold
    let t0 = 1_700_000_000;
    assert!(cc.on_tick(t0, &mkt, 2, &params));
    assert!(cc.spot_qty > 0.0);
    assert!((cc.spot_qty + cc.perp_qty).abs() < 1e-12);

    // Price surges +20% to $60 and crosses 1h boundary -> Spot gain offsets Perp loss + FR profit accrued
    mkt.mark_px = 60.0;
    mkt.mid_px = 60.0;
    assert!(cc.on_tick(t0 + 3600, &mkt, 2, &params));
    assert!(cc.spot_qty > 0.0, "Spot+Perp carry must remain open through hedged rally");
    let eq = cc.equity_at(60.0);
    assert!(eq > 199.5 && eq < 205.0, "expected delta-neutral equity near 200, got {eq}");
    assert!(cc.funding_pnl_usd > 0.0);
}

#[test]
fn directional_grid_sim_never_opens_short_when_above_ema168() {
    let mut g = SimGridLane::new_directional(200.0, 7.0, 10);
    let params = HlStrategyParams::default();
    let candles: Vec<HlCandle> = (0..180)
        .map(|_| HlCandle {
            open_time_ms: 0,
            high: 90.5,
            low: 89.5,
            close: 90.0,
        })
        .collect();
    // Mid at 100.0 >> EMA168 (90.0) -> LongOnly
    assert!(g.on_price(100.0, 200.0, 2, false, false, Some(&candles), &params, None));
    assert_eq!(g.active_bias, Some(GridDirectionBias::LongOnly));
    assert!(g.orders.values().all(|o| o.is_buy));
    // Rally up while flat must not open a short
    g.on_price(106.0, 200.0, 2, false, false, Some(&candles), &params, None);
    assert!(g.acc.qty >= 0.0);
    // Dip fills buy -> adds TP sell -> rally takes profit and never goes short
    g.on_price(97.0, 200.0, 2, false, false, Some(&candles), &params, None);
    assert!(g.acc.qty > 0.0);
    g.on_price(105.0, 200.0, 2, false, false, Some(&candles), &params, None);
    assert!(g.acc.qty >= -1e-12);
}

#[test]
fn auto_predict_sim_runs_directional_grid_and_soft_unwinds_before_20m_timeout() {
    let mut candles = HashMap::new();
    let mut mkts = HashMap::new();
    for &coin in MONITORED_HL_COINS {
        let mut bars = Vec::with_capacity(185);
        for i in 0..185 {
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
        mkts.insert(coin.to_string(), mk_market(coin, last_c - 0.1));
    }

    let params = HlStrategyParams::default();
    let mut lane = SimAutoPredictLane::new(200.0);
    let t0 = 1_700_200_000u64;
    assert!(lane.on_tick(t0, 2, &mkts, &candles, &params, SimGridAdvice::default()));
    assert_eq!(lane.active_sub_mode, "directional_grid");
    assert_eq!(lane.grid_bias, Some(GridDirectionBias::LongOnly));
    assert!((lane.grid_half_pct - 7.0).abs() < 1e-9);
    assert!(lane.grid_levels.iter().all(|o| o.is_buy));

    // Small pullback (-1.6%) fills a LongOnly buy rung while staying within EMA168 uptrend
    let active_coin = lane.active_coin.clone().unwrap();
    let center = lane.grid_center;
    mkts.insert(active_coin.clone(), mk_market(&active_coin, center * 0.984));
    assert!(lane.on_tick(t0 + 60, 2, &mkts, &candles, &params, SimGridAdvice::default()));
    assert!(lane.qty > 0.0);

    // Sudden BTC -4.0% drop leaves DIRECTIONAL_GRID -> starts 20m Reduce-Only Maker soft unwind
    let btc_last = candles.get("BTC").unwrap().last().unwrap().close;
    mkts.insert("BTC".to_string(), mk_market("BTC", btc_last * 0.96));
    assert!(lane.on_tick(t0 + 120, 2, &mkts, &candles, &params, SimGridAdvice::default()));
    assert_eq!(lane.active_sub_mode, "unwinding");
    assert!(lane.qty > 0.0);
    let maker_target = lane.unwind_maker_px;
    assert!(maker_target > 0.0);

    // Price rebounds to Maker unwind target inside 20m -> closes as Maker cleanly to cash
    mkts.insert(active_coin.clone(), mk_market(&active_coin, maker_target * 1.001));
    assert!(lane.on_tick(t0 + 180, 2, &mkts, &candles, &params, SimGridAdvice::default()));
    assert_eq!(lane.active_sub_mode, "cash");
    assert!(lane.qty.abs() < 1e-12);

    // Verify 20m timeout fallback forces Taker IOC close when Maker does not fill
    let mut timeout_lane = SimAutoPredictLane::new(200.0);
    timeout_lane.active_sub_mode = "unwinding".to_string();
    timeout_lane.active_coin = Some(active_coin.clone());
    timeout_lane.qty = 1.0;
    timeout_lane.avg_entry = 125.0;
    timeout_lane.grid_start_equity = 200.0;
    timeout_lane.unwind_started_unix = t0;
    timeout_lane.unwind_maker_px = 140.0;
    for &c in MONITORED_HL_COINS {
        if let Some(m) = mkts.get_mut(c) {
            m.mark_px = 125.0;
            m.mid_px = 125.0;
        }
    }
    timeout_lane.on_tick(t0 + 1_199, 2, &mkts, &candles, &params, SimGridAdvice::default());
    assert_eq!(timeout_lane.active_sub_mode, "unwinding");
    assert!(timeout_lane.on_tick(t0 + 1_200, 2, &mkts, &candles, &params, SimGridAdvice::default()));
    assert_eq!(timeout_lane.active_sub_mode, "cash");
    assert!(timeout_lane.qty.abs() < 1e-12);
    let _ = active_coin;
}

#[test]
fn auto_predict_calm_grid_adapts_width_and_rungs_and_loads_legacy_json() {
    // Small capital falls back cleanly across 10 -> 8 -> 6 -> 4 rungs
    let mut lane = SimAutoPredictLane::new(200.0);
    lane.init_grid(100.0, 90.0, 12.0, 10, None, None);
    assert_eq!(lane.grid_rungs, 10);
    lane.init_grid(100.0, 70.0, 7.0, 10, None, None);
    assert_eq!(lane.grid_rungs, 8);
    lane.init_grid(100.0, 52.0, 7.0, 10, None, None);
    assert_eq!(lane.grid_rungs, 6);
    lane.init_grid(100.0, 36.0, 7.0, 10, None, None);
    assert_eq!(lane.grid_rungs, 4);

    let run_calm_atr_tick = |sol_wick: f64| {
        let mut candles = HashMap::new();
        let mut mkts = HashMap::new();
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
            mkts.insert(coin.to_string(), mk_market(coin, last_c));
        }
        let mut sim = SimAutoPredictLane::new(200.0);
        assert!(sim.on_tick(
            1_700_300_000,
            2,
            &mkts,
            &candles,
            &HlStrategyParams::default(),
            SimGridAdvice::default(),
        ));
        sim
    };

    let tight = run_calm_atr_tick(0.20);
    assert_eq!(tight.active_sub_mode, "grid");
    assert_eq!(tight.active_coin.as_deref(), Some("SOL"));
    assert!((tight.grid_half_pct - 4.0).abs() < 1e-9);
    assert_eq!(tight.grid_rungs, 8);

    let std_sim = run_calm_atr_tick(0.65);
    assert!((std_sim.grid_half_pct - 7.0).abs() < 1e-9);
    assert_eq!(std_sim.grid_rungs, 10);

    let wide = run_calm_atr_tick(1.25);
    assert!((wide.grid_half_pct - 12.0).abs() < 1e-9);
    assert_eq!(wide.grid_rungs, 10);

    // Strip newly added serde fields to confirm legacy simulator JSON loads without error
    let mut val = serde_json::to_value(&wide).unwrap();
    let obj = val.as_object_mut().unwrap();
    for key in [
        "grid_rungs",
        "grid_half_pct",
        "grid_bias",
        "unwind_started_unix",
        "unwind_maker_px",
    ] {
        obj.remove(key);
    }
    let legacy: SimAutoPredictLane = serde_json::from_value(val).unwrap();
    assert_eq!(legacy.grid_rungs, 0);
    assert!((legacy.grid_half_pct - 0.0).abs() < 1e-9);
    assert!(legacy.grid_bias.is_none());
}

#[test]
fn ai_committee_sim_lane_switches_plans_respects_guards_and_roundtrips_json() {
    let t0 = 1_700_400_000u64;
    let mut sim = HlPaperSimulator::new(
        HlSimConfig {
            capital_usd: 100.0,
            symbol: "SOL".to_string(),
            mm_leverage: 3,
            mn_leverage: 2,
        },
        t0,
    );
    assert!(!sim.has_ai_committee_lane());
    assert!(sim.ensure_ai_committee_lane(100.0, t0));
    assert!(sim.has_ai_committee_lane());
    assert!(!sim.ensure_ai_committee_lane(100.0, t0));

    let ai_id = sim
        .lanes
        .iter()
        .find(|l| l.spec.strategy == "ai_committee")
        .unwrap()
        .spec
        .id
        .clone();

    let mut mkts = HashMap::new();
    mkts.insert("SOL".to_string(), mk_market("SOL", 100.0));
    mkts.insert("ETH".to_string(), mk_market("ETH", 2_000.0));
    let mut candles = HashMap::new();
    let eth_bars: Vec<HlCandle> = (0..40)
        .map(|i| HlCandle {
            open_time_ms: i as u64 * 3_600_000,
            high: 2_010.0,
            low: 1_990.0,
            close: 2_000.0,
        })
        .collect();
    candles.insert("ETH".to_string(), eth_bars);

    // 1. Initial tick without signal -> cash_wait
    sim.on_tick(
        t0,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        None,
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s0 = sim.build_snapshot(t0, &mkts);
    let ai0 = s0.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert_eq!(ai0.position_summary, "建玉なし (cash_wait)");
    assert!((ai0.equity_usd - 100.0).abs() < 1e-9);

    // 2. GO -> grid_std on SOL -> dip & rebound fills Maker roundtrip profit
    let sig_go = AiCommitteeSimSignal {
        run_unix: t0 + 10,
        judge_verdict: "GO".to_string(),
        final_verdict: "GO".to_string(),
        adopted_plan: "grid_std".to_string(),
        adopted_symbol: "SOL".to_string(),
        budget_scale: 1.0,
        calibrated_confidence: 82.0,
        guard_reasons: vec![],
    };
    sim.on_tick(
        t0 + 15,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_go),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    mkts.insert("SOL".to_string(), mk_market("SOL", 96.0));
    sim.on_tick(
        t0 + 30,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_go),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    mkts.insert("SOL".to_string(), mk_market("SOL", 100.0));
    sim.on_tick(
        t0 + 45,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_go),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s1 = sim.build_snapshot(t0 + 45, &mkts);
    let ai1 = s1.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!(ai1.quote_summary.contains("grid_std (SOL / 予算1.0x)"));
    assert!(ai1.fills_count >= 2);
    assert!(ai1.realized_pnl_usd > 0.0);

    // 3. NO_GO fails closed and keeps grid_std untouched
    let sig_nogo = AiCommitteeSimSignal {
        run_unix: t0 + 100,
        judge_verdict: "NO_GO".to_string(),
        final_verdict: "NO_GO".to_string(),
        adopted_plan: "cash_wait".to_string(),
        adopted_symbol: "SOL".to_string(),
        budget_scale: 1.0,
        calibrated_confidence: 50.0,
        guard_reasons: vec!["Bear CRITICAL".to_string()],
    };
    sim.on_tick(
        t0 + 105,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_nogo),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s2 = sim.build_snapshot(t0 + 105, &mkts);
    let ai2 = s2.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!(ai2.quote_summary.contains("grid_std"));
    assert!(ai2.status_note.contains("NO_GO"));

    // 4. Active-to-active switch during 4h cooldown is blocked
    let sig_cool = AiCommitteeSimSignal {
        run_unix: t0 + 200,
        judge_verdict: "GO_SMALLER".to_string(),
        final_verdict: "GO_SMALLER".to_string(),
        adopted_plan: "bb_reversion".to_string(),
        adopted_symbol: "ETH".to_string(),
        budget_scale: 0.5,
        calibrated_confidence: 76.0,
        guard_reasons: vec![],
    };
    sim.on_tick(
        t0 + 205,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_cool),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s3 = sim.build_snapshot(t0 + 205, &mkts);
    let ai3 = s3.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!(ai3.quote_summary.contains("grid_std"));
    assert!(ai3.status_note.contains("4h冷却"));

    // 5. After 4h cooldown -> switches cleanly to bb_reversion ETH at 0.5x budget
    let t_after = t0 + 15 + 4 * 3600 + 10;
    let sig_smaller = AiCommitteeSimSignal {
        run_unix: t_after,
        judge_verdict: "GO_SMALLER".to_string(),
        final_verdict: "GO_SMALLER".to_string(),
        adopted_plan: "bb_reversion".to_string(),
        adopted_symbol: "ETH".to_string(),
        budget_scale: 0.5,
        calibrated_confidence: 78.0,
        guard_reasons: vec![],
    };
    sim.on_tick(
        t_after,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_smaller),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s4 = sim.build_snapshot(t_after, &mkts);
    let ai4 = s4.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!(ai4.quote_summary.contains("bb_reversion (ETH / 予算0.5x)"));
    assert!(ai4.fills_count >= 2);

    // 6. Defensive switch to cash_wait settles immediately and JSON roundtrips cleanly
    let sig_cash = AiCommitteeSimSignal {
        run_unix: t_after + 60,
        judge_verdict: "GO".to_string(),
        final_verdict: "GO".to_string(),
        adopted_plan: "cash_wait".to_string(),
        adopted_symbol: "SOL".to_string(),
        budget_scale: 1.0,
        calibrated_confidence: 90.0,
        guard_reasons: vec![],
    };
    sim.on_tick(
        t_after + 65,
        &mkts,
        &HashMap::new(),
        &HashMap::new(),
        &CrashShieldConfig::default(),
        &candles,
        &HlStrategyParams::default(),
        Some(&sig_cash),
        &HashMap::new(),
        Some(GridPlacementMode::Standard),
    );
    let s5 = sim.build_snapshot(t_after + 65, &mkts);
    let ai5 = s5.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!(ai5.quote_summary.contains("cash_wait"));
    assert_eq!(ai5.position_summary, "建玉なし (cash_wait)");

    let json = serde_json::to_string(&sim).unwrap();
    let reloaded: HlPaperSimulator = serde_json::from_str(&json).unwrap();
    let s6 = reloaded.build_snapshot(t_after + 65, &mkts);
    let ai6 = s6.lanes.iter().find(|l| l.id == ai_id).unwrap();
    assert!((ai6.equity_usd - ai5.equity_usd).abs() < 1e-9);
    assert!(ai6.quote_summary.contains("cash_wait"));
}
