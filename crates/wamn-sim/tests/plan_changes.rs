//! The plants of `sim_core::fixture::plant` with the real MRP and scheduler on a database.
//!
//! `crates/sim-core/tests/plan_changes.rs` has the same cases in the simulation. Here the
//! database follows the simulation. The test firms and converts the orders that the
//! simulation makes real, and it reports the same receipts, work and shipments. On each day
//! MRP plans twice from the same state of the database:
//!
//! 1. With the memory of the simulation, which no table stores. The plan must be equal to the
//!    plan of the simulation. The test publishes it.
//! 2. With the plain command, as a person runs it. The test counts the lots that differ.

#[path = "common/plant.rs"]
mod plant;
#[path = "common/record.rs"]
mod record;

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveTime;
use plant::{Shop, TestResult};
use record::{Event, record};
use rust_decimal::Decimal;
use sim_core::fixture::changes::{
    Change, Day, Field, OrderView, PlanView, Progress, Reason, all_changes, changes, table,
};
use sim_core::fixture::date;
use sim_core::fixture::follow::follow;
use sim_core::fixture::plant::{PlantSpec, case_a, case_b, case_c, case_d};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{complete_settings, start_data};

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
    let settings = complete_settings(pool, own.settings.clone().into()).await?;
    let stored = start_data(pool, &settings).await?;
    let (a, b) = (&own.factory, &*stored.conditions[0].factory);
    same("names", &a.names, &b.names);
    same("pools", &a.pools, &b.pools);
    same("goods processing", &a.processing_days, &b.processing_days);
    same("operations", &a.schedule.operations, &b.schedule.operations);
    same("days", &a.schedule.local_days, &b.schedule.local_days);
    same("schedule", &a.schedule, &b.schedule);
    same("clock", &a.clock, &b.clock);
    assert_eq!(a.routes, b.routes);
    same("horizons", &own.horizons, &*stored.cases[0].horizons);
    let (a, b) = (&own.inputs, &*stored.bases[0]);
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
///
/// With a release ahead, the simulation schedules only released work, so the planned work
/// has no place among the waiting work there.
fn text(plan: &PlanView, release_days: u32) -> Vec<String> {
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
    let waiting = waiting.filter(|id| release_days == 0 || id.starts_with("WO-"));
    let waiting = waiting.filter_map(|id| all().find(|row| row.id == *id));
    // Equal lots have no order among each other, so leave out the lot number.
    let waiting = waiting.map(|row| (&row.place, &row.needs, row.due_at));
    rows.extend(waiting.map(|row| format!("waiting {row:?}")));
    rows.push(format!("items {:?}", plan.item_order));
    rows.push(format!("hours of real orders {:?}", plan.open_hours));
    rows
}

/// Lots of a plan that differ, with the number of each first reason.
type Different = (String, usize, String);

/// Returns the first reason why a lot is different.
fn first_reason(change: &Change, plan: &PlanView, progress: &Progress) -> String {
    let mut lots = plan.planned.iter();
    let lot = lots.find(|lot| lot.to_string() == change.order);
    let real = |user: &String| user.starts_with("WO-") || progress.released.contains_key(user);
    // With the memory, all lots of a released group need their parts on one day. Without it,
    // each job needs them at its own release, so one purchase becomes several.
    if change.root == Reason::Unknown
        && change.field == Field::Split
        && lot.is_some_and(|lot| lot.users.iter().any(real))
    {
        return "PartsOfReleasedJobs".to_owned();
    }
    format!("{:?}", change.root)
}

