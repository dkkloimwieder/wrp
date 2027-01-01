mod common;

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use common::{Fixture, at, manufacturing::Bom};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{CostFaultCode, calculate_standard_costs};

fn dec(text: &str) -> Decimal {
    let value = Decimal::from_str_exact(text);
    assert!(value.is_ok(), "invalid test number {text}");
    value.unwrap_or_default()
}

async fn price(pool: &PgPool, item: Uuid, cost: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE item SET unit_cost = $2 WHERE id = $1")
        .bind(item)
        .bind(cost.map(dec))
        .execute(pool)
        .await?;
    Ok(())
}

async fn rates(pool: &PgPool, center: Uuid, labor: &str, overhead: &str) -> Result<()> {
    sqlx::query("UPDATE work_center SET labor_rate = $2, overhead_rate = $3 WHERE id = $1")
        .bind(center)
        .bind(dec(labor))
        .bind(dec(overhead))
        .execute(pool)
        .await?;
    Ok(())
}

/// Adds a make source with one hour of setup, 10 units per hour and a standard lot of 10.
async fn make(f: &Fixture, item: Uuid, bom: Bom) -> Result<Uuid> {
    let source = f.make(item, bom, 1).await?;
    sqlx::query("UPDATE bom_operation SET setup_time = 3600, run_rate = 10 WHERE id = $1")
        .bind(bom.operation)
        .execute(&f.pool)
        .await?;
    sqlx::query("UPDATE item_source SET standard_lot_qty = 10 WHERE id = $1")
        .bind(source)
        .execute(&f.pool)
        .await?;
    Ok(source)
}

struct Shop {
    f: Fixture,
    part: Uuid,
    item: Uuid,
    bom: Bom,
    source: Uuid,
}

/// Two cases of a part for one item.
async fn shop(pool: &PgPool) -> Result<Shop> {
    let f = Fixture::new(pool.clone()).await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    price(pool, part, Some("20")).await?;
    rates(pool, f.site.work_center, "30", "50").await?;
    let item = f.item("item").await?;
    let bom = f.bom("item", item).await?;
    f.component(bom, 10, part, 2, 100).await?;
    let source = make(&f, item, bom).await?;
    Ok(Shop {
        f,
        part,
        item,
        bom,
        source,
    })
}

type CostRow = (Decimal, Decimal, Decimal, Decimal);

async fn stored(pool: &PgPool, item: Uuid, site: Uuid) -> Result<Option<CostRow>> {
    Ok(sqlx::query_as(
        "SELECT material_cost, labor_cost, overhead_cost, total_cost
         FROM item_standard_cost WHERE item_id = $1 AND site_location_id = $2",
    )
    .bind(item)
    .bind(site)
    .fetch_optional(pool)
    .await?)
}

async fn snapshot(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT c::text FROM item_standard_cost c ORDER BY 1")
            .fetch_all(pool)
            .await?,
    )
}

fn row(values: [&str; 4]) -> Option<CostRow> {
    let [material, labor, overhead, total] = values.map(dec);
    Some((material, labor, overhead, total))
}

