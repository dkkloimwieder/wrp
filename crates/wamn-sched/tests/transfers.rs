//! Transfers of an MRP run in the snapshot, the schedule and the stored rows.

mod common;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use common::mrp::manufacturing::Bom;
use common::mrp::planning::Policy;
use common::{Fixture, SchedFixture, at, snapshot_at};
use sched_core::{
    CapacityMode, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, SchedTime, TransferRef,
    schedule, verify_schedule,
};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_mrp::{convert_firm_planned_order, firm_planned_order};
use wamn_sched::test_util::{admit, complete};
use wamn_sched::{ExtractOptions, MaterialScope, RunOptions, RunOutcome, RunType, extract, run};

#[path = "transfers/random.rs"]
mod random;

const HOUR: i64 = 3600;

/// How the origin gets the part.
#[derive(Clone, Copy)]
enum Source {
    /// Production from Day 1 that takes the given number of hours.
    Make(i32),
    /// A purchase with a lead time in days.
    Buy(i32),
    /// Stock on hand.
    Stock,
}

/// An assembly on Day 4 needs a part that leaves the origin on Day 2.
struct Shop {
    origin: Fixture,
    dest: Fixture,
    part: Uuid,
    assembly: Uuid,
    bom: Bom,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Row {
    planned_dispatch_at: Option<DateTime<Utc>>,
    due_at: DateTime<Utc>,
    dispatch_at: Option<DateTime<Utc>>,
    arrival_at: Option<DateTime<Utc>>,
    available_at: Option<DateTime<Utc>>,
    late_s: i64,
    status_reason: Option<String>,
}

impl Row {
    /// A trip from Day 2 to Day 4 that leaves some hours after its plan.
    fn delayed(hours: i64) -> Self {
        let delay = Duration::hours(hours);
        Self {
            planned_dispatch_at: Some(at(2)),
            due_at: at(4),
            dispatch_at: Some(at(2) + delay),
            arrival_at: Some(at(4) + delay),
            available_at: Some(at(4) + delay),
            late_s: hours * HOUR,
            status_reason: (hours > 0).then(|| "insufficient_lead_time".into()),
        }
    }

    /// A transfer without a trip.
    fn blocked(reason: &str) -> Self {
        Self {
            planned_dispatch_at: Some(at(2)),
            due_at: at(4),
            dispatch_at: None,
            arrival_at: None,
            available_at: None,
            late_s: 0,
            status_reason: Some(reason.into()),
        }
    }
}

async fn machine(f: &Fixture, code: &str) -> Result<()> {
    let s = SchedFixture { base: f };
    let calendar = s.calendar(code).await?;
    s.exception(calendar, at(0), at(90), true).await?;
    s.resource(code, calendar, "work_center", Some(f.site.work_center))
        .await?;
    Ok(())
}

async fn takes(pool: &PgPool, operation: Uuid, hours: i32) -> Result<()> {
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s) VALUES ($1, $2)",
    )
    .bind(operation)
    .bind(hours * 3600)
    .execute(pool)
    .await?;
    Ok(())
}

async fn closed(f: &Fixture, days: &[i32]) -> Result<()> {
    for &day in days {
        sqlx::query(
            "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
             VALUES ($1, $2, false)",
        )
        .bind(f.site.calendar)
        .bind(at(day).date_naive())
        .execute(&f.pool)
        .await?;
    }
    Ok(())
}

async fn mrp(pool: &PgPool) -> Result<Uuid> {
    let outcome = wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    Ok(outcome.run_id)
}

fn options(mrp_run: Uuid) -> RunOptions {
    RunOptions {
        extract: ExtractOptions {
            snapshot_at: snapshot_at(),
            horizon_end_at: at(20),
            capacity_mode: CapacityMode::Infinite,
            direction: sched_core::Direction::Forward,
            material_mode: MaterialConstraintMode::On,
            supply_links: None,
            material_scope: MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: sched_core::PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: Some(mrp_run),
        },
        run_type: RunType::Simulation,
    }
}

async fn transfers(pool: &PgPool, run: Uuid) -> Result<Vec<Row>> {
    Ok(sqlx::query_as(
        "SELECT planned_dispatch_at, due_at, dispatch_at, arrival_at, available_at, late_s, status_reason
         FROM sched_transfer WHERE sched_run_id = $1 AND (status = 'scheduled') = (dispatch_at IS NOT NULL)
         ORDER BY due_at, durable_key",
    )
    .bind(run)
    .fetch_all(pool)
    .await?)
}

/// Start and reason of each operation of an item in route order.
async fn steps(
    pool: &PgPool,
    run: Uuid,
    item: Uuid,
) -> Result<Vec<(Option<DateTime<Utc>>, Option<String>)>> {
    Ok(sqlx::query_as(
        "SELECT s.scheduled_start_at, s.status_reason
         FROM sched_operation_schedule s
         JOIN sched_order o ON (o.sched_run_id, o.id) = (s.sched_run_id, s.sched_order_id)
         WHERE s.sched_run_id = $1 AND o.item_id = $2 ORDER BY o.durable_key, s.line_number",
    )
    .bind(run)
    .bind(item)
    .fetch_all(pool)
    .await?)
}

/// Types and texts of the messages on transfers.
async fn messages(pool: &PgPool, run: Uuid) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT m.exception_type, m.reason FROM sched_exception_message m
         JOIN sched_transfer t ON (t.sched_run_id, t.id) = (m.sched_run_id, m.sched_transfer_id)
         WHERE m.sched_run_id = $1 ORDER BY m.exception_type, m.reason",
    )
    .bind(run)
    .fetch_all(pool)
    .await?)
}

