mod common;

use std::time::Duration;

use chrono::NaiveDate;
use common::manufacturing::Bom;
use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{DemandRef, EnabledSupply, ExtKey, SupplyRef, SupplyType, TriggerType, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist, publish};
use wamn_mrp::{ExtractOptions, FirmPlannedOrder, RunOptions, RunType, firm_planned_order, run};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options(run_type: RunType) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type,
        snapshot_uri: None,
    }
}

async fn published(pool: &PgPool) -> TestResult<Uuid> {
    Ok(run(pool, &options(RunType::Authoritative)).await?.run_id)
}

async fn planned_order(pool: &PgPool, run: Uuid, item: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2")
        .bind(run)
        .bind(item)
        .fetch_one(pool)
        .await
}

// Firming sequence, firm planned orders and frozen lines in this test database.
async fn totals(pool: &PgPool) -> sqlx::Result<(i64, i64, i64)> {
    sqlx::query_as(
        "SELECT last_firming_seq, (SELECT count(*) FROM mrp_firm_planned_order),
                (SELECT count(*) FROM mrp_firm_planned_order_line) FROM mrp_planning_control",
    )
    .fetch_one(pool)
    .await
}

struct Assembly {
    f: Fixture,
    product: Uuid,
    motor: Uuid,
    bom: Bom,
    motor_line: Uuid,
    source: Uuid,
}

