//! A simulation with two conditions and a failed case.

use rust_decimal::Decimal;
use serde_json::json;
use sim_core::input::Case;
use sim_core::item_settings::ItemChange;
use sim_core::result::SimulationResult;
use sim_core::settings::ItemGroup;
use wamn_sim::NewRun;

/// Two policies in two conditions with two trials, stored as a start does.
pub fn matrix_run() -> NewRun {
    NewRun {
        settings: json!({
            "note": null, "start_date": "2026-01-05", "warm_up_days": 0, "days": 10, "trials": 2,
            "seed": 7, "threads": 1,
            "policies": [
                {"name": "base", "item_settings": {}},
                {"name": "more stock", "item_settings": {"safety_stock_days": {"set": 5}}}
            ],
            "conditions": [
                {"name": "today"},
                {"name": "slow", "supplier_lead_time_days": {"percent": "20"}}
            ],
            "event_variants": {
                "setup_time_pct": [], "variable_consumption_pct": [], "random_scrap_pct": [],
                "late_purchases": [], "late_transfers": [], "station_stops": [],
                "run_time_pct": [{"low": "0", "high": "5", "distribution": "normal"}]
            },
            "condition_matrix": [
                {"name": "today", "condition": 1, "event_variants": {"run_time_pct": 1}},
                {"name": "slow", "condition": 2, "event_variants": {"run_time_pct": 1}}
            ],
            "generated_from": null, "timezone": "UTC", "counted_from": "2026-01-05",
            "end_date": "2026-01-15"
        }),
        trials_total: 8,
        replans_total: 80,
    }
}

/// The result of [`matrix_run`], made from the result of two policies. The second policy fails in the second condition.
pub fn matrix_result(mut result: SimulationResult) -> SimulationResult {
    let item = result.item_costs[0].item_id.0.clone();
    let mut cases = Vec::new();
    for (policy, name) in ["base", "more stock"].into_iter().enumerate() {
        for (condition, of_condition) in ["today", "slow"].into_iter().enumerate() {
            let mut case = result.cases[policy].clone();
            case.case = Case { policy, condition };
            case.policy = name.into();
            case.condition = of_condition.into();
            cases.push(case);
        }
    }
    cases[2].item_changes = vec![ItemChange {
        setting: "safety_stock_days",
        group: ItemGroup::Purchased,
        items: 3,
        changed: 2,
        not_possible: 0,
        average_before: Some(Decimal::ZERO),
        average_after: Some(Decimal::new(184, 1)),
    }];
    // A program that records backtraces appends them after the first line.
    cases[3].outcome = Err(format!(
        "trial 3, plan of 2026-01-06: no lot for {item}\n   0: frame"
    ));
    result.cases = cases;
    let mut costs = result.item_costs.clone();
    costs[0].condition_number = 2;
    result.item_costs.extend(costs.drain(..1));
    result
}
