//! Stored reasons, gaps, late sales and holders of a finite schedule.

mod common;

use anyhow::Result;
use chrono::{DateTime, Utc};
use common::explained::{Example, hour};
use common::{SchedFixture, at};
use sched_core::CapacityMode;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sched::{RunType, run};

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
    let id = run(&pool, &example.options()).await?.run_id;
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
    let counts: (bool, i32, i32, i32, i32) = sqlx::query_as(
        "SELECT explained, part_holders, order_holders, operation_holders, transfer_holders
         FROM sched_run WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (true, 1, 4, 4, 0));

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
        let row: (bool, Option<i32>) =
            sqlx::query_as("SELECT explained, part_holders FROM sched_run WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(row, (false, None));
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
        if count(&pool, table, id).await? == 0 {
            continue;
        }
        for sql in [
            format!("DELETE FROM {table}"),
            format!("UPDATE {table} SET sched_run_id = sched_run_id"),
            format!("INSERT INTO {table} SELECT * FROM {table}"),
        ] {
            let error = sqlx::query(AssertSqlSafe(sql.clone())).execute(&pool).await;
            let code = error
                .as_ref()
                .err()
                .and_then(|e| e.as_database_error()?.code().map(String::from));
            // The insert guard runs after the primary key.
            let expected = if sql.starts_with("INSERT") {
                "23505"
            } else {
                "SC001"
            };
            assert_eq!(code.as_deref(), Some(expected), "{sql}: {error:?}");
        }
    }
    let changed = sqlx::query("UPDATE sched_run SET explained = false, part_holders = NULL")
        .execute(&pool)
        .await;
    assert!(changed.is_err());
    Ok(())
}