/// Counts the lots whose own values differ. The place among the waiting work is not one.
fn count_lots(before: &PlanView, after: &PlanView, progress: &Progress) -> Option<Different> {
    let found = changes(before, after, progress);
    let mut lots = BTreeMap::new();
    for change in found.iter().filter(|row| row.field != Field::Priority) {
        println!("{change}");
        let reason = || first_reason(change, before, progress);
        lots.entry(&change.order).or_insert_with(reason);
    }
    let mut reasons = BTreeMap::<_, usize>::new();
    for reason in lots.values() {
        *reasons.entry(reason).or_default() += 1;
    }
    let reasons = reasons.iter().map(|(reason, n)| format!("{n} {reason}"));
    let reasons = reasons.collect::<Vec<_>>().join(", ");
    (!lots.is_empty()).then(|| (after.date.to_string(), lots.len(), reasons))
}

fn print_lots(title: &str, days: &[Day], different: &[Different]) {
    println!("{title}\n| Plan | Lots | Different | First reasons |\n|---|---:|---:|---|");
    for day in days {
        let date = day.view.date.to_string();
        let row = different.iter().find(|(day, ..)| *day == date);
        let (count, reasons) = row.map_or((0, ""), |(_, count, text)| (*count, text));
        println!(
            "| {date} | {} | {count} | {reasons} |",
            day.view.planned.len()
        );
    }
}

/// Compares the counts with the known ones of a case.
fn assert_lots(found: &[Different], expected: &[(&str, usize, &str)]) {
    let found = found.iter();
    let found = found.map(|(date, count, reasons)| (date.as_str(), *count, reasons.as_str()));
    assert_eq!(found.collect::<Vec<_>>(), expected);
}

/// Repeats a run of the simulation on a database and compares every plan.
///
/// With a release ahead, this returns the lots that differ on each day if MRP gets no memory
/// for the plan of this day. Each day begins with the state of the simulation, so these
/// differences never add up. [run_alone] shows what happens if they do. Without a release
/// ahead, the test compares the schedules and returns nothing.
async fn run(pool: &PgPool, plant: &PlantSpec, release_days: u32) -> TestResult<Vec<Different>> {
    let mut inputs = plant.inputs()?;
    let policy = &mut inputs.settings.policies[0];
    policy.release_days = Some(release_days);
    let simulated = follow(&inputs, &plant.sale_names())?;
    let mut plans = simulated.days.iter().zip(&simulated.inputs);
    let mut shop = Shop::new(pool, plant).await?;
    let mut today = date(0);
    let mut days = Vec::new();
    let mut different = Vec::new();
    let mut plain = None;
    let mut operations = 0;
    for event in record(&inputs)? {
        match event {
            Event::Plan { date, finished } => {
                today = date;
                let (expected, input) = plans.next().ok_or("a plan of the simulation")?;
                assert_eq!(expected.view.date, today);
                if release_days > 0 {
                    plain = Some(shop.plain_plan(today).await?);
                }
                let mut day = shop.plan(today, input, &finished).await?;
                let [own, stored] =
                    [&expected.view, &day.view].map(|view| text(view, release_days));
                same(&today.to_string(), &own, &stored);
                if let Some(plain) = plain.take() {
                    different.extend(count_lots(&day.view, &plain, &Progress::default()));
                    // The planned work of the database waits too. A lot that becomes a work order
                    // gets another sort key, so it can change its place among equal due times.
                    day.view.waiting.retain(|id| id.starts_with("WO-"));
                }
                days.push(day);
            }
            // With a release ahead, the scheduler of the database also places planned work.
            Event::Schedule(_) if release_days > 0 => {}
            Event::Schedule(mut own) => {
                let mut stored = shop.schedule(today).await?;
                own.sort();
                stored.sort();
                operations += own.len();
                same(&format!("schedule of {today}"), &own, &stored);
            }
            event => shop.repeat(&event).await?,
        }
    }
    assert!(plans.next().is_none());
    println!("Case {}\n{}", plant.name, table(&days));
    if release_days > 0 {
        assert_eq!(all_changes(&days), []);
        let title = "one plan without the memory on each day";
        print_lots(&format!("Case {}: {title}", plant.name), &days, &different);
    } else {
        assert!(operations > 100, "the check needs work in the schedules");
    }
    let released: usize = days.iter().map(|day| day.progress.released.len()).sum();
    assert!(released > 3, "the check needs orders that became real");
    Ok(different)
}