/// Reason that the only operation of an item has no start.
async fn blocked_message(pool: &PgPool, run: Uuid, item: Uuid) -> Result<(String, String)> {
    Ok(sqlx::query_as(
        "SELECT m.exception_type, m.reason FROM sched_exception_message m
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.id) = (m.sched_run_id, m.operation_schedule_id)
         JOIN sched_order o ON (o.sched_run_id, o.id) = (s.sched_run_id, s.sched_order_id)
         WHERE m.sched_run_id = $1 AND o.item_id = $2 AND s.status = 'unscheduled'
           AND s.status_reason = m.exception_type",
    )
    .bind(run)
    .bind(item)
    .fetch_one(pool)
    .await?)
}

impl Shop {
    async fn new(pool: &PgPool, source: Source, qty: i32) -> Result<Self> {
        Self::with(pool, source, qty, 2, 5).await
    }

    async fn with(
        pool: &PgPool,
        source: Source,
        qty: i32,
        transit_days: i32,
        need: i32,
    ) -> Result<Self> {
        let origin = Fixture::new(pool.clone()).await?;
        let mut dest = origin.clone();
        dest.site = origin.site("dest", origin.site.subsidiary, 127).await?;
        machine(&origin, "west").await?;
        machine(&dest, "east").await?;
        let part = origin.item("part").await?;
        dest.policy(part, Policy::default()).await?;
        dest.transfer(part, origin.site.id, transit_days).await?;
        match source {
            Source::Make(hours) => {
                let bom = origin.bom("part-route", part).await?;
                origin.make(part, bom, 1).await?;
                takes(pool, bom.operation, hours).await?;
            }
            Source::Buy(days) => {
                origin.buy(part, days).await?;
            }
            Source::Stock => {
                origin.buy(part, 30).await?;
                origin.stock("parts", part, qty).await?;
            }
        }
        let assembly = dest.item("assembly").await?;
        let bom = dest.bom("assembly-route", assembly).await?;
        dest.component(bom, 1, part, 1, 100).await?;
        dest.make(assembly, bom, 1).await?;
        takes(pool, bom.operation, 1).await?;
        let sale = dest.sales_order("sale").await?;
        dest.sales_line(sale, 1, assembly, qty, 0, need).await?;
        Ok(Self {
            origin,
            dest,
            part,
            assembly,
            bom,
        })
    }

    fn pool(&self) -> &PgPool {
        &self.origin.pool
    }

    async fn start(&self, run: Uuid) -> Result<Option<DateTime<Utc>>> {
        let steps = steps(self.pool(), run, self.assembly).await?;
        assert_eq!(steps.len(), 1);
        Ok(steps[0].0)
    }

    /// Schedules with the given options and checks the only transfer and the assembly.
    async fn check(
        &self,
        options: &RunOptions,
        row: &Row,
        start: DateTime<Utc>,
    ) -> Result<RunOutcome> {
        let outcome = run(self.pool(), options).await?;
        let id = outcome.run_id;
        assert_eq!(
            transfers(self.pool(), id).await?.as_slice(),
            std::slice::from_ref(row),
            "{:?}",
            outcome.warnings
        );
        assert_eq!(self.start(id).await?, Some(start));
        assert_eq!(outcome.counts.transfers, 1);
        assert_eq!(outcome.counts.late_transfers, u64::from(row.late_s > 0));
        Ok(outcome)
    }

