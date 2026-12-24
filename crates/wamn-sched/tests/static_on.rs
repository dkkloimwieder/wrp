//! Inputs that do not depend on a plan, read through an open connection.

mod common;

use common::{Fixture, SchedFixture, at, snapshot_at};
use sched_core::{ExtKey, SchedTime};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{Error, extract, static_on};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn revisions(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM bom_revision ORDER BY id")
        .fetch_all(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn static_parts_and_routes_equal_those_of_an_extraction(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("shift").await?;
    s.window(calendar, 1, "08:00".parse()?, Some("16:00".parse()?), None)
        .await?;
    let resource = s
        .resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    let group = s.group("crew", None).await?;
    s.member(group, resource).await?;
    s.site_policy("13:00".parse()?).await?;
    // Tuesday is closed.
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         VALUES ($1, '2026-01-06', false)",
    )
    .bind(f.site.calendar)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 3")
        .execute(&pool)
        .await?;
    let mut options = s.options();
    options.mrp_run_id = Some(s.advisory_run().await?);
    let revisions = revisions(&pool).await?;

    // The caller owns the transaction, so its own changes are visible.
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 7, setup_time = 90")
        .execute(&mut *tx)
        .await?;
    let fixed = static_on(&mut tx, snapshot_at(), at(4), &revisions).await?;
    tx.commit().await?;

    let snapshot = extract(&pool, &options).await?.snapshot;
    assert_eq!(fixed.calendars, snapshot.calendars);
    assert_eq!(fixed.site_day_tables, snapshot.site_day_tables);
    assert_eq!(fixed.resources, snapshot.resources);
    assert_eq!(fixed.resource_groups, snapshot.resource_groups);
    assert!(!fixed.resources.is_empty() && !fixed.resource_groups.is_empty());

    // The closed Tuesday has a cutoff but no working day.
    let midnights: Vec<_> = fixed.local_days.iter().map(|day| day.start_at.0).collect();
    assert_eq!(midnights, [0, 1, 2, 3, 4].map(|day| day * 86_400));
    assert_eq!(fixed.site_day_tables[0].working_days.len(), 4);
    let site = ExtKey(f.site.id.to_string());
    assert_eq!(
        fixed.receiving_cutoffs[&site],
        midnights
            .iter()
            .map(|day| SchedTime(day + 13 * 3600))
            .collect::<Vec<_>>()
    );

    // One planned and one firm planned order use the route.
    assert_eq!(snapshot.orders.len(), 2);
    let [revision] = revisions.as_slice() else {
        return Err("expected one revision".into());
    };
    let route = &fixed.operations[&ExtKey(revision.to_string())];
    assert_eq!(route[0].base_setup_s, 90);
    for order in &snapshot.orders {
        let mut route = route.clone();
        for op in &mut route {
            op.remaining_qty = order.quantity;
        }
        assert_eq!(order.operations, route);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn faults_in_a_route_stop_the_read_and_name_the_revision(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    s.group("crew", Some(f.site.work_center)).await?;
    let item = f.item("part").await?;
    f.bom("route", item).await?;
    let revisions = revisions(&pool).await?;
    let name: String = sqlx::query_scalar("SELECT number FROM bom_revision")
        .fetch_one(&pool)
        .await?;

    let mut db = pool.acquire().await?;
    type Check = fn(&Error) -> bool;
    let cases: [(&str, Check); 3] = [
        (
            "UPDATE bom_operation SET run_rate = 0",
            Error::is_invalid_duration,
        ),
        (
            "UPDATE bom_operation SET run_rate = 1, setup_time = -5",
            Error::is_invalid_duration,
        ),
        ("DELETE FROM bom_operation", Error::is_missing_bom_operation),
    ];
    for (sql, check) in cases {
        sqlx::query(sql).execute(&mut *db).await?;
        let error = static_on(&mut db, snapshot_at(), at(4), &revisions)
            .await
            .err()
            .ok_or(sql)?;
        assert!(
            check(&error) && error.to_string().contains(&name),
            "{error}"
        );
        // Without the revision, the same data has no fault.
        let fixed = static_on(&mut db, snapshot_at(), at(4), &[]).await?;
        assert!(fixed.operations.is_empty());
    }
    let unknown = Uuid::from_u128(7);
    let error = static_on(&mut db, snapshot_at(), at(4), &[unknown])
        .await
        .err()
        .ok_or("expected an unknown revision")?;
    assert!(error.is_unknown_value() && error.to_string().contains(&unknown.to_string()));
    let error = static_on(&mut db, snapshot_at(), snapshot_at(), &[])
        .await
        .err()
        .ok_or("expected an empty range")?;
    assert!(error.is_invalid_horizon());
    Ok(())
}
