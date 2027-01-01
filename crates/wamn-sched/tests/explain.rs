//! Stored reasons, gaps, late sales and holders of a finite schedule.

mod common;

use anyhow::Result;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use common::explained::{Example, hour};
use common::{Fixture, SchedFixture, at};
use sched_core::explain::ExplainLimits;
use sched_core::{CapacityMode, MaterialConstraintMode, PriorityPolicy, SchedTime, schedule};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sched::test_util::run_with_limits;
use wamn_sched::{ExtractOptions, RunOptions, RunType, run};

type Time = DateTime<Utc>;
/// Station, start, end, open hours, reason, next item and whether a late sale follows.
type GapRow = (String, Time, Time, i64, String, Option<String>, bool);
/// Line, need day, end, late hours, late days, last item and whether the links agree.
type SaleRow = (Uuid, i64, Time, i64, i32, String, bool);
/// Type, name, late sales, late hours, late days and the hours of the three gap columns.
type HolderRow = (String, String, i32, i64, i64, i64, i64, i64);

const TABLES: [&str; 6] = [
    "sched_start_reason",
    "sched_gap",
    "sched_center_day",
    "sched_sale",
    "sched_holder",
    "sched_holder_sale",
];

async fn count(pool: &PgPool, table: &str, run: Uuid) -> Result<i64> {
    let sql = format!("SELECT count(*) FROM {table} WHERE sched_run_id = $1");
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(run)
        .fetch_one(pool)
        .await?)
}

/// Whether the run has an explanation, and its numbers of holders.
async fn counts(pool: &PgPool, run: Uuid) -> Result<(bool, [Option<i32>; 5])> {
    let row: (bool, Vec<Option<i32>>) = sqlx::query_as(
        "SELECT explained, ARRAY[part_holders, order_holders, operation_holders, transfer_holders,
                                 work_center_holders]
         FROM sched_run WHERE id = $1",
    )
    .bind(run)
    .fetch_one(pool)
    .await?;
    let numbers = row.1.try_into().map_err(|v| anyhow::anyhow!("{v:?}"))?;
    Ok((row.0, numbers))
}

/// Whether the limit of new times stopped the calculation of saved values.
async fn saved_stopped(pool: &PgPool, run: Uuid) -> Result<Option<bool>> {
    let sql = "SELECT saved_stopped FROM sched_run WHERE id = $1";
    Ok(sqlx::query_scalar(sql).bind(run).fetch_one(pool).await?)
}

/// Name of the item of an operation schedule in the example.
const ITEM_OF: &str = "(SELECT split_part(i.number, '-', 2) FROM sched_operation_schedule s
      JOIN sched_order o ON o.id = s.sched_order_id JOIN item i ON i.id = o.item_id WHERE s.id = ";

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Start {
    item: String,
    reason: String,
    holder: Option<String>,
    ready_at: Time,
    first_start_at: Time,
    wait_h: i64,
    improved_start_at: Time,
    gain_h: i64,
    holder_due_later: bool,
    late_sale: bool,
}

