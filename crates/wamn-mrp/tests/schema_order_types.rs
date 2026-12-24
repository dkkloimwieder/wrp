mod common;

use common::Fixture;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Copy, Default)]
struct Fields {
    vendor: Option<Uuid>,
    origin: Option<Uuid>,
    bom: Option<Uuid>,
    revision: Option<Uuid>,
    intercompany: bool,
}

// Use real keys so the only violation in each insert is the frozen field under test.
async fn check_fields(
    pool: &PgPool,
    source: Uuid,
    order_type: &str,
    valid: Fields,
    invalid: &[(&str, Fields)],
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                              snapshot_at, calc_horizon_date)
         VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-01-06')",
    )
    .execute(pool)
    .await?;

    let mut accepted = Vec::new();
    for (constraint, sql) in [
        (
            "mrp_planned_order_type_fields_check",
            "INSERT INTO mrp_planned_order
                 (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
                  order_type, vendor_id, src_site_location_id, bom_id, bom_revision_id, intercompany,
                  quantity, start_qty, required_release_date, release_date, receipt_date, available_date,
                  trigger_type)
             SELECT uuidv7(), (SELECT id FROM mrp_run), item_id, site_location_id, default_demand_pool_id(), id,
                    $2, $3, $4, $5, $6, $7, 1, 1, '2026-01-05', '2026-01-05', '2026-01-06', '2026-01-06', 'mrp_shortage'
             FROM item_source WHERE id = $1",
        ),
        (
            "mrp_firm_planned_order_type_fields_check",
            "INSERT INTO mrp_firm_planned_order
                 (id, origin_run_id, origin_planned_order_id, item_id, site_location_id,
                  demand_pool_id, item_source_id, order_type, vendor_id, src_site_location_id,
                  bom_id, bom_revision_id, intercompany, quantity, start_qty,
                  release_date, receipt_date, available_date)
             SELECT uuidv7(), (SELECT id FROM mrp_run), uuidv7(), item_id, site_location_id, default_demand_pool_id(), id,
                    $2, $3, $4, $5, $6, $7, 1, 1, '2026-01-05', '2026-01-06', '2026-01-06'
             FROM item_source WHERE id = $1",
        ),
    ] {
        let insert = |fields: Fields| {
            sqlx::query(sql)
                .bind(source)
                .bind(order_type)
                .bind(fields.vendor)
                .bind(fields.origin)
                .bind(fields.bom)
                .bind(fields.revision)
                .bind(fields.intercompany)
                .execute(pool)
        };
        assert_eq!(insert(valid).await?.rows_affected(), 1);
        for &(case, fields) in invalid {
            match insert(fields).await {
                Ok(_) => accepted.push((constraint, case)),
                Err(err) => {
                    let db = err.as_database_error();
                    assert_eq!(db.and_then(|e| e.code()).as_deref(), Some("23514"), "{order_type} {case}: {err}");
                    assert_eq!(db.and_then(|e| e.constraint()), Some(constraint), "{order_type} {case}: {err}");
                }
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "{order_type} accepted invalid fields: {accepted:?}"
    );
    for header in ["purchase", "work", "transfer"] {
        let column = format!("converted_{header}_order_id");
        for status in ["firmed", "cancelled", "converted"] {
            let sql = format!(
                "UPDATE mrp_firm_planned_order SET status = '{status}', {column} = uuidv7()"
            );
            let result = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .execute(pool)
                .await;
            let fk = format!("mrp_firm_planned_order_{column}_fkey");
            let expected = if header == order_type && status == "converted" {
                fk.as_str()
            } else {
                "mrp_firm_planned_order_conversion_check"
            };
            assert_eq!(
                result
                    .as_ref()
                    .err()
                    .and_then(sqlx::Error::as_database_error)
                    .and_then(|e| e.constraint()),
                Some(expected),
                "{sql}: {result:?}"
            );
        }
    }
    for set in [
        "status = 'converted'",
        "status = 'converted', converted_purchase_order_id = uuidv7(), converted_work_order_id = uuidv7()",
        "converted_transfer_order_id = uuidv7(), converted_work_order_id = uuidv7()",
    ] {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE mrp_firm_planned_order SET {set}"
        )))
        .execute(pool)
        .await;
        assert_eq!(
            result
                .as_ref()
                .err()
                .and_then(sqlx::Error::as_database_error)
                .and_then(|e| e.constraint()),
            Some("mrp_firm_planned_order_conversion_check")
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_requires_only_a_vendor(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    let bom = f.bom("bom", item).await?;
    let other = f.site("other", f.site.subsidiary, 127).await?;
    let purchase = Fields {
        vendor: Some(f.vendor),
        ..Fields::default()
    };
    check_fields(
        &pool,
        f.buy(item, 1).await?,
        "purchase",
        purchase,
        &[
            ("missing vendor", Fields::default()),
            (
                "origin",
                Fields {
                    origin: Some(other.id),
                    ..purchase
                },
            ),
            (
                "BOM",
                Fields {
                    bom: Some(bom.id),
                    ..purchase
                },
            ),
            (
                "revision",
                Fields {
                    revision: Some(bom.revision),
                    ..purchase
                },
            ),
            (
                "intercompany",
                Fields {
                    intercompany: true,
                    ..purchase
                },
            ),
        ],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_requires_only_a_bom_and_revision(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    let bom = f.bom("bom", item).await?;
    let other = f.site("other", f.site.subsidiary, 127).await?;
    let work = Fields {
        bom: Some(bom.id),
        revision: Some(bom.revision),
        ..Fields::default()
    };
    check_fields(
        &pool,
        f.make(item, bom, 1).await?,
        "work",
        work,
        &[
            ("missing BOM", Fields { bom: None, ..work }),
            (
                "missing revision",
                Fields {
                    revision: None,
                    ..work
                },
            ),
            (
                "vendor",
                Fields {
                    vendor: Some(f.vendor),
                    ..work
                },
            ),
            (
                "origin",
                Fields {
                    origin: Some(other.id),
                    ..work
                },
            ),
            (
                "intercompany",
                Fields {
                    intercompany: true,
                    ..work
                },
            ),
        ],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_requires_only_a_distinct_origin(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    let bom = f.bom("bom", item).await?;
    let other = f.site("other", f.site.subsidiary, 127).await?;
    let transfer = Fields {
        origin: Some(other.id),
        ..Fields::default()
    };
    check_fields(
        &pool,
        f.transfer(item, other.id, 1).await?,
        "transfer",
        transfer,
        &[
            ("missing origin", Fields::default()),
            (
                "same site",
                Fields {
                    origin: Some(f.site.id),
                    ..transfer
                },
            ),
            (
                "vendor",
                Fields {
                    vendor: Some(f.vendor),
                    ..transfer
                },
            ),
            (
                "BOM",
                Fields {
                    bom: Some(bom.id),
                    ..transfer
                },
            ),
            (
                "revision",
                Fields {
                    revision: Some(bom.revision),
                    ..transfer
                },
            ),
        ],
    )
    .await
}
