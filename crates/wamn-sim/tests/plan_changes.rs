//! The plants of `sim_core::fixture::plant` with the real MRP and scheduling runs on a database.
//!
//! `crates/sim-core/tests/plan_changes.rs` has the same cases in the simulation.

#[path = "common/plant.rs"]
mod plant;

use std::collections::BTreeMap;

use chrono::NaiveTime;
use plant::{Shop, TestResult};
use rust_decimal::Decimal;
use sim_core::fixture::changes::{OrderView, PlanView, all_changes, table};
use sim_core::fixture::date;
use sim_core::fixture::follow::follow;
use sim_core::fixture::plant::{PlantSpec, case_a, case_b, case_c, case_d};
use sqlx::PgPool;
use wamn_sim::{SimulationSettings, complete_settings, start_data};

/// Compares two values line by line, because a whole clock is too long for a message.
fn same(name: &str, own: &impl std::fmt::Debug, stored: &impl std::fmt::Debug) {
    let (own, stored) = (format!("{own:#?}"), format!("{stored:#?}"));
    // A stored quantity can have more zeros at its end.
    let plain = |line: &str| {
        let (name, value) = line.rsplit_once(' ').unwrap_or(("", line));
        match value.trim_end_matches(',').parse::<Decimal>() {
            Ok(number) => format!("{name} {}", number.normalize()),
            Err(_) => line.to_owned(),
        }
    };
    for (n, (a, b)) in own.lines().zip(stored.lines()).enumerate() {
        assert_eq!(plain(a), plain(b), "{name}, line {n}");
    }
    assert_eq!(own.lines().count(), stored.lines().count(), "{name}");
}

/// Compares the start data of the description with the start data of its database.
async fn compare_start(pool: &PgPool, plant: &PlantSpec) -> TestResult {
    Shop::new(pool, plant).await?;
    let own = plant.inputs()?;
    let settings = SimulationSettings {
        note: None,
        run: own.settings.clone(),
    };
    let settings = complete_settings(pool, settings).await?;
    let stored = start_data(pool, &settings).await?;
    let (a, b) = (&own.factory, &stored.factory);
    same("names", &a.names, &b.names);
    same("pools", &a.pools, &b.pools);
    same("goods processing", &a.processing_days, &b.processing_days);
    same("operations", &a.schedule.operations, &b.schedule.operations);
    same("days", &a.schedule.local_days, &b.schedule.local_days);
    same("schedule", &a.schedule, &b.schedule);
    same("clock", &a.clock, &b.clock);
    assert_eq!(a.routes, b.routes);
    let (a, b) = (&own.inputs, &stored.policies[0]);
    same("horizons", &a.horizons, &b.horizons);
    same("sales", &a.sales, &b.sales);
    same("forecasts", &a.forecasts, &b.forecasts);
    same("opening", &a.opening, &b.opening);
    same("snapshot", &a.snapshot, &b.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_description_of_case_a_equals_its_database(pool: PgPool) -> TestResult {
    compare_start(&pool, &case_a()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_description_of_case_b_equals_its_database(pool: PgPool) -> TestResult {
    compare_start(&pool, &case_b()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_description_of_case_c_equals_its_database(pool: PgPool) -> TestResult {
    compare_start(&pool, &case_c()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_description_of_case_d_equals_its_database(pool: PgPool) -> TestResult {
    compare_start(&pool, &case_d()).await
}

/// Writes a plan without the identifiers of its run.
fn text(plan: &PlanView) -> Vec<String> {
    let order = |order: &OrderView| {
        let parts = order.parts.iter();
        let parts: Vec<_> = parts
            .map(|(part, units)| format!("{} {part}", units.normalize()))
            .collect();
        format!(
            "{order}: {} units, {} to {}, due {}, parts {parts:?}",
            order.quantity.normalize(),
            order.release_date,
            order.receipt_date,
            order.due_at,
        )
    };
    let all = || plan.planned.iter().chain(&plan.released);
    let mut rows: Vec<_> = all().map(order).collect();
    rows.sort();
    let waiting = plan.waiting.iter();
    let waiting = waiting.filter_map(|id| all().find(|row| row.id == *id));
    // Equal lots have no order among each other, so leave out the lot number.
    let waiting = waiting.map(|row| (&row.place, &row.needs, row.due_at));
    rows.extend(waiting.map(|row| format!("waiting {row:?}")));
    rows.push(format!("items {:?}", plan.item_order));
    rows.push(format!("hours of real orders {:?}", plan.open_hours));
    rows
}

/// Runs the commands on each day, does all work on time and compares with the simulation.
///
/// Prints the differences and returns their number for each plan with differences.
async fn run(pool: &PgPool, plant: &PlantSpec) -> TestResult<Vec<(String, usize)>> {
    let simulated = follow(&plant.inputs()?, &plant.sale_names())?;
    let mut shop = Shop::new(pool, plant).await?;
    let mut days = Vec::new();
    for expected in &simulated.days {
        let today = expected.view.date;
        let day = shop.day(today).await?;
        same(&today.to_string(), &text(&expected.view), &text(&day.view));
        days.push(day);
    }
    let sales = simulated.world.sales().iter();
    let expected: Vec<_> = sales.map(|sale| sale.shipped_at.map(|at| at.0)).collect();
    let start = date(0).and_time(NaiveTime::MIN).and_utc();
    let shipped = (0..expected.len()).map(|sale| {
        let at = shop.shipped.get(&sale)?;
        Some((*at - start).num_seconds())
    });
    assert_eq!(shipped.collect::<Vec<_>>(), expected);
    println!("Case {}\n{}", plant.name, table(&days));
    let mut counts = BTreeMap::<String, usize>::new();
    for change in all_changes(&days) {
        println!("{change}");
        *counts.entry(change.date.to_string()).or_default() += 1;
    }
    Ok(counts.into_iter().collect())
}

fn counts(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
    let rows = expected.iter();
    rows.map(|(date, count)| ((*date).to_owned(), *count))
        .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_a_keeps_its_plan(pool: PgPool) -> TestResult {
    assert_eq!(run(&pool, &case_a()).await?, []);
    Ok(())
}

// The next two tests show the fault of the present code. They fail as soon as a difference
// disappears. Part 4 of wrp-66c turns them into a check for zero.

#[sqlx::test(migrations = "../../migrations")]
async fn known_fault_case_b_jumps_when_the_first_pump_starts(pool: PgPool) -> TestResult {
    let found = run(&pool, &case_b()).await?;
    assert_eq!(found, counts(&[("2026-01-17", 27)]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn known_fault_case_c_changes_its_plan_on_most_days(pool: PgPool) -> TestResult {
    let found = run(&pool, &case_c()).await?;
    let expected = [
        ("2026-01-23", 38),
        ("2026-01-24", 28),
        ("2026-01-27", 57),
        ("2026-01-28", 75),
        ("2026-01-30", 74),
        ("2026-01-31", 61),
        ("2026-02-03", 26),
        ("2026-02-04", 37),
        ("2026-02-05", 39),
        ("2026-02-06", 59),
        ("2026-02-07", 106),
        ("2026-02-10", 98),
        ("2026-02-11", 18),
        ("2026-02-13", 29),
        ("2026-02-14", 62),
        ("2026-02-17", 66),
        ("2026-02-18", 44),
        ("2026-02-19", 50),
        ("2026-02-20", 35),
        ("2026-02-21", 1),
        ("2026-02-24", 18),
        ("2026-02-25", 6),
        ("2026-02-27", 7),
    ];
    assert_eq!(found, counts(&expected));
    Ok(())
}
