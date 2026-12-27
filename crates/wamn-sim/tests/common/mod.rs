//! A fake simulation: settings and results without the engine.
#[path = "../../../wamn-mrp/tests/common/mod.rs"]
mod mrp;

use mrp_core::ExtKey;
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::charts::Charts;
use sim_core::input::Case;
use sim_core::result::{
    CaseTrials, ItemCost, SimulationResult, TrialValues, WorkCenterHours, run_cost,
    work_center_hours,
};
use sim_core::settings::STORED_DATA;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::NewRun;

pub type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Builds a decimal from an integer number of millionths.
pub fn millionths(value: i64) -> Decimal {
    Decimal::new(value, 6)
}

/// Settings of two policies with two trials.
pub fn new_run() -> NewRun {
    NewRun {
        settings: json!({"note": "invented", "seed": 7, "days": 10, "start_date": "2026-01-05", "timezone": "UTC", "policies": [{"name": "base"}, {"name": "combine 30"}]}),
        trials_total: 4,
        replans_total: 40,
    }
}

/// Real rows for the foreign keys of a result.
#[derive(Debug, Clone, Copy)]
pub struct Keys {
    pub item: Uuid,
    pub site: Uuid,
    pub work_center: Uuid,
}

pub async fn keys(pool: &PgPool) -> sqlx::Result<Keys> {
    let fixture = mrp::Fixture::new(pool.clone()).await?;
    Ok(Keys {
        item: fixture.item("gear").await?,
        site: fixture.site.id,
        work_center: fixture.site.work_center,
    })
}

/// One trial with another number in each column, so exchanged columns are visible.
pub fn trial(keys: Keys, missed: u32) -> TrialValues {
    let hours = |value| Decimal::from(value);
    TrialValues {
        lines_due: 100,
        lines_on_time: 100 - missed,
        lines_late: missed - 1,
        lines_not_shipped: 1,
        average_days_late: (missed > 1).then(|| millionths(2_500_000)),
        max_days_late: (missed > 1).then_some(4),
        average_age_not_shipped: Some(millionths(7_250_000)),
        extra_days: Some(0),
        purchased_value_avg: millionths(1_000_001),
        purchased_value_max: millionths(1_000_002),
        assembly_value_avg: millionths(1_000_003),
        assembly_value_max: millionths(1_000_004),
        finished_value_avg: millionths(1_000_005),
        finished_value_max: millionths(1_000_006),
        stock_value_avg: millionths(1_000_007),
        stock_value_max: millionths(1_000_008),
        wip_value_avg: millionths(1_000_009),
        wip_value_max: millionths(1_000_010),
        transit_value_avg: millionths(1_000_011),
        transit_value_max: millionths(1_000_012),
        processing_value_avg: millionths(1_000_013),
        processing_value_max: millionths(1_000_014),
        setup_hours: millionths(1_000_015),
        run_hours: millionths(1_000_016),
        stop_hours: millionths(1_000_017),
        stop_open_hours: Some(millionths(1_000_000)),
        work_centers: vec![WorkCenterHours {
            stop_open_hours: Some(hours(5)),
            ..work_center_hours(
                ExtKey(keys.work_center.to_string()),
                hours(10),
                hours(65),
                hours(7),
                hours(120),
            )
        }],
        output_standard_cost: millionths(1_000_018),
        job_cost_at_standard: millionths(1_000_019),
        cause_lot_size: millionths(-1_000_020),
        cause_run_time: millionths(1_000_021),
        cause_material: millionths(1_000_022),
        cause_scrap: millionths(1_000_023),
        cause_source: millionths(1_000_024),
        cause_source_received: millionths(1_000_025),
        loss_value: millionths(1_000_026),
        scrapped_value: Some(millionths(1_000_027)),
        reduced_orders: Some(28),
    }
}

/// Two policies with two trials and one item cost for each policy.
pub fn result(keys: Keys) -> SimulationResult {
    let case = |policy, name: &str, missed: [u32; 2]| CaseTrials {
        case: Case {
            policy,
            condition: 0,
        },
        policy: name.into(),
        condition: STORED_DATA.into(),
        outcome: Ok(missed.map(|missed| trial(keys, missed)).to_vec()),
        item_changes: Vec::new(),
    };
    let cost = |policy_number, units: i64| ItemCost {
        policy_number,
        condition_number: 1,
        item_id: ExtKey(keys.item.to_string()),
        site_location_id: ExtKey(keys.site.to_string()),
        units: units.into(),
        standard_cost: 10.into(),
        run_cost: run_cost(50.into(), units.into()),
        cause_lot_size: millionths(1),
        cause_run_time: millionths(2),
        cause_material: millionths(3),
        cause_scrap: millionths(4),
        cause_source: millionths(5),
        cause_parts_cost: millionths(6),
    };
    SimulationResult {
        cases: vec![case(0, "base", [10, 1]), case(1, "combine 30", [5, 1])],
        item_costs: vec![cost(1, 4), cost(2, 0)],
        charts: Charts::default(),
        warnings: vec![],
    }
}

/// Counts the result rows of all runs.
pub async fn result_rows(pool: &PgPool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as("SELECT (SELECT count(*) FROM sim_result), (SELECT count(*) FROM sim_item_cost)")
        .fetch_one(pool)
        .await
}