#[sqlx::test(migrations = "../../migrations")]
async fn example_reasons_and_gaps_survive_the_database(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let id = run(&pool, &example.options()).await?.run_id;
    let starts: Vec<Start> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ITEM_OF} r.operation_schedule_id) AS item, r.reason,
                coalesce({ITEM_OF} r.holder_operation_id),
                         (SELECT split_part(number, '-', 2) FROM item WHERE id = r.holder_item_id)) AS holder,
                r.ready_at, r.first_start_at, r.wait_s / 3600 AS wait_h, r.improved_start_at,
                r.gain_s / 3600 AS gain_h, r.holder_due_later, r.late_sale
         FROM sched_start_reason r
         WHERE r.sched_run_id = $1 AND r.id = r.operation_schedule_id AND r.wait_s % 3600 = 0 ORDER BY 1"
    )))
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let start =
        |item: &str, reason: &str, holder: Option<&str>, times: [Time; 3], hours: [i64; 2]| Start {
            item: item.into(),
            reason: reason.into(),
            holder: holder.map(Into::into),
            ready_at: times[0],
            first_start_at: times[1],
            improved_start_at: times[2],
            wait_h: hours[0],
            gain_h: hours[1],
            holder_due_later: false,
            late_sale: !matches!(item, "O" | "T"),
        };
    let (mon, tue) = (|h| hour(0, h), |h| hour(1, h));
    assert_eq!(
        starts,
        [
            start("O", "schedule_start", None, [mon(6); 3], [0, 0]),
            start("P", "part", Some("X"), [mon(12), mon(12), mon(6)], [0, 6]),
            start("Q", "station", Some("P"), [mon(20); 3], [2, 2]),
            start(
                "S1",
                "supplying_order",
                Some("P"),
                [mon(22), tue(6), mon(6)],
                [0, 16]
            ),
            start(
                "S2",
                "supplying_order",
                Some("Q"),
                [tue(14), tue(14), tue(10)],
                [0, 4]
            ),
            start("T", "station", Some("S2"), [tue(14); 3], [4, 4]),
        ]
    );

    let gaps: Vec<GapRow> =
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT r.code, g.start_at, g.end_at, g.open_s / 3600, g.reason, {ITEM_OF} g.next_operation_id),
                    g.before_late_sale
             FROM sched_gap g JOIN sched_resource r ON r.id = g.resource_id
             WHERE g.sched_run_id = $1
               AND g.next_item_id IS NOT DISTINCT FROM
                   (SELECT o.item_id FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
                    WHERE s.id = g.next_operation_id)
             ORDER BY r.code, g.start_at"
        )))
        .bind(id)
        .fetch_all(&pool)
        .await?;
    let end = hour(4, 22);
    let gap = |code: &str, from, to, hours, reason: &str, next: Option<&str>| {
        (
            code.to_owned(),
            from,
            to,
            hours,
            reason.to_owned(),
            next.map(str::to_owned),
            next.is_some(),
        )
    };
    assert_eq!(
        gaps,
        [
            gap("M0", mon(20), end, 66, "no_more_work", None),
            gap("M1", mon(6), mon(12), 6, "part", Some("P")),
            gap("M1", tue(14), end, 56, "no_more_work", None),
            gap("M2", mon(6), tue(6), 16, "supplying_order", Some("S1")),
            gap("M2", tue(10), tue(14), 4, "supplying_order", Some("S2")),
            gap("M2", tue(20), end, 50, "no_more_work", None),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn example_sales_and_holders_survive_the_database(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let mut options = example.options();
    let shared = run(&pool, &options).await?.run_id;
    // A direct sale counts the finish of S1 before the receiving cutoff.
    let usable: Time = sqlx::query_scalar(
        "SELECT usable_at FROM sched_sale WHERE sched_run_id=$1 AND sales_order_line_id=$2",
    )
    .bind(shared)
    .bind(example.lines[0])
    .fetch_one(&pool)
    .await?;
    assert_eq!(usable, hour(1, 10));
    options.extract.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    let id = run(&pool, &options).await?.run_id;
    let sales: Vec<SaleRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT a.sales_order_line_id, a.need_date - date '2026-01-05' + 0::bigint, a.usable_at,
                a.late_s / 3600, a.late_days, {ITEM_OF} a.last_operation_id),
                (a.sales_order_id, a.item_id, a.customer_id, a.site_location_id)
                    = (l.sales_order_id, l.item_id, h.customer_id, h.site_location_id)
         FROM sched_sale a JOIN sales_order_line l ON l.id = a.sales_order_line_id
         JOIN sales_order h ON h.id = l.sales_order_id
         WHERE a.sched_run_id = $1 AND a.status = 'scheduled' ORDER BY l.line_number"
    )))
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let [one, two, three] = example.lines;
    assert_eq!(
        sales,
        [
            (one, 0, hour(1, 10), 10, 1, "S1".into(), true),
            (two, 0, hour(1, 18), 18, 1, "S2".into(), true),
            (three, 2, hour(1, 20), 0, 0, "T".into(), true),
        ]
    );

    let holders: Vec<HolderRow> =
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT h.holder_type,
                    coalesce((SELECT split_part(number, '-', 2) FROM item WHERE id = h.item_id),
                             (SELECT split_part(i.number, '-', 2) FROM sched_order o JOIN item i ON i.id = o.item_id
                              WHERE o.id = h.sched_order_id),
                             {ITEM_OF} h.operation_schedule_id) || coalesce(' at ' || r.code, '')),
                    h.late_sales, h.late_s / 3600, h.late_days, h.gap_s / 3600, h.gap_path_s / 3600, h.gap_late_s / 3600
             FROM sched_holder h LEFT JOIN sched_resource r ON r.id = h.resource_id
             WHERE h.sched_run_id = $1 AND h.holder_type <> 'work_center' ORDER BY h.id"
        )))
        .bind(id)
        .fetch_all(&pool)
        .await?;
    let row = |holder: &str, name: &str, v: [i64; 6]| {
        let sales = i32::try_from(v[0]).unwrap_or(-1);
        (
            holder.to_owned(),
            name.to_owned(),
            sales,
            v[1],
            v[2],
            v[3],
            v[4],
            v[5],
        )
    };
    assert_eq!(
        holders,
        [
            row("part", "X", [2, 28, 2, 6, 26, 26]),
            row("order", "P", [2, 28, 2, 16, 20, 20]),
            row("order", "Q", [1, 18, 1, 4, 4, 4]),
            row("order", "S1", [1, 10, 1, 0, 0, 0]),
            row("order", "S2", [1, 18, 1, 0, 0, 0]),
            row("operation", "P at M1", [2, 28, 2, 16, 20, 20]),
            row("operation", "Q at M1", [1, 18, 1, 4, 4, 4]),
            row("operation", "S1 at M2", [1, 10, 1, 0, 0, 0]),
            row("operation", "S2 at M2", [1, 18, 1, 0, 0, 0]),
        ]
    );
    assert_eq!(counts(&pool, id).await?, (true, [1, 4, 4, 0, 3].map(Some)));

    let shares: Vec<(String, [Option<i64>; 7])> = sqlx::query_as::<_, (String, Vec<Option<i64>>)>(
        "SELECT split_part(i.number, '-', 2),
                ARRAY[h.late_sales_own, h.late_sales_other, h.unscheduled_sales, h.saved_s_own / 3600,
                      h.saved_s_other / 3600, h.saved_days_own, h.saved_days_other]
         FROM sched_holder h
         LEFT JOIN sched_order o ON o.id = h.sched_order_id
         JOIN item i ON i.id = coalesce(h.item_id, o.item_id)
         WHERE h.sched_run_id = $1 AND h.late_s = h.late_s_own + h.late_s_other
           AND h.late_days = h.late_days_own + h.late_days_other ORDER BY h.id",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .map(|(name, values)| Ok((name, values.try_into().map_err(|v| anyhow::anyhow!("{v:?}"))?)))
    .collect::<Result<_>>()?;
    let share = |name: &str, values: [i64; 7]| (name.to_owned(), values.map(Some));
    assert_eq!(
        shares,
        [
            share("X", [1, 1, 0, 10, 2, 1, 0]),
            share("P", [1, 1, 0, 10, 2, 1, 0]),
            share("Q", [1, 0, 0, 4, 0, 0, 0]),
            share("S1", [1, 0, 0, 10, 0, 1, 0]),
            share("S2", [1, 0, 0, 4, 0, 0, 0]),
        ]
    );
    let centers: Vec<(String, i32, i64, i64, i64)> = sqlx::query_as(
        "SELECT r.code, h.late_sales, h.late_days, h.gap_path_s / 3600, h.gap_late_s / 3600
         FROM sched_holder h JOIN sched_resource r ON r.id = h.resource_id
         WHERE h.sched_run_id = $1 AND h.holder_type = 'work_center'
           AND num_nonnulls(h.late_sales_own, h.unscheduled_sales, h.gap_s, h.saved_s_own) = 0 ORDER BY h.id",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let center = |code: &str, sales, days, gaps| (code.to_owned(), sales, days, gaps, gaps);
    assert_eq!(
        centers,
        [
            center("M1", 1, 1, 4),
            center("M0", 0, 0, 0),
            center("M2", 0, 0, 0)
        ]
    );
    let pairs: Vec<(String, i32, bool, i32, i64, i32)> = sqlx::query_as(
        "SELECT split_part(i.number, '-', 2), l.line_number, p.own, p.late_days, p.saved_s / 3600, p.saved_days
         FROM sched_holder_sale p
         JOIN sched_holder h ON (h.sched_run_id, h.id) = (p.sched_run_id, p.holder_id)
         LEFT JOIN sched_order o ON o.id = h.sched_order_id
         JOIN item i ON i.id = coalesce(h.item_id, o.item_id)
         JOIN sched_sale s ON (s.sched_run_id, s.id) = (p.sched_run_id, p.sched_sale_id)
         JOIN sales_order_line l ON l.id = s.sales_order_line_id
         WHERE p.sched_run_id = $1 AND (p.customer_id, p.need_date, p.late_s) = (s.customer_id, s.need_date, s.late_s)
         ORDER BY h.id, l.line_number",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let pair = |name: &str, line, own, hours, days| (name.to_owned(), line, own, 1, hours, days);
    assert_eq!(
        pairs,
        [
            pair("X", 1, true, 10, 1),
            pair("X", 2, false, 2, 0),
            pair("P", 1, true, 10, 1),
            pair("P", 2, false, 2, 0),
            pair("Q", 2, true, 4, 0),
            pair("S1", 1, true, 10, 1),
            pair("S2", 2, true, 4, 0),
        ]
    );

    let days: Vec<(String, i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT r.code || ' ' || to_char(d.day, 'FMDy'), d.run_s / 3600, d.wait_s / 3600, d.gap_part_s / 3600,
                d.gap_supplying_order_s / 3600, d.gap_no_more_work_s / 3600, d.late_days
         FROM sched_center_day d JOIN sched_resource r ON r.id = d.resource_id
         WHERE d.sched_run_id = $1 AND d.open_s = 57600 AND r.code <> 'M0' ORDER BY r.code, d.day LIMIT 7",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(days.len(), 7);
    assert_eq!(days[0], ("M1 Mon".into(), 10, 2, 6, 0, 0, 1));
    assert_eq!(days[5], ("M2 Mon".into(), 0, 0, 0, 16, 0, 0));
    assert_eq!(days[6], ("M2 Tue".into(), 10, 4, 0, 4, 2, 0));
    assert_eq!(count(&pool, "sched_center_day", id).await?, 15);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_finished_finite_run_has_an_explanation(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let mut options = example.options();
    options.run_type = RunType::Simulation;
    options.extract.capacity_mode = CapacityMode::Infinite;
    let infinite = run(&pool, &options).await?.run_id;
    options.extract.capacity_mode = CapacityMode::Finite;
    sqlx::query("ALTER TABLE sched_holder ADD CONSTRAINT refused CHECK (holder_type <> 'part')")
        .execute(&pool)
        .await?;
    assert!(run(&pool, &options).await.is_err_and(|e| e.is_database()));
    let failed: Uuid = sqlx::query_scalar("SELECT id FROM sched_run WHERE status = 'failed'")
        .fetch_one(&pool)
        .await?;
    for id in [infinite, failed] {
        for table in TABLES {
            assert_eq!(count(&pool, table, id).await?, 0, "{table}");
        }
        assert_eq!(counts(&pool, id).await?, (false, [None; 5]));
        assert_eq!(saved_stopped(&pool, id).await?, None);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_mrp_has_reasons_gaps_and_days(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let f = &example.base;
    let item = f.item("loose").await?;
    f.work_order("loose", item, 1, 0, 0, 1).await?;
    let s = SchedFixture { base: f };
    let calendar = s.calendar("always").await?;
    s.exception(calendar, at(0), at(9), true).await?;
    s.resource("A", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let mut options = example.options();
    options.extract.mrp_run_id = None;
    let id = run(&pool, &options).await?.run_id;
    assert_eq!(count(&pool, "sched_start_reason", id).await?, 1);
    assert_eq!(count(&pool, "sched_gap", id).await?, 4);
    assert_eq!(count(&pool, "sched_center_day", id).await?, 20);
    assert_eq!(count(&pool, "sched_sale", id).await?, 0);
    let explained: bool = sqlx::query_scalar("SELECT explained FROM sched_run WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(explained);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_finished_run_keeps_its_explanation(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let id = run(&pool, &example.options()).await?.run_id;
    for table in TABLES {
        assert!(count(&pool, table, id).await? > 0, "{table}");
        let mut changes = vec![
            format!("DELETE FROM {table}"),
            format!("UPDATE {table} SET sched_run_id = sched_run_id"),
        ];
        // These two tables have no key except the ID, so a copy only meets the guard.
        if matches!(table, "sched_gap" | "sched_holder") {
            changes.push(format!(
                "INSERT INTO {table} SELECT (jsonb_populate_record(r, jsonb_build_object('id', uuidv7()))).*
                 FROM {table} r LIMIT 1"
            ));
        }
        for sql in changes {
            let error = sqlx::query(AssertSqlSafe(sql.clone())).execute(&pool).await;
            let code = error
                .as_ref()
                .err()
                .and_then(|e| e.as_database_error()?.code().map(String::from));
            assert_eq!(code.as_deref(), Some("SC001"), "{sql}: {error:?}");
        }
        let guards: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_trigger
             WHERE tgrelid = $1::regclass AND tgfoid = 'guard_sched_output'::regproc",
        )
        .bind(table)
        .fetch_one(&pool)
        .await?;
        assert_eq!(guards, 2, "{table}");
    }
    let changed = sqlx::query("UPDATE sched_run SET explained = false, part_holders = NULL")
        .execute(&pool)
        .await;
    assert!(changed.is_err());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn limits_keep_the_numbers_and_leave_saved_values_empty(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let mut options = example.options();
    options.run_type = RunType::Simulation;
    let limits = |holders_per_type, recalculated| ExplainLimits {
        holders_per_type,
        recalculated,
        ..ExplainLimits::default()
    };
    // One row for each type, and one for each work center.
    let id = run_with_limits(&pool, &options, limits(1, 1_000))
        .await?
        .run_id;
    assert_eq!(count(&pool, "sched_holder", id).await?, 6);
    assert_eq!(counts(&pool, id).await?, (true, [1, 4, 4, 0, 3].map(Some)));
    assert_eq!(saved_stopped(&pool, id).await?, Some(false));

    // Nothing is calculated, so no value is zero. All pairs stay.
    let id = run_with_limits(&pool, &options, limits(2_000, 0))
        .await?
        .run_id;
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM sched_holder WHERE sched_run_id = $1
                            AND num_nonnulls(saved_s_own, saved_s_other, saved_days_own, saved_days_other) > 0)
            AND NOT EXISTS (SELECT FROM sched_holder_sale WHERE sched_run_id = $1
                            AND num_nonnulls(saved_s, saved_days) > 0)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(empty);
    assert_eq!(saved_stopped(&pool, id).await?, Some(true));
    assert_eq!(count(&pool, "sched_holder_sale", id).await?, 7);
    Ok(())
}

/// Start, end, delay, status and reason of an operation by its step.
type Placed = (Uuid, Option<Time>, Option<Time>, i64, String);

#[sqlx::test(migrations = "../../migrations")]
async fn the_explanation_changes_no_stored_schedule(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let options = example.options();
    // The scheduler without an explanation reads the same data.
    let extracted = wamn_sched::extract(&pool, &options.extract).await?;
    let plain = schedule(&extracted.snapshot)?;
    let time = |at: SchedTime| options.extract.snapshot_at + TimeDelta::seconds(at.0);
    let mut expected: Vec<Placed> = plain
        .operations
        .iter()
        .map(|op| {
            let step = op.op_key.op_id.0.parse()?;
            let start = op.scheduled_start_at.map(time);
            let end = op.scheduled_end_at.map(time);
            let late_s = i64::try_from(op.late_s)?;
            Ok((step, start, end, late_s, format!("{:?}", op.status_reason)))
        })
        .collect::<Result<_>>()?;
    expected.sort();
    let id = run(&pool, &options).await?.run_id;
    let stored: Vec<Placed> = sqlx::query_as(
        "SELECT bom_operation_id, scheduled_start_at, scheduled_end_at, late_s,
                CASE status_reason WHEN 'insufficient_lead_time' THEN 'Some(InsufficientLeadTime)'
                     WHEN 'capacity_constrained' THEN 'Some(CapacityConstrained)'
                     WHEN 'predecessor_delayed' THEN 'Some(PredecessorDelayed)'
                     WHEN 'material_delayed' THEN 'Some(MaterialDelayed)'
                     ELSE coalesce(status_reason, 'None') END
         FROM sched_operation_schedule WHERE sched_run_id = $1 ORDER BY 1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(stored, expected);
    assert_eq!(stored.len(), 6);
    Ok(())
}

/// A wait for a station: both items, the receipt dates by MRP and the stored due times.
#[derive(Debug, sqlx::FromRow)]
struct Wait {
    item: String,
    holder: String,
    receipt_date: NaiveDate,
    holder_receipt_date: NaiveDate,
    due_at: Time,
    holder_due_at: Time,
    holder_due_later: bool,
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_lot_is_due_for_its_first_need_and_not_at_its_receipt(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let shift = s.calendar("shift").await?;
    s.exception(shift, at(0), at(60), true).await?;
    s.resource("A", shift, "work_center", Some(f.site.work_center))
        .await?;
    // The item "late" has a lead time of six days, but its sale is on Day 2. The item
    // "next" is due on Day 4. Each job takes ten hours.
    for (label, days, need) in [("late", 6, 2), ("next", 1, 4)] {
        let item = f.item(label).await?;
        let bom = f.bom(label, item).await?;
        f.make(item, bom, days).await?;
        sqlx::query("INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s) VALUES ($1, 36000)")
            .bind(bom.operation)
            .execute(&pool)
            .await?;
        f.sales_line(f.sales_order(label).await?, 1, item, 1, 0, need)
            .await?;
    }
    let mrp = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(at(0)),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let options = RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            horizon_end_at: at(30),
            mrp_run_id: Some(mrp.run_id),
            // Both jobs are ready at the start.
            material_mode: MaterialConstraintMode::On,
            max_days_early: -1,
            ..s.options()
        },
    };
    let id = run(&pool, &options).await?.run_id;
    let waits: Vec<Wait> = sqlx::query_as(
        "WITH work AS (
             SELECT s.id, o.due_at, p.receipt_date, split_part(i.number, '-', 2) AS item
             FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
             JOIN mrp_planned_order p ON p.id = o.planned_order_id JOIN item i ON i.id = o.item_id
             WHERE s.sched_run_id = $1
         )
         SELECT w.item, h.item AS holder, w.receipt_date, h.receipt_date AS holder_receipt_date,
                w.due_at, h.due_at AS holder_due_at, r.holder_due_later
         FROM sched_start_reason r JOIN work w ON w.id = r.operation_schedule_id
         JOIN work h ON h.id = r.holder_operation_id
         WHERE r.sched_run_id = $1 AND r.reason = 'station'",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let [wait] = waits.as_slice() else {
        anyhow::bail!("{waits:?}");
    };
    assert_eq!((wait.item.as_str(), wait.holder.as_str()), ("next", "late"));
    // By its receipt date the late lot would be the less urgent one.
    assert!(wait.holder_receipt_date > wait.receipt_date, "{wait:?}");
    assert!(wait.holder_due_at < wait.due_at, "{wait:?}");
    assert!(!wait.holder_due_later);
    Ok(())
}

/// Adds a work order of the site that takes the given hours and is due on a day.
async fn work(f: &Fixture, label: &str, hours: i32, due: i32) -> Result<()> {
    let item = f.item(label).await?;
    f.work_order(label, item, hours, 0, 0, due).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&f.pool)
        .await?;
    Ok(())
}

/// Creates a site with one station that is always open.
async fn open_station(pool: &PgPool) -> Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let shift = s.calendar("shift").await?;
    s.exception(shift, at(0), at(400), true).await?;
    s.resource("A", shift, "work_center", Some(f.site.work_center))
        .await?;
    Ok(f)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_job_with_more_work_left_can_go_before_a_more_urgent_one(pool: PgPool) -> Result<()> {
    let f = open_station(&pool).await?;
    work(&f, "long", 40, 4).await?;
    work(&f, "urgent", 8, 3).await?;
    for (policy, reason, later) in [
        (PriorityPolicy::CriticalRatio, "station", true),
        (PriorityPolicy::LatestStart, "station", true),
        (PriorityPolicy::DueDate, "schedule_start", false),
    ] {
        let mut options = RunOptions {
            run_type: RunType::Simulation,
            extract: SchedFixture { base: &f }.options(),
        };
        options.extract.priority_policy = policy;
        let id = run(&pool, &options).await?.run_id;
        let row: (String, bool) = sqlx::query_as(
            "SELECT r.reason, r.holder_due_later FROM sched_start_reason r
             JOIN sched_operation_schedule s ON s.id = r.operation_schedule_id
             JOIN sched_order o ON o.id = s.sched_order_id
             WHERE r.sched_run_id = $1 AND o.durable_key = 'work:test-urgent'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, (reason.into(), later), "{policy:?}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_can_start_in_each_pass_of_a_repeated_midnight_hour(pool: PgPool) -> Result<()> {
    let f = open_station(&pool).await?;
    // The clock goes back from 01:00 to 00:00 on October 25, at 01:00 UTC.
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    work(&f, "job", 2, 300).await?;
    for (start, first_day, load) in [
        ("2026-10-24T23:30:00Z", "2026-10-24", 1800),
        ("2026-10-25T00:30:00Z", "2026-10-25", 7200),
        ("2026-10-25T01:30:00Z", "2026-10-25", 7200),
    ] {
        let start: Time = start.parse()?;
        for capacity_mode in [CapacityMode::Finite, CapacityMode::Infinite] {
            let options = RunOptions {
                run_type: RunType::Simulation,
                extract: ExtractOptions {
                    snapshot_at: start,
                    horizon_end_at: start + TimeDelta::days(3),
                    capacity_mode,
                    ..SchedFixture { base: &f }.options()
                },
            };
            let id = run(&pool, &options).await?.run_id;
            let (bucket_start, load_s): (Time, i64) = sqlx::query_as(
                "SELECT bucket_start_at, load_s FROM sched_capacity_load
                 WHERE sched_run_id = $1 ORDER BY bucket_start_at LIMIT 1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            // At 23:30 only 30 minutes remain before the first midnight.
            // Both passes of 00:30 leave the full two hours on October 25.
            assert_eq!((bucket_start, load_s), (start, load), "{start}");
            if capacity_mode == CapacityMode::Finite {
                let (day, run_s): (NaiveDate, i64) = sqlx::query_as(
                    "SELECT day, run_s FROM sched_center_day WHERE sched_run_id = $1 ORDER BY day LIMIT 1",
                )
                .bind(id)
                .fetch_one(&pool)
                .await?;
                assert_eq!((day, run_s), (first_day.parse()?, load_s), "{start}");
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_shared_sale(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(&pool, "Antarctica/Casey").await?;
    let s = SchedFixture { base: &f };
    let shift = s.calendar("shift").await?;
    let start: Time = "2010-03-04T12:00:00Z".parse()?;
    s.exception(shift, start, start + TimeDelta::days(4), true)
        .await?;
    s.resource("A", shift, "work_center", Some(f.site.work_center))
        .await?;
    let item = f.item("job").await?;
    f.buy(item, 1).await?;
    f.work_order("job", item, 2, 0, -5787, -5786).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 2, 0, -5786)
        .await?;
    let plan = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(start),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let mut extract = s.options();
    extract.snapshot_at = start;
    extract.horizon_end_at = start + TimeDelta::days(3);
    extract.mrp_run_id = Some(plan.run_id);
    extract.material_mode = MaterialConstraintMode::On;
    extract.supply_links = Some(sched_core::shared::SupplyLinks::Shared);
    let id = run(
        &pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract,
        },
    )
    .await?
    .run_id;
    let actual: (Time, i64) =
        sqlx::query_as("SELECT usable_at, late_s::bigint FROM sched_sale WHERE sched_run_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    // March 4 ends at 13:00 UTC. Two hours from noon gives one hour late.
    assert_eq!(actual, (start + TimeDelta::hours(2), 3600));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_sale_keeps_the_sales_date_of_published_mrp(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=$1 WHERE id=$2")
        .bind(hour(3, 10))
        .bind(example.lines[0])
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let published = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(common::snapshot_at()),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    sqlx::query("UPDATE system_setting SET sales_date='promised'")
        .execute(&pool)
        .await?;
    let mut options = example.options();
    options.extract.mrp_run_id = Some(published.run_id);
    use sched_core::shared::SupplyLinks;
    for links in [SupplyLinks::Shared, SupplyLinks::Fixed] {
        options.extract.supply_links = Some(links);
        let id = run(&pool, &options).await?.run_id;
        let row: (NaiveDate, i32) = sqlx::query_as(
            "SELECT need_date, late_days::int FROM sched_sale
             WHERE sched_run_id=$1 AND sales_order_line_id=$2",
        )
        .bind(id)
        .bind(example.lines[0])
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, (hour(0, 6).date_naive(), 1), "{links:?}");
    }
    Ok(())
}