async fn codes(pool: &PgPool, date: NaiveDate) -> Result<Vec<CostFaultCode>> {
    let error = calculate_standard_costs(pool, Some(date))
        .await
        .err()
        .context("the calculation must fail")?;
    assert!(error.is_invalid_cost_data());
    Ok(error.cost_faults().iter().map(|f| f.code).collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn calculation_stores_one_row_for_each_item_and_site(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    // The same item is transferred to a second site, and a case holds 12 parts.
    let second = s.f.site("second", s.f.site.subsidiary, 127).await?;
    let mut there = s.f.clone();
    there.site = second;
    there.policy(s.item, Default::default()).await?;
    there.transfer(s.item, s.f.site.id, 1).await?;
    let pack = s.f.item("pack").await?;
    let bom = there.bom("pack", pack).await?;
    there.uom = there.case;
    there.component(bom, 10, s.item, 1, 80).await?;
    make(&there, pack, bom).await?;
    rates(&pool, second.work_center, "27", "46").await?;

    let result = calculate_standard_costs(&pool, Some(day(0))).await?;
    assert_eq!((result.cost_date, result.items), (day(0), 4));
    let site = s.f.site.id;
    assert_eq!(
        stored(&pool, s.part, site).await?,
        row(["20", "0", "0", "20"])
    );
    let made = row(["40", "6", "10", "56"]);
    assert_eq!(stored(&pool, s.item, site).await?, made);
    assert_eq!(stored(&pool, s.item, second.id).await?, made);
    // 15 items of 40, 6 and 10, and 0.2 hours at the rates of the second site.
    assert_eq!(
        stored(&pool, pack, second.id).await?,
        row(["600", "95.4", "159.2", "854.6"])
    );
    let (source, date, times): (Uuid, NaiveDate, i64) = sqlx::query_as(
        "SELECT item_source_id, cost_date,
                (SELECT count(DISTINCT calculated_at) FROM item_standard_cost)
         FROM item_standard_cost WHERE item_id = $1 AND site_location_id = $2",
    )
    .bind(s.item)
    .bind(site)
    .fetch_one(&pool)
    .await?;
    assert_eq!((source, date, times), (s.source, day(0), 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_16_the_yield_of_the_source_divides_the_stored_values(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    sqlx::query("UPDATE bom_operation SET operation_yield_pct = 80 WHERE bom_revision_id=(SELECT bom_revision_id FROM item_source WHERE id=$1)")
        .bind(s.source)
        .execute(&pool)
        .await?;
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let site = s.f.site.id;
    // One unit started costs 40, 6 and 10. Eight of ten units are good.
    assert_eq!(
        stored(&pool, s.item, site).await?,
        row(["50", "7.5", "12.5", "70"])
    );
    assert_eq!(
        stored(&pool, s.part, site).await?,
        row(["20", "0", "0", "20"])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_21_all_errors_come_together_and_nothing_is_stored(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let before = snapshot(&pool).await?;
    assert_eq!(before.len(), 2);

    price(&pool, s.part, None).await?;
    let [one, two] = [s.f.item("one").await?, s.f.item("two").await?];
    for (label, parent, child) in [("one", one, two), ("two", two, one)] {
        let bom = s.f.bom(label, parent).await?;
        s.f.component(bom, 10, child, 1, 100).await?;
        make(&s.f, parent, bom).await?;
    }
    let error = calculate_standard_costs(&pool, Some(day(0)))
        .await
        .err()
        .context("the calculation must fail")?;
    let faults = error.cost_faults();
    assert_eq!(
        faults.iter().map(|f| f.code).collect::<Vec<_>>(),
        [CostFaultCode::Cycle, CostFaultCode::MissingUnitCost]
    );
    let cycle: Vec<_> = faults[0]
        .cycle
        .iter()
        .map(|n| n.item.item.as_str())
        .collect();
    assert_eq!(BTreeSet::from_iter(cycle), ["test-one", "test-two"].into());
    assert_eq!(
        faults[1].item.as_ref().map(|i| i.item.as_str()),
        Some("test-part")
    );
    assert_eq!(
        faults[1].site.as_ref().map(|s| s.site.as_str()),
        Some("test-site")
    );
    let users: Vec<_> = faults[1]
        .used_by
        .iter()
        .map(|u| &u.item.item_id.0)
        .collect();
    assert_eq!(users, [&s.item.to_string()]);
    assert_eq!(snapshot(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_21_each_missing_value_has_its_own_code(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    for (change, undo, expected) in [
        (
            "UPDATE work_center SET overhead_rate = NULL",
            "UPDATE work_center SET overhead_rate = 50",
            CostFaultCode::MissingRate,
        ),
        (
            "UPDATE item_source SET standard_lot_qty = NULL",
            "UPDATE item_source SET standard_lot_qty = 10 WHERE source_type = 'make'",
            CostFaultCode::MissingStandardLot,
        ),
        // The lead time query of MRP skips a route without a rate.
        (
            "UPDATE bom_operation SET run_rate = NULL",
            "UPDATE bom_operation SET run_rate = 10",
            CostFaultCode::MissingRunRate,
        ),
        (
            "UPDATE bom_operation SET run_rate = 'NaN'",
            "UPDATE bom_operation SET run_rate = 10",
            CostFaultCode::MissingRunRate,
        ),
        (
            "UPDATE bom_operation SET setup_time = -1",
            "UPDATE bom_operation SET setup_time = 3600",
            CostFaultCode::InvalidSetupTime,
        ),
        // Decimal cannot hold these numbers.
        (
            "UPDATE bom_operation SET run_rate = 1e-30",
            "UPDATE bom_operation SET run_rate = 10",
            CostFaultCode::MissingRunRate,
        ),
        (
            "UPDATE bom_operation SET run_rate = 1e30",
            "UPDATE bom_operation SET run_rate = 10",
            CostFaultCode::MissingRunRate,
        ),
        (
            "UPDATE bom_operation SET setup_time = 1e30",
            "UPDATE bom_operation SET setup_time = 3600",
            CostFaultCode::InvalidSetupTime,
        ),
        (
            "UPDATE bom_operation_line SET quantity_per_unit = NULL",
            "UPDATE bom_operation_line SET quantity_per_unit = 2",
            CostFaultCode::InvalidComponent,
        ),
        (
            "UPDATE item_source SET active = false WHERE source_type = 'buy'",
            "UPDATE item_source SET active = true",
            CostFaultCode::MissingSource,
        ),
        (
            "UPDATE bom_revision SET expiration_at = '2025-01-01'",
            "UPDATE bom_revision SET expiration_at = NULL",
            CostFaultCode::MissingRevision,
        ),
    ] {
        sqlx::query(change).execute(&pool).await?;
        assert_eq!(codes(&pool, day(0)).await?, [expected], "{change}");
        assert_eq!(snapshot(&pool).await?.len(), 0, "{change}");
        sqlx::query(undo).execute(&pool).await?;
    }
    // A unit of another family gives no conversion.
    let (other, _) = s.f.units("other").await?;
    sqlx::query("UPDATE bom_operation_line SET uom_id = $1")
        .bind(other)
        .execute(&pool)
        .await?;
    assert_eq!(
        codes(&pool, day(0)).await?,
        [CostFaultCode::InvalidComponent]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_22_a_new_price_waits_for_the_next_calculation(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let before = snapshot(&pool).await?;
    price(&pool, s.part, Some("21.5")).await?;
    assert_eq!(snapshot(&pool).await?, before);
    let next = calculate_standard_costs(&pool, Some(day(1))).await?;
    assert_eq!(next.cost_date, day(1));
    assert_eq!(
        stored(&pool, s.item, s.f.site.id).await?,
        row(["43", "6", "10", "59"])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_cost_date_selects_sources_and_revisions(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    // The second revision uses three parts from Day 10 on.
    let revision: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT bom_id, site_location_id, 'B', number || '-B', status_id, $2
         FROM bom_revision WHERE id = $1 RETURNING id",
    )
    .bind(s.bom.revision)
    .bind(at(10))
    .fetch_one(&pool)
    .await?;
    let operation: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id,
                                    type_id, status_id, setup_time, run_rate)
         SELECT $2, line_number, number || '-B', work_center_id, type_id, status_id, 0, 10
         FROM bom_operation WHERE id = $1 RETURNING id",
    )
    .bind(s.bom.operation)
    .bind(revision)
    .fetch_one(&pool)
    .await?;
    s.f.component(Bom { operation, ..s.bom }, 10, s.part, 3, 100)
        .await?;
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE id = $1")
        .bind(s.source)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_revision SET expiration_at = $2 WHERE id = $1")
        .bind(s.bom.revision)
        .bind(at(9))
        .execute(&pool)
        .await?;
    let site = s.f.site.id;
    // On Day 0 the later revision is no second choice.
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let material = |row: Option<CostRow>| row.map(|r| r.0);
    assert_eq!(
        material(stored(&pool, s.item, site).await?),
        Some(dec("40"))
    );
    calculate_standard_costs(&pool, Some(day(10))).await?;
    assert_eq!(
        material(stored(&pool, s.item, site).await?),
        Some(dec("60"))
    );

    // An item without a source on the date loses its row.
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(s.source)
        .bind(at(20))
        .execute(&pool)
        .await?;
    let last = calculate_standard_costs(&pool, Some(day(21))).await?;
    assert_eq!(last.items, 1);
    assert_eq!(stored(&pool, s.item, site).await?, None);
    assert!(stored(&pool, s.part, site).await?.is_some());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_default_date_is_today_in_the_planning_timezone(pool: PgPool) -> Result<()> {
    shop(&pool).await?;
    for zone in ["Pacific/Kiritimati", "Etc/GMT+12"] {
        wamn_mrp::set_planning_timezone(&pool, zone).await?;
        let today = |pool: PgPool| async move {
            sqlx::query_scalar::<_, NaiveDate>(
                "SELECT (now() AT TIME ZONE timezone)::date FROM system_setting",
            )
            .fetch_one(&pool)
            .await
        };
        let before = today(pool.clone()).await?;
        let result = calculate_standard_costs(&pool, None).await?;
        let after = today(pool.clone()).await?;
        assert!((before..=after).contains(&result.cost_date), "{zone}");
    }
    Ok(())
}

/// Waits until this number of table locks is queued.
async fn queued(pool: &PgPool, expected: i64) -> Result<()> {
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
             WHERE d.datname = current_database() AND NOT l.granted",
        )
        .fetch_one(pool)
        .await?;
        if waiting >= expected {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_source_deletion_waits_for_the_calculation(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    let site = s.f.site.id;
    // The HTTP service locks the row before it changes the source.
    for lock_row in [false, true] {
        let item = s.f.item(&format!("spare {lock_row}")).await?;
        let source = s.f.buy(item, 1).await?;
        price(&pool, item, Some("5")).await?;

        let mut blocker = pool.begin().await?;
        // The calculation reads this table after its snapshot.
        sqlx::query("LOCK TABLE bom_operation_line IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await?;
        let calculation = {
            let pool = pool.clone();
            tokio::spawn(async move { calculate_standard_costs(&pool, Some(day(0))).await })
        };
        queued(&pool, 1).await?;
        let deletion = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut tx = pool.begin().await?;
                if lock_row {
                    sqlx::query("SELECT FROM item_source WHERE id = $1 FOR UPDATE")
                        .bind(source)
                        .execute(&mut *tx)
                        .await?;
                }
                sqlx::query("DELETE FROM item_source WHERE id = $1")
                    .bind(source)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            })
        };
        queued(&pool, 2).await?;
        blocker.commit().await?;
        let result = calculation.await??;
        deletion.await??;
        assert_eq!(result.items, 3, "the calculation still uses the source");
        assert_eq!(stored(&pool, item, site).await?, None);
        assert!(stored(&pool, s.item, site).await?.is_some());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn calculations_at_the_same_time_wait_for_each_other(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE item_standard_cost IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let waiting = {
        let pool = pool.clone();
        tokio::spawn(async move { calculate_standard_costs(&pool, Some(day(0))).await })
    };
    queued(&pool, 1).await?;
    // A price that commits before the lock is free counts already.
    sqlx::query("UPDATE item SET unit_cost = 30 WHERE id = $1")
        .bind(s.part)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    waiting.await??;
    let row = stored(&pool, s.part, s.f.site.id).await?;
    assert_eq!(row.map(|r| r.0), Some(dec("30")));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_price_of_a_source_replaces_the_unit_cost_of_its_item(pool: PgPool) -> Result<()> {
    let s = shop(&pool).await?;
    price(&pool, s.part, None).await?;
    sqlx::query("UPDATE item_source SET unit_cost = 18.4 WHERE item_id = $1")
        .bind(s.part)
        .execute(&pool)
        .await?;
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let row = stored(&pool, s.part, s.f.site.id).await?;
    assert_eq!(row.map(|r| r.0), Some(dec("18.4")));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn columns_reject_invalid_values_and_a_deleted_source_drops_its_cost(
    pool: PgPool,
) -> Result<()> {
    let s = shop(&pool).await?;
    for change in [
        "UPDATE item SET unit_cost = -1",
        "UPDATE item SET unit_cost = 'NaN'",
        "UPDATE item SET unit_cost = 'Infinity'",
        "UPDATE work_center SET labor_rate = -0.01",
        "UPDATE work_center SET overhead_rate = 'NaN'",
        "UPDATE item_source SET standard_lot_qty = 0 WHERE source_type = 'make'",
        "UPDATE item_source SET standard_lot_qty = 'NaN' WHERE source_type = 'make'",
        "UPDATE item_source SET standard_lot_qty = 5 WHERE source_type = 'buy'",
        "UPDATE item_source SET unit_cost = 5 WHERE source_type = 'make'",
        "UPDATE item_source SET unit_cost = 'NaN' WHERE source_type = 'buy'",
        "UPDATE item_source SET on_time_pct = 90 WHERE source_type = 'buy'",
        "UPDATE item_source SET (on_time_pct, days_late_low, days_late_likely, days_late_high)
             = (90, 1, 3, 10) WHERE source_type = 'make'",
        "UPDATE item_source SET (on_time_pct, days_late_low, days_late_likely, days_late_high)
             = (101, 1, 3, 10) WHERE source_type = 'buy'",
        "UPDATE item_source SET (on_time_pct, days_late_low, days_late_likely, days_late_high)
             = (90, 4, 3, 10) WHERE source_type = 'buy'",
        "UPDATE item_source SET (on_time_pct, days_late_low, days_late_likely, days_late_high)
             = (90, 1, 3, 'NaN') WHERE source_type = 'buy'",
    ] {
        let error = sqlx::query(change)
            .execute(&pool)
            .await
            .err()
            .with_context(|| change.to_owned())?;
        assert!(
            error
                .as_database_error()
                .is_some_and(|e| e.is_check_violation()),
            "{change}: {error}"
        );
    }
    // More digits than Decimal can hold must not stop the calculation.
    for change in [
        "UPDATE item SET unit_cost = 20.0000000000000000000000000000000000001",
        "UPDATE bom_operation SET setup_time = 3600.0000000000000000000000000000000000001,
                                  run_rate = 10.0000000000000000000000000000000000001",
    ] {
        sqlx::query(change).execute(&pool).await?;
    }
    calculate_standard_costs(&pool, Some(day(0))).await?;
    let site = s.f.site.id;
    assert_eq!(
        stored(&pool, s.item, site).await?,
        row(["40", "6", "10", "56"])
    );
    sqlx::query("DELETE FROM item_source WHERE id = $1")
        .bind(s.source)
        .execute(&pool)
        .await?;
    assert_eq!(stored(&pool, s.item, site).await?, None);
    assert!(stored(&pool, s.part, site).await?.is_some());
    Ok(())
}