    async fn planned_transfer(&self, mrp_run: Uuid) -> Result<Uuid> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'transfer'",
        )
        .bind(mrp_run)
        .fetch_one(self.pool())
        .await?)
    }

    /// Converts the only transfer of a new MRP run and returns the run.
    async fn converted(&self) -> Result<Uuid> {
        let mrp_run = mrp(self.pool()).await?;
        let firm = firm_planned_order(self.pool(), self.planned_transfer(mrp_run).await?).await?;
        convert_firm_planned_order(self.pool(), firm.id).await?;
        Ok(mrp_run)
    }

    async fn sql(&self, sql: &str) -> Result<()> {
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(self.pool())
            .await?;
        Ok(())
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_01_late_production_moves_the_transfer_and_the_receiving_job(
    pool: PgPool,
) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let mrp_run = mrp(&pool).await?;
    let mut options = options(mrp_run);
    options.extract.capacity_mode = CapacityMode::Finite;
    let mut shared = Row::delayed(14);
    shared.status_reason = Some("material_delayed".into());
    let outcome = shop
        .check(&options, &shared, at(4) + Duration::hours(14))
        .await?;
    sqlx::query("SELECT id FROM sched_transfer WHERE sched_run_id=$1
        AND supplying_operation_schedule_id IS NOT NULL AND receiving_operation_schedule_id IS NOT NULL")
        .bind(outcome.run_id).fetch_one(&pool).await?;
    options.extract.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    let row = Row::delayed(14);
    let start = at(4) + Duration::hours(14);
    let outcome = shop.check(&options, &row, start).await?;
    let id = outcome.run_id;
    assert_eq!(
        messages(&pool, id)
            .await?
            .into_iter()
            .map(|m| m.0)
            .collect::<Vec<_>>(),
        ["insufficient_lead_time", "late_finish"]
    );

    // The source, the sites, the quantity and both links.
    let stored: (Uuid, Uuid, Uuid, Uuid, String, Uuid, Uuid, String) = sqlx::query_as(
        "SELECT t.planned_order_id, t.item_id, t.src_site_location_id, t.dst_site_location_id,
                trim_scale(t.qty)::text, supplier.item_id, receiver.item_id, t.durable_key
         FROM sched_transfer t
         JOIN sched_operation_schedule a ON a.id = t.supplying_operation_schedule_id
         JOIN sched_order supplier ON supplier.id = a.sched_order_id
         JOIN sched_operation_schedule b ON b.id = t.receiving_operation_schedule_id
         JOIN sched_order receiver ON receiver.id = b.sched_order_id
         WHERE t.sched_run_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (
            shop.planned_transfer(mrp_run).await?,
            shop.part,
            shop.origin.site.id,
            shop.dest.site.id,
            "1".into(),
            shop.part,
            shop.assembly,
            "planned_transfer:test-part/test-site/test-dest/COMMON/2026-01-07/2026-01-09/1".into(),
        )
    );

    options.extract.capacity_mode = CapacityMode::Infinite;
    shop.check(&options, &row, start).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_02_early_production_does_not_move_the_dispatch(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let mut options = options(mrp(&pool).await?);
    for days in [0, -1] {
        options.extract.max_days_early = days;
        let outcome = shop.check(&options, &Row::delayed(0), at(4)).await?;
        let made = steps(&pool, outcome.run_id, shop.part).await?;
        assert_eq!(made[0].0, Some(at(if days == 0 { 1 } else { 0 })));
        assert_eq!(messages(&pool, outcome.run_id).await?, []);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_03_the_transfer_waits_for_the_later_of_two_orders(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(1), 2).await?;
    for (label, hours) in [("slow", 62), ("fast", 20)] {
        let work = shop.origin.work_order(label, shop.part, 1, 0, 1, 2).await?;
        sqlx::query(
            "INSERT INTO sched_work_order_operation_policy (work_order_operation_id, fixed_run_s) VALUES ($1, $2)",
        )
        .bind(work.operation)
        .bind(hours * 3600)
        .execute(&pool)
        .await?;
    }
    let options = options(mrp(&pool).await?);
    let start = at(4) + Duration::hours(14);
    let id = shop.check(&options, &Row::delayed(14), start).await?.run_id;
    let supplier: String = sqlx::query_scalar(
        "SELECT o.durable_key FROM sched_transfer t
         JOIN sched_operation_schedule s ON s.id = t.supplying_operation_schedule_id
         JOIN sched_order o ON o.id = s.sched_order_id WHERE t.sched_run_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(supplier, "work:test-slow");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_04_a_late_first_transfer_moves_the_second(pool: PgPool) -> Result<()> {
    let origin = Fixture::new(pool.clone()).await?;
    machine(&origin, "west").await?;
    let part = origin.item("part").await?;
    let bom = origin.bom("route", part).await?;
    origin.make(part, bom, 1).await?;
    takes(&pool, bom.operation, 38).await?;
    let (mut hub, mut dest) = (origin.clone(), origin.clone());
    hub.site = origin.site("hub", origin.site.subsidiary, 127).await?;
    dest.site = origin.site("dest", origin.site.subsidiary, 127).await?;
    for (f, from, days) in [(&hub, origin.site.id, 1), (&dest, hub.site.id, 2)] {
        f.policy(part, Policy::default()).await?;
        f.transfer(part, from, days).await?;
    }
    let sale = dest.sales_order("sale").await?;
    dest.sales_line(sale, 1, part, 1, 0, 6).await?;
    let outcome = run(&pool, &options(mrp(&pool).await?)).await?;
    let trip = |from: i32, to: i32| {
        let late = Duration::hours(14);
        Row {
            planned_dispatch_at: Some(at(from)),
            due_at: at(to),
            dispatch_at: Some(at(from) + late),
            arrival_at: Some(at(to) + late),
            available_at: Some(at(to) + late),
            late_s: 14 * HOUR,
            status_reason: Some("insufficient_lead_time".into()),
        }
    };
    assert_eq!(
        transfers(&pool, outcome.run_id).await?,
        [trip(3, 4), trip(4, 6)]
    );
    // The second transfer has no operation at either end.
    let links: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT supplying_operation_schedule_id IS NOT NULL, receiving_operation_schedule_id IS NOT NULL
         FROM sched_transfer WHERE sched_run_id = $1 ORDER BY due_at",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(links, [(true, false), (false, false)]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_05_closed_days_move_dispatch_and_arrival(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let options = options(mrp(&pool).await?);
    // The sites close after MRP has planned.
    closed(&shop.origin, &[2, 3]).await?;
    let row = |arrival: i32| Row {
        dispatch_at: Some(at(4)),
        arrival_at: Some(at(arrival)),
        available_at: Some(at(arrival)),
        late_s: i64::from(arrival - 4) * 24 * HOUR,
        status_reason: Some("insufficient_lead_time".into()),
        ..Row::delayed(0)
    };
    shop.check(&options, &row(6), at(6)).await?;
    closed(&shop.dest, &[6]).await?;
    shop.check(&options, &row(7), at(7)).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_plan_can_start_in_each_pass_of_a_repeated_midnight_hour(pool: PgPool) -> Result<()> {
    // The clock goes back from 01:00 to 00:00 on October 25, at 01:00 UTC. This is Day 293.
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    Shop::with(&pool, Source::Stock, 1, 2, 296).await?;
    let second: DateTime<Utc> = "2026-10-25T01:00:00Z".parse()?;
    for (minutes, first_midnight, change) in [(-30, -30, Some(30)), (30, -90, Some(-30))] {
        let start = second + Duration::minutes(minutes);
        let plan = wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(start),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        };
        let mut options = options(wamn_mrp::run(&pool, &plan).await?.run_id);
        options.extract.snapshot_at = start;
        options.extract.horizon_end_at = start + Duration::days(10);
        let snapshot = extract(&pool, &options.extract).await?.snapshot;
        let day = snapshot.local_days[0];
        let minute = |at: SchedTime| at.0 / 60;
        // Both passes belong to the date that started at 00:00 UTC.
        assert_eq!(minute(day.start_at), first_midnight, "{start}");
        assert_eq!(day.clock_change_at.map(minute), change, "{start}");
        for site in &snapshot.site_day_tables {
            let open = site.working_days[0];
            assert_eq!(
                (open.day_start_at, open.day_end_at),
                (day.start_at, day.end_at)
            );
        }
        let id = run(&pool, &options).await?.run_id;
        let rows = transfers(&pool, id).await?;
        let trip = (rows[0].dispatch_at, rows[0].arrival_at);
        let leaves = start;
        assert_eq!(
            trip,
            (
                Some(leaves),
                Some(second + Duration::minutes(30) + Duration::days(2))
            )
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_06_zero_transit_days_need_a_day_open_at_both_sites(pool: PgPool) -> Result<()> {
    let shop = Shop::with(&pool, Source::Make(5), 1, 0, 5).await?;
    let options = options(mrp(&pool).await?);
    let row = |day: i32| Row {
        planned_dispatch_at: Some(at(4)),
        dispatch_at: Some(at(day)),
        arrival_at: Some(at(day)),
        available_at: Some(at(day)),
        late_s: i64::from(day - 4) * 24 * HOUR,
        status_reason: (day > 4).then(|| "insufficient_lead_time".into()),
        ..Row::delayed(0)
    };
    shop.check(&options, &row(4), at(4)).await?;
    closed(&shop.origin, &[4]).await?;
    closed(&shop.dest, &[5]).await?;
    shop.check(&options, &row(6), at(6)).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_07_goods_processing_applies_at_both_sites(pool: PgPool) -> Result<()> {
    // MRP plans production on Day 2, dispatch on Day 4 and arrival on Day 6.
    let shop = Shop::with(&pool, Source::Make(62), 1, 2, 8).await?;
    let slow = Policy {
        gr_processing_days: 1,
        ..Policy::default()
    };
    for f in [&shop.origin, &shop.dest] {
        f.policy(shop.part, slow).await?;
    }
    let mut options = options(mrp(&pool).await?);
    // Production ends on Day 4 at 14:00. The parts are usable on Day 5.
    let row = Row {
        planned_dispatch_at: Some(at(4)),
        due_at: at(6),
        dispatch_at: Some(at(5)),
        arrival_at: Some(at(7)),
        available_at: Some(at(8)),
        late_s: 24 * HOUR,
        status_reason: Some("insufficient_lead_time".into()),
    };
    shop.check(&options, &row, at(8)).await?;

    // The availability is known even if it lies after the horizon.
    options.extract.horizon_end_at = at(7);
    let id = run(&pool, &options).await?.run_id;
    assert_eq!(transfers(&pool, id).await?, [row]);
    assert_eq!(
        steps(&pool, id, shop.assembly).await?,
        [(None, Some("no_fit_in_horizon".into()))]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_07_firm_transfer_keeps_its_processing_interval(pool: PgPool) -> Result<()> {
    let shop = Shop::with(&pool, Source::Make(5), 1, 2, 8).await?;
    let policy = |gr_processing_days| Policy {
        gr_processing_days,
        ..Policy::default()
    };
    shop.dest.policy(shop.part, policy(1)).await?;
    let mrp_run = mrp(&pool).await?;
    firm_planned_order(&pool, shop.planned_transfer(mrp_run).await?).await?;
    shop.dest.policy(shop.part, policy(3)).await?;
    let row = Row {
        planned_dispatch_at: Some(at(4)),
        due_at: at(6),
        dispatch_at: Some(at(4)),
        arrival_at: Some(at(6)),
        available_at: Some(at(7)),
        late_s: 0,
        status_reason: None,
    };
    shop.check(&options(mrp_run), &row, at(7)).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_08_stock_keeps_the_plan(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Stock, 1).await?;
    let options = options(mrp(&pool).await?);
    let id = shop.check(&options, &Row::delayed(0), at(4)).await?.run_id;
    let linked: bool = sqlx::query_scalar(
        "SELECT supplying_operation_schedule_id IS NOT NULL FROM sched_transfer WHERE sched_run_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(!linked);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_08_a_purchase_gives_its_date_only_with_material_checks(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Buy(3), 1).await?;
    let mut options = options(mrp(&pool).await?);
    let row = Row {
        status_reason: Some("material_delayed".into()),
        ..Row::delayed(24)
    };
    shop.check(&options, &row, at(5)).await?;
    options.extract.material_mode = MaterialConstraintMode::Off;
    shop.check(&options, &Row::delayed(0), at(4)).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn material_off_keeps_the_edges_of_transfers(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let mut options = options(mrp(&pool).await?);
    options.extract.material_mode = MaterialConstraintMode::Off;
    let start = at(4) + Duration::hours(14);
    shop.check(&options, &Row::delayed(14), start).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_09_blocked_or_ejected_production_blocks_the_chain(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(1000), 1).await?;
    let options = options(mrp(&pool).await?);
    let id = run(&pool, &options).await?.run_id;
    assert_eq!(
        transfers(&pool, id).await?,
        [Row::blocked("predecessor_unscheduled")]
    );
    assert_eq!(
        blocked_message(&pool, id, shop.assembly).await?.0,
        "predecessor_unscheduled"
    );

    // Without a fixed time or a rate, the order has invalid data.
    shop.sql(
        "UPDATE sched_bom_operation_policy SET fixed_run_s = NULL WHERE fixed_run_s = 3600000",
    )
    .await?;
    let id = run(&pool, &options).await?.run_id;
    assert_eq!(
        transfers(&pool, id).await?,
        [Row::blocked("material_unavailable")]
    );
    let messages = messages(&pool, id).await?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, "material_unavailable");
    assert!(
        messages[0].1.contains(
            "It waits for planned:test-part/test-site/COMMON/2026-01-06/2026-01-07/1, which has invalid data."
        ),
        "{}",
        messages[0].1
    );
    assert_eq!(
        blocked_message(&pool, id, shop.assembly).await?.0,
        "predecessor_unscheduled"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_10_firmed_converted_and_partly_dispatched_transfers_wait(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 2).await?;
    let mrp_run = mrp(&pool).await?;
    let start = at(4) + Duration::hours(14);
    let stored = async |run: Uuid| -> Result<(String, String)> {
        Ok(sqlx::query_as(
            "SELECT CASE WHEN firm_planned_order_id IS NOT NULL THEN 'firm'
                         WHEN transfer_order_line_id IS NOT NULL THEN 'line' END,
                    trim_scale(qty)::text FROM sched_transfer WHERE sched_run_id = $1",
        )
        .bind(run)
        .fetch_one(&pool)
        .await?)
    };
    let row = Row::delayed(14);
    let firm = firm_planned_order(&pool, shop.planned_transfer(mrp_run).await?).await?;
    let id = shop.check(&options(mrp_run), &row, start).await?.run_id;
    assert_eq!(stored(id).await?, ("firm".into(), "2".into()));
    // The dispatch requirement of a later MRP run names the firm line.
    let later = mrp(&pool).await?;
    shop.check(&options(later), &row, start).await?;

    convert_firm_planned_order(&pool, firm.id).await?;
    for run in [mrp_run, later] {
        let id = shop.check(&options(run), &row, start).await?.run_id;
        assert_eq!(stored(id).await?, ("line".into(), "2".into()));
    }
    let direct = mrp(&pool).await?;
    shop.check(&options(direct), &row, start).await?;

    // One unit is on its way. Only the other one waits for production.
    shop.sql("UPDATE transfer_order_line SET fulfilled_quantity = 1")
        .await?;
    for run in [mrp_run, later, direct, mrp(&pool).await?] {
        let outcome = shop.check(&options(run), &row, start).await?;
        assert_eq!(stored(outcome.run_id).await?, ("line".into(), "1".into()));
        assert_eq!(outcome.warnings, Vec::<String>::new());
    }

    // Without a balance to dispatch, the goods are external supply with their date.
    shop.sql("UPDATE transfer_order_line SET fulfilled_quantity = 2")
        .await?;
    let id = run(&pool, &options(mrp(&pool).await?)).await?.run_id;
    assert_eq!(transfers(&pool, id).await?, []);
    assert_eq!(shop.start(id).await?, Some(at(4)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_10_a_unit_on_its_way_keeps_its_date(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(62), 1).await?;
    let sale = shop.dest.sales_order("second").await?;
    shop.dest
        .sales_line(sale, 1, shop.assembly, 1, 0, 6)
        .await?;
    let order = shop
        .dest
        .transfer_order("both", shop.origin.site.id, 2, 4)
        .await?;
    shop.dest
        .transfer_line(order, 1, shop.part, 2, 0, 0)
        .await?;
    let before = mrp(&pool).await?;
    let starts = async |mrp_run: Uuid| -> Result<Vec<Option<DateTime<Utc>>>> {
        let outcome = run(&pool, &options(mrp_run)).await?;
        assert_eq!(outcome.warnings, Vec::<String>::new());
        let steps = steps(&pool, outcome.run_id, shop.assembly).await?;
        Ok(steps.into_iter().map(|step| step.0).collect())
    };
    // The production ends on Day 3 at 14:00. The jobs are planned for Day 4 and Day 5.
    let rest = Some(at(5) + Duration::hours(14));
    assert_eq!(starts(before).await?, [rest, rest]);
    // A smaller order does not put a unit on its way.
    shop.sql("UPDATE transfer_order_line SET quantity = 1")
        .await?;
    assert_eq!(starts(before).await?, [rest, rest]);

    shop.sql("UPDATE transfer_order_line SET quantity = 2, fulfilled_quantity = 1")
        .await?;
    for mrp_run in [before, mrp(&pool).await?] {
        assert_eq!(starts(mrp_run).await?, [Some(at(4)), rest]);
    }
    let link: String = sqlx::query_scalar(
        "SELECT o.durable_key FROM sched_transfer t
         JOIN sched_operation_schedule s ON s.id = t.receiving_operation_schedule_id
         JOIN sched_order o ON o.id = s.sched_order_id
         WHERE t.sched_run_id = (SELECT id FROM sched_run WHERE mrp_run_id = $1 ORDER BY id DESC LIMIT 1)",
    )
    .bind(before)
    .fetch_one(&pool)
    .await?;
    assert!(link.contains("2026-01-10"), "{link}");

    // The new delivery date, a closed day and goods processing apply to the unit on its way.
    shop.sql("UPDATE transfer_order SET delivery_at = '2026-01-10'")
        .await?;
    assert_eq!(starts(before).await?[0], Some(at(5)));
    closed(&shop.dest, &[5]).await?;
    assert_eq!(starts(before).await?[0], Some(at(6)));
    let slow = Policy {
        gr_processing_days: 2,
        ..Policy::default()
    };
    shop.dest.policy(shop.part, slow).await?;
    for mrp_run in [before, mrp(&pool).await?] {
        assert_eq!(starts(mrp_run).await?[0], Some(at(7)));
    }

    // Without a usable delivery date, both jobs wait for the rest.
    shop.sql("UPDATE transfer_order SET delivery_at = NULL")
        .await?;
    let waiting = starts(before).await?;
    assert_eq!(waiting[0], waiting[1]);
    assert!(waiting[0] > Some(at(7)), "{waiting:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_10_a_unit_of_a_converted_transfer_keeps_its_date(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(62), 1).await?;
    let sale = shop.dest.sales_order("second").await?;
    shop.dest
        .sales_line(sale, 1, shop.assembly, 1, 0, 6)
        .await?;
    shop.sql("UPDATE item_source SET min_order_qty = 2 WHERE source_type = 'transfer'")
        .await?;
    let planned = mrp(&pool).await?;
    let firm = firm_planned_order(&pool, shop.planned_transfer(planned).await?).await?;
    let firmed = mrp(&pool).await?;
    convert_firm_planned_order(&pool, firm.id).await?;
    shop.sql("UPDATE transfer_order_line SET fulfilled_quantity = 1")
        .await?;
    // Both MRP runs are older than the dispatch and know no transfer order line.
    for mrp_run in [planned, firmed, mrp(&pool).await?] {
        let id = run(&pool, &options(mrp_run)).await?.run_id;
        let starts: Vec<_> = steps(&pool, id, shop.assembly)
            .await?
            .into_iter()
            .map(|step| step.0)
            .collect();
        let rest = at(5) + Duration::hours(14);
        assert_eq!(starts, [Some(at(4)), Some(rest)]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_12_transfers_that_supply_each_other_are_ejected(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let other = shop.origin.item("other").await?;
    for f in [&shop.origin, &shop.dest] {
        f.policy(other, Policy::default()).await?;
        f.buy(other, 30).await?;
    }
    let trips = [
        ("there", &shop.dest, shop.origin.site.id, 3),
        ("back", &shop.origin, shop.dest.site.id, 5),
    ];
    for (label, f, from, day) in trips {
        let order = f.transfer_order(label, from, day, day + 2).await?;
        f.transfer_line(order, 1, other, 1, 0, 0).await?;
    }
    let mrp_run = mrp(&pool).await?;
    let cycles: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_action_message WHERE mrp_run_id = $1 AND action_type = 'dependency_cycle'",
    )
    .bind(mrp_run)
    .fetch_one(&pool)
    .await?;
    assert!(cycles > 0);

    let [there, back] = ["transfer:test-there-1", "transfer:test-back-1"];
    let mut options = options(mrp_run);
    for mode in [MaterialConstraintMode::On, MaterialConstraintMode::Off] {
        options.extract.material_mode = mode;
        let outcome = run(&pool, &options).await?;
        let id = outcome.run_id;
        let status: Vec<Option<String>> = transfers(&pool, id)
            .await?
            .into_iter()
            .map(|row| row.status_reason)
            .collect();
        let ejected = Some("invalid_data".to_owned());
        assert_eq!(status, [None, ejected.clone(), ejected]);
        assert_eq!(
            messages(&pool, id).await?,
            [[back, there], [there, back]].map(|[a, b]| (
                "invalid_data".to_owned(),
                format!("Transfer {a}: It waits for its own goods: {a} -> {b} -> {a}.")
            ))
        );
        // The rest of the plan does not wait for them.
        assert_eq!(shop.start(id).await?, Some(at(4)));
    }

    options.extract.fail_fast = true;
    let error = run(&pool, &options)
        .await
        .err()
        .context("accepted transfers that supply each other")?;
    assert!(error.is_invalid_transfer(), "{error}");
    assert!(error.to_string().contains(back), "{error}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_11_order_scope_moves_the_first_step_to_the_arrival(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let first: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id, type_id, status_id)
         SELECT bom_revision_id, 5, number || '-prepare', work_center_id, type_id, status_id
         FROM bom_operation WHERE id = $1 RETURNING id",
    )
    .bind(shop.bom.operation)
    .fetch_one(&pool)
    .await?;
    takes(&pool, first, 1).await?;
    let mut options = options(mrp(&pool).await?);
    let arrival = at(4) + Duration::hours(14);
    for (scope, start, second) in [
        (MaterialScope::Operation, at(4), arrival),
        (MaterialScope::Order, arrival, arrival + Duration::hours(1)),
    ] {
        options.extract.material_scope = scope;
        let id = run(&pool, &options).await?.run_id;
        let starts: Vec<_> = steps(&pool, id, shop.assembly)
            .await?
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(starts, [Some(start), Some(second)], "{scope:?}");
        // The link names the step that uses the part.
        let line: i32 = sqlx::query_scalar(
            "SELECT s.line_number FROM sched_transfer t
             JOIN sched_operation_schedule s ON s.id = t.receiving_operation_schedule_id
             WHERE t.sched_run_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(line, 10, "{scope:?}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_12_invalid_transfers_are_ejected_by_name(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let mut options = options(shop.converted().await?);
    shop.origin.units("weight").await?;
    let number: String = sqlx::query_scalar("SELECT number FROM transfer_order_line")
        .fetch_one(&pool)
        .await?;
    let key = format!("transfer:{number}");
    let valid = "UPDATE transfer_order SET dispatch_at = '2026-01-07', delivery_at = '2026-01-09';
                 UPDATE item_source SET active = true;
                 UPDATE transfer_order_line SET uom_id =
                     (SELECT id FROM unit_of_measure WHERE code = 'test-units-each')";
    for (change, reason) in [
        (
            "UPDATE transfer_order SET delivery_at = '2026-01-06'",
            "transfer_order.delivery_at is 2026-01-06. It precedes dispatch_at 2026-01-07.",
        ),
        (
            "UPDATE transfer_order SET delivery_at = 'infinity'",
            "transfer_order.delivery_at is infinity. It must be a timestamp in the supported range.",
        ),
        (
            "UPDATE transfer_order SET dispatch_at = '-infinity'",
            "transfer_order.dispatch_at is -infinity. It must be a timestamp in the supported range.",
        ),
        (
            "UPDATE transfer_order SET delivery_at = NULL; UPDATE item_source SET active = false",
            "transfer_order.delivery_at is missing. The transit time is unknown, because there is no single active transfer source.",
        ),
        (
            "UPDATE transfer_order_line SET uom_id =
                 (SELECT id FROM unit_of_measure WHERE code = 'test-weight-case')",
            "transfer_order_line.uom_id is test-weight-case. It must belong to the item's quantity family.",
        ),
    ] {
        shop.sql(change).await?;
        options.extract.fail_fast = false;
        let outcome = run(&pool, &options).await?;
        let id = outcome.run_id;
        assert_eq!(
            (outcome.counts.transfers, outcome.counts.late_transfers),
            (1, 0)
        );
        let rows = transfers(&pool, id).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status_reason.as_deref(), Some("invalid_data"));
        assert_eq!(
            messages(&pool, id).await?,
            [("invalid_data".into(), format!("Transfer {key}: {reason}"))]
        );
        let (exception_type, waiting) = blocked_message(&pool, id, shop.assembly).await?;
        assert_eq!(exception_type, "material_unavailable");
        assert!(
            waiting.contains(&format!("It waits for {key}, which has invalid data.")),
            "{waiting}"
        );

        options.extract.fail_fast = true;
        let error = run(&pool, &options)
            .await
            .err()
            .context("accepted an invalid transfer")?;
        assert!(error.is_invalid_transfer(), "{error}");
        assert!(error.to_string().contains(&key) && error.to_string().contains(reason));
        shop.sql(valid).await?;
    }
    shop.check(&options, &Row::delayed(0), at(4)).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_12_a_firm_transfer_without_a_finite_date_is_ejected(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let mrp_run = mrp(&pool).await?;
    firm_planned_order(&pool, shop.planned_transfer(mrp_run).await?).await?;
    shop.sql(
        "UPDATE mrp_firm_planned_order SET receipt_date = 'infinity', available_date = 'infinity'",
    )
    .await?;
    let id = run(&pool, &options(mrp_run)).await?.run_id;
    let rows = transfers(&pool, id).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].planned_dispatch_at, rows[0].due_at),
        (Some(at(2)), at(20))
    );
    let messages = messages(&pool, id).await?;
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0].1.ends_with(
            "mrp_firm_planned_order.receipt_date is infinity. It must be a finite date."
        ),
        "{messages:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_missing_date_uses_the_transit_days_of_the_source(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let options = options(shop.converted().await?);
    shop.sql("UPDATE transfer_order SET delivery_at = NULL")
        .await?;
    // Without a delivery date, the horizon is the due time, as for a work order.
    let row = Row {
        due_at: at(20),
        late_s: 0,
        status_reason: Some("predecessor_delayed".into()),
        ..Row::delayed(14)
    };
    let start = at(4) + Duration::hours(14);
    shop.check(&options, &row, start).await?;

    // Without a dispatch date, the goods can leave when they are ready.
    shop.sql("UPDATE transfer_order SET dispatch_at = NULL, delivery_at = '2026-01-09'")
        .await?;
    let row = Row {
        planned_dispatch_at: None,
        ..Row::delayed(14)
    };
    shop.check(&options, &row, start).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_larger_or_unknown_quantity_blocks_the_transfer_with_a_warning(
    pool: PgPool,
) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(5), 1).await?;
    let mrp_run = shop.converted().await?;
    shop.sql("UPDATE transfer_order_line SET quantity = 3")
        .await?;
    let outcome = run(&pool, &options(mrp_run)).await?;
    let blocked = [Row::blocked("material_unavailable")];
    assert_eq!(transfers(&pool, outcome.run_id).await?, blocked);
    let number: String = sqlx::query_scalar("SELECT number FROM transfer_order_line")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        outcome.warnings,
        [format!(
            "Transfer transfer:{number} has 3 base units to dispatch. MRP run {mrp_run} required 1. MRP must run again."
        )]
    );

    // A transfer order from after the MRP run has no dispatch requirement in it.
    shop.sql(
        "UPDATE transfer_order_line SET quantity = 1;
         UPDATE mrp_firm_planned_order SET converted_transfer_order_id = NULL, status = 'cancelled'",
    )
    .await?;
    let outcome = run(&pool, &options(mrp_run)).await?;
    assert_eq!(transfers(&pool, outcome.run_id).await?, blocked);
    assert_eq!(
        outcome.warnings,
        [format!(
            "The dispatch of transfer transfer:{number} is missing from MRP run {mrp_run}."
        )]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_origin_outside_the_mrp_scope_is_external_supply(pool: PgPool) -> Result<()> {
    let mut shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let foreign = shop.origin.subsidiary("foreign").await?;
    sqlx::query("UPDATE location SET subsidiary_id = $1 WHERE site_location_id = $2")
        .bind(foreign)
        .bind(shop.origin.site.id)
        .execute(&pool)
        .await?;
    shop.origin.site.subsidiary = foreign;
    let mut extract = wamn_mrp::ExtractOptions::new(snapshot_at());
    extract.scope_subsidiary_id = Some(shop.dest.site.subsidiary);
    let scoped = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract,
            run_type: wamn_mrp::RunType::Simulation,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    let outcome = run(&pool, &options(scoped)).await?;
    assert_eq!(transfers(&pool, outcome.run_id).await?, []);
    assert_eq!(outcome.warnings, Vec::<String>::new());
    assert_eq!(shop.start(outcome.run_id).await?, Some(at(4)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_13_verification_rejects_impossible_trips(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let mrp_run = mrp(&pool).await?;
    closed(&shop.dest, &[5]).await?;
    let data = extract(&pool, &options(mrp_run).extract).await?;
    let valid = schedule(&data.snapshot)?;
    verify_schedule(&data.snapshot, &valid)?;
    let day = 24 * HOUR;
    let ready = 2 * day + 14 * HOUR;
    for (dispatch, arrival) in [
        // Before the supply is finished.
        (ready - 1, ready + 2 * day - 1),
        // Too short.
        (ready, ready + 2 * day - 1),
        // On the closed day.
        (3 * day, 5 * day),
    ] {
        let mut result = valid.clone();
        let trip = &mut result.transfers[0];
        trip.dispatch_at = Some(SchedTime(dispatch));
        trip.arrival_at = Some(SchedTime(arrival));
        trip.late_s = arrival.abs_diff(4 * day);
        assert!(
            verify_schedule(&data.snapshot, &result).is_err(),
            "{dispatch} to {arrival}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn split_lots_have_distinct_keys_in_the_order_of_the_plan(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Stock, 2).await?;
    shop.sql("UPDATE item_source SET max_order_qty = 1 WHERE source_type = 'transfer'")
        .await?;
    let data = extract(&pool, &options(mrp(&pool).await?).extract).await?;
    let keys: Vec<_> = data
        .snapshot
        .transfers
        .iter()
        .map(|t| t.durable_key.as_str())
        .collect();
    let first = "planned_transfer:test-part/test-site/test-dest/COMMON/2026-01-07/2026-01-09/1";
    assert_eq!(keys, [first.to_owned(), format!("{first}#2")]);
    assert!(
        data.snapshot
            .transfers
            .iter()
            .all(|t| t.material_status == MaterialStatus::NotRequired && t.transit_days == 2)
    );
    let ends: Vec<_> = data
        .snapshot
        .precedence_edges
        .iter()
        .map(|e| {
            matches!(
                &e.predecessor,
                NodeKey::Transfer(TransferRef::PlannedOrder(_))
            )
        })
        .collect();
    assert_eq!(ends, [true, true]);
    assert!(data.snapshot.local_days.len() >= 21);
    assert_eq!(
        data.snapshot.transfers[0].src_site_location_id,
        ExtKey(shop.origin.site.id.to_string())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn completion_needs_one_result_for_each_transfer(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let options = options(mrp(&pool).await?);
    let data = extract(&pool, &options.extract).await?;
    let valid = schedule(&data.snapshot)?;
    let unknown = TransferRef::PlannedOrder(ExtKey(Uuid::nil().to_string()));
    for case in ["missing", "duplicate", "unknown", "no trip", "message"] {
        let mut result = valid.clone();
        match case {
            "missing" => result.transfers.clear(),
            "duplicate" => result.transfers.push(valid.transfers[0].clone()),
            "unknown" => {
                let mut other = valid.transfers[0].clone();
                other.transfer_ref = unknown.clone();
                result.transfers.push(other);
            }
            "no trip" => result.transfers[0].arrival_at = None,
            _ => {
                for message in &mut result.exceptions {
                    if message.transfer_ref.is_some() {
                        message.transfer_ref = Some(unknown.clone());
                    }
                }
            }
        }
        let mut handle = admit(&pool, &options).await?;
        let outcome = complete(&pool, &mut handle, &data, &result).await;
        assert!(
            outcome.as_ref().is_err_and(|e| e.is_invalid_result()),
            "{case}: {outcome:?}"
        );
    }
    let mut handle = admit(&pool, &options).await?;
    let outcome = complete(&pool, &mut handle, &data, &valid).await?;
    assert_eq!(transfers(&pool, outcome.run_id).await?, [Row::delayed(14)]);
    assert_eq!(
        shop.start(outcome.run_id).await?,
        Some(at(4) + Duration::hours(14))
    );
    // The scheduler never changes an operational transfer order.
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM transfer_order")
        .fetch_one(&pool)
        .await?;
    assert_eq!(orders, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_schedule_does_not_change_transfer_orders(pool: PgPool) -> Result<()> {
    let shop = Shop::new(&pool, Source::Make(38), 1).await?;
    let options = options(shop.converted().await?);
    let rows = async || -> Result<String> {
        Ok(sqlx::query_scalar(
            "SELECT (SELECT string_agg(h::text, ';') FROM transfer_order h)
                 || (SELECT string_agg(l::text, ';') FROM transfer_order_line l)",
        )
        .fetch_one(&pool)
        .await?)
    };
    let before = rows().await?;
    let start = at(4) + Duration::hours(14);
    shop.check(&options, &Row::delayed(14), start).await?;
    assert_eq!(rows().await?, before);
    Ok(())
}