async fn assembly(pool: &PgPool) -> sqlx::Result<Assembly> {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", product).await?;
    let motor_line = f.component(bom, 1, motor, 2, 100).await?;
    let source = f.make(product, bom, 3).await?;
    f.sales_line(f.sales_order("sale").await?, 1, product, 10, 0, 10)
        .await?;
    Ok(Assembly {
        f,
        product,
        motor,
        bom,
        motor_line,
        source,
    })
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Line {
    line_type: String,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    quantity: Decimal,
    need_date: NaiveDate,
}

async fn lines(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Line>> {
    sqlx::query_as(
        "SELECT * FROM mrp_firm_planned_order_line
         WHERE firm_planned_order_id = $1 ORDER BY line_number",
    )
    .bind(id)
    .fetch_all(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn firmed_rop_order_beyond_display_horizon_prevents_duplicate_replenishment(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 3).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET planning_method = 'rop', lot_sizing_rule = 'foq',
         reorder_point_qty = 0, fixed_order_qty = 6 WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;
    let mut opts = options(RunType::Authoritative);
    opts.extract.display_horizon_days = 1;
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let order = &loaded.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    assert_eq!(order.quantity, Decimal::from(6));
    assert_eq!(order.available_date, day(3));
    let id = planned_order(&pool, first, item).await?;
    let trigger: String =
        sqlx::query_scalar("SELECT trigger_type FROM mrp_planned_order WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(trigger, "rop_trigger");
    firm_planned_order(&pool, id).await?;
    let next = run(&pool, &opts).await?.run_id;
    assert!(load_run(&pool, next).await?.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_firming_freezes_the_make_lot_and_retry_changes_nothing(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    // Late motors push projected completion beyond the nominal availability.
    sqlx::query("UPDATE item_source SET lead_time_days = 8 WHERE item_id = $1")
        .bind(a.motor)
        .execute(&pool)
        .await?;
    a.f.policy(
        a.product,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    let run_id = published(&pool).await?;
    let id = planned_order(&pool, run_id, a.product).await?;
    let projected: NaiveDate =
        sqlx::query_scalar("SELECT projected_available_date FROM mrp_planned_order WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert!(projected > day(10));
    let inputs: Vec<Line> = sqlx::query_as(
        "SELECT 'component' AS line_type, r.item_id, r.site_location_id, r.demand_pool_id,
                r.bom_operation_line_id, r.required_qty AS quantity, r.need_date
         FROM mrp_requirement r JOIN mrp_planned_order o
           ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
         WHERE o.order_type = 'work' AND o.id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].quantity, 20.into());
    assert_eq!(inputs[0].bom_operation_line_id, Some(a.motor_line));
    let first = firm_planned_order(&pool, id).await?;
    assert_eq!(
        first,
        FirmPlannedOrder {
            id: first.id,
            origin_run_id: run_id,
            origin_snapshot_at: Some(snapshot_at()),
            origin_planned_order_id: id,
            item_id: a.product,
            site_location_id: a.f.site.id,
            demand_pool_id: a.f.demand_pool,
            item_source_id: a.source,
            order_type: "work".into(),
            intercompany: false,
            vendor_id: None,
            src_site_location_id: None,
            bom_id: Some(a.bom.id),
            bom_revision_id: Some(a.bom.revision),
            quantity: 10.into(),
            start_qty: 10.into(),
            release_date: day(6),
            receipt_date: day(9),
            available_date: day(10),
            mrp_start_date: Some(day(6)),
            mrp_due_date: Some(day(10)),
            status: "firmed".into(),
            converted_purchase_order_id: None,
            converted_work_order_id: None,
            converted_transfer_order_id: None,
            created: true,
        }
    );
    assert_eq!(lines(&pool, first.id).await?, inputs);
    assert_eq!(totals(&pool).await?, (1, 1, 1));

    let retry = firm_planned_order(&pool, id).await?;
    assert_eq!(
        retry,
        FirmPlannedOrder {
            created: false,
            ..first
        }
    );
    assert_eq!(lines(&pool, retry.id).await?, inputs);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_purchase_cannot_be_reopened_and_rewritten_before_firming(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 10)
        .await?;
    let run_id = published(&pool).await?;
    let id = planned_order(&pool, run_id, item).await?;

    let reopen = sqlx::query("UPDATE mrp_run SET status = 'running' WHERE id = $1")
        .bind(run_id)
        .execute(&pool)
        .await;
    let rewrite =
        sqlx::query("UPDATE mrp_planned_order SET quantity = 20, start_qty = 20 WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await;
    sqlx::query("UPDATE mrp_run SET status = 'published' WHERE id = $1 AND status = 'running'")
        .bind(run_id)
        .execute(&pool)
        .await?;

    let purchase = firm_planned_order(&pool, id).await?;
    assert_eq!(
        purchase.quantity,
        10.into(),
        "firming must freeze the published lot"
    );
    assert!(reopen.is_err(), "the published run returned to running");
    assert!(
        rewrite.is_err(),
        "the published planned order was rewritten"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelling_live_demand_does_not_change_the_published_lot(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let id = planned_order(&pool, published(&pool).await?, a.product).await?;
    sqlx::query(
        "UPDATE sales_order SET status_id = (SELECT id FROM sales_order_status WHERE code = 'cancelled')
         WHERE site_location_id = $1 RETURNING id",
    )
    .bind(a.f.site.id)
    .fetch_one(&pool)
    .await?;

    let work = firm_planned_order(&pool, id).await?;
    assert!(work.created);
    assert_eq!(work.item_id, a.product);
    assert_eq!(work.quantity, 10.into());
    assert_eq!(
        lines(&pool, work.id).await?,
        [Line {
            line_type: "component".into(),
            item_id: a.motor,
            site_location_id: a.f.site.id,
            demand_pool_id: a.f.demand_pool,
            bom_operation_line_id: Some(a.motor_line),
            quantity: 20.into(),
            need_date: day(7),
        }]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_skips_line_inserts_only_for_purchases(pool: PgPool) -> TestResult {
    let factory = Fixture::new(pool.clone()).await?;
    let pump = factory.item("pump").await?;
    let motor = factory.item("motor").await?;
    factory.buy(motor, 1).await?;
    let bom = factory.bom("pump-bom", pump).await?;
    factory.component(bom, 1, motor, 2, 100).await?;
    factory.make(pump, bom, 3).await?;
    let mut depot = factory.clone();
    depot.site = factory.site("depot", factory.site.subsidiary, 127).await?;
    depot.policy(pump, Policy::default()).await?;
    depot.transfer(pump, factory.site.id, 2).await?;
    depot
        .sales_line(depot.sales_order("sale").await?, 1, pump, 10, 0, 10)
        .await?;

    let run_id = published(&pool).await?;
    let order = async |order_type: &str| {
        sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = $2",
        )
        .bind(run_id)
        .bind(order_type)
        .fetch_one(&pool)
        .await
    };
    for (order_type, line_type, item, quantity) in [
        ("work", "component", motor, 20),
        ("transfer", "transfer_dispatch", pump, 10),
    ] {
        let firm = firm_planned_order(&pool, order(order_type).await?).await?;
        let frozen = lines(&pool, firm.id).await?;
        assert_eq!(frozen.len(), 1, "{order_type} must keep its input line");
        assert_eq!(frozen[0].line_type, line_type);
        assert_eq!(frozen[0].item_id, item);
        assert_eq!(frozen[0].quantity, Decimal::from(quantity));
    }

    // A statement trigger catches even an INSERT that selects zero rows.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_line_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           RAISE EXCEPTION 'purchase firming attempted a line insert';
         END;
         $$;
         CREATE TRIGGER reject_line_insert BEFORE INSERT ON mrp_firm_planned_order_line
         FOR EACH STATEMENT EXECUTE FUNCTION reject_line_insert();",
    )
    .execute(&pool)
    .await?;
    let purchase = firm_planned_order(&pool, order("purchase").await?).await?;
    assert!(purchase.created);
    assert!(lines(&pool, purchase.id).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_freezes_source_dispatch_and_purchase_needs_no_lines(pool: PgPool) -> TestResult {
    let src = Fixture::new(pool.clone()).await?;
    let item = src.item("motor").await?;
    let buy = src.buy(item, 1).await?;
    let mut dest = src.clone();
    dest.site = src
        .site("destination", src.subsidiary("other").await?, 127)
        .await?;
    dest.policy(item, Policy::default()).await?;
    let transfer = dest.transfer(item, src.site.id, 2).await?;
    dest.sales_line(dest.sales_order("sale").await?, 1, item, 7, 0, 10)
        .await?;
    let run_id = published(&pool).await?;
    let order = async |source| {
        sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_source_id = $2",
        )
        .bind(run_id)
        .bind(source)
        .fetch_one(&pool)
        .await
    };
    // An upstream lot can be claimed before its downstream transfer.
    let purchase = firm_planned_order(&pool, order(buy).await?).await?;
    assert_eq!(purchase.order_type, "purchase");
    assert_eq!(purchase.vendor_id, Some(src.vendor));
    assert!(lines(&pool, purchase.id).await?.is_empty());

    let shipment = firm_planned_order(&pool, order(transfer).await?).await?;
    assert_eq!(shipment.order_type, "transfer");
    assert!(shipment.intercompany);
    assert_eq!(shipment.site_location_id, dest.site.id);
    assert_eq!(shipment.src_site_location_id, Some(src.site.id));
    assert_eq!(
        lines(&pool, shipment.id).await?,
        [Line {
            line_type: "transfer_dispatch".into(),
            item_id: item,
            site_location_id: src.site.id,
            demand_pool_id: src.demand_pool,
            bom_operation_line_id: None,
            quantity: 7.into(),
            need_date: day(8),
        }]
    );
    assert_eq!(totals(&pool).await?, (2, 2, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_freezes_only_the_original_leaves_despite_bom_edits(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let kit = a.f.item("kit").await?;
    a.f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let bom = a.f.bom("kit-bom", kit).await?;
    a.f.make(kit, bom, 1).await?;
    a.f.component(a.bom, 2, kit, 3, 100).await?;
    let bolt = a.f.item("bolt").await?;
    a.f.buy(bolt, 1).await?;
    let leaf = a.f.component(bom, 1, bolt, 4, 100).await?;
    let run_id = published(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit = 9 WHERE id = $1")
        .bind(leaf)
        .execute(&pool)
        .await?;
    a.f.policy(kit, Policy::default()).await?;

    let work = firm_planned_order(&pool, planned_order(&pool, run_id, a.product).await?).await?;
    let frozen = lines(&pool, work.id).await?;
    assert_eq!(frozen.len(), 2);
    for (item, line, quantity) in [(a.motor, a.motor_line, 20), (bolt, leaf, 120)] {
        assert!(frozen.contains(&Line {
            line_type: "component".into(),
            item_id: item,
            site_location_id: a.f.site.id,
            demand_pool_id: a.f.demand_pool,
            bom_operation_line_id: Some(line),
            quantity: quantity.into(),
            need_date: day(7),
        }));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_phantom_revision_adds_no_kit_line(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let kit = a.f.item("kit").await?;
    a.f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let empty = a.f.bom("empty-kit", kit).await?;
    a.f.make(kit, empty, 1).await?;
    a.f.component(a.bom, 2, kit, 3, 100).await?;
    // The motor also has no pegs, but its uncovered demand must survive.
    a.f.policy(
        a.motor,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    let run_id = published(&pool).await?;
    let id = planned_order(&pool, run_id, a.product).await?;
    let kits: Decimal = sqlx::query_scalar(
        "SELECT required_qty FROM mrp_requirement r JOIN mrp_supply s
           ON s.mrp_run_id = r.mrp_run_id AND s.id = r.enables_supply_id
         WHERE s.planned_order_id = $1 AND r.item_id = $2",
    )
    .bind(id)
    .bind(kit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(kits, 30.into());

    let work = firm_planned_order(&pool, id).await?;
    let frozen = lines(&pool, work.id).await?;
    assert_eq!(frozen.len(), 1);
    assert_eq!(frozen[0].item_id, a.motor);
    assert_eq!(frozen[0].quantity, 20.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn split_lots_claim_only_their_own_component_quantities(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    sqlx::query("UPDATE item_source SET max_order_qty = 6 WHERE id = $1")
        .bind(a.source)
        .execute(&pool)
        .await?;
    let run_id = published(&pool).await?;
    let lots: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT id, quantity FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2
         ORDER BY split_index",
    )
    .bind(run_id)
    .bind(a.product)
    .fetch_all(&pool)
    .await?;
    assert_eq!(lots.len(), 2);
    for (id, qty) in lots {
        let work = firm_planned_order(&pool, id).await?;
        assert!(work.created);
        assert_eq!(work.origin_planned_order_id, id);
        assert_eq!(work.quantity, qty);
        let inputs = lines(&pool, work.id).await?;
        assert_eq!(inputs.len(), 1);
        assert_eq!(
            inputs[0].quantity,
            qty.checked_mul(2.into()).ok_or("overflow")?
        );
    }
    assert_eq!(totals(&pool).await?, (2, 2, 2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn supersession_preserves_claims_but_prevents_new_ones(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let prior = published(&pool).await?;
    let work = planned_order(&pool, prior, a.product).await?;
    let buy = planned_order(&pool, prior, a.motor).await?;
    let first = firm_planned_order(&pool, work).await?;
    let mut next = options(RunType::Authoritative);
    next.extract.snapshot_at = common::at(1);
    assert_eq!(
        run(&pool, &next).await?.status,
        wamn_mrp::RunStatus::Published
    );
    let retry = firm_planned_order(&pool, work).await?;
    assert_eq!(retry.id, first.id);
    assert_eq!(retry.origin_run_id, prior);
    assert_eq!(retry.origin_snapshot_at, Some(snapshot_at()));
    assert!(!retry.created);
    assert!(
        firm_planned_order(&pool, buy)
            .await
            .is_err_and(|e| e.is_stale_planned_order())
    );
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retry_after_run_retention_preserves_the_firm_planned_order_and_lines(
    pool: PgPool,
) -> TestResult {
    let a = assembly(&pool).await?;
    // Only the durable claim and its input survive. Neither origin exists.
    let (id, run_id, planned_order_id): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "INSERT INTO mrp_firm_planned_order (
             id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty,
             release_date, receipt_date, available_date)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, $2,
                id, 'work', bom_id, bom_revision_id, 10, 10, $3, $4, $4
         FROM item_source WHERE id = $1
         RETURNING id, origin_run_id, origin_planned_order_id",
    )
    .bind(a.source)
    .bind(a.f.demand_pool)
    .bind(day(7))
    .bind(day(10))
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO mrp_firm_planned_order_line (
             id, firm_planned_order_id, line_number, line_type, item_id, site_location_id,
             demand_pool_id, bom_operation_line_id, quantity, need_date)
         VALUES (uuidv7(), $1, 1, 'component', $2, $3, $4, $5, 20, $6)",
    )
    .bind(id)
    .bind(a.motor)
    .bind(a.f.site.id)
    .bind(a.f.demand_pool)
    .bind(a.motor_line)
    .bind(day(7))
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = 1")
        .execute(&pool)
        .await?;
    let frozen = lines(&pool, id).await?;

    let retry = firm_planned_order(&pool, planned_order_id).await?;
    assert!(!retry.created);
    assert_eq!(retry.id, id);
    assert_eq!(retry.origin_run_id, run_id);
    assert_eq!(retry.origin_snapshot_at, None);
    assert_eq!(retry.origin_planned_order_id, planned_order_id);
    assert_eq!(lines(&pool, id).await?, frozen);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_retry_returns_a_converted_claim_unchanged(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let run_id = published(&pool).await?;
    let order = Some(a.f.purchase_order("converted").await?);
    let id = planned_order(&pool, run_id, a.motor).await?;
    let first = firm_planned_order(&pool, id).await?;
    sqlx::query(
        "UPDATE mrp_firm_planned_order
         SET status = 'converted', converted_purchase_order_id = $1 WHERE id = $2",
    )
    .bind(order)
    .bind(first.id)
    .execute(&pool)
    .await?;
    let retry = firm_planned_order(&pool, id).await?;
    assert_eq!(retry.id, first.id);
    assert!(!retry.created);
    assert_eq!(retry.status, "converted");
    assert_eq!(retry.converted_purchase_order_id, order);
    assert_eq!(totals(&pool).await?, (1, 1, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_and_unknown_planned_orders_are_rejected_without_a_claim(
    pool: PgPool,
) -> TestResult {
    let a = assembly(&pool).await?;
    let simulation = run(&pool, &options(RunType::Simulation)).await?;
    let id = planned_order(&pool, simulation.run_id, a.product).await?;
    assert!(
        firm_planned_order(&pool, id)
            .await
            .is_err_and(|e| e.is_stale_planned_order())
    );
    assert!(
        firm_planned_order(&pool, Uuid::now_v7())
            .await
            .is_err_and(|e| e.is_unknown_id())
    );
    assert_eq!(totals(&pool).await?, (0, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_after_extraction_makes_the_candidate_stale(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let prior = published(&pool).await?;
    let mut candidate = admit(&pool, &options(RunType::Authoritative)).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    firm_planned_order(&pool, planned_order(&pool, prior, a.product).await?).await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    let stale = planned_order(&pool, candidate.run_id(), a.product).await?;
    assert!(
        firm_planned_order(&pool, stale)
            .await
            .is_err_and(|e| e.is_stale_planned_order())
    );
    let authority: Uuid =
        sqlx::query_scalar("SELECT authoritative_run_id FROM mrp_planning_control")
            .fetch_one(&pool)
            .await?;
    assert_eq!(authority, prior);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rerun_uses_firmed_supply_and_keeps_component_demand_once(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let prior = published(&pool).await?;
    let work = firm_planned_order(&pool, planned_order(&pool, prior, a.product).await?).await?;
    let before = load_run(&pool, prior).await?;
    let after = load_run(&pool, published(&pool).await?).await?;
    let motor = ExtKey(a.motor.to_string());
    let product = ExtKey(a.product.to_string());
    assert!(
        after
            .planned_orders
            .iter()
            .all(|o| o.node.item_id != product)
    );
    let firm_planned_order = ExtKey(work.id.to_string());
    let sale = after
        .requirements
        .iter()
        .find(|r| r.node.item_id == product)
        .ok_or("missing sale")?;
    assert_eq!(sale.covered_on_time_qty, 10.into());
    assert!(after.peggings.iter().any(|p| p.requirement_id == sale.id
        && p.supply
            == SupplyRef::External {
                supply_type: SupplyType::FirmPlannedOrder,
                id: firm_planned_order.clone()
            }
        && p.pegged_qty == Decimal::TEN));
    let components = |result: &mrp_core::PlanningResult| {
        result
            .requirements
            .iter()
            .filter(|r| r.node.item_id == motor)
            .map(|r| (r.required_qty, r.need_date, r.bom_operation_line_id.clone()))
            .collect::<Vec<_>>()
    };
    let inputs = components(&after);
    assert_eq!(inputs, components(&before));
    assert_eq!(
        inputs,
        [(20.into(), day(7), Some(ExtKey(a.motor_line.to_string())))]
    );
    assert!(after.requirements.iter().any(|r| r.node.item_id == motor
        && matches!(r.demand, DemandRef::FirmPlannedOrderLine(_))
        && r.enables_supply == Some(EnabledSupply::FirmPlannedOrder(firm_planned_order.clone()))));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_line_insert_rolls_back_the_claim(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let id = planned_order(&pool, published(&pool).await?, a.product).await?;
    sqlx::query("ALTER TABLE mrp_firm_planned_order_line ADD CONSTRAINT reject_line CHECK (false)")
        .execute(&pool)
        .await?;
    assert!(
        firm_planned_order(&pool, id)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert_eq!(totals(&pool).await?, (0, 0, 0));
    sqlx::query("ALTER TABLE mrp_firm_planned_order_line DROP CONSTRAINT reject_line")
        .execute(&pool)
        .await?;
    assert!(firm_planned_order(&pool, id).await?.created);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_simultaneous_firming_calls_claim_the_same_planned_order_once(
    pool: PgPool,
) -> TestResult {
    let a = assembly(&pool).await?;
    let id = planned_order(&pool, published(&pool).await?, a.product).await?;
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let firm = || {
        let pool = pool.clone();
        tokio::spawn(async move { firm_planned_order(&pool, id).await })
    };
    let first = firm();
    let second = firm();
    // Ensure both calls are waiting on control before letting either claim the lot.
    timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_locks
                 WHERE relation = 'mrp_planning_control'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(&mut *lock)
            .await?;
            if waiting == 2 {
                return Ok::<(), sqlx::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    lock.commit().await?;
    let first = timeout(Duration::from_secs(10), first).await???;
    let second = timeout(Duration::from_secs(10), second).await???;
    assert_eq!(first.id, second.id);
    assert_ne!(first.created, second.created);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fenced_receipt_stays_in_the_calculation_horizon_after_firming(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 2).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 3)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_time_fence_days = 8 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    let mut opts = options(RunType::Authoritative);
    opts.extract.display_horizon_days = 5;
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let order = &loaded.planned_orders[0];
    assert_eq!(order.quantity, Decimal::TEN);
    assert_eq!(order.release_date, day(8));
    assert_eq!(order.available_date, day(10));
    let firm = firm_planned_order(&pool, planned_order(&pool, first, item).await?).await?;
    let next = run(&pool, &opts).await?.run_id;
    let rerun = load_run(&pool, next).await?;
    assert!(rerun.planned_orders.is_empty());
    assert_eq!(rerun.peggings.len(), 1);
    let peg = &rerun.peggings[0];
    assert_eq!(
        peg.supply,
        SupplyRef::External {
            supply_type: SupplyType::FirmPlannedOrder,
            id: ExtKey(firm.id.to_string())
        }
    );
    assert_eq!(peg.pegged_qty, Decimal::TEN);
    assert_eq!(peg.effective_avail_date, Some(day(10)));
    Ok(())
}

async fn set_whole_units(pool: &PgPool, whole: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = $1")
        .bind(whole)
        .execute(pool)
        .await?;
    Ok(())
}

/// Plans 4 pumps with 4.07 motors before the item gets whole units.
async fn fractional_plan(pool: &PgPool) -> TestResult<(Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, motor, 1, Decimal::new(98_280_098, 6))
        .await?;
    f.make(pump, bom, 3).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 4, 0, 10)
        .await?;
    let run_id = published(pool).await?;
    Ok((
        planned_order(pool, run_id, pump).await?,
        planned_order(pool, run_id, motor).await?,
    ))
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_old_plan_with_fractions_cannot_be_firmed_for_whole_items(pool: PgPool) -> TestResult {
    let (job, purchase) = fractional_plan(&pool).await?;
    set_whole_units(&pool, true).await?;
    let before = totals(&pool).await?;
    // The job has 4 units, but one of its parts has a fraction.
    for id in [purchase, job] {
        let result = firm_planned_order(&pool, id).await;
        assert!(
            result.as_ref().is_err_and(|e| e.is_fractional_plan()),
            "{result:?}"
        );
        let message = result.err().map(|e| e.to_string()).unwrap_or_default();
        let text = format!(
            "Planned order {id} has the quantity 4.07 for item test-motor, which now has whole \
             units. Run MRP again and firm the new order."
        );
        assert_eq!(message.lines().next(), Some(text.as_str()));
        assert_eq!(totals(&pool).await?, before);
    }
    set_whole_units(&pool, false).await?;
    for id in [purchase, job] {
        assert!(firm_planned_order(&pool, id).await?.created);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_plan_without_a_saved_part_requires_another_run(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let mut candidate = admit(&pool, &options(RunType::Authoritative)).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    // Publish an older plan with the original BOM still intact.
    sqlx::query("DELETE FROM mrp_run_component WHERE mrp_run_id=$1 AND bom_operation_line_id=$2")
        .bind(candidate.run_id())
        .bind(a.motor_line)
        .execute(&pool)
        .await?;
    assert_eq!(
        publish(&pool, &mut candidate).await?,
        PublishOutcome::Published
    );
    let order = planned_order(&pool, candidate.run_id(), a.product).await?;
    let before = totals(&pool).await?;
    let error = firm_planned_order(&pool, order).await.unwrap_err();
    assert!(error.to_string().contains("MRP must run again"), "{error}");
    assert_eq!(totals(&pool).await?, before);
    let purchase = planned_order(&pool, candidate.run_id(), a.motor).await?;
    assert!(firm_planned_order(&pool, purchase).await?.created);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_lots_share_the_original_component_without_changing_the_plan(
    pool: PgPool,
) -> TestResult {
    let a = assembly(&pool).await?;
    let sale = a.f.sales_order("later").await?;
    a.f.sales_line(sale, 1, a.product, 5, 0, 20).await?;
    let mut candidate = admit(&pool, &options(RunType::Authoritative)).await?;
    let mut data = extract_for_run(&pool, &candidate).await?;
    let result = plan(&data.snapshot)?;
    for source in &mut data.snapshot.sources {
        source.operation_ids.clear();
    }
    assert_eq!(result, plan(&data.snapshot)?);
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=9 WHERE id=$1")
        .bind(a.motor_line)
        .execute(&pool)
        .await?;
    persist(&pool, &candidate, &result).await?;
    let run = candidate.run_id();
    assert_eq!(
        publish(&pool, &mut candidate).await?,
        PublishOutcome::Published
    );
    let rows: Vec<(Uuid, Uuid, Decimal)> = sqlx::query_as(
        "SELECT bom_operation_line_id, consuming_operation_id, quantity_per_unit
         FROM mrp_run_component WHERE mrp_run_id=$1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows, [(a.motor_line, a.bom.operation, 2.into())]);
    let orders: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND item_id=$2 ORDER BY receipt_date",
    )
    .bind(run)
    .bind(a.product)
    .fetch_all(&pool)
    .await?;
    assert_eq!(orders.len(), 2);
    for (order, quantity) in orders.into_iter().zip([20, 10]) {
        let firm = firm_planned_order(&pool, order).await?;
        let row: (Uuid, Decimal, Decimal) = sqlx::query_as(
            "SELECT consuming_operation_id,quantity,ratio_numerator/ratio_denominator
             FROM mrp_firm_planned_order_line WHERE firm_planned_order_id=$1",
        )
        .bind(firm.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, (a.bom.operation, quantity.into(), 2.into()));
    }
    Ok(())
}
