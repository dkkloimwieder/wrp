//! The plants of `sim_core::fixture::plant` with the real MRP and scheduler on a database.

#[path = "common/plant.rs"]
mod plant;
#[path = "common/record.rs"]
mod record;

use std::collections::BTreeSet;

use plant::{Shop, TestResult};
use record::{Event, record};
use rust_decimal::Decimal;
use sim_core::engine::{Loss, RandomEvents};
use sim_core::fixture::changes::{Day, OrderView, PlanView, table};
use sim_core::fixture::date;
use sim_core::fixture::follow::{follow, follow_with};
use sim_core::fixture::plant::{PlantSpec, case_a, case_b, case_c, case_d};
use sim_core::random::Trial;
use sim_core::settings::Events;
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
    assert_eq!(a.whole_items, b.whole_items);
    assert_eq!(a.made_items, b.made_items);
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
async fn a_description_without_whole_units_equals_its_database(pool: PgPool) -> TestResult {
    let plant = PlantSpec {
        whole_units: false,
        ..case_a()
    };
    assert_eq!(plant.inputs()?.factory.whole_items.len(), 0);
    compare_start(&pool, &plant).await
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
/// The loss tests compare waiting jobs only.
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

async fn run(pool: &PgPool, plant: &PlantSpec, window: u32) -> TestResult {
    let mut inputs = plant.inputs()?;
    let policy = &mut inputs.settings.policies[0];
    policy.release_days = Some(window);
    sqlx::query("UPDATE system_setting SET firm_window_days=$1")
        .bind(i32::try_from(window)?)
        .execute(pool)
        .await?;
    let simulated = follow(&inputs, &plant.sale_names())?;
    let mut plans = simulated.days.iter().zip(&simulated.inputs);
    let mut shop = Shop::new(pool, plant).await?;
    let mut today = date(0);
    let mut days = Vec::new();
    let mut operations = 0;
    for event in record(&inputs, None)? {
        match event {
            Event::Plan { date } => {
                today = date;
                let (expected, _) = plans.next().ok_or("a plan of the simulation")?;
                assert_eq!(expected.view.date, today);
                let day = shop.plan(today).await?;
                let [own, stored] = [&expected.view, &day.view].map(|view| text(view, window));
                same(&today.to_string(), &own, &stored);
                days.push(day);
            }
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
    assert!(operations > 100, "the check needs work in the schedules");
    let released: usize = days.iter().map(|day| day.progress.released.len()).sum();
    assert!(released > 3, "the check needs orders that became real");
    Ok(())
}

/// Repeats a run with lost units on a database and compares every plan.
///
/// The orders above a loss wait, because no person starts them with fewer units here. Each
/// loss also compares the order quantity and the open needs of the job.
async fn run_with_losses(
    pool: &PgPool,
    plant: &PlantSpec,
    losses: &[(&str, u32, usize, u32)],
) -> TestResult<Vec<Day>> {
    let losses = losses.iter().map(|&(item, job, operation, units)| Loss {
        item: item.to_owned(),
        site: "main".to_owned(),
        job,
        operation,
        units: units.into(),
    });
    let losses: Vec<_> = losses.collect();
    let count = losses.len();
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &Events::default())?;
    let events = events.with_losses(losses);
    let mut inputs = plant.inputs()?;
    inputs.settings.policies[0].release_days = Some(7);
    let simulated = follow_with(&inputs, &plant.sale_names(), Some(&events))?;
    let mut plans = simulated.days.iter().zip(&simulated.inputs);
    let mut shop = Shop::new(pool, plant).await?;
    let (mut days, mut found) = (Vec::new(), 0);
    for event in record(&inputs, Some(&events))? {
        match event {
            Event::Plan { date } => {
                let (expected, _) = plans.next().ok_or("a plan of the simulation")?;
                let day = shop.plan(date).await?;
                // The hours of open work are not equal. The simulation keeps the booked days
                // of a smaller or late job. The database books only the work that is left, and
                // late work today. The stations have enough hours for both.
                let [own, stored] = [&expected.view, &day.view].map(|view| {
                    let mut rows = text(view, 7);
                    rows.retain(|row| !row.starts_with("hours of real orders"));
                    rows
                });
                same(&date.to_string(), &own, &stored);
                days.push(day);
            }
            Event::Schedule(_) => {
                shop.schedule(days.last().ok_or("a plan before the schedule")?.view.date)
                    .await?;
            }
            event => {
                found += usize::from(matches!(event, Event::Scrapped(_)));
                shop.repeat(&event).await?;
            }
        }
    }
    assert!(plans.next().is_none());
    assert_eq!(found, count, "each loss must happen");
    println!("Case {}\n{}", plant.name, table(&days));
    Ok(days)
}

/// Pumps with motors, and stations with many free hours. Each order can have any units.
///
/// A motor needs half a wire, the seals have an allowance and the pumps a planned loss. So
/// the need of fewer units is right only if it comes from the ratio.
fn pumps(wire_step: usize) -> PlantSpec {
    let mut plant = PlantSpec::new("losses", 34);
    for station in ["saw", "winder", "press", "bench"] {
        plant.station(station, "main");
    }
    plant.buy("wire", "main", 3);
    plant.buy("seal", "main", 3);
    let steps = [("saw", 4), ("winder", 4)];
    plant.make("motor", "main", 100, &steps, &[("wire", 1, wire_step)]);
    let steps = [("press", 4), ("bench", 4)];
    let parts = [("motor", 1, 0), ("seal", 1, 1)];
    plant.make("pump", "main", 100, &steps, &parts);
    plant.free_lots("motor", 100);
    plant.free_lots("pump", 95);
    plant.part_need("motor", "wire", Decimal::new(5, 1), Decimal::ONE_HUNDRED);
    plant.part_need("pump", "seal", Decimal::ONE, Decimal::new(98_039_216, 6));
    plant.sale("pump", 71, 14);
    plant.sale("pump", 71, 24);
    plant
}

/// New orders of an item in each plan, without equal plans in a row.
fn ordered(days: &[Day], item: &str) -> Vec<Vec<u32>> {
    let units = |day: &Day| {
        let lots = day.view.planned.iter().filter(|lot| lot.place.0 == item);
        // A fraction gives no number, so the comparison fails.
        lots.map(|lot| lot.quantity.normalize().to_string().parse().unwrap_or(0))
            .collect()
    };
    let mut plans: Vec<Vec<_>> = days.iter().map(units).collect();
    plans.dedup();
    plans
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_lost_units_give_the_same_orders_as_post_scrap(pool: PgPool) -> TestResult {
    // The second motor job replaces the lost unit of the first one and loses it again. The
    // first pump job loses 4 units, which is the planned loss, and then 3 more.
    let losses = [
        ("motor", 1, 0, 1),
        ("motor", 2, 1, 1),
        ("motor", 4, 1, 2),
        ("pump", 1, 0, 4),
        ("pump", 1, 1, 3),
    ];
    let days = run_with_losses(&pool, &pumps(1), &losses).await?;
    // Each missing motor is planned once. 4 more pumps start for the 3 missing ones.
    // The first 75 leave the plan at release, before the first loss.
    let motors: [&[u32]; 10] = [
        &[75, 75],
        &[75],
        &[1, 75],
        &[75],
        &[1, 75],
        &[75],
        &[4],
        &[],
        &[2],
        &[],
    ];
    assert_eq!(ordered(&days, "motor"), motors);
    let pumps: [&[u32]; 4] = [&[71, 71], &[71], &[3, 71], &[]];
    assert_eq!(ordered(&days, "pump"), pumps);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_a_job_without_units_gives_the_same_new_orders(pool: PgPool) -> TestResult {
    let days = run_with_losses(&pool, &pumps(0), &[("motor", 1, 0, 75)]).await?;
    // The lost motors used their wires, so MRP orders both again.
    let motors: [&[u32]; 5] = [&[75, 75], &[75], &[75, 75], &[75], &[]];
    assert_eq!(ordered(&days, "motor"), motors);
    let wires: [&[u32]; 5] = [&[38, 38], &[38], &[38, 38], &[38], &[]];
    assert_eq!(ordered(&days, "wire"), wires);
    Ok(())
}

/// Test 13 of the order of the whole units, for the case with a second site and transfers.
///
/// The plans with the memory are equal. Without it the lots differ for the same reasons as in
/// case C, so only their number is here.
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

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_d_has_the_same_schedule_without_a_release_ahead(pool: PgPool) -> TestResult {
    run(&pool, &case_d(), 0).await?;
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

#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_starts_with_the_same_unscheduled_bookings(pool: PgPool) -> TestResult {
    let plant = case_a();
    let shop = Shop::new(&pool, &plant).await?;
    let options = shop.mrp_options(date(0), wamn_mrp::RunType::Authoritative);
    let run = wamn_mrp::run(&pool, &options).await?.run_id;
    let lot: Uuid = sqlx::query_scalar(
        "SELECT planned_order_id FROM mrp_planned_order_load WHERE mrp_run_id=$1 ORDER BY load_date LIMIT 1"
    ).bind(run).fetch_one(&pool).await?;
    let firm = wamn_mrp::firm_planned_order(&pool, lot).await?.id;
    for converted in [false, true] {
        if converted {
            wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
        }
        let application = wamn_mrp::extract(&pool, &options.extract).await?.snapshot;
        let expected = application.capacity.ok_or("capacity")?.stored_operations;
        assert!(!expected.is_empty());
        let settings = complete_settings(&pool, plant.settings().into()).await?;
        let start = start_data(&pool, &settings).await?;
        let jobs = &start.bases[0].opening.jobs;
        assert_eq!(jobs.len(), 1);
        let actual = jobs[0].1.booked.as_ref().ok_or("missing opening hours")?;
        assert_eq!(actual.len(), expected.len());
        for (a, b) in actual.iter().zip(expected) {
            assert_eq!(a.work_center_id, b.work_center_id);
            assert_eq!(a.days, b.days);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publication_copies_the_daily_hours_when_firming(pool: PgPool) -> TestResult {
    let plant = case_c();
    let shop = Shop::new(&pool, &plant).await?;
    sqlx::query("UPDATE system_setting SET firm_window_days=NULL")
        .execute(&pool)
        .await?;
    let (run, _) = shop.run_commands(date(0)).await?;
    let (planned, copied): (i64,i64) = sqlx::query_as(
        "SELECT count(*), count(h.load_date)
         FROM mrp_planned_order_load l
         LEFT JOIN mrp_firm_planned_order f ON f.origin_run_id=l.mrp_run_id AND f.origin_planned_order_id=l.planned_order_id
         LEFT JOIN mrp_firm_planned_order_load h ON h.firm_planned_order_id=f.id AND h.bom_operation_id=l.bom_operation_id
           AND h.work_center_id=l.work_center_id AND h.load_date=l.load_date AND h.load_s=l.load_s AND h.xmin=f.xmin
         WHERE l.mrp_run_id=$1"
    ).bind(run).fetch_one(&pool).await?;
    assert!(planned > 0);
    assert_eq!(planned, copied);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_a_on_the_database(pool: PgPool) -> TestResult {
    run(&pool, &case_a(), 7).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_b_on_the_database(pool: PgPool) -> TestResult {
    run(&pool, &case_b(), 7).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_c_on_the_database(pool: PgPool) -> TestResult {
    run(&pool, &case_c(), 7).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_case_d_on_the_database(pool: PgPool) -> TestResult {
    run(&pool, &case_d(), 7).await
}
