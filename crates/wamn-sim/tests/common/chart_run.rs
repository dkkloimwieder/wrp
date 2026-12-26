//! A completed run with five trials whose rows for charts are simple numbers.

#[path = "../../../wamn-mrp/tests/common/mod.rs"]
pub mod mrp;

use mrp_core::ExtKey;
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::charts::{
    CenterRow, Charts, DayRow, LineResult, LineRow, SalesLineOwner, SiteDayRow, StockRow, VendorRow,
};
use sim_core::input::Case;
use sim_core::result::{CaseTrials, SimulationResult, TrialValues};
use sim_core::settings::STORED_DATA;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{Counters, NewRun, RunHandle, admit};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Records of the catalog that the rows name.
#[derive(Debug, Clone)]
pub struct ChartRun {
    pub run: Uuid,
    /// The items `test-gear` and `test-axle`.
    pub items: [Uuid; 2],
    /// The sites `test-site` and `test-west`.
    pub sites: [Uuid; 2],
    /// Two lines of the order `test-first` for gears, and one of `test-second` for axles.
    pub lines: [Uuid; 3],
    pub orders: [Uuid; 2],
    pub customer: Uuid,
    /// Two work centers that are not in the catalog. They share a station.
    pub centers: [Uuid; 2],
}

type Trials = [i64; 5];