/// Sales that ship too late, with the hours, or without them if a sale did not ship.
type Late = Vec<(usize, Option<i64>)>;

/// Runs the plain commands on each day, and never gives them a memory.
///
/// A person confirms the work orders of the next seven days on each day, and the purchases
/// of today. All work is on time. Returns the lots that differ from the plan of the day
/// before, and the late sales.
async fn run_alone(pool: &PgPool, plant: &PlantSpec) -> TestResult<(Vec<Different>, Late)> {
    let mut shop = Shop::new(pool, plant).await?;
    let mut days = Vec::new();
    for day in 0..plant.days {
        days.push(shop.day_alone(date(day), 7).await?);
    }
    let pairs = days.array_windows();
    let different =
        pairs.filter_map(|[before, after]| count_lots(&before.view, &after.view, &after.progress));
    let different: Vec<_> = different.collect();
    let title = format!("Case {}: only plain commands on all days", plant.name);
    print_lots(&title, &days, &different);
    let late = plant.sales.iter().enumerate().filter_map(|(n, sale)| {
        let due = date(sale.day).and_time(NaiveTime::MIN).and_utc();
        let hours = shop.shipped.get(&n).map(|at| (*at - due).num_hours());
        (hours != Some(0)).then_some((n + 1, hours))
    });
    let late = late.collect();
    println!("Late sales with their hours: {late:?}");
    Ok((different, late))
}

