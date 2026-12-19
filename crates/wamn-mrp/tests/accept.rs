mod common;

use std::time::Duration;

use chrono::NaiveDate;
use common::manufacturing::Bom;
use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{DemandRef, EnabledSupply, ExtKey, SupplyKind, SupplyRef, TriggerKind, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::run::extract_for_run;
use wamn_mrp::{
    Commitment, ExtractOptions, PublishOutcome, RunKind, RunOptions, accept_proposal, admit,
    persist, publish, run,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options(kind: RunKind) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        kind,
        snapshot_uri: None,
    }
}

async fn published(pool: &PgPool) -> TestResult<Uuid> {
    Ok(run(pool, &options(RunKind::Authoritative)).await?.run_id)
}

async fn proposal(pool: &PgPool, run: Uuid, item: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2")
        .bind(run)
        .bind(item)
        .fetch_one(pool)
        .await
}

// Acceptance sequence, commitments and frozen lines in this test database.
async fn totals(pool: &PgPool) -> sqlx::Result<(i64, i64, i64)> {
    sqlx::query_as(
        "SELECT last_acceptance_seq, (SELECT count(*) FROM mrp_commitment),
                (SELECT count(*) FROM mrp_commitment_line) FROM mrp_planning_control",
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
    let motor_line = f.component(bom, 1, motor, 2, 0).await?;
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
    line_kind: String,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    quantity: Decimal,
    need_date: NaiveDate,
}

async fn lines(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Line>> {
    sqlx::query_as(
        "SELECT * FROM mrp_commitment_line WHERE commitment_id = $1 ORDER BY line_number",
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
    let mut opts = options(RunKind::Authoritative);
    opts.extract.display_horizon_days = 1;
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let order = &loaded.planned_orders[0];
    assert_eq!(order.trigger_kind, TriggerKind::RopTrigger);
    assert_eq!(order.quantity, Decimal::from(6));
    assert_eq!(order.available_date, day(3));
    let id = proposal(&pool, first, item).await?;
    let trigger: String =
        sqlx::query_scalar("SELECT trigger_kind FROM mrp_planned_order WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(trigger, "rop_trigger");
    accept_proposal(&pool, id).await?;
    let next = run(&pool, &opts).await?.run_id;
    assert!(load_run(&pool, next).await?.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_accept_freezes_the_make_lot_and_retry_changes_nothing(pool: PgPool) -> TestResult {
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
    let id = proposal(&pool, run_id, a.product).await?;
    let projected: NaiveDate =
        sqlx::query_scalar("SELECT projected_available_date FROM mrp_planned_order WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert!(projected > day(10));
    let inputs: Vec<Line> = sqlx::query_as(
        "SELECT 'component' AS line_kind, item_id, site_location_id, demand_pool_id,
                bom_operation_line_id, required_qty AS quantity, need_date
         FROM mrp_requirement WHERE demand_type = 'planned_work_order' AND demand_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].quantity, 20.into());
    assert_eq!(inputs[0].bom_operation_line_id, Some(a.motor_line));
    let first = accept_proposal(&pool, id).await?;
    assert_eq!(
        first,
        Commitment {
            id: first.id,
            origin_run_id: run_id,
            origin_snapshot_at: Some(snapshot_at()),
            origin_proposal_id: id,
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
            release_date: day(6),
            receipt_date: day(9),
            available_date: day(10),
            status: "firmed".into(),
            converted_order_id: None,
            created: true,
        }
    );
    assert_eq!(lines(&pool, first.id).await?, inputs);
    assert_eq!(totals(&pool).await?, (1, 1, 1));

    let retry = accept_proposal(&pool, id).await?;
    assert_eq!(
        retry,
        Commitment {
            created: false,
            ..first
        }
    );
    assert_eq!(lines(&pool, retry.id).await?, inputs);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_purchase_cannot_be_reopened_and_rewritten_before_acceptance(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 10)
        .await?;
    let run_id = published(&pool).await?;
    let id = proposal(&pool, run_id, item).await?;

    let reopen = sqlx::query("UPDATE mrp_run SET status = 'running' WHERE id = $1")
        .bind(run_id)
        .execute(&pool)
        .await;
    let rewrite = sqlx::query("UPDATE mrp_planned_order SET quantity = 20 WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await;
    sqlx::query("UPDATE mrp_run SET status = 'published' WHERE id = $1 AND status = 'running'")
        .bind(run_id)
        .execute(&pool)
        .await?;

    let purchase = accept_proposal(&pool, id).await?;
    assert_eq!(
        purchase.quantity,
        10.into(),
        "acceptance must freeze the published lot"
    );
    assert!(reopen.is_err(), "the published run returned to running");
    assert!(rewrite.is_err(), "the published proposal was rewritten");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelling_live_demand_does_not_change_the_published_lot(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let id = proposal(&pool, published(&pool).await?, a.product).await?;
    sqlx::query(
        "UPDATE sales_order SET status_id = (SELECT id FROM sales_order_status WHERE code = 'cancelled')
         WHERE site_location_id = $1 RETURNING id",
    )
    .bind(a.f.site.id)
    .fetch_one(&pool)
    .await?;

    let work = accept_proposal(&pool, id).await?;
    assert!(work.created);
    assert_eq!(work.item_id, a.product);
    assert_eq!(work.quantity, 10.into());
    assert_eq!(
        lines(&pool, work.id).await?,
        [Line {
            line_kind: "component".into(),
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
    let purchase = accept_proposal(&pool, order(buy).await?).await?;
    assert_eq!(purchase.order_type, "purchase");
    assert_eq!(purchase.vendor_id, Some(src.vendor));
    assert!(lines(&pool, purchase.id).await?.is_empty());

    let shipment = accept_proposal(&pool, order(transfer).await?).await?;
    assert_eq!(shipment.order_type, "transfer");
    assert!(shipment.intercompany);
    assert_eq!(shipment.site_location_id, dest.site.id);
    assert_eq!(shipment.src_site_location_id, Some(src.site.id));
    assert_eq!(
        lines(&pool, shipment.id).await?,
        [Line {
            line_kind: "transfer_dispatch".into(),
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
    a.f.component(a.bom, 2, kit, 3, 0).await?;
    let bolt = a.f.item("bolt").await?;
    a.f.buy(bolt, 1).await?;
    let leaf = a.f.component(bom, 1, bolt, 4, 0).await?;
    let run_id = published(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit = 9 WHERE id = $1")
        .bind(leaf)
        .execute(&pool)
        .await?;
    a.f.policy(kit, Policy::default()).await?;

    let work = accept_proposal(&pool, proposal(&pool, run_id, a.product).await?).await?;
    let frozen = lines(&pool, work.id).await?;
    assert_eq!(frozen.len(), 2);
    for (item, line, quantity) in [(a.motor, a.motor_line, 20), (bolt, leaf, 120)] {
        assert!(frozen.contains(&Line {
            line_kind: "component".into(),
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
    a.f.component(a.bom, 2, kit, 3, 0).await?;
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
    let id = proposal(&pool, run_id, a.product).await?;
    let kits: Decimal = sqlx::query_scalar(
        "SELECT required_qty FROM mrp_requirement WHERE enables_supply_id = $1 AND item_id = $2",
    )
    .bind(id)
    .bind(kit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(kits, 30.into());

    let work = accept_proposal(&pool, id).await?;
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
        let work = accept_proposal(&pool, id).await?;
        assert!(work.created);
        assert_eq!(work.origin_proposal_id, id);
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
    let work = proposal(&pool, prior, a.product).await?;
    let buy = proposal(&pool, prior, a.motor).await?;
    let first = accept_proposal(&pool, work).await?;
    let mut next = options(RunKind::Authoritative);
    next.extract.snapshot_at = common::at(1);
    assert_eq!(
        run(&pool, &next).await?.status,
        wamn_mrp::RunStatus::Published
    );
    let retry = accept_proposal(&pool, work).await?;
    assert_eq!(retry.id, first.id);
    assert_eq!(retry.origin_run_id, prior);
    assert_eq!(retry.origin_snapshot_at, Some(snapshot_at()));
    assert!(!retry.created);
    assert!(
        accept_proposal(&pool, buy)
            .await
            .is_err_and(|e| e.is_stale_proposal())
    );
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retry_after_run_retention_preserves_the_commitment_and_lines(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    // Only the durable claim and its input survive. Neither origin exists.
    let (id, run_id, proposal_id): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "INSERT INTO mrp_commitment (
             id, origin_run_id, origin_proposal_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, bom_id, bom_revision_id, quantity,
             release_date, receipt_date, available_date)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, $2,
                id, 'work', bom_id, bom_revision_id, 10, $3, $4, $4
         FROM item_source WHERE id = $1
         RETURNING id, origin_run_id, origin_proposal_id",
    )
    .bind(a.source)
    .bind(a.f.demand_pool)
    .bind(day(7))
    .bind(day(10))
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO mrp_commitment_line (
             id, commitment_id, line_number, line_kind, item_id, site_location_id,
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
    sqlx::query("UPDATE mrp_planning_control SET last_acceptance_seq = 1")
        .execute(&pool)
        .await?;
    let frozen = lines(&pool, id).await?;

    let retry = accept_proposal(&pool, proposal_id).await?;
    assert!(!retry.created);
    assert_eq!(retry.id, id);
    assert_eq!(retry.origin_run_id, run_id);
    assert_eq!(retry.origin_snapshot_at, None);
    assert_eq!(retry.origin_proposal_id, proposal_id);
    assert_eq!(lines(&pool, id).await?, frozen);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retries_return_cancelled_and_converted_claims_unchanged(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let run_id = published(&pool).await?;
    for (item, status, order) in [
        (a.product, "cancelled", None),
        (a.motor, "converted", Some(Uuid::now_v7())),
    ] {
        let id = proposal(&pool, run_id, item).await?;
        let first = accept_proposal(&pool, id).await?;
        sqlx::query("UPDATE mrp_commitment SET status = $1, converted_order_id = $2 WHERE id = $3")
            .bind(status)
            .bind(order)
            .bind(first.id)
            .execute(&pool)
            .await?;
        let retry = accept_proposal(&pool, id).await?;
        assert_eq!(retry.id, first.id);
        assert!(!retry.created);
        assert_eq!(retry.status, status);
        assert_eq!(retry.converted_order_id, order);
    }
    assert_eq!(totals(&pool).await?, (2, 2, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_and_unknown_proposals_are_rejected_without_a_claim(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let simulation = run(&pool, &options(RunKind::Simulation)).await?;
    let id = proposal(&pool, simulation.run_id, a.product).await?;
    assert!(
        accept_proposal(&pool, id)
            .await
            .is_err_and(|e| e.is_stale_proposal())
    );
    assert!(
        accept_proposal(&pool, Uuid::now_v7())
            .await
            .is_err_and(|e| e.is_unknown_id())
    );
    assert_eq!(totals(&pool).await?, (0, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn acceptance_after_extraction_makes_the_candidate_stale(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let prior = published(&pool).await?;
    let mut candidate = admit(&pool, &options(RunKind::Authoritative)).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    accept_proposal(&pool, proposal(&pool, prior, a.product).await?).await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    let stale = proposal(&pool, candidate.run_id(), a.product).await?;
    assert!(
        accept_proposal(&pool, stale)
            .await
            .is_err_and(|e| e.is_stale_proposal())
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
    let work = accept_proposal(&pool, proposal(&pool, prior, a.product).await?).await?;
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
    let commitment = ExtKey(work.id.to_string());
    let sale = after
        .requirements
        .iter()
        .find(|r| r.node.item_id == product)
        .ok_or("missing sale")?;
    assert_eq!(sale.covered_on_time_qty, 10.into());
    assert!(after.peggings.iter().any(|p| p.requirement_id == sale.id
        && p.supply
            == SupplyRef::External {
                kind: SupplyKind::Commitment,
                id: commitment.clone()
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
        && matches!(r.demand, DemandRef::CommitmentLine(_))
        && r.enables_supply == Some(EnabledSupply::Commitment(commitment.clone()))));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_line_insert_rolls_back_the_claim(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let id = proposal(&pool, published(&pool).await?, a.product).await?;
    sqlx::query("ALTER TABLE mrp_commitment_line ADD CONSTRAINT reject_line CHECK (false)")
        .execute(&pool)
        .await?;
    assert!(
        accept_proposal(&pool, id)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert_eq!(totals(&pool).await?, (0, 0, 0));
    sqlx::query("ALTER TABLE mrp_commitment_line DROP CONSTRAINT reject_line")
        .execute(&pool)
        .await?;
    assert!(accept_proposal(&pool, id).await?.created);
    assert_eq!(totals(&pool).await?, (1, 1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_simultaneous_accepts_claim_the_same_proposal_once(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let id = proposal(&pool, published(&pool).await?, a.product).await?;
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let accept = || {
        let pool = pool.clone();
        tokio::spawn(async move { accept_proposal(&pool, id).await })
    };
    let first = accept();
    let second = accept();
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
async fn fenced_receipt_stays_in_the_calculation_horizon_after_acceptance(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 2).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 3)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_time_fence_days = 8 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    let mut opts = options(RunKind::Authoritative);
    opts.extract.display_horizon_days = 5;
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let order = &loaded.planned_orders[0];
    assert_eq!(order.quantity, Decimal::TEN);
    assert_eq!(order.release_date, day(8));
    assert_eq!(order.available_date, day(10));
    let firm = accept_proposal(&pool, proposal(&pool, first, item).await?).await?;
    let next = run(&pool, &opts).await?.run_id;
    let rerun = load_run(&pool, next).await?;
    assert!(rerun.planned_orders.is_empty());
    assert_eq!(rerun.peggings.len(), 1);
    let peg = &rerun.peggings[0];
    assert_eq!(
        peg.supply,
        SupplyRef::External {
            kind: SupplyKind::Commitment,
            id: ExtKey(firm.id.to_string())
        }
    );
    assert_eq!(peg.pegged_qty, Decimal::TEN);
    assert_eq!(peg.effective_avail_date, Some(day(10)));
    Ok(())
}