fn decimals(values: Trials) -> Vec<Decimal> {
    values.map(Decimal::from).to_vec()
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Days late of a shipped line, or below zero the days of an open line minus one.
fn results(days: [i16; 5]) -> Vec<LineResult> {
    let result = |days: i16| match u16::try_from(days) {
        Ok(days_late) => LineResult::Shipped { days_late },
        Err(_) => LineResult::NotShipped {
            open_days: days.unsigned_abs() - 1,
        },
    };
    days.map(result).to_vec()
}

fn day_row(policy_number: u32, offset: i32, seconds: u32, stock: Trials) -> DayRow {
    let values = decimals;
    DayRow {
        policy_number,
        condition_number: 1,
        day: day(offset),
        seconds,
        purchased_value: values(stock),
        assembly_value: values([0; 5]),
        finished_value: values([0; 5]),
        stock_value: values(stock),
        wip_value: values([1; 5]),
        transit_value: values([2; 5]),
        processing_value: values([3; 5]),
        open_late_lines: vec![0, 1, 1, 1, 2],
    }
}

/// Admits a run of two policies with five trials.
pub async fn begin(pool: &PgPool) -> TestResult<RunHandle> {
    let policy = |name: &str, combine_days: u32| {
        json!({"name": name, "replan_days": 1, "combine_days": combine_days,
               "capacity_limit_pct": "90", "plan_capacity": true})
    };
    let new = NewRun {
        settings: json!({"trials": 5, "policies": [policy("base", 7), policy("combine 30", 30)]}),
        trials_total: 10,
        replans_total: 10,
    };
    loop {
        match admit(pool, &new).await {
            Err(error) if error.is_run_in_progress() => {}
            run => return Ok(run?),
        }
    }
}

/// Stores the run. Without charts, it is like a run from before their tables.
pub async fn store(pool: &PgPool, with_charts: bool) -> TestResult<ChartRun> {
    let f = mrp::Fixture::new(pool.clone()).await?;
    let west = f.site("west", f.site.subsidiary, 127).await?;
    let items = [f.item("gear").await?, f.item("axle").await?];
    let orders = [
        f.sales_order("first").await?,
        f.sales_order("second").await?,
    ];
    let lines = [
        f.sales_line(orders[0], 1, items[0], 4, 0, 0).await?,
        f.sales_line(orders[0], 2, items[0], 5, 0, 0).await?,
        f.sales_line(orders[1], 1, items[1], 6, 0, 7).await?,
    ];
    let sites = [f.site.id, west.id];
    let centers = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let line = |policy_number, place: usize, results: [i16; 5]| LineRow {
        policy_number,
        condition_number: 1,
        sales_order_line_id: key(lines[place]),
        owner: SalesLineOwner {
            sales_order_id: key(orders[place / 2]),
            customer_id: key(f.customer),
            numbers: None,
        },
        item_id: key(items[place / 2]),
        site_location_id: key(sites[0]),
        need_date: day(if place == 2 { 7 } else { 0 }),
        standard_cost: Some(Decimal::from(2)),
        // The second policy sells ten times as many units.
        quantity: Decimal::from(4 + place) * Decimal::from(if policy_number == 1 { 1 } else { 10 }),
        results: self::results(results),
    };
    // The average units of the first week with 200 seconds, and of its next Monday. The first day
    // has all units of its week, so its average is twice as high.
    let stock = |site: usize, week: Trials, monday: Trials| {
        let seconds = [100, 50, 10, 10, 10, 10, 10, 100];
        let units = |average: Trials, seconds: i64| decimals(average.map(|n| n * seconds));
        let empty = seconds.iter().zip(0..);
        let empty = empty.map(|(seconds, day)| if (1..7).contains(&day) { *seconds } else { 0 });
        StockRow {
            policy_number: 1,
            condition_number: 1,
            item_id: key(items[0]),
            site_location_id: key(sites[site]),
            first_day: day(0),
            seconds: seconds.to_vec(),
            standard_cost: Decimal::from(2 + site),
            unit_seconds: [
                units(week, 200),
                decimals([0; 5]).repeat(6),
                units(monday, 100),
            ]
            .concat(),
            empty_seconds: empty.flat_map(|seconds| [seconds; 5]).collect(),
        }
    };
    // The stock, then the output, the cost and the scrap of the completed jobs.
    let site_day = |policy_number, site: usize, (offset, seconds), values: [Trials; 4]| {
        let [stock, output, cost, scrap] = values.map(decimals);
        SiteDayRow {
            policy_number,
            condition_number: 1,
            site_location_id: key(sites[site]),
            day: day(offset),
            seconds,
            stock_value: stock,
            output_standard_cost: output,
            job_cost_at_standard: cost,
            cause_scrap: scrap,
            shipped_value: vec![Decimal::ONE; 5],
        }
    };
    let dates = [(0, 86_400), (1, 43_200), (7, 86_400)];
    // Both sites together have the stock of the days.
    let site_days = |date: (i32, u32), here: [Trials; 4], there: [Trials; 4]| {
        [
            site_day(1, 0, date, here),
            site_day(1, 1, date, there),
            site_day(2, 0, date, [[60; 5], [0; 5], [0; 5], [0; 5]]),
            site_day(2, 1, date, [[40; 5], [0; 5], [0; 5], [0; 5]]),
        ]
    };
    // Hours of the first two days. The other days have none, and only the last one is open.
    let center = |id: Uuid, open: [u64; 3], setup: i64, run: [Trials; 2], standard: [i64; 2]| {
        let of_days = |first: Trials, second: Trials| {
            let hours = first.into_iter().chain(second).chain([0; 6 * 5]);
            hours.map(|hours| u64::try_from(hours * 3_600).unwrap_or_default())
        };
        let stop = |first: i64| of_days([first; 5], [0; 5]).collect::<Vec<_>>();
        let first = id == centers[0];
        CenterRow {
            policy_number: 1,
            condition_number: 1,
            work_center_id: key(id),
            first_day: day(0),
            open_seconds: [open[0], open[1], 0, 0, 0, 0, 0, open[2]]
                .map(|h| h * 3_600)
                .to_vec(),
            setup_seconds: of_days([setup; 5], [0; 5]).collect(),
            run_seconds: of_days(run[0], run[1]).collect(),
            standard_seconds: of_days([standard[0]; 5], [standard[1]; 5])
                .map(Decimal::from)
                .collect(),
            stop_seconds: stop(1),
            stop_once_seconds: stop(i64::from(first)),
        }
    };
    let vendor = |policy_number| VendorRow {
        policy_number,
        condition_number: 1,
        vendor_id: key(f.vendor),
        sold_items: 2,
        orders: vec![4; 5],
        deliveries: vec![4; 5],
        on_time: vec![3; 5],
        late_days: vec![6; 5],
        purchase_value: decimals([10; 5]),
        price_difference: decimals([1; 5]),
        stock_value: decimals([5; 5]),
    };
    let charts = Charts {
        vendors: vec![vendor(1), vendor(2)],
        centers: vec![
            center(
                centers[0],
                [10, 5, 10],
                1,
                [[4, 5, 6, 7, 8], [2; 5]],
                [5, 1],
            ),
            center(centers[1], [20, 0, 0], 0, [[10; 5], [0; 5]], [10, 0]),
        ],
        days: vec![
            day_row(1, 0, 86_400, [10, 20, 30, 40, 50]),
            day_row(1, 1, 43_200, [20; 5]),
            day_row(1, 7, 86_400, [5, 1, 4, 2, 3]),
            day_row(2, 0, 86_400, [100; 5]),
            day_row(2, 1, 43_200, [100; 5]),
            day_row(2, 7, 86_400, [100; 5]),
        ],
        site_days: [
            site_days(
                dates[0],
                [
                    [6, 12, 18, 24, 30],
                    [100, 110, 120, 130, 140],
                    [112, 111, 125, 131, 150],
                    [1, 2, 3, 4, 5],
                ],
                [[4, 8, 12, 16, 20], [20; 5], [21; 5], [1; 5]],
            ),
            site_days(
                dates[1],
                [[15; 5], [10; 5], [8; 5], [-1; 5]],
                [[5; 5], [0; 5], [0; 5], [0; 5]],
            ),
            site_days(
                dates[2],
                [[5, 1, 4, 2, 3], [0; 5], [0; 5], [0; 5]],
                [[0; 5]; 4],
            ),
        ]
        .concat(),
        lines: vec![
            line(1, 0, [0, 1, 3, 8, -7]),
            line(1, 1, [0; 5]),
            line(1, 2, [0, 2, -1, -1, 40]),
            line(2, 0, [0; 5]),
            line(2, 1, [0; 5]),
            line(2, 2, [0; 5]),
        ],
        item_stock: vec![stock(0, [1, 2, 3, 4, 5], [4; 5]), stock(1, [10; 5], [1; 5])],
        ..Charts::default()
    };
    let trial = |number: i64| TrialValues {
        lines_due: 3,
        lines_on_time: 3,
        stock_value_avg: number.into(),
        stock_value_max: (10 * number).into(),
        cause_scrap: (-number).into(),
        ..TrialValues::default()
    };
    let case = |policy, name: &str, first: i64| CaseTrials {
        case: Case {
            policy,
            condition: 0,
        },
        policy: name.into(),
        condition: STORED_DATA.into(),
        outcome: Ok((first..first + 5).map(trial).collect()),
        item_changes: Vec::new(),
    };
    let result = SimulationResult {
        cases: vec![case(0, "base", 1), case(1, "combine 30", 11)],
        warnings: Vec::new(),
        item_costs: Vec::new(),
        charts: if with_charts {
            charts
        } else {
            Charts::default()
        },
    };
    let mut run = begin(pool).await?;
    run.finish(&result, Counters::default()).await?;
    Ok(ChartRun {
        run: run.run_id(),
        items,
        sites,
        lines,
        orders,
        customer: f.customer,
        centers,
    })
}