// Test 14 of the order. The rows are the known differences of the second pass: the lots that
// the plain command plans in another way on this day, because no table has the memory.

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_a_on_the_database(pool: PgPool) -> TestResult {
    assert_lots(
        &run(&pool, &case_a(), 7).await?,
        &[
            ("2026-01-06", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-07", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-17", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-18", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-19", 1, "1 PartsOfReleasedJobs"),
        ],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_b_on_the_database(pool: PgPool) -> TestResult {
    assert_lots(
        &run(&pool, &case_b(), 7).await?,
        &[
            ("2026-01-28", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-01", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-02", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-03", 1, "1 PartsOfReleasedJobs"),
        ],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_c_on_the_database(pool: PgPool) -> TestResult {
    assert_lots(
        &run(&pool, &case_c(), 7).await?,
        &[
            ("2026-01-24", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-25", 2, "2 PartsOfReleasedJobs"),
            ("2026-01-26", 2, "2 PartsOfReleasedJobs"),
            ("2026-01-27", 2, "2 PartsOfReleasedJobs"),
            ("2026-01-28", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-29", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-05", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-06", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-08", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-09", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-10", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-13", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-18", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-19", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-22", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-23", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-24", 1, "1 PartsOfReleasedJobs"),
        ],
    );
    Ok(())
}

// The known differences if somebody works with the plain commands on every day.

#[sqlx::test(migrations = "../../migrations")]
async fn case_a_changes_its_plan_with_only_plain_commands(pool: PgPool) -> TestResult {
    let (different, late) = run_alone(&pool, &case_a()).await?;
    assert_eq!(late, []);
    assert_lots(
        &different,
        &[
            ("2026-01-06", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-17", 1, "1 PartsOfReleasedJobs"),
            ("2026-01-18", 2, "2 Units"),
        ],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_b_changes_its_plan_with_only_plain_commands(pool: PgPool) -> TestResult {
    let (different, late) = run_alone(&pool, &case_b()).await?;
    assert_eq!(late, []);
    assert_lots(
        &different,
        &[
            ("2026-01-28", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-01", 1, "1 PartsOfReleasedJobs"),
            ("2026-02-02", 2, "2 Units"),
            ("2026-02-03", 2, "2 Units"),
        ],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_c_changes_its_plan_with_only_plain_commands(pool: PgPool) -> TestResult {
    let (different, late) = run_alone(&pool, &case_c()).await?;
    // Hours after the need date. The part for sale 9 is late, because MRP orders four plates
    // again on February 17. A frame moved to an earlier day, so the released job for its
    // plates came too late for it. The new plates take the steel of sale 9.
    let expected = [
        (2, Some(14)),
        (3, Some(14)),
        (6, Some(10)),
        (7, Some(10)),
        (9, None),
        (10, Some(34)),
    ];
    assert_eq!(late, expected);
    assert_lots(
        &different,
        &[
            ("2026-01-23", 1, "1 OtherOrder"),
            ("2026-01-24", 1, "1 OtherOrder"),
            ("2026-01-25", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-01-26", 1, "1 Unknown"),
            ("2026-01-27", 1, "1 OtherOrder"),
            ("2026-01-28", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-01-29", 3, "1 NewNeed, 1 OtherOrder, 1 Units"),
            ("2026-01-30", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-02-01", 1, "1 Unknown"),
            ("2026-02-04", 2, "1 OtherOrder, 1 Unknown"),
            (
                "2026-02-05",
                3,
                "1 OtherOrder, 1 PartsOfReleasedJobs, 1 Unknown",
            ),
            ("2026-02-06", 3, "1 Group, 1 NewNeed, 1 Units"),
            ("2026-02-07", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-02-08", 1, "1 OtherOrder"),
            ("2026-02-09", 1, "1 Unknown"),
            ("2026-02-10", 2, "1 MovedNeed, 1 OtherOrder"),
            ("2026-02-11", 2, "1 MovedNeed, 1 OtherOrder"),
            ("2026-02-12", 1, "1 OtherOrder"),
            ("2026-02-13", 2, "1 Group, 1 PartsOfReleasedJobs"),
            ("2026-02-14", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-02-15", 1, "1 OtherOrder"),
            ("2026-02-16", 1, "1 Unknown"),
            ("2026-02-17", 3, "1 OtherOrder, 2 Units"),
            (
                "2026-02-18",
                4,
                "1 OtherOrder, 1 PartsOfReleasedJobs, 2 Units",
            ),
            ("2026-02-19", 2, "1 OtherOrder, 1 PartsOfReleasedJobs"),
            ("2026-02-20", 1, "1 OtherOrder"),
            ("2026-02-21", 2, "1 OtherOrder, 1 Unknown"),
            ("2026-02-22", 2, "1 Group, 1 PartsOfReleasedJobs"),
            ("2026-02-23", 2, "2 Units"),
            ("2026-02-25", 1, "1 PartsOfReleasedJobs"),
        ],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_a_has_the_same_schedule_without_a_release_ahead(pool: PgPool) -> TestResult {
    run(&pool, &case_a(), 0).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_b_has_the_same_schedule_without_a_release_ahead(pool: PgPool) -> TestResult {
    run(&pool, &case_b(), 0).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_c_has_the_same_schedule_without_a_release_ahead(pool: PgPool) -> TestResult {
    run(&pool, &case_c(), 0).await?;
    Ok(())
}

/// A person runs MRP and the scheduler once and confirms nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn one_run_of_each_command_places_all_planned_work_orders(pool: PgPool) -> TestResult {
    let plant = case_c();
    let shop = Shop::new(&pool, &plant).await?;
    let (mrp, schedule) = shop.run_commands(date(0)).await?;
    let planned: BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work'",
    )
    .bind(mrp)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    assert!(planned.len() > 20, "{}", planned.len());
    let placed: BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT o.planned_order_id FROM sched_order o
         JOIN sched_operation_schedule s ON s.sched_order_id = o.id
         WHERE o.sched_run_id = $1 GROUP BY o.id
         HAVING bool_and(s.status = 'scheduled' AND s.scheduled_end_at > s.scheduled_start_at)",
    )
    .bind(schedule)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    assert_eq!(placed, planned);
    let real: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM work_order) + (SELECT count(*) FROM mrp_firm_planned_order)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(real, 0);
    Ok(())
}
